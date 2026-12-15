//! A CommonJS module that an ES module imports, required once at the top
//! level.
//!
//! esbuild lowers an `import` of a bundled CommonJS module to a lazy factory
//! and a `__toESM` call of it among the importer's first statements
//! (producer esbuild@0.25 `--bundle`, formats esm and iife, minified or not):
//!
//! ```js
//! var require_dep = __commonJS({
//!   "dep.cjs"(exports, module) { module.exports = 1; }
//! });
//! var import_dep = __toESM(require_dep());
//! ```
//!
//! When that call is the factory's only reference, the factory runs exactly
//! once, at the call. A CommonJS module runs at its first `require` too, so
//! [`plan_eager_commonjs`] picks such factories: unpack emits each body as a
//! plain CommonJS module and its call as `require("./dep.cjs")`, which
//! returns the same `module.exports`. `UnEsm` then lowers
//! `var import_dep = __toESM(require("./dep.cjs"))` to a namespace import as
//! for any other esbuild `__toESM` (`import_hoisting_eagerness` in
//! `docs/rewrite-assumptions.md`).
//!
//! A factory is planned only when that lowering is certain, since a
//! `require` left in an ES module throws: the wrapper is esbuild's one-argument
//! `__toESM` (the `isNodeMode` form keeps its call), the declarator's binding
//! has one declaration and is never written, and no statement before it is
//! a hoisting barrier in the emitted module. The declarator may share its
//! declaration with others, as when a minifier merges neighbouring
//! declarations (`var a = 1, import_dep = __toESM(require_dep()), b =
//! f(import_dep)`): the rules before UnEsm split it into one declaration per
//! declarator, so each declarator before it counts as a statement before it.
//! Whichever module the declaration lands in, what precedes it there is
//! imports, statements that preceded it in the bundle, in bundle order, and
//! declarations unpack synthesizes (a demoted factory, a namespace object and
//! its `Object.defineProperty` calls), so each bundle statement before it
//! must be no barrier in the bundle and unable to become one
//! ([`first_unproven_position`]).
//! The body must also mean the same as a module body: no `return`, `this`,
//! or `arguments` of the factory function, `module` used only
//! in the ways below, no other binding or global named `exports`, `module`,
//! `require`, `__filename`, or `__dirname`, and no shorthand property naming
//! a parameter that takes a new name. One use of the global `require` is
//! allowed: a direct call of one string literal that is not a path,
//! `require("lib")` or `require("node:fs")`, which the dynamic-require
//! restoration leaves for an external. The bundle reached the host's
//! `require` there and the module reaches its own; for a specifier that is
//! not a path both resolve it the same way, and where the host has none the
//! call now loads the package instead of throwing `Dynamic require of "lib"
//! is not supported`, as for every restored helper call
//! (`dynamic_require.rs`). A variable or relative specifier, or any other
//! use of `require`, keeps the factory. The factory body must read and write
//! no top-level binding of the bundle.
//!
//! The factory's `module` is `{ exports: {} }`; a CommonJS module object
//! has more properties. A use of `module` is allowed only where both
//! objects give the same result, which covers UMD wrappers that test their
//! host (`typeof module == "object" && typeof module.exports == "object"`,
//! `module && !module.nodeType && module`):
//! - `module.exports`, read or written: the same property on both.
//! - `typeof module`: `"object"` for both.
//! - `module` where only its truthiness counts: the operand of `!`, the
//!   test of `?:`, `if`, `while`, `do … while`, or `for`, and the left
//!   operand of `&&`, whose value is the result only when falsy. Inside a
//!   tested expression the operands of `&&`, `||`, `??`, and the branches
//!   of `?:` are tested too. Both objects are truthy. `module || x` whose
//!   value is used is refused, since its result is the object itself.
//! - `module.nodeType`: neither object nor its prototype chain has the
//!   property, so a read gives `undefined` on both and a write adds an own
//!   property to both.
//!
//! A local may hold the module object when its declarator's initializer is
//! `module` or a `&&` chain ending in it (`var hostModule = hostExports &&
//! module && !module.nodeType && module`), maybe through another such
//! local: every operand of the chain gives the same result on both objects,
//! so the local holds the module object on both or the same falsy value on
//! both. Every other use of the local must be one allowed for `module`
//! above; another declaration or a write of it, or `hostModule.require`,
//! keeps the factory. `module.id`, `module.hot`, `module` passed to a
//! function or stored elsewhere, and any other property read through
//! `module` keep it too, since they read what only one object has.
//! Every reference to the parameter, bare uses included, is renamed to
//! `module`.
//!
//! Every other factory keeps its cached callable.

