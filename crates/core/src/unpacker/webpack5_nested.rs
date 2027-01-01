//! Webpack 5 bundles inside a webpack factory.
//!
//! A package published as a webpack UMD library and bundled again keeps its
//! own bootstrap: the outer build folds the UMD wrapper to
//! `module.exports = (function () { var table = {…}; …; return …, r(5); })()`
//! (producer `webpack@5.111.1` `output.library.type: "umd"`, bundled by
//! `webpack@5.111.1`, both with Terser). The factory then holds a whole module
//! table. [`split_nested_bundles`] extracts that table into modules below the
//! factory's name and leaves `module.exports = require("./<name>/<entry>")`.
//!
//! The split happens only when the bootstrap's value is exactly its entry
//! module's exports, and every table factory still means the same outside the
//! bootstrap (see [`split_factory`]). Otherwise the factory stays whole.

use swc_core::atoms::Atom;
use swc_core::common::{sync::Lrc, Mark, SourceMap, Spanned, SyntaxContext, DUMMY_SP, GLOBALS};
use swc_core::ecma::ast::{
    AssignExpr, AssignOp, AssignTarget, CallExpr, Callee, Decl, Expr, ExprOrSpread, ExprStmt,
    FunctionBody, Ident, Lit, MemberExpr, Module, ModuleItem, ObjectLit, Pat, SimpleAssignTarget,
    Stmt, Str, VarDecl, VarDeclarator,
};
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::analysis::binding_uses::BindingUseIndex;
use crate::collections::{HashMap, HashSet};
use crate::driver::{filename_case_key, sanitize_relative_path};
use crate::module_path::{relative_import_specifier, resolve_relative_specifier};
use crate::unpacker::webpack5::{
    extract_iife_body, extract_modules_from_container, extract_webpack5_startup_region,
    extract_webpack_modules_container, module_id_literal, plan_webpack_require_fn,
    ExtractedWebpack5Modules, RequireFnPlan,
};
use crate::unpacker::{
    has_use_strict_directive, module_runs_strict, resolve_prepared_module, BindingId,
    DetectedBundle, PreparedModuleAst, UnpackedModule,
};
use crate::utils::matchers::static_member_prop_name;
use crate::utils::paren::{strip_parens, strip_parens_mut};

/// Split every prepared factory of `detected` that holds a nested webpack 5
/// bundle. The extracted modules follow their factory and are searched too.
pub(super) fn split_nested_bundles(
    mut detected: DetectedBundle,
    cm: &Lrc<SourceMap>,
) -> DetectedBundle {
    let span = tracing::info_span!("webpack5: split nested bundles");
    let _enter = span.enter();
    let mut taken: Option<HashSet<String>> = None;
    let mut index = 0;
    while index < detected.result.modules.len() {
        let parent = &detected.result.modules[index];
        let nested = detected.prepared[index].as_mut().and_then(|prepared| {
            let site = find_bootstrap(&prepared.module)?;
            let taken = taken.get_or_insert_with(|| {
                detected
                    .result
                    .modules
                    .iter()
                    .map(|module| filename_case_key(&module.filename))
                    .collect()
            });
            let absent = detected.webpack_absent_string_ids.get(&parent.filename);
            split_factory(prepared, site, parent, absent, taken, cm)
        });
        index += 1;
        let Some(nested) = nested else {
            continue;
        };
        if let Some(taken) = &mut taken {
            taken.extend(
                nested
                    .modules
                    .iter()
                    .map(|module| filename_case_key(&module.filename)),
            );
        }
        detected
            .webpack_numeric_module_ids
            .extend(nested.numeric_module_ids);
        detected
            .webpack_absent_string_ids
            .extend(nested.absent_string_ids);
        detected.result.modules.splice(index..index, nested.modules);
        detected.prepared.splice(index..index, nested.prepared);
    }
    detected
}

/// Where a factory assigns a bootstrap IIFE to `module.exports`: a top-level
/// statement, or one element of its comma sequence (a UMD wrapper's unused
/// root argument comes first: `self, module.exports = …`).
#[derive(Clone, Copy)]
struct BootstrapSite {
    item: usize,
    element: Option<usize>,
}

