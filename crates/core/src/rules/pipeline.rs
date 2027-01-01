use std::cell::RefCell;
use std::rc::Rc;

use swc_core::common::Mark;
use swc_core::ecma::ast::Module;
use swc_core::ecma::visit::VisitMutWith;

use crate::facts::ModuleFactsMap;
use crate::interface_plan::InterfacePlan;
use crate::kept_require::LaterUnpackStages;
use crate::require_edges::ImportTags;
use crate::utils::directive_prologue::{collect_directives, parenthesize_new_directives};
use crate::DceMode;

use super::dead_decls::compute_pre_dead_decl_spans;
use super::dead_imports::{compute_pre_dead_import_spans, compute_pre_existing_import_spans};
use super::relative_namespace_import::{run_relative_namespace_import, RelativeNamespaceEvidence};
use super::transpiler_helper_utils::{LocalHelperContext, TranspilerHelperKind};
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleStage {
    Syntax,
    Helpers,
    Structural,
    Complex,
    Modernization,
    Cleanup,
}

type RuleRunner = for<'a> fn(&mut Module, RuleRunContext<'a>);
type RuleEnabled = for<'a> fn(RuleRunContext<'a>) -> bool;

#[derive(Clone, Copy)]
pub struct RuleDescriptor {
    pub id: &'static str,
    pub stage: RuleStage,
    pub requires: &'static [&'static str],
    run: RuleRunner,
    enabled: RuleEnabled,
}

impl RuleDescriptor {
    const fn gated(
        id: &'static str,
        stage: RuleStage,
        run: RuleRunner,
        enabled: RuleEnabled,
        requires: &'static [&'static str],
    ) -> Self {
        Self {
            id,
            stage,
            requires,
            run,
            enabled,
        }
    }

    fn is_enabled(self, ctx: RuleRunContext<'_>) -> bool {
        (self.enabled)(ctx)
    }

    fn run(self, module: &mut Module, ctx: RuleRunContext<'_>) {
        (self.run)(module, ctx);
    }
}

#[derive(Clone)]
struct RuleRunContext<'a> {
    unresolved_mark: Mark,
    rewrite_level: RewriteLevel,
    dce_mode: DceMode,
    /// Unpack's Phase 2 adopts a run of the rules after `UnEsm` through
    /// `UnReturn` made without these facts or the plan, in another `mode`,
    /// when `range_ignores_facts` (`driver/unpack/phases.rs`) holds. A rule
    /// in that range that reads the facts, the plan, or the mode in a new
    /// way must be covered there.
    module_facts: Option<&'a ModuleFactsMap>,
    current_filename: Option<&'a str>,
    call_required_plan: Option<&'a crate::rules::CallRequiredPlan>,
    local_helpers: Rc<RefCell<Option<Rc<LocalHelperContext>>>>,
    extracted_function_names: SharedExtractedFunctionNames,
    pre_dead: Option<Rc<PreDeadSet>>,
    mode: PipelineMode,
    import_tags: Option<&'a RefCell<ImportTags>>,
    interface_plan: Option<&'a InterfacePlan>,
    keep_commonjs: bool,
}

pub(super) struct PreDeadSet {
    pub decl_spans:
        crate::collections::HashSet<(swc_core::common::BytePos, swc_core::common::BytePos)>,
    pub preserved_import_spans:
        crate::collections::HashSet<(swc_core::common::BytePos, swc_core::common::BytePos)>,
}

impl RuleRunContext<'_> {
    fn local_helpers(&self, module: &Module) -> Rc<LocalHelperContext> {
        if let Some(local_helpers) = self.local_helpers.borrow().as_ref() {
            return Rc::clone(local_helpers);
        }

        let local_helpers = Rc::new(LocalHelperContext::collect_with_mark(
            module,
            self.unresolved_mark,
        ));
        *self.local_helpers.borrow_mut() = Some(Rc::clone(&local_helpers));
        local_helpers
    }

    fn invalidate_local_helpers(&self) {
        *self.local_helpers.borrow_mut() = None;
    }
}

fn always_enabled(_: RuleRunContext<'_>) -> bool {
    true
}

fn dead_code_elimination_enabled(ctx: RuleRunContext<'_>) -> bool {
    ctx.dce_mode.is_enabled()
}

fn standard_or_above(ctx: RuleRunContext<'_>) -> bool {
    ctx.rewrite_level >= RewriteLevel::Standard
}

/// Unpack's Phase 2 runs `ImportSourceRename` once its module is otherwise
/// final instead: after the late ESM recovery and its `SmartRename` pass,
/// source-map names, and the recovered-filename remap of import sources, so
/// the weakest naming evidence still goes last and reads the final source.
/// The Phase 1 prediction of that range follows Phase 2.
fn import_source_rename_enabled(ctx: RuleRunContext<'_>) -> bool {
    ctx.rewrite_level >= RewriteLevel::Standard
        && !matches!(
            ctx.mode,
            PipelineMode::UnpackPhase2 | PipelineMode::UnpackLatePrediction
        )
}

/// Unpack's Phase 2 runs `UnEsbuildKeepNames` on the finished module
/// instead, after the late ESM recovery's `SmartRename` and
/// `UnExportRename` passes and source-map names: a wrapper goes only when
/// its string equals the binding's final name. The Phase 1 prediction of
/// that range follows Phase 2.
fn un_esbuild_keep_names_enabled(ctx: RuleRunContext<'_>) -> bool {
    !matches!(
        ctx.mode,
        PipelineMode::UnpackPhase2 | PipelineMode::UnpackLatePrediction
    )
}

fn aggressive_only(ctx: RuleRunContext<'_>) -> bool {
    ctx.rewrite_level == RewriteLevel::Aggressive
}

macro_rules! runner {
    ($name:ident, |$ctx:ident| $rule:expr) => {
        fn $name(module: &mut Module, $ctx: RuleRunContext<'_>) {
            module.visit_mut_with(&mut $rule);
        }
    };
    ($name:ident, $rule:expr) => {
        fn $name(module: &mut Module, _: RuleRunContext<'_>) {
            module.visit_mut_with(&mut $rule);
        }
    };
}

macro_rules! define_rule_registry {
    (@requires) => {
        &[]
    };
    (@requires $($requires:literal),+ $(,)?) => {
        &[$($requires),+]
    };
    ($(
        ($id:literal, $stage:ident, $runner:ident, $enabled:ident $(, requires: [$($requires:literal),* $(,)?])?)
    ),+ $(,)?) => {
        pub static RULE_DESCRIPTORS: &[RuleDescriptor] = &[
            $(
                RuleDescriptor::gated(
                    $id,
                    RuleStage::$stage,
                    $runner,
                    $enabled,
                    define_rule_registry!(@requires $($($requires),*)?),
                ),
            )+
        ];

        static RULE_NAMES: &[&str] = &[
            $(
                $id,
            )+
        ];
    };
}

runner!(run_un_computed_properties, |ctx| {
    UnComputedProperties::new(ctx.rewrite_level)
});
runner!(run_simplify_sequence, |ctx| {
    SimplifySequence::new_with_level(ctx.unresolved_mark, ctx.rewrite_level)
});
runner!(run_flip_comparisons, |ctx| FlipComparisons::new(
    ctx.unresolved_mark
));
runner!(run_un_typeof_strict, UnTypeofStrict);

fn run_remove_void(module: &mut Module, ctx: RuleRunContext<'_>) {
    if RemoveVoid::should_run(module) {
        module.visit_mut_with(&mut RemoveVoid::new(ctx.unresolved_mark));
    }
}

runner!(run_unminify_booleans, UnminifyBooleans);
runner!(run_un_double_negation, UnDoubleNegation);
fn run_un_infinity(module: &mut Module, ctx: RuleRunContext<'_>) {
    if UnInfinity::should_run(module) {
        module.visit_mut_with(&mut UnInfinity::new(ctx.unresolved_mark));
    }
}
runner!(run_un_indirect_call, |ctx| UnIndirectCall::new(
    ctx.unresolved_mark,
    ctx.rewrite_level
));
runner!(run_un_typeof, UnTypeof);
runner!(run_un_numeric_literal, UnNumericLiteral);
runner!(run_un_string_escape, UnStringEscape);
runner!(run_un_bracket_notation, UnBracketNotation);
fn run_un_interop_require_default(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnInteropRequireDefault::run_with_helpers(
        module,
        local_helpers.as_ref(),
        InteropScope::RuntimeHelpers,
    );
    // Unwrapping `_interopRequireDefault(require("@babel/runtime/helpers/..."))` can
    // expose new runtime-path helpers (e.g. interopRequireWildcard) that were hidden
    // behind the default wrapper. Rebuild the cache so the next rule sees them.
    ctx.invalidate_local_helpers();
}

