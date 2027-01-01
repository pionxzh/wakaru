//! CommonJS `export * from "..."` recovery.
//!
//! Producers lower `export * from "./source.js"` to a key-copy loop:
//!
//! ```text
//! // Babel: an inline loop over the required module
//! var _source = require("./source.js");
//! Object.keys(_source).forEach(function (key) {
//!   if (key === "default" || key === "__esModule") return;
//!   if (Object.prototype.hasOwnProperty.call(_exportNames, key)) return;
//!   if (key in exports && exports[key] === _source[key]) return;
//!   Object.defineProperty(exports, key, { enumerable: true, get: function () { return _source[key]; } });
//! });
//!
//! // TypeScript: `__exportStar(require("./source.js"), exports)`, with
//! // `__exportStar` from tslib or inline:
//! var __exportStar = this && this.__exportStar || function (m, exports) {
//!   for (var p in m) if (p !== "default" && !Object.prototype.hasOwnProperty.call(exports, p)) __createBinding(exports, m, p);
//! };
//!
//! // SWC: `_export_star(require("./source.js"), exports)`, with `_export_star`
//! // from `@swc/helpers/_/_export_star` (called as `._`) or inline:
//! function _export_star(from, to) {
//!   Object.keys(from).forEach(function (k) {
//!     if (k !== "default" && !Object.prototype.hasOwnProperty.call(to, k)) Object.defineProperty(to, k, { enumerable: true, get: function () { return from[k]; } });
//!   });
//!   return from;
//! }
//! // With `export * as ns` on the same source, SWC nests the call in the
//! // namespace interop; see [`namespace_export_star`]:
//! var _source = _interop_require_wildcard(_export_star(require("./source.js"), exports));
//!
//! // sucrase: a helper that copies into the module's own `exports`:
//! function _createStarExport(obj) {
//!   Object.keys(obj).filter((key) => key !== "default" && key !== "__esModule").forEach((key) => {
//!     if (exports.hasOwnProperty(key)) { return; }
//!     Object.defineProperty(exports, key, { enumerable: true, configurable: true, get: () => obj[key] });
//!   });
//! }
//! _createStarExport(_source);
//!
//! // esbuild: `__reExport(exports, require("./source.js"))`, as the export
//! // getter lowering leaves it (see `export_getters.rs`).
//!
//! // webpack: a guarded getter for each name some consumer reads, when it
//! // cannot list the exports of a CommonJS source (see
//! // [`guarded_getter_export_star`]):
//! var _source = require("./source.js");
//! require.o(_source, "name") && require.d(exports, { name: () => _source.name });
//!
//! // webpack 4, when a consumer may read any name (see
//! // [`webpack_loop_export_star`]):
//! for (var key in _source) if (["own", "default"].indexOf(key) < 0) (function (key) {
//!   require.d(exports, key, function () { return _source[key]; });
//! })(key);
//!
//! // webpack 5 collects the getters in an object first (see
//! // [`inline_reexport_objects`]):
//! var getters = {};
//! for (const key in _source) if (key !== "default") getters[key] = () => _source[key];
//! require.d(exports, getters);
//! ```
//!
//! Minifiers rewrite the guards as `&&` / `||` chains, so every loop body is
//! read as a set of skip conditions plus one copy action ([`CopyBody`]). A
//! loop is a re-export only when it skips `default`, skips the module's own
//! keys (`__esModule`, keys the target already owns, Babel's `_exportNames`,
//! or webpack 4's name list), and its only effect is copying `source[key]` to the
//! target. Inline
//! helpers must have that body; tslib and `@swc/helpers` helpers are trusted
//! by their module path, like the other runtime helpers.

use crate::analysis::binding_uses::BindingUseIndex;
use crate::rules::helper_matcher::{
    binding_key, count_binding_refs, member_prop_name, removable_without_remaining_refs,
    remove_fn_decls_from_body_by_binding, remove_var_declarators_by_binding, BindingKey,
};
use crate::rules::transpiler_helper_utils::{
    collect_tslib_namespace_bindings, ts_expr_matches_helper_kind, tslib_require_member_name,
    LocalHelperContext, TranspilerHelperKind, TsHelperKind,
};
use crate::rules::un_webpack_interop::object_prototype_has_own_property_call_callee;

use swc_core::ecma::ast::{BinExpr, ExprOrSpread, KeyValueProp, MethodProp};

use super::export_getters::{
    enumerable_getter, esbuild_re_export_helpers, is_has_own_property, object_define_property_call,
    webpack_export_statement_names, webpack_local_definition_names,
};

use super::*;

const SWC_EXPORT_STAR_PATH: &str = "@swc/helpers/_/_export_star";

/// `names_are_default_members` tells the sources whose names `export *` does
/// not reach. A module that guards a getter of one keeps all its guards
/// ([`remove_getter_guards`] left them because two sources guard one name).
pub(super) fn rewrite_commonjs_export_stars(
    module: &mut Module,
    unresolved_mark: Mark,
    names_are_default_members: impl Fn(&str) -> bool,
) {
    let mut recovered = recognize_export_stars(module, unresolved_mark);
    if recovered
        .values()
        .any(|star| star.one_name && names_are_default_members(&star.source))
    {
        recovered.retain(|_, star| !star.one_name);
    }
    if recovered.is_empty() {
        return;
    }

    let mut cleanup: HashSet<BindingKey> = HashSet::default();
    let mut guarded_sources: HashSet<String> = HashSet::default();
    let mut rewritten = Vec::with_capacity(module.body.len());
    for (index, item) in std::mem::take(&mut module.body).into_iter().enumerate() {
        let Some(recovered) = recovered.remove(&index) else {
            rewritten.push(item);
            continue;
        };
        cleanup.extend(recovered.consumed);
        // webpack writes one guard per name; the first one stands for all.
        if recovered.one_name && !guarded_sources.insert(recovered.source.clone()) {
            continue;
        }
        rewritten.push(make_export_all(&recovered.source, recovered.span));
        if let Some(namespace) = recovered.namespace {
            rewritten.push(make_namespace_import(&recovered.source, namespace));
        }
    }

    module.body = rewritten;
    if cleanup.is_empty() {
        return;
    }
    let removable = removable_without_remaining_refs(&*module, &cleanup);
    if !removable.is_empty() {
        remove_var_declarators_by_binding(&mut module.body, &removable);
        remove_fn_decls_from_body_by_binding(&mut module.body, &removable);
    }
}

/// Module-body statements that [`rewrite_commonjs_export_stars`] replaces
/// with `export * from`. The export-storage analysis skips them: their
/// `exports[key]` and `exports` arguments are the copy the re-export
/// replaces, not accesses of the module's own exports.
pub(super) fn export_star_statement_indices(
    module: &Module,
    unresolved_mark: Mark,
) -> HashSet<usize> {
    recognize_export_stars(module, unresolved_mark)
        .into_keys()
        .collect()
}

fn recognize_export_stars(
    module: &Module,
    unresolved_mark: Mark,
) -> HashMap<usize, RecoveredExportStar> {
    // Match the statement shape before collecting helpers or a use index.
    // Most modules (and later UnEsm passes) have no candidate at all.
    if !module.body.iter().any(|item| {
        is_export_star_candidate(item, unresolved_mark) || is_source_only_helper_candidate(item)
    }) {
        return HashMap::default();
    }

    let helpers = ExportStarHelpers::collect(module, unresolved_mark);
    let uses = BindingUseIndex::collect(module);
    let local_exports = LocalExports::collect(module, unresolved_mark);
    let requires = collect_require_bindings(module, &uses, unresolved_mark);
    let interop = OnceCell::new();
    let re_exports = OnceCell::new();
    let exported_names = OnceCell::new();

    let mut recovered: HashMap<usize, RecoveredExportStar> = module
        .body
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            helper_call_export_star(item, &helpers, &uses, &requires, unresolved_mark)
                .or_else(|| {
                    namespace_export_star(item, &helpers, &uses, &interop, module, unresolved_mark)
                })
                .or_else(|| re_export_star(item, &re_exports, module, unresolved_mark))
                .or_else(|| {
                    loop_export_star(
                        item,
                        index,
                        &uses,
                        &requires,
                        &local_exports,
                        unresolved_mark,
                    )
                })
                .or_else(|| guarded_getter_export_star(item, &requires, unresolved_mark))
                .or_else(|| {
                    webpack_loop_export_star(item, &requires, unresolved_mark, |name| {
                        exported_names
                            .get_or_init(|| {
                                webpack_exported_names(module, &local_exports, unresolved_mark)
                            })
                            .contains(name)
                    })
                })
                .map(|recovered| (index, recovered))
        })
        .collect();
    keep_loops_with_a_shared_key(&mut recovered, module, &uses);
    order_webpack_loops_by_require(&mut recovered, module);
    recovered
}

fn make_namespace_import(source: &str, local: Ident) -> ModuleItem {
    ModuleItem::ModuleDecl(ModuleDecl::Import(ImportDecl {
        span: DUMMY_SP,
        specifiers: vec![ImportSpecifier::Namespace(ImportStarAsSpecifier {
            span: DUMMY_SP,
            local,
        })],
        src: Box::new(make_str(source)),
        type_only: false,
        with: None,
        phase: Default::default(),
    }))
}

fn make_export_all(source: &str, span: Span) -> ModuleItem {
    ModuleItem::ModuleDecl(ModuleDecl::ExportAll(ExportAll {
        span,
        src: Box::new(make_str(source)),
        type_only: false,
        with: None,
    }))
}

/// A top-level `Object.keys(x).forEach(...)` loop, a two-argument call
/// whose second argument is `exports`, a declarator that wraps such a
/// call (see [`namespace_export_star`]), a guarded webpack getter, or a
/// webpack 4 copy loop.
fn is_export_star_candidate(item: &ModuleItem, unresolved_mark: Mark) -> bool {
    if guarded_getter(item, unresolved_mark).is_some()
        || webpack_copy_loop(item, unresolved_mark).is_some()
    {
        return true;
    }
    if nested_star_call(item).is_some_and(|(_, star)| {
        matches!(star.args.as_slice(), [_, target]
            if matches!(strip_parens(&target.expr), Expr::Ident(id)
                if is_unresolved_ident(id, "exports", unresolved_mark)))
    }) {
        return true;
    }
    let ModuleItem::Stmt(Stmt::Expr(expr_stmt)) = item else {
        return false;
    };
    let Expr::Call(call) = strip_parens(expr_stmt.expr.as_ref()) else {
        return false;
    };
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    let for_each = matches!(strip_parens(callee), Expr::Member(member)
        if matches!(&member.prop, MemberProp::Ident(prop) if prop.sym == "forEach"));
    let is_exports = |arg: &ExprOrSpread| {
        arg.spread.is_none()
            && matches!(strip_parens(&arg.expr), Expr::Ident(id)
                if is_unresolved_ident(id, "exports", unresolved_mark))
    };
    for_each
        || matches!(call.args.as_slice(), [first, second] if is_exports(second) || is_exports(first))
}

/// `function helper(source) { <one loop> }`: the shape of a helper that copies
/// into the module's own `exports`, whose calls take one argument.
fn is_source_only_helper_candidate(item: &ModuleItem) -> bool {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Fn(fn_decl))) = item else {
        return false;
    };
    fn_decl.function.params.len() == 1
        && matches!(
            fn_decl
                .function
                .body
                .as_ref()
                .map(|body| body.stmts.as_slice()),
            Some([Stmt::Expr(_)])
        )
}