impl BootstrapSite {
    fn value(self, module: &Module) -> Option<&Expr> {
        self.assignment(module).map(|assign| &*assign.right)
    }

    /// Whether the assigned `module` is the factory's parameter, in a module
    /// resolved with `unresolved_ctxt`, and not a local of that name.
    fn assigns_factory_module(self, module: &Module, unresolved_ctxt: SyntaxContext) -> bool {
        self.assignment(module).is_some_and(|assign| {
            matches!(&assign.left, AssignTarget::Simple(SimpleAssignTarget::Member(member))
                if matches!(&*member.obj, Expr::Ident(object) if object.ctxt == unresolved_ctxt))
        })
    }

    fn assignment(self, module: &Module) -> Option<&AssignExpr> {
        let ModuleItem::Stmt(Stmt::Expr(ExprStmt { expr, .. })) = module.body.get(self.item)?
        else {
            return None;
        };
        let expr = match (self.element, strip_parens(expr)) {
            (None, expr) => expr,
            (Some(element), Expr::Seq(seq)) => strip_parens(seq.exprs.get(element)?),
            _ => return None,
        };
        match expr {
            Expr::Assign(assign) if assigns_module_exports(assign) => Some(assign),
            _ => None,
        }
    }

    fn value_mut(self, module: &mut Module) -> Option<&mut Box<Expr>> {
        let ModuleItem::Stmt(Stmt::Expr(ExprStmt { expr, .. })) = module.body.get_mut(self.item)?
        else {
            return None;
        };
        let expr = match (self.element, strip_parens_mut(expr)) {
            (None, expr) => expr,
            (Some(element), Expr::Seq(seq)) => strip_parens_mut(seq.exprs.get_mut(element)?),
            _ => return None,
        };
        match expr {
            Expr::Assign(assign) if assigns_module_exports(assign) => Some(&mut assign.right),
            _ => None,
        }
    }
}

fn assigns_module_exports(assign: &AssignExpr) -> bool {
    assign.op == AssignOp::Assign
        && matches!(
            &assign.left,
            AssignTarget::Simple(SimpleAssignTarget::Member(MemberExpr { obj, prop, .. }))
                if static_member_prop_name(prop) == Some("exports")
                    && matches!(&**obj, Expr::Ident(object) if object.sym == *"module")
        )
}

/// The first site whose IIFE declares a table of webpack factories. This only
/// looks at the shape; [`split_factory`] proves the rest.
fn find_bootstrap(module: &Module) -> Option<BootstrapSite> {
    module.body.iter().enumerate().find_map(|(item, node)| {
        let ModuleItem::Stmt(Stmt::Expr(ExprStmt { expr, .. })) = node else {
            return None;
        };
        let elements = match strip_parens(expr) {
            Expr::Seq(seq) => (0..seq.exprs.len()).map(Some).collect(),
            _ => vec![None],
        };
        elements
            .into_iter()
            .map(|element| BootstrapSite { item, element })
            .find(|site| {
                site.value(module)
                    .and_then(extract_iife_body)
                    .is_some_and(|body| table_declaration(&body.stmts).is_some())
            })
    })
}

fn table_declaration(stmts: &[Stmt]) -> Option<(&VarDecl, Atom)> {
    stmts.iter().find_map(|stmt| {
        let Stmt::Decl(Decl::Var(var)) = stmt else {
            return None;
        };
        let (_, table) = extract_webpack_modules_container(var, false)?;
        Some((&**var, table))
    })
}

struct NestedModules {
    modules: Vec<UnpackedModule>,
    prepared: Vec<Option<PreparedModuleAst>>,
    numeric_module_ids: HashMap<String, f64>,
    absent_string_ids: HashMap<String, HashSet<String>>,
}