fn run_un_interop_require_wildcard(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnInteropRequireWildcard::run_with_helpers(
        module,
        local_helpers.as_ref(),
        InteropScope::RuntimeHelpers,
    );
}

fn run_un_to_consumable_array(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnToConsumableArray::run_with_helpers(
        module,
        ctx.unresolved_mark,
        local_helpers.as_ref(),
        ctx.module_facts,
        ctx.current_filename,
    );
}

fn run_un_object_spread(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnObjectSpread::run_with_helpers(
        module,
        ctx.unresolved_mark,
        local_helpers.as_ref(),
        ctx.module_facts,
        ctx.current_filename,
    );
}

fn run_un_object_spread_late(module: &mut Module, ctx: RuleRunContext<'_>) {
    run_un_object_spread(module, ctx.clone());
}

fn run_un_object_rest(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnObjectRest::run_with_helpers(
        module,
        ctx.unresolved_mark,
        local_helpers.as_ref(),
        ctx.module_facts,
        ctx.current_filename,
    );
}

fn run_un_object_rest_late(module: &mut Module, ctx: RuleRunContext<'_>) {
    run_un_object_rest(module, ctx.clone());
}

fn run_un_object_rest_after_async(module: &mut Module, ctx: RuleRunContext<'_>) {
    run_un_object_rest(module, ctx.clone());
    ctx.invalidate_local_helpers();
}

fn run_un_sliced_to_array(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnSlicedToArray::run_with_helpers(
        module,
        ctx.unresolved_mark,
        local_helpers.as_ref(),
        ctx.module_facts,
        ctx.current_filename,
        ctx.rewrite_level,
    );
}

fn run_un_define_property(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnDefineProperty::run_with_helpers(module, local_helpers.as_ref(), ctx.rewrite_level);
}
fn run_un_class_call_check(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnClassCallCheck::run_with_helpers(module, local_helpers.as_ref());
}

fn run_un_possible_constructor_return(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnPossibleConstructorReturn::run_with_helpers(module, local_helpers.as_ref());
}
fn run_un_assert_this_initialized(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnAssertThisInitialized::run_with_helpers(module, local_helpers.as_ref());
}
fn run_un_typeof_polyfill(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnTypeofPolyfill::run_with_helpers(module, local_helpers.as_ref());
}
runner!(run_un_curly_braces, UnCurlyBraces);
runner!(run_un_assignment_merging, |ctx| {
    UnAssignmentMerging::new(ctx.unresolved_mark)
});
runner!(run_un_webpack_interop, |ctx| UnWebpackInterop::new(
    ctx.unresolved_mark
));
/// Whether a single-file decompile runs `UnEsm`, the rule that turns
/// CommonJS into ESM.
///
/// A `.cjs` or `.cts` input is CommonJS whatever it contains: Node loads it
/// that way, so recovering ESM syntax into one produces a file the runtime
/// it is meant for cannot load. The extension is read through the same
/// classifier the output validator uses, so the validator and the pipeline
/// cannot disagree about it.
///
/// Unpack runs `UnEsm` for such a module instead, which keeps it CommonJS
/// itself and still lowers a webpack harmony module's `require.r`/`require.d`
/// calls, which the split output does not define.
///
/// A single file also stays in the module system it was written in below
/// standard. Its consumers are outside the output, so turning
/// `module.exports = x` into `export default x` changes what their
/// `require` returns (`single_file_esm_consumers`, a standard assumption).
/// Unpack recovers every module of the bundle together, consumers included,
/// and a factory still calls the bundler runtime (`require.r`, `require.d`)
/// that only `UnEsm` removes, so unpack runs it at every level.
pub(crate) fn single_file_runs_un_esm(filename: Option<&str>, level: RewriteLevel) -> bool {
    let script = filename.is_some_and(crate::output_validate::filename_keeps_commonjs);
    !script && level >= RewriteLevel::Standard
}

fn run_un_esm(module: &mut Module, ctx: RuleRunContext<'_>) {
    // Single-file decompilation only: in unpack the provider facts decide
    // (`provider_namespace_repair`).
    let single_file = ctx.mode == PipelineMode::SingleFile;
    if single_file && !single_file_runs_un_esm(ctx.current_filename, ctx.rewrite_level) {
        return;
    }
    // In unpack, a require of a CommonJS passthrough reads the module its
    // chain ends at, before anything below reads the sources.
    if let Some((plan, filename)) = ctx.interface_plan.zip(ctx.current_filename) {
        if crate::interface_plan::rewrite_passthrough_requires(
            module,
            ctx.unresolved_mark,
            &plan.passthrough_sources(filename),
        ) {
            ctx.invalidate_local_helpers();
        }
    }
    let mut local_helpers = ctx.local_helpers(module);
    // In unpack, the helpers other modules export, as barrier 0 proved them.
    // Only `UnEsm` reads them: the rules before it ran before the barrier.
    if let Some((plan, filename)) = ctx.interface_plan.zip(ctx.current_filename) {
        let bundled = plan.helper_sources(filename);
        if !bundled.is_empty() {
            local_helpers = Rc::new(
                (*local_helpers)
                    .clone()
                    .with_bundled_helpers(module, bundled),
            );
        }
    }
    // The evidence is read before `UnEsm` removes the `__esModule` marker and
    // unwraps interop calls.
    let mut relative_namespace = single_file
        .then(|| RelativeNamespaceEvidence::collect(module, ctx.unresolved_mark, &local_helpers));
    // A provider a consumer in the input writes to stays CommonJS, and so
    // does a written provider the late recovery must not convert.
    let keep_commonjs = ctx.keep_commonjs
        || ctx
            .interface_plan
            .zip(ctx.current_filename)
            .is_some_and(|(plan, filename)| plan.keeps_commonjs(filename));
    let whole_value_sources = ctx
        .interface_plan
        .zip(ctx.current_filename)
        .map(|(plan, filename)| plan.whole_value_sources(filename))
        .unwrap_or_default();
    let empty_value_sources = ctx
        .interface_plan
        .zip(ctx.current_filename)
        .map(|(plan, filename)| plan.empty_value_sources(filename))
        .unwrap_or_default();
    let mut rule = UnEsm::new(ctx.unresolved_mark, ctx.rewrite_level)
        .with_current_filename(ctx.current_filename)
        .with_written_exports(keep_commonjs)
        .with_empty_value_sources(empty_value_sources)
        .with_whole_value_sources(whole_value_sources)
        .with_local_helpers(local_helpers)
        .with_later_stages(ctx.mode.later_unpack_stages());
    module.visit_mut_with(&mut rule);
    if let Some(evidence) = relative_namespace.as_mut() {
        if rule.lowered_esbuild_namespace() {
            evidence.compiled_from_esm = true;
        }
        run_relative_namespace_import(module, evidence, ctx.unresolved_mark, rule.import_tags());
    }
    if let Some(tags) = ctx.import_tags {
        *tags.borrow_mut() = rule.take_import_tags();
    }
}
fn run_un_template_literal(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    let mut rule = if let Some(module_facts) = ctx.module_facts {
        UnTemplateLiteral::new_with_facts(ctx.rewrite_level, module_facts)
    } else {
        UnTemplateLiteral::new_with_level(ctx.rewrite_level)
    };
    rule.set_current_filename(ctx.current_filename);
    rule.run_with_helpers(module, local_helpers.as_ref());
}
runner!(run_un_while_loop, UnWhileLoop);
runner!(run_un_type_constructor, |ctx| UnTypeConstructor::new(
    ctx.unresolved_mark,
    ctx.rewrite_level
));
runner!(run_un_builtin_prototype, |ctx| UnBuiltinPrototype::new(
    ctx.unresolved_mark,
    ctx.rewrite_level
));
runner!(run_un_argument_spread, |ctx| UnArgumentSpread::new(
    ctx.unresolved_mark,
    ctx.rewrite_level
));
runner!(run_un_array_concat_spread, |ctx| {
    UnArrayConcatSpread::new_with_level(ctx.rewrite_level)
});
runner!(run_un_array_concat_spread_rest, |ctx| {
    UnArrayConcatSpreadRest::new(ctx.unresolved_mark, ctx.rewrite_level)
});
runner!(run_un_spread_array_literal, UnSpreadArrayLiteral);
runner!(run_object_assign_spread, |ctx| {
    ObjectAssignSpread::new_with_level(ctx.unresolved_mark, ctx.rewrite_level)
});
runner!(run_un_variable_merging_decls_only, |ctx| {
    UnVariableMergingDeclsOnly::new(ctx.unresolved_mark)
});
fn run_un_builtin_aliases(module: &mut Module, ctx: RuleRunContext<'_>) {
    let mut rule = UnBuiltinAliases::new(ctx.unresolved_mark);
    if rule.run(module) {
        ctx.invalidate_local_helpers();
    }
}
runner!(run_un_variable_merging, |ctx| UnVariableMerging::new(
    ctx.unresolved_mark
));
runner!(run_un_nullish_coalescing, |ctx| UnNullishCoalescing::new(
    ctx.unresolved_mark,
    ctx.rewrite_level
));
runner!(run_un_optional_chaining, |ctx| UnOptionalChaining::new(
    ctx.unresolved_mark,
    ctx.rewrite_level
));
runner!(run_un_iife, |ctx| UnIife::new(ctx.rewrite_level));
runner!(run_extract_inlined_function, |ctx| {
    ExtractInlinedFunction::new_with_extracted_function_names(
        ctx.rewrite_level,
        Rc::clone(&ctx.extracted_function_names),
    )
});
fn run_un_conditionals(module: &mut Module, ctx: RuleRunContext<'_>) {
    module.visit_mut_with(&mut UnConditionals::new(ctx.unresolved_mark));
    // UnConditionals rewrites ternary helper bodies (e.g. _defineProperty with
    // _toPropertyKey) into if/else form. This changes helper shapes, so rebuild
    // the cache so UnClassFields and UnDefineProperty see the expanded bodies.
    ctx.invalidate_local_helpers();
}
fn run_un_conditionals_nested(module: &mut Module, ctx: RuleRunContext<'_>) {
    module.visit_mut_with(&mut UnConditionals::with_nested_actions(
        ctx.unresolved_mark,
    ));
    ctx.invalidate_local_helpers();
}
runner!(run_un_parameters, |ctx| UnParameters::new(
    ctx.unresolved_mark,
    ctx.rewrite_level
));
/// A `.cjs`/`.cts` module stays CommonJS, so `UnEnum` folds no enum into an
/// `export` there: without the mark it reads no `exports.Name` argument.
fn run_un_enum(module: &mut Module, ctx: RuleRunContext<'_>) {
    let mut rule = if ctx
        .current_filename
        .is_some_and(crate::output_validate::filename_keeps_commonjs)
    {
        UnEnum::new()
    } else {
        UnEnum::new_with_mark(ctx.unresolved_mark)
    };
    module.visit_mut_with(&mut rule);
}
runner!(run_un_jsx, |ctx| UnJsx::new_with_level(
    ctx.unresolved_mark,
    ctx.rewrite_level
));
fn run_un_es6_class(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    let pin_exports =
        crate::rules::pinned_export_names(ctx.call_required_plan, ctx.current_filename);
    UnEs6Class::run_with_helpers(
        module,
        ctx.unresolved_mark,
        ctx.rewrite_level,
        local_helpers.as_ref(),
        pin_exports,
    );
}
fn run_un_class_fields(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnClassFields::new_with_mark(ctx.unresolved_mark, ctx.rewrite_level)
        .run_with_helpers(module, local_helpers.as_ref());
}
fn run_un_regenerator(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnRegenerator::run_with_helpers(
        module,
        ctx.unresolved_mark,
        ctx.module_facts,
        ctx.current_filename,
        local_helpers.as_ref(),
    );
}

