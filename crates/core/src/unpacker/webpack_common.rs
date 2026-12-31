//! Container syntax shared by webpack 4 and webpack 5 output.
//!
//! Both major versions render module tables through the same template
//! (`Template.getModulesArrayBounds`): a sparse array when module ids are
//! dense numerics, wrapped in `Array(minId).concat([...])` when the smallest
//! id is non-zero. The matchers live here so neither version's unpacker owns
//! the other's syntax.

use crate::collections::{HashMap, HashSet};

use swc_core::atoms::Atom;
use swc_core::common::util::take::Take;
use swc_core::common::{Mark, SyntaxContext, DUMMY_SP};
use swc_core::ecma::ast::{
    ArrayLit, AssignExpr, AssignOp, AssignTarget, BinExpr, BinaryOp, BindingIdent, CallExpr,
    Callee, CondExpr, Decl, Expr, ExprStmt, GetterProp, Ident, Lit, MemberExpr, MemberProp, Module,
    ModuleDecl, ModuleItem, Pat, SeqExpr, SetterProp, SimpleAssignTarget, Stmt, Str, VarDecl,
    VarDeclKind, VarDeclarator,
};
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use super::emit_esm::{dedup_filename, FilenameDedupStyle};
use super::webpack4::require_id_arg_index;
use super::webpack_parameter_lifetime::split_reused_parameter_in_place;
use super::DetectedModuleFailure;
use crate::analysis::binding_uses::{BindingId, BindingUseIndex, UseKind};
use crate::module_path::relative_import_specifier;
use crate::rules::rename_utils::{
    collect_free_reference_names, collect_module_names, rename_bindings_in_module, BindingRename,
};
use crate::utils::paren::{strip_parens, strip_parens_mut};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FactoryNormalizationError {
    /// A factory runtime parameter is written, but its runtime/local lifetime
    /// boundary cannot be proved and (for `exports`) its writes cannot be
    /// kept on the recovered module's `exports` binding. Webpack extraction
    /// isolates it to one opaque factory and names the parameter.
    RuntimeParameterReuse(FactoryRuntimeParameter),
    /// Renaming a factory parameter to `module`/`exports`/`require` would
    /// capture a free reference of that name in the factory body. Webpack
    /// extraction isolates it to one opaque factory.
    FreeNameCapture,
    /// Any other normalization failure remains container-fatal.
    Fatal,
}

/// String module ids that the factory loads through its loader parameter but
/// that `string_ids` (its own table) does not hold: modules of another chunk,
/// or opaque ones. A string of digits stays a string id: the runtime looks the
/// module up by property key, so `"2638"` names key `2638` and `"0366"` names
/// only key `"0366"`. Collected before the parameter is renamed to `require`,
/// while a loader call is still told apart from a free `require("pkg")`. An id
/// that a free `require` also passes is left out, since the two calls look
/// the same after the rename.
pub(super) fn absent_loader_string_ids(
    module: &Module,
    loader_sym: &Atom,
    unresolved_mark: Mark,
    string_ids: &HashMap<String, String>,
) -> HashSet<String> {
    struct Collector<'a> {
        loader_sym: &'a Atom,
        require_sym: Atom,
        unresolved_mark: Mark,
        string_ids: &'a HashMap<String, String>,
        loader: HashSet<String>,
        free: HashSet<String>,
    }

    impl Collector<'_> {
        fn string_arg(call: &CallExpr, sym: &Atom, unresolved_mark: Mark) -> Option<String> {
            let index = require_id_arg_index(call, sym, unresolved_mark)?;
            let Expr::Lit(Lit::Str(request)) = strip_parens(&call.args[index].expr) else {
                return None;
            };
            request.value.as_str().map(str::to_string)
        }
    }

    impl Visit for Collector<'_> {
        fn visit_call_expr(&mut self, call: &CallExpr) {
            call.visit_children_with(self);
            if let Some(id) = Self::string_arg(call, self.loader_sym, self.unresolved_mark) {
                if !self.string_ids.contains_key(&id) {
                    self.loader.insert(id);
                }
            } else if *self.loader_sym != self.require_sym {
                if let Some(id) = Self::string_arg(call, &self.require_sym, self.unresolved_mark) {
                    self.free.insert(id);
                }
            }
        }
    }

    let mut collector = Collector {
        loader_sym,
        require_sym: Atom::from("require"),
        unresolved_mark,
        string_ids,
        loader: HashSet::default(),
        free: HashSet::default(),
    };
    module.visit_with(&mut collector);
    let Collector {
        mut loader, free, ..
    } = collector;
    loader.retain(|id| !free.contains(id));
    loader
}

/// Whether a free `require(...)` call may share the `require` name with the
/// factory's loader parameter: no spread, and a first argument that the
/// module-id rewriters leave alone (no number, no string naming a module id
/// or looking like a numeric one).
pub(super) fn is_external_require_call(
    call: &CallExpr,
    string_ids: &HashMap<String, String>,
) -> bool {
    call.args.iter().all(|arg| arg.spread.is_none())
        && call
            .args
            .first()
            .is_none_or(|arg| match strip_parens(&arg.expr) {
                Expr::Lit(Lit::Num(_)) => false,
                Expr::Lit(Lit::Str(request)) => request.value.as_str().is_some_and(|request| {
                    !string_ids.contains_key(request) && request.parse::<usize>().is_err()
                }),
                _ => true,
            })
}

/// The per-module failure reported for a factory that extraction isolated.
pub(super) fn isolated_failure(error: FactoryNormalizationError) -> DetectedModuleFailure {
    match error {
        FactoryNormalizationError::RuntimeParameterReuse(parameter) => {
            DetectedModuleFailure::WebpackRuntimeParameterReuse {
                parameter: parameter.canonical_name(),
            }
        }
        FactoryNormalizationError::FreeNameCapture => DetectedModuleFailure::WebpackFreeNameCapture,
        FactoryNormalizationError::Fatal => DetectedModuleFailure::TranslatedFactoryNormalization,
    }
}

/// Derive a truthful JavaScript output filename from a webpack module id.
///
/// String ids preserve their sanitized resource path. Loader queries and URL
/// fragments are identities inside webpack's table, not filesystem path
/// components, so they are removed here; [`unique_webpack_module_filenames`]
/// then keeps multiple virtual modules for the same resource distinct.
/// Non-JavaScript source extensions are retained as provenance and followed by
/// `.js` (see [`module_path_filename`](super::module_path_filename)). Numeric ids keep webpack's
/// established `module-<id>.js` naming discipline.
pub(super) fn webpack_module_filename(module_id: &str) -> String {
    if module_id.parse::<i64>().is_ok() {
        return format!("module-{module_id}.js");
    }

    let resource_end = module_id
        .char_indices()
        .find_map(|(index, ch)| matches!(ch, '?' | '#').then_some(index))
        .unwrap_or(module_id.len());
    let resource = &module_id[..resource_end];
    if resource.is_empty() {
        return "unknown.js".to_string();
    }
    let path_like = resource.contains(['/', '\\', '.']) || resource_end != module_id.len();
    if !path_like {
        return super::sanitize_relative_path(&format!("module-{resource}.js"), "unknown.js");
    }

    super::module_path_filename(resource, "unknown.js")
}

/// Allocate webpack module filenames in table order before synthesizing any
/// consumer edge. Doing this at the id->filename boundary is required for
/// collisions such as `a.less` / `a.less.js` and queried virtual modules: a
/// later old-filename rewrite cannot recover which original id owned an edge
/// once two provisional filenames are identical.
pub(super) fn unique_webpack_module_filenames<'a>(
    module_ids: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut seen = HashSet::default();
    module_ids
        .into_iter()
        .map(|module_id| {
            let filename = webpack_module_filename(module_id);
            dedup_filename(
                &filename,
                &mut seen,
                FilenameDedupStyle::PathAware {
                    fallback_stem: "module",
                },
            )
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FactoryRuntimeParameter {
    Module,
    Exports,
    Loader,
}

impl FactoryRuntimeParameter {
    pub(super) fn canonical_name(self) -> &'static str {
        match self {
            Self::Module => "module",
            Self::Exports => "exports",
            Self::Loader => "require",
        }
    }
}

pub(super) struct ReusedRuntimeParameter {
    pub(super) kind: FactoryRuntimeParameter,
    pub(super) source: Atom,
    pub(super) binding: BindingId,
}

/// Resolve the binding used when a stripped webpack factory runtime parameter
/// is later reused as a writable local. Most parameter references resolve as
/// the synthetic module's unresolved binding. A `var load = load(id)` in the
/// factory's own function scope is special: in the original factory it
/// redeclares the parameter, but resolving the wrapper-free body gives that
/// declaration (and, through hoisting, every reference in the module scope) a
/// local context. Return that context so localization still models
/// JavaScript's parameter/`var` identity. The redeclaration may sit in a
/// nested block, and may lack an initializer: either way the declared name
/// still names the parameter, so it counts as reuse rather than as an
/// unrelated local the canonical rename would miss.
pub(super) fn runtime_parameter_reuse_binding(
    module: &Module,
    parameter: &Atom,
    unresolved_mark: Mark,
) -> Option<BindingId> {
    let unresolved_id = (
        parameter.clone(),
        SyntaxContext::empty().apply_mark(unresolved_mark),
    );
    let uses = BindingUseIndex::collect(module);
    if uses.has_direct_write(&unresolved_id) {
        return Some(unresolved_id);
    }

    let mut redeclarations = FunctionScopeVarNames {
        parameter,
        found: None,
    };
    module.visit_with(&mut redeclarations);
    redeclarations.found
}

/// The first `var` binding spelled `parameter` in the module's own function
/// scope; nested functions, arrows, and static blocks own their `var`s.
struct FunctionScopeVarNames<'a> {
    parameter: &'a Atom,
    found: Option<BindingId>,
}