// ---------------------------------------------------------------------------
// Helper identities
// ---------------------------------------------------------------------------

struct ExportStarHelpers {
    /// Inline helpers whose body was proven to be an export-star copy, with
    /// the TypeScript `__createBinding` helper the body calls.
    inline: HashMap<BindingKey, Option<BindingKey>>,
    /// Inline helpers among them that return their source module (SWC's
    /// `_export_star`).
    returns_source: HashSet<BindingKey>,
    /// Inline helpers among them that take only the source and copy into
    /// the module's own `exports` (sucrase's `_createStarExport`).
    source_only: HashSet<BindingKey>,
    /// `require("tslib")` bindings.
    tslib_namespaces: HashSet<BindingKey>,
    /// `require("@swc/helpers/_/_export_star")` bindings.
    swc_namespaces: HashSet<BindingKey>,
    unresolved_mark: Mark,
}

impl ExportStarHelpers {
    fn collect(module: &Module, unresolved_mark: Mark) -> Self {
        let mut helpers = Self {
            inline: HashMap::default(),
            returns_source: HashSet::default(),
            source_only: HashSet::default(),
            tslib_namespaces: collect_tslib_namespace_bindings(module, Some(unresolved_mark)),
            swc_namespaces: HashSet::default(),
            unresolved_mark,
        };
        let create_binding_candidates = collect_create_binding_helpers(module);
        for item in &module.body {
            match item {
                ModuleItem::Stmt(Stmt::Decl(Decl::Fn(fn_decl))) => {
                    if let Some(copy) = helper_function_copy(&fn_decl.function, unresolved_mark)
                        .filter(|copy| copy.is_helper_body(&create_binding_candidates))
                    {
                        helpers.record_inline(
                            binding_key(&fn_decl.ident),
                            &fn_decl.function,
                            &copy,
                        );
                    }
                }
                ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => {
                    for decl in &var.decls {
                        let (Pat::Ident(binding), Some(init)) = (&decl.name, decl.init.as_deref())
                        else {
                            continue;
                        };
                        if let Expr::Call(call) = strip_parens(init) {
                            if is_require_call(call, unresolved_mark).as_deref()
                                == Some(SWC_EXPORT_STAR_PATH)
                            {
                                helpers.swc_namespaces.insert(binding_key(&binding.id));
                                continue;
                            }
                        }
                        let Some(function) = inline_helper_function(init) else {
                            continue;
                        };
                        if let Some(copy) = helper_function_copy(function, unresolved_mark)
                            .filter(|copy| copy.is_helper_body(&create_binding_candidates))
                        {
                            helpers.record_inline(binding_key(&binding.id), function, &copy);
                        }
                    }
                }
                _ => {}
            }
        }
        helpers
    }

    fn record_inline(&mut self, key: BindingKey, function: &Function, copy: &CopyBody) {
        if returns_first_param(function) {
            self.returns_source.insert(key.clone());
        }
        if copy.copies_into_exports {
            self.source_only.insert(key.clone());
        }
        self.inline
            .insert(key, copy.create_binding.as_ref().map(binding_key));
    }

    /// The bindings a call through `callee` consumes (an inline helper and its
    /// `__createBinding`, or an `@swc/helpers` namespace), or `None` when the
    /// callee is not a proven export-star helper. tslib namespaces stay: they
    /// usually serve other helpers too.
    fn helper_callee_bindings(
        &self,
        callee: &Expr,
        uses: &BindingUseIndex,
    ) -> Option<Vec<BindingKey>> {
        let stable =
            |key: &BindingKey| uses.has_single_declaration(key) && !uses.has_direct_write(key);
        match strip_parens(callee) {
            Expr::Ident(id) => {
                let key = binding_key(id);
                let create_binding = self.inline.get(&key)?;
                stable(&key).then(|| {
                    [Some(key.clone()), create_binding.clone()]
                        .into_iter()
                        .flatten()
                        .collect()
                })
            }
            Expr::Member(member) => {
                let Expr::Ident(object) = strip_parens(&member.obj) else {
                    return (tslib_require_member_name(callee, Some(self.unresolved_mark))
                        == Some("__exportStar"))
                    .then(Vec::new);
                };
                let key = binding_key(object);
                let prop = match &member.prop {
                    MemberProp::Ident(prop) => prop.sym.as_ref(),
                    _ => return None,
                };
                if self.swc_namespaces.contains(&key) {
                    return (prop == "_" && stable(&key)).then(|| vec![key]);
                }
                (self.tslib_namespaces.contains(&key)
                    && prop == "__exportStar"
                    && !uses.has_direct_write(&key))
                .then(Vec::new)
            }
            _ => None,
        }
    }
}

impl ExportStarHelpers {
    /// Whether a call through `callee` returns its first argument: a proven
    /// inline helper that ends in `return source`, or `@swc/helpers`'
    /// `_export_star`. tslib's `__exportStar` returns nothing.
    fn returns_source(&self, callee: &Expr) -> bool {
        match strip_parens(callee) {
            Expr::Ident(id) => self.returns_source.contains(&binding_key(id)),
            Expr::Member(member) => matches!(
                (strip_parens(&member.obj), &member.prop),
                (Expr::Ident(object), MemberProp::Ident(prop))
                    if prop.sym == "_" && self.swc_namespaces.contains(&binding_key(object))
            ),
            _ => false,
        }
    }
}

/// A body that ends by returning its first parameter, as `return source` or
/// the minified `return loop, source`. [`helper_function_copy`] already
/// proved that any return in a helper body returns the source.
fn returns_first_param(function: &Function) -> bool {
    let Some(Pat::Ident(source)) = function.params.first().map(|param| &param.pat) else {
        return false;
    };
    let Some(Stmt::Return(ReturnStmt { arg: Some(arg), .. })) =
        function.body.as_ref().and_then(|body| body.stmts.last())
    else {
        return false;
    };
    let returned = match strip_parens(arg) {
        Expr::Seq(seq) => seq.exprs.last().map(|expr| strip_parens(expr)),
        expr => Some(expr),
    };
    matches!(returned, Some(Expr::Ident(id)) if same_ident(id, &source.id))
}

/// The fallback of TypeScript's `this && this.__exportStar || function ...`,
/// or a plain function initializer.
fn inline_helper_function(init: &Expr) -> Option<&Function> {
    match strip_parens(init) {
        Expr::Fn(fn_expr) => Some(&fn_expr.function),
        Expr::Bin(BinExpr {
            op: BinaryOp::LogicalOr,
            left,
            right,
            ..
        }) => {
            let Expr::Bin(BinExpr {
                op: BinaryOp::LogicalAnd,
                left: this,
                right: member,
                ..
            }) = strip_parens(left)
            else {
                return None;
            };
            let Expr::Member(member) = strip_parens(member) else {
                return None;
            };
            if !matches!(strip_parens(this), Expr::This(_))
                || !matches!(member.obj.as_ref(), Expr::This(_))
                || !matches!(&member.prop, MemberProp::Ident(prop) if prop.sym == "__exportStar")
            {
                return None;
            }
            let Expr::Fn(fn_expr) = strip_parens(right) else {
                return None;
            };
            Some(&fn_expr.function)
        }
        _ => None,
    }
}

/// TypeScript `__createBinding` declarators, proven by the shared tslib
/// helper detection.
fn collect_create_binding_helpers(module: &Module) -> HashSet<BindingKey> {
    let mut helpers = HashSet::default();
    for item in &module.body {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
            continue;
        };
        for decl in &var.decls {
            if let (Pat::Ident(binding), Some(init)) = (&decl.name, decl.init.as_deref()) {
                if ts_expr_matches_helper_kind(init, TsHelperKind::CreateBinding) {
                    helpers.insert(binding_key(&binding.id));
                }
            }
        }
    }
    helpers
}

/// `function (source, target) { <copy loop over source into target> }`.
fn helper_function_copy(function: &Function, unresolved_mark: Mark) -> Option<CopyBody> {
    if function.is_async || function.is_generator {
        return None;
    }
    // sucrase's `_createStarExport(obj)` copies into the module's own
    // `exports` instead of a target parameter.
    if let [source] = function.params.as_slice() {
        let Pat::Ident(source) = &source.pat else {
            return None;
        };
        let [Stmt::Expr(loop_stmt)] = function.body.as_ref()?.stmts.as_slice() else {
            return None;
        };
        return match_keys_for_each(
            &loop_stmt.expr,
            &source.id,
            CopyTarget::Exports(unresolved_mark),
            unresolved_mark,
        )
        .map(|copy| CopyBody {
            copies_into_exports: true,
            ..copy
        });
    }
    let [source, target] = function.params.as_slice() else {
        return None;
    };
    let (Pat::Ident(source), Pat::Ident(target)) = (&source.pat, &target.pat) else {
        return None;
    };
    let target = CopyTarget::Binding(target.id.clone());
    let stmts = function.body.as_ref()?.stmts.as_slice();
    let (loop_stmt, tail) = match stmts {
        // `return Object.keys(from).forEach(...), from` after minification.
        [Stmt::Return(ReturnStmt { arg: Some(arg), .. })] => {
            let Expr::Seq(seq) = strip_parens(arg) else {
                return None;
            };
            let [loop_expr, returned] = seq.exprs.as_slice() else {
                return None;
            };
            if !matches!(strip_parens(returned), Expr::Ident(id) if same_ident(id, &source.id)) {
                return None;
            }
            return match_keys_for_each(loop_expr, &source.id, target, unresolved_mark);
        }
        [loop_stmt] => (loop_stmt, None),
        [loop_stmt, Stmt::Return(ReturnStmt { arg: Some(arg), .. })] => {
            (loop_stmt, Some(arg.as_ref()))
        }
        _ => return None,
    };
    if let Some(tail) = tail {
        if !matches!(strip_parens(tail), Expr::Ident(id) if same_ident(id, &source.id)) {
            return None;
        }
    }
    match loop_stmt {
        Stmt::Expr(expr_stmt) => {
            match_keys_for_each(&expr_stmt.expr, &source.id, target, unresolved_mark)
        }
        Stmt::ForIn(for_in) => match_for_in(for_in, &source.id, target, unresolved_mark),
        _ => None,
    }
}

/// `HELPER(require("x"), exports)`, or `HELPER(binding, exports)` where the
/// binding is a single-use `var binding = require("x")`.
fn helper_call_export_star(
    item: &ModuleItem,
    helpers: &ExportStarHelpers,
    uses: &BindingUseIndex,
    requires: &HashMap<BindingKey, String>,
    unresolved_mark: Mark,
) -> Option<RecoveredExportStar> {
    let ModuleItem::Stmt(Stmt::Expr(expr_stmt)) = item else {
        return None;
    };
    let Expr::Call(call) = strip_parens(expr_stmt.expr.as_ref()) else {
        return None;
    };
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let source_only = matches!(strip_parens(callee), Expr::Ident(id)
        if helpers.source_only.contains(&binding_key(id)));
    let source = match (call.args.as_slice(), source_only) {
        ([source], true) => source,
        ([source, target], false)
            if target.spread.is_none()
                && matches!(strip_parens(&target.expr), Expr::Ident(id)
                    if is_unresolved_ident(id, "exports", unresolved_mark)) =>
        {
            source
        }
        _ => return None,
    };
    if source.spread.is_some() {
        return None;
    }
    let mut consumed = helpers.helper_callee_bindings(callee, uses)?;
    let source = match strip_parens(&source.expr) {
        Expr::Call(require) => is_require_call(require, unresolved_mark)?,
        Expr::Ident(binding) => {
            let key = binding_key(binding);
            let source = requires.get(&key)?;
            if uses.use_count(&key) != 1 {
                return None;
            }
            consumed.push(key);
            source.clone()
        }
        _ => return None,
    };
    Some(RecoveredExportStar {
        source,
        span: expr_stmt.span,
        consumed,
        namespace: None,
        one_name: false,
        loop_key: None,
    })
}