fn run_un_async_await(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    UnAsyncAwait::run_with_helpers(
        module,
        ctx.unresolved_mark,
        local_helpers.as_ref(),
        ctx.module_facts,
        ctx.current_filename,
    );
    // UnEs6Class runs before async recovery, so a Babel class whose
    // `_createClass` descriptors include an async method (an
    // `asyncToGenerator` wrapper call until UnRegenerator collapses it) stays
    // a wrapper there. Recover it now that the method is a function.
    if UnEs6Class::create_class_has_async_method(
        module,
        ctx.unresolved_mark,
        local_helpers.as_ref(),
    ) {
        run_un_es6_class(module, ctx.clone());
        run_un_assert_this_initialized(module, ctx);
    }
}
runner!(run_un_undefined_init, |ctx| UnUndefinedInit::new(
    ctx.unresolved_mark
));
fn run_merge_declaration_init(module: &mut Module, ctx: RuleRunContext<'_>) {
    module.visit_mut_with(&mut MergeDeclarationInit::new(ctx.rewrite_level));
    // ClassExpressionToDeclaration runs long before this rule, which merges
    // `let C; C = class { ... };` into `const C = class { ... }`. Promote those
    // now; the rule returns at once when no `const C = class` remains.
    module.visit_mut_with(&mut ClassExpressionToDeclaration);
}
runner!(run_var_decl_to_let_const, |ctx| {
    VarDeclToLetConst::new_with_level(ctx.unresolved_mark, ctx.rewrite_level)
});
runner!(
    run_class_expression_to_declaration,
    ClassExpressionToDeclaration
);
runner!(run_obj_shorthand, ObjShorthand);
fn run_un_prototype_class(module: &mut Module, ctx: RuleRunContext<'_>) {
    let pin_exports =
        crate::rules::pinned_export_names(ctx.call_required_plan, ctx.current_filename);
    let class_call_check_helpers = ctx
        .local_helpers(module)
        .helpers_of_kind(TranspilerHelperKind::ClassCallCheck)
        .into_keys()
        .collect();
    let mut rule = UnPrototypeClass::with_pins(pin_exports)
        .with_class_call_check_helpers(class_call_check_helpers)
        .with_unresolved_mark(ctx.unresolved_mark);
    module.visit_mut_with(&mut rule);
    // VarDeclToLetConst has to run first (nested candidates must already be
    // `const`), and it keeps a `var` that a hoisted function declaration
    // before it reads. A class is not hoisted, so a constructor turned into a
    // class can release such a `var`: decide those bindings again.
    if rule.converted() {
        module.visit_mut_with(&mut VarDeclToLetConst::new_with_level(
            ctx.unresolved_mark,
            ctx.rewrite_level,
        ));
    }
}
runner!(run_exponent, |ctx| Exponent::new(ctx.unresolved_mark));
runner!(run_arg_rest, |ctx| ArgRest::new_with_mark(
    ctx.unresolved_mark,
    ctx.rewrite_level
));
runner!(run_un_rest_array_copy, |ctx| UnRestArrayCopy::new(
    ctx.unresolved_mark
));
runner!(run_arrow_function, |ctx| ArrowFunction::new_with_level(
    ctx.unresolved_mark,
    ctx.rewrite_level
));
runner!(run_un_namespace, UnNamespace);
runner!(run_arrow_return, ArrowReturn);
fn run_un_for_of(module: &mut Module, ctx: RuleRunContext<'_>) {
    if !UnForOf::should_run_with_level(ctx.rewrite_level, module) {
        return;
    }
    let local_helpers = ctx.local_helpers(module);
    let mut rule = if let Some(module_facts) = ctx.module_facts {
        UnForOf::new_with_mark_and_facts(ctx.unresolved_mark, ctx.rewrite_level, module_facts)
    } else {
        UnForOf::new_with_mark(ctx.unresolved_mark, ctx.rewrite_level)
    };
    rule.set_current_filename(ctx.current_filename);
    rule.run_with_helpers(module, local_helpers.as_ref());
}
runner!(run_un_webpack_define_getters, |ctx| {
    UnWebpackDefineGetters::new(ctx.unresolved_mark)
});
runner!(run_un_webpack_object_getters, |ctx| {
    UnWebpackObjectGetters::new(ctx.unresolved_mark)
});
runner!(run_import_dedup, ImportDedup);
runner!(run_un_import_rename, |ctx| UnImportRename::new(
    ctx.unresolved_mark
));
runner!(run_un_export_rename, |ctx| UnExportRename::new(
    ctx.unresolved_mark
));
fn run_un_destructuring(module: &mut Module, ctx: RuleRunContext<'_>) {
    let local_helpers = ctx.local_helpers(module);
    let mut rule = UnDestructuring::new_with_helpers(
        ctx.unresolved_mark,
        ctx.rewrite_level,
        local_helpers.as_ref(),
    );
    module.visit_mut_with(&mut rule);

    let consumed_helpers = rule.consumed_sliced_to_array_helpers();
    if consumed_helpers.is_empty() {
        return;
    }

    local_helpers.remove_helpers_with_dependencies(
        module,
        consumed_helpers
            .into_iter()
            .map(|key| (key, TranspilerHelperKind::SlicedToArray))
            .collect(),
    );
    ctx.invalidate_local_helpers();
}
runner!(run_un_to_array, |ctx| UnToArray::new_with_mark(
    ctx.unresolved_mark
));
runner!(run_smart_inline, |ctx| SmartInline::new_with_mark(
    ctx.rewrite_level,
    ctx.unresolved_mark
));
runner!(run_un_esbuild_cjs_wrapper, |ctx| {
    UnEsbuildCjsWrapper::new(ctx.unresolved_mark)
});
runner!(run_smart_rename, |ctx| SmartRename::new(
    ctx.unresolved_mark
));
runner!(run_smart_rename_second_pass, |ctx| {
    SmartRenameSecondPass::new_with_extracted_function_names(
        ctx.unresolved_mark,
        Rc::clone(&ctx.extracted_function_names),
    )
});
runner!(run_import_source_rename, |ctx| ImportSourceRename::new(
    ctx.unresolved_mark
));
runner!(run_un_esbuild_keep_names, |ctx| UnEsbuildKeepNames::new(
    ctx.unresolved_mark
));
runner!(run_dead_uninitialized_decls, DeadUninitializedDecls);

