//! CommonJS factories emitted as CommonJS modules, which ES modules import
//! and CommonJS modules require.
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
//! and a `require` in a bundled CommonJS module to a call of the factory
//! (`var dep = require_dep();`), anywhere in its body.
//!
//! A CommonJS module runs at its first `require` and returns the same
//! `module.exports` to every later one, as the factory's cached callable
//! does; Node registers the module before its body runs, so a cycle sees
//! the partial exports, as the factory's preset `mod` gives them. So
//! [`plan_eager_commonjs`] picks a set of factories that can all be emitted
//! as plain CommonJS modules. A call in a planned body becomes
//! `require("./dep.cjs")` at the same place, and a top-level
//! `var import_dep = __toESM(require_dep())` becomes
//! `import * as import_dep from "./dep.cjs"`, as `UnEsm` lowers any other
//! esbuild `__toESM` (`import_hoisting_eagerness` in
//! `docs/rewrite-assumptions.md`). Unpack lowers the declaration itself,
//! proving `__toESM` and the absence of barriers on the bundle, so the
//! decision does not depend on where the helper's declaration lands or what
//! the emitted module looks like to `UnEsm`. The emitted module is marked
//! ([`crate::unpacker::UnpackedModule::to_esm_namespace_imports`]), and
//! unpack reads each namespace import of it as the `__toESM` call it
//! replaced. The helper and the helpers only it used are dropped once
//! nothing calls it ([`drop_unused_to_esm_helpers`]).
//!
//! The set is the greatest one where each factory:
//!
//! - has a body that means the same as a module body (below);
//! - reads and writes no top-level binding of the bundle but factories of
//!   the set (it calls them);
//! - occurs only as a zero-argument call, each in the body of a factory of
//!   the set, at any depth, or as a top-level `__toESM` declaration that
//!   may become an import, and at least once.
//!
//! A factory on a cycle of such calls, a call of itself included, keeps
//! its cached callable too. Node runs a cycle of CommonJS modules as the
//! factories do, but the modules later convert to ESM, where a member that
//! reads another one's partial exports meets bindings not yet initialized.
//!
//! Any other occurrence keeps the factory a cached callable, and then the
//! factories that call it or that it calls too: a call in a function of an
//! ES module or of an `__esm` initializer, a call with arguments, an
//! `export { require_dep as a }` to another chunk, or a top-level call in
//! any other form. A `require` there would stay in an ES module and throw.
//!
//! A top-level declaration becomes an import only when that is certain: the
//! wrapper is esbuild's one-argument `__toESM` (the `isNodeMode` form keeps
//! its call), the declarator's binding has one declaration and is never
//! written, and no statement before it is a hoisting barrier or calls code
//! that may observe the module running early ([`Hoisting`]). The
//! declarator may share its declaration with others, as when a minifier
//! merges neighbouring declarations (`var a = 1, import_dep =
//! __toESM(require_dep()), b = f(import_dep)`): the rules before UnEsm split
//! it into one declaration per declarator, so each declarator before it
//! counts as a statement before it. Whichever module the declaration lands
//! in, what precedes it there is imports, statements that preceded it in
//! the bundle, in bundle order, and declarations unpack synthesizes (a
//! demoted factory, a namespace object and its `Object.defineProperty`
//! calls), so the bundle statements before it decide. A call of a function
//! the bundle declares at top level, or of esbuild's `__export`, is no
//! barrier, even when unpack moves the function into another module
//! ([`HoistableCallees`]); a call through any other top-level binding is
//! one ([`first_unproven_position`]).
//!
//! A factory ran in the bundle's strict mode, and a module is sloppy unless
//! its prologue says otherwise: an emitted module starts with `"use
//! strict"` when the bundle has top-level ES module syntax or a `"use
//! strict"` prologue ([`runs_strict`]), unless its own prologue has one.
//!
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
//! use of `require`, keeps the factory.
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
use crate::rules::helper_matcher::removable_without_remaining_refs;
use crate::rules::{
    esbuild_import_helpers, first_hoisting_barrier_declarator, EsbuildImportHelpers,
};
use crate::unpacker::{
    has_use_strict_directive, stmts_have_function_level_return,
    stmts_have_function_level_special_bindings, use_strict_directive, BindingId,
};
use crate::utils::paren::strip_parens;