/// Extract the bundle at `site`, or leave the factory unchanged when:
///
/// - the bootstrap is not webpack's, or returns anything but its entry
///   module's exports ([`nested_entry_id`]);
/// - a table factory reads a binding of the bootstrap, or the outer factory's
///   own `module`, `exports`, or `require`;
/// - a table factory reads an outer binding that cannot be loaded again in its
///   own file ([`provided_binding`]);
/// - a table factory is opaque, loads an id its table lacks (it would link to
///   the outer build's module of that id), or uses the runtime's chunk loading
///   or runtime id, which unpacking reads as the outer runtime's.
fn split_factory(
    parent: &mut PreparedModuleAst,
    site: BootstrapSite,
    source: &UnpackedModule,
    parent_absent_ids: Option<&HashSet<String>>,
    taken: &HashSet<String>,
    cm: &Lrc<SourceMap>,
) -> Option<NestedModules> {
    GLOBALS.set(&parent.globals, || {
        let module = &mut parent.module;
        let body = lowered_bootstrap(extract_iife_body(site.value(module)?)?)?;
        let (table_var, table) = table_declaration(&body.stmts)?;
        let entry_id = nested_entry_id(&body, &table)?;

        parent.unresolved_mark = resolve_prepared_module(module);
        let require_ctxt = SyntaxContext::empty().apply_mark(parent.unresolved_mark);
        if !site.assigns_factory_module(module, require_ctxt) {
            return None;
        }
        let provided = provided_bindings(module, site, &table, parent.unresolved_mark)?;

        let (container, _) = extract_webpack_modules_container(table_var, false)?;
        let strict = module_runs_strict(&module.body) || has_use_strict_directive(&body.stmts);
        let ExtractedWebpack5Modules {
            mut modules,
            mut prepared,
            failures,
            numeric_module_ids,
            absent_string_ids,
            ..
        } = extract_modules_from_container(&container, cm.clone(), strict)?;
        if !failures.is_empty() || !absent_string_ids.is_empty() {
            return None;
        }

        let child_filename = |filename: &str| {
            let stem = source.filename.strip_suffix(".js");
            // The stem names a directory: `a..js` leaves `a.`, which Windows
            // would strip to `a`.
            sanitize_relative_path(
                &format!("{}/{filename}", stem.unwrap_or(&source.filename)),
                filename,
            )
        };
        let entry_filename = modules
            .iter()
            .find(|module| module.id == entry_id)
            .map(|module| child_filename(&module.filename))?;

        let mut child_absent_ids = HashMap::default();
        for (module, prepared) in modules.iter_mut().zip(&mut prepared) {
            let PreparedModuleAst {
                globals,
                module: body,
                unresolved_mark,
                ..
            } = prepared.as_mut()?;
            module.id = format!("{}/{}", source.id, module.id);
            module.filename = child_filename(&module.filename);
            if taken.contains(&filename_case_key(&module.filename)) {
                return None;
            }
            let absent = GLOBALS.set(globals, || {
                if !uses_only_own_modules(body, *unresolved_mark) {
                    return None;
                }
                load_provided_bindings(
                    body,
                    unresolved_mark,
                    &provided,
                    &source.filename,
                    &module.filename,
                    parent_absent_ids,
                )
            })?;
            if !absent.is_empty() {
                child_absent_ids.insert(module.filename.clone(), absent);
            }
        }

        **site.value_mut(module)? = require_call(
            &relative_import_specifier(&source.filename, &entry_filename),
            require_ctxt,
        );

        Some(NestedModules {
            modules,
            prepared,
            numeric_module_ids: numeric_module_ids
                .into_iter()
                .map(|(filename, id)| (child_filename(&filename), id))
                .collect(),
            absent_string_ids: child_absent_ids,
        })
    })
}

/// The bootstrap's statements with its final `return a, b, c` as one
/// expression statement each, in the unresolved form the bundle detectors
/// read. The last statement then holds the bootstrap's value.
fn lowered_bootstrap(body: &FunctionBody) -> Option<FunctionBody> {
    struct ClearContexts;

    impl VisitMut for ClearContexts {
        fn visit_mut_syntax_context(&mut self, ctxt: &mut SyntaxContext) {
            *ctxt = SyntaxContext::empty();
        }
    }

    let (Stmt::Return(last), rest) = body.stmts.split_last()? else {
        return None;
    };
    let value = last.arg.as_deref()?;
    let mut stmts = rest.to_vec();
    let mut push = |expr: &Expr| {
        stmts.push(Stmt::Expr(ExprStmt {
            span: expr.span(),
            expr: Box::new(expr.clone()),
        }));
    };
    match strip_parens(value) {
        Expr::Seq(seq) => seq.exprs.iter().for_each(|expr| push(expr)),
        value => push(value),
    }
    let mut lowered = FunctionBody {
        span: body.span,
        stmts,
    };
    lowered.visit_mut_with(&mut ClearContexts);
    Some(lowered)
}