use swc_core::atoms::Atom;
use swc_core::common::{Mark, Spanned, SyntaxContext};
use swc_core::ecma::ast::{
    ArrowExpr, ArrowFunctionBody, AssignPatProp, BinExpr, BinaryOp, CallExpr, Callee, Class,
    CondExpr, Decl, DoWhileStmt, ExportDecl, Expr, ExprOrSpread, ExprStmt, ForStmt, Function,
    Ident, IfStmt, Lit, MemberExpr, MemberProp, Module, ModuleDecl, ModuleItem, Pat, Prop,
    PropOrSpread, SeqExpr, Stmt, Str, UnaryExpr, UnaryOp, VarDeclarator, WhileStmt,
};
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::analysis::binding_uses::BindingUseIndex;
use crate::collections::{HashMap, HashSet};
use crate::rules::{esbuild_to_esm_helpers, first_hoisting_barrier_declarator};
use crate::unpacker::{
    stmts_have_function_level_return, stmts_have_function_level_special_bindings, BindingId,
};
use crate::utils::paren::strip_parens;

use super::factories::Factory;
use super::lazy_import::{binding_of, BindingOccurrences, PLACEHOLDER_PREFIX};

/// Names a CommonJS module body gets from its wrapper or reads as globals.
const MODULE_SCOPE_NAMES: [&str; 5] = ["exports", "module", "require", "__filename", "__dirname"];

/// Factories to emit as plain CommonJS modules, by binding.
#[derive(Default)]
pub(super) struct EagerCommonJsPlan {
    factories: HashMap<BindingId, EagerFactory>,
}

struct EagerFactory {
    /// Span of the one call, `require_dep()`.
    call: (u32, u32),
    /// Parameter references in the body to rename to `exports` or `module`,
    /// by identifier span.
    renames: HashMap<(u32, u32), (Atom, Atom)>,
}

/// The calls to rewrite, by span, with the filename each one requires.
pub(super) type EagerCalls = HashMap<(u32, u32), String>;

impl EagerCommonJsPlan {
    /// Keeps the factory's cached callable after all.
    pub(super) fn remove(&mut self, binding: &BindingId) {
        self.factories.remove(binding);
    }

    /// The span of a planned factory's one call.
    pub(super) fn call_span(&self, binding: &BindingId) -> Option<(u32, u32)> {
        self.factories.get(binding).map(|factory| factory.call)
    }

    /// The factory body as a module body: the parameters take the names the
    /// CommonJS wrapper gives them.
    pub(super) fn module_body(&self, binding: &BindingId, mut stmts: Vec<Stmt>) -> Vec<Stmt> {
        if let Some(factory) = self.factories.get(binding) {
            let mut renamer = ParamRenamer {
                renames: &factory.renames,
            };
            for stmt in &mut stmts {
                stmt.visit_mut_with(&mut renamer);
            }
        }
        stmts
    }
}