impl Visit for FunctionScopeVarNames<'_> {
    fn visit_var_decl(&mut self, var: &VarDecl) {
        if var.kind == VarDeclKind::Var && self.found.is_none() {
            let ids: Vec<swc_core::ecma::ast::Id> = swc_core::ecma::utils::find_pat_ids(&var.decls);
            self.found = ids.into_iter().find(|id| id.0 == *self.parameter);
        }
        var.visit_children_with(self);
    }

    fn visit_function(&mut self, _: &swc_core::ecma::ast::Function) {}

    fn visit_constructor(&mut self, _: &swc_core::ecma::ast::Constructor) {}

    fn visit_arrow_expr(&mut self, _: &swc_core::ecma::ast::ArrowExpr) {}

    fn visit_static_block(&mut self, _: &swc_core::ecma::ast::StaticBlock) {}
}

pub(super) fn reused_runtime_parameters(
    module: &Module,
    parameters: &[Atom],
    unresolved_mark: Mark,
    normalizes_module_decorators: bool,
) -> Vec<ReusedRuntimeParameter> {
    let loader_is_reused = parameters.get(2).is_some_and(|loader| {
        runtime_parameter_reuse_binding(module, loader, unresolved_mark).is_some()
    });
    parameters
        .iter()
        .zip([
            FactoryRuntimeParameter::Module,
            FactoryRuntimeParameter::Exports,
            FactoryRuntimeParameter::Loader,
        ])
        .filter_map(|(parameter, kind)| {
            let mut binding = runtime_parameter_reuse_binding(module, parameter, unresolved_mark)?;
            if kind == FactoryRuntimeParameter::Module
                && normalizes_module_decorators
                && !loader_is_reused
                && parameters.get(2).is_some()
            {
                let mut without_runtime_decorators = module.clone();
                mask_module_decorator_writes(
                    &mut without_runtime_decorators,
                    parameter,
                    &parameters[2],
                    unresolved_mark,
                );
                binding = runtime_parameter_reuse_binding(
                    &without_runtime_decorators,
                    parameter,
                    unresolved_mark,
                )?;
            }
            Some(ReusedRuntimeParameter {
                kind,
                source: parameter.clone(),
                binding,
            })
        })
        .collect()
}

/// Webpack 5's `hmd` / `nmd` helpers return the module object they receive,
/// so `module = require.nmd(module)` stores the value the binding already
/// holds. `Webpack5RuntimeNormalizer` consumes the decorator in any expression
/// position; mask the same positions so those writes do not masquerade as a
/// second parameter lifetime during detection. Only the factory's own module
/// and loader bindings match, so a shadowing inner parameter keeps its write.
fn mask_module_decorator_writes(
    module: &mut Module,
    module_parameter: &Atom,
    loader_parameter: &Atom,
    unresolved_mark: Mark,
) {
    let unresolved_ctxt = SyntaxContext::empty().apply_mark(unresolved_mark);
    module.visit_mut_with(&mut ModuleDecoratorMask {
        module_id: (module_parameter.clone(), unresolved_ctxt),
        loader_id: (loader_parameter.clone(), unresolved_ctxt),
    });
}

struct ModuleDecoratorMask {
    module_id: BindingId,
    loader_id: BindingId,
}

impl VisitMut for ModuleDecoratorMask {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if is_module_decorator_assignment(expr, &self.module_id, &self.loader_id) {
            *expr = Expr::Ident(Ident::new(
                self.module_id.0.clone(),
                DUMMY_SP,
                self.module_id.1,
            ));
            return;
        }
        expr.visit_mut_children_with(self);
    }
}

fn is_module_decorator_assignment(
    expr: &Expr,
    module_id: &BindingId,
    loader_id: &BindingId,
) -> bool {
    let Expr::Assign(AssignExpr {
        op: AssignOp::Assign,
        left,
        right,
        ..
    }) = strip_parens(expr)
    else {
        return false;
    };
    let Some(module) = simple_assignment_ident(left) else {
        return false;
    };
    if module.sym != module_id.0 || module.ctxt != module_id.1 {
        return false;
    }
    let Expr::Call(call) = strip_parens(right) else {
        return false;
    };
    if call.args.len() != 1 || call.args[0].spread.is_some() {
        return false;
    }
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    let Expr::Member(MemberExpr { obj, prop, .. }) = strip_parens(callee) else {
        return false;
    };
    let Expr::Ident(loader) = strip_parens(obj) else {
        return false;
    };
    if loader.sym != loader_id.0 || loader.ctxt != loader_id.1 {
        return false;
    }
    if !matches!(prop, MemberProp::Ident(name) if matches!(name.sym.as_ref(), "hmd" | "nmd")) {
        return false;
    }
    matches!(strip_parens(&call.args[0].expr), Expr::Ident(argument)
        if argument.sym == module_id.0 && argument.ctxt == module_id.1)
}

/// Module-table identities available while separating a reused webpack loader
/// parameter's two lifetimes. Numeric IDs remain unambiguous even when absent
/// from the current table, so they may be canonicalized to `require(<id>)`
/// without inventing an ESM edge. String IDs are canonicalized only when a
/// table entry proves their output path.
pub(super) struct ReusedLoaderModuleIds<'a> {
    pub(super) from_filename: &'a str,
    pub(super) numeric: &'a HashMap<usize, String>,
    pub(super) string: &'a HashMap<String, String>,
    /// Webpack 5's runtime normalizer consumes `.g` / `.amdO` member reads.
    /// That proof permits those pure reads inside short-circuit expressions;
    /// webpack 4 has no equivalent normalization.
    pub(super) normalizes_conditional_runtime_members: bool,
}

impl ReusedLoaderModuleIds<'_> {
    fn rewrite_static_id(&self, expr: &mut Box<Expr>) -> bool {
        if let Some(id) = numeric_id_from_expr(expr) {
            if let Some(filename) = self.numeric.get(&id) {
                self.replace_with_path(expr, filename);
            }
            return true;
        }

        let Expr::Lit(Lit::Str(value)) = strip_parens(expr) else {
            return false;
        };
        let Some(key) = value.value.as_str() else {
            return false;
        };
        let Some(filename) = self.string.get(key) else {
            return false;
        };
        self.replace_with_path(expr, filename);
        true
    }

    fn replace_with_path(&self, expr: &mut Box<Expr>, filename: &str) {
        **expr = Expr::Lit(Lit::Str(Str {
            span: DUMMY_SP,
            value: relative_import_specifier(self.from_filename, filename).into(),
            raw: None,
        }));
    }
}