/// The id of the entry module when the bootstrap's value is that module's
/// exports and its startup does nothing else: `return …, require(id)` after
/// the runtime, or `return function require(id) { … }(id)` when the bundle
/// needs no runtime helper.
fn nested_entry_id(body: &FunctionBody, table: &Atom) -> Option<String> {
    let (Stmt::Expr(last), before) = body.stmts.split_last()? else {
        return None;
    };
    let Expr::Call(value) = strip_parens(&last.expr) else {
        return None;
    };
    let plan = plan_webpack_require_fn(&body.stmts, table)?;
    match &plan {
        RequireFnPlan::Declared { sym, .. } => {
            let Callee::Expr(callee) = &value.callee else {
                return None;
            };
            let [ExprOrSpread { spread: None, expr }] = value.args.as_slice() else {
                return None;
            };
            if !matches!(strip_parens(callee), Expr::Ident(callee) if callee.sym == *sym) {
                return None;
            }
            let startup = extract_webpack5_startup_region(body, table, Some(&plan))?;
            if startup.stmts.len() != 1
                || startup.entry_declaration.is_some()
                || !startup.entry_functions.is_empty()
            {
                return None;
            }
            module_id_literal(expr)
        }
        RequireFnPlan::DirectEntry {
            entry_id, stmt_idx, ..
        } => (*stmt_idx == before.len() && before.iter().all(|stmt| declares_storage(stmt, table)))
            .then(|| entry_id.clone()),
    }
}

/// Whether the statement is a directive or only declares the module table and
/// the module cache.
fn declares_storage(stmt: &Stmt, table: &Atom) -> bool {
    match stmt {
        Stmt::Expr(ExprStmt { expr, .. }) => matches!(&**expr, Expr::Lit(Lit::Str(_))),
        Stmt::Decl(Decl::Var(var)) => var.decls.iter().all(|declarator| {
            matches!(&declarator.name, Pat::Ident(name) if name.sym == *table)
                || match declarator.init.as_deref().map(strip_parens) {
                    Some(Expr::Object(ObjectLit { props, .. })) => props.is_empty(),
                    Some(_) => false,
                    None => true,
                }
        }),
        _ => false,
    }
}

/// An outer binding the nested factories read, as its initializer.
struct ProvidedBinding {
    name: Atom,
    init: Box<Expr>,
}

/// The outer factory's bindings the nested table reads, or `None` when one of
/// them cannot leave the factory.
fn provided_bindings(
    module: &Module,
    site: BootstrapSite,
    table: &Atom,
    unresolved_mark: Mark,
) -> Option<Vec<ProvidedBinding>> {
    let body = extract_iife_body(site.value(module)?)?;
    let table_init = body.stmts.iter().find_map(|stmt| {
        let Stmt::Decl(Decl::Var(var)) = stmt else {
            return None;
        };
        var.decls.iter().find_map(|declarator| {
            matches!(&declarator.name, Pat::Ident(name) if name.sym == *table)
                .then_some(declarator.init.as_deref())
                .flatten()
        })
    })?;
    let uses = BindingUseIndex::collect_expr(table_init);
    let unresolved_ctxt = SyntaxContext::empty().apply_mark(unresolved_mark);
    let mut outer = Vec::new();
    for binding in uses.referenced_bindings() {
        if binding.1 == unresolved_ctxt {
            // The outer factory's parameters.
            if matches!(binding.0.as_ref(), "module" | "exports" | "require") {
                return None;
            }
        } else if binding.1 != SyntaxContext::empty() && !uses.has_declaration(&binding) {
            // The resolver leaves only labels without a context.
            outer.push(binding);
        }
    }
    if outer.is_empty() {
        return Some(Vec::new());
    }
    outer.sort_by(|a, b| a.0.cmp(&b.0));
    let module_uses = BindingUseIndex::collect(module);
    outer
        .into_iter()
        .map(|binding| {
            if !module_uses.has_single_declaration(&binding)
                || module_uses.has_direct_write(&binding)
            {
                return None;
            }
            module.body[..site.item]
                .iter()
                .find_map(|item| provided_binding(item, &binding, unresolved_ctxt))
        })
        .collect()
}