/// Find the CommonJS factories of a bundle whose resolved AST is
/// `analysis_module` that are called once by a `__toESM` declaration UnEsm
/// will lower.
pub(super) fn plan_eager_commonjs(
    analysis_module: &Module,
    factories: &[Factory],
    commonjs_helper_syms: &HashSet<Atom>,
    unresolved_mark: Mark,
) -> EagerCommonJsPlan {
    let commonjs_factories: HashMap<&BindingId, &Factory> = factories
        .iter()
        .filter(|factory| {
            factory.cjs_params.is_some() && commonjs_helper_syms.contains(&factory.helper_sym)
        })
        .map(|factory| (&factory.binding, factory))
        .collect();
    if commonjs_factories.is_empty() {
        return EagerCommonJsPlan::default();
    }
    let body = &analysis_module.body;
    let candidates: Vec<Candidate> = body
        .iter()
        .enumerate()
        .flat_map(|(index, item)| to_esm_call_declarators(item, index))
        .filter(|candidate| commonjs_factories.contains_key(&candidate.factory))
        .collect();
    if candidates.is_empty() {
        return EagerCommonJsPlan::default();
    }

    let mut occurrences = BindingOccurrences::default();
    analysis_module.visit_with(&mut occurrences);
    // Positions are `(item, declarator)`: the rules before UnEsm split a
    // declaration into one per declarator, so a declarator before the call
    // in the same declaration is a statement before it there.
    let first_barrier = first_hoisting_barrier_declarator(analysis_module, unresolved_mark, false);
    let first_unproven = first_unproven_position(body, unresolved_mark);
    let to_esm = esbuild_to_esm_helpers(analysis_module, unresolved_mark);
    let uses = BindingUseIndex::collect(analysis_module);

    let mut plan = EagerCommonJsPlan::default();
    for candidate in candidates {
        let factory = commonjs_factories[&candidate.factory];
        let (factory_item, factory_declarator) = factory.analysis_item_and_declarator();
        // The declaration and the call are the factory's only occurrences.
        if occurrences.count(&candidate.factory) != 2
            || (factory_item, factory_declarator) >= candidate.position
            || first_barrier.is_some_and(|barrier| barrier <= candidate.position)
            || first_unproven.is_some_and(|unproven| unproven < candidate.position)
            || !to_esm.contains(&candidate.helper)
            || !uses.has_single_declaration(&candidate.binding)
            || uses.has_direct_write(&candidate.binding)
        {
            continue;
        }
        let Some(renames) =
            module_body_renames(&body[factory_item], factory_declarator, unresolved_mark)
        else {
            continue;
        };
        plan.factories.insert(
            candidate.factory,
            EagerFactory {
                call: candidate.call,
                renames,
            },
        );
    }
    plan
}

/// Rewrite each planned call in `items` to `require()` of a placeholder
/// naming the factory's output file; emission resolves it against the
/// importing module's filename. `unresolved_mark` gives the resolved items'
/// `require` its global context.
pub(super) fn rewrite_eager_calls(
    items: &mut [ModuleItem],
    calls: &EagerCalls,
    unresolved_mark: Option<Mark>,
) {
    let ctxt = unresolved_mark.map_or_else(SyntaxContext::empty, |mark| {
        SyntaxContext::empty().apply_mark(mark)
    });
    let mut rewriter = CallRewriter { calls, ctxt };
    for item in items {
        item.visit_mut_with(&mut rewriter);
    }
}

struct Candidate {
    /// `(item, declarator)` of the declarator in the analysis module.
    position: (usize, usize),
    binding: BindingId,
    helper: BindingId,
    factory: BindingId,
    call: (u32, u32),
}

/// Each `binding = helper(factory())` declarator of a top-level variable
/// declaration. A minifier merges the declaration with its neighbours
/// (`var a = 1, b = helper(factory()), c = f(b)`).
fn to_esm_call_declarators(item: &ModuleItem, index: usize) -> Vec<Candidate> {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
        return Vec::new();
    };
    var.decls
        .iter()
        .enumerate()
        .filter_map(|(declarator_index, declarator)| {
            to_esm_call_declarator(declarator, (index, declarator_index))
        })
        .collect()
}