/// Separate a written factory parameter from its runtime value, by the first
/// of these that applies:
///
/// 1. [`localize_reused_runtime_parameter`] lifts the first write into a
///    `var` initializer.
/// 2. [`keep_written_exports_parameter`] keeps a written `exports` as the
///    module's own `exports` binding.
/// 3. [`split_reused_parameter_in_place`] leaves every write where it stands.
pub(super) fn separate_reused_runtime_parameter(
    module: &mut Module,
    parameter: &ReusedRuntimeParameter,
    loader: Option<&Atom>,
    unresolved_mark: Mark,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> Result<(), FactoryNormalizationError> {
    if localize_reused_runtime_parameter(
        module,
        parameter.kind,
        &parameter.source,
        &parameter.binding,
        unresolved_mark,
        module_ids,
    ) {
        return Ok(());
    }
    let mut failure = FactoryNormalizationError::RuntimeParameterReuse(parameter.kind);
    if parameter.kind == FactoryRuntimeParameter::Exports {
        match keep_written_exports_parameter(module, parameter, loader, unresolved_mark) {
            Ok(()) => return Ok(()),
            Err(error) => failure = error,
        }
    }
    if split_reused_parameter_in_place(module, parameter, unresolved_mark, module_ids) {
        return Ok(());
    }
    Err(failure)
}

/// Recover a webpack factory runtime parameter's second lifetime as a real
/// module-local binding before module calls and runtime helpers are normalized.
///
/// Minifiers commonly emit `value = load(id); load = /re/; ...`, or reuse the
/// `module` / `exports` parameters after their CommonJS work is complete. The
/// parameter is local in the original program, but the wrapper-free module
/// would otherwise print the second lifetime as an assignment to a free
/// runtime name. This routine first gives only the original lifetime
/// (top-level, immediate evaluation before the first write, plus that write's
/// RHS) its canonical `module`, `exports`, or `require` spelling. It then lifts
/// the write into a `var` initializer and scope-aware-renames every later use.
/// Running the ordinary webpack normalizers afterwards therefore cannot
/// mistake second-lifetime calls or member accesses for webpack operations.
/// Returns `false` when the boundary is not a supported, unconditional write
/// prefix.
fn localize_reused_runtime_parameter(
    module: &mut Module,
    kind: FactoryRuntimeParameter,
    parameter: &Atom,
    target: &BindingId,
    unresolved_mark: Mark,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> bool {
    // A parameter already carrying its canonical spelling cannot share that
    // emitted name with the original runtime references while retaining a
    // distinct local binding. Supporting it needs positional renaming rather
    // than this binding-wide lifetime split.
    if parameter.as_ref() == kind.canonical_name() {
        return false;
    }
    if has_hoisted_function_capture(module, target) {
        return false;
    }

    let mut candidate = module.clone();
    // Names the invented local must not take: everything the module declares
    // and every name it references as a global. A local spelled like a free
    // reference would capture that reference after printing.
    let mut used_names = collect_module_names(&candidate);
    used_names.extend(collect_free_reference_names(&candidate, unresolved_mark));
    let local_name = fresh_runtime_value_name(parameter, &mut used_names);
    let local = Ident::new(local_name.clone(), DUMMY_SP, target.1);

    let mut rebuilt = Vec::with_capacity(candidate.body.len() + 2);
    let mut items = std::mem::take(&mut candidate.body).into_iter();
    let mut localized = false;
    while let Some(mut item) = items.next() {
        if let Some(replacement) = lift_first_runtime_parameter_write(
            &mut item,
            kind,
            target,
            &local,
            unresolved_mark,
            &mut used_names,
            module_ids,
        ) {
            rebuilt.extend(replacement);
            rebuilt.extend(items);
            localized = true;
            break;
        }
        if !canonicalize_prewrite_item(&mut item, kind, target, unresolved_mark, module_ids) {
            return false;
        }
        rebuilt.push(item);
    }
    if !localized {
        return false;
    }
    candidate.body = rebuilt;
    if kind == FactoryRuntimeParameter::Exports
        && !commonjs_alias_chains_have_stable_default(&mut candidate, target, unresolved_mark)
    {
        return false;
    }

    rename_bindings_in_module(
        &mut candidate,
        &[BindingRename {
            old: target.clone(),
            new: local_name,
        }],
    );
    let remaining = BindingUseIndex::collect(&candidate);
    if remaining.use_count(target) != 0 || remaining.has_declaration(target) {
        return false;
    }
    // The parameter references resolved as the synthetic module's unresolved
    // binding, and the rename keeps that context. The localized `var` is a
    // real module-local binding; the driver re-resolves the prepared module at
    // the Phase 1 handoff, which gives it a local context before any rule
    // classifies identifiers by `unresolved_mark`.

    *module = candidate;
    true
}

/// Keep a written webpack `exports` parameter as the recovered module's own
/// `exports` binding, with every write in place, when
/// [`localize_reused_runtime_parameter`] cannot prove a lifetime boundary.
///
/// The original factory parameter is a module-local, writable binding that
/// starts as `module.exports`; webpack calls each factory as
/// `factory.call(module.exports, module, module.exports, require)`. A
/// recovered CommonJS module's `exports` is the same kind of binding (Node's
/// wrapper passes `module.exports` too), so `t = module.exports = value`
/// becomes `exports = module.exports = value` without inferring any alias
/// relation between the two names. `UnEsm` keeps a module that writes its
/// `exports` binding CommonJS. The `module` parameter is a writable wrapper
/// binding in Node too, but `UnEsm` does not keep a module that writes its
/// `module` binding CommonJS (`check_wrapper_write` marks only an `exports`
/// write as an escape), so keeping a `module` write could leave a free
/// `module` assignment in ESM output, and it is not kept here. Neither is a
/// loader write: the loader must stay canonical for module-id calls.
///
/// A top-level `var t = value` redeclares the parameter in the original
/// factory but resolves as a local in the wrapper-free module. Each such
/// declaration is lowered to the assignment `t = value` in place (a bare
/// `var t` is dropped) before the rename; a redeclaration in a position that
/// cannot be lowered to a statement keeps the factory opaque.
///
/// Webpack's runtime helpers take the exports object as an argument
/// (`require.r(exports)`, `require.d(exports, getters)`) only in harmony
/// modules, and later recovery reads them as definitions on the module's
/// exports object. A written `exports` passed to a loader member call breaks
/// that reading, so that shape keeps the factory opaque.
fn keep_written_exports_parameter(
    module: &mut Module,
    parameter: &ReusedRuntimeParameter,
    loader: Option<&Atom>,
    unresolved_mark: Mark,
) -> Result<(), FactoryNormalizationError> {
    debug_assert_eq!(parameter.kind, FactoryRuntimeParameter::Exports);
    let unresolved_ctxt = SyntaxContext::empty().apply_mark(unresolved_mark);
    let parameter_id: BindingId = (parameter.source.clone(), unresolved_ctxt);
    let mut candidate = module.clone();

    if parameter.binding != parameter_id {
        candidate.visit_mut_with(&mut ParameterRedeclarationLowering {
            target: &parameter.binding,
        });
        if BindingUseIndex::collect(&candidate).has_declaration(&parameter.binding) {
            return Err(FactoryNormalizationError::RuntimeParameterReuse(
                FactoryRuntimeParameter::Exports,
            ));
        }
        replace_binding(
            &mut candidate,
            &parameter.binding,
            &Ident::new(parameter.source.clone(), DUMMY_SP, unresolved_ctxt),
        );
    }

    let canonical = Atom::from(FactoryRuntimeParameter::Exports.canonical_name());
    if parameter.source != canonical {
        let rename = [BindingRename {
            old: parameter_id.clone(),
            new: canonical.clone(),
        }];
        if !super::deconflict_runtime_binding_renames(&mut candidate, &rename, None) {
            return Err(FactoryNormalizationError::FreeNameCapture);
        }
        replace_binding(
            &mut candidate,
            &parameter_id,
            &Ident::new(canonical.clone(), DUMMY_SP, unresolved_ctxt),
        );
    }

    let exports_id = (canonical, unresolved_ctxt);
    let loaders = [Some(Atom::from("require")), loader.cloned()]
        .into_iter()
        .flatten()
        .map(|sym| (sym, unresolved_ctxt))
        .collect::<Vec<_>>();
    if passes_binding_to_loader_member_call(&candidate, &exports_id, &loaders) {
        return Err(FactoryNormalizationError::RuntimeParameterReuse(
            FactoryRuntimeParameter::Exports,
        ));
    }

    *module = candidate;
    Ok(())
}

fn replace_binding(module: &mut Module, from: &BindingId, to: &Ident) {
    swc_core::ecma::utils::replace_ident(module, from.clone(), to);
}

/// Lowers `var target = value` statements to `target = value` in statement
/// lists, splitting a multi-declarator statement around the lowered
/// declarator so evaluation order is unchanged. Declarations elsewhere (a
/// `for` head, a destructuring pattern, a non-list statement position) are
/// left for the caller to detect.
struct ParameterRedeclarationLowering<'a> {
    target: &'a BindingId,
}

impl ParameterRedeclarationLowering<'_> {
    fn declares_target(&self, declarator: &VarDeclarator) -> bool {
        matches!(&declarator.name, Pat::Ident(binding)
            if binding.id.sym == self.target.0 && binding.id.ctxt == self.target.1)
    }

    fn lower(&self, stmt: Stmt) -> Vec<Stmt> {
        let Stmt::Decl(Decl::Var(var)) = stmt else {
            return vec![stmt];
        };
        if var.kind != VarDeclKind::Var
            || !var
                .decls
                .iter()
                .any(|declarator| self.declares_target(declarator))
        {
            return vec![Stmt::Decl(Decl::Var(var))];
        }

        let mut lowered = Vec::new();
        let mut pending = Vec::new();
        let flush = |pending: &mut Vec<VarDeclarator>, lowered: &mut Vec<Stmt>| {
            if !pending.is_empty() {
                let mut declaration = (*var).clone();
                declaration.decls = std::mem::take(pending);
                lowered.push(Stmt::Decl(Decl::Var(Box::new(declaration))));
            }
        };
        for declarator in var.decls.iter().cloned() {
            if !self.declares_target(&declarator) {
                pending.push(declarator);
                continue;
            }
            flush(&mut pending, &mut lowered);
            let (Pat::Ident(binding), Some(init)) = (declarator.name, declarator.init) else {
                continue;
            };
            lowered.push(Stmt::Expr(ExprStmt {
                span: declarator.span,
                expr: Box::new(Expr::Assign(AssignExpr {
                    span: declarator.span,
                    op: AssignOp::Assign,
                    left: AssignTarget::Simple(SimpleAssignTarget::Ident(binding)),
                    right: init,
                })),
            }));
        }
        flush(&mut pending, &mut lowered);
        lowered
    }
}