fn run_dead_decls(module: &mut Module, ctx: RuleRunContext<'_>) {
    match ctx.dce_mode {
        DceMode::Full => module.visit_mut_with(&mut DeadDecls::full()),
        DceMode::TransformOnly => {
            if let Some(pre_dead) = ctx.pre_dead.as_ref() {
                module.visit_mut_with(&mut DeadDecls::delta(&pre_dead.decl_spans));
            }
        }
        DceMode::Off => {}
    }
}

fn run_dead_imports(module: &mut Module, ctx: RuleRunContext<'_>) {
    match ctx.dce_mode {
        DceMode::Full => module.visit_mut_with(&mut DeadImports::full()),
        DceMode::TransformOnly => {
            if let Some(pre_dead) = ctx.pre_dead.as_ref() {
                module.visit_mut_with(&mut DeadImports::delta(&pre_dead.preserved_import_spans));
            }
        }
        DceMode::Off => {}
    }
}
runner!(run_un_return, |ctx| UnReturn::new(ctx.unresolved_mark));

define_rule_registry! {
    // Must precede SimplifySequence: Babel's loose computed-properties output
    // is a comma expression, and splitting it into statements destroys the
    // object-building shape this rule folds back into a literal.
    ("UnComputedProperties", Syntax, run_un_computed_properties, standard_or_above),
    ("SimplifySequence", Syntax, run_simplify_sequence, always_enabled, requires: [
        "UnComputedProperties"
    ]),
    // FlipComparisons moves `Infinity` to the right-hand side but not the
    // `1 / 0` it is minified to, so the division must be decoded first.
    ("UnInfinity", Syntax, run_un_infinity, always_enabled),
    ("FlipComparisons", Syntax, run_flip_comparisons, always_enabled, requires: [
        "UnInfinity"
    ]),
    ("UnTypeofStrict", Syntax, run_un_typeof_strict, always_enabled),
    ("RemoveVoid", Syntax, run_remove_void, always_enabled, requires: [
        "SimplifySequence"
    ]),
    ("UnminifyBooleans", Syntax, run_unminify_booleans, always_enabled),
    ("UnDoubleNegation", Syntax, run_un_double_negation, always_enabled),
    ("UnIndirectCall", Syntax, run_un_indirect_call, always_enabled),
    ("UnTypeof", Syntax, run_un_typeof, always_enabled),
    ("UnNumericLiteral", Syntax, run_un_numeric_literal, always_enabled),
    ("UnStringEscape", Syntax, run_un_string_escape, always_enabled),
    ("UnBracketNotation", Syntax, run_un_bracket_notation, always_enabled),
    ("UnInteropRequireDefault", Helpers, run_un_interop_require_default, always_enabled, requires: [
        "UnIndirectCall",
        "UnBracketNotation"
    ]),
    ("UnInteropRequireWildcard", Helpers, run_un_interop_require_wildcard, always_enabled, requires: [
        "UnIndirectCall",
        "UnBracketNotation"
    ]),
    ("UnToConsumableArray", Helpers, run_un_to_consumable_array, always_enabled),
    ("UnObjectSpread", Helpers, run_un_object_spread, always_enabled),
    ("UnObjectRest", Helpers, run_un_object_rest, always_enabled, requires: [
        "UnBracketNotation"
    ]),
    ("UnSlicedToArray", Helpers, run_un_sliced_to_array, always_enabled),
    // Strips guards already in class syntax so UnClassFields sees field
    // initializers first. Guards in functions wait for UnClassCallCheck2.
    ("UnClassCallCheck", Helpers, run_un_class_call_check, always_enabled),
    ("UnPossibleConstructorReturn", Helpers, run_un_possible_constructor_return, always_enabled),
    ("UnTypeofPolyfill", Helpers, run_un_typeof_polyfill, always_enabled),
    // UnEsm prerequisites: add braces to enable assignment splitting, split
    // chained assignments, and resolve webpack interop getters. UnEsm removes
    // the __esModule marker itself, only from a module it converts. These
    // dependencies are documented in docs/rule-dependency-inventory.md.
    ("UnCurlyBraces", Helpers, run_un_curly_braces, always_enabled),
    ("SimplifySequence2", Helpers, run_simplify_sequence, always_enabled, requires: [
        "UnCurlyBraces"
    ]),
    ("UnAssignmentMerging", Helpers, run_un_assignment_merging, always_enabled, requires: [
        "UnCurlyBraces"
    ]),
    ("UnVariableMergingDeclsOnly", Helpers, run_un_variable_merging_decls_only, always_enabled, requires: [
        "UnAssignmentMerging"
    ]),
    ("UnBuiltinAliases", Helpers, run_un_builtin_aliases, standard_or_above, requires: [
        "UnVariableMergingDeclsOnly"
    ]),
    ("UnWebpackInterop", Helpers, run_un_webpack_interop, always_enabled, requires: [
        "UnBracketNotation"
    ]),
    ("UnEsm", Helpers, run_un_esm, always_enabled, requires: [
        "UnInteropRequireDefault",
        "UnInteropRequireWildcard",
        "UnCurlyBraces",
        "UnAssignmentMerging",
        "UnVariableMergingDeclsOnly",
        "UnWebpackInterop"
    ]),
    ("UnObjectSpread2", Helpers, run_un_object_spread_late, always_enabled, requires: [
        "UnEsm"
    ]),
    ("UnObjectRest2", Helpers, run_un_object_rest_late, always_enabled, requires: [
        "UnObjectSpread2"
    ]),
    ("UnSlicedToArray2", Helpers, run_un_sliced_to_array, always_enabled, requires: [
        "UnObjectRest2"
    ]),
    ("UnTemplateLiteral", Structural, run_un_template_literal, always_enabled),
    ("UnTypeConstructor", Structural, run_un_type_constructor, aggressive_only),
    ("UnBuiltinPrototype", Structural, run_un_builtin_prototype, standard_or_above),
    ("UnArgumentSpread", Structural, run_un_argument_spread, always_enabled),
    ("UnArrayConcatSpread", Structural, run_un_array_concat_spread, always_enabled),
    ("UnSpreadArrayLiteral", Structural, run_un_spread_array_literal, always_enabled, requires: [
        "UnToConsumableArray",
        "UnArgumentSpread",
        "UnArrayConcatSpread"
    ]),
    ("ObjectAssignSpread", Structural, run_object_assign_spread, always_enabled),
    ("UnVariableMerging", Structural, run_un_variable_merging, always_enabled),
    ("UnNullishCoalescing", Structural, run_un_nullish_coalescing, always_enabled),
    ("UnOptionalChaining", Structural, run_un_optional_chaining, always_enabled),
    ("UnIife", Complex, run_un_iife, always_enabled),
    ("UnConditionals", Complex, run_un_conditionals, always_enabled, requires: [
        "UnNullishCoalescing",
        "UnOptionalChaining"
    ]),
    ("UnOptionalChaining2", Complex, run_un_optional_chaining, always_enabled, requires: [
        "UnConditionals"
    ]),
    ("UnParameters", Complex, run_un_parameters, always_enabled, requires: [
        "FlipComparisons",
        "RemoveVoid",
        "UnConditionals",
        "UnCurlyBraces"
    ]),
    // UnParameters can remove a for-loop initializer, exposing `for(; test;)`.
    ("UnWhileLoop", Complex, run_un_while_loop, always_enabled, requires: [
        "UnParameters"
    ]),
    // UnParameters leaves canonical arguments-copy loops intact. Use those
    // loops as positive Array proof before UnEs6Class consumes the surrounding
    // Babel inheritance wrapper, then flatten the newly built argument array.
    ("UnArrayConcatSpreadRest", Complex, run_un_array_concat_spread_rest, standard_or_above, requires: [
        "UnParameters"
    ]),
    ("UnSpreadArrayLiteral2", Complex, run_un_spread_array_literal, standard_or_above, requires: [
        "UnArrayConcatSpreadRest"
    ]),
    ("UnEnum", Complex, run_un_enum, always_enabled),
    ("UnJsx", Complex, run_un_jsx, standard_or_above),
    ("UnEs6Class", Complex, run_un_es6_class, always_enabled, requires: [
        "UnPossibleConstructorReturn",
        "UnIife",
        "UnSpreadArrayLiteral2"
    ]),
    // UnEs6Class can expose nested _assertThisInitialized(this) calls after
    // constructor recovery.
    ("UnAssertThisInitialized", Complex, run_un_assert_this_initialized, always_enabled, requires: [
        "UnEs6Class"
    ]),
    ("UnClassFields", Complex, run_un_class_fields, always_enabled, requires: [
        "UnEs6Class"
    ]),
    // UnConditionals expands compact Babel _defineProperty helpers into the
    // if/else shape recognized by UnDefineProperty. Run after UnClassFields so
    // Babel class-field helper calls can still prove class field provenance.
    ("UnDefineProperty", Complex, run_un_define_property, always_enabled, requires: [
        "UnConditionals",
        "UnClassFields"
    ]),
    ("UnRegenerator", Complex, run_un_regenerator, always_enabled),
    ("UnAsyncAwait", Complex, run_un_async_await, always_enabled, requires: [
        "UnEsm"
    ]),
    // Async/regenerator recovery can expose assignment-form object rest.
    ("UnObjectRest3", Complex, run_un_object_rest_after_async, always_enabled, requires: [
        "UnAsyncAwait"
    ]),
    // Second pass: UnAsyncAwait can expose additional interop getter shapes.
    ("UnWebpackInterop2", Complex, run_un_webpack_interop, always_enabled, requires: [
        "UnObjectRest3"
    ]),
    ("UnUndefinedInit", Modernization, run_un_undefined_init, always_enabled),
    ("VarDeclToLetConst", Modernization, run_var_decl_to_let_const, always_enabled),
    // Async recovery can expose memoized `.apply(...)` argument-spread shapes.
    // After VarDeclToLetConst: a `const` Array is proven wherever it is read,
    // while a `var` one only in later statements of its own body, outside
    // hoisted function declarations.
    ("UnArgumentSpread2", Modernization, run_un_argument_spread, always_enabled, requires: [
        "UnAsyncAwait",
        "VarDeclToLetConst"
    ]),
    ("ClassExpressionToDeclaration", Modernization, run_class_expression_to_declaration, always_enabled, requires: [
        "VarDeclToLetConst"
    ]),
    ("ObjShorthand", Modernization, run_obj_shorthand, always_enabled),
    ("UnPrototypeClass", Modernization, run_un_prototype_class, standard_or_above, requires: [
        "VarDeclToLetConst"
    ]),
    // UnEs6Class and UnPrototypeClass clone constructor bodies, including a
    // Babel classCallCheck that must stay while the constructor is still a
    // function. Strip it only after both recoveries have committed to class
    // syntax, then drop helpers with no remaining references.
    ("UnClassCallCheck2", Modernization, run_un_class_call_check, always_enabled, requires: [
        "UnPrototypeClass"
    ]),
    ("Exponent", Modernization, run_exponent, always_enabled),
    ("ArgRest", Modernization, run_arg_rest, always_enabled),
    ("UnRestArrayCopy", Modernization, run_un_rest_array_copy, always_enabled, requires: [
        "ArgRest"
    ]),
    ("ArrowFunction", Modernization, run_arrow_function, always_enabled, requires: [
        "UnPrototypeClass"
    ]),
    // TypeScript runtime namespaces use augmentation IIFEs. Run after UnEnum
    // has consumed genuine literal enum shapes and after ArrowFunction has
    // removed safe function-only semantics from eligible wrappers.
    ("UnNamespace", Modernization, run_un_namespace, standard_or_above, requires: [
        "UnEnum",
        "ArrowFunction"
    ]),
    ("ArrowReturn", Modernization, run_arrow_return, always_enabled, requires: [
        "ArrowFunction"
    ]),
    ("UnForOf", Modernization, run_un_for_of, always_enabled),
    ("UnWebpackDefineGetters", Cleanup, run_un_webpack_define_getters, always_enabled),
    ("UnWebpackObjectGetters", Cleanup, run_un_webpack_object_getters, always_enabled, requires: [
        "UnWebpackDefineGetters"
    ]),
    ("ImportDedup", Cleanup, run_import_dedup, always_enabled),
    ("UnExportRename", Cleanup, run_un_export_rename, always_enabled),
    ("UnImportRename", Cleanup, run_un_import_rename, always_enabled, requires: [
        "UnExportRename"
    ]),
    // Third pass: UnEsm can convert require() bindings to imports, exposing
    // direct require.n(importBinding) helpers.
    ("UnWebpackInterop3", Cleanup, run_un_webpack_interop, always_enabled, requires: [
        "UnEsm"
    ]),
    ("UnDestructuring", Cleanup, run_un_destructuring, standard_or_above, requires: [
        "UnImportRename",
        "UnExportRename"
    ]),
    // Async recovery can expose nullish ternaries, but keep this after
    // UnDestructuring so temp/index reads remain available for pattern recovery.
    ("UnNullishCoalescing2", Cleanup, run_un_nullish_coalescing, always_enabled, requires: [
        "UnDestructuring"
    ]),
    // Strip the `toArray` helper around a recovered array-rest destructuring
    // source (`[a, ...b] = _toArray(x)` -> `[a, ...b] = x`). Runs after
    // UnDestructuring, which builds the `[a, ...b]` pattern this rule keys on.
    ("UnToArray", Cleanup, run_un_to_array, standard_or_above, requires: [
        "UnNullishCoalescing2"
    ]),
    // UnDestructuring can expose param === undefined ? {} : param initializers.
    ("UnParameters2", Cleanup, run_un_parameters, always_enabled, requires: [
        "UnDestructuring"
    ]),
    ("SmartInline", Cleanup, run_smart_inline, always_enabled, requires: [
        "UnDestructuring"
    ]),
    // SmartInline can substitute a `pow = Math.pow` alias into its calls,
    // exposing `Math.pow(a, b)` after the first Exponent pass.
    ("Exponent2", Cleanup, run_exponent, always_enabled, requires: [
        "SmartInline"
    ]),
    // Fold hoisted `let x; … x = e` (from async/regenerator lowering) back into
    // a declaration initializer, then batch-recheck merged `let` bindings for
    // safe `const` promotion. Runs after UnDestructuring/SmartInline so it does
    // not disturb the assignment-form temps those rules rely on.
    ("MergeDeclarationInit", Cleanup, run_merge_declaration_init, standard_or_above, requires: [
        "SmartInline"
    ]),
    ("SmartRename", Cleanup, run_smart_rename, standard_or_above, requires: [
        "SmartInline"
    ]),
    // SmartRename can make destructured aliases readable enough to fold into
    // parameters, e.g. `{ theme: t } = opts` -> `{ theme } = opts`.
    ("UnParameters3", Cleanup, run_un_parameters, always_enabled, requires: [
        "SmartRename"
    ]),
    // UnParameters3 can remove every non-return statement from an arrow body.
    ("ArrowReturn2", Cleanup, run_arrow_return, always_enabled, requires: [
        "UnParameters3"
    ]),
    // SmartRename can free minified export target names that were occupied
    // when the first UnExportRename pass ran.
    ("UnExportRename2", Cleanup, run_un_export_rename, always_enabled, requires: [
        "SmartRename"
    ]),
    // SmartRename can free minified import alias names (e.g. P_2 → P_1,
    // Z_2 → Z) that were occupied when the first UnImportRename pass ran.
    ("UnImportRename2", Cleanup, run_un_import_rename, always_enabled, requires: [
        "SmartRename",
        "UnExportRename2"
    ]),
    // SmartRename can recover argument names that make IIFE params readable.
    ("UnIife2", Cleanup, run_un_iife, always_enabled, requires: [
        "SmartRename"
    ]),
    ("ExtractInlinedFunction", Cleanup, run_extract_inlined_function, always_enabled, requires: [
        "UnIife2"
    ]),
    // SmartRename may capitalize component bindings that UnJsx intentionally
    // skipped earlier because lowercase JSX tags are HTML elements.
    ("UnJsx2", Cleanup, run_un_jsx, standard_or_above, requires: [
        "SmartRename",
        "ExtractInlinedFunction"
    ]),
    // UnJsx2 can expose component aliases and value-position hints in JSX,
    // and intermediate rules can expose new function-level rename shapes.
    // Module-level non-JSX sub-rules are skipped; they ran in SmartRename.
    // Gated like SmartRename: a repeat pass must not run where its first
    // pass is disabled.
    ("SmartRename2", Cleanup, run_smart_rename_second_pass, standard_or_above, requires: [
        "UnJsx2"
    ]),
    // A source path is the weakest naming evidence: name a default or
    // namespace import after its source only once every pass that can give
    // it a better name has run (value-position renames in both SmartRename
    // passes, UnImportRename2, UnExportRename2, the JSX passes). Gated like
    // SmartRename; unpack runs it on the finished module instead.
    ("ImportSourceRename", Cleanup, run_import_source_rename, import_source_rename_enabled, requires: [
        "SmartRename2",
        "UnImportRename2",
        "UnExportRename2"
    ]),
    // A keep-names wrapper goes only when its string equals the name the
    // output gives the value, so this runs after every pass that renames a
    // binding: a string the final name does not match keeps the wrapper.
    // Unpack runs it on the finished module instead (see its gate).
    ("UnEsbuildKeepNames", Cleanup, run_un_esbuild_keep_names, un_esbuild_keep_names_enabled, requires: [
        "SmartRename2",
        "UnExportRename2",
        "ImportSourceRename"
    ]),
    // Late structural rewrites can consume uninitialized temps used by lowered
    // optional chaining / nullish coalescing. Keep this after name-recovery
    // passes that can use empty declarations as hints.
    ("DeadUninitializedDecls", Cleanup, run_dead_uninitialized_decls, always_enabled, requires: [
        "SmartRename2"
    ]),
    ("UnEsbuildCjsWrapper", Cleanup, run_un_esbuild_cjs_wrapper, standard_or_above, requires: [
        "DeadUninitializedDecls"
    ]),
    // DeadDecls first: removing dead helpers can leave import specifiers
    // unreferenced, which DeadImports then cleans up.
    ("DeadDecls", Cleanup, run_dead_decls, dead_code_elimination_enabled),
    ("DeadImports", Cleanup, run_dead_imports, dead_code_elimination_enabled, requires: [
        "DeadDecls"
    ]),
    // Last pass: no downstream rule needs tail return undefined, and earlier
    // restructuring rules can introduce new ones.
    ("UnReturn", Cleanup, run_un_return, always_enabled),
    // Late rules (SmartInline, ArrowFunction, UnReturn) can create or expose
    // conditional patterns (return ternaries, short-circuit expression
    // statements) that the first UnConditionals pass could not see. This pass
    // also converts actions nested under `&&`, `||`, and ternaries; class and
    // helper recovery match inlined helpers in that expression form, so the
    // first pass leaves them alone.
    ("UnConditionals2", Cleanup, run_un_conditionals_nested, always_enabled, requires: [
        "UnReturn"
    ]),
}