/// `binding = helper(factory())`.
fn to_esm_call_declarator(
    declarator: &VarDeclarator,
    position: (usize, usize),
) -> Option<Candidate> {
    let Pat::Ident(binding) = &declarator.name else {
        return None;
    };
    let Expr::Call(wrapper) = strip_parens(declarator.init.as_deref()?) else {
        return None;
    };
    let helper = ident_callee(wrapper)?;
    let [ExprOrSpread { spread: None, expr }] = wrapper.args.as_slice() else {
        return None;
    };
    let Expr::Call(call) = strip_parens(expr) else {
        return None;
    };
    let factory = ident_callee(call)?;
    if !call.args.is_empty() || call.span.lo.0 == 0 {
        return None;
    }
    Some(Candidate {
        position,
        binding: binding_of(&binding.id),
        helper: binding_of(helper),
        factory: binding_of(factory),
        call: (call.span.lo.0, call.span.hi.0),
    })
}

fn ident_callee(call: &CallExpr) -> Option<&Ident> {
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    match &**callee {
        Expr::Ident(ident) => Some(ident),
        _ => None,
    }
}

/// The `(item, declarator)` position of the first statement that could be a
/// hoisting barrier in the module unpack emits, placed before a planned
/// declaration, with each variable declaration read per declarator.
///
/// UnEsm finds barriers in the emitted module after the earlier rules ran,
/// not in the bundle. A statement keeps its text there, but a top-level
/// binding it calls through may have become an import, which UnEsm counts as
/// a required binding: `setup();` or `helper.run();` then is a discarded
/// call into a required module. The earlier rules also split sequences into
/// statements, so a call in any element of a sequence but the last
/// (`var value = (setup(), 1)`) can become a discarded call. They split a
/// declaration into one per declarator too, so each declarator stands
/// alone. The other barriers, a global write and a require that stays a
/// call, read the same in both, since a top-level binding of the bundle is
/// local or imported in every emitted module, never global.
///
/// So this accepts function and class declarations (never barriers),
/// imports and export lists, declarators that call no top-level binding in a
/// sequence prefix, and other statements that call no top-level binding at
/// all outside nested functions and classes: `(function () { … })()` and
/// `Object.freeze(value)` pass.
fn first_unproven_position(body: &[ModuleItem], unresolved_mark: Mark) -> Option<(usize, usize)> {
    body.iter()
        .enumerate()
        .find_map(|(index, item)| Some((index, unproven_declarator(item, unresolved_mark)?)))
}

/// The first declarator of a variable declaration `item`, or 0 for any other
/// statement, that [`first_unproven_position`] does not accept.
fn unproven_declarator(item: &ModuleItem, unresolved_mark: Mark) -> Option<usize> {
    let mut calls = TopLevelCalls {
        unresolved_mark,
        every_call: true,
        found: false,
    };
    match item {
        ModuleItem::ModuleDecl(
            ModuleDecl::Import(_) | ModuleDecl::ExportNamed(_) | ModuleDecl::ExportAll(_),
        ) => return None,
        ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl { decl, .. }))
        | ModuleItem::Stmt(Stmt::Decl(decl)) => match decl {
            Decl::Fn(_) | Decl::Class(_) => return None,
            Decl::Var(var) => {
                calls.every_call = false;
                return var.decls.iter().position(|declarator| {
                    declarator.visit_with(&mut calls);
                    calls.found
                });
            }
            _ => return Some(0),
        },
        ModuleItem::Stmt(stmt) => stmt.visit_with(&mut calls),
        ModuleItem::ModuleDecl(_) => return Some(0),
    }
    calls.found.then_some(0)
}

/// Finds a call through a top-level binding that runs at module evaluation:
/// any call with `every_call`, else one in a sequence prefix.
struct TopLevelCalls {
    unresolved_mark: Mark,
    every_call: bool,
    found: bool,
}