/// `var ns = WRAP(STAR(...))` as the only declarator of a top-level
/// declaration: the declarator and the inner call.
fn nested_star_call(item: &ModuleItem) -> Option<(&VarDeclarator, &CallExpr)> {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
        return None;
    };
    let [decl] = var.decls.as_slice() else {
        return None;
    };
    let Expr::Call(wrap) = strip_parens(decl.init.as_deref()?) else {
        return None;
    };
    let [arg] = wrap.args.as_slice() else {
        return None;
    };
    if arg.spread.is_some() {
        return None;
    }
    match strip_parens(&arg.expr) {
        Expr::Call(star) => Some((decl, star)),
        _ => None,
    }
}

/// SWC lowers `export * from "x"` and `export * as ns from "x"` on one
/// source to one declaration:
///
/// ```text
/// var _x = _interop_require_wildcard(_export_star(require("x"), exports));
/// ```
///
/// `_export_star` copies the re-exports and returns the module it was given,
/// which the wildcard interop then wraps as a namespace. The declaration
/// becomes `export * from "x"` and `import * as _x from "x"`; the second
/// `require` of the same source in the original would return the same
/// cached module. The star helper must be proven to return its source.
fn namespace_export_star(
    item: &ModuleItem,
    helpers: &ExportStarHelpers,
    uses: &BindingUseIndex,
    interop: &OnceCell<LocalHelperContext>,
    module: &Module,
    unresolved_mark: Mark,
) -> Option<RecoveredExportStar> {
    let (decl, star) = nested_star_call(item)?;
    let Pat::Ident(binding) = &decl.name else {
        return None;
    };
    let key = binding_key(&binding.id);
    if !uses.has_single_declaration(&key) || uses.has_direct_write(&key) {
        return None;
    }
    let Some(Expr::Call(wrap)) = decl.init.as_deref().map(strip_parens) else {
        return None;
    };
    let Callee::Expr(wrap_callee) = &wrap.callee else {
        return None;
    };
    let interop = interop.get_or_init(|| LocalHelperContext::collect(module));
    if !interop.is_helper_callee(wrap_callee, TranspilerHelperKind::InteropRequireWildcard) {
        return None;
    }
    let Callee::Expr(star_callee) = &star.callee else {
        return None;
    };
    let [source, target] = star.args.as_slice() else {
        return None;
    };
    if source.spread.is_some()
        || target.spread.is_some()
        || !matches!(strip_parens(&target.expr), Expr::Ident(id)
            if is_unresolved_ident(id, "exports", unresolved_mark))
        || !helpers.returns_source(star_callee)
    {
        return None;
    }
    let mut consumed = helpers.helper_callee_bindings(star_callee, uses)?;
    if let Expr::Ident(wrap) = strip_parens(wrap_callee) {
        consumed.push(binding_key(wrap));
    }
    let Expr::Call(require) = strip_parens(&source.expr) else {
        return None;
    };
    let source = is_require_call(require, unresolved_mark)?;
    Some(RecoveredExportStar {
        source,
        span: module_item_span(item),
        consumed,
        namespace: Some(binding.id.clone()),
        one_name: false,
        loop_key: None,
    })
}

/// esbuild's `__reExport(exports, require("x"))`, which the export getter
/// lowering leaves once the `__toCommonJS` namespace is gone (see
/// `export_getters.rs`).
fn re_export_star(
    item: &ModuleItem,
    re_exports: &OnceCell<HashSet<BindingKey>>,
    module: &Module,
    unresolved_mark: Mark,
) -> Option<RecoveredExportStar> {
    let ModuleItem::Stmt(Stmt::Expr(expr_stmt)) = item else {
        return None;
    };
    let Expr::Call(call) = strip_parens(expr_stmt.expr.as_ref()) else {
        return None;
    };
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let Expr::Ident(callee) = strip_parens(callee) else {
        return None;
    };
    let [target, source] = call.args.as_slice() else {
        return None;
    };
    if target.spread.is_some()
        || source.spread.is_some()
        || !matches!(strip_parens(&target.expr), Expr::Ident(id)
            if is_unresolved_ident(id, "exports", unresolved_mark))
    {
        return None;
    }
    let Expr::Call(require) = strip_parens(&source.expr) else {
        return None;
    };
    let source = is_require_call(require, unresolved_mark)?;
    let key = binding_key(callee);
    let re_exports = re_exports.get_or_init(|| esbuild_re_export_helpers(module, unresolved_mark));
    re_exports.contains(&key).then(|| RecoveredExportStar {
        source,
        span: expr_stmt.span,
        consumed: vec![key],
        namespace: None,
        one_name: false,
        loop_key: None,
    })
}

/// webpack's checked re-export of one name:
///
/// ```text
/// require.o(binding, "name") && require.d(exports, { name: () => binding.name });
/// ```
///
/// webpack writes it only for `export * from` a module whose exports it
/// cannot list, once for each name a consumer reads; `export { name } from`
/// gets an unguarded getter. The binding may have other uses: webpack shares
/// it with the module's own imports of the same source.
fn guarded_getter_export_star(
    item: &ModuleItem,
    requires: &HashMap<BindingKey, String>,
    unresolved_mark: Mark,
) -> Option<RecoveredExportStar> {
    let key = binding_key(guarded_getter(item, unresolved_mark)?.binding);
    Some(RecoveredExportStar {
        source: requires.get(&key)?.clone(),
        span: module_item_span(item),
        consumed: vec![key],
        namespace: None,
        one_name: true,
        loop_key: None,
    })
}

/// Turns the guarded getters of a module that reads one from a source whose
/// names `export *` does not reach into the unguarded ones webpack writes for
/// `export { name } from`, which read the name on the source's value. When two
/// sources guard one name, only the guards tell which one has it, so they all
/// stay.
pub(super) fn remove_getter_guards(
    module: &mut Module,
    unresolved_mark: Mark,
    names_are_default_members: impl Fn(&str) -> bool,
) {
    if !recognize_export_stars(module, unresolved_mark)
        .values()
        .any(|star| star.one_name && names_are_default_members(&star.source))
    {
        return;
    }
    let mut names: HashSet<Atom> = HashSet::default();
    let mut getters: Vec<(usize, Box<Expr>)> = Vec::new();
    for (index, item) in module.body.iter().enumerate() {
        if let Some(guarded) = guarded_getter(item, unresolved_mark) {
            if !names.insert(guarded.name) {
                return;
            }
            getters.push((index, Box::new(guarded.getter.clone())));
        }
    }
    for (index, expr) in getters {
        module.body[index] = ModuleItem::Stmt(Stmt::Expr(ExprStmt {
            span: module_item_span(&module.body[index]),
            expr,
        }));
    }
}

/// Whether the module copies a source whose names `export *` does not reach
/// with a webpack 4 loop. Only the loop can export those names, so the module
/// stays CommonJS.
pub(super) fn copies_default_members(
    module: &Module,
    unresolved_mark: Mark,
    names_are_default_members: impl Fn(&str) -> bool,
) -> bool {
    recognize_export_stars(module, unresolved_mark)
        .values()
        .any(|star| star.loop_key.is_some() && names_are_default_members(&star.source))
}

/// Rewrites the `require.d(exports, key, getter)` of webpack 4's copy loops
/// as the definition it makes, for a module that stays CommonJS:
///
/// ```text
/// Object.prototype.hasOwnProperty.call(exports, key) ||
///   Object.defineProperty(exports, key, { enumerable: true, get: getter });
/// ```
pub(super) fn lower_webpack_copy_loops(module: &mut Module, unresolved_mark: Mark) {
    for item in &mut module.body {
        if webpack_copy_loop(item, unresolved_mark).is_some() {
            item.visit_mut_with(&mut KeyedGetterLowerer { unresolved_mark });
        }
    }
}

struct KeyedGetterLowerer {
    unresolved_mark: Mark,
}

impl VisitMut for KeyedGetterLowerer {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        let Expr::Call(call) = expr else {
            expr.visit_mut_children_with(self);
            return;
        };
        let defines = matches!(&call.callee, Callee::Expr(callee)
            if is_unresolved_member_expr(callee, "require", "d", self.unresolved_mark));
        if !defines || call.args.len() != 3 {
            expr.visit_mut_children_with(self);
            return;
        }
        let getter = call.args.pop().expect("length checked").expr;
        let own_key = Expr::Call(CallExpr {
            span: DUMMY_SP,
            ctxt: Default::default(),
            callee: object_prototype_has_own_property_call_callee(self.unresolved_mark),
            args: call.args.clone(),
            type_args: None,
        });
        let mut args: Vec<Box<Expr>> = call.args.drain(..).map(|arg| arg.expr).collect();
        args.push(enumerable_getter(getter));
        *expr = Expr::Bin(BinExpr {
            span: call.span,
            op: BinaryOp::LogicalOr,
            left: Box::new(own_key),
            right: Box::new(object_define_property_call(args, self.unresolved_mark)),
        });
    }
}

struct GuardedGetter<'a> {
    binding: &'a Ident,
    name: Atom,
    /// The `require.d(exports, …)` call.
    getter: &'a Expr,
}

/// A guarded webpack getter, as `guard && getter` or `if (guard) getter`.
/// The guard, the export, and the member it reads must all have the same
/// name, and not `default`, which `export *` leaves out.
fn guarded_getter(item: &ModuleItem, unresolved_mark: Mark) -> Option<GuardedGetter<'_>> {
    let (guard, getter) = match item {
        ModuleItem::Stmt(Stmt::Expr(statement)) => match strip_parens(&statement.expr) {
            Expr::Bin(BinExpr {
                op: BinaryOp::LogicalAnd,
                left,
                right,
                ..
            }) => (left.as_ref(), right.as_ref()),
            _ => return None,
        },
        ModuleItem::Stmt(Stmt::If(IfStmt {
            test,
            cons,
            alt: None,
            ..
        })) => {
            let statement = match cons.as_ref() {
                Stmt::Block(block) => match block.stmts.as_slice() {
                    [statement] => statement,
                    _ => return None,
                },
                statement => statement,
            };
            let Stmt::Expr(statement) = statement else {
                return None;
            };
            (test.as_ref(), statement.expr.as_ref())
        }
        _ => return None,
    };
    let (binding, name) = own_property_check(guard, unresolved_mark)?;
    let Expr::Call(call) = strip_parens(getter) else {
        return None;
    };
    let getters = webpack_export_getter_call(call, unresolved_mark)?;
    let [(exported, value)] = getters.as_slice() else {
        return None;
    };
    let Expr::Member(member) = strip_parens(value) else {
        return None;
    };
    (name != "default"
        && *exported == name
        && member_prop_name(&member.prop, &name)
        && matches!(strip_parens(&member.obj), Expr::Ident(object) if same_ident(object, binding)))
    .then_some(GuardedGetter {
        binding,
        name,
        getter,
    })
}