/// The declaration of `binding` when it only loads a module and reads members
/// of it (`var n = require("./module-5.js").Buffer`), as webpack writes a
/// ProvidePlugin dependency. The nested bundle runs after that declaration, so
/// the module is loaded already and each nested module can read the same value
/// from it.
fn provided_binding(
    item: &ModuleItem,
    binding: &BindingId,
    unresolved_ctxt: SyntaxContext,
) -> Option<ProvidedBinding> {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
        return None;
    };
    var.decls.iter().find_map(|declarator| {
        let Pat::Ident(name) = &declarator.name else {
            return None;
        };
        if name.id.to_id() != *binding {
            return None;
        }
        let init = declarator.init.as_ref()?;
        let mut loaded = strip_parens(init);
        while let Expr::Member(member) = loaded {
            static_member_prop_name(&member.prop)?;
            loaded = strip_parens(&member.obj);
        }
        let Expr::Call(call) = loaded else {
            return None;
        };
        let Callee::Expr(callee) = &call.callee else {
            return None;
        };
        let [ExprOrSpread { spread: None, expr }] = call.args.as_slice() else {
            return None;
        };
        (matches!(strip_parens(callee), Expr::Ident(callee)
            if callee.sym == *"require" && callee.ctxt == unresolved_ctxt)
            && matches!(strip_parens(expr), Expr::Lit(Lit::Str(_) | Lit::Num(_))))
        .then(|| ProvidedBinding {
            name: name.id.sym.clone(),
            init: init.clone(),
        })
    })
}

/// Declare in the nested module the outer bindings it reads, with relative
/// paths moved to its own file. Returns the ids among them that the outer
/// table lacks, which only the outer build can link.
fn load_provided_bindings(
    module: &mut Module,
    unresolved_mark: &mut Mark,
    provided: &[ProvidedBinding],
    parent_filename: &str,
    filename: &str,
    parent_absent_ids: Option<&HashSet<String>>,
) -> Option<HashSet<String>> {
    struct Rebase<'a> {
        parent_filename: &'a str,
        filename: &'a str,
        parent_absent_ids: Option<&'a HashSet<String>>,
        absent: HashSet<String>,
    }

    impl VisitMut for Rebase<'_> {
        fn visit_mut_call_expr(&mut self, call: &mut CallExpr) {
            let Some(argument) = call.args.first_mut() else {
                return;
            };
            let Expr::Lit(Lit::Str(source)) = strip_parens_mut(&mut argument.expr) else {
                return;
            };
            let Some(specifier) = source.value.as_str() else {
                return;
            };
            if self
                .parent_absent_ids
                .is_some_and(|ids| ids.contains(specifier))
            {
                self.absent.insert(specifier.to_string());
            } else if let Some(target) = resolve_relative_specifier(self.parent_filename, specifier)
            {
                *source = string_literal(&relative_import_specifier(self.filename, &target));
            }
        }
    }

    let mut absent = HashSet::default();
    if provided.is_empty() {
        return Some(absent);
    }
    let unresolved_ctxt = SyntaxContext::empty().apply_mark(*unresolved_mark);
    let free = BindingUseIndex::collect(module).referenced_bindings();
    let mut declarations = Vec::new();
    for binding in provided {
        if !free.contains(&(binding.name.clone(), unresolved_ctxt)) {
            continue;
        }
        let mut init = binding.init.clone();
        let mut rebase = Rebase {
            parent_filename,
            filename,
            parent_absent_ids,
            absent: HashSet::default(),
        };
        init.visit_mut_with(&mut rebase);
        absent.extend(rebase.absent);
        declarations.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
            decls: vec![VarDeclarator {
                span: DUMMY_SP,
                name: Pat::Ident(
                    Ident::new(binding.name.clone(), DUMMY_SP, unresolved_ctxt).into(),
                ),
                init: Some(init),
                definite: false,
            }],
            ..Default::default()
        })))));
    }
    if !declarations.is_empty() {
        let directives = module
            .body
            .iter()
            .take_while(|item| {
                matches!(item, ModuleItem::Stmt(Stmt::Expr(ExprStmt { expr, .. }))
                    if matches!(&**expr, Expr::Lit(Lit::Str(_))))
            })
            .count();
        module.body.splice(directives..directives, declarations);
        *unresolved_mark = resolve_prepared_module(module);
    }
    Some(absent)
}