impl Visit for TopLevelCalls {
    fn visit_function(&mut self, _: &Function) {}

    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}

    fn visit_class(&mut self, _: &Class) {}

    fn visit_seq_expr(&mut self, sequence: &SeqExpr) {
        let Some((last, prefix)) = sequence.exprs.split_last() else {
            return;
        };
        let every_call = self.every_call;
        self.every_call = true;
        for expr in prefix {
            expr.visit_with(self);
        }
        self.every_call = every_call;
        last.visit_with(self);
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        if self.every_call {
            if let Callee::Expr(callee) = &call.callee {
                let mut names = TopLevelNames {
                    unresolved_mark: self.unresolved_mark,
                    found: false,
                };
                callee.visit_with(&mut names);
                self.found |= names.found;
            }
        }
        call.visit_children_with(self);
    }
}

/// Finds a resolved identifier outside nested functions and classes.
struct TopLevelNames {
    unresolved_mark: Mark,
    found: bool,
}

impl Visit for TopLevelNames {
    fn visit_function(&mut self, _: &Function) {}

    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}

    fn visit_class(&mut self, _: &Class) {}

    fn visit_ident(&mut self, ident: &Ident) {
        if ident.ctxt.outer() != self.unresolved_mark {
            self.found = true;
        }
    }
}