/// `binding` and `name` of `require.o(binding, "name")`, or of the
/// `Object.prototype.hasOwnProperty.call(binding, "name")` that
/// `UnWebpackInterop` writes for it.
fn own_property_check(expr: &Expr, unresolved_mark: Mark) -> Option<(&Ident, Atom)> {
    let Expr::Call(call) = strip_parens(expr) else {
        return None;
    };
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    if !is_unresolved_member_expr(callee, "require", "o", unresolved_mark)
        && !matches!(strip_parens(callee), Expr::Member(member)
            if member_prop_name(&member.prop, "call")
                && is_has_own_property(&member.obj, unresolved_mark))
    {
        return None;
    }
    let [object, name] = call.args.as_slice() else {
        return None;
    };
    if object.spread.is_some() || name.spread.is_some() {
        return None;
    }
    let (Expr::Ident(binding), Expr::Lit(Lit::Str(name))) =
        (strip_parens(&object.expr), strip_parens(&name.expr))
    else {
        return None;
    };
    Some((binding, name.value.as_str()?.into()))
}

/// A top-level Babel loop `Object.keys(binding).forEach(...)` over a
/// `require()` binding that has no other use.
fn loop_export_star(
    item: &ModuleItem,
    index: usize,
    uses: &BindingUseIndex,
    requires: &HashMap<BindingKey, String>,
    local_exports: &LocalExports,
    unresolved_mark: Mark,
) -> Option<RecoveredExportStar> {
    let ModuleItem::Stmt(Stmt::Expr(expr_stmt)) = item else {
        return None;
    };
    let binding = keys_for_each_source(&expr_stmt.expr)?;
    let key = binding_key(binding);
    let source = requires.get(&key)?;
    // Every use of the require binding must be inside the loop: an escaped
    // module object cannot become a re-export.
    if uses.use_count(&key) != count_binding_refs(item, &key) {
        return None;
    }
    let copy = match_keys_for_each(
        &expr_stmt.expr,
        binding,
        CopyTarget::Exports(unresolved_mark),
        unresolved_mark,
    )?;
    if !copy.is_reexport(index, uses, local_exports) {
        return None;
    }
    // `_exportNames` is proven only at its initializer; a member write
    // elsewhere (`_exportNames.y = true`) would add a skipped key.
    if let Some(export_names) = &copy.export_names {
        let names_key = binding_key(export_names);
        if uses.use_count(&names_key) != count_binding_refs(item, &names_key) {
            return None;
        }
    }
    let mut consumed = vec![key];
    consumed.extend(copy.export_names.as_ref().map(binding_key));
    Some(RecoveredExportStar {
        source: source.clone(),
        span: expr_stmt.span,
        consumed,
        namespace: None,
        one_name: false,
        loop_key: None,
    })
}

/// webpack 4's re-export of a module whose exports it cannot list, for a
/// module whose consumers may read any name:
///
/// ```text
/// for (var key in binding) if (["own", "default"].indexOf(key) < 0) (function (key) {
///   require.d(exports, key, function () { return binding[key]; });
/// })(key);
/// ```
///
/// The list holds `default` and the names the module exports itself, which
/// shadow star exports in ESM; without such names webpack tests
/// `key !== "default"`. A listed name the module does not export would be
/// skipped by the loop but re-exported by `export *`. `require.d` keeps a key
/// that `exports` already has. The binding may have other uses, as in
/// [`guarded_getter_export_star`].
fn webpack_loop_export_star(
    item: &ModuleItem,
    requires: &HashMap<BindingKey, String>,
    unresolved_mark: Mark,
    exports_name: impl Fn(&Atom) -> bool,
) -> Option<RecoveredExportStar> {
    let (binding, loop_key, copy) = webpack_copy_loop(item, unresolved_mark)?;
    let binding = binding_key(binding);
    let source = requires.get(&binding)?;
    if !copy.skipped_names.iter().all(exports_name) {
        return None;
    }
    let loop_key = binding_key(loop_key);
    Some(RecoveredExportStar {
        source: source.clone(),
        span: module_item_span(item),
        consumed: vec![binding, loop_key.clone()],
        namespace: None,
        one_name: false,
        loop_key: Some(loop_key),
    })
}

/// Inlines the object through which webpack 5 re-exports a module whose
/// exports it cannot list:
///
/// ```text
/// var getters = {};
/// for (const key in binding) if (key !== "default") getters[key] = () => binding[key];
/// require.d(exports, getters);
/// ```
///
/// becomes the loop that defines each export itself, like webpack 4's:
///
/// ```text
/// for (const key in binding) if (key !== "default") require.d(exports, key, () => binding[key]);
/// ```
///
/// webpack uses one variable for all such re-exports of a module. These three
/// statements, repeated in this order, must be its only uses.
///
/// The entry of a library stored on a global defines its exports on a local
/// object instead of `exports`. The loop then gets the definition itself (see
/// [`lower_webpack_copy_loops`]). `require.d(object, …)` calls after the loop
/// that define only names it skips move in front of it, where
/// `UnWebpackObjectGetters` can fold them into the object.
pub(super) fn inline_reexport_objects(module: &mut Module, unresolved_mark: Mark) {
    let mut objects: HashMap<BindingKey, Option<ReexportObject>> = HashMap::default();
    for item in &module.body {
        if let Some((_, object)) = keyed_store_loop(item) {
            objects
                .entry(binding_key(object))
                .or_insert_with(|| reexport_object(module, object, unresolved_mark));
        }
    }
    let mut dropped: HashSet<usize> = HashSet::default();
    let mut inlined: HashSet<BindingKey> = HashSet::default();
    let mut local_loops: Vec<(usize, Ident, CopyBody)> = Vec::new();
    'objects: for (object, found) in objects {
        let Some(found) = found else {
            continue;
        };
        let mut loops = Vec::with_capacity(found.loops.len());
        let mut local = Vec::new();
        for (loop_index, define) in found.loops {
            let target = match define.args.first().map(|target| strip_parens(&target.expr)) {
                Some(Expr::Ident(target))
                    if !is_unresolved_ident(target, "exports", unresolved_mark) =>
                {
                    Some(target.clone())
                }
                _ => None,
            };
            let mut item = module.body[loop_index].clone();
            item.visit_mut_with(&mut KeyedStoreInliner {
                object: &object,
                define,
            });
            if let Some(target) = target {
                let copy_target = CopyTarget::Binding(target.clone());
                let Some((_, _, copy)) =
                    webpack_copy_loop_into(&item, copy_target, unresolved_mark)
                else {
                    continue 'objects;
                };
                item.visit_mut_with(&mut KeyedGetterLowerer { unresolved_mark });
                local.push((loop_index, target, copy));
            }
            loops.push((loop_index, item));
        }
        for (loop_index, item) in loops {
            module.body[loop_index] = item;
        }
        local_loops.extend(local);
        dropped.extend(found.dropped);
        inlined.insert(object);
    }
    if inlined.is_empty() {
        return;
    }
    local_loops.sort_by_key(|(loop_index, ..)| *loop_index);
    let mut moved: HashMap<usize, Vec<ModuleItem>> = HashMap::default();
    let uses = (!local_loops.is_empty()).then(|| BindingUseIndex::collect(module));
    for (index, item) in module.body.iter().enumerate() {
        let Some(uses) = &uses else {
            break;
        };
        let mut item = item.clone();
        constant_bindings_to_getters(&mut item, &module.body[..index], uses);
        // `require.d` keeps the first definition of a name, so every loop the
        // call moves over must skip its names.
        let mut first_loop = None;
        let mut movable = true;
        for (loop_index, target, copy) in &local_loops {
            if *loop_index >= index {
                break;
            }
            let Some(names) = webpack_local_definition_names(&item, target, unresolved_mark) else {
                continue;
            };
            first_loop.get_or_insert(*loop_index);
            movable &= names.iter().all(|name| {
                (name == "default" && copy.skips_default) || copy.skipped_names.contains(name)
            });
        }
        if let Some(first_loop) = first_loop.filter(|_| movable && !dropped.contains(&index)) {
            dropped.insert(index);
            moved.entry(first_loop).or_default().push(item);
        }
    }
    let mut body = Vec::with_capacity(module.body.len());
    for (index, item) in std::mem::take(&mut module.body).into_iter().enumerate() {
        body.extend(moved.remove(&index).into_iter().flatten());
        if !dropped.contains(&index) {
            body.push(item);
        }
    }
    module.body = body;
    remove_var_declarators_by_binding(&mut module.body, &inlined);
}

/// Rewrites `"name", 0, binding` in webpack 5's `require.d(object, [ … ])` to
/// `"name", () => binding`, for a binding that one of the statements
/// `before` the call declares and initializes, and nothing writes again. The
/// call can then run before that declaration.
fn constant_bindings_to_getters(
    item: &mut ModuleItem,
    before: &[ModuleItem],
    uses: &BindingUseIndex,
) {
    let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
        return;
    };
    let Expr::Call(call) = &mut *statement.expr else {
        return;
    };
    let [_, definitions] = call.args.as_mut_slice() else {
        return;
    };
    let Expr::Array(definitions) = &mut *definitions.expr else {
        return;
    };
    let is_constant = |ident: &Ident| {
        let binding = ident.to_id();
        uses.has_single_declaration(&binding)
            && !uses.has_direct_write(&binding)
            && before.iter().any(|item| {
                matches!(item, ModuleItem::Stmt(Stmt::Decl(Decl::Var(var)))
                    if var.decls.iter().any(|declarator| declarator.init.is_some()
                        && matches!(&declarator.name, Pat::Ident(name)
                            if name.id.to_id() == binding)))
            })
    };
    let mut elements = std::mem::take(&mut definitions.elems).into_iter();
    while let Some(key) = elements.next() {
        definitions.elems.push(key);
        let Some(getter) = elements.next() else {
            break;
        };
        let zero = matches!(&getter, Some(ExprOrSpread { spread: None, expr })
            if matches!(&**expr, Expr::Lit(Lit::Num(num)) if num.value == 0.0));
        if !zero {
            definitions.elems.push(getter);
            continue;
        }
        let Some(value) = elements.next() else {
            definitions.elems.push(getter);
            break;
        };
        match value {
            Some(ExprOrSpread { spread: None, expr }) if matches!(&*expr, Expr::Ident(id) if is_constant(id)) =>
            {
                definitions.elems.push(Some(ExprOrSpread {
                    spread: None,
                    expr: Box::new(Expr::Arrow(ArrowExpr {
                        body: Box::new(ArrowFunctionBody::Expr(expr)),
                        ..Default::default()
                    })),
                }));
            }
            value => definitions.elems.extend([getter, value]),
        }
    }
}

struct ReexportObject {
    /// Each loop, with the `require.d(target, object)` call that follows it.
    loops: Vec<(usize, CallExpr)>,
    /// The `object = {}` and `require.d(target, object)` statements.
    dropped: Vec<usize>,
}