/// Where a run of the rule pipeline sits in a decompile, which decides what
/// `UnEsm` may assume about the stages that run after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineMode {
    /// A single-file decompile, and the single-file debug commands. No other
    /// module exists, and no stage runs after the rule pipeline.
    SingleFile,
    /// One module of an unpack, before the fact barrier: Phase 1's range
    /// through `UnEsm`, the source-map path's rerun of that range in Phase 2,
    /// and the scope-hoist split's inspection of a module. Every
    /// cross-module stage after the barrier still runs.
    UnpackPhase1,
    /// Phase 1's prediction, on a clone of the module, of the rule range and
    /// the late ESM recovery that end Phase 2, for the module facts.
    UnpackLatePrediction,
    /// One module of an unpack, after the fact barrier: Phase 2's range with
    /// module facts, and the late ESM recovery that ends Phase 2.
    UnpackPhase2,
    /// Raw unpack output, whose late ESM recovery runs no other stage.
    UnpackRaw,
}

impl PipelineMode {
    /// The stages after this run that may still turn a require into an
    /// import from the other modules' facts, so `UnEsm` may leave that
    /// require to them ([`crate::kept_require::blocking_require_calls`]).
    ///
    /// The late ESM recovery that ends Phase 2 runs after every such stage.
    /// A module it makes ESM was CommonJS while they ran, so of those stages
    /// only the lazy-load restore, which reads a module of either format,
    /// has taken its requires; Phase 1 predicts that recovery with the same
    /// assumption.
    pub(crate) fn later_unpack_stages(self) -> LaterUnpackStages {
        match self {
            Self::UnpackPhase1 => LaterUnpackStages::All,
            Self::UnpackLatePrediction => LaterUnpackStages::LazyLoads,
            Self::SingleFile | Self::UnpackPhase2 | Self::UnpackRaw => LaterUnpackStages::None,
        }
    }