/// Whether every use of the loader left in an extracted module is a linked
/// `require("…")`, a runtime helper that means the same under any runtime, or
/// the loader webpack passes to an AMD factory (`define(factory)` compiles to
/// `factory.call(exports, require, exports, module)`). A numeric `require(5)`
/// names a module the table lacks.
fn uses_only_own_modules(module: &Module, unresolved_mark: Mark) -> bool {
    struct Uses {
        unresolved_ctxt: SyntaxContext,
        foreign: bool,
    }

    impl Uses {
        fn is_free(&self, expr: &Expr, name: &str) -> bool {
            matches!(strip_parens(expr), Expr::Ident(ident)
                if ident.sym == *name && ident.ctxt == self.unresolved_ctxt)
        }

        fn is_loader(&self, expr: &Expr) -> bool {
            self.is_free(expr, "require")
        }
    }

    impl Visit for Uses {
        fn visit_call_expr(&mut self, call: &CallExpr) {
            if let (Callee::Expr(callee), [ExprOrSpread { spread: None, expr }]) =
                (&call.callee, call.args.as_slice())
            {
                if self.is_loader(callee) && matches!(strip_parens(expr), Expr::Lit(Lit::Str(_))) {
                    return;
                }
            }
            if let (Callee::Expr(callee), [this, loader, exports, module]) =
                (&call.callee, call.args.as_slice())
            {
                if matches!(strip_parens(callee), Expr::Member(member)
                    if static_member_prop_name(&member.prop) == Some("call"))
                    && self.is_free(&this.expr, "exports")
                    && self.is_free(&loader.expr, "require")
                    && self.is_free(&exports.expr, "exports")
                    && self.is_free(&module.expr, "module")
                {
                    callee.visit_with(self);
                    return;
                }
            }
            call.visit_children_with(self);
        }

        fn visit_member_expr(&mut self, member: &MemberExpr) {
            if self.is_loader(&member.obj)
                && matches!(
                    static_member_prop_name(&member.prop),
                    Some("d" | "r" | "n" | "o" | "g" | "p" | "nmd" | "hmd" | "amdO")
                )
            {
                return;
            }
            member.visit_children_with(self);
        }

        fn visit_ident(&mut self, ident: &Ident) {
            self.foreign |= ident.sym == *"require" && ident.ctxt == self.unresolved_ctxt;
        }
    }

    let mut uses = Uses {
        unresolved_ctxt: SyntaxContext::empty().apply_mark(unresolved_mark),
        foreign: false,
    };
    module.visit_with(&mut uses);
    !uses.foreign
}

fn string_literal(value: &str) -> Str {
    Str {
        span: DUMMY_SP,
        value: value.into(),
        raw: None,
    }
}

fn require_call(specifier: &str, require_ctxt: SyntaxContext) -> Expr {
    Expr::Call(CallExpr {
        callee: Callee::Expr(Box::new(Expr::Ident(Ident::new(
            "require".into(),
            DUMMY_SP,
            require_ctxt,
        )))),
        args: vec![ExprOrSpread {
            spread: None,
            expr: Box::new(Expr::Lit(Lit::Str(string_literal(specifier)))),
        }],
        ..Default::default()
    })
}