impl VisitMut for ParameterRedeclarationLowering<'_> {
    fn visit_mut_module_items(&mut self, items: &mut Vec<ModuleItem>) {
        items.visit_mut_children_with(self);
        let mut lowered = Vec::with_capacity(items.len());
        for item in items.drain(..) {
            match item {
                ModuleItem::Stmt(stmt) => {
                    lowered.extend(self.lower(stmt).into_iter().map(ModuleItem::Stmt));
                }
                item => lowered.push(item),
            }
        }
        *items = lowered;
    }

    fn visit_mut_stmts(&mut self, stmts: &mut Vec<Stmt>) {
        stmts.visit_mut_children_with(self);
        let mut lowered = Vec::with_capacity(stmts.len());
        for stmt in stmts.drain(..) {
            lowered.extend(self.lower(stmt));
        }
        *stmts = lowered;
    }
}

/// Whether `binding` is an argument of a call to a member of one of the
/// `loaders` bindings, such as `require.d(exports, getters)`.
fn passes_binding_to_loader_member_call(
    module: &Module,
    binding: &BindingId,
    loaders: &[BindingId],
) -> bool {
    struct Finder<'a> {
        binding: &'a BindingId,
        loaders: &'a [BindingId],
        found: bool,
    }

    impl Visit for Finder<'_> {
        fn visit_call_expr(&mut self, call: &CallExpr) {
            call.visit_children_with(self);
            let Callee::Expr(callee) = &call.callee else {
                return;
            };
            let Expr::Member(member) = strip_parens(callee) else {
                return;
            };
            let Expr::Ident(object) = strip_parens(&member.obj) else {
                return;
            };
            if !self
                .loaders
                .iter()
                .any(|loader| object.sym == loader.0 && object.ctxt == loader.1)
            {
                return;
            }
            self.found |= call.args.iter().any(|argument| {
                matches!(strip_parens(&argument.expr), Expr::Ident(ident)
                    if ident.sym == self.binding.0 && ident.ctxt == self.binding.1)
            });
        }
    }

    let mut finder = Finder {
        binding,
        loaders,
        found: false,
    };
    module.visit_with(&mut finder);
    finder.found
}

// Only admit a new CommonJS alias bridge when the later ESM pass can prove
// its default identity. Complex initializers or mutable defaults would bypass
// that proof and could lose property writes or leave free module references.
fn commonjs_alias_chains_have_stable_default(
    module: &mut Module,
    target: &BindingId,
    unresolved_mark: Mark,
) -> bool {
    let mut values = Vec::new();
    for item in &mut module.body {
        let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
            continue;
        };
        if let Some(initializer) = commonjs_exports_alias_chain_initializer_mut(
            &mut statement.expr,
            FactoryRuntimeParameter::Exports,
            target,
            unresolved_mark,
        ) {
            let Expr::Ident(value) = strip_parens(initializer) else {
                return false;
            };
            values.push((value.sym.clone(), value.ctxt));
        }
    }
    if values.is_empty() {
        return true;
    }
    let uses = BindingUseIndex::collect(module);
    if values
        .iter()
        .any(|value| !uses.has_declaration(value) || uses.has_direct_write(value))
    {
        return false;
    }
    let module_id = (
        Atom::from("module"),
        SyntaxContext::empty().apply_mark(unresolved_mark),
    );
    let mut writes = 0;
    for site in uses.use_sites(&module_id) {
        match &site.kind {
            UseKind::StaticMemberRead(property) if property.as_ref() == "exports" => {}
            UseKind::StaticMemberWrite(property) if property.as_ref() == "exports" => writes += 1,
            UseKind::TypeofOperand => {}
            _ => return false,
        }
    }
    let mut eval = crate::rules::eval_utils::DirectEvalPresence::default();
    module.visit_with(&mut eval);
    writes == 1 && !has_hoisted_function_capture(module, &module_id) && !eval.found
}

pub(super) fn fresh_runtime_value_name(parameter: &Atom, used_names: &mut HashSet<Atom>) -> Atom {
    let base = Atom::from(format!("_{parameter}"));
    if used_names.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = Atom::from(format!("_{parameter}_{suffix}"));
        if used_names.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn lift_first_runtime_parameter_write(
    item: &mut ModuleItem,
    kind: FactoryRuntimeParameter,
    target: &BindingId,
    local: &Ident,
    unresolved_mark: Mark,
    used_names: &mut HashSet<Atom>,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> Option<Vec<ModuleItem>> {
    match item {
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => {
            for index in 0..var.decls.len() {
                let declarator = &mut var.decls[index];
                let Some(init) = declarator.init.as_mut() else {
                    continue;
                };
                let redeclares_parameter = matches!(
                    &declarator.name,
                    Pat::Ident(binding)
                        if binding.id.sym == target.0 && binding.id.ctxt == target.1
                );
                let (initializer, sequence_prefix, remove_declarator) = if redeclares_parameter {
                    if var.kind != VarDeclKind::Var {
                        continue;
                    }
                    let initializer = canonicalize_parameter_initializer(
                        init.clone(),
                        kind,
                        target,
                        unresolved_mark,
                        module_ids,
                    )?;
                    (initializer, Vec::new(), true)
                } else if let Some(split) = split_mid_sequence_parameter_assignment(
                    init,
                    kind,
                    target,
                    unresolved_mark,
                    module_ids,
                    true,
                ) {
                    *init = split
                        .suffix
                        .expect("a consumed sequence boundary has a suffix");
                    (split.initializer, split.prefix, false)
                } else {
                    let Some(initializer) = take_leading_parameter_assignment(
                        init,
                        kind,
                        target,
                        unresolved_mark,
                        module_ids,
                    ) else {
                        continue;
                    };
                    (initializer, Vec::new(), false)
                };

                if !canonicalize_prewrite_declarators(
                    &mut var.decls[..index],
                    kind,
                    target,
                    unresolved_mark,
                    module_ids,
                ) {
                    return None;
                }
                let mut replacement = Vec::new();
                if index > 0 {
                    let mut before = (**var).clone();
                    before.decls = var.decls[..index].to_vec();
                    replacement.push(var_decl_item(before));
                }
                replacement.extend(sequence_prefix.into_iter().map(expr_item));
                replacement.extend(runtime_value_initializer_items(
                    local.clone(),
                    initializer,
                    unresolved_mark,
                    used_names,
                ));
                let mut after = (**var).clone();
                after.decls = if remove_declarator {
                    var.decls[index + 1..].to_vec()
                } else {
                    var.decls[index..].to_vec()
                };
                if !after.decls.is_empty() {
                    replacement.push(var_decl_item(after));
                }
                return Some(replacement);
            }
            None
        }
        ModuleItem::Stmt(Stmt::Expr(expr_stmt)) => {
            if let Some(replacement) = lift_commonjs_exports_alias_chain(
                &mut expr_stmt.expr,
                kind,
                target,
                unresolved_mark,
                local,
                module_ids,
            ) {
                return Some(replacement);
            }
            if let Some(split) = split_mid_sequence_parameter_assignment(
                &mut expr_stmt.expr,
                kind,
                target,
                unresolved_mark,
                module_ids,
                false,
            ) {
                let mut replacement = split.prefix.into_iter().map(expr_item).collect::<Vec<_>>();
                replacement.extend(runtime_value_initializer_items(
                    local.clone(),
                    split.initializer,
                    unresolved_mark,
                    used_names,
                ));
                if let Some(suffix) = split.suffix {
                    expr_stmt.expr = suffix;
                    replacement.push(item.clone());
                }
                return Some(replacement);
            }
            let initializer = take_leading_parameter_assignment(
                &mut expr_stmt.expr,
                kind,
                target,
                unresolved_mark,
                module_ids,
            )?;
            let mut replacement = runtime_value_initializer_items(
                local.clone(),
                initializer,
                unresolved_mark,
                used_names,
            );
            replacement.push(item.clone());
            Some(replacement)
        }
        ModuleItem::Stmt(Stmt::ForIn(for_in)) => {
            // A top-level `for (... in expr)` evaluates its right-hand side
            // exactly once before entering the loop. Preserve a consumed
            // first-write result by replacing it with the localized binding
            // in `expr`, then materialize that binding immediately before the
            // loop. This covers minified CommonJS alias resets such as
            // `(exports = module.exports = api).member = value` without
            // treating writes in the loop body as unconditional.
            let initializer = take_leading_parameter_assignment(
                &mut for_in.right,
                kind,
                target,
                unresolved_mark,
                module_ids,
            )?;
            let mut replacement = runtime_value_initializer_items(
                local.clone(),
                initializer,
                unresolved_mark,
                used_names,
            );
            replacement.push(item.clone());
            Some(replacement)
        }
        ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export)) => {
            let initializer = take_leading_parameter_assignment(
                &mut export.expr,
                kind,
                target,
                unresolved_mark,
                module_ids,
            )?;
            let mut replacement = runtime_value_initializer_items(
                local.clone(),
                initializer,
                unresolved_mark,
                used_names,
            );
            replacement.push(item.clone());
            Some(replacement)
        }
        _ => None,
    }
}