use super::factories::Factory;
use super::lazy_import::{binding_of, NAMESPACE_IMPORT_PREFIX, PLACEHOLDER_PREFIX};

/// Names a CommonJS module body gets from its wrapper or reads as globals.
const MODULE_SCOPE_NAMES: [&str; 5] = ["exports", "module", "require", "__filename", "__dirname"];

/// Factories to emit as plain CommonJS modules, by binding.
#[derive(Default)]
pub(super) struct EagerCommonJsPlan {
    factories: HashMap<BindingId, EagerFactory>,
    /// The factories ran in strict code: the bundle has top-level ES module
    /// syntax or a `"use strict"` prologue.
    strict: bool,
    /// The proven `__toESM` helpers and the bindings only proven helpers
    /// use, when a declaration becomes a namespace import: what may be left
    /// unused once those declarations no longer call `__toESM`
    /// ([`drop_unused_to_esm_helpers`]).
    to_esm_helpers: HashSet<BindingId>,
}

struct EagerFactory {
    /// Spans of every call, `require_dep()`, with what it becomes.
    calls: Vec<((u32, u32), EagerCall)>,
    /// Parameter references in the body to rename to `exports` or `module`,
    /// by identifier span.
    renames: HashMap<(u32, u32), (Atom, Atom)>,
}

/// What a call of a planned factory becomes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum EagerCall {
    /// `require("./dep.cjs")` in place of the call: a call in a planned
    /// factory body.
    Require,
    /// `import * as import_dep from "./dep.cjs"` in place of the top-level
    /// declaration `var import_dep = __toESM(require_dep())` holding the
    /// call.
    NamespaceImport,
}

/// The calls to rewrite, by span, with the filename each one requires.
pub(super) type EagerCalls = HashMap<(u32, u32), (String, EagerCall)>;

/// What a factory body reaches outside itself: the top-level bindings it
/// references, and whether it writes one.
pub(super) struct FactoryReach<'a> {
    pub(super) references: &'a HashSet<BindingId>,
    pub(super) writes: bool,
}

impl EagerCommonJsPlan {
    /// The spans of a planned factory's calls, with what each becomes.
    pub(super) fn calls(&self, binding: &BindingId) -> Option<&[((u32, u32), EagerCall)]> {
        self.factories
            .get(binding)
            .map(|factory| factory.calls.as_slice())
    }

    /// The factory body as a module body: the parameters take the names the
    /// CommonJS wrapper gives them, and a body that ran in strict code
    /// starts with `"use strict"` unless its own prologue has it.
    pub(super) fn module_body(&self, binding: &BindingId, mut stmts: Vec<Stmt>) -> Vec<Stmt> {
        if let Some(factory) = self.factories.get(binding) {
            let mut renamer = ParamRenamer {
                renames: &factory.renames,
            };
            for stmt in &mut stmts {
                stmt.visit_mut_with(&mut renamer);
            }
            if self.strict && !has_use_strict_directive(&stmts) {
                stmts.insert(0, use_strict_directive());
            }
        }
        stmts
    }
}