    /// The mode of a caller that does not state one, read from the options
    /// as the pipeline always has: module facts, or a stop at `UnEsm` (which
    /// runs `UnEsm` and then stops, as unpack's Phase 1 does), mean unpack.
    fn inferred(options: &RulePipelineOptions<'_>) -> Self {
        if options.module_facts.is_some() || options.stop_after == Some("UnEsm") {
            Self::UnpackPhase1
        } else {
            Self::SingleFile
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RulePipelineOptions<'a> {
    pub start_from: Option<&'a str>,
    pub stop_after: Option<&'a str>,
    /// Stops before this rule runs: the range ends with the rule before it.
    pub stop_before: Option<&'a str>,
    pub dce_mode: DceMode,
    pub rewrite_level: RewriteLevel,
    pub module_facts: Option<&'a ModuleFactsMap>,
    pub current_filename: Option<&'a str>,
    /// Where this run sits in a decompile. The drivers state it; without
    /// one, the pipeline infers it from `module_facts` and `stop_after`
    /// ([`PipelineMode`]).
    pub mode: Option<PipelineMode>,
    pub(crate) call_required_plan: Option<&'a crate::rules::CallRequiredPlan>,
    /// Receives the import specifiers `UnEsm` makes from `require()` calls.
    pub(crate) import_tags: Option<&'a RefCell<ImportTags>>,
    /// The unpack plan built at barrier 0, which `UnEsm` reads.
    pub(crate) interface_plan: Option<&'a InterfacePlan>,
    /// `UnEsm` keeps a CommonJS module CommonJS: the late ESM recovery of a
    /// written provider that `UnEsm` left CommonJS before the fact barrier.
    /// A module only that recovery converts misses the provider repairs on
    /// its own imports, and its consumers' writes would land on a namespace
    /// if its format moved away from the facts.
    pub(crate) keep_commonjs: bool,
}

impl Default for RulePipelineOptions<'_> {
    fn default() -> Self {
        Self {
            start_from: None,
            stop_after: None,
            stop_before: None,
            dce_mode: DceMode::Full,
            rewrite_level: RewriteLevel::Standard,
            module_facts: None,
            current_filename: None,
            mode: None,
            call_required_plan: None,
            import_tags: None,
            interface_plan: None,
            keep_commonjs: false,
        }
    }
}

impl<'a> RulePipelineOptions<'a> {
    pub fn until(stop_after: &'a str) -> Self {
        Self {
            stop_after: Some(stop_after),
            ..Default::default()
        }
    }

    /// Every rule before `stop_before`, which does not run.
    pub fn before(stop_before: &'a str) -> Self {
        Self {
            stop_before: Some(stop_before),
            ..Default::default()
        }
    }

    /// The rules after `start_after`, which does not run, through
    /// `stop_after`. The start is read off the registry, so a rule later
    /// inserted right after `start_after` is in the range.
    ///
    /// # Panics
    ///
    /// When `start_after` is not a registry rule or is the last one.
    pub fn after_through(start_after: &str, stop_after: &'a str) -> Self {
        let position = RULE_DESCRIPTORS
            .iter()
            .position(|descriptor| descriptor.id == start_after)
            .unwrap_or_else(|| panic!("unknown rule {start_after}"));
        let next = RULE_DESCRIPTORS
            .get(position + 1)
            .unwrap_or_else(|| panic!("no rule after {start_after}"));
        Self::between(next.id, stop_after)
    }

    pub fn between(start_from: &'a str, stop_after: &'a str) -> Self {
        Self {
            start_from: Some(start_from),
            stop_after: Some(stop_after),
            ..Default::default()
        }
    }

    pub fn with_dce_mode(mut self, dce_mode: DceMode) -> Self {
        self.dce_mode = dce_mode;
        self
    }

    pub fn with_rewrite_level(mut self, rewrite_level: RewriteLevel) -> Self {
        self.rewrite_level = rewrite_level;
        self
    }

    pub fn with_module_facts(mut self, module_facts: &'a ModuleFactsMap) -> Self {
        self.module_facts = Some(module_facts);
        self
    }

    pub fn with_current_filename(mut self, current_filename: &'a str) -> Self {
        self.current_filename = Some(current_filename);
        self
    }