fn lift_commonjs_exports_alias_chain(
    expr: &mut Box<Expr>,
    kind: FactoryRuntimeParameter,
    target: &BindingId,
    unresolved_mark: Mark,
    local: &Ident,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> Option<Vec<ModuleItem>> {
    if let Some(initializer) =
        commonjs_exports_alias_chain_initializer_mut(expr, kind, target, unresolved_mark)
    {
        let normalized = canonicalize_parameter_initializer(
            initializer.clone(),
            kind,
            target,
            unresolved_mark,
            module_ids,
        )?;
        *initializer = normalized;
        return Some(vec![
            var_binding_declaration_item(local.clone()),
            expr_item(expr.clone()),
        ]);
    }

    let Expr::Seq(sequence) = strip_parens_mut(expr) else {
        return None;
    };
    let mut boundary_index = None;
    for (index, candidate) in sequence.exprs.iter_mut().enumerate() {
        let Some(initializer) =
            commonjs_exports_alias_chain_initializer_mut(candidate, kind, target, unresolved_mark)
        else {
            continue;
        };
        let normalized = canonicalize_parameter_initializer(
            initializer.clone(),
            kind,
            target,
            unresolved_mark,
            module_ids,
        )?;
        *initializer = normalized;
        boundary_index = Some(index);
        break;
    }
    let index = boundary_index?;
    if !sequence.exprs[..index].iter_mut().all(|prefix| {
        canonicalize_immediate_expression(prefix, kind, target, unresolved_mark, module_ids)
    }) {
        return None;
    }

    let mut replacement = sequence.exprs[..index]
        .iter()
        .cloned()
        .map(expr_item)
        .collect::<Vec<_>>();
    replacement.push(var_binding_declaration_item(local.clone()));
    replacement.push(expr_item(sequence.exprs[index].clone()));
    let suffix = sequence.exprs[index + 1..].to_vec();
    match suffix.len() {
        0 => {}
        1 => replacement.push(expr_item(
            suffix.into_iter().next().expect("single sequence suffix"),
        )),
        _ => replacement.push(expr_item(Box::new(Expr::Seq(SeqExpr {
            span: sequence.span,
            exprs: suffix,
        })))),
    }
    Some(replacement)
}

/// Match the exact right-to-left CommonJS bridge used by Ajv and similar
/// packages: `module.exports = exportsParam = value`.
///
/// The outer runtime assignment must remain in place: evaluating its left-hand
/// reference before `value` is part of JavaScript assignment order. We only
/// hoist an uninitialized local declaration, then the binding-wide rename below
/// turns the inner factory-parameter write into a write to that local without
/// reordering either assignment.
fn commonjs_exports_alias_chain_initializer_mut<'a>(
    expr: &'a mut Box<Expr>,
    kind: FactoryRuntimeParameter,
    target: &BindingId,
    unresolved_mark: Mark,
) -> Option<&'a mut Box<Expr>> {
    if kind != FactoryRuntimeParameter::Exports {
        return None;
    }
    let Expr::Assign(outer) = strip_parens_mut(expr) else {
        return None;
    };
    if outer.op != AssignOp::Assign
        || !is_unresolved_module_exports_target(&outer.left, unresolved_mark)
    {
        return None;
    }
    let Expr::Assign(inner) = strip_parens_mut(&mut outer.right) else {
        return None;
    };
    if inner.op != AssignOp::Assign
        || !simple_assignment_ident(&inner.left)
            .is_some_and(|ident| ident.sym == target.0 && ident.ctxt == target.1)
    {
        return None;
    }
    Some(&mut inner.right)
}

fn is_unresolved_module_exports_target(target: &AssignTarget, unresolved_mark: Mark) -> bool {
    let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = target else {
        return false;
    };
    matches!(member.obj.as_ref(), Expr::Ident(module)
        if module.sym.as_ref() == "module" && module.ctxt.outer() == unresolved_mark)
        && matches!(&member.prop, MemberProp::Ident(exports) if exports.sym.as_ref() == "exports")
}

fn take_leading_parameter_assignment(
    expr: &mut Box<Expr>,
    kind: FactoryRuntimeParameter,
    target: &BindingId,
    unresolved_mark: Mark,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> Option<Box<Expr>> {
    take_leading_parameter_assignment_expr(expr.as_mut(), kind, target, unresolved_mark, module_ids)
}

fn take_leading_parameter_assignment_expr(
    expr: &mut Expr,
    kind: FactoryRuntimeParameter,
    target: &BindingId,
    unresolved_mark: Mark,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> Option<Box<Expr>> {
    match expr {
        Expr::Assign(assign)
            if assign.op == AssignOp::Assign
                && simple_assignment_ident(&assign.left)
                    .is_some_and(|ident| ident.sym == target.0 && ident.ctxt == target.1) =>
        {
            let initializer = canonicalize_parameter_initializer(
                assign.right.clone(),
                kind,
                target,
                unresolved_mark,
                module_ids,
            )?;
            *expr = Expr::Ident(Ident::new(target.0.clone(), assign.span, target.1));
            Some(initializer)
        }
        Expr::Assign(assign) => match &mut assign.left {
            AssignTarget::Simple(SimpleAssignTarget::Member(member)) => {
                take_leading_parameter_assignment_expr(
                    member.obj.as_mut(),
                    kind,
                    target,
                    unresolved_mark,
                    module_ids,
                )
            }
            _ => None,
        },
        Expr::Paren(paren) => take_leading_parameter_assignment_expr(
            paren.expr.as_mut(),
            kind,
            target,
            unresolved_mark,
            module_ids,
        ),
        Expr::Seq(sequence) => sequence.exprs.first_mut().and_then(|first| {
            take_leading_parameter_assignment_expr(
                first.as_mut(),
                kind,
                target,
                unresolved_mark,
                module_ids,
            )
        }),
        Expr::Member(member) => take_leading_parameter_assignment_expr(
            member.obj.as_mut(),
            kind,
            target,
            unresolved_mark,
            module_ids,
        ),
        Expr::Call(call) => match &mut call.callee {
            Callee::Expr(callee) => take_leading_parameter_assignment_expr(
                callee.as_mut(),
                kind,
                target,
                unresolved_mark,
                module_ids,
            ),
            _ => None,
        },
        Expr::Bin(binary) => take_leading_parameter_assignment_expr(
            binary.left.as_mut(),
            kind,
            target,
            unresolved_mark,
            module_ids,
        ),
        Expr::Cond(cond) => take_leading_parameter_assignment_expr(
            cond.test.as_mut(),
            kind,
            target,
            unresolved_mark,
            module_ids,
        ),
        Expr::Unary(unary) => take_leading_parameter_assignment_expr(
            unary.arg.as_mut(),
            kind,
            target,
            unresolved_mark,
            module_ids,
        ),
        _ => None,
    }
}

/// Split a sequence at the first element that writes the parameter. The
/// element is either the write itself or an expression whose first evaluated
/// operand is the write, such as the member object in
/// `(param = value).key = other` (an inlined tsc enum whose temp reuses a dead
/// parameter). Everything evaluated before the write sits in earlier elements,
/// so those keep the runtime identity and the rest of the boundary element
/// follows the local.
///
/// A statement sequence discards every element's result, so its suffix may be
/// empty. A declaration initializer consumes the sequence's final value; a
/// direct write is supported there only when a real suffix supplies that
/// value, since lifting a final write through an outer consumer would require
/// broader value-flow reasoning. A boundary element that only starts with the
/// write stays in the suffix, so it still supplies the value.
fn split_mid_sequence_parameter_assignment(
    expr: &mut Box<Expr>,
    kind: FactoryRuntimeParameter,
    target: &BindingId,
    unresolved_mark: Mark,
    module_ids: &ReusedLoaderModuleIds<'_>,
    result_is_consumed: bool,
) -> Option<SplitParameterSequence> {
    let Expr::Seq(sequence) = strip_parens_mut(expr) else {
        return None;
    };
    let index = sequence
        .exprs
        .iter()
        .position(|candidate| BindingUseIndex::collect_expr(candidate).has_direct_write(target))?;

    let (initializer, boundary_rest) =
        if let Some(assignment) = direct_parameter_assignment(&sequence.exprs[index], target) {
            if result_is_consumed && index + 1 == sequence.exprs.len() {
                return None;
            }
            let initializer = canonicalize_parameter_initializer(
                assignment.right.clone(),
                kind,
                target,
                unresolved_mark,
                module_ids,
            )?;
            (initializer, None)
        } else {
            let mut boundary = sequence.exprs[index].clone();
            let initializer = take_leading_parameter_assignment(
                &mut boundary,
                kind,
                target,
                unresolved_mark,
                module_ids,
            )?;
            (initializer, Some(boundary))
        };

    let mut prefix = sequence.exprs[..index].to_vec();
    if !prefix.iter_mut().all(|expr| {
        canonicalize_immediate_expression(expr, kind, target, unresolved_mark, module_ids)
    }) {
        return None;
    }
    let suffix = boundary_rest
        .into_iter()
        .chain(sequence.exprs[index + 1..].iter().cloned())
        .collect::<Vec<_>>();
    let suffix = match suffix.len() {
        0 => None,
        1 => Some(suffix.into_iter().next().expect("single sequence suffix")),
        _ => Some(Box::new(Expr::Seq(SeqExpr {
            span: sequence.span,
            exprs: suffix,
        }))),
    };
    Some(SplitParameterSequence {
        initializer,
        prefix,
        suffix,
    })
}

struct SplitParameterSequence {
    initializer: Box<Expr>,
    prefix: Vec<Box<Expr>>,
    suffix: Option<Box<Expr>>,
}

fn direct_parameter_assignment<'a>(expr: &'a Expr, target: &BindingId) -> Option<&'a AssignExpr> {
    let Expr::Assign(assign) = strip_parens(expr) else {
        return None;
    };
    (assign.op == AssignOp::Assign
        && simple_assignment_ident(&assign.left)
            .is_some_and(|ident| ident.sym == target.0 && ident.ctxt == target.1))
    .then_some(assign)
}