/// Find the CommonJS factories of a bundle whose resolved AST is
/// `analysis_module` that can all be emitted as CommonJS modules: the
/// greatest set whose every factory has a module body, reaches no top-level
/// binding but factories of the set, and is called only from bodies of the
/// set or by a `__toESM` declaration that becomes an import. `reach` gives
/// each factory's [`FactoryReach`].
pub(super) fn plan_eager_commonjs(
    analysis_module: &Module,
    factories: &[Factory],
    commonjs_helper_syms: &HashSet<Atom>,
    reach: &HashMap<BindingId, FactoryReach<'_>>,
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

    // The top-level `__toESM` declarators that may become imports, by call
    // span. Positions are `(item, declarator)`: the rules before UnEsm split
    // a declaration into one per declarator, so a declarator before the call
    // in the same declaration is a statement before it there.
    let helpers = esbuild_import_helpers(analysis_module, unresolved_mark);
    let uses = BindingUseIndex::collect(analysis_module);
    let hoisting = Hoisting::of(analysis_module, unresolved_mark, &helpers, &uses);
    let (to_esm, to_esm_dependencies) = (helpers.to_esm, helpers.dependencies);
    let lowered: HashSet<(u32, u32)> = candidates
        .iter()
        .filter(|candidate| {
            let factory = commonjs_factories[&candidate.factory];
            factory.analysis_item_and_declarator() < candidate.position
                && hoisting.allows_import_at(candidate.position)
                && to_esm.contains(&candidate.helper)
                && uses.has_single_declaration(&candidate.binding)
                && !uses.has_direct_write(&candidate.binding)
        })
        .map(|candidate| candidate.call)
        .collect();
    if lowered.is_empty() {
        return EagerCommonJsPlan::default();
    }

    let sites = CallSites::collect(body, &commonjs_factories);
    let mut renames: HashMap<BindingId, HashMap<(u32, u32), (Atom, Atom)>> = commonjs_factories
        .iter()
        // A factory nothing calls stays as it was.
        .filter(|(binding, _)| {
            !sites.other_uses.contains(**binding) && sites.calls.contains_key(**binding)
        })
        .filter(|(binding, _)| {
            reach.get(**binding).is_some_and(|reach| {
                !reach.writes
                    && reach
                        .references
                        .iter()
                        .all(|reference| commonjs_factories.contains_key(reference))
            })
        })
        .filter_map(|(binding, factory)| {
            let (item, declarator) = factory.analysis_item_and_declarator();
            let renames = module_body_renames(&body[item], declarator, unresolved_mark)?;
            Some(((*binding).clone(), renames))
        })
        .collect();

    // A factory on a cycle of calls keeps its cached callable: its module
    // would convert to ESM, where a member of the cycle that reads another
    // one's partial exports meets bindings not yet initialized.
    let cyclic = sites.cyclic();
    // The greatest fixed point: drop a factory whose body references one
    // outside the set or that is called from outside it, until none is.
    let mut planned: HashSet<BindingId> = renames
        .keys()
        .filter(|binding| !cyclic.contains(*binding))
        .cloned()
        .collect();
    loop {
        let dropped: Vec<BindingId> = planned
            .iter()
            .filter(|binding| {
                let references_outside = reach[*binding]
                    .references
                    .iter()
                    .any(|reference| !planned.contains(reference));
                let called_outside = sites.calls.get(*binding).is_some_and(|calls| {
                    calls.iter().any(|(span, caller)| match caller {
                        Caller::Factory(caller) => !planned.contains(caller),
                        Caller::TopLevel => !lowered.contains(span),
                        Caller::Function => true,
                    })
                });
                references_outside || called_outside
            })
            .cloned()
            .collect();
        if dropped.is_empty() {
            break;
        }
        for binding in &dropped {
            planned.remove(binding);
        }
    }

    let factories: HashMap<BindingId, EagerFactory> = planned
        .into_iter()
        .map(|binding| {
            // A top-level call left in a planned factory is a lowered
            // declaration's.
            let calls = sites
                .calls
                .get(&binding)
                .map(|calls| {
                    calls
                        .iter()
                        .map(|(span, caller)| match caller {
                            Caller::TopLevel => (*span, EagerCall::NamespaceImport),
                            _ => (*span, EagerCall::Require),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let renames = renames.remove(&binding).unwrap_or_default();
            (binding, EagerFactory { calls, renames })
        })
        .collect();
    let imports = factories.values().any(|factory| {
        factory
            .calls
            .iter()
            .any(|(_, kind)| *kind == EagerCall::NamespaceImport)
    });
    EagerCommonJsPlan {
        factories,
        strict: runs_strict(body),
        to_esm_helpers: if imports {
            let object_reads = object_member_aliases_read_by(body, &to_esm, unresolved_mark);
            to_esm
                .into_iter()
                .chain(to_esm_dependencies)
                .chain(object_reads)
                .collect()
        } else {
            HashSet::default()
        },
    }
}

/// The top-level `alias = Object.name` declarators (`var __create =
/// Object.create`) whose binding the declarator of a helper in `helpers`
/// reads.
fn object_member_aliases_read_by(
    body: &[ModuleItem],
    helpers: &HashSet<BindingId>,
    unresolved_mark: Mark,
) -> HashSet<BindingId> {
    let declarators = || {
        body.iter()
            .filter_map(|item| match item {
                ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => Some(var),
                _ => None,
            })
            .flat_map(|var| &var.decls)
            .filter_map(
                |declarator| match (&declarator.name, declarator.init.as_deref()) {
                    (Pat::Ident(binding), Some(init)) => Some((binding_of(&binding.id), init)),
                    _ => None,
                },
            )
    };
    let aliases: HashSet<BindingId> = declarators()
        .filter(|(_, init)| {
            let Expr::Member(MemberExpr {
                obj,
                prop: MemberProp::Ident(_),
                ..
            }) = strip_parens(init)
            else {
                return false;
            };
            matches!(strip_parens(obj), Expr::Ident(object)
                if object.sym == "Object" && object.ctxt.outer() == unresolved_mark)
        })
        .map(|(binding, _)| binding)
        .collect();
    let mut reads = ReadsOf {
        targets: &aliases,
        found: HashSet::default(),
    };
    for (binding, init) in declarators() {
        if helpers.contains(&binding) {
            init.visit_with(&mut reads);
        }
    }
    reads.found
}

/// The bindings of `targets` an expression reads.
struct ReadsOf<'a> {
    targets: &'a HashSet<BindingId>,
    found: HashSet<BindingId>,
}

impl Visit for ReadsOf<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        let binding = binding_of(ident);
        if self.targets.contains(&binding) {
            self.found.insert(binding);
        }
    }
}

/// Remove the declarators of the plan's `__toESM` helpers and their
/// dependencies that nothing references any more, from the entry items
/// (`source_items` and the resolved `analysis_items`, item for item).
/// `references` holds the top-level bindings the factory bodies reference.
/// A helper still referenced keeps the helpers it references. Returns the
/// indices of the items removed whole, in order.
pub(super) fn drop_unused_to_esm_helpers(
    plan: &EagerCommonJsPlan,
    source_items: &mut Vec<ModuleItem>,
    analysis_items: &mut Vec<ModuleItem>,
    references: &HashSet<BindingId>,
) -> Vec<usize> {
    // Only variable declarators go; a helper declared as a function keeps
    // the helpers it references.
    let declarators: HashSet<BindingId> = analysis_items
        .iter()
        .filter_map(|item| match item {
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => Some(var),
            _ => None,
        })
        .flat_map(|var| &var.decls)
        .filter_map(|declarator| match &declarator.name {
            Pat::Ident(binding) => Some(binding_of(&binding.id)),
            _ => None,
        })
        .collect();
    let candidates: HashSet<BindingId> = plan
        .to_esm_helpers
        .iter()
        .filter(|helper| declarators.contains(*helper) && !references.contains(*helper))
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    let removable = removable_without_remaining_refs(&*analysis_items, &candidates);
    if removable.is_empty() {
        return Vec::new();
    }
    let mut removed_items = Vec::new();
    for (index, (source, analysis)) in source_items
        .iter_mut()
        .zip(analysis_items.iter_mut())
        .enumerate()
    {
        let (
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(source))),
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(analysis))),
        ) = (source, analysis)
        else {
            continue;
        };
        if source.decls.len() != analysis.decls.len() {
            continue;
        }
        let keep: Vec<bool> = analysis
            .decls
            .iter()
            .map(|declarator| {
                !matches!(&declarator.name, Pat::Ident(binding)
                    if removable.contains(&binding_of(&binding.id)))
            })
            .collect();
        let mut kept = keep.iter();
        source.decls.retain(|_| *kept.next().unwrap_or(&true));
        let mut kept = keep.iter();
        analysis.decls.retain(|_| *kept.next().unwrap_or(&true));
        if analysis.decls.is_empty() {
            removed_items.push(index);
        }
    }
    for index in removed_items.iter().rev() {
        source_items.remove(*index);
        analysis_items.remove(*index);
    }
    removed_items
}