enum FactoryBody<'a> {
    Stmts(&'a [Stmt]),
    Expr(&'a Expr),
}

/// The parameter renames that make the factory body a module body, or
/// `None` when the body cannot run as one.
fn module_body_renames(
    item: &ModuleItem,
    declarator: usize,
    unresolved_mark: Mark,
) -> Option<HashMap<(u32, u32), (Atom, Atom)>> {
    let (params, body) = factory_function(item, declarator)?;
    if params.is_empty() || params.len() > 2 {
        return None;
    }
    let as_stmt;
    let stmts = match body {
        FactoryBody::Stmts(stmts) => {
            if stmts_have_function_level_return(stmts) {
                return None;
            }
            stmts
        }
        FactoryBody::Expr(expr) => {
            as_stmt = Stmt::Expr(ExprStmt {
                span: expr.span(),
                expr: Box::new(expr.clone()),
            });
            std::slice::from_ref(&as_stmt)
        }
    };
    if stmts_have_function_level_special_bindings(stmts) {
        return None;
    }
    let params: Vec<(BindingId, Atom)> = params
        .iter()
        .zip(["exports", "module"])
        .map(|(param, name)| (binding_of(param), Atom::from(name)))
        .collect();
    let module_param = params.get(1).map(|(binding, _)| binding);
    let aliases = module_aliases(stmts, module_param);
    let mut check = BodyNames {
        params: &params,
        module_param,
        aliases: &aliases,
        unresolved_mark,
        renames: HashMap::default(),
        valid: true,
    };
    for stmt in stmts {
        stmt.visit_with(&mut check);
    }
    check.valid.then_some(check.renames)
}

/// The parameters and body of the factory function a CommonJS factory
/// declarator passes its helper.
fn factory_function(
    item: &ModuleItem,
    declarator: usize,
) -> Option<(Vec<&Ident>, FactoryBody<'_>)> {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
        return None;
    };
    let Expr::Call(call) = var.decls.get(declarator)?.init.as_deref()? else {
        return None;
    };
    let [ExprOrSpread { spread: None, expr }] = call.args.as_slice() else {
        return None;
    };
    let function = match &**expr {
        Expr::Object(object) => {
            let [PropOrSpread::Prop(prop)] = object.props.as_slice() else {
                return None;
            };
            let Prop::Method(method) = &**prop else {
                return None;
            };
            &method.function
        }
        Expr::Fn(function) => &function.function,
        Expr::Arrow(arrow) => {
            if arrow.is_async || arrow.is_generator {
                return None;
            }
            let params = arrow
                .params
                .iter()
                .map(|param| match param {
                    Pat::Ident(binding) => Some(&binding.id),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            let body = match &*arrow.body {
                ArrowFunctionBody::FunctionBody(block) => FactoryBody::Stmts(&block.stmts),
                ArrowFunctionBody::Expr(expr) => FactoryBody::Expr(expr),
            };
            return Some((params, body));
        }
        _ => return None,
    };
    if function.is_async || function.is_generator {
        return None;
    }
    let params = function
        .params
        .iter()
        .map(|param| match &param.pat {
            Pat::Ident(binding) => Some(&binding.id),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some((params, FactoryBody::Stmts(&function.body.as_ref()?.stmts)))
}

/// The locals of a factory body that hold its module object: each is
/// declared by a declarator whose initializer is the module object or a
/// `&&` chain ending in it (`var hostModule = module && !module.nodeType &&
/// module`), maybe through another such local. [`BodyNames`] then allows
/// each use of these locals only where it allows the module object itself.
fn module_aliases(stmts: &[Stmt], module_param: Option<&BindingId>) -> HashSet<BindingId> {
    let mut aliases = HashSet::default();
    let Some(module_param) = module_param else {
        return aliases;
    };
    let mut declarators = ChainDeclarators::default();
    for stmt in stmts {
        stmt.visit_with(&mut declarators);
    }
    loop {
        let found: Vec<BindingId> = declarators
            .0
            .iter()
            .filter(|(binding, last)| {
                !aliases.contains(binding) && (last == module_param || aliases.contains(last))
            })
            .map(|(binding, _)| binding.clone())
            .collect();
        if found.is_empty() {
            return aliases;
        }
        aliases.extend(found);
    }
}

/// The identifier `expr` evaluates to unless a `&&` operand before it is
/// falsy: `expr` itself or the last operand of its `&&` chain.
fn chain_last_ident(expr: &Expr) -> Option<&Ident> {
    match strip_parens(expr) {
        Expr::Ident(ident) => Some(ident),
        Expr::Bin(bin) if bin.op == BinaryOp::LogicalAnd => chain_last_ident(&bin.right),
        _ => None,
    }
}

/// `(name, last)` of each `name = … && last` declarator, whose plain
/// identifier name is not one the module scope reserves.
#[derive(Default)]
struct ChainDeclarators(Vec<(BindingId, BindingId)>);

impl Visit for ChainDeclarators {
    fn visit_var_declarator(&mut self, declarator: &VarDeclarator) {
        if let (Pat::Ident(name), Some(init)) = (&declarator.name, declarator.init.as_deref()) {
            if let Some(last) = chain_last_ident(init) {
                if !MODULE_SCOPE_NAMES.contains(&name.id.sym.as_ref()) {
                    self.0.push((binding_of(&name.id), binding_of(last)));
                }
            }
        }
        declarator.visit_children_with(self);
    }
}

/// Checks the names a factory body uses and records its parameter
/// references.
struct BodyNames<'a> {
    /// `(parameter, wrapper name)`: `exports`, then `module`.
    params: &'a [(BindingId, Atom)],
    module_param: Option<&'a BindingId>,
    /// Locals that hold the module object ([`module_aliases`]).
    aliases: &'a HashSet<BindingId>,
    unresolved_mark: Mark,
    renames: HashMap<(u32, u32), (Atom, Atom)>,
    valid: bool,
}

impl Visit for BodyNames<'_> {
    // A shorthand property's key is the parameter's name: renaming the
    // parameter would rename the key too.
    fn visit_prop(&mut self, prop: &Prop) {
        if let Prop::Shorthand(ident) = prop {
            self.reject_renamed_shorthand(ident);
        }
        prop.visit_children_with(self);
    }

    fn visit_assign_pat_prop(&mut self, prop: &AssignPatProp) {
        self.reject_renamed_shorthand(&prop.key.id);
        prop.visit_children_with(self);
    }

    fn visit_member_expr(&mut self, member: &MemberExpr) {
        // `module.exports` is the one property a factory's module object
        // shares with a CommonJS module's, and neither has a `nodeType`.
        if let Expr::Ident(object) = &*member.obj {
            if self.is_module_object(object)
                && matches!(&member.prop, MemberProp::Ident(prop)
                    if prop.sym == "exports" || prop.sym == "nodeType")
            {
                self.record(object);
                return;
            }
        }
        member.visit_children_with(self);
    }

    fn visit_unary_expr(&mut self, unary: &UnaryExpr) {
        match unary.op {
            UnaryOp::TypeOf => {
                if let Expr::Ident(object) = strip_parens(&unary.arg) {
                    if self.is_module_object(object) {
                        self.record(object);
                        return;
                    }
                }
                unary.visit_children_with(self);
            }
            UnaryOp::Bang => self.visit_test(&unary.arg),
            _ => unary.visit_children_with(self),
        }
    }

    fn visit_bin_expr(&mut self, bin: &BinExpr) {
        // The left operand of `&&` is the result only when it is falsy, and
        // the module object never is.
        if bin.op == BinaryOp::LogicalAnd {
            self.visit_test(&bin.left);
            bin.right.visit_with(self);
        } else {
            bin.visit_children_with(self);
        }
    }

    fn visit_cond_expr(&mut self, cond: &CondExpr) {
        self.visit_test(&cond.test);
        cond.cons.visit_with(self);
        cond.alt.visit_with(self);
    }

    fn visit_if_stmt(&mut self, stmt: &IfStmt) {
        self.visit_test(&stmt.test);
        stmt.cons.visit_with(self);
        stmt.alt.visit_with(self);
    }

    fn visit_while_stmt(&mut self, stmt: &WhileStmt) {
        self.visit_test(&stmt.test);
        stmt.body.visit_with(self);
    }

    fn visit_do_while_stmt(&mut self, stmt: &DoWhileStmt) {
        stmt.body.visit_with(self);
        self.visit_test(&stmt.test);
    }

    fn visit_for_stmt(&mut self, stmt: &ForStmt) {
        stmt.init.visit_with(self);
        if let Some(test) = &stmt.test {
            self.visit_test(test);
        }
        stmt.update.visit_with(self);
        stmt.body.visit_with(self);
    }

    fn visit_var_declarator(&mut self, declarator: &VarDeclarator) {
        // An alias's own declarator: its initializer hands it the module
        // object through the last operand of its `&&` chain.
        if let (Pat::Ident(name), Some(init)) = (&declarator.name, declarator.init.as_deref()) {
            if self.aliases.contains(&binding_of(&name.id))
                && chain_last_ident(init).is_some_and(|last| self.is_module_object(last))
            {
                self.visit_alias_init(init);
                return;
            }
        }
        declarator.visit_children_with(self);
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        if self.is_package_require(call) {
            return;
        }
        call.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        // Any use of the module object, or of an alias, that the visits
        // above did not allow.
        if self.is_module_object(ident) {
            self.valid = false;
            return;
        }
        let binding = binding_of(ident);
        if self.params.iter().any(|(param, _)| *param == binding) {
            self.record(ident);
        } else if MODULE_SCOPE_NAMES.contains(&ident.sym.as_ref()) {
            self.valid = false;
        }
    }
}

impl BodyNames<'_> {
    /// The module parameter or a local that holds the module object.
    fn is_module_object(&self, ident: &Ident) -> bool {
        let binding = binding_of(ident);
        self.module_param == Some(&binding) || self.aliases.contains(&binding)
    }

    /// Visits an expression whose value is only tested for truthiness: the
    /// module object may stand there, since both module objects are truthy.
    /// Its operands keep that position through `&&`, `||`, `??`, and the
    /// branches of `?:`.
    fn visit_test(&mut self, expr: &Expr) {
        match strip_parens(expr) {
            Expr::Ident(ident) if self.is_module_object(ident) => self.record(ident),
            Expr::Bin(bin)
                if matches!(
                    bin.op,
                    BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::NullishCoalescing
                ) =>
            {
                self.visit_test(&bin.left);
                self.visit_test(&bin.right);
            }
            Expr::Cond(cond) => {
                self.visit_test(&cond.test);
                self.visit_test(&cond.cons);
                self.visit_test(&cond.alt);
            }
            other => other.visit_with(self),
        }
    }

    /// Visits the initializer of an alias: the last operand of its `&&`
    /// chain is the module object or an alias, every other one a test.
    fn visit_alias_init(&mut self, expr: &Expr) {
        match strip_parens(expr) {
            Expr::Ident(ident) if self.is_module_object(ident) => self.record(ident),
            Expr::Bin(bin) if bin.op == BinaryOp::LogicalAnd => {
                self.visit_test(&bin.left);
                self.visit_alias_init(&bin.right);
            }
            other => {
                self.valid = false;
                other.visit_with(self);
            }
        }
    }

    /// `require("lib")`: the global `require` called directly with one
    /// string literal that is not a relative or absolute path, so the
    /// module's own `require` resolves it as the host's did.
    fn is_package_require(&self, call: &CallExpr) -> bool {
        let Some(callee) = ident_callee(call) else {
            return false;
        };
        if callee.sym != "require" || callee.ctxt.outer() != self.unresolved_mark {
            return false;
        }
        let [ExprOrSpread { spread: None, expr }] = call.args.as_slice() else {
            return false;
        };
        let Expr::Lit(Lit::Str(specifier)) = &**expr else {
            return false;
        };
        let Some(specifier) = specifier.value.as_str() else {
            return false;
        };
        !(specifier == "."
            || specifier == ".."
            || specifier.starts_with("./")
            || specifier.starts_with("../")
            || specifier.starts_with('/'))
    }

    fn reject_renamed_shorthand(&mut self, ident: &Ident) {
        let binding = binding_of(ident);
        if self
            .params
            .iter()
            .any(|(param, name)| *param == binding && ident.sym != *name)
        {
            self.valid = false;
        }
    }

    fn record(&mut self, ident: &Ident) {
        let binding = binding_of(ident);
        let Some((_, name)) = self.params.iter().find(|(param, _)| *param == binding) else {
            return;
        };
        if ident.span.lo.0 == 0 {
            self.valid = false;
            return;
        }
        if ident.sym != *name {
            self.renames.insert(
                (ident.span.lo.0, ident.span.hi.0),
                (ident.sym.clone(), name.clone()),
            );
        }
    }
}

struct ParamRenamer<'a> {
    renames: &'a HashMap<(u32, u32), (Atom, Atom)>,
}