/// The `param.name = value` assignment when `initializer` is exactly that:
/// `param.exports = value` for the reused `module` parameter, or any static
/// `param.name = value` for the reused `exports` parameter.
fn runtime_member_bridge_mut<'a>(
    initializer: &'a mut Box<Expr>,
    kind: FactoryRuntimeParameter,
    target: &BindingId,
) -> Option<&'a mut AssignExpr> {
    if kind == FactoryRuntimeParameter::Loader {
        return None;
    }
    let Expr::Assign(assign) = strip_parens_mut(initializer) else {
        return None;
    };
    let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assign.left else {
        return None;
    };
    let is_bridge = assign.op == AssignOp::Assign
        && matches!(member.obj.as_ref(), Expr::Ident(object)
            if object.sym == target.0 && object.ctxt == target.1)
        && matches!(&member.prop, MemberProp::Ident(name)
            if kind == FactoryRuntimeParameter::Exports || name.sym.as_ref() == "exports");
    is_bridge.then_some(assign)
}

fn canonicalize_parameter_initializer(
    mut initializer: Box<Expr>,
    kind: FactoryRuntimeParameter,
    target: &BindingId,
    unresolved_mark: Mark,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> Option<Box<Expr>> {
    // A function value is created now, but its body observes the localized
    // binding only after assignment. Other deferred bodies are rejected by the
    // immediate-expression visitor because their invocation timing is unknown.
    let root_function = matches!(strip_parens(&initializer), Expr::Fn(_) | Expr::Arrow(_));
    if root_function {
        return Some(initializer);
    }
    if let Some(bridge) = runtime_member_bridge_mut(&mut initializer, kind, target) {
        // `param = param.exports = value` or `param = param.name = value`
        // (UglifyJS `merge_vars` folding `var local = module.exports = value`
        // or `var local = exports.name = value` into the dead parameter). The
        // old value is read once, as the object of the member write, and that
        // read happens inside the right-hand side, before the parameter is
        // rebound. So it is the runtime `module` / `exports`, and only `value`
        // is checked as an ordinary initializer.
        let value = bridge.right.take();
        bridge.right =
            canonicalize_parameter_initializer(value, kind, target, unresolved_mark, module_ids)?;
        if let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &mut bridge.left {
            if let Expr::Ident(object) = member.obj.as_mut() {
                object.sym = Atom::from(kind.canonical_name());
            }
        }
        return Some(initializer);
    }
    if kind != FactoryRuntimeParameter::Loader {
        let mut safety = ReadBeforeWrite::new(target);
        initializer.visit_with(&mut safety);
        if safety.read_before_write {
            // Unlike loader calls and helpers, a raw `module` / `exports`
            // value has no wrapper-free ESM representation. Reading it while
            // establishing the second lifetime needs a runtime facade.
            return None;
        }
    }
    if !canonicalize_immediate_expression(
        &mut initializer,
        kind,
        target,
        unresolved_mark,
        module_ids,
    ) {
        return None;
    }

    if kind != FactoryRuntimeParameter::Loader {
        return Some(initializer);
    }
    let mut safety = ReadBeforeWrite::new(target);
    initializer.visit_with(&mut safety);
    (!safety.read_before_write).then_some(initializer)
}

fn canonicalize_prewrite_item(
    item: &mut ModuleItem,
    kind: FactoryRuntimeParameter,
    target: &BindingId,
    unresolved_mark: Mark,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> bool {
    match item {
        ModuleItem::Stmt(Stmt::Expr(stmt)) => canonicalize_immediate_expression(
            &mut stmt.expr,
            kind,
            target,
            unresolved_mark,
            module_ids,
        ),
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => canonicalize_prewrite_declarators(
            &mut var.decls,
            kind,
            target,
            unresolved_mark,
            module_ids,
        ),
        _ => !item_contains_binding(item, target),
    }
}

fn canonicalize_prewrite_declarators(
    declarators: &mut [VarDeclarator],
    kind: FactoryRuntimeParameter,
    target: &BindingId,
    unresolved_mark: Mark,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> bool {
    declarators.iter_mut().all(|declarator| {
        if pattern_contains_binding(&declarator.name, target) {
            let harmless_var_redeclaration = declarator.init.is_none()
                && matches!(
                    &declarator.name,
                    Pat::Ident(binding)
                        if binding.id.sym == target.0 && binding.id.ctxt == target.1
                );
            if !harmless_var_redeclaration {
                return false;
            }
        }
        declarator.init.as_mut().is_none_or(|init| {
            canonicalize_immediate_expression(init, kind, target, unresolved_mark, module_ids)
        })
    })
}

fn pattern_contains_binding(pattern: &Pat, target: &BindingId) -> bool {
    let mut finder = BindingFinder {
        target,
        found: false,
    };
    pattern.visit_with(&mut finder);
    finder.found
}

fn canonicalize_immediate_expression(
    expr: &mut Box<Expr>,
    kind: FactoryRuntimeParameter,
    target: &BindingId,
    unresolved_mark: Mark,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> bool {
    if kind != FactoryRuntimeParameter::Loader {
        let uses = BindingUseIndex::collect_expr(expr);
        if uses.has_direct_write(target) {
            return false;
        }
        let mut safety = ImmediateRuntimeValueSafety {
            target,
            valid: true,
        };
        expr.visit_with(&mut safety);
        if !safety.valid {
            return false;
        }
        crate::rules::rename_utils::rename_bindings(
            expr.as_mut(),
            &[BindingRename {
                old: target.clone(),
                new: Atom::from(kind.canonical_name()),
            }],
        );
        return true;
    }

    let mut canonicalizer = ImmediateLoaderCanonicalizer {
        target,
        module_ids,
        canonical_ctxt: SyntaxContext::empty().apply_mark(unresolved_mark),
        conditional_depth: 0,
        valid: true,
    };
    expr.visit_mut_with(&mut canonicalizer);
    canonicalizer.valid
}

struct ImmediateRuntimeValueSafety<'a> {
    target: &'a BindingId,
    valid: bool,
}

impl ImmediateRuntimeValueSafety<'_> {
    fn reject_if_captured<T>(&mut self, node: &T)
    where
        for<'a> T: VisitWith<BindingFinder<'a>>,
    {
        let mut finder = BindingFinder {
            target: self.target,
            found: false,
        };
        node.visit_with(&mut finder);
        self.valid &= !finder.found;
    }
}

impl Visit for ImmediateRuntimeValueSafety<'_> {
    fn visit_function(&mut self, function: &swc_core::ecma::ast::Function) {
        self.reject_if_captured(function);
    }

    fn visit_arrow_expr(&mut self, arrow: &swc_core::ecma::ast::ArrowExpr) {
        self.reject_if_captured(arrow);
    }

    fn visit_class(&mut self, class: &swc_core::ecma::ast::Class) {
        self.reject_if_captured(class);
    }

    fn visit_getter_prop(&mut self, getter: &GetterProp) {
        self.reject_if_captured(getter);
    }

    fn visit_setter_prop(&mut self, setter: &SetterProp) {
        self.reject_if_captured(setter);
    }
}

struct ImmediateLoaderCanonicalizer<'a, 'b> {
    target: &'a BindingId,
    module_ids: &'b ReusedLoaderModuleIds<'b>,
    canonical_ctxt: SyntaxContext,
    conditional_depth: usize,
    valid: bool,
}

impl ImmediateLoaderCanonicalizer<'_, '_> {
    fn is_target(&self, ident: &Ident) -> bool {
        ident.sym == self.target.0 && ident.ctxt == self.target.1
    }

    fn reject_if_captured<T>(&mut self, node: &T)
    where
        for<'c> T: VisitWith<BindingFinder<'c>>,
    {
        let mut finder = BindingFinder {
            target: self.target,
            found: false,
        };
        node.visit_with(&mut finder);
        self.valid &= !finder.found;
    }

    fn canonicalize_target_ident(&self, ident: &mut Ident) {
        ident.sym = Atom::from("require");
        ident.ctxt = self.canonical_ctxt;
    }

    fn conditional_runtime_member_is_supported(&self, prop: &MemberProp) -> bool {
        self.module_ids.normalizes_conditional_runtime_members
            && matches!(
                prop,
                MemberProp::Ident(name) if matches!(name.sym.as_ref(), "g" | "amdO")
            )
    }

    fn canonicalize_member_object(&mut self, member: &mut MemberExpr) {
        let Expr::Ident(object) = member.obj.as_mut() else {
            return;
        };
        if !self.is_target(object) {
            return;
        }
        if self.conditional_depth > 0 && !self.conditional_runtime_member_is_supported(&member.prop)
        {
            self.valid = false;
            return;
        }
        self.canonicalize_target_ident(object);
    }

    fn validate_loader_call(&mut self, call: &mut CallExpr) {
        let Callee::Expr(callee) = &mut call.callee else {
            return;
        };
        if matches!(callee.as_ref(), Expr::Ident(ident) if self.is_target(ident)) {
            if self.conditional_depth > 0
                || call.args.len() != 1
                || call.args[0].spread.is_some()
                || !self.module_ids.rewrite_static_id(&mut call.args[0].expr)
            {
                self.valid = false;
                return;
            }
            let Expr::Ident(loader) = callee.as_mut() else {
                unreachable!("the direct loader callee was matched above");
            };
            self.canonicalize_target_ident(loader);
            return;
        }

        let Expr::Member(MemberExpr { obj, prop, .. }) = callee.as_mut() else {
            return;
        };
        if !matches!(obj.as_ref(), Expr::Ident(ident) if self.is_target(ident)) {
            return;
        }
        if !matches!(prop, MemberProp::Ident(name) if name.sym.as_ref() == "bind") {
            if self.conditional_depth > 0 {
                // A call is not the pure `.g` / `.amdO` member read permitted
                // inside a short-circuit expression.
                self.valid = false;
            }
            return;
        }
        let valid_this = call.args.first().is_some_and(|arg| {
            arg.spread.is_none()
                && (matches!(arg.expr.as_ref(), Expr::Ident(ident) if self.is_target(ident))
                    || matches!(strip_parens(&arg.expr), Expr::Lit(Lit::Null(_))))
        });
        if self.conditional_depth > 0
            || call.args.len() != 2
            || !valid_this
            || call.args[1].spread.is_some()
            || !self.module_ids.rewrite_static_id(&mut call.args[1].expr)
        {
            self.valid = false;
            return;
        }
        let Expr::Ident(loader) = obj.as_mut() else {
            unreachable!("the bound loader object was matched above");
        };
        self.canonicalize_target_ident(loader);
        if let Expr::Ident(this_arg) = call.args[0].expr.as_mut() {
            if self.is_target(this_arg) {
                self.canonicalize_target_ident(this_arg);
            }
        }
    }
}

impl VisitMut for ImmediateLoaderCanonicalizer<'_, '_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if !self.valid {
            return;
        }
        let conditional = matches!(
            expr,
            Expr::Cond(_)
                | Expr::OptChain(_)
                | Expr::Bin(BinExpr {
                    op: BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::NullishCoalescing,
                    ..
                })
        );
        if conditional {
            self.conditional_depth += 1;
            expr.visit_mut_children_with(self);
            self.conditional_depth -= 1;
            return;
        }
        match expr {
            Expr::Call(call) => self.validate_loader_call(call),
            Expr::Assign(assign)
                if simple_assignment_ident(&assign.left)
                    .is_some_and(|ident| self.is_target(ident)) =>
            {
                self.valid = false;
                return;
            }
            _ => {}
        }
        expr.visit_mut_children_with(self);
    }

    fn visit_mut_ident(&mut self, ident: &mut Ident) {
        if self.is_target(ident) {
            // Passing the webpack loader itself through an arbitrary value
            // position needs a runtime facade. Only calls and runtime-member
            // uses have a wrapper-free representation here.
            self.valid = false;
        }
    }

    fn visit_mut_member_expr(&mut self, member: &mut MemberExpr) {
        self.canonicalize_member_object(member);
        if self.valid {
            member.visit_mut_children_with(self);
        }
    }

    fn visit_mut_function(&mut self, function: &mut swc_core::ecma::ast::Function) {
        self.reject_if_captured(function);
    }

    fn visit_mut_arrow_expr(&mut self, arrow: &mut swc_core::ecma::ast::ArrowExpr) {
        self.reject_if_captured(arrow);
    }

    fn visit_mut_class(&mut self, class: &mut swc_core::ecma::ast::Class) {
        self.reject_if_captured(class);
    }

    fn visit_mut_getter_prop(&mut self, getter: &mut GetterProp) {
        self.reject_if_captured(getter);
    }

    fn visit_mut_setter_prop(&mut self, setter: &mut SetterProp) {
        self.reject_if_captured(setter);
    }
}