/// Whether code at the top level of the bundle (a module, or the body of
/// the IIFE unpack unwrapped) is strict: the bundle has an import or export
/// declaration, or a `"use strict"` prologue. An ES module bundle with
/// neither reads as a script and counts as sloppy.
fn runs_strict(body: &[ModuleItem]) -> bool {
    if body
        .iter()
        .any(|item| matches!(item, ModuleItem::ModuleDecl(_)))
    {
        return true;
    }
    let prologue: Vec<Stmt> = body
        .iter()
        .map_while(|item| match item {
            ModuleItem::Stmt(stmt @ Stmt::Expr(ExprStmt { expr, .. }))
                if matches!(&**expr, Expr::Lit(Lit::Str(_))) =>
            {
                Some(stmt.clone())
            }
            _ => None,
        })
        .collect();
    has_use_strict_directive(&prologue)
}

/// Where a factory is called from.
enum Caller {
    /// The body of a CommonJS factory, at any depth.
    Factory(BindingId),
    /// Top-level code outside every function.
    TopLevel,
    /// A function outside every CommonJS factory: an ES module function or
    /// an `__esm` initializer.
    Function,
}

/// Every occurrence of a CommonJS factory binding but its declaration.
struct CallSites<'a> {
    factories: &'a HashMap<&'a BindingId, &'a Factory>,
    /// The CommonJS factory whose body the walk is in.
    current: Option<BindingId>,
    /// Functions entered outside every CommonJS factory body.
    depth: usize,
    /// Each zero-argument call of a factory, by factory, with its caller.
    calls: HashMap<BindingId, Vec<((u32, u32), Caller)>>,
    /// Factories that occur other than as a zero-argument call: passed,
    /// stored, exported, or called with arguments.
    other_uses: HashSet<BindingId>,
}