/// The uses of webpack 5's re-export object, or `None` when there are others.
fn reexport_object(
    module: &Module,
    object: &Ident,
    unresolved_mark: Mark,
) -> Option<ReexportObject> {
    enum Next {
        Create,
        Fill,
        Define(usize),
    }
    let key = binding_key(object);
    let is_object =
        |expr: &Expr| matches!(strip_parens(expr), Expr::Ident(id) if same_ident(id, object));
    let mut next = Next::Create;
    let mut declared = false;
    let mut found = ReexportObject {
        loops: Vec::new(),
        dropped: Vec::new(),
    };
    for (index, item) in module.body.iter().enumerate() {
        match count_binding_refs(item, &key) {
            0 => continue,
            1 => {}
            _ => return None,
        }
        next = match (next, item) {
            (Next::Create, ModuleItem::Stmt(Stmt::Decl(Decl::Var(var)))) => {
                let declarator = var.decls.iter().find(
                    |decl| matches!(&decl.name, Pat::Ident(id) if same_ident(&id.id, object)),
                )?;
                declared = true;
                match declarator.init.as_deref() {
                    Some(init) if is_empty_object(init) => Next::Fill,
                    Some(_) => return None,
                    None => Next::Create,
                }
            }
            (Next::Create, ModuleItem::Stmt(Stmt::Expr(statement))) => {
                let Expr::Assign(assign) = strip_parens(&statement.expr) else {
                    return None;
                };
                if assign.op != AssignOp::Assign
                    || !matches!(&assign.left, AssignTarget::Simple(SimpleAssignTarget::Ident(id))
                        if same_ident(&id.id, object))
                    || !is_empty_object(&assign.right)
                {
                    return None;
                }
                found.dropped.push(index);
                Next::Fill
            }
            (Next::Fill, item) => {
                let (_, filled) = keyed_store_loop(item)?;
                if !same_ident(filled, object) {
                    return None;
                }
                Next::Define(index)
            }
            (Next::Define(loop_index), ModuleItem::Stmt(Stmt::Expr(statement))) => {
                let Expr::Call(call) = strip_parens(&statement.expr) else {
                    return None;
                };
                let Callee::Expr(callee) = &call.callee else {
                    return None;
                };
                let [target, getters] = call.args.as_slice() else {
                    return None;
                };
                if !is_unresolved_member_expr(callee, "require", "d", unresolved_mark)
                    || target.spread.is_some()
                    || getters.spread.is_some()
                    || !matches!(strip_parens(&target.expr), Expr::Ident(_))
                    || !is_object(&getters.expr)
                {
                    return None;
                }
                found.loops.push((loop_index, call.clone()));
                found.dropped.push(index);
                Next::Create
            }
            _ => return None,
        };
    }
    (declared && !found.loops.is_empty() && matches!(next, Next::Create)).then_some(found)
}

fn is_empty_object(expr: &Expr) -> bool {
    matches!(strip_parens(expr), Expr::Object(object) if object.props.is_empty())
}

/// `key` and `object` of a top-level `for (key in source) object[key] = value`
/// whose store may have guards in front.
fn keyed_store_loop(item: &ModuleItem) -> Option<(&Ident, &Ident)> {
    fn stored(expr: &Expr) -> Option<&MemberExpr> {
        match strip_parens(expr) {
            Expr::Bin(BinExpr {
                op: BinaryOp::LogicalAnd,
                right,
                ..
            }) => stored(right),
            Expr::Assign(assign) if assign.op == AssignOp::Assign => match &assign.left {
                AssignTarget::Simple(SimpleAssignTarget::Member(member)) => Some(member),
                _ => None,
            },
            _ => None,
        }
    }
    let ModuleItem::Stmt(Stmt::ForIn(for_in)) = item else {
        return None;
    };
    let key = for_in_key(for_in)?;
    let mut body = for_in.body.as_ref();
    let member = loop {
        body = match body {
            Stmt::Block(block) => match block.stmts.as_slice() {
                [statement] => statement,
                _ => return None,
            },
            Stmt::If(if_stmt) if if_stmt.alt.is_none() => if_stmt.cons.as_ref(),
            Stmt::Expr(statement) => break stored(&statement.expr)?,
            _ => return None,
        };
    };
    let (Expr::Ident(object), MemberProp::Computed(name)) =
        (strip_parens(&member.obj), &member.prop)
    else {
        return None;
    };
    matches!(strip_parens(&name.expr), Expr::Ident(name) if same_ident(name, key))
        .then_some((key, object))
}

/// Rewrites `object[key] = value` as `require.d(exports, key, value)`, from
/// the `require.d(exports, object)` call.
struct KeyedStoreInliner<'a> {
    object: &'a BindingKey,
    define: CallExpr,
}

impl VisitMut for KeyedStoreInliner<'_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if let Expr::Assign(assign) = expr {
            if let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assign.left {
                if let (Expr::Ident(object), MemberProp::Computed(key)) =
                    (strip_parens(&member.obj), &member.prop)
                {
                    if binding_key(object) == *self.object {
                        let mut define = self.define.clone();
                        define.args.truncate(1);
                        define.args.push(key.expr.clone().as_arg());
                        define.args.push(assign.right.clone().as_arg());
                        *expr = Expr::Call(define);
                        return;
                    }
                }
            }
        }
        expr.visit_mut_children_with(self);
    }
}

/// The source binding, the key variable, and the body of a top-level
/// `for (key in binding)` whose one effect is webpack's keyed getter. A
/// minifier may declare the key in an earlier `var` statement.
fn webpack_copy_loop(
    item: &ModuleItem,
    unresolved_mark: Mark,
) -> Option<(&Ident, &Ident, CopyBody)> {
    webpack_copy_loop_into(item, CopyTarget::Exports(unresolved_mark), unresolved_mark)
}

fn webpack_copy_loop_into(
    item: &ModuleItem,
    target: CopyTarget,
    unresolved_mark: Mark,
) -> Option<(&Ident, &Ident, CopyBody)> {
    let ModuleItem::Stmt(Stmt::ForIn(for_in)) = item else {
        return None;
    };
    let Expr::Ident(source) = strip_parens(&for_in.right) else {
        return None;
    };
    let key = for_in_key(for_in)?;
    let mut matcher = CopyMatcher::new(source, target, unresolved_mark);
    matcher.key = Some(key.clone());
    matcher.key_per_iteration = matches!(&for_in.left, ForHead::VarDecl(var)
        if var.kind != VarDeclKind::Var);
    matcher.stmts(std::slice::from_ref(for_in.body.as_ref()))?;
    let copy = matcher.body;
    (copy.skips_default
        && copy.action == Some(CopyAction::WebpackGetter)
        && copy.export_names.is_none())
    .then_some((source, key, copy))
}

/// The names a webpack module exports itself: its `require.d(exports, ...)`
/// definitions and its writes to `exports`.
fn webpack_exported_names(
    module: &Module,
    local_exports: &LocalExports,
    unresolved_mark: Mark,
) -> HashSet<Atom> {
    let getters = module
        .body
        .iter()
        .filter_map(|item| webpack_export_statement_names(item, unresolved_mark))
        .flatten();
    getters.chain(local_exports.names.iter().cloned()).collect()
}

/// Leaves the webpack 4 loops whose key variable something else uses: a read
/// after the loop sees the last key it visited.
fn keep_loops_with_a_shared_key(
    recovered: &mut HashMap<usize, RecoveredExportStar>,
    module: &Module,
    uses: &BindingUseIndex,
) {
    let mut loop_refs: HashMap<BindingKey, usize> = HashMap::default();
    for (index, star) in recovered.iter() {
        if let Some(key) = &star.loop_key {
            *loop_refs.entry(key.clone()).or_default() +=
                count_binding_refs(&module.body[*index], key);
        }
    }
    if loop_refs.is_empty() {
        return;
    }
    // `var key;` and nothing else.
    for item in &module.body {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
            continue;
        };
        for decl in &var.decls {
            if let (Pat::Ident(binding), None) = (&decl.name, &decl.init) {
                if let Some(refs) = loop_refs.get_mut(&binding_key(&binding.id)) {
                    *refs += 1;
                }
            }
        }
    }
    loop_refs
        .retain(|key, refs| uses.has_declaration(key) && count_binding_refs(module, key) == *refs);
    recovered.retain(|_, star| {
        star.loop_key
            .as_ref()
            .is_none_or(|key| loop_refs.contains_key(key))
    });
}

/// webpack 4 writes the loops of several `export *` in the reverse order of
/// the `require` calls. The re-exports take the order of the calls, which is
/// the order the sources run in.
fn order_webpack_loops_by_require(
    recovered: &mut HashMap<usize, RecoveredExportStar>,
    module: &Module,
) {
    let mut indices: Vec<usize> = recovered
        .iter()
        .filter(|(_, star)| star.loop_key.is_some())
        .map(|(index, _)| *index)
        .collect();
    if indices.len() < 2 {
        return;
    }
    indices.sort_unstable();
    let mut positions: HashMap<BindingKey, usize> = HashMap::default();
    for item in &module.body {
        if let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item {
            for decl in &var.decls {
                if let Pat::Ident(binding) = &decl.name {
                    let position = positions.len();
                    positions
                        .entry(binding_key(&binding.id))
                        .or_insert(position);
                }
            }
        }
    }
    let mut stars: Vec<RecoveredExportStar> = indices
        .iter()
        .filter_map(|index| recovered.remove(index))
        .collect();
    stars.sort_by_key(|star| positions.get(&star.consumed[0]).copied());
    recovered.extend(indices.into_iter().zip(stars));
}

struct RecoveredExportStar {
    source: String,
    span: Span,
    /// Bindings whose declarations may go once nothing references them.
    consumed: Vec<BindingKey>,
    /// The namespace binding of a nested re-export
    /// (`var ns = WILDCARD(STAR(require("x"), exports))`), which becomes
    /// `import * as ns from "x"`.
    namespace: Option<Ident>,
    /// The statement copies one name, so several of them make one re-export.
    one_name: bool,
    /// The key variable of a webpack 4 copy loop.
    loop_key: Option<BindingKey>,
}

/// `binding` in `Object.keys(binding).forEach(...)`.
fn keys_for_each_source(expr: &Expr) -> Option<&Ident> {
    let Expr::Call(for_each) = strip_parens(expr) else {
        return None;
    };
    let Callee::Expr(callee) = &for_each.callee else {
        return None;
    };
    let Expr::Member(member) = strip_parens(callee) else {
        return None;
    };
    let Expr::Call(keys) = strip_parens(&member.obj) else {
        return None;
    };
    let [arg] = keys.args.as_slice() else {
        return None;
    };
    match strip_parens(&arg.expr) {
        Expr::Ident(binding) => Some(binding),
        _ => None,
    }
}

/// Top-level `var binding = require("x")` declarators with a single
/// declaration and no writes. Terser merges adjacent declarations, so the
/// binding need not sit next to the loop that consumes it.
fn collect_require_bindings(
    module: &Module,
    uses: &BindingUseIndex,
    unresolved_mark: Mark,
) -> HashMap<BindingKey, String> {
    let mut requires = HashMap::default();
    for item in &module.body {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
            continue;
        };
        for decl in &var.decls {
            let (Pat::Ident(binding), Some(init)) = (&decl.name, decl.init.as_deref()) else {
                continue;
            };
            let Expr::Call(call) = strip_parens(init) else {
                continue;
            };
            let Some(source) = is_require_call(call, unresolved_mark) else {
                continue;
            };
            let key = binding_key(&binding.id);
            if uses.has_single_declaration(&key) && !uses.has_direct_write(&key) {
                requires.insert(key, source);
            }
        }
    }
    requires
}