    pub fn with_mode(mut self, mode: PipelineMode) -> Self {
        self.mode = Some(mode);
        self
    }

    pub(crate) fn with_call_required_plan(
        mut self,
        plan: &'a crate::rules::CallRequiredPlan,
    ) -> Self {
        self.call_required_plan = Some(plan);
        self
    }

    pub(crate) fn with_import_tags(mut self, tags: &'a RefCell<ImportTags>) -> Self {
        self.import_tags = Some(tags);
        self
    }

    pub(crate) fn with_interface_plan(mut self, plan: Option<&'a InterfacePlan>) -> Self {
        self.interface_plan = plan;
        self
    }

    pub(crate) fn with_keep_commonjs(mut self, keep_commonjs: bool) -> Self {
        self.keep_commonjs = keep_commonjs;
        self
    }
}

pub fn apply_rules(module: &mut Module, unresolved_mark: Mark, options: RulePipelineOptions<'_>) {
    apply_rules_impl(module, unresolved_mark, options, None, true);
}

pub(crate) fn apply_rules_to_recovered_module(
    module: &mut Module,
    unresolved_mark: Mark,
    options: RulePipelineOptions<'_>,
) {
    apply_rules_impl(module, unresolved_mark, options, None, false);
}

pub(crate) fn apply_rules_with_observer(
    module: &mut Module,
    unresolved_mark: Mark,
    options: RulePipelineOptions<'_>,
    observer: &mut dyn FnMut(&'static str, &Module),
) {
    apply_rules_impl(module, unresolved_mark, options, Some(observer), true);
}

/// Returns the ordered list of rule names in the pipeline.
pub fn rule_names() -> &'static [&'static str] {
    RULE_NAMES
}

/// Returns the ordered rule descriptors in the pipeline.
pub fn rule_descriptors() -> &'static [RuleDescriptor] {
    RULE_DESCRIPTORS
}