impl<'a> CallSites<'a> {
    fn collect(body: &[ModuleItem], factories: &'a HashMap<&'a BindingId, &'a Factory>) -> Self {
        let declarations: HashMap<(usize, usize), &BindingId> = factories
            .iter()
            .map(|(binding, factory)| (factory.analysis_item_and_declarator(), *binding))
            .collect();
        let mut sites = Self {
            factories,
            current: None,
            depth: 0,
            calls: HashMap::default(),
            other_uses: HashSet::default(),
        };
        for (index, item) in body.iter().enumerate() {
            let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
                item.visit_with(&mut sites);
                continue;
            };
            for (declarator_index, declarator) in var.decls.iter().enumerate() {
                let Some(binding) = declarations.get(&(index, declarator_index)) else {
                    declarator.visit_with(&mut sites);
                    continue;
                };
                // The factory's own name and its helper are no use of a
                // factory; its function is its body.
                sites.current = Some((*binding).clone());
                if let Some(Expr::Call(init)) = declarator.init.as_deref().map(strip_parens) {
                    init.args.visit_with(&mut sites);
                }
                sites.current = None;
            }
        }
        sites
    }

    /// The factories that a chain of calls from their own body reaches
    /// again, a call of itself included.
    fn cyclic(&self) -> HashSet<BindingId> {
        let mut callees: HashMap<&BindingId, Vec<&BindingId>> = HashMap::default();
        for (callee, calls) in &self.calls {
            for (_, caller) in calls {
                if let Caller::Factory(caller) = caller {
                    callees.entry(caller).or_default().push(callee);
                }
            }
        }
        callees
            .keys()
            .filter(|start| {
                let mut seen: HashSet<&BindingId> = HashSet::default();
                let mut stack: Vec<&BindingId> = callees[*start].clone();
                while let Some(next) = stack.pop() {
                    if next == **start {
                        return true;
                    }
                    if seen.insert(next) {
                        stack.extend(callees.get(next).into_iter().flatten().copied());
                    }
                }
                false
            })
            .map(|binding| (*binding).clone())
            .collect()
    }

    fn caller(&self) -> Caller {
        match &self.current {
            Some(factory) => Caller::Factory(factory.clone()),
            None if self.depth == 0 => Caller::TopLevel,
            None => Caller::Function,
        }
    }
}