impl VisitMut for ParamRenamer<'_> {
    fn visit_mut_ident(&mut self, ident: &mut Ident) {
        if let Some((old, new)) = self.renames.get(&(ident.span.lo.0, ident.span.hi.0)) {
            if ident.sym == *old {
                ident.sym = new.clone();
            }
        }
    }
}

struct CallRewriter<'a> {
    calls: &'a EagerCalls,
    ctxt: SyntaxContext,
}

impl VisitMut for CallRewriter<'_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if let Expr::Call(call) = expr {
            if let Some(filename) = self.calls.get(&(call.span.lo.0, call.span.hi.0)) {
                *expr = Expr::Call(CallExpr {
                    span: call.span,
                    ctxt: call.ctxt,
                    callee: Callee::Expr(Box::new(Expr::Ident(Ident::new(
                        "require".into(),
                        call.span,
                        self.ctxt,
                    )))),
                    args: vec![ExprOrSpread {
                        spread: None,
                        expr: Box::new(Expr::Lit(Lit::Str(Str {
                            span: call.span,
                            value: format!("{PLACEHOLDER_PREFIX}{filename}").into(),
                            raw: None,
                        }))),
                    }],
                    type_args: None,
                });
                return;
            }
        }
        expr.visit_mut_children_with(self);
    }
}