// ---------------------------------------------------------------------------
// Copy loops
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum CopyTarget {
    /// The module's free `exports`.
    Exports(Mark),
    /// A helper parameter.
    Binding(Ident),
}

impl CopyTarget {
    fn matches(&self, expr: &Expr) -> bool {
        let Expr::Ident(id) = strip_parens(expr) else {
            return false;
        };
        match self {
            CopyTarget::Exports(unresolved_mark) => {
                is_unresolved_ident(id, "exports", *unresolved_mark)
            }
            CopyTarget::Binding(binding) => same_ident(id, binding),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyAction {
    /// `target[key] = source[key]`
    Assign,
    /// `Object.defineProperty(target, key, { enumerable: true, get() { return source[key]; } })`
    DefineGetter,
    /// TypeScript `__createBinding(target, source, key)`
    CreateBinding,
    /// webpack 4's `(function (key) { require.d(target, key, function () { return source[key]; }); })(key)`,
    /// or the `require.d(target, key, () => source[key])` that
    /// [`inline_reexport_objects`] writes for webpack 5's
    WebpackGetter,
}

/// A key-copy loop body: what it skips and how it copies.
struct CopyBody {
    skips_default: bool,
    skips_es_module: bool,
    skips_target_own: bool,
    /// Babel's `Object.prototype.hasOwnProperty.call(_exportNames, key)`.
    export_names: Option<Ident>,
    /// The names of webpack 4's `["own", "default"].indexOf(key) < 0`, other
    /// than `default`.
    skipped_names: Vec<Atom>,
    action: Option<CopyAction>,
    create_binding: Option<Ident>,
    /// A helper that copies into the free `exports` and takes only the
    /// source module.
    copies_into_exports: bool,
}

impl CopyBody {
    /// The copy skips the keys a compiler reserves for the module itself:
    /// `__esModule`, keys the target already owns, or Babel's `_exportNames`.
    fn skips_module_keys(&self) -> bool {
        self.skips_es_module || self.skips_target_own || self.export_names.is_some()
    }

    /// A helper cannot see the module's own exports at its call sites, so it
    /// must skip every key the target already owns (TypeScript
    /// `__exportStar`, SWC `_export_star`). An `__esModule` skip alone would
    /// let the copy overwrite a local export written before the call.
    fn is_helper_body(&self, create_bindings: &HashSet<BindingKey>) -> bool {
        self.skips_default
            && self.skips_target_own
            && self.export_names.is_none()
            && self.skipped_names.is_empty()
            && match self.action {
                Some(CopyAction::CreateBinding) => self
                    .create_binding
                    .as_ref()
                    .is_some_and(|helper| create_bindings.contains(&binding_key(helper))),
                Some(CopyAction::Assign | CopyAction::DefineGetter) => true,
                Some(CopyAction::WebpackGetter) | None => false,
            }
    }

    /// A top-level loop over a required module that `export *` replaces.
    /// `index` is the loop's position in the module body.
    fn is_reexport(
        &self,
        index: usize,
        uses: &BindingUseIndex,
        local_exports: &LocalExports,
    ) -> bool {
        if !self.skips_default
            || !self.skips_module_keys()
            || !self.skipped_names.is_empty()
            || !matches!(
                self.action,
                Some(CopyAction::Assign | CopyAction::DefineGetter)
            )
        {
            return false;
        }
        let Some(export_names) = &self.export_names else {
            // An `__esModule` skip alone does not protect the module's own
            // exports: the copy overwrites a local export written before the
            // loop, while in ESM the local export shadows the star export. A
            // top-level write after the loop overwrites the copy instead,
            // which matches ESM.
            return self.skips_target_own || local_exports.all_written_after(index);
        };
        // `_exportNames` lists the module's own exports, which shadow star
        // exports in ESM. A key it lists that the module never exports would
        // be skipped by the loop but re-exported by `export *`.
        let key = binding_key(export_names);
        uses.has_single_declaration(&key)
            && !uses.has_direct_write(&key)
            && local_exports.names_object_is_local(&key)
    }
}

/// `Object.keys(source).forEach(function (key) { ... })` copying into `target`.
fn match_keys_for_each(
    expr: &Expr,
    source: &Ident,
    target: CopyTarget,
    unresolved_mark: Mark,
) -> Option<CopyBody> {
    let Expr::Call(for_each) = strip_parens(expr) else {
        return None;
    };
    let Callee::Expr(for_each_callee) = &for_each.callee else {
        return None;
    };
    let Expr::Member(for_each_member) = strip_parens(for_each_callee) else {
        return None;
    };
    if !matches!(&for_each_member.prop, MemberProp::Ident(prop) if prop.sym == "forEach") {
        return None;
    }
    let [callback] = for_each.args.as_slice() else {
        return None;
    };
    let mut matcher = CopyMatcher::new(source, target, unresolved_mark);
    let mut keys_expr = strip_parens(&for_each_member.obj);
    // sucrase: `Object.keys(source).filter((key) => key !== "default" &&
    // key !== "__esModule").forEach(...)`; the filter skips what its
    // predicate rejects.
    if let Expr::Call(filter) = keys_expr {
        if let Callee::Expr(filter_callee) = &filter.callee {
            if let Expr::Member(filter_member) = strip_parens(filter_callee) {
                if matches!(&filter_member.prop, MemberProp::Ident(prop) if prop.sym == "filter") {
                    let [predicate] = filter.args.as_slice() else {
                        return None;
                    };
                    if predicate.spread.is_some() {
                        return None;
                    }
                    let Expr::Arrow(predicate) = strip_parens(&predicate.expr) else {
                        return None;
                    };
                    let [Pat::Ident(key)] = predicate.params.as_slice() else {
                        return None;
                    };
                    if predicate.is_async || predicate.is_generator {
                        return None;
                    }
                    let ArrowFunctionBody::Expr(test) = predicate.body.as_ref() else {
                        return None;
                    };
                    matcher.key = Some(key.id.clone());
                    matcher.skip_when(test, false)?;
                    keys_expr = strip_parens(&filter_member.obj);
                }
            }
        }
    }
    let Expr::Call(keys) = keys_expr else {
        return None;
    };
    let Callee::Expr(keys_callee) = &keys.callee else {
        return None;
    };
    if callback.spread.is_some()
        || !is_unresolved_member_expr(keys_callee, "Object", "keys", unresolved_mark)
        || !matches!(keys.args.as_slice(), [arg]
            if arg.spread.is_none()
                && matches!(strip_parens(&arg.expr), Expr::Ident(id) if same_ident(id, source)))
    {
        return None;
    }
    match strip_parens(&callback.expr) {
        Expr::Fn(function) => {
            let function = &function.function;
            if function.is_async || function.is_generator {
                return None;
            }
            let [param] = function.params.as_slice() else {
                return None;
            };
            let Pat::Ident(key) = &param.pat else {
                return None;
            };
            matcher.key = Some(key.id.clone());
            matcher.stmts(&function.body.as_ref()?.stmts)?;
        }
        Expr::Arrow(arrow) => {
            if arrow.is_async || arrow.is_generator {
                return None;
            }
            let [Pat::Ident(key)] = arrow.params.as_slice() else {
                return None;
            };
            matcher.key = Some(key.id.clone());
            match arrow.body.as_ref() {
                ArrowFunctionBody::FunctionBody(body) => matcher.stmts(&body.stmts)?,
                ArrowFunctionBody::Expr(expr) => matcher.expr(expr)?,
            }
        }
        _ => return None,
    }
    Some(matcher.body)
}

/// `for (var key in source) ...` copying into `target`.
fn match_for_in(
    for_in: &ForInStmt,
    source: &Ident,
    target: CopyTarget,
    unresolved_mark: Mark,
) -> Option<CopyBody> {
    if !matches!(strip_parens(&for_in.right), Expr::Ident(id) if same_ident(id, source)) {
        return None;
    }
    let key = for_in_declared_key(for_in)?;
    let mut matcher = CopyMatcher::new(source, target, unresolved_mark);
    matcher.key = Some(key.clone());
    matcher.stmts(std::slice::from_ref(for_in.body.as_ref()))?;
    Some(matcher.body)
}

/// `key` of `for (var key in source)` or `for (key in source)`.
fn for_in_key(for_in: &ForInStmt) -> Option<&Ident> {
    match &for_in.left {
        ForHead::VarDecl(_) => for_in_declared_key(for_in),
        ForHead::Pat(pat) => match pat.as_ref() {
            Pat::Ident(key) => Some(&key.id),
            Pat::Expr(expr) => match strip_parens(expr) {
                Expr::Ident(key) => Some(key),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// `key` of `for (var key in source)`.
fn for_in_declared_key(for_in: &ForInStmt) -> Option<&Ident> {
    let ForHead::VarDecl(var) = &for_in.left else {
        return None;
    };
    match var.decls.as_slice() {
        [VarDeclarator {
            name: Pat::Ident(key),
            init: None,
            ..
        }] => Some(&key.id),
        _ => None,
    }
}

struct CopyMatcher<'a> {
    source: &'a Ident,
    target: CopyTarget,
    key: Option<Ident>,
    /// Each iteration has its own key binding (`let`, `const`), so a closure
    /// may read it later.
    key_per_iteration: bool,
    unresolved_mark: Mark,
    body: CopyBody,
}

impl<'a> CopyMatcher<'a> {
    fn new(source: &'a Ident, target: CopyTarget, unresolved_mark: Mark) -> Self {
        Self {
            source,
            target,
            key: None,
            key_per_iteration: false,
            unresolved_mark,
            body: CopyBody {
                skips_default: false,
                skips_es_module: false,
                skips_target_own: false,
                export_names: None,
                skipped_names: Vec::new(),
                action: None,
                create_binding: None,
                copies_into_exports: false,
            },
        }
    }

    fn key(&self) -> &Ident {
        self.key
            .as_ref()
            .expect("copy matcher key is set before matching")
    }

    fn is_key(&self, expr: &Expr) -> bool {
        matches!(strip_parens(expr), Expr::Ident(id) if same_ident(id, self.key()))
    }

    fn is_source(&self, expr: &Expr) -> bool {
        matches!(strip_parens(expr), Expr::Ident(id) if same_ident(id, self.source))
    }

    /// `object[key]`
    fn is_keyed_member(&self, expr: &Expr, object: impl Fn(&Expr) -> bool) -> bool {
        let Expr::Member(member) = strip_parens(expr) else {
            return false;
        };
        object(&member.obj)
            && matches!(&member.prop, MemberProp::Computed(computed) if self.is_key(&computed.expr))
    }

    /// Guard statements (`if (skip) return;`) followed by the guarded copy.
    fn stmts(&mut self, stmts: &[Stmt]) -> Option<()> {
        let (last, guards) = stmts.split_last()?;
        for guard in guards {
            let Stmt::If(if_stmt) = guard else {
                return None;
            };
            if if_stmt.alt.is_some() || !is_bare_return(&if_stmt.cons) {
                return None;
            }
            self.skip_when(&if_stmt.test, true)?;
        }
        match last {
            Stmt::If(if_stmt) if if_stmt.alt.is_none() => {
                self.skip_when(&if_stmt.test, false)?;
                self.stmts(std::slice::from_ref(if_stmt.cons.as_ref()))
            }
            Stmt::Block(block) => self.stmts(&block.stmts),
            Stmt::Expr(expr_stmt) => self.expr(&expr_stmt.expr),
            _ => None,
        }
    }

    /// `a && b && copy` / `a || b || copy`: every operand before the copy is a
    /// guard.
    fn expr(&mut self, expr: &Expr) -> Option<()> {
        match strip_parens(expr) {
            Expr::Bin(BinExpr {
                op: BinaryOp::LogicalAnd,
                left,
                right,
                ..
            }) => {
                self.skip_when(left, false)?;
                self.expr(right)
            }
            Expr::Bin(BinExpr {
                op: BinaryOp::LogicalOr,
                left,
                right,
                ..
            }) => {
                self.skip_when(left, true)?;
                self.expr(right)
            }
            expr => self.action(expr),
        }
    }

    /// Record that the loop skips the key when `expr` evaluates to `truthy`.
    fn skip_when(&mut self, expr: &Expr, truthy: bool) -> Option<()> {
        match strip_parens(expr) {
            Expr::Unary(UnaryExpr {
                op: UnaryOp::Bang,
                arg,
                ..
            }) => self.skip_when(arg, !truthy),
            // skip when `a || b` is truthy: skip when either is.
            Expr::Bin(BinExpr {
                op: BinaryOp::LogicalOr,
                left,
                right,
                ..
            }) if truthy => {
                self.skip_when(left, true)?;
                self.skip_when(right, true)
            }
            // skip when `a && b` is falsy: skip when either is.
            Expr::Bin(BinExpr {
                op: BinaryOp::LogicalAnd,
                left,
                right,
                ..
            }) if !truthy && !self.is_same_value_guard(expr) => {
                self.skip_when(left, false)?;
                self.skip_when(right, false)
            }
            expr => self.skip_atom(expr, truthy),
        }
    }

    fn skip_atom(&mut self, expr: &Expr, truthy: bool) -> Option<()> {
        if let Expr::Bin(binary) = expr {
            if let Some(names) = self.names_without_key(binary) {
                if truthy {
                    return None;
                }
                for name in names {
                    if name == "default" {
                        self.body.skips_default = true;
                    } else {
                        self.body.skipped_names.push(name);
                    }
                }
                return Some(());
            }
            let skips_on_equal = match binary.op {
                BinaryOp::EqEqEq | BinaryOp::EqEq => truthy,
                BinaryOp::NotEqEq | BinaryOp::NotEq => !truthy,
                _ => return self.skip_positive_atom(expr, truthy),
            };
            if !skips_on_equal {
                return None;
            }
            let name = self.key_compared_string(binary)?;
            match name {
                "default" => self.body.skips_default = true,
                "__esModule" => self.body.skips_es_module = true,
                _ => return None,
            }
            return Some(());
        }
        self.skip_positive_atom(expr, truthy)
    }

    fn skip_positive_atom(&mut self, expr: &Expr, truthy: bool) -> Option<()> {
        if !truthy {
            return None;
        }
        // Babel's `key in target && target[key] === source[key]` only avoids a
        // redundant write; it is accepted but proves nothing.
        if self.is_same_value_guard(expr) {
            return Some(());
        }
        let object = self.has_own_property_object(expr)?;
        if self.target.matches(object) {
            self.body.skips_target_own = true;
            return Some(());
        }
        let Expr::Ident(names) = strip_parens(object) else {
            return None;
        };
        if self.is_source(object)
            || self
                .body
                .export_names
                .as_ref()
                .is_some_and(|existing| !same_ident(existing, names))
        {
            return None;
        }
        self.body.export_names = Some(names.clone());
        Some(())
    }

    /// The names of `["a", "b"].indexOf(key) < 0`, or of the
    /// `0 > ["a", "b"].indexOf(key)` a minifier writes for it.
    fn names_without_key(&self, binary: &BinExpr) -> Option<Vec<Atom>> {
        let (index, zero) = match binary.op {
            BinaryOp::Lt => (&binary.left, &binary.right),
            BinaryOp::Gt => (&binary.right, &binary.left),
            _ => return None,
        };
        if !matches!(strip_parens(zero), Expr::Lit(Lit::Num(num)) if num.value == 0.0) {
            return None;
        }
        let Expr::Call(call) = strip_parens(index) else {
            return None;
        };
        let Callee::Expr(callee) = &call.callee else {
            return None;
        };
        let Expr::Member(member) = strip_parens(callee) else {
            return None;
        };
        let Expr::Array(names) = strip_parens(&member.obj) else {
            return None;
        };
        let [key] = call.args.as_slice() else {
            return None;
        };
        if !member_prop_name(&member.prop, "indexOf")
            || key.spread.is_some()
            || !self.is_key(&key.expr)
        {
            return None;
        }
        names
            .elems
            .iter()
            .map(|name| match name {
                Some(ExprOrSpread { spread: None, expr }) => match strip_parens(expr) {
                    Expr::Lit(Lit::Str(name)) => name.value.as_str().map(Atom::from),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    /// `key === "name"` or `"name" === key`.
    fn key_compared_string<'e>(&self, binary: &'e BinExpr) -> Option<&'e str> {
        let string = |expr: &'e Expr| match strip_parens(expr) {
            Expr::Lit(Lit::Str(value)) => value.value.as_str(),
            _ => None,
        };
        if self.is_key(&binary.left) {
            string(&binary.right)
        } else if self.is_key(&binary.right) {
            string(&binary.left)
        } else {
            None
        }
    }

    /// `key in target && target[key] === source[key]`
    fn is_same_value_guard(&self, expr: &Expr) -> bool {
        let Expr::Bin(BinExpr {
            op: BinaryOp::LogicalAnd,
            left,
            right,
            ..
        }) = strip_parens(expr)
        else {
            return false;
        };
        let Expr::Bin(in_expr) = strip_parens(left) else {
            return false;
        };
        let Expr::Bin(equal) = strip_parens(right) else {
            return false;
        };
        in_expr.op == BinaryOp::In
            && self.is_key(&in_expr.left)
            && self.target.matches(&in_expr.right)
            && equal.op == BinaryOp::EqEqEq
            && self.is_keyed_member(&equal.left, |object| self.target.matches(object))
            && self.is_keyed_member(&equal.right, |object| self.is_source(object))
    }

    /// `Object.prototype.hasOwnProperty.call(object, key)` or
    /// `object.hasOwnProperty(key)`; returns `object`.
    fn has_own_property_object<'e>(&self, expr: &'e Expr) -> Option<&'e Expr> {
        let Expr::Call(call) = strip_parens(expr) else {
            return None;
        };
        let Callee::Expr(callee) = &call.callee else {
            return None;
        };
        let Expr::Member(member) = strip_parens(callee) else {
            return None;
        };
        let MemberProp::Ident(prop) = &member.prop else {
            return None;
        };
        if call.args.iter().any(|arg| arg.spread.is_some()) {
            return None;
        }
        match (prop.sym.as_ref(), call.args.as_slice()) {
            ("call", [object, key]) if self.is_key(&key.expr) => {
                let Expr::Member(has_own) = strip_parens(&member.obj) else {
                    return None;
                };
                let is_has_own = matches!(&has_own.prop, MemberProp::Ident(prop) if prop.sym == "hasOwnProperty")
                    && is_unresolved_member_expr(
                        &has_own.obj,
                        "Object",
                        "prototype",
                        self.unresolved_mark,
                    );
                is_has_own.then_some(object.expr.as_ref())
            }
            ("hasOwnProperty", [key]) if self.is_key(&key.expr) => Some(member.obj.as_ref()),
            _ => None,
        }
    }

    fn action(&mut self, expr: &Expr) -> Option<()> {
        let action = match expr {
            Expr::Assign(assign) if assign.op == AssignOp::Assign => {
                let AssignTarget::Simple(SimpleAssignTarget::Member(left)) = &assign.left else {
                    return None;
                };
                let left_matches = self.target.matches(&left.obj)
                    && matches!(&left.prop, MemberProp::Computed(computed) if self.is_key(&computed.expr));
                if !left_matches
                    || !self.is_keyed_member(&assign.right, |object| self.is_source(object))
                {
                    return None;
                }
                CopyAction::Assign
            }
            Expr::Call(call) => self.call_action(call)?,
            _ => return None,
        };
        if self.body.action.replace(action).is_some() {
            return None;
        }
        Some(())
    }

    fn call_action(&mut self, call: &CallExpr) -> Option<CopyAction> {
        let Callee::Expr(callee) = &call.callee else {
            return None;
        };
        if call.args.iter().any(|arg| arg.spread.is_some()) {
            return None;
        }
        if matches!(strip_parens(callee), Expr::Fn(_) | Expr::Arrow(_)) {
            return self
                .is_webpack_getter_call(strip_parens(callee), &call.args)
                .then_some(CopyAction::WebpackGetter);
        }
        if is_unresolved_member_expr(callee, "require", "d", self.unresolved_mark) {
            let [target, key, getter] = call.args.as_slice() else {
                return None;
            };
            return (self.target.matches(&target.expr)
                && self.is_key(&key.expr)
                && (self.key_per_iteration && self.returns_source_key(&getter.expr)
                    || self.is_bound_source_getter(&getter.expr)))
            .then_some(CopyAction::WebpackGetter);
        }
        if is_unresolved_member_expr(callee, "Object", "defineProperty", self.unresolved_mark) {
            let [target, key, descriptor] = call.args.as_slice() else {
                return None;
            };
            return (self.target.matches(&target.expr)
                && self.is_key(&key.expr)
                && self.is_source_getter_descriptor(&descriptor.expr))
            .then_some(CopyAction::DefineGetter);
        }
        // TypeScript's `__createBinding(target, source, key)`; the caller
        // checks that the callee is a proven `__createBinding` helper.
        let Expr::Ident(helper) = strip_parens(callee) else {
            return None;
        };
        let [target, source, key] = call.args.as_slice() else {
            return None;
        };
        if !self.target.matches(&target.expr)
            || !self.is_source(&source.expr)
            || !self.is_key(&key.expr)
        {
            return None;
        }
        self.body.create_binding = Some(helper.clone());
        Some(CopyAction::CreateBinding)
    }

    /// `function (k) { return source[k]; }.bind(0, key)`
    fn is_bound_source_getter(&mut self, expr: &Expr) -> bool {
        let Expr::Call(bind) = strip_parens(expr) else {
            return false;
        };
        let Callee::Expr(callee) = &bind.callee else {
            return false;
        };
        let Expr::Member(member) = strip_parens(callee) else {
            return false;
        };
        let Expr::Fn(function) = strip_parens(&member.obj) else {
            return false;
        };
        let ([this, key], [param]) = (bind.args.as_slice(), function.function.params.as_slice())
        else {
            return false;
        };
        let (Pat::Ident(param), Some(body)) = (&param.pat, &function.function.body) else {
            return false;
        };
        if !member_prop_name(&member.prop, "bind")
            || this.spread.is_some()
            || !matches!(strip_parens(&this.expr), Expr::Lit(_))
            || key.spread.is_some()
            || !self.is_key(&key.expr)
            || function.function.is_async
            || function.function.is_generator
        {
            return false;
        }
        let loop_key = self.key.replace(param.id.clone());
        let reads_key = self.body_returns_source_key(&body.stmts);
        self.key = loop_key;
        reads_key
    }

    /// `(function (k) { require.d(target, k, function () { return source[k]; }); })(key)`
    fn is_webpack_getter_call(&mut self, callee: &Expr, args: &[ExprOrSpread]) -> bool {
        let [arg] = args else {
            return false;
        };
        if !self.is_key(&arg.expr) {
            return false;
        }
        let (param, body) = match callee {
            Expr::Fn(function) => {
                let function = &function.function;
                let [param] = function.params.as_slice() else {
                    return false;
                };
                let Some(body) = &function.body else {
                    return false;
                };
                if function.is_async || function.is_generator {
                    return false;
                }
                (&param.pat, single_expr_stmt(&body.stmts))
            }
            Expr::Arrow(arrow) => {
                let [param] = arrow.params.as_slice() else {
                    return false;
                };
                if arrow.is_async || arrow.is_generator {
                    return false;
                }
                let body = match arrow.body.as_ref() {
                    ArrowFunctionBody::FunctionBody(body) => single_expr_stmt(&body.stmts),
                    ArrowFunctionBody::Expr(expr) => Some(expr.as_ref()),
                };
                (param, body)
            }
            _ => return false,
        };
        let (Pat::Ident(param), Some(Expr::Call(define))) = (param, body.map(strip_parens)) else {
            return false;
        };
        let Callee::Expr(define_callee) = &define.callee else {
            return false;
        };
        let [target, name, getter] = define.args.as_slice() else {
            return false;
        };
        if define.args.iter().any(|arg| arg.spread.is_some())
            || !is_unresolved_member_expr(define_callee, "require", "d", self.unresolved_mark)
            || !self.target.matches(&target.expr)
        {
            return false;
        }
        let loop_key = self.key.replace(param.id.clone());
        let copies_key = self.is_key(&name.expr) && self.returns_source_key(&getter.expr);
        self.key = loop_key;
        copies_key
    }

    /// `{ enumerable: true, get: function () { return source[key]; } }`
    fn is_source_getter_descriptor(&self, expr: &Expr) -> bool {
        let Expr::Object(object) = strip_parens(expr) else {
            return false;
        };
        let mut enumerable = false;
        let mut getter = false;
        for prop in &object.props {
            let PropOrSpread::Prop(prop) = prop else {
                return false;
            };
            match prop.as_ref() {
                Prop::KeyValue(KeyValueProp { key, value }) if prop_name_is(key, "enumerable") => {
                    if !is_true_literal(value) {
                        return false;
                    }
                    enumerable = true;
                }
                // sucrase marks the copy configurable; the re-export it
                // stands for is a fixed binding either way.
                Prop::KeyValue(KeyValueProp { key, value })
                    if prop_name_is(key, "configurable") =>
                {
                    if !matches!(strip_parens(value), Expr::Lit(Lit::Bool(_))) {
                        return false;
                    }
                }
                Prop::KeyValue(KeyValueProp { key, value }) if prop_name_is(key, "get") => {
                    if !self.returns_source_key(value) {
                        return false;
                    }
                    getter = true;
                }
                Prop::Method(MethodProp { key, function }) if prop_name_is(key, "get") => {
                    if function.is_async
                        || function.is_generator
                        || !function.params.is_empty()
                        || !function
                            .body
                            .as_ref()
                            .is_some_and(|body| self.body_returns_source_key(&body.stmts))
                    {
                        return false;
                    }
                    getter = true;
                }
                _ => return false,
            }
        }
        enumerable && getter
    }

    fn returns_source_key(&self, expr: &Expr) -> bool {
        match strip_parens(expr) {
            Expr::Fn(function) => {
                let function = &function.function;
                !function.is_async
                    && !function.is_generator
                    && function.params.is_empty()
                    && function
                        .body
                        .as_ref()
                        .is_some_and(|body| self.body_returns_source_key(&body.stmts))
            }
            Expr::Arrow(arrow) => {
                !arrow.is_async
                    && !arrow.is_generator
                    && arrow.params.is_empty()
                    && match arrow.body.as_ref() {
                        ArrowFunctionBody::FunctionBody(body) => {
                            self.body_returns_source_key(&body.stmts)
                        }
                        ArrowFunctionBody::Expr(expr) => {
                            self.is_keyed_member(expr, |object| self.is_source(object))
                        }
                    }
            }
            _ => false,
        }
    }

    fn body_returns_source_key(&self, stmts: &[Stmt]) -> bool {
        matches!(stmts, [Stmt::Return(ReturnStmt { arg: Some(arg), .. })]
            if self.is_keyed_member(arg, |object| self.is_source(object)))
    }
}

fn single_expr_stmt(stmts: &[Stmt]) -> Option<&Expr> {
    match stmts {
        [Stmt::Expr(statement)] => Some(&statement.expr),
        _ => None,
    }
}

fn is_bare_return(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Return(ReturnStmt { arg: None, .. }) => true,
        Stmt::Block(block) => matches!(
            block.stmts.as_slice(),
            [Stmt::Return(ReturnStmt { arg: None, .. })]
        ),
        _ => false,
    }
}

fn is_true_literal(expr: &Expr) -> bool {
    match strip_parens(expr) {
        Expr::Lit(Lit::Bool(value)) => value.value,
        // `!0` before UnminifyBooleans has run.
        Expr::Unary(UnaryExpr {
            op: UnaryOp::Bang,
            arg,
            ..
        }) => matches!(strip_parens(arg), Expr::Lit(Lit::Num(num)) if num.value == 0.0),
        _ => false,
    }
}

fn prop_name_is(name: &PropName, expected: &str) -> bool {
    match name {
        PropName::Ident(ident) => ident.sym == expected,
        PropName::Str(value) => value.value.as_str() == Some(expected),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Babel `_exportNames`
// ---------------------------------------------------------------------------

/// What the module exports itself, for checking Babel's `_exportNames`.
struct LocalExports {
    /// `exports.name = ...` and `Object.defineProperty(exports, "name", ...)`
    /// anywhere in the module.
    names: HashSet<Atom>,
    /// Each such write with the module-body index of its statement, or
    /// `None` inside a function or class body, which may run at any time.
    writes: Vec<(Atom, Option<usize>)>,
    /// Top-level `var x = { a: true, ... }` objects, keyed by binding.
    names_objects: HashMap<BindingKey, Vec<Atom>>,
}

impl LocalExports {
    fn collect(module: &Module, unresolved_mark: Mark) -> Self {
        let writes = collect_local_export_writes(module, unresolved_mark);
        Self {
            names: writes.iter().map(|(name, _)| name.clone()).collect(),
            writes,
            names_objects: collect_export_names_objects(module),
        }
    }

    /// The module writes an export other than `default` and `__esModule`,
    /// which every accepted loop skips.
    /// Every export other than `default` and `__esModule` (which every
    /// accepted loop skips) is written by a module-body statement after
    /// `index`.
    fn all_written_after(&self, index: usize) -> bool {
        self.writes.iter().all(|(name, position)| {
            matches!(name.as_ref(), "default" | "__esModule")
                || position.is_some_and(|position| position > index)
        })
    }

    /// `var _exportNames = { a: true, ... }` lists only names this module
    /// exports itself.
    fn names_object_is_local(&self, key: &BindingKey) -> bool {
        self.names_objects
            .get(key)
            .is_some_and(|keys| keys.iter().all(|name| self.names.contains(name)))
    }
}

fn collect_local_export_writes(
    module: &Module,
    unresolved_mark: Mark,
) -> Vec<(Atom, Option<usize>)> {
    struct Collector {
        unresolved_mark: Mark,
        writes: Vec<(Atom, Option<usize>)>,
        index: usize,
        function_depth: usize,
    }
    impl Collector {
        fn record(&mut self, name: Atom) {
            let position = (self.function_depth == 0).then_some(self.index);
            self.writes.push((name, position));
        }
    }
    impl Visit for Collector {
        fn visit_module_items(&mut self, items: &[ModuleItem]) {
            for (index, item) in items.iter().enumerate() {
                self.index = index;
                item.visit_with(self);
            }
        }

        fn visit_function(&mut self, function: &Function) {
            self.function_depth += 1;
            function.visit_children_with(self);
            self.function_depth -= 1;
        }

        fn visit_arrow_expr(&mut self, arrow: &ArrowExpr) {
            self.function_depth += 1;
            arrow.visit_children_with(self);
            self.function_depth -= 1;
        }

        fn visit_class(&mut self, class: &swc_core::ecma::ast::Class) {
            self.function_depth += 1;
            class.visit_children_with(self);
            self.function_depth -= 1;
        }

        fn visit_assign_expr(&mut self, assign: &AssignExpr) {
            if let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assign.left {
                if matches!(member.obj.as_ref(), Expr::Ident(id)
                    if is_unresolved_ident(id, "exports", self.unresolved_mark))
                {
                    if let Some(name) = static_member_name(&member.prop) {
                        self.record(name);
                    }
                }
            }
            assign.visit_children_with(self);
        }

        fn visit_call_expr(&mut self, call: &CallExpr) {
            if let Callee::Expr(callee) = &call.callee {
                if is_unresolved_member_expr(
                    callee,
                    "Object",
                    "defineProperty",
                    self.unresolved_mark,
                ) {
                    if let [target, name, ..] = call.args.as_slice() {
                        if matches!(strip_parens(&target.expr), Expr::Ident(id)
                            if is_unresolved_ident(id, "exports", self.unresolved_mark))
                        {
                            if let Expr::Lit(Lit::Str(name)) = strip_parens(&name.expr) {
                                if let Some(name) = name.value.as_str() {
                                    self.record(Atom::from(name));
                                }
                            }
                        }
                    }
                }
            }
            call.visit_children_with(self);
        }
    }
    let mut collector = Collector {
        unresolved_mark,
        writes: Vec::new(),
        index: 0,
        function_depth: 0,
    };
    module.visit_with(&mut collector);
    collector.writes
}

/// Top-level `var x = { a: true, ... }` objects, keyed by binding.
fn collect_export_names_objects(module: &Module) -> HashMap<BindingKey, Vec<Atom>> {
    let mut objects = HashMap::default();
    for item in &module.body {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
            continue;
        };
        for decl in &var.decls {
            let (Pat::Ident(binding), Some(init)) = (&decl.name, decl.init.as_deref()) else {
                continue;
            };
            let Expr::Object(object) = strip_parens(init) else {
                continue;
            };
            let mut keys = Vec::with_capacity(object.props.len());
            let all_true = object.props.iter().all(|prop| {
                let PropOrSpread::Prop(prop) = prop else {
                    return false;
                };
                let Prop::KeyValue(KeyValueProp { key, value }) = prop.as_ref() else {
                    return false;
                };
                let name = match key {
                    PropName::Ident(ident) => ident.sym.clone(),
                    PropName::Str(value) => match value.value.as_str() {
                        Some(name) => Atom::from(name),
                        None => return false,
                    },
                    _ => return false,
                };
                keys.push(name);
                is_true_literal(value)
            });
            if all_true {
                objects.insert(binding_key(&binding.id), keys);
            }
        }
    }
    objects
}