impl Visit for CallSites<'_> {
    fn visit_function(&mut self, function: &Function) {
        self.depth += 1;
        function.visit_children_with(self);
        self.depth -= 1;
    }

    fn visit_arrow_expr(&mut self, arrow: &ArrowExpr) {
        self.depth += 1;
        arrow.visit_children_with(self);
        self.depth -= 1;
    }

    fn visit_class(&mut self, class: &Class) {
        self.depth += 1;
        class.visit_children_with(self);
        self.depth -= 1;
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Some(callee) = ident_callee(call) {
            let binding = binding_of(callee);
            if self.factories.contains_key(&binding) && call.args.is_empty() && call.span.lo.0 != 0
            {
                let caller = self.caller();
                self.calls
                    .entry(binding)
                    .or_default()
                    .push(((call.span.lo.0, call.span.hi.0), caller));
                return;
            }
        }
        call.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        let binding = binding_of(ident);
        if self.factories.contains_key(&binding) {
            self.other_uses.insert(binding);
        }
    }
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

/// [`rewrite_eager_calls`] in the unresolved body of a planned factory.
pub(super) fn rewrite_eager_calls_in_body(stmts: &mut [Stmt], calls: &EagerCalls) {
    let mut rewriter = CallRewriter {
        calls,
        ctxt: SyntaxContext::empty(),
    };
    for stmt in stmts {
        stmt.visit_mut_with(&mut rewriter);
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

/// Where in the bundle a namespace import may take the place of a
/// top-level declaration. An import runs before every statement of its
/// module, so the statements of the bundle before the declaration must not
/// observe the module it imports running early.
struct Hoisting {
    /// The first hoisting barrier in the bundle as `UnEsm` reads one: a
    /// write of a global, a require that stays a call, or a discarded call
    /// through a binding of an import of the bundle
    /// ([`first_hoisting_barrier_declarator`]).
    first_barrier: Option<(usize, usize)>,
    /// The first statement that calls code which may observe the import's
    /// module ([`first_unproven_position`]).
    first_unproven: Option<(usize, usize)>,
}

impl Hoisting {
    fn of(
        analysis_module: &Module,
        unresolved_mark: Mark,
        helpers: &EsbuildImportHelpers,
        uses: &BindingUseIndex,
    ) -> Self {
        let callees = HoistableCallees::of(&analysis_module.body, helpers, uses);
        Self {
            first_barrier: first_hoisting_barrier_declarator(
                analysis_module,
                unresolved_mark,
                false,
            ),
            first_unproven: first_unproven_position(
                &analysis_module.body,
                unresolved_mark,
                &callees,
            ),
        }
    }

    /// Whether the declarator at `(item, declarator)` may become an import.
    fn allows_import_at(&self, position: (usize, usize)) -> bool {
        self.first_barrier.is_none_or(|barrier| barrier > position)
            && self
                .first_unproven
                .is_none_or(|unproven| unproven >= position)
    }
}

/// The top-level bindings a statement before an import may call:
///
/// - a getter-map helper proven by its body (esbuild's `__export(ns, {
///   name: () => x })`): it defines getters on a namespace object and calls
///   nothing;
/// - a function the bundle declares at top level, by a function
///   declaration or a declarator initialized with a function or an arrow,
///   declared once and never written: `init()`, `register("x", f)`.
///
/// A call of such a function hoists past as a call of a local helper does
/// (`import_hoisting_eagerness`): esbuild writes `__toESM(require_x())`
/// for an `import` of the source, which ESM ran before that call when both
/// sat in one source module. Unpack may move the function into another
/// emitted module; the call then goes through an import, and the
/// assumption covers it the same way.
struct HoistableCallees(HashSet<BindingId>);

impl HoistableCallees {
    fn of(body: &[ModuleItem], helpers: &EsbuildImportHelpers, uses: &BindingUseIndex) -> Self {
        let mut callees: HashSet<BindingId> = helpers.getter_maps.iter().cloned().collect();
        for item in body {
            let decl = match item {
                ModuleItem::Stmt(Stmt::Decl(decl))
                | ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl { decl, .. })) => decl,
                _ => continue,
            };
            match decl {
                Decl::Fn(function) => {
                    callees.insert(binding_of(&function.ident));
                }
                Decl::Var(var) => callees.extend(var.decls.iter().filter_map(|declarator| {
                    let Pat::Ident(binding) = &declarator.name else {
                        return None;
                    };
                    matches!(
                        declarator.init.as_deref().map(strip_parens),
                        Some(Expr::Fn(_) | Expr::Arrow(_))
                    )
                    .then(|| binding_of(&binding.id))
                })),
                _ => {}
            }
        }
        callees.retain(|binding| {
            uses.has_single_declaration(binding) && !uses.has_direct_write(binding)
        });
        Self(callees)
    }

    /// Whether `callee` is one of the bindings, called directly.
    fn admits(&self, callee: &Expr) -> bool {
        matches!(strip_parens(callee), Expr::Ident(ident) if self.0.contains(&binding_of(ident)))
    }
}