fn apply_rules_impl(
    module: &mut Module,
    unresolved_mark: Mark,
    options: RulePipelineOptions<'_>,
    observer: Option<&mut dyn FnMut(&'static str, &Module)>,
    preserve_input_import_link_checks: bool,
) {
    // A rule that removes the statements before a string, or splits the
    // sequence that holds it, can move the string into a directive prologue,
    // where `"use strict"` would make the function strict. Remember the
    // directives so a string that moved there stays an ordinary statement.
    let directives = collect_directives(module);
    run_rules(
        module,
        unresolved_mark,
        options,
        observer,
        preserve_input_import_link_checks,
    );
    parenthesize_new_directives(module, &directives);
}

/// Runs one rule outside the registry, under the span the registry's rules
/// have, so that a trace names it.
pub(crate) fn run_named(
    name: &'static str,
    module: &mut Module,
    rule: &mut impl swc_core::ecma::visit::VisitMut,
) {
    let _enter = tracing::debug_span!("rule", name).entered();
    swc_core::ecma::visit::VisitMutWith::visit_mut_with(module, rule);
}

fn run_rules(
    module: &mut Module,
    unresolved_mark: Mark,
    options: RulePipelineOptions<'_>,
    mut observer: Option<&mut dyn FnMut(&'static str, &Module)>,
    preserve_input_import_link_checks: bool,
) {
    let pre_dead = if options.dce_mode == DceMode::TransformOnly {
        Some(Rc::new(PreDeadSet {
            decl_spans: compute_pre_dead_decl_spans(module),
            preserved_import_spans: if preserve_input_import_link_checks {
                compute_pre_existing_import_spans(module)
            } else {
                compute_pre_dead_import_spans(module)
            },
        }))
    } else {
        None
    };
    let ctx = RuleRunContext {
        unresolved_mark,
        rewrite_level: options.rewrite_level,
        dce_mode: options.dce_mode,
        module_facts: options.module_facts,
        current_filename: options.current_filename,
        call_required_plan: options.call_required_plan,
        local_helpers: Rc::new(RefCell::new(None)),
        extracted_function_names: Rc::new(RefCell::new(ExtractedFunctionNames::default())),
        pre_dead,
        mode: options
            .mode
            .unwrap_or_else(|| PipelineMode::inferred(&options)),
        import_tags: options.import_tags,
        interface_plan: options.interface_plan,
        keep_commonjs: options.keep_commonjs,
    };
    // The range names pipeline positions, so it holds whether or not the
    // named rules are enabled at this level: stopping at a disabled rule
    // stops there instead of running to the end.
    let _static_scope = super::eval_utils::StaticScope::enter(module);
    for descriptor in &RULE_DESCRIPTORS[selected_range(&options)] {
        if !descriptor.is_enabled(ctx.clone()) {
            continue;
        }

        let span = tracing::debug_span!("rule", name = descriptor.id);
        {
            let _enter = span.enter();
            descriptor.run(module, ctx.clone());
        }
        if let Some(observer) = observer.as_deref_mut() {
            observer(descriptor.id, module);
        }
    }
}

/// The registry positions `options` selects, enabled or not: from
/// `start_from` (or the first rule) to the first `stop_before` (exclusive)
/// or `stop_after` (inclusive) at or after it.
fn selected_range(options: &RulePipelineOptions<'_>) -> std::ops::Range<usize> {
    let position = |name: &str| {
        RULE_DESCRIPTORS
            .iter()
            .position(|descriptor| descriptor.id == name)
    };
    // A misspelled or renamed rule would silently run to the end of the
    // pipeline, or run nothing; tests and debug builds catch it here.
    for name in [options.start_from, options.stop_after, options.stop_before]
        .into_iter()
        .flatten()
    {
        debug_assert!(
            position(name).is_some(),
            "rule range names unknown rule {name}"
        );
    }
    let start = match options.start_from {
        Some(start_from) => match position(start_from) {
            Some(start) => start,
            // An unknown start never starts.
            None => return 0..0,
        },
        None => 0,
    };
    let end = RULE_DESCRIPTORS[start..]
        .iter()
        .enumerate()
        .find_map(|(offset, descriptor)| {
            if options.stop_before == Some(descriptor.id) {
                Some(start + offset)
            } else if options.stop_after == Some(descriptor.id) {
                Some(start + offset + 1)
            } else {
                None
            }
        })
        .unwrap_or(RULE_DESCRIPTORS.len());
    start..end
}

/// The ids of the registry rules `options` selects, in order, enabled or
/// not.
#[cfg(test)]
pub(crate) fn selected_rule_ids(options: &RulePipelineOptions<'_>) -> Vec<&'static str> {
    RULE_DESCRIPTORS[selected_range(options)]
        .iter()
        .map(|descriptor| descriptor.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use swc_core::common::{DUMMY_SP, GLOBALS};
    use swc_core::ecma::ast::{BlockStmt, ModuleItem, Stmt, TryStmt};

    use super::super::transpiler_helper_utils::{
        collect_transpiler_helpers_call_count, reset_collect_transpiler_helpers_call_count,
        LocalHelperContext,
    };
    use super::*;

    fn module_with_try_stmt() -> Module {
        Module {
            span: DUMMY_SP,
            body: vec![ModuleItem::Stmt(Stmt::Try(Box::new(TryStmt {
                span: DUMMY_SP,
                block: BlockStmt {
                    span: DUMMY_SP,
                    ctxt: Default::default(),
                    stmts: Vec::new(),
                },
                handler: None,
                finalizer: None,
            })))],
            shebang: None,
        }
    }

    #[test]
    fn stop_after_a_disabled_rule_stops_at_its_position() {
        GLOBALS.set(&Default::default(), || {
            let mut module = Module {
                span: DUMMY_SP,
                body: Vec::new(),
                shebang: None,
            };
            let unresolved_mark = Mark::new();
            let mut ran: Vec<&'static str> = Vec::new();
            // SmartRename is standard_or_above, so it is disabled at Minimal.
            apply_rules_with_observer(
                &mut module,
                unresolved_mark,
                RulePipelineOptions::until("SmartRename").with_rewrite_level(RewriteLevel::Minimal),
                &mut |name, _| ran.push(name),
            );
            assert!(
                !ran.contains(&"SmartRename"),
                "disabled stop rule must not run: {ran:?}"
            );
            assert!(
                !ran.contains(&"UnParameters3"),
                "rules after the disabled stop rule must not run: {ran:?}"
            );
            assert!(
                ran.contains(&"UnParameters2"),
                "rules before the stop position still run: {ran:?}"
            );
        });
    }

    #[test]
    fn start_from_a_disabled_rule_starts_at_its_position() {
        GLOBALS.set(&Default::default(), || {
            let mut module = Module {
                span: DUMMY_SP,
                body: Vec::new(),
                shebang: None,
            };
            let unresolved_mark = Mark::new();
            let mut ran: Vec<&'static str> = Vec::new();
            apply_rules_with_observer(
                &mut module,
                unresolved_mark,
                RulePipelineOptions::between("SmartRename", "UnParameters3")
                    .with_rewrite_level(RewriteLevel::Minimal),
                &mut |name, _| ran.push(name),
            );
            assert_eq!(ran, vec!["UnParameters3"], "{ran:?}");
        });
    }

    #[test]
    fn after_through_starts_at_the_registry_rule_after_its_anchor() {
        let ids = rule_names();
        let anchor = ids.iter().position(|id| *id == "UnEsm").unwrap();
        let stop = ids.iter().position(|id| *id == "UnReturn").unwrap();
        assert_eq!(
            selected_rule_ids(&RulePipelineOptions::after_through("UnEsm", "UnReturn")),
            ids[anchor + 1..=stop].to_vec()
        );
    }

    #[test]
    #[should_panic(expected = "unknown rule")]
    fn after_through_rejects_an_unknown_anchor() {
        RulePipelineOptions::after_through("NoSuchRule", "UnReturn");
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "rule range names unknown rule")]
    fn a_range_naming_an_unknown_rule_fails_in_debug_builds() {
        selected_rule_ids(&RulePipelineOptions::until("NoSuchRule"));
    }

    #[test]
    fn range_bounds_select_registry_positions() {
        let ids = rule_names();
        let at = |name: &str| ids.iter().position(|id| *id == name).unwrap();
        assert_eq!(selected_rule_ids(&RulePipelineOptions::default()), ids);
        assert_eq!(
            selected_rule_ids(&RulePipelineOptions::before("UnEsm")),
            ids[..at("UnEsm")].to_vec()
        );
        assert_eq!(
            selected_rule_ids(&RulePipelineOptions::until("UnEsm")),
            ids[..=at("UnEsm")].to_vec()
        );
        assert_eq!(
            selected_rule_ids(&RulePipelineOptions::between("UnEsm", "UnEsm")),
            vec!["UnEsm"]
        );
        // A stop that sits before the start does not end the range.
        assert_eq!(
            selected_rule_ids(&RulePipelineOptions::between("UnReturn", "UnEsm")),
            ids[at("UnReturn")..].to_vec()
        );
    }

    #[test]
    fn reuses_local_helper_context_within_stable_rule_spans() {
        GLOBALS.set(&Default::default(), || {
            let mut module = Module {
                span: DUMMY_SP,
                body: Vec::new(),
                shebang: None,
            };
            let unresolved_mark = Mark::new();

            reset_collect_transpiler_helpers_call_count();
            apply_rules(
                &mut module,
                unresolved_mark,
                RulePipelineOptions::between("UnInteropRequireDefault", "UnRegenerator"),
            );

            // The context is rebuilt twice: once after UnInteropRequireDefault
            // (unwrapping can expose new runtime-path helpers) and once after
            // UnConditionals (ternary→if/else rewrites change helper body shapes
            // for UnClassFields/UnDefineProperty).
            assert_eq!(collect_transpiler_helpers_call_count(), 3);
        });
    }

    /// Runs the pipeline through `UnEsm` on `source` and returns whether the
    /// module became ESM.
    fn becomes_esm(source: &str, options: RulePipelineOptions<'_>) -> bool {
        use swc_core::common::{sync::Lrc, FileName, SourceMap};
        use swc_core::ecma::parser::{parse_file_as_module, EsSyntax, Syntax};
        use swc_core::ecma::transforms::base::resolver;

        GLOBALS.set(&Default::default(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let file = cm.new_source_file(FileName::Anon.into(), source.to_string());
            let mut module = parse_file_as_module(
                &file,
                Syntax::Es(EsSyntax::default()),
                Default::default(),
                None,
                &mut Vec::new(),
            )
            .expect("test source parses");
            let unresolved_mark = Mark::new();
            module.visit_mut_with(&mut resolver(unresolved_mark, Mark::new(), false));
            apply_rules(&mut module, unresolved_mark, options);
            module
                .body
                .iter()
                .any(|item| matches!(item, ModuleItem::ModuleDecl(_)))
        })
    }

    #[test]
    fn single_file_mode_gates_un_esm_like_a_decompile() {
        // Below standard, and in a `.cjs` file, a single file stays
        // CommonJS; unpack runs `UnEsm` at every level, and `UnEsm` keeps a
        // `.cjs` module CommonJS itself.
        use PipelineMode::{SingleFile, UnpackPhase1};
        use RewriteLevel::{Minimal, Standard};

        let source = "module.exports = 1;";
        for (mode, level, filename, expected) in [
            (SingleFile, Minimal, "a.js", false),
            (SingleFile, Standard, "a.cjs", false),
            (SingleFile, Standard, "a.js", true),
            (UnpackPhase1, Minimal, "a.js", true),
            (UnpackPhase1, Standard, "a.cjs", false),
            (UnpackPhase1, Standard, "a.js", true),
        ] {
            let options = RulePipelineOptions::until("UnEsm")
                .with_mode(mode)
                .with_rewrite_level(level)
                .with_current_filename(filename);
            assert_eq!(
                becomes_esm(source, options),
                expected,
                "{mode:?} at {level:?} in {filename}"
            );
        }
    }

    #[test]
    fn a_range_stopped_before_un_esm_ends_with_the_rule_before_it() {
        // Unpack's Phase 1a stops before `UnEsm`; Phase 1b runs it alone.
        let source = "module.exports = 1;";
        let before = RulePipelineOptions::before("UnEsm").with_mode(PipelineMode::UnpackPhase1);
        assert!(!becomes_esm(source, before));
        let only =
            RulePipelineOptions::between("UnEsm", "UnEsm").with_mode(PipelineMode::UnpackPhase1);
        assert!(becomes_esm(source, only));
    }

    #[test]
    fn un_esm_leaves_helper_requires_to_later_unpack_stages_by_mode() {
        // `ns.helper(require("./p"))` with an imported `ns` is a require a
        // cross-module stage after the barrier may still turn into an
        // import. Where such a stage still runs on the module as ESM,
        // `UnEsm` makes the module ESM around it; otherwise the require
        // keeps the module CommonJS. Late recovery runs after the stages,
        // which saw the module still CommonJS.
        let source = r#"
var helpers = require("./helpers.js");
var alpha = helpers.wrap(require("./alpha.js"));
exports.read = read;
function read() { return alpha; }
"#;
        for (mode, expected) in [
            (PipelineMode::SingleFile, false),
            (PipelineMode::UnpackPhase1, true),
            (PipelineMode::UnpackLatePrediction, false),
            (PipelineMode::UnpackPhase2, false),
            (PipelineMode::UnpackRaw, false),
        ] {
            let options = RulePipelineOptions::until("UnEsm").with_mode(mode);
            assert_eq!(becomes_esm(source, options), expected, "{mode:?}");
        }
    }

    #[test]
    fn unstated_mode_is_inferred_from_facts_and_stop_rule() {
        // A stop at `UnEsm` or module facts mean unpack's Phase 1, anything
        // else a single file, as before callers could state the mode.
        let source = "module.exports = 1;";
        let facts = ModuleFactsMap::default();
        for (options, expected) in [
            (RulePipelineOptions::default(), false),
            (
                RulePipelineOptions::between("UnCurlyBraces", "UnWebpackInterop2"),
                false,
            ),
            (RulePipelineOptions::until("UnEsm"), true),
            (
                RulePipelineOptions::between("UnCurlyBraces", "UnEsm").with_module_facts(&facts),
                true,
            ),
        ] {
            let options = options.with_rewrite_level(RewriteLevel::Minimal);
            assert_eq!(becomes_esm(source, options), expected, "{options:?}");
        }
    }

    #[test]
    fn un_for_of_runner_uses_precomputed_local_helper_context() {
        GLOBALS.set(&Default::default(), || {
            let mut module = module_with_try_stmt();
            let unresolved_mark = Mark::new();
            let ctx = RuleRunContext {
                unresolved_mark,
                rewrite_level: RewriteLevel::Standard,
                dce_mode: DceMode::Full,
                module_facts: None,
                current_filename: None,
                call_required_plan: None,
                local_helpers: Rc::new(RefCell::new(Some(Rc::new(LocalHelperContext::default())))),
                extracted_function_names: Default::default(),
                pre_dead: None,
                mode: PipelineMode::SingleFile,
                import_tags: None,
                interface_plan: None,
                keep_commonjs: false,
            };

            reset_collect_transpiler_helpers_call_count();
            run_un_for_of(&mut module, ctx);

            assert_eq!(collect_transpiler_helpers_call_count(), 0);
        });
    }
}