/// Give the loader in `load(<id>)` and `load.bind(load, <id>)` its canonical
/// name and its id the output path. Returns `false` for a loader call that
/// has no static id; a call of another loader member is left to the caller.
pub(super) fn canonicalize_static_loader_call(
    call: &mut CallExpr,
    loader: &BindingId,
    canonical_ctxt: SyntaxContext,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> bool {
    let mut canonicalizer = ImmediateLoaderCanonicalizer {
        target: loader,
        module_ids,
        canonical_ctxt,
        conditional_depth: 0,
        valid: true,
    };
    canonicalizer.validate_loader_call(call);
    canonicalizer.valid
}

fn simple_assignment_ident(target: &AssignTarget) -> Option<&Ident> {
    match target {
        AssignTarget::Simple(SimpleAssignTarget::Ident(binding)) => Some(&binding.id),
        _ => None,
    }
}

fn runtime_value_initializer_items(
    local: Ident,
    mut initializer: Box<Expr>,
    unresolved_mark: Mark,
    used_names: &mut HashSet<Atom>,
) -> Vec<ModuleItem> {
    let mut captures = Vec::new();
    if !is_static_require_call(&initializer, unresolved_mark) {
        if let Some(require) = leading_static_require_mut(&mut initializer, unresolved_mark) {
            let local_name = fresh_dependency_name(used_names);
            let local = Ident::new(local_name, DUMMY_SP, SyntaxContext::empty());
            let require = Box::new(std::mem::replace(require, Expr::Ident(local.clone())));
            captures.push(var_binding_item(local, require));
        }
    }
    captures.push(var_binding_item(local, initializer));
    captures
}

fn var_binding_item(local: Ident, initializer: Box<Expr>) -> ModuleItem {
    var_decl_item(VarDecl {
        span: DUMMY_SP,
        ctxt: SyntaxContext::empty(),
        kind: VarDeclKind::Var,
        declare: false,
        decls: vec![VarDeclarator {
            span: DUMMY_SP,
            name: Pat::Ident(BindingIdent::from(local)),
            init: Some(initializer),
            definite: false,
        }],
    })
}

pub(super) fn var_binding_declaration_item(local: Ident) -> ModuleItem {
    var_decl_item(VarDecl {
        span: DUMMY_SP,
        ctxt: SyntaxContext::empty(),
        kind: VarDeclKind::Var,
        declare: false,
        decls: vec![VarDeclarator {
            span: DUMMY_SP,
            name: Pat::Ident(BindingIdent::from(local)),
            init: None,
            definite: false,
        }],
    })
}

fn expr_item(expr: Box<Expr>) -> ModuleItem {
    ModuleItem::Stmt(Stmt::Expr(ExprStmt {
        span: DUMMY_SP,
        expr,
    }))
}

fn var_decl_item(decl: VarDecl) -> ModuleItem {
    ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(decl))))
}