/// The `(item, declarator)` position of the first statement that could
/// observe a module imported after it run early, with each variable
/// declaration read per declarator.
///
/// The barriers `UnEsm` finds are [`Hoisting::first_barrier`]. Besides
/// them, a statement that calls through a top-level binding may run code
/// that reads what the import's module sets up, or sets up what it reads:
/// a call through a `__toESM` binding (`import_x.default.extend(plugin)`)
/// or another required one, a method of a top-level object
/// (`registry.add(f)`, `list.push(f)`, whatever the object), or any
/// callee but a [`HoistableCallees`] binding called directly. The rules
/// before UnEsm split sequences into statements, so a call in any element
/// of a sequence but the last (`var value = (setup(), 1)`) counts as a
/// statement's call, and they split a declaration into one per declarator,
/// so each declarator stands alone.
///
/// So this accepts function and class declarations, imports and export
/// lists, declarators that make no such call in a sequence prefix, and
/// other statements that make none outside nested functions and classes:
/// `(function () { … })()`, `Object.freeze(value)`, `__export(ns, { … })`,
/// and `init()` pass.
fn first_unproven_position(
    body: &[ModuleItem],
    unresolved_mark: Mark,
    callees: &HoistableCallees,
) -> Option<(usize, usize)> {
    body.iter().enumerate().find_map(|(index, item)| {
        Some((index, unproven_declarator(item, unresolved_mark, callees)?))
    })
}

/// The first declarator of a variable declaration `item`, or 0 for any other
/// statement, that [`first_unproven_position`] does not accept.
fn unproven_declarator(
    item: &ModuleItem,
    unresolved_mark: Mark,
    callees: &HoistableCallees,
) -> Option<usize> {
    let mut calls = TopLevelCalls {
        unresolved_mark,
        callees,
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

/// Finds a call through a top-level binding, other than one of `callees`
/// called directly, that runs at module evaluation: any call with
/// `every_call`, else one in a sequence prefix.
struct TopLevelCalls<'a> {
    unresolved_mark: Mark,
    callees: &'a HoistableCallees,
    every_call: bool,
    found: bool,
}

impl Visit for TopLevelCalls<'_> {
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
                if !self.callees.admits(callee) {
                    let mut names = TopLevelNames {
                        unresolved_mark: self.unresolved_mark,
                        found: false,
                    };
                    callee.visit_with(&mut names);
                    self.found |= names.found;
                }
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

impl CallRewriter<'_> {
    /// The planned call `call` holds: itself, or for `__toESM(call)` of a
    /// call that becomes a namespace import, its argument.
    fn planned<'c>(&self, call: &'c CallExpr) -> Option<(&'c CallExpr, &str, EagerCall)> {
        let span = |call: &CallExpr| (call.span.lo.0, call.span.hi.0);
        if let Some((filename, EagerCall::Require)) = self.calls.get(&span(call)) {
            return Some((call, filename, EagerCall::Require));
        }
        let [ExprOrSpread { spread: None, expr }] = call.args.as_slice() else {
            return None;
        };
        let Expr::Call(argument) = strip_parens(expr) else {
            return None;
        };
        match self.calls.get(&span(argument)) {
            Some((filename, EagerCall::NamespaceImport)) => {
                Some((argument, filename, EagerCall::NamespaceImport))
            }
            _ => None,
        }
    }
}

impl VisitMut for CallRewriter<'_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if let Expr::Call(call) = expr {
            if let Some((planned, filename, kind)) = self.planned(call) {
                let prefix = match kind {
                    EagerCall::Require => PLACEHOLDER_PREFIX,
                    EagerCall::NamespaceImport => NAMESPACE_IMPORT_PREFIX,
                };
                *expr = Expr::Call(CallExpr {
                    span: planned.span,
                    ctxt: planned.ctxt,
                    callee: Callee::Expr(Box::new(Expr::Ident(Ident::new(
                        "require".into(),
                        planned.span,
                        self.ctxt,
                    )))),
                    args: vec![ExprOrSpread {
                        spread: None,
                        expr: Box::new(Expr::Lit(Lit::Str(Str {
                            span: planned.span,
                            value: format!("{prefix}{filename}").into(),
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

#[cfg(test)]
mod tests {
    use swc_core::common::{sync::Lrc, SourceMap};

    use super::*;

    fn strict(source: &str) -> bool {
        let module =
            crate::driver::io::parse_js(source, "bundle.js", Lrc::new(SourceMap::default()))
                .expect("the source parses");
        runs_strict(&module.body)
    }

    #[test]
    fn top_level_module_syntax_or_a_strict_prologue_makes_the_bundle_strict() {
        assert!(strict("var a = 1; export { a };"));
        assert!(strict("import 'side';"));
        assert!(strict("'use strict'; var a = 1;"));
        assert!(strict("'other'; \"use strict\"; var a = 1;"));
        assert!(!strict("var a = 1;"));
        // A string after the prologue is no directive.
        assert!(!strict("var a = 1; 'use strict';"));
    }

    /// The first statement of `source`'s tail, after the declarations
    /// `PRELUDE` gives, that [`first_unproven_position`] does not accept.
    fn first_unproven(source: &str) -> Option<(usize, usize)> {
        const PRELUDE: &str = r#"var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
function init() {}
var register = (name) => name;
var later = () => 1; later = () => 2;
var registry = { items: [], add(item) { this.items.push(item); } };
var lib = make();
var ns = {};
"#;
        let prelude = 9;
        swc_core::common::GLOBALS.set(&Default::default(), || {
            let mut module = crate::driver::io::parse_js(
                &format!("{PRELUDE}{source}"),
                "bundle.js",
                Lrc::new(SourceMap::default()),
            )
            .expect("the source parses");
            let unresolved_mark = Mark::new();
            module.visit_mut_with(&mut swc_core::ecma::transforms::base::resolver(
                unresolved_mark,
                Mark::new(),
                false,
            ));
            let helpers = esbuild_import_helpers(&module, unresolved_mark);
            let uses = BindingUseIndex::collect(&module);
            let callees = HoistableCallees::of(&module.body, &helpers, &uses);
            first_unproven_position(&module.body, unresolved_mark, &callees)
                .map(|(index, declarator)| (index - prelude, declarator))
        })
    }

    #[test]
    fn calls_of_bundle_functions_and_export_helpers_may_precede_an_import() {
        assert_eq!(
            first_unproven("init(); register('x'); var a = (init(), 1);"),
            None
        );
        assert_eq!(first_unproven("__export(ns, { a: () => a });"), None);
        assert_eq!(first_unproven("Object.freeze(ns);"), None);
    }

    #[test]
    fn calls_through_other_top_level_bindings_may_not_precede_an_import() {
        // `lib` holds a call's result, as a `__toESM` binding does.
        assert_eq!(
            first_unproven("init(); lib.default.extend(1);"),
            Some((1, 0))
        );
        assert_eq!(first_unproven("registry.add(1);"), Some((0, 0)));
        assert_eq!(first_unproven("registry.items.push(1);"), Some((0, 0)));
        // A function written after its declaration may be anything.
        assert_eq!(first_unproven("later();"), Some((0, 0)));
        // Only a direct call: `init.call()` reads a member of it.
        assert_eq!(first_unproven("init.call(null);"), Some((0, 0)));
        assert_eq!(first_unproven("var a = 1, b = (lib(), 2);"), Some((0, 1)));
    }
}