fn is_static_require_call(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Call(call) = strip_parens(expr) else {
        return false;
    };
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    matches!(callee.as_ref(), Expr::Ident(ident)
        if ident.sym.as_ref() == "require" && ident.ctxt.outer() == unresolved_mark)
        && call.args.len() == 1
        && call.args[0].spread.is_none()
        && matches!(call.args[0].expr.as_ref(), Expr::Lit(Lit::Str(_)))
}

/// Find a static loader call only along the expression's guaranteed first
/// evaluation path. Hoisting a later call across an earlier side effect would
/// change program order, so unsupported shapes deliberately return `None`.
fn leading_static_require_mut(expr: &mut Expr, unresolved_mark: Mark) -> Option<&mut Expr> {
    if is_static_require_call(expr, unresolved_mark) {
        return Some(expr);
    }

    match expr {
        Expr::Paren(paren) => leading_static_require_mut(&mut paren.expr, unresolved_mark),
        Expr::Seq(sequence) => sequence
            .exprs
            .first_mut()
            .and_then(|first| leading_static_require_mut(first, unresolved_mark)),
        Expr::Member(member) => leading_static_require_mut(&mut member.obj, unresolved_mark),
        Expr::Call(call) => match &mut call.callee {
            Callee::Expr(callee) => leading_static_require_mut(callee, unresolved_mark),
            _ => None,
        },
        Expr::Bin(binary) => leading_static_require_mut(&mut binary.left, unresolved_mark),
        Expr::Cond(cond) => leading_static_require_mut(&mut cond.test, unresolved_mark),
        Expr::Unary(unary) => leading_static_require_mut(&mut unary.arg, unresolved_mark),
        _ => None,
    }
}

fn fresh_dependency_name(used_names: &mut HashSet<Atom>) -> Atom {
    let base = Atom::from("_dependency");
    if used_names.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = Atom::from(format!("_dependency_{suffix}"));
        if used_names.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

pub(super) struct BindingFinder<'a> {
    pub(super) target: &'a BindingId,
    pub(super) found: bool,
}

impl Visit for BindingFinder<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        if ident.sym == self.target.0 && ident.ctxt == self.target.1 {
            self.found = true;
        }
    }
}

pub(super) fn has_hoisted_function_capture(module: &Module, target: &BindingId) -> bool {
    struct HoistedFunctionCapture<'a> {
        target: &'a BindingId,
        found: bool,
    }

    impl Visit for HoistedFunctionCapture<'_> {
        fn visit_fn_decl(&mut self, declaration: &swc_core::ecma::ast::FnDecl) {
            let mut finder = BindingFinder {
                target: self.target,
                found: false,
            };
            declaration.function.visit_with(&mut finder);
            self.found |= finder.found;
        }

        // Function expressions and arrows are not initialized before their
        // textual evaluation point. A declaration reached through an outer
        // deferred body therefore cannot run before the lifetime boundary.
        fn visit_function(&mut self, _: &swc_core::ecma::ast::Function) {}

        fn visit_arrow_expr(&mut self, _: &swc_core::ecma::ast::ArrowExpr) {}
    }

    let mut finder = HoistedFunctionCapture {
        target,
        found: false,
    };
    module.visit_with(&mut finder);
    finder.found
}

fn item_contains_binding(item: &ModuleItem, target: &BindingId) -> bool {
    let mut finder = BindingFinder {
        target,
        found: false,
    };
    item.visit_with(&mut finder);
    finder.found
}

/// Tracks the original parameter's value while evaluating the initializer of
/// its first lifted assignment. Reads are safe only after an inner simple
/// assignment has established the local value. A root function initializer is
/// skipped by the caller; nested closures are conservatively rejected because
/// the surrounding expression may invoke them immediately.
struct ReadBeforeWrite<'a> {
    target: &'a BindingId,
    initialized: bool,
    read_before_write: bool,
}

impl<'a> ReadBeforeWrite<'a> {
    fn new(target: &'a BindingId) -> Self {
        Self {
            target,
            initialized: false,
            read_before_write: false,
        }
    }
}

impl Visit for ReadBeforeWrite<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        if ident.sym == self.target.0 && ident.ctxt == self.target.1 && !self.initialized {
            self.read_before_write = true;
        }
    }

    fn visit_assign_expr(&mut self, assign: &AssignExpr) {
        if let Some(ident) = simple_assignment_ident(&assign.left) {
            if ident.sym == self.target.0 && ident.ctxt == self.target.1 {
                if assign.op != AssignOp::Assign && !self.initialized {
                    self.read_before_write = true;
                }
                assign.right.visit_with(self);
                self.initialized = true;
                return;
            }
        }
        assign.visit_children_with(self);
    }

    fn visit_cond_expr(&mut self, cond: &CondExpr) {
        cond.test.visit_with(self);
        let after_test = self.initialized;
        let mut consequent = Self {
            target: self.target,
            initialized: after_test,
            read_before_write: self.read_before_write,
        };
        cond.cons.visit_with(&mut consequent);
        let mut alternate = Self {
            target: self.target,
            initialized: after_test,
            read_before_write: self.read_before_write,
        };
        cond.alt.visit_with(&mut alternate);
        self.read_before_write = consequent.read_before_write || alternate.read_before_write;
        self.initialized = consequent.initialized && alternate.initialized;
    }

    fn visit_bin_expr(&mut self, binary: &BinExpr) {
        binary.left.visit_with(self);
        if matches!(
            binary.op,
            BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::NullishCoalescing
        ) {
            let after_left = self.initialized;
            let mut right = Self {
                target: self.target,
                initialized: after_left,
                read_before_write: self.read_before_write,
            };
            binary.right.visit_with(&mut right);
            self.read_before_write |= right.read_before_write;
            self.initialized = after_left && right.initialized;
            return;
        }
        binary.right.visit_with(self);
    }

    fn visit_function(&mut self, function: &swc_core::ecma::ast::Function) {
        let mut finder = BindingFinder {
            target: self.target,
            found: false,
        };
        function.visit_with(&mut finder);
        self.read_before_write |= finder.found && !self.initialized;
    }

    fn visit_arrow_expr(&mut self, arrow: &swc_core::ecma::ast::ArrowExpr) {
        let mut finder = BindingFinder {
            target: self.target,
            found: false,
        };
        arrow.visit_with(&mut finder);
        self.read_before_write |= finder.found && !self.initialized;
    }

    fn visit_class(&mut self, class: &swc_core::ecma::ast::Class) {
        let mut finder = BindingFinder {
            target: self.target,
            found: false,
        };
        class.visit_with(&mut finder);
        self.read_before_write |= finder.found && !self.initialized;
    }
}

/// Match `Array(<n>).concat([...])` — webpack's sparse-array header when the
/// smallest module id is non-zero. Returns the array literal and the id
/// offset `n`.
pub(super) fn split_array_concat(call: &CallExpr) -> Option<(&ArrayLit, usize)> {
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let Expr::Member(MemberExpr { obj, prop, .. }) = strip_parens(callee) else {
        return None;
    };
    let MemberProp::Ident(concat_ident) = prop else {
        return None;
    };
    if concat_ident.sym.as_ref() != "concat" {
        return None;
    }
    let Expr::Call(array_call) = strip_parens(obj) else {
        return None;
    };
    let Callee::Expr(array_callee) = &array_call.callee else {
        return None;
    };
    let Expr::Ident(array_ident) = strip_parens(array_callee) else {
        return None;
    };
    if array_ident.sym.as_ref() != "Array" {
        return None;
    }
    if array_call.args.len() != 1 || array_call.args[0].spread.is_some() {
        return None;
    }
    let id_offset = numeric_id_from_expr(&array_call.args[0].expr)?;
    if call.args.len() != 1 || call.args[0].spread.is_some() {
        return None;
    }
    let Expr::Array(array) = strip_parens(&call.args[0].expr) else {
        return None;
    };
    Some((array, id_offset))
}

/// A non-negative integer literal module id. Bounded to `i32::MAX`: real
/// module ids sit far below it, and an unbounded literal
/// (`Array(1e100).concat([...])`) would saturate the float→usize cast and
/// overflow the `id_offset + index` arithmetic downstream — including on
/// wasm32, where `usize` is 32 bits and even `u32::MAX + index` wraps.
pub(super) fn numeric_id_from_expr(expr: &Expr) -> Option<usize> {
    let Expr::Lit(Lit::Num(number)) = strip_parens(expr) else {
        return None;
    };
    let value = number.value;
    if value < 0.0 || value.fract() != 0.0 || value > f64::from(i32::MAX) {
        return None;
    }
    Some(value as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_names_use_delimited_suffixes() {
        let mut runtime_names = HashSet::from_iter([Atom::from("_value")]);
        assert_eq!(
            fresh_runtime_value_name(&Atom::from("value"), &mut runtime_names),
            "_value_2"
        );

        let mut dependency_names = HashSet::from_iter([Atom::from("_dependency")]);
        assert_eq!(
            fresh_dependency_name(&mut dependency_names),
            "_dependency_2"
        );
    }
}
