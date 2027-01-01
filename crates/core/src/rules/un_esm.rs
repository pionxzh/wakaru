use crate::collections::{HashMap, HashSet};
use std::cell::OnceCell;
use std::collections::hash_map::Entry;

use swc_core::atoms::Atom;
use swc_core::common::{Mark, Span, SyntaxContext, DUMMY_SP};
use swc_core::ecma::ast::{
    ArrowExpr, ArrowFunctionBody, AssignExpr, AssignOp, AssignTarget, BinaryOp, BindingIdent,
    BlockStmt, CallExpr, Callee, CondExpr, Decl, ExportAll, ExportDecl, ExportDefaultExpr,
    ExportNamedSpecifier, ExportSpecifier, Expr, ExprOrSpread, ExprStmt, ForHead, ForInStmt,
    Function, FunctionBody, Id, Ident, IdentName, IfStmt, ImportDecl, ImportDefaultSpecifier,
    ImportNamedSpecifier, ImportSpecifier, ImportStarAsSpecifier, KeyValueProp, Lit, MemberExpr,
    MemberProp, Module, ModuleDecl, ModuleExportName, ModuleItem, NamedExport, ObjectLit,
    ObjectPatProp, OptCall, OptChainBase, Pat, Prop, PropName, PropOrSpread, ReturnStmt, SeqExpr,
    SimpleAssignTarget, Stmt, Str, TaggedTpl, UnaryExpr, UnaryOp, VarDecl, VarDeclKind,
    VarDeclarator,
};
use swc_core::ecma::utils::{find_pat_ids, ExprFactory};
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::analysis::binding_id;
use crate::analysis::binding_uses::{BindingId, BindingUseIndex, UseKind};
use crate::commonjs_export_residual::{
    unrecovered_commonjs_export_names, uses_whole_exports_object, WHOLE_EXPORTS,
};
use crate::facts::{collect_module_facts, ModuleFactsMap};
use crate::js_names::{is_reserved_binding_name, is_valid_identifier_name};
use crate::kept_require;
use crate::module_path::resolve_relative_specifier;
use crate::provider_namespace_repair::run_provider_namespace_repair;
use crate::require_edges::{declarator_require_calls, tag_declarator_imports, ImportTags};
use crate::utils::matchers::{
    global_member, is_undefined_value, is_unresolved_ident, static_member_name, static_prop_str,
    ComputedPropKey, MemberForm, VoidArg,
};
use crate::utils::paren::strip_parens;
use crate::utils::prototype_members::is_prototype_mutating_member_name;

use super::decl_utils::{collect_decl_names, collect_pat_names, fresh_binding_ident, same_ident};
use super::eval_utils::{
    function_observes_receiver, js_source_mentions_binding, DirectEvalAnalyzer, DirectEvalPresence,
};
use super::helper_matcher::count_binding_refs;
use super::rename_utils::{
    collect_module_names, collect_unresolved_reference_names, rename_bindings, BindingRename,
};
use super::transpiler_helper_utils::LocalHelperContext;
use super::un_interop_require_default::{InteropScope, UnInteropRequireDefault};
use super::un_interop_require_wildcard::UnInteropRequireWildcard;
use super::RewriteLevel;

mod default_self_reads;
mod export_getters;
mod export_star;
pub(crate) mod export_storage;
mod harmony_requires;
mod hoist_barrier;
mod inlined_getter_functions;
mod leading_requires;
mod strict_mode;
mod whole_value_assignments;
mod whole_value_members;
use export_getters::has_webpack_export_definitions;
pub(crate) use export_getters::{
    esbuild_import_helpers, esbuild_to_esm_helpers, esmodule_marker_call,
    lower_export_getter_helpers, lower_webpack_export_definitions, lowers_to_commonjs_namespace,
    marks_es_module_through_helper, EsbuildImportHelpers,
};
use export_star::{
    copies_default_members, inline_reexport_objects, lower_webpack_copy_loops,
    remove_getter_guards, rewrite_commonjs_export_stars,
};
pub(crate) use harmony_requires::is_webpack_harmony_module;
pub(crate) use hoist_barrier::first_barrier_declarator as first_hoisting_barrier_declarator;
pub(crate) use strict_mode::{has_nested_strict_only_syntax, has_strict_only_syntax};
pub(crate) use whole_value_assignments::keeps_whole_value_commonjs;

use export_storage::{
    identifier_base, property_storage_plan, recover_export_storage, PropertyStoragePlan,
};

pub struct UnEsm {
    unresolved_mark: Mark,
    level: RewriteLevel,
    current_filename: Option<String>,
    local_helpers: Option<std::rc::Rc<LocalHelperContext>>,
    lowered_esbuild_namespace: bool,
    later_unpack_stages: kept_require::LaterUnpackStages,
    import_tags: ImportTags,
    /// A consumer in the input writes to this module's `exports` object.
    written_exports: bool,
    /// The sources this module requires whose required value is the `v` of
    /// their one `module.exports = v`, each with the names its module adds
    /// to `v` (the unpack plan).
    whole_value_sources: HashMap<String, Vec<Atom>>,
    /// The sources among them whose value is an empty object.
    empty_value_sources: HashSet<String>,
}

impl UnEsm {
    pub fn new(unresolved_mark: Mark, level: RewriteLevel) -> Self {
        Self {
            unresolved_mark,
            level,
            current_filename: None,
            local_helpers: None,
            lowered_esbuild_namespace: false,
            later_unpack_stages: kept_require::LaterUnpackStages::None,
            import_tags: ImportTags::default(),
            written_exports: false,
            whole_value_sources: HashMap::default(),
            empty_value_sources: HashSet::default(),
        }
    }

    /// A consumer in the input writes to this module's `exports` object
    /// (the unpack plan, [`crate::interface_plan`]). An ES module has no
    /// such object, so a CommonJS module stays CommonJS.
    pub(crate) fn with_written_exports(mut self, written_exports: bool) -> Self {
        self.written_exports = written_exports;
        self
    }

    /// The sources this module requires whose required value is the `v` of
    /// their one `module.exports = v`, each with the names its module adds
    /// to `v` (the unpack plan,
    /// [`crate::interface_plan::InterfacePlan::whole_value_sources`]): a
    /// member read on such a require reads the default import unless it
    /// reads an added name ([`whole_value_members`]).
    pub(crate) fn with_whole_value_sources(mut self, sources: HashMap<String, Vec<Atom>>) -> Self {
        self.whole_value_sources = sources;
        self
    }

    /// The sources among [`Self::with_whole_value_sources`] whose value is
    /// an empty object: `export *` from one exports nothing, as the value
    /// holds nothing.
    pub(crate) fn with_empty_value_sources(mut self, sources: HashSet<String>) -> Self {
        self.empty_value_sources = sources;
        self
    }

    /// Whether `source`'s names are members of its default export, out of
    /// reach of `export *`.
    fn names_are_default_members(&self, source: &str) -> bool {
        self.whole_value_sources.contains_key(source) && !self.empty_value_sources.contains(source)
    }

    /// Unpack runs stages after `UnEsm` that turn some requires into
    /// imports from the other modules' facts, so a module keeping only those
    /// may still become ESM ([`kept_require::blocking_require_calls`]).
    /// `true` assumes every such stage still runs, as in unpack's Phase 1.
    pub fn with_later_unpack_stages(self, later_unpack_stages: bool) -> Self {
        self.with_later_stages(if later_unpack_stages {
            kept_require::LaterUnpackStages::All
        } else {
            kept_require::LaterUnpackStages::None
        })
    }

    /// [`Self::with_later_unpack_stages`] for a run after some of the
    /// stages.
    pub(crate) fn with_later_stages(
        mut self,
        later_unpack_stages: kept_require::LaterUnpackStages,
    ) -> Self {
        self.later_unpack_stages = later_unpack_stages;
        self
    }

    /// The helper context the pipeline already collected; without one,
    /// `UnEsm` collects its own when it unwraps interop calls.
    pub(crate) fn with_local_helpers(
        mut self,
        local_helpers: std::rc::Rc<LocalHelperContext>,
    ) -> Self {
        self.local_helpers = Some(local_helpers);
        self
    }

    /// Whether the last run lowered an esbuild `__toCommonJS` namespace,
    /// evidence that the module was compiled from ESM.
    pub(crate) fn lowered_esbuild_namespace(&self) -> bool {
        self.lowered_esbuild_namespace
    }

    pub(crate) fn with_current_filename(mut self, current_filename: Option<&str>) -> Self {
        self.current_filename = current_filename.map(str::to_owned);
        self
    }

    /// The import specifiers the last run made from `require()` calls.
    pub(crate) fn import_tags(&self) -> &ImportTags {
        &self.import_tags
    }

    pub(crate) fn take_import_tags(&mut self) -> ImportTags {
        std::mem::take(&mut self.import_tags)
    }
}

// ============================================================
// Classification types
// ============================================================

/// Classified CJS require kinds
enum CjsRequireKind {
    /// require('foo') bare statement → import 'foo'
    Bare { source: String },
    /// var foo = require('foo') → import foo from 'foo'
    Default {
        local: Ident,
        source: String,
        call: Span,
    },
    /// var { a, b: c } = require('foo') → import { a, b as c } from 'foo'
    Named {
        specifiers: Vec<(Atom, Ident)>,
        source: String,
        call: Span,
    },
    /// var foo = require('foo').default → import foo from 'foo'
    DefaultProp {
        local: Ident,
        source: String,
        call: Span,
    },
    /// var foo = require('foo').bar → import { bar as foo } from 'foo'
    NamedProp {
        prop: Atom,
        local: Ident,
        source: String,
        call: Span,
    },
}

impl CjsRequireKind {
    /// Each import local this require becomes, with the `require()` call's
    /// span.
    fn import_locals(&self) -> Vec<(&Ident, Span)> {
        match self {
            Self::Bare { .. } => Vec::new(),
            Self::Default { local, call, .. }
            | Self::DefaultProp { local, call, .. }
            | Self::NamedProp { local, call, .. } => vec![(local, *call)],
            Self::Named {
                specifiers, call, ..
            } => specifiers.iter().map(|(_, local)| (local, *call)).collect(),
        }
    }
}

/// Classified CJS export kinds
enum CjsExportKind {
    /// Object.defineProperty(exports, "__esModule", ...) marker → remove
    EsModuleFlag,
    /// module.exports = expr → export default expr
    ModuleExportsDefault { expr: Box<Expr> },
    /// exports.foo = expr or module.exports.foo = expr
    Named {
        name: Atom,
        expr: Box<Expr>,
        is_void: bool,
        is_live: bool,
    },
    /// exports.default = expr → export default expr
    NamedDefault { expr: Box<Expr> },
    /// `Object.defineProperty(exports, "name", { get: () => dep.member })`
    /// where `dep` is a stable top-level `require("source")` binding.
    ReExport {
        name: Atom,
        imported: Atom,
        source: String,
        binding: BindingId,
    },
    /// exports.default = expr; module.exports = exports.default → keep the real default
    DefaultMirror,
    /// module.exports.default = module.exports pattern → remove
    SelfRef,
}

/// Classification of a module item
enum Classified {
    ExistingImport(ImportDecl),
    CjsRequire(CjsRequireKind),
    CjsExport { span: Span, kind: CjsExportKind },
    Keep(ModuleItem),
}

/// Per-source import accumulator — stores full Ident to preserve SyntaxContext
#[derive(Default)]
struct SourceEntry {
    first_default: Option<Ident>,
    named: Vec<(Atom, Ident)>, // (imported_name, local_ident)
    extra_defaults: Vec<Ident>,
    bare: bool,
    /// Whether any CJS require() was found for this source.
    /// If false, existing import declarations can be passed through unchanged.
    has_cjs: bool,
    /// Original ImportDecl(s) for this source (used when has_cjs=false)
    original_imports: Vec<ImportDecl>,
}

impl SourceEntry {
    fn add_default(&mut self, local: Ident) {
        if self.first_default.is_none() {
            self.first_default = Some(local);
        } else {
            self.extra_defaults.push(local);
        }
    }

    fn add_named(&mut self, imported: Atom, local: Ident) {
        // dedup by local sym
        if !self.named.iter().any(|(_, l)| l.sym == local.sym) {
            self.named.push((imported, local));
        }
    }

    fn set_bare(&mut self) {
        self.bare = true;
    }
}

// ============================================================
// Main implementation
// ============================================================

impl VisitMut for UnEsm {
    fn visit_mut_module(&mut self, module: &mut swc_core::ecma::ast::Module) {
        // The declarators other conversions (interop helpers, getter
        // helpers) turn into imports directly, without the classification
        // below.
        let declarator_requires = declarator_require_calls(module, self.unresolved_mark);
        self.import_tags = ImportTags::default();
        self.convert_or_keep(module);
        // Strict code rejects legacy octal literals and escapes; the
        // rewrite keeps each value.
        if has_module_decl(module) {
            strict_mode::normalize_legacy_literals(module);
        }
        self.settle_import_tags(module, &declarator_requires);
    }
}

impl UnEsm {
    /// Converts `module` to ESM, or keeps it CommonJS.
    fn convert_or_keep(&mut self, module: &mut Module) {
        if !has_module_decl(module) {
            inline_reexport_objects(module, self.unresolved_mark);
        }
        // A module named `.cjs`/`.cts` (an unpacked module that keeps a
        // source path as its name, or an input file) is CommonJS to Node
        // whatever it contains, so it stays CommonJS. A webpack harmony
        // module among them still has its runtime calls lowered: the split
        // output defines no `require.d`/`require.r`.
        if !has_module_decl(module)
            && self
                .current_filename
                .as_deref()
                .is_some_and(crate::output_validate::filename_keeps_commonjs)
        {
            self.keep_commonjs(module);
            return;
        }
        // ESM is strict code and parses under the module goal. A construct
        // that is an early error there (a `with` statement, `delete x`,
        // repeated parameter names, ...) keeps the module CommonJS.
        if strict_mode::has_strict_only_syntax(module) {
            return;
        }
        let was_commonjs = !has_module_decl(module);
        if was_commonjs && !self.whole_value_sources.is_empty() {
            remove_getter_guards(module, self.unresolved_mark, |source| {
                self.names_are_default_members(source)
            });
            if copies_default_members(module, self.unresolved_mark, |source| {
                self.names_are_default_members(source)
            }) {
                self.keep_commonjs(module);
                return;
            }
        }
        // A whole-value `module.exports` assignment `UnEsm` cannot convert
        // (in a top-level branch or a function body) would stay in the ESM
        // output (see the fallback below). Unpack's plan predicts these
        // modules stay CommonJS for their consumers, so they skip the
        // conversion.
        if whole_value_assignments::keeps_whole_value_commonjs(module, self.unresolved_mark) {
            self.keep_commonjs(module);
            return;
        }
        // A consumer writes to the `exports` object, which ESM does not
        // have. A webpack harmony module's exports are getters the runtime
        // defined, which take no write in the bundle either.
        if self.written_exports
            && was_commonjs
            && !harmony_requires::is_webpack_harmony_module(module, self.unresolved_mark)
        {
            self.keep_commonjs(module);
            return;
        }
        // ESM has no `require`. A CommonJS module that would become ESM with a
        // `require` call left in it (one the barrier keeps in place, a called
        // require, one in a function or a condition) stays CommonJS instead,
        // where the call still works.
        let keeps_require = was_commonjs
            && !kept_require::kept_require_calls(module, self.unresolved_mark).is_empty();
        // A require in a function or a condition stays a call through every
        // attempt below, so the module stays CommonJS: skip them.
        if keeps_require && kept_require::has_unconvertible_require(module, self.unresolved_mark) {
            self.keep_commonjs(module);
            return;
        }
        // ESM has no `module` either. A whole-value `module.exports = v`
        // that is not a top-level statement (one in a branch, a loop, a
        // function, or nested in an expression) has no ESM form, so a
        // conversion leaves it as written, and the module would have no
        // default export. Such a module stays CommonJS too. Only these
        // modules can keep one, so only they need a copy to restore.
        let may_keep_whole_value = was_commonjs
            && whole_value_assignments::has_nested_whole_value_assignment(
                module,
                self.unresolved_mark,
            );
        let original = (keeps_require || may_keep_whole_value).then(|| module.clone());
        self.convert_module(module, Attempt::AsWritten);
        let Some(original) = original else {
            self.finish_attempt(module);
            return;
        };
        // Some shapes convert only once the module is ESM, such as the
        // requires in `export default (a = require("x"), a.b)` or
        // `export default require("x")()`: run again, as a later recovery
        // pass would.
        if self.keeps_require_in_esm(module, false) {
            self.convert_module(module, Attempt::AsWritten);
        }
        // No attempt below changes a `module.exports` assignment.
        if self.keeps_whole_value_in_esm(module) {
            *module = original;
            self.import_tags = ImportTags::default();
            self.keep_commonjs(module);
            return;
        }
        if !self.keeps_require_in_esm(module, false) {
            self.finish_attempt(module);
            return;
        }
        // A webpack harmony module's top-level loads all come from imports,
        // so convert them, inlined ones included, before giving up on ESM.
        let harmony = harmony_requires::is_webpack_harmony_module(&original, self.unresolved_mark);
        if harmony {
            *module = original.clone();
            self.import_tags = ImportTags::default();
            self.lowered_esbuild_namespace = false;
            self.convert_module(module, Attempt::Harmony);
            if !self.keeps_require_in_esm(module, true) {
                self.finish_attempt(module);
                return;
            }
        } else {
            // Any other module: the requires a statement runs before any
            // other effect, moved out of their expression.
            *module = original.clone();
            self.import_tags = ImportTags::default();
            self.lowered_esbuild_namespace = false;
            self.convert_module(module, Attempt::LeadingRequires);
            if self.keeps_require_in_esm(module, false) {
                self.convert_module(module, Attempt::AsWritten);
            }
            if has_module_decl(module) && !self.keeps_require_in_esm(module, false) {
                self.finish_attempt(module);
                return;
            }
        }
        *module = original;
        self.import_tags = ImportTags::default();
        self.keep_commonjs(module);
    }

    /// Keeps the tags of the import specifiers `module` ends with, and tags
    /// a specifier another conversion made from a declarator's require.
    fn settle_import_tags(
        &mut self,
        module: &Module,
        declarator_requires: &HashMap<BindingId, Span>,
    ) {
        let mut locals = HashSet::default();
        for item in &module.body {
            if let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item {
                locals.extend(import.specifiers.iter().map(|specifier| {
                    binding_id(match specifier {
                        ImportSpecifier::Default(default) => &default.local,
                        ImportSpecifier::Named(named) => &named.local,
                        ImportSpecifier::Namespace(namespace) => &namespace.local,
                    })
                }));
            }
        }
        self.import_tags.retain(|local| locals.contains(local));
        tag_declarator_imports(module, declarator_requires, &mut self.import_tags);
    }
}

impl UnEsm {
    /// Finishes `module`, as it was before any conversion attempt, as
    /// CommonJS.
    fn keep_commonjs(&mut self, module: &mut Module) {
        self.lowered_esbuild_namespace = false;
        self.lower_webpack_runtime_calls(module);
        self.finish(module);
    }

    /// Finishes `module` after a conversion attempt. An attempt that left
    /// the module CommonJS (a module gate kept it, such as for an aliased
    /// `exports` or a getter of an inlined function) restored webpack's
    /// runtime calls with it, which the split output does not define: they
    /// are lowered as in [`Self::keep_commonjs`].
    fn finish_attempt(&mut self, module: &mut Module) {
        if !has_module_decl(module) {
            self.lower_webpack_runtime_calls(module);
        }
        self.finish(module);
    }

    /// Lowers the `require.d`/`require.r` calls of a webpack harmony module
    /// that stays CommonJS. The split output has no webpack runtime: define
    /// the exports and the marker the runtime calls would have, in a form an
    /// ES module importer sees.
    fn lower_webpack_runtime_calls(&self, module: &mut Module) {
        lower_webpack_copy_loops(module, self.unresolved_mark);
        if harmony_requires::is_webpack_harmony_module(module, self.unresolved_mark) {
            lower_webpack_export_definitions(module, self.unresolved_mark);
            export_getters::lower_webpack_esmodule_marker(module, self.unresolved_mark);
            export_getters::lexer_visible_export_getters(module, self.unresolved_mark);
        }
    }

    /// Whether `module` became ESM with a whole-value `module.exports`
    /// assignment left in it (`whole_value_assignments`).
    fn keeps_whole_value_in_esm(&self, module: &Module) -> bool {
        has_module_decl(module)
            && whole_value_assignments::has_whole_value_assignment(module, self.unresolved_mark)
    }

    /// Whether `module` became ESM with a require that no later stage
    /// converts. `harmony` as for [`Attempt::Harmony`]: a kept require is no
    /// hoisting barrier there.
    fn keeps_require_in_esm(&self, module: &Module, harmony: bool) -> bool {
        has_module_decl(module)
            && !kept_require::blocking_require_calls(
                module,
                self.unresolved_mark,
                self.later_unpack_stages,
                // A later stage would turn a require after the first barrier
                // into an import loaded before the barrier.
                || {
                    hoist_barrier::first_barrier(module, self.unresolved_mark, harmony)
                        .unwrap_or(module.body.len())
                },
            )
            .is_empty()
    }

    /// One conversion attempt.
    fn convert_module(&mut self, module: &mut Module, attempt: Attempt) {
        let harmony = attempt == Attempt::Harmony;
        // Read before the lowering below removes webpack's `require.d` calls.
        let calls_bundler_helper = calls_bundler_require_helper(module, self.unresolved_mark);
        let harmony_module = calls_bundler_helper
            && harmony_requires::is_webpack_harmony_module(module, self.unresolved_mark);
        // webpack's `require.d` calls become per-name definitions, which the
        // analysis and the export rewrites share with every other producer.
        // A module that stays CommonJS keeps the calls as written.
        let was_commonjs = !has_module_decl(module);
        let before_lowering = (was_commonjs
            && has_webpack_export_definitions(module, self.unresolved_mark))
        .then(|| module.body.clone());
        // A function a minifier inlined into an export getter becomes a
        // declaration again (`inlined_export_getter_declaration`). The
        // restores below undo it with the lowering when the module stays
        // CommonJS, where the getter keeps returning a new function.
        let hoisted = before_lowering.is_some()
            && self.level >= RewriteLevel::Standard
            && inlined_getter_functions::hoist_inlined_getter_functions(
                module,
                self.unresolved_mark,
            );
        let lowered = lower_webpack_export_definitions(module, self.unresolved_mark);
        if hoisted && !lowered {
            if let Some(original) = &before_lowering {
                module.body = original.clone();
            }
        }
        let hidden_requires =
            hoist_barrier::hide_requires_after_barrier(module, self.unresolved_mark, harmony);
        match attempt {
            Attempt::AsWritten => {}
            Attempt::Harmony => {
                harmony_requires::hoist_inlined_requires(module, self.unresolved_mark)
            }
            Attempt::LeadingRequires => {
                leading_requires::hoist_leading_requires(module, self.unresolved_mark)
            }
        }
        self.convert(module, calls_bundler_helper, harmony_module);
        if let (true, Some(original)) = (lowered, before_lowering) {
            if !has_module_decl(module) {
                module.body = original;
            }
        }
        if let Some(hidden) = hidden_requires {
            hoist_barrier::restore_requires(module, hidden, self.unresolved_mark);
        }
    }

    fn finish(&self, module: &mut Module) {
        // Below standard, `UnIndirectCall` keeps the member in
        // `(0, ns.name)(…)` because a member call would gain a receiver. The
        // conversion above replaces the member with the imported binding,
        // leaving `(0, name)(…)`, which calls with no receiver exactly as
        // `name(…)` does.
        if self.level < RewriteLevel::Standard {
            module.visit_mut_with(&mut super::UnIndirectCall::new(
                self.unresolved_mark,
                self.level,
            ));
        }
    }
}

/// How [`UnEsm::convert_module`] treats the requires it finds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Attempt {
    /// Only the shapes each require is written in.
    AsWritten,
    /// Webpack harmony output: a kept require is no hoisting barrier, and
    /// each load Terser inlined into its use gets a binding `UnEsm` converts
    /// (`harmony_requires`).
    Harmony,
    /// The requires a top-level statement runs before any other effect get
    /// a binding before the statement (`leading_requires`).
    LeadingRequires,
}

/// Whether `module` names `require`, `exports`, or `module` as a free
/// variable. Stops at the first one.
fn names_commonjs_variable(module: &Module, unresolved_mark: Mark) -> bool {
    struct Finder {
        unresolved_mark: Mark,
        found: bool,
    }

    impl Visit for Finder {
        fn visit_stmt(&mut self, stmt: &Stmt) {
            if !self.found {
                stmt.visit_children_with(self);
            }
        }

        fn visit_ident(&mut self, ident: &Ident) {
            self.found |= ident.ctxt.outer() == self.unresolved_mark
                && matches!(ident.sym.as_ref(), "require" | "exports" | "module");
        }
    }

    let mut finder = Finder {
        unresolved_mark,
        found: false,
    };
    module.visit_with(&mut finder);
    finder.found
}

fn has_module_decl(module: &Module) -> bool {
    module
        .body
        .iter()
        .any(|item| matches!(item, ModuleItem::ModuleDecl(_)))
}

impl UnEsm {
    /// `harmony_module`: the module called webpack's `require.r` or
    /// `require.d` on `exports` before the lowering removed those calls.
    fn convert(&mut self, module: &mut Module, calls_bundler_helper: bool, harmony_module: bool) {
        // Read before the pre-passes below turn interop-wrapped requires into
        // imports.
        let had_module_decl = has_module_decl(module);
        // Read before the markers are removed below: without one, a
        // `module.exports.default = e` after a whole-value assignment
        // writes a plain property of that value.
        let default_writes = !crate::facts::collect_marks_es_module(module, self.unresolved_mark);
        // UnAssignmentMerging owns safe chain splitting. UnEsm recovers the
        // remaining top-level named-export chains as whole operations. If a
        // chain still remains, keep the CommonJS boundary before any
        // import/export rewrites; converting only its outer write leaves an
        // orphaned RHS.
        // Helper-defined getters become ordinary getter definitions before
        // any analysis, which only knows those.
        self.lowered_esbuild_namespace = lower_export_getter_helpers(module, self.unresolved_mark);
        let original_body = normalize_named_export_chains(module, self.unresolved_mark);
        let current_filename = self.current_filename.clone();
        let has_local_self_require =
            contains_local_self_require(module, self.unresolved_mark, current_filename.as_deref());
        // A module that names none of `require`, `exports` and `module` as a
        // free variable (an ES module, and every module this rule converted
        // before) has nothing for the export analyses and rewrites below,
        // each of which walks all of it.
        let commonjs = names_commonjs_variable(module, self.unresolved_mark);
        let mut storage_plan = if commonjs {
            property_storage_plan(module, self.unresolved_mark)
        } else {
            PropertyStoragePlan::default()
        };
        // Debug builds still run what a module without those names skips,
        // and check that it finds and changes nothing.
        if cfg!(debug_assertions) && !commonjs {
            let plan = property_storage_plan(module, self.unresolved_mark);
            debug_assert!(!plan.keep_commonjs && plan.names.is_empty());
            debug_assert!(!has_unhandled_named_export_chain(
                module,
                self.unresolved_mark,
                &plan.names
            ));
            debug_assert!(!uses_whole_exports_object(module, self.unresolved_mark));
        }
        if has_local_self_require {
            // The property-storage rewrite skips these modules (see below),
            // but the module gate still applies.
            storage_plan.names.clear();
        }
        if storage_plan.keep_commonjs {
            if let Some(original) = original_body {
                module.body = original;
            }
            return;
        }
        if commonjs
            && has_unhandled_named_export_chain(module, self.unresolved_mark, &storage_plan.names)
        {
            if let Some(original) = original_body {
                module.body = original;
            }
            return;
        }
        // Named/default member argument pre-passes cannot prove that a self
        // export is initialized before the call. Keep the whole CommonJS
        // boundary; otherwise an early partial-object read becomes an ESM TDZ
        // read.
        if has_local_self_require
            && (has_toplevel_require_named_member_self_arg(
                &module.body,
                self.unresolved_mark,
                current_filename.as_deref(),
            ) || has_toplevel_require_default_member_self_arg(
                &module.body,
                self.unresolved_mark,
                current_filename.as_deref(),
            ))
        {
            return;
        }
        // The module gate lets `exports` through as a call argument or an `in`
        // operand, because recognized helpers that take it (`__exportStar`,
        // `require.d`, export-star loops) are recovered below. A use that
        // survives conversion would throw in ESM, so keep the original to
        // restore then.
        let uses_whole_exports =
            commonjs && uses_whole_exports_object(module, self.unresolved_mark);
        let original_cjs_module = if has_local_self_require || uses_whole_exports {
            Some(module.clone())
        } else {
            None
        };
        if !prepare_swc_async_namespace_requires(module, self.unresolved_mark) {
            return;
        }
        // The module is becoming ESM, so its `__esModule` and
        // `Symbol.toStringTag` markers go, nested ones included: ESM has no
        // `exports` to define them on. Every return above keeps CommonJS,
        // where a consumer's interop check still reads the marker, and the
        // restores below bring it back with the rest of the module.
        module.visit_mut_with(&mut super::UnEsmoduleFlag::new(self.unresolved_mark));
        // `interopRequireDefault(require(x))` now means the default import of
        // `x`, and the wildcard interop its namespace import. Every return
        // above keeps CommonJS, where the unwrapped forms mean the whole
        // module, so the calls stay. A call around a `require` inside a
        // function stays too: that `require` does not become an import.
        let local_helpers = self.local_helpers.clone().unwrap_or_else(|| {
            std::rc::Rc::new(LocalHelperContext::collect_with_mark(
                module,
                self.unresolved_mark,
            ))
        });
        // A `.default` read on the value of a whole-value provider reads
        // that member of its default import. Runs before the interop unwrap,
        // which leaves `require(p).default` for the default import itself.
        let default_reads = whole_value_members::read_whole_value_members(
            module,
            self.unresolved_mark,
            &self.whole_value_sources,
            whole_value_members::Reads::Default,
        );
        UnInteropRequireDefault::run_with_helpers(module, &local_helpers, InteropScope::All);
        UnInteropRequireWildcard::run_with_helpers(module, &local_helpers, InteropScope::All);
        recover_coupled_commonjs_default_binding(module, self.unresolved_mark);
        // A read of `module.exports` after its one assignment reads a
        // binding of the assigned value, which `export default` keeps.
        default_self_reads::bind_default_self_reads(module, self.unresolved_mark, default_writes);
        // A member read on the value of a whole-value provider reads its
        // default import, where the input read it. Runs before the hoisting
        // below would move a call argument's read ahead of the arguments
        // before it, and again once the export and compound-declaration
        // pre-passes expose more declarators.
        let mut whole_value_reads = default_reads;
        whole_value_reads.extend(whole_value_members::read_whole_value_members(
            module,
            self.unresolved_mark,
            &self.whole_value_sources,
            whole_value_members::Reads::Members,
        ));
        // Phase -1: hoist require() calls out of complex expressions
        hoist_embedded_requires(module, self.unresolved_mark);
        // Parallel to the named-member pass inside hoist_embedded_requires.
        // Must not sit behind has_hoistable_require: a file whose only
        // hoistable shape is `require(mod).default` as a call argument would
        // otherwise skip the pre-pass entirely.
        hoist_toplevel_require_default_member_args(module, self.unresolved_mark);
        debug_assert!(commonjs || !names_commonjs_variable(module, self.unresolved_mark));
        if cfg!(debug_assertions) && !commonjs {
            let mut rewritten = module.clone();
            split_called_module_exports_assignments(&mut rewritten, self.unresolved_mark);
            split_chained_local_module_exports_assignments(&mut rewritten, self.unresolved_mark);
            split_compound_exports(&mut rewritten, self.unresolved_mark);
            rewrite_commonjs_export_stars(&mut rewritten, self.unresolved_mark, |source| {
                self.names_are_default_members(source)
            });
            debug_assert!(rewritten == *module);
        }
        if commonjs {
            split_called_module_exports_assignments(module, self.unresolved_mark);
            split_chained_local_module_exports_assignments(module, self.unresolved_mark);
            // Phase 0: split compound `var s = exports.X = expr` →
            //          `var s = expr; exports.X = s;`
            split_compound_exports(module, self.unresolved_mark);
            rewrite_commonjs_export_stars(module, self.unresolved_mark, |source| {
                self.names_are_default_members(source)
            });
        }
        rewrite_webpack_export_getters(module, self.unresolved_mark);
        if !had_module_decl {
            rewrite_recovered_default_only_default_compat_block(module, self.unresolved_mark);
        }
        remove_dead_named_only_default_compat_blocks(module, self.unresolved_mark);
        lower_exported_cjs_requires(module, self.unresolved_mark);
        whole_value_reads.extend(whole_value_members::read_whole_value_members(
            module,
            self.unresolved_mark,
            &self.whole_value_sources,
            whole_value_members::Reads::Members,
        ));
        preserve_written_cjs_require_bindings(module, self.unresolved_mark);
        export_getters::snapshot_unresolved_id_require_getters(module, self.unresolved_mark);
        // Runs after the getter and wrapper pre-passes, whose shapes it would
        // otherwise rewrite. A self-require reads the partially built
        // `exports` object, which a module binding cannot represent; those
        // modules stay on the statement path, which proves its own cases.
        debug_assert!(commonjs || !names_commonjs_variable(module, self.unresolved_mark));
        if cfg!(debug_assertions) && !commonjs && !has_local_self_require {
            let mut rewritten = module.clone();
            recover_export_storage(&mut rewritten, self.unresolved_mark);
            debug_assert!(rewritten == *module);
        }
        if commonjs && !has_local_self_require {
            recover_export_storage(module, self.unresolved_mark);
        }
        let unresolved_reference_names =
            collect_unresolved_reference_names(module, self.unresolved_mark);
        let all_declared_names = collect_all_declared_names(module);
        let direct_eval = DirectEvalAnalyzer::of(module);
        // The name inventory already proves whether any CommonJS runtime
        // binding exists. Pure ESM still needs import ordering and export
        // cleanup below, but cannot use any of these CommonJS proofs.
        let (binding_uses, commonjs_read_recovery, require_bindings) =
            if ["require", "exports", "module"]
                .iter()
                .any(|name| unresolved_reference_names.contains(&Atom::from(*name)))
            {
                let uses = BindingUseIndex::collect(module);
                let evidence =
                    collect_commonjs_read_recovery_evidence(module, self.unresolved_mark, &uses);
                let requires = collect_stable_require_bindings(module, &uses, self.unresolved_mark);
                (uses, evidence, requires)
            } else {
                Default::default()
            };

        let hoisted_bindings = collect_hoisted_top_level_bindings(module);
        let items = std::mem::take(&mut module.body);

        // Phase 1: classify
        let mut classified: Vec<Classified> = Vec::with_capacity(items.len());

        let mut stable_default = None;
        for item in items {
            let property_write = stable_default.as_ref().and_then(|binding| {
                preserve_default_property_write(&item, binding, self.unresolved_mark)
            });
            let next_default =
                top_level_module_exports_ident_assignment(&item, self.unresolved_mark).filter(
                    |(span, _)| {
                        Some(*span) == commonjs_read_recovery.stable_default_assignment_span
                    },
                );
            let mut entry = classify_item(
                item,
                self.unresolved_mark,
                &require_bindings,
                &self.whole_value_sources,
            );
            let mut property_write = property_write;
            if default_writes
                && matches!(
                    &entry,
                    Classified::CjsExport {
                        kind: CjsExportKind::NamedDefault { .. } | CjsExportKind::SelfRef,
                        ..
                    }
                )
            {
                // `module.exports.default = e` after the stable default is a
                // plain property of that value, not the default export.
                if let Some(write) = property_write.take() {
                    entry = Classified::Keep(ModuleItem::Stmt(Stmt::Expr(ExprStmt {
                        span: DUMMY_SP,
                        expr: write,
                    })));
                }
            }
            if let (
                Some(write),
                Classified::CjsExport {
                    kind: CjsExportKind::Named { expr, is_void, .. },
                    ..
                },
            ) = (property_write, &mut entry)
            {
                if matches!(expr.as_ref(), Expr::Ident(id)
                    if stable_default.as_ref().is_some_and(|binding| same_ident(id, binding)))
                {
                    // Reading the proven stable default again is harmless;
                    // keep the original named binding instead of an alias.
                    classified.push(Classified::Keep(ModuleItem::Stmt(Stmt::Expr(ExprStmt {
                        span: DUMMY_SP,
                        expr: write,
                    }))));
                } else if matches!(expr.as_ref(), Expr::Ident(id) if {
                    let id = binding_id(id);
                    binding_uses.has_single_declaration(&id) && !binding_uses.has_direct_write(&id)
                }) {
                    // A binding declared once and never written holds the
                    // written value for good: write it on the default where
                    // the input did, and export the binding itself, which
                    // the export renames can then name after the export.
                    classified.push(Classified::Keep(ModuleItem::Stmt(Stmt::Expr(ExprStmt {
                        span: DUMMY_SP,
                        expr: write,
                    }))));
                } else {
                    *expr = write;
                    // Even an undefined sentinel writes an observable property.
                    *is_void = false;
                }
            }
            classified.push(entry);
            if let Some((_, binding)) = next_default {
                stable_default = Some(binding);
            }
        }

        // Webpack/Babel interop often emits:
        //   exports.default = value;
        //   module.exports = exports.default;
        // The second assignment only mirrors the CommonJS shape.  If treated as
        // the last default export, it strands the real value as a side-effect.
        remove_default_export_mirrors(&mut classified, self.unresolved_mark);

        // Phase 2: export dedup
        struct ExportEntry {
            classified_idx: usize,
            name: Option<Atom>, // None = default
            is_void: bool,
        }

        let mut export_entries: Vec<ExportEntry> = Vec::new();
        for (idx, c) in classified.iter().enumerate() {
            if let Classified::CjsExport { kind, .. } = c {
                let (name, is_void) = match kind {
                    CjsExportKind::EsModuleFlag => continue,
                    CjsExportKind::ModuleExportsDefault { .. } => (None, false),
                    CjsExportKind::NamedDefault { .. } => (None, false),
                    CjsExportKind::ReExport { name, .. } => {
                        ((name.as_ref() != "default").then(|| name.clone()), false)
                    }
                    CjsExportKind::Named { name, is_void, .. } => {
                        ((name.as_ref() != "default").then(|| name.clone()), *is_void)
                    }
                    CjsExportKind::DefaultMirror => {
                        export_entries.push(ExportEntry {
                            classified_idx: idx,
                            name: None,
                            is_void: true,
                        });
                        continue;
                    }
                    CjsExportKind::SelfRef => {
                        export_entries.push(ExportEntry {
                            classified_idx: idx,
                            name: None,
                            is_void: true,
                        });
                        continue;
                    }
                };
                export_entries.push(ExportEntry {
                    classified_idx: idx,
                    name,
                    is_void,
                });
            }
        }

        // For each unique name, find the last non-void index
        let mut last_real: HashMap<Option<Atom>, usize> = HashMap::default();
        for e in &export_entries {
            if !e.is_void {
                last_real.insert(e.name.clone(), e.classified_idx);
            }
        }

        // Build drop set
        let mut drop_set: crate::collections::HashSet<usize> =
            crate::collections::HashSet::default();
        for e in &export_entries {
            if e.is_void {
                drop_set.insert(e.classified_idx);
            } else if let Some(&last_idx) = last_real.get(&e.name) {
                if e.classified_idx != last_idx {
                    drop_set.insert(e.classified_idx);
                }
            }
        }

        // A require binding used exclusively by kept live re-export getters no
        // longer needs a local import. The export-from declaration itself is
        // the module evaluation dependency. If any getter is dropped or the
        // binding has another use, retain the ordinary import.
        let mut kept_reexport_counts: HashMap<BindingId, usize> = HashMap::default();
        for (idx, item) in classified.iter().enumerate() {
            if drop_set.contains(&idx) {
                continue;
            }
            if let Classified::CjsExport {
                kind: CjsExportKind::ReExport { binding, .. },
                ..
            } = item
            {
                *kept_reexport_counts.entry(binding.clone()).or_default() += 1;
            }
        }
        let consumed_reexport_bindings: HashSet<BindingId> = kept_reexport_counts
            .into_iter()
            .filter_map(|(binding, count)| {
                (binding_uses.use_count(&binding) == count).then_some(binding)
            })
            .collect();

        // The import local each require becomes, with its call, for the
        // tags. A require only live re-exports read becomes no import.
        let mut require_locals: Vec<(BindingId, Span)> = classified
            .iter()
            .filter_map(|item| match item {
                Classified::CjsRequire(kind) => Some(kind.import_locals()),
                _ => None,
            })
            .flatten()
            .map(|(local, call)| (binding_id(local), call))
            .filter(|(local, _)| !consumed_reexport_bindings.contains(local))
            .collect();
        // A binding of a whole-value provider stands for every require whose
        // member read it now holds.
        require_locals.extend(
            whole_value_reads
                .into_iter()
                .filter(|(local, _)| !consumed_reexport_bindings.contains(local)),
        );
        // The specifiers the input wrote that join such an import.
        let mut merged_locals: Vec<BindingId> = Vec::new();

        // Phase 3: collect imports — build source_map keyed by String
        let mut source_order: Vec<String> = Vec::new();
        let mut source_map: HashMap<String, SourceEntry> = HashMap::default();

        // First pass: mark which sources have CJS requires
        let mut cjs_sources: crate::collections::HashSet<String> =
            crate::collections::HashSet::default();
        for c in classified.iter() {
            let src = match c {
                Classified::CjsRequire(CjsRequireKind::Bare { source }) => source.clone(),
                Classified::CjsRequire(CjsRequireKind::Default { local, source, .. }) => {
                    if consumed_reexport_bindings.contains(&(local.sym.clone(), local.ctxt)) {
                        continue;
                    }
                    source.clone()
                }
                Classified::CjsRequire(CjsRequireKind::Named { source, .. }) => source.clone(),
                Classified::CjsRequire(CjsRequireKind::DefaultProp { source, .. }) => {
                    source.clone()
                }
                Classified::CjsRequire(CjsRequireKind::NamedProp { source, .. }) => source.clone(),
                _ => continue,
            };
            cjs_sources.insert(src);
        }

        for c in classified.iter() {
            match c {
                Classified::ExistingImport(import) => {
                    let Some(import) =
                        without_consumed_namespace_imports(import, &consumed_reexport_bindings)
                    else {
                        continue;
                    };
                    let import = &import;
                    let src = wtf8_to_string(&import.src.value);

                    if cjs_sources.contains(&src) {
                        // Source has CJS requires → absorb non-namespace specifiers into source_map
                        let has_ns = import
                            .specifiers
                            .iter()
                            .any(|s| matches!(s, ImportSpecifier::Namespace(_)));
                        let has_non_ns = import
                            .specifiers
                            .iter()
                            .any(|s| !matches!(s, ImportSpecifier::Namespace(_)));

                        if has_non_ns {
                            let entry =
                                get_or_insert(&mut source_order, &mut source_map, src.clone());
                            entry.has_cjs = true;
                            for spec in &import.specifiers {
                                match spec {
                                    ImportSpecifier::Default(d) => {
                                        merged_locals.push(binding_id(&d.local));
                                        entry.add_default(d.local.clone())
                                    }
                                    ImportSpecifier::Named(n) => {
                                        let imported: Atom = match &n.imported {
                                            Some(ModuleExportName::Ident(i)) => i.sym.clone(),
                                            Some(ModuleExportName::Str(_)) => n.local.sym.clone(),
                                            None => n.local.sym.clone(),
                                        };
                                        merged_locals.push(binding_id(&n.local));
                                        entry.add_named(imported, n.local.clone());
                                    }
                                    ImportSpecifier::Namespace(_) => {}
                                }
                            }
                        } else if !has_ns && import.specifiers.is_empty() {
                            let entry =
                                get_or_insert(&mut source_order, &mut source_map, src.clone());
                            entry.has_cjs = true;
                            entry.set_bare();
                        }

                        // Namespace specifiers in a source-with-CJS: keep as original pass-through
                        if has_ns {
                            // Build a namespace-only import to pass through
                            let ns_specs: Vec<ImportSpecifier> = import
                                .specifiers
                                .iter()
                                .filter(|s| matches!(s, ImportSpecifier::Namespace(_)))
                                .cloned()
                                .collect();
                            if !ns_specs.is_empty() {
                                let ns_import = ImportDecl {
                                    specifiers: ns_specs,
                                    ..import.clone()
                                };
                                // Use a unique key to preserve ordering in source_order
                                let ns_key = format!("__ns__:{}", src);
                                let entry =
                                    get_or_insert(&mut source_order, &mut source_map, ns_key);
                                entry.original_imports.push(ns_import);
                            }
                        }
                    } else {
                        // No CJS for this source — pass through entire import unchanged
                        let entry = get_or_insert(&mut source_order, &mut source_map, src);
                        entry.original_imports.push(import.clone());
                    }
                }
                Classified::CjsRequire(kind) => match kind {
                    CjsRequireKind::Bare { source } => {
                        let entry =
                            get_or_insert(&mut source_order, &mut source_map, source.clone());
                        entry.has_cjs = true;
                        entry.set_bare();
                    }
                    CjsRequireKind::Default { local, source, .. } => {
                        if consumed_reexport_bindings.contains(&(local.sym.clone(), local.ctxt)) {
                            continue;
                        }
                        let entry =
                            get_or_insert(&mut source_order, &mut source_map, source.clone());
                        entry.has_cjs = true;
                        entry.add_default(local.clone());
                    }
                    CjsRequireKind::Named {
                        specifiers, source, ..
                    } => {
                        let entry =
                            get_or_insert(&mut source_order, &mut source_map, source.clone());
                        entry.has_cjs = true;
                        for (imported, local) in specifiers {
                            entry.add_named(imported.clone(), local.clone());
                        }
                    }
                    CjsRequireKind::DefaultProp { local, source, .. } => {
                        let entry =
                            get_or_insert(&mut source_order, &mut source_map, source.clone());
                        entry.has_cjs = true;
                        entry.add_default(local.clone());
                    }
                    CjsRequireKind::NamedProp {
                        prop,
                        local,
                        source,
                        ..
                    } => {
                        let entry =
                            get_or_insert(&mut source_order, &mut source_map, source.clone());
                        entry.has_cjs = true;
                        entry.add_named(prop.clone(), local.clone());
                    }
                },
                _ => {}
            }
        }

        // Build import declarations
        let mut import_decls: Vec<ModuleItem> = Vec::new();

        // Process sources in first-seen order
        for src in &source_order {
            let entry = &source_map[src];
            if entry.has_cjs {
                // Merge CJS requires with any existing imports for this source
                build_import_decls(src, entry, &mut import_decls);
            } else {
                // No CJS requires — pass through original imports unchanged
                for orig in &entry.original_imports {
                    import_decls.push(ModuleItem::ModuleDecl(ModuleDecl::Import(orig.clone())));
                }
            }
        }

        // Collect local names that conflict with export names. Export names
        // take priority (they're meaningful from the original source), so we
        // rename the conflicting locals to free up the name for the export.
        let mut local_names: HashSet<Atom> = HashSet::default();
        for item in &import_decls {
            if let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item {
                for spec in &import.specifiers {
                    match spec {
                        ImportSpecifier::Named(n) => {
                            local_names.insert(n.local.sym.clone());
                        }
                        ImportSpecifier::Default(d) => {
                            local_names.insert(d.local.sym.clone());
                        }
                        ImportSpecifier::Namespace(ns) => {
                            local_names.insert(ns.local.sym.clone());
                        }
                    }
                }
            }
        }
        for c in &classified {
            match c {
                Classified::Keep(ModuleItem::Stmt(Stmt::Decl(decl))) => {
                    collect_decl_names(decl, &mut local_names);
                }
                Classified::Keep(ModuleItem::Stmt(stmt)) => {
                    for_each_nested_module_var_pat(stmt, &mut |pat| {
                        collect_pat_names(pat, &mut local_names)
                    });
                }
                _ => {}
            }
        }

        // Find export names that clash with existing locals.
        // Export names take priority (meaningful from original source), so
        // rename the conflicting locals before building export items.
        //
        // A name a direct eval may refer to stays with its local, and an
        // export of that name declares no binding for the eval to find: it is
        // exported from a prefixed local instead, like an export whose name
        // the module reads as a global.
        let mut unbindable_export_names = unresolved_reference_names.clone();
        let mut export_names: HashSet<Atom> = HashSet::default();
        for (idx, c) in classified.iter().enumerate() {
            if drop_set.contains(&idx) {
                continue;
            }
            if let Classified::CjsExport {
                kind:
                    CjsExportKind::Named {
                        name,
                        expr,
                        is_void: false,
                        ..
                    },
                ..
            } = c
            {
                if direct_eval.may_observe(name) {
                    unbindable_export_names.insert(name.clone());
                    continue;
                }
                let is_ident = matches!(expr.as_ref(), Expr::Ident(_));
                if !is_ident && local_names.contains(name) {
                    export_names.insert(name.clone());
                }
            }
        }

        // A CommonJS property assignment snapshots its RHS at this statement.
        // Keep an identifier export as a live alias only when its binding is
        // stable; a later direct or deferred write must not update the public
        // property retroactively. Getter-based exports are deliberately live.
        // Record this before conflict renames change binding identities.
        let snapshot_export_indices: HashSet<usize> = classified
            .iter()
            .enumerate()
            .filter_map(|(idx, classified)| {
                let Classified::CjsExport {
                    kind:
                        CjsExportKind::Named {
                            expr,
                            is_void: false,
                            is_live: false,
                            ..
                        },
                    ..
                } = classified
                else {
                    return None;
                };
                let Expr::Ident(ident) = expr.as_ref() else {
                    return None;
                };
                binding_uses
                    .has_direct_write(&binding_id(ident))
                    .then_some(idx)
            })
            .collect();

        // Rename conflicting locals before building exports. The export
        // expression can reference a conflicting module-level local, so apply
        // binding-id renames to both kept items and export expressions.
        let mut used_export_binding_names = all_declared_names.clone();
        used_export_binding_names.extend(unresolved_reference_names.iter().cloned());
        used_export_binding_names.extend(direct_eval.known_source_names());
        if !export_names.is_empty() {
            let mut used_names = all_declared_names.clone();
            used_names.extend(export_names.iter().cloned());
            used_names.extend(direct_eval.known_source_names());
            let mut renames = Vec::new();

            collect_conflicting_import_renames(
                &import_decls,
                &export_names,
                &mut used_names,
                &mut renames,
            );
            for c in &classified {
                match c {
                    Classified::Keep(ModuleItem::Stmt(Stmt::Decl(decl))) => {
                        collect_conflicting_decl_renames(
                            decl,
                            &export_names,
                            &mut used_names,
                            &mut renames,
                        );
                    }
                    Classified::Keep(ModuleItem::Stmt(stmt)) => {
                        for_each_nested_module_var_pat(stmt, &mut |pat| {
                            collect_conflicting_pat_renames(
                                pat,
                                &export_names,
                                &mut used_names,
                                &mut renames,
                            )
                        });
                    }
                    _ => {}
                }
            }

            if !renames.is_empty() {
                for item in &mut import_decls {
                    rename_bindings(item, &renames);
                }
                for local in require_locals
                    .iter_mut()
                    .map(|(local, _)| local)
                    .chain(&mut merged_locals)
                {
                    if let Some(rename) = renames.iter().find(|rename| rename.old == *local) {
                        local.0 = rename.new.clone();
                    }
                }
                for c in classified.iter_mut() {
                    match c {
                        Classified::Keep(item) => rename_bindings(item, &renames),
                        Classified::CjsExport { kind, .. } => rename_export_kind(kind, &renames),
                        _ => {}
                    }
                }
            }
            used_export_binding_names.extend(renames.into_iter().map(|rename| rename.new));
        }

        for item in &classified {
            if let Classified::CjsExport {
                kind: CjsExportKind::Named { name, .. },
                ..
            } = item
            {
                used_export_binding_names.insert(name.clone());
            }
        }

        // Build final module body
        let mut new_body: Vec<ModuleItem> = import_decls;

        for (idx, c) in classified.into_iter().enumerate() {
            match c {
                Classified::ExistingImport(_) => {} // skip, already absorbed
                Classified::CjsRequire(_) => {}     // skip, replaced by import
                Classified::CjsExport { span, kind } => {
                    if drop_set.contains(&idx) {
                        new_body.extend(build_dropped_export_side_effect_items(
                            span,
                            kind,
                            self.unresolved_mark,
                            &hoisted_bindings,
                        ));
                    } else {
                        // A global has no module binding to re-export, so
                        // copy its value like the CommonJS write did.
                        let snapshot_ident = snapshot_export_indices.contains(&idx)
                            || exports_unresolved_ident(&kind, self.unresolved_mark);
                        new_body.extend(build_export_items(
                            span,
                            kind,
                            snapshot_ident,
                            &mut used_export_binding_names,
                            &unbindable_export_names,
                            &all_declared_names,
                        ));
                    }
                }
                Classified::Keep(item) => {
                    new_body.push(item);
                }
            }
        }

        recover_stable_commonjs_reads(&mut new_body, self.unresolved_mark, &commonjs_read_recovery);
        merge_decl_and_named_export(&mut new_body);
        inline_adjacent_default_export_aliases(&mut new_body);
        module.body = new_body;
        let tags_before = self.import_tags.clone();
        for (local, call) in require_locals {
            self.import_tags.insert(local, call);
        }
        for local in merged_locals {
            self.import_tags.insert_merged(local);
        }

        let Some(original) = original_cjs_module else {
            return;
        };
        if let Some(current_filename) = current_filename
            .as_deref()
            .filter(|_| has_local_self_require)
        {
            // A self-require used only through a provider's proven named
            // surface can use the same conservative namespace representation
            // as the unpack fact barrier. Apply that proof locally so the
            // phase-1 fact collector sees a linkable edge too. Whole-value,
            // mutable, computed, escaping, and otherwise incompatible reads
            // remain default imports and trigger the rollback below.
            let mut local_facts = ModuleFactsMap::new();
            local_facts.insert(current_filename, collect_module_facts(module));
            run_provider_namespace_repair(
                module,
                &local_facts,
                Some(current_filename),
                self.unresolved_mark,
                false,
                &self.import_tags,
            );
            if has_unlinkable_default_self_import(module, current_filename) {
                // CommonJS returns the current, partially initialized
                // `module.exports` object for a self-require. If recovery did
                // not also establish a default export, the synthesized default
                // self-import cannot even link. Roll back this rule as one
                // unit instead of mixing an unrepresentable edge with ESM.
                *module = original;
                self.import_tags = tags_before;
                return;
            }
        }
        if uses_whole_exports {
            // Converted getters no longer touch `exports`, so a default-object
            // compatibility block for a module without a default can be proven
            // dead now. Unpack runs UnEsm again on its output and removed it
            // there; do it here so the check below sees the final shape.
            remove_dead_named_only_default_compat_blocks(module, self.unresolved_mark);
            // Restoring is worth it only when the original runs as CommonJS
            // on its own. A webpack harmony module does once its runtime
            // calls are lowered: `finish_attempt` defines its `require.d`
            // getters and its `require.r` marker on the real `exports`. One
            // that uses any other runtime helper, which no CommonJS loader
            // provides, cannot; its converted form keeps the recovered
            // exports and reports the leftover use instead.
            //
            // A webpack harmony module keeps CommonJS too when a getter of a
            // function a minifier inlined is left at the top level: ESM would
            // throw on load, while `finish_attempt` defines the getters on the
            // real `exports`.
            if unrecovered_commonjs_export_names(module, self.unresolved_mark)
                .iter()
                .any(|name| name == WHOLE_EXPORTS)
            {
                let runs_as_commonjs = !calls_bundler_helper
                    || (harmony_module
                        && (only_lowerable_webpack_runtime_uses(&original, self.unresolved_mark)
                            || has_inlined_function_getter_definition(
                                module,
                                self.unresolved_mark,
                            )));
                if runs_as_commonjs {
                    *module = original;
                    self.import_tags = tags_before;
                }
            }
        }
    }
}

/// Whether a top-level `Object.defineProperty(exports, "name", { get })` of
/// `module` returns a function expression: a function a minifier inlined into
/// a webpack export getter that [`inlined_getter_functions`] did not move out
/// (`inlined_export_getter_declaration`). No later pass recovers it, and an
/// ES module throws on the definition when it loads.
fn has_inlined_function_getter_definition(module: &Module, unresolved_mark: Mark) -> bool {
    module.body.iter().any(|item| {
        let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
            return false;
        };
        let Expr::Call(call) = strip_parens(&statement.expr) else {
            return false;
        };
        let [target, _, descriptor] = call.args.as_slice() else {
            return false;
        };
        is_object_define_property_global_call(call, unresolved_mark)
            && is_cjs_export_object_expr(&target.expr, unresolved_mark)
            && extract_define_property_getter_expr(&descriptor.expr)
                .is_some_and(|value| matches!(strip_parens(&value), Expr::Fn(_)))
    })
}

/// Members of the free `require` that work under CommonJS without a bundler
/// runtime: Node's own `require` properties and the `Function.prototype`
/// methods every function has.
const COMMONJS_REQUIRE_MEMBERS: &[&str] = &[
    "resolve",
    "cache",
    "main",
    "extensions",
    "apply",
    "call",
    "bind",
];

/// Whether `member` reads a member of the free `require` that only a bundler
/// runtime provides, such as webpack's `require.d`: any member except the
/// [`COMMONJS_REQUIRE_MEMBERS`].
fn is_bundler_require_member(member: &MemberExpr, unresolved_mark: Mark) -> bool {
    matches!(strip_parens(&member.obj), Expr::Ident(object)
        if is_unresolved_ident(object, "require", unresolved_mark))
        && member
            .prop
            .as_ident()
            .is_none_or(|prop| !COMMONJS_REQUIRE_MEMBERS.contains(&prop.sym.as_ref()))
}

/// Whether every use of a member of the free `require` in `module`, a webpack
/// harmony module whose `require.d` calls were lowered, is one that
/// `lower_webpack_runtime_calls` also removes when the module stays
/// CommonJS: a top-level `require.r(exports);` statement. A `require.d` call
/// left after the lowering (nested, or a name defined twice) and any other
/// helper, read or called, would still need webpack's runtime. The
/// [`COMMONJS_REQUIRE_MEMBERS`] are allowed.
fn only_lowerable_webpack_runtime_uses(module: &Module, unresolved_mark: Mark) -> bool {
    struct Finder {
        unresolved_mark: Mark,
        found: bool,
    }
    impl Visit for Finder {
        fn visit_member_expr(&mut self, member: &MemberExpr) {
            if is_bundler_require_member(member, self.unresolved_mark) {
                self.found = true;
                return;
            }
            member.visit_children_with(self);
        }
    }
    let mut finder = Finder {
        unresolved_mark,
        found: false,
    };
    module
        .body
        .iter()
        .filter(|item| !export_getters::is_webpack_esmodule_marker(item, unresolved_mark))
        .all(|item| {
            item.visit_with(&mut finder);
            !finder.found
        })
}

/// Whether `module` calls a member of the free `require` that only a bundler
/// runtime provides, such as webpack's `require.d` or `require.r`; see
/// [`is_bundler_require_member`].
fn calls_bundler_require_helper(module: &Module, unresolved_mark: Mark) -> bool {
    struct Finder {
        unresolved_mark: Mark,
        found: bool,
    }
    impl Visit for Finder {
        fn visit_call_expr(&mut self, call: &CallExpr) {
            if let Callee::Expr(callee) = &call.callee {
                if let Expr::Member(member) = strip_parens(callee) {
                    if is_bundler_require_member(member, self.unresolved_mark) {
                        self.found = true;
                        return;
                    }
                }
            }
            call.visit_children_with(self);
        }
    }
    let mut finder = Finder {
        unresolved_mark,
        found: false,
    };
    module.visit_with(&mut finder);
    finder.found
}

pub(crate) fn contains_local_self_require(
    module: &Module,
    unresolved_mark: Mark,
    current_filename: Option<&str>,
) -> bool {
    let Some(current_filename) = current_filename else {
        return false;
    };
    let Some((normalized_filename, current_key)) = current_module_path_context(current_filename)
    else {
        return false;
    };

    let mut finder = LocalSelfRequireFinder {
        unresolved_mark,
        current_filename: &normalized_filename,
        current_key: &current_key,
        found: false,
    };
    module.visit_with(&mut finder);
    finder.found
}

fn current_module_path_context(current_filename: &str) -> Option<(String, String)> {
    let normalized_filename = current_filename.replace('\\', "/");
    let basename = normalized_filename.rsplit('/').next()?;
    if basename.is_empty() {
        return None;
    }
    let current_key = resolve_relative_specifier(&normalized_filename, &format!("./{basename}"))?;
    Some((normalized_filename, current_key))
}

fn has_unlinkable_default_self_import(module: &Module, current_filename: &str) -> bool {
    if module_has_default_export(module) {
        return false;
    }
    let Some((normalized_filename, current_key)) = current_module_path_context(current_filename)
    else {
        return false;
    };

    module.body.iter().any(|item| {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            return false;
        };
        if !import
            .specifiers
            .iter()
            .any(|specifier| matches!(specifier, ImportSpecifier::Default(_)))
        {
            return false;
        }
        let Some(source) = import.src.value.as_str() else {
            return false;
        };
        resolve_relative_specifier(&normalized_filename, source).as_deref() == Some(&current_key)
    })
}

fn module_has_default_export(module: &Module) -> bool {
    module.body.iter().any(|item| {
        let ModuleItem::ModuleDecl(decl) = item else {
            return false;
        };
        match decl {
            ModuleDecl::ExportDefaultDecl(_) | ModuleDecl::ExportDefaultExpr(_) => true,
            ModuleDecl::ExportNamed(export) => {
                export.specifiers.iter().any(|specifier| match specifier {
                    ExportSpecifier::Default(_) => true,
                    ExportSpecifier::Named(named) => module_export_name_is_default(
                        named.exported.as_ref().unwrap_or(&named.orig),
                    ),
                    ExportSpecifier::Namespace(namespace) => {
                        module_export_name_is_default(&namespace.name)
                    }
                })
            }
            _ => false,
        }
    })
}

fn module_export_name_is_default(name: &ModuleExportName) -> bool {
    match name {
        ModuleExportName::Ident(name) => name.sym == "default",
        ModuleExportName::Str(name) => name.value.as_str() == Some("default"),
    }
}

struct LocalSelfRequireFinder<'a> {
    unresolved_mark: Mark,
    current_filename: &'a str,
    current_key: &'a str,
    found: bool,
}

impl Visit for LocalSelfRequireFinder<'_> {
    fn visit_call_expr(&mut self, call: &CallExpr) {
        if self.found {
            return;
        }
        if let Some(source) = is_require_call(call, self.unresolved_mark) {
            if resolve_relative_specifier(self.current_filename, &source).as_deref()
                == Some(self.current_key)
            {
                self.found = true;
                return;
            }
        }
        call.visit_children_with(self);
    }
}

/// Evidence retained across CommonJS export classification. The classifier
/// removes the runtime assignment nodes that establish these identities, so
/// read recovery must prove them before building the ESM body and consume the
/// proof afterwards.
#[derive(Default)]
struct CommonJsReadRecoveryEvidence {
    /// Span of the sole direct `module.exports = stableBinding` assignment.
    /// The rebuilt `export default stableBinding` keeps this span, allowing us
    /// to recover the possibly-renamed binding without carrying stale ids.
    stable_default_assignment_span: Option<Span>,
}

fn collect_commonjs_read_recovery_evidence(
    module: &Module,
    unresolved_mark: Mark,
    uses: &BindingUseIndex,
) -> CommonJsReadRecoveryEvidence {
    let mut direct_eval = DirectEvalPresence::default();
    module.visit_with(&mut direct_eval);
    if direct_eval.found {
        // Direct eval can read or replace CommonJS runtime properties and
        // local captures without producing statically visible use sites.
        return CommonJsReadRecoveryEvidence::default();
    }

    CommonJsReadRecoveryEvidence {
        stable_default_assignment_span: collect_stable_default_assignment_span(
            module,
            unresolved_mark,
            uses,
        ),
    }
}

/// Recover Babel runtime helpers whose mutable CommonJS value is always kept
/// identical to one top-level function binding:
///
/// ```js
/// function helper(value) {
///   module.exports = helper = selectImplementation();
///   module.exports.default = module.exports;
///   return helper(value);
/// }
/// module.exports = helper;
/// module.exports.default = module.exports;
/// ```
///
/// A snapshot `export default helper` is insufficient here: the helper and
/// `module.exports` are replaced together on first use. When the complete
/// resolved module proves that every write remains coupled, use the function
/// binding as the runtime value and expose it through a live export specifier.
/// Property mirrors stay as real mutations of that binding.
fn recover_coupled_commonjs_default_binding(module: &mut Module, unresolved_mark: Mark) {
    let Some(plan) = find_coupled_commonjs_default_plan(module, unresolved_mark) else {
        return;
    };

    // UnAssignmentMerging may have expanded a simple
    // `module.exports = helper = value` into two adjacent assignments, written
    // innermost first (`helper = value; module.exports = value;`). Prove
    // against a normalized clone so a failed proof never mutates the input.
    let mut proof_module = module.clone();
    if !merge_candidate_split_assignments(&mut proof_module, &plan.binding, unresolved_mark)
        || !prove_coupled_commonjs_default_plan(&proof_module, &plan, unresolved_mark)
    {
        return;
    }

    let merged = merge_candidate_split_assignments(module, &plan.binding, unresolved_mark);
    debug_assert!(
        merged,
        "the proven candidate function must remain available"
    );

    module.body[plan.assignment_index] =
        make_live_default_export_item(plan.assignment_span, plan.binding.clone());
    module.visit_mut_with(&mut CoupledCommonJsDefaultRewriter {
        unresolved_mark,
        binding: plan.binding,
    });
}

struct CoupledCommonJsDefaultPlan {
    binding: Ident,
    function_index: usize,
    assignment_index: usize,
    assignment_span: Span,
}

fn find_coupled_commonjs_default_plan(
    module: &Module,
    unresolved_mark: Mark,
) -> Option<CoupledCommonJsDefaultPlan> {
    // Do not combine an authored/recovered ESM surface with this CommonJS
    // lifetime proof. Imports are harmless and still go through normal UnEsm
    // source coalescing afterwards.
    if module.body.iter().any(|item| {
        matches!(
            item,
            ModuleItem::ModuleDecl(decl) if !matches!(decl, ModuleDecl::Import(_))
        )
    }) {
        return None;
    }

    let assignments: Vec<_> = module
        .body
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            top_level_module_exports_ident_assignment(item, unresolved_mark)
                .map(|(span, binding)| (index, span, binding))
        })
        .collect();
    let [(assignment_index, assignment_span, binding)] = assignments.as_slice() else {
        return None;
    };

    let functions: Vec<_> = module
        .body
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let ModuleItem::Stmt(Stmt::Decl(Decl::Fn(function))) = item else {
                return None;
            };
            (binding_id(&function.ident) == binding_id(binding)).then_some(index)
        })
        .collect();
    let [function_index] = functions.as_slice() else {
        return None;
    };
    if function_index >= assignment_index {
        return None;
    }

    let self_refs: Vec<_> = module
        .body
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            is_module_exports_self_ref_item(item, unresolved_mark).then_some(index)
        })
        .collect();
    let [self_ref_index] = self_refs.as_slice() else {
        return None;
    };
    if self_ref_index <= assignment_index {
        return None;
    }

    // Calling or exposing the hoisted helper before the CommonJS assignment
    // could observe the initial `{}` value instead of the candidate binding.
    let binding_key = binding_id(binding);
    if module.body[..*assignment_index]
        .iter()
        .enumerate()
        .any(|(index, item)| {
            index != *function_index && count_binding_refs(item, &binding_key) != 0
        })
    {
        return None;
    }

    // Outside the exact top-level assignment, mirror, and candidate function,
    // no statement may observe the CommonJS module object. This excludes a
    // second deferred writer, an early read, or an alias hidden in another
    // closure without needing control-flow inference.
    if module.body.iter().enumerate().any(|(index, item)| {
        index != *function_index
            && index != *assignment_index
            && index != *self_ref_index
            && item_has_unresolved_binding(item, "module", unresolved_mark)
    }) {
        return None;
    }

    Some(CoupledCommonJsDefaultPlan {
        binding: binding.clone(),
        function_index: *function_index,
        assignment_index: *assignment_index,
        assignment_span: *assignment_span,
    })
}

fn top_level_module_exports_ident_assignment(
    item: &ModuleItem,
    unresolved_mark: Mark,
) -> Option<(Span, Ident)> {
    let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
        return None;
    };
    let Expr::Assign(assignment) = strip_parens(&statement.expr) else {
        return None;
    };
    if assignment.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(target)) = &assignment.left else {
        return None;
    };
    if !is_module_exports_member(target, unresolved_mark) {
        return None;
    }
    let Expr::Ident(binding) = strip_parens(&assignment.right) else {
        return None;
    };
    Some((statement.span, binding.clone()))
}

fn is_module_exports_self_ref_item(item: &ModuleItem, unresolved_mark: Mark) -> bool {
    let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
        return false;
    };
    let Expr::Assign(assignment) = strip_parens(&statement.expr) else {
        return false;
    };
    is_module_exports_self_ref_assignment(assignment, unresolved_mark)
}

fn is_module_exports_self_ref_assignment(assignment: &AssignExpr, unresolved_mark: Mark) -> bool {
    if assignment.op != AssignOp::Assign
        || !is_module_exports_expr(strip_parens(&assignment.right), unresolved_mark)
    {
        return false;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(target)) = &assignment.left else {
        return false;
    };
    is_module_exports_expr(target.obj.as_ref(), unresolved_mark)
        && is_ident_prop(&target.prop).is_some_and(|property| property.as_ref() == "default")
}

fn item_has_unresolved_binding(item: &ModuleItem, name: &str, unresolved_mark: Mark) -> bool {
    let mut collector = UnresolvedBindingIdCollector::new(name, unresolved_mark);
    item.visit_with(&mut collector);
    !collector.ids.is_empty()
}

fn merge_candidate_split_assignments(
    module: &mut Module,
    binding: &Ident,
    unresolved_mark: Mark,
) -> bool {
    let binding_key = binding_id(binding);
    let mut found = false;
    for item in &mut module.body {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Fn(function))) = item else {
            continue;
        };
        if binding_id(&function.ident) != binding_key {
            continue;
        }
        let Some(body) = &mut function.function.body else {
            return false;
        };
        let mut merger = CoupledSplitAssignmentMerger {
            unresolved_mark,
            binding: &binding_key,
        };
        merger.visit_mut_stmts(&mut body.stmts);
        found = true;
    }
    found
}

struct CoupledSplitAssignmentMerger<'a> {
    unresolved_mark: Mark,
    binding: &'a BindingId,
}

impl VisitMut for CoupledSplitAssignmentMerger<'_> {
    fn visit_mut_function(&mut self, _: &mut Function) {}

    fn visit_mut_arrow_expr(&mut self, _: &mut ArrowExpr) {}

    fn visit_mut_stmts(&mut self, statements: &mut Vec<Stmt>) {
        statements.visit_mut_children_with(self);

        let mut index = 0usize;
        while index + 1 < statements.len() {
            let Some(merged) = merge_split_coupled_assignment_pair(
                &statements[index],
                &statements[index + 1],
                self.binding,
                self.unresolved_mark,
            ) else {
                index += 1;
                continue;
            };
            let span = match &statements[index] {
                Stmt::Expr(statement) => statement.span,
                _ => unreachable!("the pair matcher accepts only expression statements"),
            };
            statements[index] = Stmt::Expr(ExprStmt {
                span,
                expr: Box::new(Expr::Assign(merged)),
            });
            statements.remove(index + 1);
        }
    }
}

fn merge_split_coupled_assignment_pair(
    first: &Stmt,
    second: &Stmt,
    binding: &BindingId,
    unresolved_mark: Mark,
) -> Option<AssignExpr> {
    // The split keeps the chained write order: the inner binding write comes
    // first, the outer `module.exports` write second.
    let Stmt::Expr(first_statement) = first else {
        return None;
    };
    let Expr::Assign(binding_assignment) = strip_parens(&first_statement.expr) else {
        return None;
    };

    let Stmt::Expr(second_statement) = second else {
        return None;
    };
    let Expr::Assign(module_assignment) = strip_parens(&second_statement.expr) else {
        return None;
    };
    if module_assignment.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(target)) = &module_assignment.left else {
        return None;
    };
    if !is_module_exports_member(target, unresolved_mark) {
        return None;
    }
    if binding_assignment.op != AssignOp::Assign
        || !assign_target_matches_binding(&binding_assignment.left, binding)
        || !same_split_coupled_value(&module_assignment.right, &binding_assignment.right)
    {
        return None;
    }

    let mut merged = module_assignment.clone();
    merged.right = Box::new(Expr::Assign(binding_assignment.clone()));
    Some(merged)
}

fn same_split_coupled_value(left: &Expr, right: &Expr) -> bool {
    matches!(
        (strip_parens(left), strip_parens(right)),
        (Expr::Ident(left), Expr::Ident(right))
            if binding_id(left) == binding_id(right)
    )
}

fn assign_target_matches_binding(target: &AssignTarget, binding: &BindingId) -> bool {
    matches!(
        target,
        AssignTarget::Simple(SimpleAssignTarget::Ident(candidate))
            if binding_id(&candidate.id) == *binding
    )
}

fn prove_coupled_commonjs_default_plan(
    module: &Module,
    plan: &CoupledCommonJsDefaultPlan,
    unresolved_mark: Mark,
) -> bool {
    let mut direct_eval = DirectEvalPresence::default();
    module.visit_with(&mut direct_eval);
    if direct_eval.found {
        return false;
    }

    let mut unresolved_exports = UnresolvedBindingIdCollector::new("exports", unresolved_mark);
    module.visit_with(&mut unresolved_exports);
    if !unresolved_exports.ids.is_empty() {
        return false;
    }

    let mut receiver_sensitive = ReceiverSensitiveModuleExportsCall {
        unresolved_mark,
        found: false,
    };
    module.visit_with(&mut receiver_sensitive);
    if receiver_sensitive.found {
        return false;
    }

    let Some(function) = module.body.get(plan.function_index).and_then(|item| {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Fn(function))) = item else {
            return None;
        };
        (binding_id(&function.ident) == binding_id(&plan.binding)).then_some(function)
    }) else {
        return false;
    };
    let Some(body) = &function.function.body else {
        return false;
    };
    let binding_key = binding_id(&plan.binding);
    let mut writes = CoupledCommonJsWriteProof {
        unresolved_mark,
        binding: &binding_key,
        recognized_module_writes: 0,
        recognized_binding_writes: 0,
        saw_nested_self_ref: false,
        valid: true,
    };
    body.stmts.visit_with(&mut writes);
    if !writes.valid
        || !writes.saw_nested_self_ref
        || writes.recognized_module_writes == 0
        || writes.recognized_module_writes != writes.recognized_binding_writes
    {
        return false;
    }

    let uses = BindingUseIndex::collect(module);
    let binding_writes = uses
        .use_sites(&binding_key)
        .iter()
        .filter(|site| matches!(site.kind, UseKind::Write | UseKind::ReadWrite))
        .count();
    if binding_writes != writes.recognized_binding_writes {
        return false;
    }

    let mut unresolved_module = UnresolvedBindingIdCollector::new("module", unresolved_mark);
    module.visit_with(&mut unresolved_module);
    let mut whole_value_writes = 0usize;
    for module_binding in &unresolved_module.ids {
        for site in uses.use_sites(module_binding) {
            match &site.kind {
                UseKind::StaticMemberRead(property) if property.as_ref() == "exports" => {}
                UseKind::StaticMemberWrite(property) if property.as_ref() == "exports" => {
                    whole_value_writes += 1;
                }
                _ => return false,
            }
        }
    }

    // One whole-value write is the direct top-level `module.exports = helper`;
    // every remaining write must be paired inside the helper body.
    whole_value_writes == writes.recognized_module_writes + 1
}

struct CoupledCommonJsWriteProof<'a> {
    unresolved_mark: Mark,
    binding: &'a BindingId,
    recognized_module_writes: usize,
    recognized_binding_writes: usize,
    saw_nested_self_ref: bool,
    valid: bool,
}

impl Visit for CoupledCommonJsWriteProof<'_> {
    fn visit_opt_chain_expr(&mut self, chain: &swc_core::ecma::ast::OptChainExpr) {
        if !self.valid {
            return;
        }
        // The rewriter substitutes only plain `module.exports` members; an
        // optional-chained access would survive as an orphaned free `module`.
        if let OptChainBase::Member(member) = chain.base.as_ref() {
            if let Expr::Ident(object) = strip_parens(&member.obj) {
                if is_unresolved_ident(object, "module", self.unresolved_mark) {
                    self.valid = false;
                    return;
                }
            }
        }
        chain.visit_children_with(self);
    }

    fn visit_assign_expr(&mut self, assignment: &AssignExpr) {
        if !self.valid {
            return;
        }
        if is_module_exports_self_ref_assignment(assignment, self.unresolved_mark) {
            self.saw_nested_self_ref = true;
            assignment.visit_children_with(self);
            return;
        }

        if matches!(
            &assignment.left,
            AssignTarget::Simple(SimpleAssignTarget::Member(target))
                if is_module_exports_member(target, self.unresolved_mark)
        ) {
            // A compound write (`*=`, `||=`, ...) reads or conditionally
            // skips the right side; deleting it is not a coupled rewrite.
            if assignment.op != AssignOp::Assign {
                self.valid = false;
                return;
            }
            let Expr::Assign(binding_assignment) = strip_parens(&assignment.right) else {
                self.valid = false;
                return;
            };
            if binding_assignment.op != AssignOp::Assign
                || !assign_target_matches_binding(&binding_assignment.left, self.binding)
            {
                self.valid = false;
                return;
            }
            self.recognized_module_writes += 1;
            self.recognized_binding_writes += 1;
            binding_assignment.right.visit_with(self);
            return;
        }

        if assign_target_matches_binding(&assignment.left, self.binding) {
            self.valid = false;
            return;
        }
        assignment.visit_children_with(self);
    }

    fn visit_function(&mut self, _: &Function) {}

    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
}

struct ReceiverSensitiveModuleExportsCall {
    unresolved_mark: Mark,
    found: bool,
}

impl Visit for ReceiverSensitiveModuleExportsCall {
    fn visit_call_expr(&mut self, call: &CallExpr) {
        if matches!(
            &call.callee,
            Callee::Expr(callee)
                if is_module_exports_expr(strip_parens(callee), self.unresolved_mark)
        ) {
            self.found = true;
            return;
        }
        call.visit_children_with(self);
    }

    fn visit_opt_call(&mut self, call: &OptCall) {
        if is_module_exports_expr(strip_parens(&call.callee), self.unresolved_mark) {
            self.found = true;
            return;
        }
        call.visit_children_with(self);
    }

    fn visit_tagged_tpl(&mut self, tagged: &TaggedTpl) {
        if is_module_exports_expr(strip_parens(&tagged.tag), self.unresolved_mark) {
            self.found = true;
            return;
        }
        tagged.visit_children_with(self);
    }
}

fn make_live_default_export_item(span: Span, mut binding: Ident) -> ModuleItem {
    binding.span = DUMMY_SP;
    ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(NamedExport {
        span,
        specifiers: vec![ExportSpecifier::Named(ExportNamedSpecifier {
            span: DUMMY_SP,
            orig: ModuleExportName::Ident(binding),
            exported: Some(ModuleExportName::Ident(
                IdentName::new("default".into(), DUMMY_SP).into(),
            )),
            is_type_only: false,
        })],
        src: None,
        type_only: false,
        with: None,
    }))
}

struct CoupledCommonJsDefaultRewriter {
    unresolved_mark: Mark,
    binding: Ident,
}

impl VisitMut for CoupledCommonJsDefaultRewriter {
    fn visit_mut_expr(&mut self, expression: &mut Expr) {
        if let Expr::Assign(assignment) = expression {
            let is_whole_value_write = assignment.op == AssignOp::Assign
                && matches!(
                    &assignment.left,
                    AssignTarget::Simple(SimpleAssignTarget::Member(target))
                        if is_module_exports_member(target, self.unresolved_mark)
                );
            if is_whole_value_write {
                let Expr::Assign(binding_assignment) = strip_parens(&assignment.right) else {
                    debug_assert!(false, "the proof accepted an uncoupled CommonJS write");
                    return;
                };
                debug_assert!(assign_target_matches_binding(
                    &binding_assignment.left,
                    &binding_id(&self.binding),
                ));
                *expression = Expr::Assign(binding_assignment.clone());
                expression.visit_mut_children_with(self);
                return;
            }
        }

        expression.visit_mut_children_with(self);
        if is_module_exports_expr(expression, self.unresolved_mark) {
            let span = match expression {
                Expr::Member(member) => member.span,
                _ => DUMMY_SP,
            };
            let mut binding = self.binding.clone();
            binding.span = span;
            *expression = Expr::Ident(binding);
        }
    }
}

fn collect_stable_default_assignment_span(
    module: &Module,
    unresolved_mark: Mark,
    uses: &BindingUseIndex,
) -> Option<Span> {
    let mut direct = Vec::new();
    for item in &module.body {
        let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
            continue;
        };
        let Expr::Assign(assignment) = strip_parens(&statement.expr) else {
            continue;
        };
        if assignment.op != AssignOp::Assign {
            continue;
        }
        let AssignTarget::Simple(SimpleAssignTarget::Member(target)) = &assignment.left else {
            continue;
        };
        if !is_module_exports_member(target, unresolved_mark) {
            continue;
        }
        let Expr::Ident(module_ident) = target.obj.as_ref() else {
            continue;
        };
        let Expr::Ident(value) = strip_parens(&assignment.right) else {
            continue;
        };
        direct.push((
            statement.span,
            (module_ident.sym.clone(), module_ident.ctxt),
            (value.sym.clone(), value.ctxt),
        ));
    }
    let [(span, module_binding, value_binding)] = direct.as_slice() else {
        return None;
    };

    // Every access to `module` must be either the `exports` property itself or
    // a harmless existence probe, and exactly one access may replace that
    // property. This catches conditional/deferred second assignments, direct
    // rebinding, delete/update, and reflective uses without flow analysis.
    let mut whole_value_writes = 0usize;
    for site in uses.use_sites(module_binding) {
        match &site.kind {
            UseKind::StaticMemberRead(property) if property.as_ref() == "exports" => {}
            UseKind::StaticMemberWrite(property) if property.as_ref() == "exports" => {
                whole_value_writes += 1;
            }
            UseKind::TypeofOperand => {}
            _ => return None,
        }
    }
    if whole_value_writes != 1
        || !uses.has_declaration(value_binding)
        || uses.has_direct_write(value_binding)
    {
        return None;
    }

    Some(*span)
}

/// A named ESM export alone does not preserve a property on the default
/// object. Keep that write as the export initializer, so aliases still observe
/// it and its RHS/setter run once at the original position. The caller only
/// enables this after the existing whole-module stable-default proof succeeds;
/// writes to the initial `exports` object are a different lifetime.
fn preserve_default_property_write(
    item: &ModuleItem,
    binding: &Ident,
    unresolved_mark: Mark,
) -> Option<Box<Expr>> {
    let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
        return None;
    };
    let Expr::Assign(assignment) = strip_parens(&statement.expr) else {
        return None;
    };
    if assignment.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assignment.left else {
        return None;
    };
    if !is_module_exports_expr(strip_parens(&member.obj), unresolved_mark) {
        return None;
    }
    let mut assignment = assignment.clone();
    let mut member = member.clone();
    member.obj = Box::new(Expr::Ident(binding.clone()));
    assignment.left = AssignTarget::Simple(SimpleAssignTarget::Member(member));
    Some(Box::new(Expr::Assign(assignment)))
}

struct UnresolvedBindingIdCollector<'a> {
    name: &'a str,
    unresolved_mark: Mark,
    ids: HashSet<Id>,
}

impl<'a> UnresolvedBindingIdCollector<'a> {
    fn new(name: &'a str, unresolved_mark: Mark) -> Self {
        Self {
            name,
            unresolved_mark,
            ids: HashSet::default(),
        }
    }
}

impl Visit for UnresolvedBindingIdCollector<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        if is_unresolved_ident(ident, self.name, self.unresolved_mark) {
            self.ids.insert((ident.sym.clone(), ident.ctxt));
        }
    }
}

/// Replace only reads of `module.exports` whose CommonJS object identity has
/// already been proven. Function declarations are skipped because hoisting
/// allows a later declaration body to run before an earlier-looking export
/// assignment. Named `exports.x` reads are owned by the export-storage
/// rewrite (`export_storage.rs`), which rewrites them in every position.
fn recover_stable_commonjs_reads(
    body: &mut [ModuleItem],
    unresolved_mark: Mark,
    evidence: &CommonJsReadRecoveryEvidence,
) {
    if evidence.stable_default_assignment_span.is_none() {
        return;
    }

    let mut default_binding = None;

    for item in body {
        item.visit_mut_with(&mut CommonJsReadRewriter {
            unresolved_mark,
            default_binding: default_binding.as_ref(),
        });

        if evidence
            .stable_default_assignment_span
            .is_some_and(|span| default_export_ident_at_span(item, span).is_some())
        {
            default_binding = evidence
                .stable_default_assignment_span
                .and_then(|span| default_export_ident_at_span(item, span))
                .cloned();
        }
    }
}

fn default_export_ident_at_span(item: &ModuleItem, span: Span) -> Option<&Ident> {
    let ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export)) = item else {
        return None;
    };
    if export.span != span {
        return None;
    }
    let Expr::Ident(binding) = strip_parens(&export.expr) else {
        return None;
    };
    Some(binding)
}

struct CommonJsReadRewriter<'a> {
    unresolved_mark: Mark,
    default_binding: Option<&'a Ident>,
}

impl VisitMut for CommonJsReadRewriter<'_> {
    fn visit_mut_fn_decl(&mut self, _: &mut swc_core::ecma::ast::FnDecl) {}

    fn visit_mut_callee(&mut self, callee: &mut Callee) {
        match callee {
            Callee::Expr(expression) => self.visit_mut_call_target(expression),
            _ => callee.visit_mut_children_with(self),
        }
    }

    fn visit_mut_opt_call(&mut self, call: &mut OptCall) {
        self.visit_mut_call_target(&mut call.callee);
        call.args.visit_mut_with(self);
        call.type_args.visit_mut_with(self);
    }

    fn visit_mut_tagged_tpl(&mut self, tagged: &mut TaggedTpl) {
        self.visit_mut_call_target(&mut tagged.tag);
        tagged.tpl.visit_mut_with(self);
        tagged.type_params.visit_mut_with(self);
    }

    fn visit_mut_expr(&mut self, expression: &mut Expr) {
        if is_module_exports_expr(expression, self.unresolved_mark) {
            if let Some(binding) = self.default_binding {
                let mut binding = binding.clone();
                if let Expr::Member(member) = expression {
                    binding.span = member.span;
                }
                *expression = Expr::Ident(binding);
                return;
            }
        }

        expression.visit_mut_children_with(self);
    }
}

impl CommonJsReadRewriter<'_> {
    fn visit_mut_call_target(&mut self, target: &mut Expr) {
        if is_module_exports_expr(strip_parens(target), self.unresolved_mark) {
            // `module.exports()` supplies `module` as the receiver. The
            // default-binding proof establishes value identity, not receiver
            // insensitivity, so direct calls stay visible and fail closed.
            return;
        }
        target.visit_mut_with(self);
    }
}

/// Merge adjacent `var/let/const X = expr;` + `export { X };` into `export var/let/const X = expr;`.
/// Preserves the original declaration kind.
/// This pattern arises when `split_compound_exports` splits `var X = exports.X = expr`.
fn merge_decl_and_named_export(body: &mut Vec<ModuleItem>) {
    let mut i = 0;
    while i + 1 < body.len() {
        // Check if body[i] is a single-binding var decl and body[i+1] is `export { name }`
        let merged = 'merge: {
            let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var_decl))) = &body[i] else {
                break 'merge false;
            };
            if var_decl.decls.len() != 1 {
                break 'merge false;
            }
            let Pat::Ident(binding) = &var_decl.decls[0].name else {
                break 'merge false;
            };
            if var_decl.decls[0].init.is_none() {
                break 'merge false;
            }
            let ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(named)) = &body[i + 1] else {
                break 'merge false;
            };
            if named.src.is_some() || named.specifiers.len() != 1 {
                break 'merge false;
            }
            let ExportSpecifier::Named(spec) = &named.specifiers[0] else {
                break 'merge false;
            };
            if spec.exported.is_some() {
                break 'merge false;
            }
            let ModuleExportName::Ident(export_id) = &spec.orig else {
                break 'merge false;
            };
            if export_id.sym != binding.id.sym || export_id.ctxt != binding.id.ctxt {
                break 'merge false;
            }
            true
        };

        if merged {
            let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var_decl))) = body.remove(i) else {
                unreachable!();
            };
            let orig_span = var_decl.span;
            let kind = var_decl.kind;
            let decl = var_decl.decls.into_iter().next().unwrap();
            body[i] = ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
                span: orig_span,
                decl: Decl::Var(Box::new(VarDecl {
                    span: orig_span,
                    ctxt: Default::default(),
                    kind,
                    declare: false,
                    decls: vec![decl],
                })),
            }));
        }
        i += 1;
    }
}

fn inline_adjacent_default_export_aliases(body: &mut Vec<ModuleItem>) {
    let mut index = 0;
    while index + 1 < body.len() {
        let Some((alias, init)) = default_export_alias_decl(&body[index]) else {
            index += 1;
            continue;
        };
        let Some(export_ident) = default_export_ident(&body[index + 1]) else {
            index += 1;
            continue;
        };
        if !same_ident(&alias, export_ident) {
            index += 1;
            continue;
        }

        let alias_key = (alias.sym.clone(), alias.ctxt);
        if count_binding_refs_excluding_item(body, &alias_key, index) != 1 {
            index += 1;
            continue;
        }

        let ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export)) = &mut body[index + 1]
        else {
            index += 1;
            continue;
        };
        export.expr = init;
        body.remove(index);
    }
}

fn default_export_alias_decl(item: &ModuleItem) -> Option<(Ident, Box<Expr>)> {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let decl = &var.decls[0];
    let Pat::Ident(binding) = &decl.name else {
        return None;
    };
    let Some(init) = &decl.init else {
        return None;
    };
    if !matches!(init.as_ref(), Expr::Ident(_)) {
        return None;
    }
    Some((binding.id.clone(), init.clone()))
}

fn default_export_ident(item: &ModuleItem) -> Option<&Ident> {
    let ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export)) = item else {
        return None;
    };
    let Expr::Ident(id) = export.expr.as_ref() else {
        return None;
    };
    Some(id)
}

fn count_binding_refs_excluding_item(
    body: &[ModuleItem],
    key: &(Atom, SyntaxContext),
    skip_index: usize,
) -> usize {
    body.iter()
        .enumerate()
        .filter(|(index, _)| *index != skip_index)
        .map(|(_, item)| count_binding_refs(item, key))
        .sum()
}

fn get_or_insert<'a>(
    order: &mut Vec<String>,
    map: &'a mut HashMap<String, SourceEntry>,
    src: String,
) -> &'a mut SourceEntry {
    match map.entry(src.clone()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            order.push(src);
            entry.insert(SourceEntry::default())
        }
    }
}

/// SWC's modern async runtime exports `_`, not a default function. Preserve
/// this namespace identity across helper-context rebuilds after UnEsm. Only
/// read-only `_` uses can become an ESM namespace: mutation, escape or dynamic
/// lookup must retain the CommonJS module boundary and its mutable object.
fn prepare_swc_async_namespace_requires(module: &mut Module, unresolved_mark: Mark) -> bool {
    let candidates: Vec<_> = module
        .body
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let (local, source, _) = extract_single_require_binding(item, unresolved_mark)?;
            (source == "@swc/helpers/_/_async_to_generator").then_some((index, local, source))
        })
        .collect();
    if candidates.is_empty() {
        return true;
    }
    let uses = BindingUseIndex::collect(module);
    let mut eval = DirectEvalPresence::default();
    module.visit_with(&mut eval);
    if eval.found
        || super::eval_utils::module_has_with_stmt(module)
        || candidates.iter().any(|(_, local, _)| {
            !uses.has_single_declaration(&local.to_id())
                || !uses.has_only_static_member_reads(&local.to_id(), "_")
        })
    {
        return false;
    }
    for (index, local, source) in candidates {
        module.body[index] = ModuleItem::ModuleDecl(ModuleDecl::Import(ImportDecl {
            span: DUMMY_SP,
            specifiers: vec![ImportSpecifier::Namespace(ImportStarAsSpecifier {
                span: DUMMY_SP,
                local,
            })],
            src: Box::new(Str {
                span: DUMMY_SP,
                value: source.into(),
                raw: None,
            }),
            type_only: false,
            with: None,
            phase: Default::default(),
        }));
    }
    true
}

fn extract_single_require_binding(
    item: &ModuleItem,
    unresolved_mark: Mark,
) -> Option<(Ident, String, Span)> {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let declarator = &var.decls[0];
    let Pat::Ident(binding) = &declarator.name else {
        return None;
    };
    let Expr::Call(call) = strip_parens(declarator.init.as_deref()?) else {
        return None;
    };
    Some((
        binding.id.clone(),
        is_require_call(call, unresolved_mark)?,
        var.span,
    ))
}

/// Expose `require.d` calls inside an unused wrapper IIFE, and lower them.
fn rewrite_webpack_export_getters(module: &mut Module, unresolved_mark: Mark) {
    expose_unused_iife_webpack_export_getters(module, unresolved_mark);
    // The exposed IIFE body can hold `require.d` calls the first lowering
    // did not see.
    lower_webpack_export_definitions(module, unresolved_mark);
}

/// Rewrite ncc's CommonJS default-object adapter when the complete generated
/// export surface is a set of live getters, one of them `default`.
///
/// In that exact shape, `Object.assign(exports.default, exports)` copies each
/// enumerable getter's current value onto the default value, in the order the
/// getters were defined. Keep that copy (a self mirror when `default` is the
/// only getter) and the observable `__esModule` definition on the recovered
/// binding, while native ESM replaces the final `module.exports`
/// reassignment. The copy has to stay: an unpacked consumer that imported the
/// default and named exports of this module reads both through one binding
/// (`import o from`, then `o()` and `o.useStatus`).
///
/// This is deliberately not inferred from the eventual printed export. The
/// proof requires top-level generated getters that each return a local
/// binding under a distinct ordinary name, one final exact postamble, no
/// import or export declaration in the module the conversion started from and
/// no export declaration made since, and no other unresolved `exports` or `module` use
/// anywhere in the module. Data properties, re-export getters,
/// aliases, escapes, hidden mutations, and direct eval therefore fail closed.
fn rewrite_recovered_default_only_default_compat_block(module: &mut Module, unresolved_mark: Mark) {
    let compat_indices: Vec<usize> = module
        .body
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            extract_strict_default_compat_parts(item, unresolved_mark)
                .is_some()
                .then_some(index)
        })
        .collect();
    let [compat_index] = compat_indices.as_slice() else {
        return;
    };
    if *compat_index + 1 != module.body.len() {
        return;
    }

    // Authored ESM mixed with a CommonJS facade needs a different provenance
    // model. This recovery is only for a fully generated CommonJS surface:
    // the caller runs it only on a module that came to this conversion
    // without import or export declarations. The imports the pre-passes made
    // since then (an interop-wrapped require, `__toESM`) come from this
    // module's own requires and add no export; an export they made
    // (`export * from`) is part of the surface the copy reads, which the
    // getters below do not describe.
    if module.body.iter().any(|item| {
        matches!(item, ModuleItem::ModuleDecl(decl) if !matches!(decl, ModuleDecl::Import(_)))
    }) {
        return;
    }

    let getters: Vec<(usize, Atom, Ident)> = module
        .body
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            extract_exports_ident_getter(item, unresolved_mark)
                .map(|(name, binding)| (index, name, binding))
        })
        .collect();
    // Redefining a getter replaces it in place, and a non-configurable one
    // throws. `__proto__` would set the prototype of an object literal instead
    // of creating a property.
    let mut names = HashSet::default();
    if getters.iter().any(|(_, name, _)| {
        !names.insert(name.clone()) || is_prototype_mutating_member_name(name.as_ref())
    }) {
        return;
    }
    let default_bindings: Vec<Ident> = getters
        .iter()
        .filter(|(_, name, _)| name.as_ref() == "default")
        .map(|(_, _, binding)| binding.clone())
        .collect();
    let [default_binding] = default_bindings.as_slice() else {
        return;
    };

    let mut direct_eval = DirectEvalPresence::default();
    module.visit_with(&mut direct_eval);
    if direct_eval.found {
        return;
    }

    let getter_indices: HashSet<usize> = getters.iter().map(|(index, _, _)| *index).collect();
    for (index, item) in module.body.iter().enumerate() {
        if index == *compat_index || getter_indices.contains(&index) {
            continue;
        }

        let mut exports_ids = UnresolvedBindingIdCollector::new("exports", unresolved_mark);
        item.visit_with(&mut exports_ids);
        if !exports_ids.ids.is_empty() {
            return;
        }

        let mut module_ids = UnresolvedBindingIdCollector::new("module", unresolved_mark);
        item.visit_with(&mut module_ids);
        if !module_ids.ids.is_empty() {
            return;
        }
    }

    let copied: Vec<(Atom, Ident)> = getters
        .into_iter()
        .map(|(_, name, binding)| (name, binding))
        .collect();
    let Some(rewritten) = make_default_binding_compat_block(
        &module.body[*compat_index],
        default_binding,
        &copied,
        unresolved_mark,
    ) else {
        return;
    };
    module.body[*compat_index] = rewritten;
}

/// Remove ncc's CommonJS default-compatibility postamble when the complete
/// CommonJS surface proves that `exports.default` can never exist.
///
/// Absence of an emitted `export default` is not evidence by itself. The
/// proof below starts from the same binding-use index as CommonJS self-read
/// recovery and accepts only static, non-default `exports.name` accesses.
/// Computed access, whole-object escape/aliasing, an unconverted export-getter
/// helper, any meaningful `module` use, and direct eval all fail closed. Since
/// the index traverses every function body, a later hoisted function
/// declaration cannot hide a default write from the proof.
///
/// Static member access is only property-creation-free for ordinary names:
/// `exports.__proto__ = obj` makes `exports.default` resolvable through the
/// new prototype, and `exports.__defineGetter__(...)` can install a `default`
/// accessor while surfacing as a plain member read. Those prototype-mutating
/// names fail closed too.
fn remove_dead_named_only_default_compat_blocks(module: &mut Module, unresolved_mark: Mark) {
    let compat_indices: HashSet<usize> = module
        .body
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            is_exports_default_compat_postamble(item, unresolved_mark).then_some(index)
        })
        .collect();
    if compat_indices.is_empty() {
        return;
    }

    // A recovered default getter is already native ESM by this phase and no
    // longer appears as an `exports.default` use. Keep case 2 intact: its
    // CommonJS default-object compatibility needs a separate value model.
    if has_esm_default_export(module) {
        return;
    }

    let mut direct_eval = DirectEvalPresence::default();
    module.visit_with(&mut direct_eval);
    if direct_eval.found {
        return;
    }

    // SimplifySequence commonly synthesizes this `if` from an `&&` / comma
    // expression, so its span may be dummy. Exclude the exact top-level items
    // by identity instead of using source ranges as semantic evidence.
    let uses = BindingUseIndex::collect_module_items_excluding(&module.body, &compat_indices);
    let mut exports_ids = UnresolvedBindingIdCollector::new("exports", unresolved_mark);
    for (index, item) in module.body.iter().enumerate() {
        if !compat_indices.contains(&index) {
            item.visit_with(&mut exports_ids);
        }
    }
    let exports_are_named_only = exports_ids.ids.iter().all(|binding| {
        uses.use_sites(binding).iter().all(|site| {
            matches!(
                &site.kind,
                UseKind::StaticMemberRead(property) | UseKind::StaticMemberWrite(property)
                    if property.as_ref() != "default"
                        && !is_prototype_mutating_member_name(property.as_ref())
            )
        })
    });
    if !exports_are_named_only {
        return;
    }

    let mut module_ids = UnresolvedBindingIdCollector::new("module", unresolved_mark);
    for (index, item) in module.body.iter().enumerate() {
        if !compat_indices.contains(&index) {
            item.visit_with(&mut module_ids);
        }
    }
    let module_is_only_in_compat = module_ids
        .ids
        .iter()
        .all(|binding| uses.use_sites(binding).is_empty());
    if !module_is_only_in_compat {
        return;
    }

    let mut index = 0usize;
    module.body.retain(|_| {
        let keep = !compat_indices.contains(&index);
        index += 1;
        keep
    });
}

fn has_esm_default_export(module: &Module) -> bool {
    module.body.iter().any(|item| match item {
        ModuleItem::ModuleDecl(
            ModuleDecl::ExportDefaultDecl(_) | ModuleDecl::ExportDefaultExpr(_),
        ) => true,
        ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(export)) => {
            export.specifiers.iter().any(|specifier| match specifier {
                ExportSpecifier::Named(named) => {
                    named
                        .exported
                        .as_ref()
                        .unwrap_or(&named.orig)
                        .atom()
                        .as_ref()
                        == "default"
                }
                ExportSpecifier::Default(default) => default.exported.sym.as_ref() == "default",
                ExportSpecifier::Namespace(namespace) => {
                    namespace.name.atom().as_ref() == "default"
                }
            })
        }
        _ => false,
    })
}

fn expose_unused_iife_webpack_export_getters(module: &mut Module, unresolved_mark: Mark) {
    let candidate_index = module
        .body
        .iter()
        .take_while(|item| is_use_strict_module_item(item))
        .count();
    if candidate_index + 1 != module.body.len() {
        return;
    }
    let Some(expanded) = extract_unused_iife_webpack_export_getter_body(
        &module.body[candidate_index],
        unresolved_mark,
    ) else {
        return;
    };
    module.body.truncate(candidate_index);
    module.body.extend(expanded);
}

fn is_use_strict_module_item(item: &ModuleItem) -> bool {
    matches!(item, ModuleItem::Stmt(Stmt::Expr(statement))
        if matches!(strip_parens(&statement.expr), Expr::Lit(Lit::Str(value))
            if value.value.as_str() == Some("use strict")))
}

fn extract_unused_iife_webpack_export_getter_body(
    item: &ModuleItem,
    unresolved_mark: Mark,
) -> Option<Vec<ModuleItem>> {
    let ModuleItem::Stmt(Stmt::Expr(expr_stmt)) = item else {
        return None;
    };
    let Expr::Call(call) = expr_stmt.expr.as_ref() else {
        return None;
    };
    if call.args.iter().any(|arg| arg.spread.is_some()) {
        return None;
    }

    let Callee::Expr(callee_expr) = &call.callee else {
        return None;
    };
    let Expr::Arrow(arrow) = strip_parens(callee_expr.as_ref()) else {
        return None;
    };
    let ArrowFunctionBody::FunctionBody(block) = arrow.body.as_ref() else {
        return None;
    };
    if block_has_top_level_return(block) || block_contains_arguments_ident(block) {
        return None;
    }
    if !block_contains_direct_webpack_export_getter(block, unresolved_mark) {
        return None;
    }
    if arrow_params_used_in_block(arrow, block) {
        return None;
    }

    let outer_span = expr_stmt.span;
    let mut items = Vec::with_capacity(call.args.len() + block.stmts.len());
    items.extend(call.args.iter().map(|arg| {
        ModuleItem::Stmt(Stmt::Expr(ExprStmt {
            span: outer_span,
            expr: arg.expr.clone(),
        }))
    }));
    items.extend(block.stmts.iter().cloned().map(ModuleItem::Stmt));
    Some(items)
}

fn block_contains_direct_webpack_export_getter(
    block: &FunctionBody,
    unresolved_mark: Mark,
) -> bool {
    block.stmts.iter().any(|stmt| {
        extract_direct_webpack_export_getters(&ModuleItem::Stmt(stmt.clone()), unresolved_mark)
            .is_some()
    })
}

fn block_has_top_level_return(block: &FunctionBody) -> bool {
    block
        .stmts
        .iter()
        .any(|stmt| matches!(stmt, Stmt::Return(_)))
}

fn arrow_params_used_in_block(arrow: &ArrowExpr, block: &FunctionBody) -> bool {
    let params: Vec<Ident> = arrow
        .params
        .iter()
        .filter_map(|param| match param {
            Pat::Ident(binding) => Some(binding.id.clone()),
            _ => None,
        })
        .collect();
    if params.len() != arrow.params.len() {
        return true;
    }
    if params.is_empty() {
        return false;
    }

    let mut finder = IdentUseFinder {
        targets: &params,
        found: false,
    };
    block.visit_with(&mut finder);
    finder.found
}

struct IdentUseFinder<'a> {
    targets: &'a [Ident],
    found: bool,
}

impl Visit for IdentUseFinder<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        if self.targets.iter().any(|target| same_ident(ident, target)) {
            self.found = true;
        }
    }
}

fn block_contains_arguments_ident(block: &FunctionBody) -> bool {
    let mut finder = ArgumentsIdentFinder { found: false };
    block.visit_with(&mut finder);
    finder.found
}

struct ArgumentsIdentFinder {
    found: bool,
}

impl Visit for ArgumentsIdentFinder {
    fn visit_ident(&mut self, ident: &Ident) {
        if ident.sym == "arguments" {
            self.found = true;
        }
    }
}

/// Local bindings that a CommonJS export getter returns whole: webpack
/// `require.d` maps (direct or through an inlined getter loop) and
/// `Object.defineProperty(exports, name, { get })`. UnEsm exports each such
/// binding by name, so it must still be declared when UnEsm runs.
pub(crate) fn collect_cjs_export_getter_local_keys(
    module: &Module,
    unresolved_mark: Mark,
) -> HashSet<BindingId> {
    let mut keys = HashSet::default();
    for item in &module.body {
        let getters = extract_direct_webpack_export_getters(item, unresolved_mark)
            .or_else(|| extract_webpack_export_getter_iife(item, unresolved_mark));
        if let Some(getters) = getters {
            for (_, expr) in getters {
                if let Expr::Ident(ident) = strip_parens(&expr) {
                    keys.insert(binding_id(ident));
                }
            }
            continue;
        }
        let ModuleItem::Stmt(Stmt::Expr(expr_stmt)) = item else {
            continue;
        };
        let Expr::Call(call) = expr_stmt.expr.as_ref() else {
            continue;
        };
        if call.args.len() == 3
            && is_object_define_property_global_call(call, unresolved_mark)
            && is_cjs_export_object_expr(call.args[0].expr.as_ref(), unresolved_mark)
        {
            if let Some(ident) =
                extract_define_property_getter_ident(call.args[2].expr.as_ref(), unresolved_mark)
            {
                keys.insert(binding_id(&ident));
            }
        }
    }
    keys
}

fn extract_direct_webpack_export_getters(
    item: &ModuleItem,
    unresolved_mark: Mark,
) -> Option<Vec<(Atom, Box<Expr>)>> {
    let ModuleItem::Stmt(Stmt::Expr(expr_stmt)) = item else {
        return None;
    };
    let Expr::Call(call) = expr_stmt.expr.as_ref() else {
        return None;
    };
    webpack_export_getter_call(call, unresolved_mark)
}

/// The getters of one `require.d(exports, ...)` call, in either the map form
/// or the single-name form.
fn webpack_export_getter_call(
    call: &CallExpr,
    unresolved_mark: Mark,
) -> Option<Vec<(Atom, Box<Expr>)>> {
    let Callee::Expr(callee_expr) = &call.callee else {
        return None;
    };
    if !is_unresolved_member_expr(callee_expr.as_ref(), "require", "d", unresolved_mark) {
        return None;
    }
    if call.args.is_empty() {
        return None;
    }
    if !matches!(call.args[0].expr.as_ref(), Expr::Ident(id) if is_unresolved_ident(id, "exports", unresolved_mark))
    {
        return None;
    }

    if call.args.len() == 2 {
        let Expr::Object(getter_map) = call.args[1].expr.as_ref() else {
            return None;
        };
        let exports = extract_export_getter_map(getter_map)?;
        if exports.is_empty() {
            return None;
        }
        return Some(exports);
    }

    if call.args.len() == 3 {
        let Expr::Lit(Lit::Str(name)) = call.args[1].expr.as_ref() else {
            return None;
        };
        let export_name = name.value.as_str()?;
        if is_prototype_mutating_member_name(export_name) {
            return None;
        }
        let expr = extract_getter_expr_return_expr(call.args[2].expr.as_ref())?;
        return Some(vec![(export_name.into(), expr)]);
    }

    None
}

fn extract_webpack_export_getter_iife(
    item: &ModuleItem,
    unresolved_mark: Mark,
) -> Option<Vec<(Atom, Box<Expr>)>> {
    let ModuleItem::Stmt(Stmt::Expr(expr_stmt)) = item else {
        return None;
    };
    let Expr::Call(call) = expr_stmt.expr.as_ref() else {
        return None;
    };
    if call.args.len() != 2 {
        return None;
    }

    let Callee::Expr(callee_expr) = &call.callee else {
        return None;
    };
    let Expr::Arrow(arrow) = strip_parens(callee_expr.as_ref()) else {
        return None;
    };
    let (target_param, map_param) = extract_two_ident_params(arrow)?;
    if !is_webpack_export_getter_loop(arrow, &target_param, &map_param, unresolved_mark) {
        return None;
    }

    if !matches!(call.args[0].expr.as_ref(), Expr::Ident(id) if is_unresolved_ident(id, "exports", unresolved_mark))
    {
        return None;
    }
    let Expr::Object(getter_map) = call.args[1].expr.as_ref() else {
        return None;
    };

    let exports = extract_export_getter_map(getter_map)?;
    (!exports.is_empty()).then_some(exports)
}

fn extract_two_ident_params(arrow: &ArrowExpr) -> Option<(Ident, Ident)> {
    if arrow.params.len() != 2 {
        return None;
    }
    let Pat::Ident(target) = &arrow.params[0] else {
        return None;
    };
    let Pat::Ident(map) = &arrow.params[1] else {
        return None;
    };
    Some((target.id.clone(), map.id.clone()))
}

fn is_webpack_export_getter_loop(
    arrow: &ArrowExpr,
    target_param: &Ident,
    map_param: &Ident,
    unresolved_mark: Mark,
) -> bool {
    let ArrowFunctionBody::FunctionBody(block) = arrow.body.as_ref() else {
        return false;
    };
    if block.stmts.len() != 1 {
        return false;
    }
    let Stmt::ForIn(ForInStmt {
        left, right, body, ..
    }) = &block.stmts[0]
    else {
        return false;
    };
    if !matches!(right.as_ref(), Expr::Ident(id) if same_ident(id, map_param)) {
        return false;
    }
    let Some(loop_ident) = extract_for_in_ident(left) else {
        return false;
    };

    let Stmt::Block(body_block) = body.as_ref() else {
        return false;
    };
    if body_block.stmts.len() != 1 {
        return false;
    }
    let Stmt::Expr(ExprStmt { expr, .. }) = &body_block.stmts[0] else {
        return false;
    };
    let Expr::Call(call) = expr.as_ref() else {
        return false;
    };
    is_object_define_property_call(call, target_param, &loop_ident, map_param, unresolved_mark)
}

fn extract_for_in_ident(left: &ForHead) -> Option<Ident> {
    match left {
        ForHead::VarDecl(var) => {
            if var.decls.len() != 1 {
                return None;
            }
            let decl = &var.decls[0];
            if decl.init.is_some() {
                return None;
            }
            let Pat::Ident(binding) = &decl.name else {
                return None;
            };
            Some(binding.id.clone())
        }
        ForHead::Pat(pat) => {
            let Pat::Ident(binding) = pat.as_ref() else {
                return None;
            };
            Some(binding.id.clone())
        }
        _ => None,
    }
}

fn is_object_define_property_call(
    call: &CallExpr,
    target_param: &Ident,
    loop_ident: &Ident,
    map_param: &Ident,
    unresolved_mark: Mark,
) -> bool {
    let Callee::Expr(callee_expr) = &call.callee else {
        return false;
    };
    if !is_unresolved_member_expr(
        callee_expr.as_ref(),
        "Object",
        "defineProperty",
        unresolved_mark,
    ) || call.args.len() != 3
    {
        return false;
    }
    if !matches!(call.args[0].expr.as_ref(), Expr::Ident(id) if same_ident(id, target_param)) {
        return false;
    }
    if !matches!(call.args[1].expr.as_ref(), Expr::Ident(id) if same_ident(id, loop_ident)) {
        return false;
    }
    is_export_getter_descriptor(call.args[2].expr.as_ref(), map_param, loop_ident)
}

fn is_export_getter_descriptor(expr: &Expr, map_param: &Ident, loop_ident: &Ident) -> bool {
    let Expr::Object(object) = expr else {
        return false;
    };
    let mut has_enumerable_true = false;
    let mut has_getter_lookup = false;

    for prop in &object.props {
        let PropOrSpread::Prop(prop) = prop else {
            return false;
        };
        let Prop::KeyValue(entry) = prop.as_ref() else {
            return false;
        };
        match prop_name_as_atom(&entry.key).as_deref() {
            Some("enumerable") => {
                has_enumerable_true =
                    matches!(entry.value.as_ref(), Expr::Lit(Lit::Bool(b)) if b.value);
            }
            Some("get") => {
                has_getter_lookup = is_map_lookup(entry.value.as_ref(), map_param, loop_ident);
            }
            _ => return false,
        }
    }

    has_enumerable_true && has_getter_lookup
}

fn extract_export_getter_map(
    object: &swc_core::ecma::ast::ObjectLit,
) -> Option<Vec<(Atom, Box<Expr>)>> {
    let mut exports = Vec::with_capacity(object.props.len());
    for prop in &object.props {
        let PropOrSpread::Prop(prop) = prop else {
            return None;
        };
        let (name, expr) = match prop.as_ref() {
            Prop::Method(method) => {
                let name = export_map_key(&method.key)?;
                if !method.function.params.is_empty()
                    || method.function.is_async
                    || method.function.is_generator
                {
                    return None;
                }
                let expr = extract_single_return_expr(method.function.body.as_ref()?)?;
                (name, expr)
            }
            Prop::KeyValue(entry) => {
                let name = export_map_key(&entry.key)?;
                let expr = extract_getter_expr_return_expr(entry.value.as_ref())?;
                (name, expr)
            }
            _ => return None,
        };
        // Converting such a name would synthesize `exports.__proto__ = expr`,
        // a prototype write instead of the original own accessor. Keep the
        // whole helper call as a residual.
        if is_prototype_mutating_member_name(name.as_ref()) {
            return None;
        }
        exports.push((name, expr));
    }
    Some(exports)
}

fn extract_getter_expr_return_expr(expr: &Expr) -> Option<Box<Expr>> {
    match expr {
        Expr::Fn(fn_expr) => {
            if fn_expr.ident.is_some()
                || !fn_expr.function.params.is_empty()
                || fn_expr.function.is_async
                || fn_expr.function.is_generator
            {
                return None;
            }
            extract_single_return_expr(fn_expr.function.body.as_ref()?)
        }
        Expr::Arrow(arrow) => {
            if !arrow.params.is_empty() || arrow.is_async || arrow.is_generator {
                return None;
            }
            match arrow.body.as_ref() {
                ArrowFunctionBody::FunctionBody(block) => extract_single_return_expr(block),
                ArrowFunctionBody::Expr(expr) => Some(expr.clone()),
            }
        }
        _ => None,
    }
}

fn extract_single_return_expr(block: &FunctionBody) -> Option<Box<Expr>> {
    if block.stmts.len() != 1 {
        return None;
    }
    let Stmt::Return(ReturnStmt { arg: Some(arg), .. }) = &block.stmts[0] else {
        return None;
    };
    Some(arg.clone())
}

fn is_exports_default_compat_block(item: &ModuleItem, unresolved_mark: Mark) -> bool {
    let ModuleItem::Stmt(Stmt::If(if_stmt)) = item else {
        return false;
    };
    if if_stmt.alt.is_some() {
        return false;
    }
    if !is_exports_default_compat_test(if_stmt.test.as_ref(), unresolved_mark) {
        return false;
    }
    let Stmt::Block(block) = if_stmt.cons.as_ref() else {
        return false;
    };
    if block.stmts.len() != 3 {
        return false;
    }

    is_define_esmodule_on_exports_default(&block.stmts[0], unresolved_mark)
        && is_object_assign_exports_default_exports(&block.stmts[1], unresolved_mark)
        && is_module_exports_default_reassignment(&block.stmts[2], unresolved_mark)
}

/// A top-level `Object.defineProperty(exports, "name", { enumerable: true,
/// get() { return local; } })`, as its name and the local it returns.
fn extract_exports_ident_getter(item: &ModuleItem, unresolved_mark: Mark) -> Option<(Atom, Ident)> {
    let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
        return None;
    };
    let Expr::Call(call) = strip_parens(statement.expr.as_ref()) else {
        return None;
    };
    if !is_object_define_property_global_call(call, unresolved_mark)
        || call.args.len() != 3
        || call.args.iter().any(|arg| arg.spread.is_some())
    {
        return None;
    }
    if !matches!(strip_parens(call.args[0].expr.as_ref()), Expr::Ident(id)
        if is_unresolved_ident(id, "exports", unresolved_mark))
    {
        return None;
    }
    let name = literal_export_name_arg(call.args[1].expr.as_ref())?;
    let binding =
        extract_define_property_getter_ident(call.args[2].expr.as_ref(), unresolved_mark)?;
    Some((name, binding))
}

fn make_default_binding_compat_block(
    item: &ModuleItem,
    default_binding: &Ident,
    copied: &[(Atom, Ident)],
    unresolved_mark: Mark,
) -> Option<ModuleItem> {
    let (span, mut test, mut define_esmodule) =
        extract_strict_default_compat_parts(item, unresolved_mark)?;
    let mut replacer = ExportsDefaultToBinding {
        binding: default_binding.clone(),
        unresolved_mark,
    };
    test.visit_mut_with(&mut replacer);
    define_esmodule.visit_mut_with(&mut replacer);

    let copy = if let [(_, only)] = copied {
        // `default` is the only getter: the copy is a self mirror.
        Expr::Assign(AssignExpr {
            span,
            op: AssignOp::Assign,
            left: AssignTarget::Simple(SimpleAssignTarget::Member(MemberExpr {
                span,
                obj: Box::new(Expr::Ident(default_binding.clone())),
                prop: MemberProp::Ident(IdentName::new("default".into(), span)),
            })),
            right: Box::new(Expr::Ident(only.clone())),
        })
    } else {
        // An object literal orders its keys the same way as `exports`
        // (integer keys first, then creation order), and `Object.assign`
        // still writes each one with `[[Set]]` on the default value.
        let props = copied
            .iter()
            .map(|(name, binding)| {
                let key = if is_valid_js_ident(name.as_ref()) {
                    PropName::Ident(IdentName::new(name.clone(), span))
                } else {
                    PropName::Str(make_str(name.as_ref()))
                };
                PropOrSpread::Prop(Box::new(Prop::KeyValue(KeyValueProp {
                    key,
                    value: Box::new(Expr::Ident(binding.clone())),
                })))
            })
            .collect();
        Expr::Call(CallExpr {
            span,
            ctxt: Default::default(),
            callee: Callee::Expr(Box::new(Expr::Member(MemberExpr {
                span,
                obj: Box::new(Expr::Ident(make_unresolved_ident(
                    "Object".into(),
                    unresolved_mark,
                ))),
                prop: MemberProp::Ident(IdentName::new("assign".into(), span)),
            }))),
            args: vec![
                ExprOrSpread {
                    spread: None,
                    expr: Box::new(Expr::Ident(default_binding.clone())),
                },
                ExprOrSpread {
                    spread: None,
                    expr: Box::new(Expr::Object(ObjectLit { span, props })),
                },
            ],
            type_args: None,
        })
    };
    let self_mirror = Stmt::Expr(ExprStmt {
        span,
        expr: Box::new(copy),
    });

    Some(ModuleItem::Stmt(Stmt::If(IfStmt {
        span,
        test,
        cons: Box::new(Stmt::Block(BlockStmt {
            span,
            ctxt: Default::default(),
            stmts: vec![
                Stmt::Expr(ExprStmt {
                    span,
                    expr: define_esmodule,
                }),
                self_mirror,
            ],
        })),
        alt: None,
    })))
}

fn extract_strict_default_compat_parts(
    item: &ModuleItem,
    unresolved_mark: Mark,
) -> Option<(Span, Box<Expr>, Box<Expr>)> {
    let (span, test, define_esmodule, copy_exports, assign_default) = match item {
        ModuleItem::Stmt(Stmt::If(if_stmt)) => {
            if if_stmt.alt.is_some() {
                return None;
            }
            let Stmt::Block(block) = if_stmt.cons.as_ref() else {
                return None;
            };
            let [Stmt::Expr(define_esmodule), Stmt::Expr(copy_exports), Stmt::Expr(assign_default)] =
                block.stmts.as_slice()
            else {
                return None;
            };
            (
                if_stmt.span,
                if_stmt.test.clone(),
                define_esmodule.expr.clone(),
                copy_exports.expr.as_ref(),
                assign_default.expr.as_ref(),
            )
        }
        ModuleItem::Stmt(Stmt::Expr(statement)) => {
            let Expr::Bin(postamble) = strip_parens(statement.expr.as_ref()) else {
                return None;
            };
            if postamble.op != BinaryOp::LogicalAnd {
                return None;
            }
            let Expr::Seq(sequence) = strip_parens(postamble.right.as_ref()) else {
                return None;
            };
            let [define_esmodule, copy_exports, assign_default] = sequence.exprs.as_slice() else {
                return None;
            };
            (
                statement.span,
                postamble.left.clone(),
                define_esmodule.clone(),
                copy_exports.as_ref(),
                assign_default.as_ref(),
            )
        }
        _ => return None,
    };

    if !is_rewritable_exports_default_compat_test(test.as_ref(), unresolved_mark)
        || !is_strict_define_esmodule_on_exports_default_expr(
            define_esmodule.as_ref(),
            unresolved_mark,
        )
        || !is_strict_object_assign_exports_default_exports_expr(copy_exports, unresolved_mark)
        || !is_module_exports_default_reassignment_expr(assign_default, unresolved_mark)
    {
        return None;
    }
    Some((span, test, define_esmodule))
}

fn is_rewritable_exports_default_compat_test(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Bin(bin) = strip_parens(expr) else {
        return false;
    };
    bin.op == BinaryOp::LogicalAnd
        && is_rewritable_exports_default_type_guard(bin.left.as_ref(), unresolved_mark)
        && is_exports_default_esmodule_undefined(bin.right.as_ref(), unresolved_mark)
}

fn is_rewritable_exports_default_type_guard(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Bin(bin) = strip_parens(expr) else {
        return false;
    };
    if bin.op != BinaryOp::LogicalOr {
        return false;
    }
    let Expr::Bin(object_and_not_null) = strip_parens(bin.right.as_ref()) else {
        return false;
    };

    is_typeof_exports_default_eq(bin.left.as_ref(), "function", unresolved_mark)
        && object_and_not_null.op == BinaryOp::LogicalAnd
        && (is_typeof_exports_default_eq(
            object_and_not_null.left.as_ref(),
            "object",
            unresolved_mark,
        ) || is_exports_default_type_helper_eq_object(
            object_and_not_null.left.as_ref(),
            unresolved_mark,
        ))
        && is_exports_default_not_null(object_and_not_null.right.as_ref(), unresolved_mark)
}

/// The helper result does not need to be interpreted: the rewrite preserves
/// the call, its receiver, and its order, replacing only the generated live
/// getter read with the binding that getter returns. Unlike the named-only
/// dead-branch proof, this remains sound for an otherwise unknown one-argument
/// type helper.
fn is_exports_default_type_helper_eq_object(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Bin(bin) = strip_parens(expr) else {
        return false;
    };
    if bin.op != BinaryOp::EqEqEq
        || !matches!(strip_parens(bin.right.as_ref()), Expr::Lit(Lit::Str(value))
            if value.value.as_str() == Some("object"))
    {
        return false;
    }
    let Expr::Call(call) = strip_parens(bin.left.as_ref()) else {
        return false;
    };
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    let mut exports_ids = UnresolvedBindingIdCollector::new("exports", unresolved_mark);
    callee.visit_with(&mut exports_ids);
    let mut module_ids = UnresolvedBindingIdCollector::new("module", unresolved_mark);
    callee.visit_with(&mut module_ids);
    call.args.len() == 1
        && call.args[0].spread.is_none()
        && is_exports_default_expr(call.args[0].expr.as_ref(), unresolved_mark)
        && exports_ids.ids.is_empty()
        && module_ids.ids.is_empty()
}

fn is_strict_define_esmodule_on_exports_default_expr(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Call(call) = strip_parens(expr) else {
        return false;
    };
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    is_unresolved_member_expr(callee.as_ref(), "Object", "defineProperty", unresolved_mark)
        && call.args.len() == 3
        && call.args.iter().all(|arg| arg.spread.is_none())
        && is_exports_default_expr(call.args[0].expr.as_ref(), unresolved_mark)
        && is_esmodule_name_arg(call.args[1].expr.as_ref())
        && is_esmodule_descriptor(call.args[2].expr.as_ref())
}

fn is_strict_object_assign_exports_default_exports_expr(
    expr: &Expr,
    unresolved_mark: Mark,
) -> bool {
    let Expr::Call(call) = strip_parens(expr) else {
        return false;
    };
    call.args.iter().all(|arg| arg.spread.is_none())
        && is_object_assign_exports_default_exports_expr(expr, unresolved_mark)
}

struct ExportsDefaultToBinding {
    binding: Ident,
    unresolved_mark: Mark,
}

impl VisitMut for ExportsDefaultToBinding {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if is_exports_default_expr(expr, self.unresolved_mark) {
            *expr = Expr::Ident(self.binding.clone());
            return;
        }
        expr.visit_mut_children_with(self);
    }
}

fn is_exports_default_compat_postamble(item: &ModuleItem, unresolved_mark: Mark) -> bool {
    is_exports_default_compat_block(item, unresolved_mark)
        || is_exports_default_compat_logical_expression(item, unresolved_mark)
}

fn is_exports_default_compat_logical_expression(item: &ModuleItem, unresolved_mark: Mark) -> bool {
    let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
        return false;
    };
    let Expr::Bin(postamble) = strip_parens(statement.expr.as_ref()) else {
        return false;
    };
    postamble.op == BinaryOp::LogicalAnd
        && is_exports_default_compat_test(postamble.left.as_ref(), unresolved_mark)
        && is_exports_default_compat_sequence(postamble.right.as_ref(), unresolved_mark)
}

fn is_exports_default_compat_sequence(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Seq(sequence) = strip_parens(expr) else {
        return false;
    };
    let [define_esmodule, copy_exports, assign_default] = sequence.exprs.as_slice() else {
        return false;
    };
    is_define_esmodule_on_exports_default_expr(define_esmodule, unresolved_mark)
        && is_object_assign_exports_default_exports_expr(copy_exports, unresolved_mark)
        && is_module_exports_default_reassignment_expr(assign_default, unresolved_mark)
}

fn is_exports_default_compat_test(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Bin(bin) = strip_parens(expr) else {
        return false;
    };
    bin.op == BinaryOp::LogicalAnd
        && is_exports_default_type_guard(bin.left.as_ref(), unresolved_mark)
        && is_exports_default_esmodule_undefined(bin.right.as_ref(), unresolved_mark)
}

fn is_exports_default_type_guard(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Bin(bin) = strip_parens(expr) else {
        return false;
    };
    if bin.op != BinaryOp::LogicalOr {
        return false;
    }
    let Expr::Bin(object_and_not_null) = strip_parens(bin.right.as_ref()) else {
        return false;
    };

    is_typeof_exports_default_eq(bin.left.as_ref(), "function", unresolved_mark)
        && object_and_not_null.op == BinaryOp::LogicalAnd
        && is_typeof_exports_default_eq(
            object_and_not_null.left.as_ref(),
            "object",
            unresolved_mark,
        )
        && is_exports_default_not_null(object_and_not_null.right.as_ref(), unresolved_mark)
}

fn is_typeof_exports_default_eq(expr: &Expr, expected: &str, unresolved_mark: Mark) -> bool {
    let Expr::Bin(bin) = strip_parens(expr) else {
        return false;
    };
    if bin.op != BinaryOp::EqEqEq {
        return false;
    }
    matches!(strip_parens(bin.left.as_ref()), Expr::Unary(unary)
        if unary.op == UnaryOp::TypeOf && is_exports_default_expr(unary.arg.as_ref(), unresolved_mark))
        && matches!(strip_parens(bin.right.as_ref()), Expr::Lit(Lit::Str(s))
            if s.value.as_str() == Some(expected))
}

fn is_exports_default_not_null(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Bin(bin) = strip_parens(expr) else {
        return false;
    };
    bin.op == BinaryOp::NotEqEq
        && is_exports_default_expr(bin.left.as_ref(), unresolved_mark)
        && matches!(strip_parens(bin.right.as_ref()), Expr::Lit(Lit::Null(_)))
}

/// `exports.default.__esModule === undefined`, or the unminified
/// `typeof exports.default.__esModule === "undefined"`.
fn is_exports_default_esmodule_undefined(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Bin(bin) = strip_parens(expr) else {
        return false;
    };
    if bin.op != BinaryOp::EqEqEq {
        return false;
    }
    match strip_parens(bin.left.as_ref()) {
        Expr::Unary(unary) if unary.op == UnaryOp::TypeOf => {
            is_exports_default_esmodule_expr(unary.arg.as_ref(), unresolved_mark)
                && matches!(strip_parens(bin.right.as_ref()), Expr::Lit(Lit::Str(value))
                    if value.value.as_str() == Some("undefined"))
        }
        left => {
            is_exports_default_esmodule_expr(left, unresolved_mark)
                && matches!(strip_parens(bin.right.as_ref()), Expr::Ident(id)
                    if is_undefined_ident(id, unresolved_mark))
        }
    }
}

fn is_exports_default_esmodule_expr(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Member(member) = strip_parens(expr) else {
        return false;
    };
    matches!(&member.prop, MemberProp::Ident(prop) if prop.sym == "__esModule")
        && is_exports_default_expr(member.obj.as_ref(), unresolved_mark)
}

fn is_define_esmodule_on_exports_default(stmt: &Stmt, unresolved_mark: Mark) -> bool {
    let Stmt::Expr(statement) = stmt else {
        return false;
    };
    is_define_esmodule_on_exports_default_expr(statement.expr.as_ref(), unresolved_mark)
}

fn is_define_esmodule_on_exports_default_expr(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Call(call) = strip_parens(expr) else {
        return false;
    };
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    if !is_unresolved_member_expr(callee.as_ref(), "Object", "defineProperty", unresolved_mark)
        || call.args.len() != 3
    {
        return false;
    }
    if !is_exports_default_expr(call.args[0].expr.as_ref(), unresolved_mark) {
        return false;
    }
    if !matches!(call.args[1].expr.as_ref(), Expr::Lit(Lit::Str(s)) if s.value.as_str() == Some("__esModule"))
    {
        return false;
    }

    let Expr::Object(obj) = call.args[2].expr.as_ref() else {
        return false;
    };
    obj.props.iter().any(|prop| {
        let PropOrSpread::Prop(prop) = prop else {
            return false;
        };
        let Prop::KeyValue(entry) = prop.as_ref() else {
            return false;
        };
        prop_name_as_atom(&entry.key).as_deref() == Some("value")
            && matches!(entry.value.as_ref(), Expr::Lit(Lit::Bool(b)) if b.value)
    })
}

fn is_object_assign_exports_default_exports(stmt: &Stmt, unresolved_mark: Mark) -> bool {
    let Stmt::Expr(statement) = stmt else {
        return false;
    };
    is_object_assign_exports_default_exports_expr(statement.expr.as_ref(), unresolved_mark)
}

fn is_object_assign_exports_default_exports_expr(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Call(call) = strip_parens(expr) else {
        return false;
    };
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    is_unresolved_member_expr(callee.as_ref(), "Object", "assign", unresolved_mark)
        && call.args.len() == 2
        && is_exports_default_expr(call.args[0].expr.as_ref(), unresolved_mark)
        && matches!(call.args[1].expr.as_ref(), Expr::Ident(id) if is_unresolved_ident(id, "exports", unresolved_mark))
}

fn is_module_exports_default_reassignment(stmt: &Stmt, unresolved_mark: Mark) -> bool {
    let Stmt::Expr(statement) = stmt else {
        return false;
    };
    is_module_exports_default_reassignment_expr(statement.expr.as_ref(), unresolved_mark)
}

fn is_module_exports_default_reassignment_expr(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Assign(assign) = strip_parens(expr) else {
        return false;
    };
    if assign.op != AssignOp::Assign
        || !is_exports_default_expr(assign.right.as_ref(), unresolved_mark)
    {
        return false;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assign.left else {
        return false;
    };
    is_module_exports_member(member, unresolved_mark)
}

fn is_exports_default_expr(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Member(member) = strip_parens(expr) else {
        return false;
    };
    matches!(member.obj.as_ref(), Expr::Ident(id) if is_unresolved_ident(id, "exports", unresolved_mark))
        && matches!(&member.prop, MemberProp::Ident(prop) if prop.sym == "default")
}

fn is_module_exports_member(member: &MemberExpr, unresolved_mark: Mark) -> bool {
    matches!(member.obj.as_ref(), Expr::Ident(id) if is_unresolved_ident(id, "module", unresolved_mark))
        && matches!(&member.prop, MemberProp::Ident(prop) if prop.sym == "exports")
}

/// `object.property` on the free global `object`, the member read through
/// parentheses but its object not.
fn is_unresolved_member_expr(
    expr: &Expr,
    object: &str,
    property: &str,
    unresolved_mark: Mark,
) -> bool {
    global_member(
        strip_parens(expr),
        object,
        property,
        unresolved_mark,
        MemberForm::DOT,
    )
}

fn is_map_lookup(expr: &Expr, map_param: &Ident, loop_ident: &Ident) -> bool {
    let Expr::Member(member) = strip_parens(expr) else {
        return false;
    };
    if !matches!(member.obj.as_ref(), Expr::Ident(id) if same_ident(id, map_param)) {
        return false;
    }
    let MemberProp::Computed(computed) = &member.prop else {
        return false;
    };
    matches!(computed.expr.as_ref(), Expr::Ident(id) if same_ident(id, loop_ident))
}

/// The export name a key of a `require.d` map defines. Any string works: an
/// export specifier can quote it.
fn export_map_key(key: &PropName) -> Option<Atom> {
    match key {
        // `"0"`, which prints as `0`.
        PropName::Num(num)
            if num.value.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&num.value) =>
        {
            Some(num.value.to_string().into())
        }
        key => static_prop_str(key, ComputedPropKey::Reject).map(Atom::from),
    }
}

fn prop_name_as_atom(name: &PropName) -> Option<Atom> {
    match name {
        PropName::Ident(ident) => Some(ident.sym.clone()),
        PropName::Str(str) => {
            let value = str.value.as_str()?;
            if is_valid_js_ident(value) {
                Some(value.into())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn build_import_decls(src: &str, entry: &SourceEntry, out: &mut Vec<ModuleItem>) {
    // Case: bare-only import (no bindings at all)
    if entry.bare
        && entry.first_default.is_none()
        && entry.named.is_empty()
        && entry.extra_defaults.is_empty()
    {
        out.push(ModuleItem::ModuleDecl(ModuleDecl::Import(
            make_import_decl(src, vec![]),
        )));
        return;
    }

    // Primary import: first_default + all named
    let mut specifiers: Vec<ImportSpecifier> = Vec::new();
    if let Some(ref def) = entry.first_default {
        specifiers.push(ImportSpecifier::Default(ImportDefaultSpecifier {
            span: DUMMY_SP,
            local: def.clone(),
        }));
    }
    for (imported, local) in &entry.named {
        if *imported == local.sym {
            specifiers.push(ImportSpecifier::Named(ImportNamedSpecifier {
                span: DUMMY_SP,
                local: local.clone(),
                imported: None,
                is_type_only: false,
            }));
        } else {
            specifiers.push(ImportSpecifier::Named(ImportNamedSpecifier {
                span: DUMMY_SP,
                local: local.clone(),
                imported: Some(ModuleExportName::Ident(make_name_ident(imported.clone()))),
                is_type_only: false,
            }));
        }
    }

    if !specifiers.is_empty() {
        out.push(ModuleItem::ModuleDecl(ModuleDecl::Import(
            make_import_decl(src, specifiers),
        )));
    }

    // Extra defaults → separate import statements
    for extra in &entry.extra_defaults {
        out.push(ModuleItem::ModuleDecl(ModuleDecl::Import(
            make_import_decl(
                src,
                vec![ImportSpecifier::Default(ImportDefaultSpecifier {
                    span: DUMMY_SP,
                    local: extra.clone(),
                })],
            ),
        )));
    }
}

fn make_import_decl(src: &str, specifiers: Vec<ImportSpecifier>) -> ImportDecl {
    ImportDecl {
        span: DUMMY_SP,
        specifiers,
        src: Box::new(make_str(src)),
        type_only: false,
        with: None,
        phase: Default::default(),
    }
}

/// `exports.name = global` with a plain (non-getter) write of an unresolved
/// identifier.
fn exports_unresolved_ident(kind: &CjsExportKind, unresolved_mark: Mark) -> bool {
    matches!(
        kind,
        CjsExportKind::Named {
            expr,
            is_void: false,
            is_live: false,
            ..
        } if matches!(&**expr, Expr::Ident(id) if id.ctxt.outer() == unresolved_mark)
    )
}

fn build_export_items(
    span: Span,
    kind: CjsExportKind,
    snapshot_ident: bool,
    used_names: &mut HashSet<Atom>,
    unbindable_names: &HashSet<Atom>,
    declared_names: &HashSet<Atom>,
) -> Vec<ModuleItem> {
    match kind {
        CjsExportKind::EsModuleFlag => vec![],
        CjsExportKind::ModuleExportsDefault { expr } => vec![ModuleItem::ModuleDecl(
            ModuleDecl::ExportDefaultExpr(ExportDefaultExpr { span, expr }),
        )],
        CjsExportKind::NamedDefault { expr } => vec![ModuleItem::ModuleDecl(
            ModuleDecl::ExportDefaultExpr(ExportDefaultExpr { span, expr }),
        )],
        CjsExportKind::ReExport {
            name,
            imported,
            source,
            ..
        } => vec![ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(
            NamedExport {
                span,
                specifiers: vec![ExportSpecifier::Named(ExportNamedSpecifier {
                    span: DUMMY_SP,
                    exported: (imported != name).then(|| export_specifier_name(name)),
                    orig: export_specifier_name(imported),
                    is_type_only: false,
                })],
                src: Some(Box::new(make_str(&source))),
                type_only: false,
                with: None,
            },
        ))],
        CjsExportKind::DefaultMirror => vec![],
        CjsExportKind::Named {
            name,
            expr,
            is_void: false,
            ..
        } => {
            if let Expr::Ident(id) = *expr {
                if snapshot_ident {
                    return build_named_export_snapshot(
                        span,
                        name,
                        id,
                        used_names,
                        unbindable_names,
                        declared_names,
                    );
                }
                if id.sym == name {
                    // export { foo }
                    vec![ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(
                        NamedExport {
                            span,
                            specifiers: vec![ExportSpecifier::Named(ExportNamedSpecifier {
                                span: DUMMY_SP,
                                orig: ModuleExportName::Ident(id),
                                exported: None,
                                is_type_only: false,
                            })],
                            src: None,
                            type_only: false,
                            with: None,
                        },
                    ))]
                } else {
                    // export { id as name }
                    vec![ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(
                        NamedExport {
                            span,
                            specifiers: vec![ExportSpecifier::Named(ExportNamedSpecifier {
                                span: DUMMY_SP,
                                orig: ModuleExportName::Ident(id),
                                exported: Some(export_specifier_name(name)),
                                is_type_only: false,
                            })],
                            src: None,
                            type_only: false,
                            with: None,
                        },
                    ))]
                }
            } else if !is_valid_identifier_name(&name)
                || is_reserved_binding_name(&name)
                || unbindable_names.contains(&name)
            {
                let local = fresh_binding_ident(
                    fresh_prefixed_name(&identifier_base(&name), used_names),
                    DUMMY_SP,
                );
                vec![
                    ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
                        span,
                        ctxt: Default::default(),
                        kind: VarDeclKind::Var,
                        declare: false,
                        decls: vec![VarDeclarator {
                            span: DUMMY_SP,
                            name: Pat::Ident(BindingIdent {
                                id: local.clone(),
                                type_ann: None,
                            }),
                            init: Some(expr),
                            definite: false,
                        }],
                    })))),
                    ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(NamedExport {
                        span,
                        specifiers: vec![ExportSpecifier::Named(ExportNamedSpecifier {
                            span: DUMMY_SP,
                            orig: ModuleExportName::Ident(local),
                            exported: Some(export_specifier_name(name)),
                            is_type_only: false,
                        })],
                        src: None,
                        type_only: false,
                        with: None,
                    })),
                ]
            } else {
                // export const name = expr
                vec![ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
                    span,
                    decl: Decl::Var(Box::new(VarDecl {
                        span: DUMMY_SP,
                        ctxt: Default::default(),
                        kind: VarDeclKind::Const,
                        declare: false,
                        decls: vec![VarDeclarator {
                            span: DUMMY_SP,
                            name: Pat::Ident(BindingIdent {
                                id: fresh_binding_ident(name, DUMMY_SP),
                                type_ann: None,
                            }),
                            init: Some(expr),
                            definite: false,
                        }],
                    })),
                }))]
            }
        }
        CjsExportKind::Named { is_void: true, .. } => vec![], // should have been dropped
        CjsExportKind::SelfRef => vec![],
    }
}

fn build_named_export_snapshot(
    span: Span,
    name: Atom,
    value: Ident,
    used_names: &mut HashSet<Atom>,
    unbindable_names: &HashSet<Atom>,
    declared_names: &HashSet<Atom>,
) -> Vec<ModuleItem> {
    if is_valid_identifier_name(&name)
        && !is_reserved_binding_name(&name)
        && !unbindable_names.contains(&name)
        && !declared_names.contains(&name)
    {
        return vec![ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
            span,
            decl: Decl::Var(Box::new(VarDecl {
                span: DUMMY_SP,
                ctxt: Default::default(),
                kind: VarDeclKind::Const,
                declare: false,
                decls: vec![VarDeclarator {
                    span: DUMMY_SP,
                    name: Pat::Ident(BindingIdent {
                        id: fresh_binding_ident(name, DUMMY_SP),
                        type_ann: None,
                    }),
                    init: Some(Box::new(Expr::Ident(value))),
                    definite: false,
                }],
            })),
        }))];
    }

    let local = fresh_binding_ident(
        fresh_prefixed_name(&identifier_base(&name), used_names),
        DUMMY_SP,
    );
    vec![
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
            span,
            ctxt: Default::default(),
            kind: VarDeclKind::Var,
            declare: false,
            decls: vec![VarDeclarator {
                span: DUMMY_SP,
                name: Pat::Ident(BindingIdent {
                    id: local.clone(),
                    type_ann: None,
                }),
                init: Some(Box::new(Expr::Ident(value))),
                definite: false,
            }],
        })))),
        ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(NamedExport {
            span,
            specifiers: vec![ExportSpecifier::Named(ExportNamedSpecifier {
                span: DUMMY_SP,
                orig: ModuleExportName::Ident(local),
                exported: Some(export_specifier_name(name)),
                is_type_only: false,
            })],
            src: None,
            type_only: false,
            with: None,
        })),
    ]
}

fn build_dropped_export_side_effect_items(
    span: Span,
    kind: CjsExportKind,
    unresolved_mark: Mark,
    hoisted_bindings: &HashSet<BindingId>,
) -> Vec<ModuleItem> {
    let expr = match kind {
        CjsExportKind::ModuleExportsDefault { expr }
        | CjsExportKind::NamedDefault { expr }
        | CjsExportKind::Named {
            expr,
            is_void: false,
            ..
        } => expr,
        CjsExportKind::EsModuleFlag
        | CjsExportKind::ReExport { .. }
        | CjsExportKind::Named { is_void: true, .. }
        | CjsExportKind::DefaultMirror
        | CjsExportKind::SelfRef => return vec![],
    };
    if dropped_export_value_is_inert(&expr, unresolved_mark, hoisted_bindings) {
        return vec![];
    }

    vec![ModuleItem::Stmt(Stmt::Expr(ExprStmt { span, expr }))]
}

/// True when evaluating a dropped export's value can neither run code nor
/// throw, so the dropped assignment needs no leftover statement. Babel's
/// `exports.default = void 0` placeholder and the first of
/// `module.exports = f; module.exports.default = f;` take this path.
fn dropped_export_value_is_inert(
    expr: &Expr,
    unresolved_mark: Mark,
    hoisted_bindings: &HashSet<BindingId>,
) -> bool {
    match strip_parens(expr) {
        Expr::Lit(_) => true,
        Expr::Unary(UnaryExpr {
            op: UnaryOp::Void,
            arg,
            ..
        }) => matches!(strip_parens(arg), Expr::Lit(_)),
        // A lexical binding can throw before initialization and an
        // unresolved name can throw a ReferenceError. Function and `var`
        // bindings are hoisted, so reading them cannot throw.
        Expr::Ident(id) => {
            is_undefined_ident(id, unresolved_mark)
                || hoisted_bindings.contains(&(id.sym.clone(), id.ctxt))
        }
        _ => false,
    }
}

/// Top-level function and `var` bindings, whose reads cannot throw.
fn collect_hoisted_top_level_bindings(module: &Module) -> HashSet<BindingId> {
    let mut bindings = HashSet::default();
    for item in &module.body {
        let decl = match item {
            ModuleItem::Stmt(Stmt::Decl(decl)) => decl,
            ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => &export.decl,
            _ => continue,
        };
        match decl {
            Decl::Fn(function) => {
                bindings.insert((function.ident.sym.clone(), function.ident.ctxt));
            }
            Decl::Var(var) if var.kind == VarDeclKind::Var => {
                for declarator in &var.decls {
                    bindings.extend(find_pat_ids::<_, Id>(&declarator.name));
                }
            }
            _ => {}
        }
    }
    bindings
}

// ============================================================
// Pre-pass: hoist require() calls out of complex expressions
// ============================================================

/// Hoists `require()` calls embedded inside sequence expressions and other
/// compound expressions into standalone statements so the classification
/// phase can convert them to ES imports.
///
/// Handles these patterns:
///
/// 1. `export default (i = require("./a.js"), require("./b.js"), expr)`
///    → `const i = require("./a.js"); require("./b.js"); export default expr;`
///
/// 2. `const a = (i = require("./a.js")) && i.__esModule ? i : { default: i }`
///    → `const i = require("./a.js"); const a = i;`
///    (inline conditional interop)
///
/// When every use of `a` is a read through `a.default` and `i` is private to
/// the helper expression, the pre-pass instead emits
/// `const a = require("./a.js").default` and rewrites those reads to `a`.
fn has_hoistable_require(items: &[ModuleItem], unresolved_mark: Mark) -> bool {
    items.iter().any(|item| match item {
        ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export_default)) => {
            let expr = strip_parens(&export_default.expr);
            if let Expr::Seq(seq) = expr {
                if seq_has_require_call(&seq.exprs, unresolved_mark) {
                    return true;
                }
            }
            if let Expr::Call(outer_call) = expr {
                if let Callee::Expr(callee) = &outer_call.callee {
                    if let Expr::Call(inner_call) = strip_parens(callee) {
                        return is_require_call(inner_call, unresolved_mark).is_some();
                    }
                }
            }
            false
        }
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var_decl))) if var_decl.decls.len() == 1 => {
            var_decl.decls[0].init.as_ref().is_some_and(|init| {
                try_extract_inline_conditional_interop(init, unresolved_mark).is_some()
            }) || item_has_toplevel_require_named_member_arg(item, unresolved_mark)
        }
        _ => item_has_toplevel_require_named_member_arg(item, unresolved_mark),
    })
}

fn hoist_embedded_requires(module: &mut Module, unresolved_mark: Mark) {
    if !has_hoistable_require(&module.body, unresolved_mark) {
        return;
    }
    let default_only_interop_bindings =
        collect_default_only_inline_interop_bindings(module, unresolved_mark);
    if !default_only_interop_bindings.is_empty() {
        module.visit_mut_with(&mut DefaultInteropMemberRewriter {
            bindings: &default_only_interop_bindings,
        });
    }
    let mut new_body = Vec::with_capacity(module.body.len());
    let mut used_names = collect_all_declared_names(module);

    for item in std::mem::take(&mut module.body) {
        match &item {
            // Pattern 1: export default (seq_expr with require calls)
            ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export_default)) => {
                // Unwrap parens
                let expr = strip_parens(&export_default.expr);
                if let Expr::Seq(seq) = expr {
                    if seq_has_require_call(&seq.exprs, unresolved_mark) {
                        let (hoisted, final_expr) =
                            hoist_requires_from_seq(&seq.exprs, unresolved_mark, &mut used_names);
                        new_body.extend(hoisted);
                        new_body.push(ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(
                            ExportDefaultExpr {
                                span: export_default.span,
                                expr: final_expr,
                            },
                        )));
                        continue;
                    }
                }
                // Pattern: export default require("...")(args) — require then call
                // (Don't hoist plain `export default require("...")` — it's a valid
                // re-export that namespace_decomposition can see through.)
                if let Expr::Call(outer_call) = expr {
                    if let Callee::Expr(callee) = &outer_call.callee {
                        if let Expr::Call(inner_call) = strip_parens(callee) {
                            if is_require_call(inner_call, unresolved_mark).is_some() {
                                let local = fresh_binding_ident(
                                    fresh_prefixed_name(&Atom::from("default"), &mut used_names),
                                    DUMMY_SP,
                                );
                                new_body.push(make_require_var_item(
                                    local.clone(),
                                    Box::new(Expr::Call(inner_call.clone())),
                                ));
                                let new_call = CallExpr {
                                    callee: Expr::Ident(local).as_callee(),
                                    args: outer_call.args.clone(),
                                    span: outer_call.span,
                                    ctxt: outer_call.ctxt,
                                    type_args: outer_call.type_args.clone(),
                                };
                                new_body.push(ModuleItem::ModuleDecl(
                                    ModuleDecl::ExportDefaultExpr(ExportDefaultExpr {
                                        span: export_default.span,
                                        expr: Box::new(Expr::Call(new_call)),
                                    }),
                                ));
                                continue;
                            }
                        }
                    }
                }
                new_body.push(item);
            }

            // Pattern 2: const a = (i = require("./a.js")) && i.__esModule ? i : { default: i }
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(var_decl))) if var_decl.decls.len() == 1 => {
                let decl = &var_decl.decls[0];
                if let Some(init) = &decl.init {
                    if let Some((require_local, source_expr)) =
                        try_extract_inline_conditional_interop(init, unresolved_mark)
                    {
                        if let Pat::Ident(wrapper) = &decl.name {
                            if default_only_interop_bindings.contains(&binding_id(&wrapper.id)) {
                                let require_default = Box::new(Expr::Member(MemberExpr {
                                    span: DUMMY_SP,
                                    obj: source_expr,
                                    prop: MemberProp::Ident(IdentName::new(
                                        "default".into(),
                                        DUMMY_SP,
                                    )),
                                }));
                                new_body.push(make_require_var_item(
                                    wrapper.id.clone(),
                                    require_default,
                                ));
                                continue;
                            }
                        }
                        let (import_local, assign_after_require) =
                            import_local_for_assignment(require_local.clone(), &mut used_names);
                        new_body.push(make_require_var_item(import_local.clone(), source_expr));
                        if let Some(assign) = assign_after_require {
                            new_body.push(assign);
                        }
                        // Emit: const <binding> = <require_local>;
                        let new_decl = VarDeclarator {
                            init: Some(Box::new(Expr::Ident(require_local))),
                            ..decl.clone()
                        };
                        new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
                            decls: vec![new_decl],
                            ..*var_decl.clone()
                        })))));
                        continue;
                    }
                }
                new_body.push(item);
            }

            _ => new_body.push(item),
        }
    }

    module.body = new_body;
    hoist_toplevel_require_named_member_args(module, unresolved_mark);
}

/// Top-level immediately-evaluated Call whose direct argument is
/// `require("mod").Name` (not `.default`). Hoist to
/// `const Name = require("mod").Name` immediately before the statement so
/// the existing NamedProp classifier can emit `import { Name }`.
///
/// This pass is all-or-nothing: if any candidate fails the binding proof,
/// no argument is rewritten. Other UnEsm paths still run.
fn hoist_toplevel_require_named_member_args(module: &mut Module, unresolved_mark: Mark) {
    let candidates = collect_toplevel_require_named_member_args(&module.body, unresolved_mark);
    if candidates.is_empty() {
        return;
    }
    let Some(plan) = prove_toplevel_require_named_member_args(module, unresolved_mark, &candidates)
    else {
        return;
    };
    apply_toplevel_require_named_member_args(module, plan);
}

struct ToplevelRequireNamedMemberArg {
    item_index: usize,
    arg_index: usize,
    source: String,
    name: Atom,
}

struct ToplevelRequireNamedMemberInsert {
    local: Ident,
    init: Box<Expr>,
}

struct ToplevelRequireNamedMemberPlan {
    replacements: HashMap<usize, Vec<(usize, Ident)>>,
    inserts: HashMap<usize, Vec<ToplevelRequireNamedMemberInsert>>,
}

fn item_has_toplevel_require_named_member_arg(item: &ModuleItem, unresolved_mark: Mark) -> bool {
    let Some(call) = toplevel_item_call_expr(item) else {
        return false;
    };
    call.args.iter().any(|arg| {
        arg.spread.is_none()
            && match_require_named_member_expr(&arg.expr, unresolved_mark).is_some()
    })
}

fn collect_toplevel_require_named_member_args(
    items: &[ModuleItem],
    unresolved_mark: Mark,
) -> Vec<ToplevelRequireNamedMemberArg> {
    let mut candidates = Vec::new();
    for (item_index, item) in items.iter().enumerate() {
        let Some(call) = toplevel_item_call_expr(item) else {
            continue;
        };
        for (arg_index, arg) in call.args.iter().enumerate() {
            if arg.spread.is_some() {
                continue;
            }
            let Some((source, name)) = match_require_named_member_expr(&arg.expr, unresolved_mark)
            else {
                continue;
            };
            candidates.push(ToplevelRequireNamedMemberArg {
                item_index,
                arg_index,
                source,
                name,
            });
        }
    }
    candidates
}

fn has_toplevel_require_named_member_self_arg(
    items: &[ModuleItem],
    unresolved_mark: Mark,
    current_filename: Option<&str>,
) -> bool {
    let Some(current_filename) = current_filename else {
        return false;
    };
    let Some((normalized_filename, current_key)) = current_module_path_context(current_filename)
    else {
        return false;
    };

    collect_toplevel_require_named_member_args(items, unresolved_mark)
        .into_iter()
        .any(|candidate| {
            resolve_relative_specifier(&normalized_filename, &candidate.source).as_deref()
                == Some(&current_key)
        })
}

/// Direct argument of a top-level Call: `require("mod").Name` with a static
/// string specifier and a non-`default` ident (or computed ident string).
fn match_require_named_member_expr(expr: &Expr, unresolved_mark: Mark) -> Option<(String, Atom)> {
    let Expr::Member(member) = strip_parens(expr) else {
        return None;
    };
    match_require_named_member(member, unresolved_mark)
}

fn match_require_named_member(
    member: &MemberExpr,
    unresolved_mark: Mark,
) -> Option<(String, Atom)> {
    let Expr::Call(call) = strip_parens(member.obj.as_ref()) else {
        return None;
    };
    let source = is_require_call(call, unresolved_mark)?;
    let prop = is_ident_prop(&member.prop)?;
    if prop.as_ref() == "default" {
        return None;
    }
    Some((source, prop))
}

/// Collect direct mutations of `require(source).Name`. Replacing separate
/// member reads with one recovered import is unsafe when the CommonJS object
/// can be changed through the same static edge.
struct RequireNamedMemberMutationCollector {
    unresolved_mark: Mark,
    write_target_depth: usize,
    mutations: HashSet<(String, Atom)>,
}

impl RequireNamedMemberMutationCollector {
    fn collect(module: &Module, unresolved_mark: Mark) -> HashSet<(String, Atom)> {
        let mut collector = Self {
            unresolved_mark,
            write_target_depth: 0,
            mutations: HashSet::default(),
        };
        module.visit_with(&mut collector);
        collector.mutations
    }
}

impl Visit for RequireNamedMemberMutationCollector {
    fn visit_member_expr(&mut self, member: &MemberExpr) {
        if self.write_target_depth > 0 {
            if let Some(mutation) = match_require_named_member(member, self.unresolved_mark) {
                self.mutations.insert(mutation);
            }
        }
        member.visit_children_with(self);
    }

    fn visit_assign_expr(&mut self, assignment: &AssignExpr) {
        self.write_target_depth += 1;
        assignment.left.visit_with(self);
        self.write_target_depth -= 1;
        assignment.right.visit_with(self);
    }

    fn visit_update_expr(&mut self, update: &swc_core::ecma::ast::UpdateExpr) {
        self.write_target_depth += 1;
        update.arg.visit_with(self);
        self.write_target_depth -= 1;
    }

    fn visit_unary_expr(&mut self, unary: &swc_core::ecma::ast::UnaryExpr) {
        if unary.op == UnaryOp::Delete {
            self.write_target_depth += 1;
            unary.arg.visit_with(self);
            self.write_target_depth -= 1;
        } else {
            unary.visit_children_with(self);
        }
    }

    fn visit_for_in_stmt(&mut self, stmt: &ForInStmt) {
        self.write_target_depth += 1;
        stmt.left.visit_with(self);
        self.write_target_depth -= 1;
        stmt.right.visit_with(self);
        stmt.body.visit_with(self);
    }

    fn visit_for_of_stmt(&mut self, stmt: &swc_core::ecma::ast::ForOfStmt) {
        self.write_target_depth += 1;
        stmt.left.visit_with(self);
        self.write_target_depth -= 1;
        stmt.right.visit_with(self);
        stmt.body.visit_with(self);
    }
}

fn toplevel_item_call_expr(item: &ModuleItem) -> Option<&CallExpr> {
    let expr = match item {
        ModuleItem::Stmt(Stmt::Expr(stmt)) => stmt.expr.as_ref(),
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) if var.decls.len() == 1 => {
            var.decls[0].init.as_deref()?
        }
        _ => return None,
    };
    match strip_parens(expr) {
        Expr::Call(call) => Some(call),
        _ => None,
    }
}

fn toplevel_item_call_expr_mut(item: &mut ModuleItem) -> Option<&mut CallExpr> {
    match item {
        ModuleItem::Stmt(Stmt::Expr(stmt)) => call_expr_mut(stmt.expr.as_mut()),
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) if var.decls.len() == 1 => {
            call_expr_mut(var.decls[0].init.as_mut()?.as_mut())
        }
        _ => None,
    }
}

fn call_expr_mut(expr: &mut Expr) -> Option<&mut CallExpr> {
    match expr {
        Expr::Call(call) => Some(call),
        Expr::Paren(paren) => call_expr_mut(paren.expr.as_mut()),
        _ => None,
    }
}

fn existing_require_named_prop_item(
    item: &ModuleItem,
    source: &str,
    name: &Atom,
    unresolved_mark: Mark,
) -> Option<Ident> {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let decl = &var.decls[0];
    let Pat::Ident(binding) = &decl.name else {
        return None;
    };
    if binding.id.sym != *name {
        return None;
    }
    let init = decl.init.as_deref()?;
    match match_require_named_member_expr(init, unresolved_mark) {
        Some((ref existing_source, ref prop)) if existing_source == source && prop == name => {
            Some(binding.id.clone())
        }
        _ => None,
    }
}

/// Reuse a NamedProp local only when it is declared *before* the call, already
/// initialized, and never written. A later `var Name = require(src).Name` is
/// not a stable identity for an earlier argument; a mutated local is not the
/// original member read.
fn reusable_require_named_prop(
    items: &[ModuleItem],
    source: &str,
    name: &Atom,
    before_item_index: usize,
    unresolved_mark: Mark,
    uses: &BindingUseIndex,
) -> Option<Ident> {
    let mut reusable = None;
    for (index, item) in items.iter().enumerate() {
        if index >= before_item_index {
            break;
        }
        let Some(ident) = existing_require_named_prop_item(item, source, name, unresolved_mark)
        else {
            continue;
        };
        if uses.has_direct_write(&binding_id(&ident)) {
            return None;
        }
        reusable = Some(ident);
    }
    reusable
}

fn candidate_named_member_init(
    items: &[ModuleItem],
    candidate: &ToplevelRequireNamedMemberArg,
) -> Option<Box<Expr>> {
    let call = toplevel_item_call_expr(&items[candidate.item_index])?;
    let arg = call.args.get(candidate.arg_index)?;
    Some(Box::new(strip_parens(arg.expr.as_ref()).clone()))
}

fn prove_toplevel_require_named_member_args(
    module: &Module,
    unresolved_mark: Mark,
    candidates: &[ToplevelRequireNamedMemberArg],
) -> Option<ToplevelRequireNamedMemberPlan> {
    let mut eval_analyzer = DirectEvalAnalyzer::default();
    module.visit_with(&mut eval_analyzer);
    if eval_analyzer.unknown_direct_eval {
        return None;
    }

    let declared_names = collect_all_declared_names(module);
    let unresolved_reference_names = collect_unresolved_reference_names(module, unresolved_mark);
    let uses = BindingUseIndex::collect(module);
    let provider_member_mutations =
        RequireNamedMemberMutationCollector::collect(module, unresolved_mark);
    let mut claimed_source_by_local: HashMap<Atom, String> = HashMap::default();
    let mut claimed_local: HashMap<Atom, Ident> = HashMap::default();
    let mut plan = ToplevelRequireNamedMemberPlan {
        replacements: HashMap::default(),
        inserts: HashMap::default(),
    };

    for candidate in candidates {
        let name_str = candidate.name.as_ref();
        if !is_valid_identifier_name(name_str) || is_reserved_binding_name(name_str) {
            return None;
        }
        if provider_member_mutations.contains(&(candidate.source.clone(), candidate.name.clone())) {
            return None;
        }
        if eval_analyzer
            .known_direct_eval_sources
            .iter()
            .any(|source| js_source_mentions_binding(source, &candidate.name))
        {
            return None;
        }

        let local = if let Some(claimed_source) = claimed_source_by_local.get(&candidate.name) {
            if claimed_source != &candidate.source {
                return None;
            }
            claimed_local
                .get(&candidate.name)
                .cloned()
                .expect("claimed source must have a local ident")
        } else if let Some(existing) = reusable_require_named_prop(
            &module.body,
            &candidate.source,
            &candidate.name,
            candidate.item_index,
            unresolved_mark,
            &uses,
        ) {
            claimed_source_by_local.insert(candidate.name.clone(), candidate.source.clone());
            claimed_local.insert(candidate.name.clone(), existing.clone());
            existing
        } else if declared_names.contains(&candidate.name)
            || unresolved_reference_names.contains(&candidate.name)
        {
            return None;
        } else {
            let local = fresh_binding_ident(candidate.name.clone(), DUMMY_SP);
            claimed_source_by_local.insert(candidate.name.clone(), candidate.source.clone());
            claimed_local.insert(candidate.name.clone(), local.clone());
            let init = candidate_named_member_init(&module.body, candidate)?;
            plan.inserts.entry(candidate.item_index).or_default().push(
                ToplevelRequireNamedMemberInsert {
                    local: local.clone(),
                    init,
                },
            );
            local
        };

        plan.replacements
            .entry(candidate.item_index)
            .or_default()
            .push((candidate.arg_index, local));
    }

    Some(plan)
}

fn apply_toplevel_require_named_member_args(
    module: &mut Module,
    plan: ToplevelRequireNamedMemberPlan,
) {
    let mut new_body = Vec::with_capacity(module.body.len() + plan.inserts.len());
    for (index, mut item) in std::mem::take(&mut module.body).into_iter().enumerate() {
        if let Some(inserts) = plan.inserts.get(&index) {
            for insert in inserts {
                new_body.push(make_require_var_item(
                    insert.local.clone(),
                    insert.init.clone(),
                ));
            }
        }
        if let Some(replacements) = plan.replacements.get(&index) {
            if let Some(call) = toplevel_item_call_expr_mut(&mut item) {
                for (arg_index, ident) in replacements {
                    if let Some(arg) = call.args.get_mut(*arg_index) {
                        *arg.expr = Expr::Ident(ident.clone());
                    }
                }
            }
        }
        new_body.push(item);
    }
    module.body = new_body;
}

/// Top-level immediately-evaluated Call whose direct argument is
/// `require("mod").default`. Hoist to `const L = require("mod").default`
/// immediately before the statement so the existing DefaultProp classifier
/// can emit `import L from "mod"`.
///
/// Independent of the named-member pass: a failed default proof must not
/// roll back named recovery, and vice versa. This pass is all-or-nothing
/// for `.default` arguments only.
fn hoist_toplevel_require_default_member_args(module: &mut Module, unresolved_mark: Mark) {
    let candidates = collect_toplevel_require_default_member_args(&module.body, unresolved_mark);
    if candidates.is_empty() {
        return;
    }
    let Some(plan) =
        prove_toplevel_require_default_member_args(module, unresolved_mark, &candidates)
    else {
        return;
    };
    apply_toplevel_require_default_member_args(module, plan);
}

struct ToplevelRequireDefaultMemberArg {
    item_index: usize,
    arg_index: usize,
    source: String,
}

struct ToplevelRequireDefaultMemberInsert {
    local: Ident,
    init: Box<Expr>,
}

struct ToplevelRequireDefaultMemberPlan {
    replacements: HashMap<usize, Vec<(usize, Ident)>>,
    inserts: HashMap<usize, Vec<ToplevelRequireDefaultMemberInsert>>,
}

fn collect_toplevel_require_default_member_args(
    items: &[ModuleItem],
    unresolved_mark: Mark,
) -> Vec<ToplevelRequireDefaultMemberArg> {
    let mut candidates = Vec::new();
    for (item_index, item) in items.iter().enumerate() {
        let Some(call) = toplevel_item_call_expr(item) else {
            continue;
        };
        for (arg_index, arg) in call.args.iter().enumerate() {
            if arg.spread.is_some() {
                continue;
            }
            let Some(source) = match_require_default_member_expr(&arg.expr, unresolved_mark) else {
                continue;
            };
            candidates.push(ToplevelRequireDefaultMemberArg {
                item_index,
                arg_index,
                source,
            });
        }
    }
    candidates
}

fn has_toplevel_require_default_member_self_arg(
    items: &[ModuleItem],
    unresolved_mark: Mark,
    current_filename: Option<&str>,
) -> bool {
    let Some(current_filename) = current_filename else {
        return false;
    };
    let Some((normalized_filename, current_key)) = current_module_path_context(current_filename)
    else {
        return false;
    };

    collect_toplevel_require_default_member_args(items, unresolved_mark)
        .into_iter()
        .any(|candidate| {
            resolve_relative_specifier(&normalized_filename, &candidate.source).as_deref()
                == Some(&current_key)
        })
}

/// Direct argument of a top-level Call: `require("mod").default` with a
/// static string specifier (Ident or computed ident string). Does not share
/// `match_require_named_member`, which must keep skipping `.default`.
fn match_require_default_member_expr(expr: &Expr, unresolved_mark: Mark) -> Option<String> {
    let Expr::Member(member) = strip_parens(expr) else {
        return None;
    };
    match_require_default_member(member, unresolved_mark)
}

fn match_require_default_member(member: &MemberExpr, unresolved_mark: Mark) -> Option<String> {
    let Expr::Call(call) = strip_parens(member.obj.as_ref()) else {
        return None;
    };
    let source = is_require_call(call, unresolved_mark)?;
    let prop = is_ident_prop(&member.prop)?;
    if prop.as_ref() != "default" {
        return None;
    }
    Some(source)
}

/// Collect direct mutations of `require(source).default`. Folding later
/// default-member reads into one recovered import is unsafe when the
/// CommonJS object can be changed through the same static edge.
struct RequireDefaultMemberMutationCollector {
    unresolved_mark: Mark,
    write_target_depth: usize,
    mutations: HashSet<String>,
}

impl RequireDefaultMemberMutationCollector {
    fn collect(module: &Module, unresolved_mark: Mark) -> HashSet<String> {
        let mut collector = Self {
            unresolved_mark,
            write_target_depth: 0,
            mutations: HashSet::default(),
        };
        module.visit_with(&mut collector);
        collector.mutations
    }
}

impl Visit for RequireDefaultMemberMutationCollector {
    fn visit_member_expr(&mut self, member: &MemberExpr) {
        if self.write_target_depth > 0 {
            if let Some(source) = match_require_default_member(member, self.unresolved_mark) {
                self.mutations.insert(source);
            }
        }
        member.visit_children_with(self);
    }

    fn visit_assign_expr(&mut self, assignment: &AssignExpr) {
        self.write_target_depth += 1;
        assignment.left.visit_with(self);
        self.write_target_depth -= 1;
        assignment.right.visit_with(self);
    }

    fn visit_update_expr(&mut self, update: &swc_core::ecma::ast::UpdateExpr) {
        self.write_target_depth += 1;
        update.arg.visit_with(self);
        self.write_target_depth -= 1;
    }

    fn visit_unary_expr(&mut self, unary: &swc_core::ecma::ast::UnaryExpr) {
        if unary.op == UnaryOp::Delete {
            self.write_target_depth += 1;
            unary.arg.visit_with(self);
            self.write_target_depth -= 1;
        } else {
            unary.visit_children_with(self);
        }
    }

    fn visit_for_in_stmt(&mut self, stmt: &ForInStmt) {
        self.write_target_depth += 1;
        stmt.left.visit_with(self);
        self.write_target_depth -= 1;
        stmt.right.visit_with(self);
        stmt.body.visit_with(self);
    }

    fn visit_for_of_stmt(&mut self, stmt: &swc_core::ecma::ast::ForOfStmt) {
        self.write_target_depth += 1;
        stmt.left.visit_with(self);
        self.write_target_depth -= 1;
        stmt.right.visit_with(self);
        stmt.body.visit_with(self);
    }
}

fn existing_require_default_prop_item(
    item: &ModuleItem,
    source: &str,
    unresolved_mark: Mark,
) -> Option<Ident> {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let decl = &var.decls[0];
    let Pat::Ident(binding) = &decl.name else {
        return None;
    };
    let init = decl.init.as_deref()?;
    match match_require_default_member_expr(init, unresolved_mark) {
        Some(ref existing_source) if existing_source == source => Some(binding.id.clone()),
        _ => None,
    }
}

fn existing_default_import_item(item: &ModuleItem, source: &str) -> Option<Ident> {
    let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
        return None;
    };
    if import.type_only || wtf8_to_string(&import.src.value) != source {
        return None;
    }
    import.specifiers.iter().find_map(|spec| match spec {
        ImportSpecifier::Default(default) => Some(default.local.clone()),
        _ => None,
    })
}

/// Reuse a DefaultProp local or an existing default import only when it is
/// declared *before* the call and never written. A later
/// `var L = require(src).default` is not a stable identity for an earlier
/// argument; a mutated local is not the original member read.
fn reusable_require_default_local(
    items: &[ModuleItem],
    source: &str,
    before_item_index: usize,
    unresolved_mark: Mark,
    uses: &BindingUseIndex,
) -> Option<Ident> {
    let mut reusable = None;
    for (index, item) in items.iter().enumerate() {
        if index >= before_item_index {
            break;
        }
        let ident = existing_require_default_prop_item(item, source, unresolved_mark)
            .or_else(|| existing_default_import_item(item, source));
        let Some(ident) = ident else {
            continue;
        };
        if uses.has_direct_write(&binding_id(&ident)) {
            // A mutated earlier DefaultProp is not reusable, but a later
            // stable binding of the same source still is.
            continue;
        }
        reusable = Some(ident);
    }
    reusable
}

fn candidate_default_member_init(
    items: &[ModuleItem],
    candidate: &ToplevelRequireDefaultMemberArg,
) -> Option<Box<Expr>> {
    let call = toplevel_item_call_expr(&items[candidate.item_index])?;
    let arg = call.args.get(candidate.arg_index)?;
    Some(Box::new(strip_parens(arg.expr.as_ref()).clone()))
}

fn specifier_basename(source: &str) -> Option<Atom> {
    let last = source.rsplit('/').next().unwrap_or(source);
    let stem = last.strip_suffix(".js").unwrap_or(last);
    if stem.is_empty() {
        return None;
    }
    if !is_valid_identifier_name(stem) || is_reserved_binding_name(stem) {
        return None;
    }
    Some(Atom::from(stem))
}

fn direct_eval_mentions_name(analyzer: &DirectEvalAnalyzer, name: &Atom) -> bool {
    analyzer
        .known_direct_eval_sources
        .iter()
        .any(|source| js_source_mentions_binding(source, name))
}

fn fresh_default_import_name(used_names: &mut HashSet<Atom>) -> Atom {
    let base = Atom::from("defaultExport");
    if used_names.insert(base.clone()) {
        return base;
    }
    for suffix in 1usize.. {
        let candidate = Atom::from(format!("defaultExport_{suffix}"));
        if used_names.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!()
}

fn prove_toplevel_require_default_member_args(
    module: &Module,
    unresolved_mark: Mark,
    candidates: &[ToplevelRequireDefaultMemberArg],
) -> Option<ToplevelRequireDefaultMemberPlan> {
    let mut eval_analyzer = DirectEvalAnalyzer::default();
    module.visit_with(&mut eval_analyzer);
    if eval_analyzer.unknown_direct_eval {
        return None;
    }

    let declared_names = collect_all_declared_names(module);
    let unresolved_reference_names = collect_unresolved_reference_names(module, unresolved_mark);
    let uses = BindingUseIndex::collect(module);
    let provider_member_mutations =
        RequireDefaultMemberMutationCollector::collect(module, unresolved_mark);
    let mut used_names = declared_names;
    used_names.extend(unresolved_reference_names);
    let mut claimed_local_by_source: HashMap<String, Ident> = HashMap::default();
    let mut plan = ToplevelRequireDefaultMemberPlan {
        replacements: HashMap::default(),
        inserts: HashMap::default(),
    };
    for candidate in candidates {
        if provider_member_mutations.contains(&candidate.source) {
            return None;
        }

        let local = if let Some(existing) = claimed_local_by_source.get(&candidate.source) {
            existing.clone()
        } else if let Some(existing) = reusable_require_default_local(
            &module.body,
            &candidate.source,
            candidate.item_index,
            unresolved_mark,
            &uses,
        ) {
            claimed_local_by_source.insert(candidate.source.clone(), existing.clone());
            existing
        } else {
            let basename = specifier_basename(&candidate.source);
            let local_name = if let Some(ref name) = basename {
                if !used_names.contains(name) && !direct_eval_mentions_name(&eval_analyzer, name) {
                    used_names.insert(name.clone());
                    name.clone()
                } else {
                    let synthetic = fresh_default_import_name(&mut used_names);
                    if direct_eval_mentions_name(&eval_analyzer, &synthetic) {
                        return None;
                    }
                    synthetic
                }
            } else {
                let synthetic = fresh_default_import_name(&mut used_names);
                if direct_eval_mentions_name(&eval_analyzer, &synthetic) {
                    return None;
                }
                synthetic
            };
            let local = fresh_binding_ident(local_name, DUMMY_SP);
            claimed_local_by_source.insert(candidate.source.clone(), local.clone());
            let init = candidate_default_member_init(&module.body, candidate)?;
            plan.inserts.entry(candidate.item_index).or_default().push(
                ToplevelRequireDefaultMemberInsert {
                    local: local.clone(),
                    init,
                },
            );
            local
        };

        plan.replacements
            .entry(candidate.item_index)
            .or_default()
            .push((candidate.arg_index, local));
    }

    Some(plan)
}

fn apply_toplevel_require_default_member_args(
    module: &mut Module,
    plan: ToplevelRequireDefaultMemberPlan,
) {
    let mut new_body = Vec::with_capacity(module.body.len() + plan.inserts.len());
    for (index, mut item) in std::mem::take(&mut module.body).into_iter().enumerate() {
        if let Some(inserts) = plan.inserts.get(&index) {
            for insert in inserts {
                new_body.push(make_require_var_item(
                    insert.local.clone(),
                    insert.init.clone(),
                ));
            }
        }
        if let Some(replacements) = plan.replacements.get(&index) {
            if let Some(call) = toplevel_item_call_expr_mut(&mut item) {
                for (arg_index, ident) in replacements {
                    if let Some(arg) = call.args.get_mut(*arg_index) {
                        *arg.expr = Expr::Ident(ident.clone());
                    }
                }
            }
        }
        new_body.push(item);
    }
    module.body = new_body;
}

/// Find inline Babel interop wrappers that are observably just default-import
/// aliases. Both bindings must be closed over by the matched helper shape:
///
/// - every wrapper use is a read through `.default`; and
/// - the assigned require temp is a hoisted `var` or an earlier uninitialized
///   `let` with exactly the four uses proven by the matcher (assignment,
///   marker read, and both branches).
///
/// The second condition matters because replacing the helper also removes the
/// original `temp = require(...)` assignment.
fn collect_default_only_inline_interop_bindings(
    module: &Module,
    unresolved_mark: Mark,
) -> HashSet<BindingId> {
    let uses = OnceCell::new();
    let mut bindings = HashSet::default();

    for (item_idx, item) in module.body.iter().enumerate() {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var_decl))) = item else {
            continue;
        };
        if var_decl.decls.len() != 1 {
            continue;
        }
        let decl = &var_decl.decls[0];
        let Pat::Ident(wrapper) = &decl.name else {
            continue;
        };
        let Some(init) = &decl.init else {
            continue;
        };
        let Some((require_local, _)) =
            try_extract_inline_conditional_interop(init, unresolved_mark)
        else {
            continue;
        };

        let uses = uses.get_or_init(|| BindingUseIndex::collect(module));
        let wrapper_id = binding_id(&wrapper.id);
        let require_id = binding_id(&require_local);
        if wrapper_id != require_id
            && uses.has_only_static_member_reads(&wrapper_id, "default")
            && has_available_uninitialized_temp(module, &require_id, item_idx)
            && uses.use_count(&require_id) == 4
        {
            bindings.insert(wrapper_id);
        }
    }

    bindings
}

fn has_available_uninitialized_temp(
    module: &Module,
    binding: &BindingId,
    use_item_idx: usize,
) -> bool {
    module.body.iter().enumerate().any(|(decl_item_idx, item)| {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var_decl))) = item else {
            return false;
        };
        let binding_is_uninitialized = var_decl.decls.iter().any(|decl| {
            decl.init.is_none()
                && matches!(&decl.name, Pat::Ident(local) if binding_id(&local.id) == *binding)
        });

        binding_is_uninitialized
            && (var_decl.kind == VarDeclKind::Var
                || var_decl.kind == VarDeclKind::Let && decl_item_idx < use_item_idx)
    })
}

struct DefaultInteropMemberRewriter<'a> {
    bindings: &'a HashSet<BindingId>,
}

impl VisitMut for DefaultInteropMemberRewriter<'_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        expr.visit_mut_children_with(self);

        let member = match expr {
            Expr::Member(member) => member,
            Expr::OptChain(chain) => {
                let OptChainBase::Member(member) = chain.base.as_mut() else {
                    return;
                };
                member
            }
            _ => return,
        };
        let Expr::Ident(object) = member.obj.as_ref() else {
            return;
        };
        let MemberProp::Ident(property) = &member.prop else {
            return;
        };
        if property.sym.as_ref() == "default" && self.bindings.contains(&binding_id(object)) {
            *expr = Expr::Ident(object.clone());
        }
    }
}

/// Check if any expression in a sequence contains a require() call.
fn seq_has_require_call(exprs: &[Box<Expr>], unresolved_mark: Mark) -> bool {
    exprs
        .iter()
        .any(|expr| expr_contains_require(expr, unresolved_mark))
}

fn expr_contains_require(expr: &Expr, unresolved_mark: Mark) -> bool {
    match expr {
        Expr::Call(call) => {
            is_require_call(call, unresolved_mark).is_some()
                || match &call.callee {
                    Callee::Expr(callee) => expr_contains_require(callee, unresolved_mark),
                    _ => false,
                }
        }
        Expr::Assign(assign) => expr_contains_require(&assign.right, unresolved_mark),
        Expr::Paren(paren) => expr_contains_require(&paren.expr, unresolved_mark),
        Expr::Member(member) => expr_contains_require(&member.obj, unresolved_mark),
        _ => false,
    }
}

/// Hoist require() calls from a sequence expression.
///
/// For `(i = require("./a.js"), require("./b.js"), expr)`:
///   - `i = require("./a.js")` → `const i = require("./a.js");` (hoisted)
///   - `require("./b.js")` → `require("./b.js");` (hoisted as bare)
///   - `expr` → returned as the remaining expression
///
/// Returns (hoisted_items, final_expression).
fn hoist_requires_from_seq(
    exprs: &[Box<Expr>],
    unresolved_mark: Mark,
    used_names: &mut HashSet<Atom>,
) -> (Vec<ModuleItem>, Box<Expr>) {
    let mut hoisted = Vec::new();
    let mut remaining = Vec::new();

    for expr in exprs {
        let expr_ref = strip_parens(expr);

        // require("...") → bare import side-effect
        if let Expr::Call(call) = expr_ref {
            if is_require_call(call, unresolved_mark).is_some() {
                hoisted.push(ModuleItem::Stmt(Stmt::Expr(ExprStmt {
                    span: DUMMY_SP,
                    expr: expr.clone(),
                })));
                continue;
            }
        }

        // i = require("...") → const i = require("...")
        if let Expr::Assign(assign) = expr_ref {
            if assign.op == AssignOp::Assign {
                if let Some(target_ident) = simple_assign_target_ident(&assign.left) {
                    let right = strip_parens(&assign.right);
                    if let Expr::Call(call) = right {
                        if is_require_call(call, unresolved_mark).is_some() {
                            let (import_local, assign_after_require) =
                                import_local_for_assignment(target_ident.clone(), used_names);
                            hoisted.push(make_require_var_item(import_local, assign.right.clone()));
                            if let Some(assign) = assign_after_require {
                                hoisted.push(assign);
                            }
                            continue;
                        }
                    }
                }
            }
        }

        // a = (i = require("...")).lib → const i = require("..."); const a = i.lib;
        // The require runs first either way, and `i` then holds what it
        // returned, so the module keeps no require that stays a call.
        if let Expr::Assign(assign) = expr_ref {
            if assign.op == AssignOp::Assign {
                if let (Some(outer_ident), Some((mut targets, require_expr))) = (
                    simple_assign_target_ident(&assign.left),
                    nested_require_assignment(&assign.right, unresolved_mark),
                ) {
                    // `(i = c = require("..."))`: `c` takes the value first.
                    let inner_ident = targets.pop().expect("one target at least");
                    let (inner_local, inner_assign) =
                        import_local_for_assignment(inner_ident, used_names);
                    hoisted.push(make_require_var_item(inner_local.clone(), require_expr));
                    if let Some(assign) = inner_assign {
                        hoisted.push(assign);
                    }
                    for target in targets.into_iter().rev() {
                        hoisted.push(make_assign_item(target, Expr::Ident(inner_local.clone())));
                    }
                    let mut value = assign.right.clone();
                    replace_member_chain_root(&mut value, Expr::Ident(inner_local));
                    let (outer_local, outer_assign) =
                        import_local_for_assignment(outer_ident.clone(), used_names);
                    hoisted.push(make_var_item(outer_local, value));
                    if let Some(assign) = outer_assign {
                        hoisted.push(assign);
                    }
                    continue;
                }
            }
        }

        // Assignments whose right side contains require() deeper in the tree:
        // - c = i = require("...") → const c = i = require("...");
        if let Expr::Assign(assign) = expr_ref {
            if assign.op == AssignOp::Assign {
                if let Some(outer_ident) = simple_assign_target_ident(&assign.left) {
                    if expr_contains_require(&assign.right, unresolved_mark) {
                        let (import_local, assign_after_require) =
                            import_local_for_assignment(outer_ident.clone(), used_names);
                        hoisted.push(make_var_item(import_local, assign.right.clone()));
                        if let Some(assign) = assign_after_require {
                            hoisted.push(assign);
                        }
                        continue;
                    }
                }
            }
        }

        remaining.push(expr.clone());
    }

    let final_expr = if remaining.is_empty() {
        Box::new(Expr::Ident(make_unresolved_ident(
            Atom::from("undefined"),
            unresolved_mark,
        )))
    } else if remaining.len() == 1 {
        remaining.into_iter().next().unwrap()
    } else {
        Box::new(Expr::Seq(SeqExpr {
            span: DUMMY_SP,
            exprs: remaining,
        }))
    };

    (hoisted, final_expr)
}

/// `(i = require("...")).a.b` or `(i = c = require("...")).a.b`: the
/// assigned bindings, outermost first, and the require call at the root of a
/// member chain.
fn nested_require_assignment(
    expr: &Expr,
    unresolved_mark: Mark,
) -> Option<(Vec<Ident>, Box<Expr>)> {
    let Expr::Member(_) = strip_parens(expr) else {
        return None;
    };
    let mut current = strip_parens(expr);
    while let Expr::Member(member) = current {
        current = strip_parens(&member.obj);
    }
    let mut targets = Vec::new();
    while let Expr::Assign(assign) = current {
        if assign.op != AssignOp::Assign {
            return None;
        }
        targets.push(simple_assign_target_ident(&assign.left)?.clone());
        current = strip_parens(&assign.right);
    }
    let Expr::Call(call) = current else {
        return None;
    };
    is_require_call(call, unresolved_mark)?;
    (!targets.is_empty()).then(|| (targets, Box::new(Expr::Call(call.clone()))))
}

fn make_assign_item(target: Ident, value: Expr) -> ModuleItem {
    ModuleItem::Stmt(Stmt::Expr(ExprStmt {
        span: DUMMY_SP,
        expr: Box::new(Expr::Assign(AssignExpr {
            span: DUMMY_SP,
            op: AssignOp::Assign,
            left: AssignTarget::Simple(SimpleAssignTarget::Ident(BindingIdent {
                id: target,
                type_ann: None,
            })),
            right: Box::new(value),
        })),
    }))
}

/// Replaces the object at the root of a member chain.
fn replace_member_chain_root(expr: &mut Box<Expr>, root: Expr) {
    match &mut **expr {
        Expr::Member(member) => replace_member_chain_root(&mut member.obj, root),
        Expr::Paren(paren) => replace_member_chain_root(&mut paren.expr, root),
        other => *other = root,
    }
}

/// Match `(i = require("...")) && i.__esModule ? i : { default: i }`
/// Returns (require_local_ident, require_source_expr).
fn try_extract_inline_conditional_interop(
    expr: &Expr,
    unresolved_mark: Mark,
) -> Option<(Ident, Box<Expr>)> {
    let expr = strip_parens(expr);

    // Must be: <test> ? <cons> : <alt>
    let Expr::Cond(CondExpr {
        test, cons, alt, ..
    }) = expr
    else {
        return None;
    };

    // test must be: (i = require("...")) && i.__esModule
    // or: i && i.__esModule (where i was assigned in an outer sequence)
    let test = strip_parens(test);
    let Expr::Bin(bin) = test else {
        return None;
    };
    if bin.op != BinaryOp::LogicalAnd {
        return None;
    }

    // Right side must be: X.__esModule
    let right = strip_parens(&bin.right);
    let Expr::Member(member) = right else {
        return None;
    };
    let Expr::Ident(member_obj) = strip_parens(&member.obj) else {
        return None;
    };
    let MemberProp::Ident(IdentName { sym, .. }) = &member.prop else {
        return None;
    };
    if sym.as_ref() != "__esModule" {
        return None;
    }

    // Left side of && must contain the require assignment
    let left = strip_parens(&bin.left);

    // Pattern: (i = require("..."))
    if let Expr::Assign(assign) = left {
        if assign.op == AssignOp::Assign {
            if let Some(target) = simple_assign_target_ident(&assign.left) {
                let right_inner = strip_parens(&assign.right);
                if let Expr::Call(call) = right_inner {
                    if is_require_call(call, unresolved_mark).is_some() {
                        // Verify every interop branch refers to the same assigned binding.
                        if member_obj.sym == target.sym
                            && member_obj.ctxt == target.ctxt
                            && is_same_ident_ref(cons, &target)
                            && matches_default_object_for_ident(alt, &target)
                        {
                            return Some((target, assign.right.clone()));
                        }
                    }
                }
            }
        }
    }

    None
}

fn simple_assign_target_ident(target: &AssignTarget) -> Option<Ident> {
    if let AssignTarget::Simple(SimpleAssignTarget::Ident(bi)) = target {
        Some(bi.id.clone())
    } else {
        None
    }
}

fn is_same_ident_ref(expr: &Expr, ident: &Ident) -> bool {
    let expr = strip_parens(expr);
    if let Expr::Ident(id) = expr {
        id.sym == ident.sym && id.ctxt == ident.ctxt
    } else {
        false
    }
}

fn matches_default_object_for_ident(expr: &Expr, ident: &Ident) -> bool {
    let Expr::Object(obj) = strip_parens(expr) else {
        return false;
    };
    if obj.props.len() != 1 {
        return false;
    }
    let PropOrSpread::Prop(prop) = &obj.props[0] else {
        return false;
    };
    let Prop::KeyValue(kv) = prop.as_ref() else {
        return false;
    };
    let key_is_default = match &kv.key {
        PropName::Ident(id) => id.sym.as_ref() == "default",
        PropName::Str(s) => s.value.as_str() == Some("default"),
        _ => false,
    };
    key_is_default && is_same_ident_ref(&kv.value, ident)
}

fn import_local_for_assignment(
    target: Ident,
    used_names: &mut HashSet<Atom>,
) -> (Ident, Option<ModuleItem>) {
    if used_names.insert(target.sym.clone()) {
        return (target, None);
    }

    let temp = fresh_binding_ident(fresh_prefixed_name(&target.sym, used_names), DUMMY_SP);
    let assign = ModuleItem::Stmt(Stmt::Expr(ExprStmt {
        span: DUMMY_SP,
        expr: Box::new(Expr::Assign(AssignExpr {
            span: DUMMY_SP,
            op: AssignOp::Assign,
            left: AssignTarget::Simple(SimpleAssignTarget::Ident(BindingIdent {
                id: target,
                type_ann: None,
            })),
            right: Box::new(Expr::Ident(temp.clone())),
        })),
    }));
    (temp, Some(assign))
}

fn make_require_var_item(local: Ident, require_expr: Box<Expr>) -> ModuleItem {
    make_var_item(local, require_expr)
}

fn make_var_item(local: Ident, init: Box<Expr>) -> ModuleItem {
    ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
        span: DUMMY_SP,
        ctxt: Default::default(),
        kind: VarDeclKind::Const,
        declare: false,
        decls: vec![VarDeclarator {
            span: DUMMY_SP,
            name: Pat::Ident(BindingIdent {
                id: local,
                type_ann: None,
            }),
            init: Some(init),
            definite: false,
        }],
    }))))
}

// ============================================================
// Classification helpers
// ============================================================

fn classify_item(
    item: ModuleItem,
    unresolved_mark: Mark,
    require_bindings: &HashMap<BindingId, String>,
    whole_value_sources: &HashMap<String, Vec<Atom>>,
) -> Classified {
    match item {
        ModuleItem::ModuleDecl(ModuleDecl::Import(import)) => Classified::ExistingImport(import),
        ModuleItem::Stmt(ref stmt) => {
            if let Some(kind) = try_classify_cjs_export(
                stmt,
                unresolved_mark,
                require_bindings,
                whole_value_sources,
            ) {
                let span = match stmt {
                    Stmt::Expr(expr_stmt) => expr_stmt.span,
                    _ => DUMMY_SP,
                };
                return Classified::CjsExport { span, kind };
            }
            if let Some(kind) = try_classify_cjs_require(stmt, unresolved_mark) {
                return Classified::CjsRequire(kind);
            }
            Classified::Keep(item)
        }
        other => Classified::Keep(other),
    }
}

fn collect_stable_require_bindings(
    module: &Module,
    uses: &BindingUseIndex,
    unresolved_mark: Mark,
) -> HashMap<BindingId, String> {
    let mut bindings = HashMap::default();
    for item in &module.body {
        // A namespace import is immutable, and a member read through it is a
        // live read of the provider's export. Earlier rules produce it from
        // interop wrappers such as Babel's `_interopRequireWildcard(require())`.
        if let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item {
            if !import.type_only {
                for specifier in &import.specifiers {
                    if let ImportSpecifier::Namespace(namespace) = specifier {
                        bindings.insert(
                            (namespace.local.sym.clone(), namespace.local.ctxt),
                            wtf8_to_string(&import.src.value),
                        );
                    }
                }
            }
            continue;
        }
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
            continue;
        };
        if var.decls.len() != 1 {
            continue;
        }
        let declarator = &var.decls[0];
        let Pat::Ident(binding) = &declarator.name else {
            continue;
        };
        let Some(Expr::Call(call)) = declarator.init.as_deref().map(strip_parens) else {
            continue;
        };
        let Some(source) = is_require_call(call, unresolved_mark) else {
            continue;
        };
        let binding_id = (binding.id.sym.clone(), binding.id.ctxt);
        if uses.has_single_declaration(&binding_id) && !is_written_through(uses, &binding_id) {
            bindings.insert(binding_id, source);
        }
    }
    bindings
}

/// Whether the module rebinds `binding` or writes one of its properties.
///
/// Reading the binding whole (`use(dep)`, `require.n(dep)`) is allowed: a
/// bundler passes a namespace on as a getter-only object (webpack's
/// `require.t(dep, 2)` copy, or an ESM provider's exports), so the escaped
/// value cannot change what `dep.member` reads. A CommonJS `module.exports`
/// passed on whole can be written by the callee, but a snapshot export misses
/// that write too. A write this module makes itself is visible, so it keeps
/// the getter.
fn is_written_through(uses: &BindingUseIndex, binding: &BindingId) -> bool {
    uses.use_sites(binding).iter().any(|site| {
        matches!(
            site.kind,
            UseKind::Write
                | UseKind::ReadWrite
                | UseKind::StaticMemberWrite(_)
                | UseKind::ComputedMemberWrite
                | UseKind::DeleteTarget
        )
    })
}

/// The import without namespace specifiers whose binding only kept live
/// re-export getters read, or `None` when no specifier remains. The
/// re-exports from the same source keep its evaluation.
fn without_consumed_namespace_imports(
    import: &ImportDecl,
    consumed: &HashSet<BindingId>,
) -> Option<ImportDecl> {
    let is_consumed = |specifier: &ImportSpecifier| {
        matches!(specifier, ImportSpecifier::Namespace(namespace)
            if consumed.contains(&(namespace.local.sym.clone(), namespace.local.ctxt)))
    };
    if !import.specifiers.iter().any(is_consumed) {
        return Some(import.clone());
    }
    let specifiers: Vec<ImportSpecifier> = import
        .specifiers
        .iter()
        .filter(|specifier| !is_consumed(specifier))
        .cloned()
        .collect();
    (!specifiers.is_empty()).then(|| ImportDecl {
        specifiers,
        ..import.clone()
    })
}

fn remove_default_export_mirrors(classified: &mut [Classified], unresolved_mark: Mark) {
    let mut saw_safe_named_default = false;
    for item in classified {
        if let Classified::CjsExport {
            span,
            kind: CjsExportKind::ModuleExportsDefault { expr },
        } = item
        {
            if saw_safe_named_default && is_exports_default_expr(expr.as_ref(), unresolved_mark) {
                let orig_span = *span;
                *item = Classified::CjsExport {
                    span: orig_span,
                    kind: CjsExportKind::DefaultMirror,
                };
            }
            saw_safe_named_default = false;
            continue;
        }

        if matches!(
            item,
            Classified::CjsExport {
                kind: CjsExportKind::NamedDefault { .. },
                ..
            }
        ) {
            saw_safe_named_default = true;
            continue;
        }

        if saw_safe_named_default && is_safe_intervening_default_mirror_item(item, unresolved_mark)
        {
            continue;
        }

        saw_safe_named_default = false;
    }
}

fn is_safe_intervening_default_mirror_item(item: &Classified, unresolved_mark: Mark) -> bool {
    match item {
        Classified::ExistingImport(_) | Classified::CjsRequire(_) => true,
        Classified::Keep(item) => is_safe_intervening_module_item(item, unresolved_mark),
        Classified::CjsExport { .. } => false,
    }
}

fn is_safe_intervening_module_item(item: &ModuleItem, unresolved_mark: Mark) -> bool {
    let mut finder = UnsafeDefaultMirrorInterveningFinder {
        unresolved_mark,
        found: false,
    };
    item.visit_with(&mut finder);
    !finder.found
}

struct UnsafeDefaultMirrorInterveningFinder {
    unresolved_mark: Mark,
    found: bool,
}

impl Visit for UnsafeDefaultMirrorInterveningFinder {
    fn visit_ident(&mut self, ident: &Ident) {
        if is_unresolved_ident(ident, "exports", self.unresolved_mark)
            || is_unresolved_ident(ident, "module", self.unresolved_mark)
        {
            self.found = true;
        }
    }

    fn visit_call_expr(&mut self, _: &CallExpr) {
        self.found = true;
    }

    fn visit_new_expr(&mut self, _: &swc_core::ecma::ast::NewExpr) {
        self.found = true;
    }

    fn visit_await_expr(&mut self, _: &swc_core::ecma::ast::AwaitExpr) {
        self.found = true;
    }

    fn visit_yield_expr(&mut self, _: &swc_core::ecma::ast::YieldExpr) {
        self.found = true;
    }

    fn visit_update_expr(&mut self, _: &swc_core::ecma::ast::UpdateExpr) {
        self.found = true;
    }

    fn visit_unary_expr(&mut self, expr: &swc_core::ecma::ast::UnaryExpr) {
        if expr.op == UnaryOp::Delete {
            self.found = true;
        } else {
            expr.visit_children_with(self);
        }
    }

    fn visit_assign_expr(&mut self, expr: &AssignExpr) {
        match &expr.left {
            AssignTarget::Simple(SimpleAssignTarget::Ident(binding))
                if is_unresolved_ident(&binding.id, "exports", self.unresolved_mark)
                    || is_unresolved_ident(&binding.id, "module", self.unresolved_mark) =>
            {
                self.found = true;
                return;
            }
            AssignTarget::Simple(SimpleAssignTarget::Ident(_)) => {}
            _ => {
                self.found = true;
                return;
            }
        }
        expr.right.visit_with(self);
    }

    fn visit_function(&mut self, _: &swc_core::ecma::ast::Function) {}

    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}

    fn visit_class(&mut self, _: &swc_core::ecma::ast::Class) {
        self.found = true;
    }
}

/// Split `(module.exports = factory)(args)` into a single-evaluation local,
/// an ordinary module export assignment, and the call. The assigned call may
/// be the receiver of a longer member/call chain, as in
/// `(module.exports = factory)(args).push(value)`, provided it remains the
/// root expression evaluated before the rest of the statement. The export
/// classifier can then lower the standalone assignment without losing the
/// call or leaving an unresolved CommonJS `module` reference in the processed
/// output.
fn split_called_module_exports_assignments(module: &mut Module, unresolved_mark: Mark) {
    let mut used_names = collect_all_identifier_names(module);
    let mut new_body = Vec::with_capacity(module.body.len());

    for item in std::mem::take(&mut module.body) {
        let ModuleItem::Stmt(Stmt::Expr(mut expr_stmt)) = item else {
            new_body.push(item);
            continue;
        };
        let Some(assign) =
            called_module_exports_assignment_at_root(&expr_stmt.expr, unresolved_mark)
        else {
            new_body.push(ModuleItem::Stmt(Stmt::Expr(expr_stmt)));
            continue;
        };
        let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assign.left else {
            new_body.push(ModuleItem::Stmt(Stmt::Expr(expr_stmt)));
            continue;
        };
        if assign.op != AssignOp::Assign || !is_module_exports_member(member, unresolved_mark) {
            new_body.push(ModuleItem::Stmt(Stmt::Expr(expr_stmt)));
            continue;
        }

        let value = assign.right.clone();
        let local = fresh_binding_ident(
            fresh_prefixed_name(&Atom::from("default"), &mut used_names),
            DUMMY_SP,
        );
        let capture = ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
            span: expr_stmt.span,
            ctxt: Default::default(),
            kind: VarDeclKind::Var,
            declare: false,
            decls: vec![VarDeclarator {
                span: expr_stmt.span,
                name: Pat::Ident(BindingIdent {
                    id: local.clone(),
                    type_ann: None,
                }),
                init: Some(value),
                definite: false,
            }],
        }))));
        let export = ModuleItem::Stmt(Stmt::Expr(ExprStmt {
            span: expr_stmt.span,
            expr: Box::new(Expr::Assign(AssignExpr {
                span: assign.span,
                op: AssignOp::Assign,
                left: assign.left.clone(),
                right: Box::new(Expr::Ident(local.clone())),
            })),
        }));
        let replaced = replace_called_module_exports_assignment_at_root(
            expr_stmt.expr.as_mut(),
            unresolved_mark,
            &local,
        );
        debug_assert!(replaced, "the immutable root match must remain replaceable");

        new_body.push(capture);
        new_body.push(export);
        new_body.push(ModuleItem::Stmt(Stmt::Expr(expr_stmt)));
    }

    module.body = new_body;
}

fn called_module_exports_assignment_at_root(
    expr: &Expr,
    unresolved_mark: Mark,
) -> Option<&AssignExpr> {
    match strip_parens(expr) {
        Expr::Call(call) => {
            let callee = call.callee.as_expr()?;
            if let Expr::Assign(assign) = strip_parens(callee) {
                if assign.op == AssignOp::Assign
                    && matches!(
                        &assign.left,
                        AssignTarget::Simple(SimpleAssignTarget::Member(member))
                            if is_module_exports_member(member, unresolved_mark)
                    )
                {
                    return Some(assign);
                }
            }
            called_module_exports_assignment_at_root(callee, unresolved_mark)
        }
        Expr::Member(member) => {
            called_module_exports_assignment_at_root(&member.obj, unresolved_mark)
        }
        _ => None,
    }
}

fn replace_called_module_exports_assignment_at_root(
    expr: &mut Expr,
    unresolved_mark: Mark,
    local: &Ident,
) -> bool {
    match expr {
        Expr::Paren(paren) => replace_called_module_exports_assignment_at_root(
            paren.expr.as_mut(),
            unresolved_mark,
            local,
        ),
        Expr::Call(call) => {
            let Some(callee) = call.callee.as_mut_expr() else {
                return false;
            };
            let is_target = matches!(
                strip_parens(callee),
                Expr::Assign(assign)
                    if assign.op == AssignOp::Assign
                        && matches!(
                            &assign.left,
                            AssignTarget::Simple(SimpleAssignTarget::Member(member))
                                if is_module_exports_member(member, unresolved_mark)
                        )
            );
            if is_target {
                call.callee = Expr::Ident(local.clone()).as_callee();
                true
            } else {
                replace_called_module_exports_assignment_at_root(callee, unresolved_mark, local)
            }
        }
        Expr::Member(member) => replace_called_module_exports_assignment_at_root(
            member.obj.as_mut(),
            unresolved_mark,
            local,
        ),
        _ => false,
    }
}

/// Split a top-level `local = module.exports = expr` while preserving its
/// right-to-left assignment order. A fresh capture evaluates the RHS once,
/// then the ordinary export assignment runs before the original local write.
///
/// Only mutable module-level variable bindings are accepted. Unresolved
/// globals, imports, constants, member targets, and nested expression contexts
/// remain untouched rather than broadening this into a general expression
/// lowering pass.
fn split_chained_local_module_exports_assignments(module: &mut Module, unresolved_mark: Mark) {
    let mutable_bindings = collect_mutable_module_var_bindings(module);
    let mut used_names = collect_all_identifier_names(module);
    let mut new_body = Vec::with_capacity(module.body.len());

    for item in std::mem::take(&mut module.body) {
        let ModuleItem::Stmt(Stmt::Expr(expr_stmt)) = item else {
            new_body.push(item);
            continue;
        };
        let Some((local_target, value)) = (|| {
            let Expr::Assign(local_assign) = strip_parens(expr_stmt.expr.as_ref()) else {
                return None;
            };
            if local_assign.op != AssignOp::Assign {
                return None;
            }
            let AssignTarget::Simple(SimpleAssignTarget::Ident(local)) = &local_assign.left else {
                return None;
            };
            if !mutable_bindings.contains(&binding_id(&local.id)) {
                return None;
            }
            let Expr::Assign(export_assign) = strip_parens(local_assign.right.as_ref()) else {
                return None;
            };
            if export_assign.op != AssignOp::Assign {
                return None;
            }
            let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &export_assign.left
            else {
                return None;
            };
            if !is_module_exports_member(member, unresolved_mark) {
                return None;
            }
            Some((local_assign.left.clone(), export_assign.right.clone()))
        })() else {
            new_body.push(ModuleItem::Stmt(Stmt::Expr(expr_stmt)));
            continue;
        };

        let local = fresh_binding_ident(
            fresh_prefixed_name(&Atom::from("default"), &mut used_names),
            DUMMY_SP,
        );
        new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
            span: expr_stmt.span,
            ctxt: Default::default(),
            kind: VarDeclKind::Var,
            declare: false,
            decls: vec![VarDeclarator {
                span: expr_stmt.span,
                name: Pat::Ident(BindingIdent {
                    id: local.clone(),
                    type_ann: None,
                }),
                init: Some(value),
                definite: false,
            }],
        })))));
        new_body.push(make_module_exports_assign_expr_item(
            expr_stmt.span,
            Box::new(Expr::Ident(local.clone())),
            unresolved_mark,
        ));
        new_body.push(ModuleItem::Stmt(Stmt::Expr(ExprStmt {
            span: expr_stmt.span,
            expr: Box::new(Expr::Assign(AssignExpr {
                span: expr_stmt.span,
                op: AssignOp::Assign,
                left: local_target,
                right: Box::new(Expr::Ident(local)),
            })),
        })));
    }

    module.body = new_body;
}

fn collect_mutable_module_var_bindings(module: &Module) -> HashSet<BindingId> {
    module
        .body
        .iter()
        .filter_map(|item| match item {
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(var)))
            | ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
                decl: Decl::Var(var),
                ..
            })) if var.kind != VarDeclKind::Const => Some(var),
            _ => None,
        })
        .flat_map(|var| var.decls.iter().flat_map(|decl| find_pat_ids(&decl.name)))
        .collect()
}

/// Find TypeScript-style `exports.name = void 0` declarations at the start of
/// a module. Once property storage recovery declares a module `var`, these
/// writes repeat its existing `undefined` value and can be omitted.
///
/// Stop at the first ordinary statement. Looking only through directives,
/// imports, hoisted function declarations, statically classified require
/// declarations, `var` declarations whose initializers run no code, and other
/// sentinels keeps this independent of control-flow and call analysis.
fn leading_export_sentinels(
    module: &Module,
    candidate_names: &HashSet<Atom>,
    unresolved_mark: Mark,
) -> HashSet<usize> {
    fn sentinel_name(item: &ModuleItem, unresolved_mark: Mark) -> Option<Atom> {
        let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
            return None;
        };
        let Expr::Assign(assign) = strip_parens(statement.expr.as_ref()) else {
            return None;
        };
        if assign.op != AssignOp::Assign {
            return None;
        }
        let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assign.left else {
            return None;
        };
        if !is_cjs_export_object_expr(&member.obj, unresolved_mark) {
            return None;
        }
        let name = static_member_name(&member.prop)?;
        match strip_parens(assign.right.as_ref()) {
            Expr::Unary(UnaryExpr {
                op: UnaryOp::Void,
                arg,
                ..
            }) if matches!(strip_parens(arg), Expr::Lit(Lit::Num(number)) if number.value == 0.0) => {
                Some(name)
            }
            Expr::Ident(ident) if is_undefined_ident(ident, unresolved_mark) => Some(name),
            _ => None,
        }
    }

    fn is_directive(item: &ModuleItem) -> bool {
        matches!(item,
            ModuleItem::Stmt(Stmt::Expr(statement))
                if matches!(strip_parens(statement.expr.as_ref()), Expr::Lit(Lit::Str(_))))
    }

    fn is_require_declaration(item: &ModuleItem, unresolved_mark: Mark) -> bool {
        let ModuleItem::Stmt(statement @ Stmt::Decl(Decl::Var(_))) = item else {
            return false;
        };
        try_classify_cjs_require(statement, unresolved_mark).is_some()
    }

    /// TypeScript helper declarations such as
    /// `var __awaiter = this && this.__awaiter || function () { ... }`: their
    /// initializers create functions and read `this` members without calling
    /// anything.
    fn is_inert_declaration(item: &ModuleItem) -> bool {
        fn is_inert(expr: &Expr) -> bool {
            match strip_parens(expr) {
                Expr::Lit(_) | Expr::Ident(_) | Expr::This(_) | Expr::Fn(_) | Expr::Arrow(_) => {
                    true
                }
                Expr::Member(member) => {
                    matches!(member.obj.as_ref(), Expr::This(_))
                        && matches!(member.prop, MemberProp::Ident(_))
                }
                Expr::Bin(bin) => {
                    matches!(
                        bin.op,
                        BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::NullishCoalescing
                    ) && is_inert(&bin.left)
                        && is_inert(&bin.right)
                }
                _ => false,
            }
        }
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
            return false;
        };
        var.kind == VarDeclKind::Var
            && var.decls.iter().all(|declarator| {
                matches!(declarator.name, Pat::Ident(_))
                    && declarator.init.as_deref().is_none_or(is_inert)
            })
    }

    let mut removable = HashSet::default();
    for (index, item) in module.body.iter().enumerate() {
        if matches!(item, ModuleItem::ModuleDecl(ModuleDecl::Import(_)))
            || matches!(item, ModuleItem::Stmt(Stmt::Decl(Decl::Fn(_))))
            || is_directive(item)
            || is_require_declaration(item, unresolved_mark)
            || is_inert_declaration(item)
        {
            continue;
        }
        let Some(name) = sentinel_name(item, unresolved_mark) else {
            break;
        };
        if candidate_names.contains(&name) {
            removable.insert(index);
        }
    }
    removable
}

/// Recognize a remaining named-export assignment chain as one operation,
/// including chains inside initializers or control flow. Known coupled default
/// forms and a single static export followed only by resolved local writes
/// retain their existing recovery (including enum and decorator assignments).
/// Deferred function bodies are outside this top-level classification.
fn has_unhandled_named_export_chain(
    module: &Module,
    unresolved_mark: Mark,
    property_storage: &HashSet<Atom>,
) -> bool {
    struct Finder<'a> {
        unresolved_mark: Mark,
        property_storage: &'a HashSet<Atom>,
        found: bool,
    }

    impl Visit for Finder<'_> {
        fn visit_assign_expr(&mut self, assign: &AssignExpr) {
            if self.found {
                return;
            }
            let mut current = assign;
            let mut count = 0;
            let mut named_export = false;
            // Property storage recovery rewrites every link of a chain whose
            // export targets it owns into local writes.
            let mut property_storage_chain = true;
            let mut local_tail = assign.op == AssignOp::Assign
                && matches!(&assign.left,
                    AssignTarget::Simple(SimpleAssignTarget::Member(member))
                    if is_cjs_export_object_expr(&member.obj, self.unresolved_mark)
                        && static_member_name(&member.prop).is_some());
            loop {
                count += 1;
                if count > 1 {
                    local_tail &= current.op == AssignOp::Assign
                        && matches!(&current.left,
                            AssignTarget::Simple(SimpleAssignTarget::Ident(binding))
                            if binding.id.ctxt.outer() != self.unresolved_mark);
                }
                match &current.left {
                    AssignTarget::Simple(SimpleAssignTarget::Member(member)) => {
                        let is_export =
                            is_cjs_export_object_expr(&member.obj, self.unresolved_mark);
                        named_export |= is_export;
                        property_storage_chain &= is_export
                            && current.op == AssignOp::Assign
                            && static_member_name(&member.prop)
                                .is_some_and(|name| self.property_storage.contains(&name));
                    }
                    AssignTarget::Simple(SimpleAssignTarget::Ident(binding)) => {
                        property_storage_chain &= binding.id.ctxt.outer() != self.unresolved_mark;
                    }
                    _ => property_storage_chain = false,
                }
                let Expr::Assign(next) = strip_parens(&current.right) else {
                    break;
                };
                current = next;
            }
            if count > 1 && named_export && !local_tail && !property_storage_chain {
                self.found = true;
                return;
            }
            assign.visit_children_with(self);
        }

        fn visit_function(&mut self, _: &Function) {}
        fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
    }

    let mut finder = Finder {
        unresolved_mark,
        property_storage,
        found: false,
    };
    module.visit_with(&mut finder);
    finder.found
}

/// Recover a remaining top-level named-export assignment chain as one
/// operation before classification. UnAssignmentMerging already splits chains
/// whose value can be evaluated once per target; the chains that reach here
/// carry a function value or a receiver mix it does not split, and
/// classifying only the outer write would strand the RHS as a CommonJS
/// residual inside ESM output.
///
/// Every target must be a static named-export member on `exports` or
/// `module.exports`, excluding the `exports` key (with `module.exports ===
/// module`, that store replaces the slot). The outermost target may instead be
/// the `module.exports` slot or a resolved local binding. A repeatable value
/// (identifier, primitive literal, `void <number>`) is stored per target,
/// matching the UnAssignmentMerging split. A function or arrow expression, or
/// a `require("literal")` call, is evaluated once into a fresh `var` named
/// after the innermost free export name; every target then stores that
/// binding, so the recovered exports stay snapshots even when a local head is
/// reassigned later. Creating a function runs no code, so moving the receiver
/// evaluations past it is invisible without any module-wide analysis. The
/// require form accepts the provider-ordering deviation the single
/// `exports.name = require(...)` recovery already takes. Any other effectful
/// value (a call, `new`, a sequence, a class with computed keys or static
/// blocks) stays whole here; export storage then recovers a chain of
/// named-export targets as live bindings assigned at the chain's position.
/// `module.exports = exports.default = value` becomes the two-statement mirror
/// that default-export recovery already removes; the `module.exports.default`
/// read has no mirror recognizer and stays whole.
///
/// The recovered exports become module bindings, so the whole normalization
/// skips a module with direct eval or `with` (dynamic-scope policy in
/// docs/rewrite-assumptions.md). Chains in nested statements or initializers,
/// or with other targets, are left for `has_unhandled_named_export_chain`.
/// Returns the original body when anything changed so the caller can restore
/// it if the module stays at the CommonJS boundary.
fn normalize_named_export_chains(
    module: &mut Module,
    unresolved_mark: Mark,
) -> Option<Vec<ModuleItem>> {
    enum Head {
        None,
        ModuleExports,
        Local(AssignTarget),
    }

    struct Chain {
        span: Span,
        head: Head,
        /// Named-export targets, outermost first.
        exports: Vec<(Span, AssignTarget, Atom)>,
        value: Box<Expr>,
    }

    fn parse(item: &ModuleItem, unresolved_mark: Mark) -> Option<Chain> {
        let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
            return None;
        };
        let mut expr = strip_parens(&statement.expr);
        let mut head = Head::None;
        let mut exports = Vec::new();
        let mut depth = 0usize;
        while let Expr::Assign(assign) = expr {
            if assign.op != AssignOp::Assign {
                return None;
            }
            match &assign.left {
                AssignTarget::Simple(SimpleAssignTarget::Member(member)) => {
                    if is_module_exports_member(member, unresolved_mark) {
                        if depth != 0 {
                            return None;
                        }
                        head = Head::ModuleExports;
                    } else if is_cjs_export_object_expr(&member.obj, unresolved_mark) {
                        let name = static_member_name(&member.prop)?;
                        if matches!(name.as_ref(), "__esModule" | "exports")
                            || is_prototype_mutating_member_name(name.as_ref())
                        {
                            return None;
                        }
                        // A repeated name would classify as two writes of one
                        // export and leave the dropped write as a residual.
                        if exports.iter().any(|(_, _, seen)| *seen == name) {
                            return None;
                        }
                        exports.push((assign.span, assign.left.clone(), name));
                    } else {
                        return None;
                    }
                }
                AssignTarget::Simple(SimpleAssignTarget::Ident(binding)) => {
                    if depth != 0 || binding.id.ctxt.outer() == unresolved_mark {
                        return None;
                    }
                    head = Head::Local(assign.left.clone());
                }
                _ => return None,
            }
            depth += 1;
            expr = strip_parens(&assign.right);
        }
        if depth < 2 || exports.is_empty() {
            return None;
        }
        Some(Chain {
            span: statement.span,
            head,
            exports,
            value: Box::new(expr.clone()),
        })
    }

    fn is_repeatable_value(expr: &Expr) -> bool {
        match expr {
            Expr::Ident(_) => true,
            Expr::Lit(lit) => !matches!(lit, Lit::Regex(_)),
            Expr::Unary(unary) if unary.op == UnaryOp::Void => {
                matches!(strip_parens(&unary.arg), Expr::Lit(Lit::Num(_)))
            }
            _ => false,
        }
    }

    /// Values that may be evaluated once into a binding. Creating a function
    /// runs no code. A `require("literal")` runs the provider, which the
    /// existing `exports.name = require(...)` recovery already moves ahead of
    /// the module body (`import_hoisting_eagerness`); the recovered binding
    /// then goes through the same require-to-import path. Nothing proves that
    /// the provider leaves this module's `module.exports` slot untouched.
    fn is_stored_value(expr: &Expr, unresolved_mark: Mark) -> bool {
        match expr {
            Expr::Fn(_) | Expr::Arrow(_) => true,
            Expr::Call(call) => is_require_call(call, unresolved_mark).is_some(),
            _ => false,
        }
    }

    fn assign_item(
        span: Span,
        assign_span: Span,
        left: AssignTarget,
        right: Box<Expr>,
    ) -> ModuleItem {
        ModuleItem::Stmt(Stmt::Expr(ExprStmt {
            span,
            expr: Box::new(Expr::Assign(AssignExpr {
                span: assign_span,
                op: AssignOp::Assign,
                left,
                right,
            })),
        }))
    }

    let parsed: Vec<Option<Chain>> = module
        .body
        .iter()
        .map(|item| parse(item, unresolved_mark))
        .collect();
    if parsed.iter().all(Option::is_none) {
        return None;
    }
    let mut direct_eval = DirectEvalPresence::default();
    module.visit_with(&mut direct_eval);
    if direct_eval.found || super::eval_utils::module_has_with_stmt(module) {
        return None;
    }

    let original_body = module.body.clone();
    let mut used_names = collect_all_identifier_names(module);
    let mut changed = false;
    let mut body = Vec::with_capacity(module.body.len());
    for (item, chain) in std::mem::take(&mut module.body).into_iter().zip(parsed) {
        let Some(chain) = chain else {
            body.push(item);
            continue;
        };
        let repeatable = is_repeatable_value(&chain.value);
        if !repeatable && !is_stored_value(&chain.value, unresolved_mark) {
            body.push(item);
            continue;
        }

        if matches!(chain.head, Head::ModuleExports)
            && chain.exports.iter().any(|(_, _, name)| name == "default")
        {
            // `module.exports = exports.default = value`: emit the mirror pair.
            let [(assign_span, target, _)] = chain.exports.as_slice() else {
                body.push(item);
                continue;
            };
            let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = target else {
                body.push(item);
                continue;
            };
            if !matches!(strip_parens(&member.obj), Expr::Ident(_)) {
                body.push(item);
                continue;
            }
            body.push(assign_item(
                chain.span,
                *assign_span,
                target.clone(),
                chain.value.clone(),
            ));
            body.push(make_module_exports_assign_expr_item(
                chain.span,
                Box::new(Expr::Member(member.clone())),
                unresolved_mark,
            ));
            changed = true;
            continue;
        }

        let stored: Box<Expr> = if repeatable {
            chain.value.clone()
        } else {
            let innermost = &chain.exports.last().expect("chain has exports").2;
            let name = chain
                .exports
                .iter()
                .rev()
                .map(|(_, _, name)| name)
                .find(|name| {
                    name.as_ref() != "default"
                        && is_valid_identifier_name(name)
                        && !is_reserved_binding_name(name)
                        && !used_names.contains(*name)
                })
                .cloned()
                .unwrap_or_else(|| {
                    fresh_prefixed_name(&identifier_base(innermost), &mut used_names)
                });
            used_names.insert(name.clone());
            let binding = fresh_binding_ident(name, DUMMY_SP);
            body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
                span: chain.span,
                ctxt: Default::default(),
                kind: VarDeclKind::Var,
                declare: false,
                decls: vec![VarDeclarator {
                    span: chain.span,
                    name: Pat::Ident(BindingIdent {
                        id: binding.clone(),
                        type_ann: None,
                    }),
                    init: Some(chain.value.clone()),
                    definite: false,
                }],
            })))));
            Box::new(Expr::Ident(binding))
        };

        // Assignment chains write from the inside out.
        for (assign_span, target, _) in chain.exports.iter().rev() {
            body.push(assign_item(
                chain.span,
                *assign_span,
                target.clone(),
                stored.clone(),
            ));
        }
        match chain.head {
            Head::None => {}
            Head::ModuleExports => body.push(make_module_exports_assign_expr_item(
                chain.span,
                stored,
                unresolved_mark,
            )),
            Head::Local(target) => body.push(assign_item(chain.span, chain.span, target, stored)),
        }
        changed = true;
    }
    module.body = body;
    changed.then_some(original_body)
}

/// Split compound export initializers so the normal export classification can
/// handle the extracted assignment:
///
/// - `var value = module.exports = expr` becomes
///   `var value = expr; module.exports = value`
/// - `var value = exports.X = expr` becomes
///   `var value = expr; exports.X = value`
///
/// The default-export form is restricted to a single declarator because moving
/// its export assignment past sibling initializers could change evaluation
/// order. The named-export path retains its existing multi-declarator support.
fn split_compound_exports(module: &mut Module, unresolved_mark: Mark) {
    let mut new_body = Vec::with_capacity(module.body.len());
    for item in std::mem::take(&mut module.body) {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(ref var))) = item else {
            new_body.push(item);
            continue;
        };

        if var.decls.len() == 1 {
            let decl = &var.decls[0];
            if let (Pat::Ident(binding), Some(init)) = (&decl.name, &decl.init) {
                if let Some(real_init) =
                    try_extract_module_exports_assign(init.as_ref(), unresolved_mark)
                {
                    let mut new_var = (**var).clone();
                    new_var.decls[0].init = Some(real_init);
                    new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(new_var)))));
                    new_body.push(make_module_exports_assign_expr_item(
                        var.span,
                        Box::new(Expr::Ident(binding.id.clone())),
                        unresolved_mark,
                    ));
                    continue;
                }
            }
        }

        // The split below copies every declarator, which only a declaration
        // with something to split needs.
        if !var.decls.iter().any(|decl| {
            matches!(decl.name, Pat::Ident(_))
                && decl
                    .init
                    .as_ref()
                    .is_some_and(|init| try_extract_exports_assign(init, unresolved_mark).is_some())
        }) {
            new_body.push(item);
            continue;
        }
        let mut new_decls = Vec::new();
        let mut export_stmts = Vec::new();

        for decl in &var.decls {
            let Pat::Ident(binding) = &decl.name else {
                new_decls.push(decl.clone());
                continue;
            };
            let Some(init) = &decl.init else {
                new_decls.push(decl.clone());
                continue;
            };
            if let Some((export_name, real_init)) =
                try_extract_exports_assign(init, unresolved_mark)
            {
                // var s = expr (stripped of exports.X wrapper)
                new_decls.push(VarDeclarator {
                    init: Some(real_init),
                    ..decl.clone()
                });
                // exports.X = s
                export_stmts.push(Stmt::Expr(swc_core::ecma::ast::ExprStmt {
                    span: var.span,
                    expr: Box::new(Expr::Assign(swc_core::ecma::ast::AssignExpr {
                        span: DUMMY_SP,
                        op: AssignOp::Assign,
                        left: AssignTarget::Simple(SimpleAssignTarget::Member(MemberExpr {
                            span: DUMMY_SP,
                            obj: Box::new(Expr::Ident(make_unresolved_ident(
                                "exports".into(),
                                unresolved_mark,
                            ))),
                            prop: MemberProp::Ident(IdentName::new(export_name, DUMMY_SP)),
                        })),
                        right: Box::new(Expr::Ident(binding.id.clone())),
                    })),
                }));
            } else {
                new_decls.push(decl.clone());
            }
        }

        let mut new_var = (**var).clone();
        new_var.decls = new_decls;
        new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(new_var)))));
        for s in export_stmts {
            new_body.push(ModuleItem::Stmt(s));
        }
    }
    module.body = new_body;
}

fn try_extract_module_exports_assign(expr: &Expr, unresolved_mark: Mark) -> Option<Box<Expr>> {
    let Expr::Assign(assign) = expr else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assign.left else {
        return None;
    };
    is_module_exports_member(member, unresolved_mark).then(|| assign.right.clone())
}

fn make_module_exports_assign_expr_item(
    span: Span,
    expr: Box<Expr>,
    unresolved_mark: Mark,
) -> ModuleItem {
    ModuleItem::Stmt(Stmt::Expr(ExprStmt {
        span,
        expr: Box::new(Expr::Assign(AssignExpr {
            span: DUMMY_SP,
            op: AssignOp::Assign,
            left: AssignTarget::Simple(SimpleAssignTarget::Member(MemberExpr {
                span: DUMMY_SP,
                obj: Box::new(Expr::Ident(make_unresolved_ident(
                    "module".into(),
                    unresolved_mark,
                ))),
                prop: MemberProp::Ident(IdentName::new("exports".into(), DUMMY_SP)),
            })),
            right: expr,
        })),
    }))
}

/// Lower `export const dep = require("dep")` into
/// `const dep = require("dep"); export { dep };` so the normal require
/// classifier can convert the declaration into an import while preserving the
/// exported binding.
fn lower_exported_cjs_requires(module: &mut Module, unresolved_mark: Mark) {
    let mut new_body = Vec::with_capacity(module.body.len());
    for item in std::mem::take(&mut module.body) {
        let ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
            span,
            decl: Decl::Var(var),
        })) = item
        else {
            new_body.push(item);
            continue;
        };

        let has_require_decl = var
            .decls
            .iter()
            .any(|decl| try_classify_cjs_require_declarator(decl, unresolved_mark).is_some());
        if !has_require_decl {
            new_body.push(ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
                span,
                decl: Decl::Var(var),
            })));
            continue;
        }

        let VarDecl {
            span: var_span,
            ctxt,
            kind,
            declare,
            decls,
        } = *var;

        for decl in decls {
            let single_decl = VarDecl {
                span: var_span,
                ctxt,
                kind,
                declare,
                decls: vec![decl.clone()],
            };
            if try_classify_cjs_require_declarator(&decl, unresolved_mark).is_some() {
                let specifiers = export_specifiers_for_pat(&decl.name);
                new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(
                    single_decl,
                )))));
                if !specifiers.is_empty() {
                    new_body.push(ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(
                        NamedExport {
                            span,
                            specifiers,
                            src: None,
                            type_only: false,
                            with: None,
                        },
                    )));
                }
            } else {
                new_body.push(ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
                    span,
                    decl: Decl::Var(Box::new(single_decl)),
                })));
            }
        }
    }
    module.body = new_body;
}

/// Keep writes to a CommonJS require local separate from the immutable ESM
/// import binding that will replace the require declaration. This includes an
/// authored `const`: its later write must keep throwing on that local binding.
///
/// For example, `var dependency = require("dep"); dependency = next` becomes
/// `_dependency = require("dep"); var dependency = _dependency; ...` before
/// classification. The ordinary require conversion then turns only the fresh
/// capture into an import. Object patterns use the same whole-value capture so
/// the original destructuring binding remains local.
fn preserve_written_cjs_require_bindings(module: &mut Module, unresolved_mark: Mark) {
    if !module.body.iter().any(|item| {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
            return false;
        };
        var.decls.len() == 1
            && try_classify_cjs_require_declarator(&var.decls[0], unresolved_mark).is_some()
    }) {
        return;
    }
    let uses = BindingUseIndex::collect(module);
    let mut used_names = collect_all_identifier_names(module);
    let mut new_body = Vec::with_capacity(module.body.len());

    for item in std::mem::take(&mut module.body) {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(mut var))) = item else {
            new_body.push(item);
            continue;
        };

        // A write to a `const` binding is already invalid in the input. Keep
        // that authored local around the synthesized import as well, so the
        // failure remains attached to the original declaration contract.
        if var.decls.len() != 1 {
            new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))));
            continue;
        }

        let declarator = &mut var.decls[0];
        if try_classify_cjs_require_declarator(declarator, unresolved_mark).is_none() {
            new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))));
            continue;
        }

        // A second `var` declaration of the same name is a write too; an
        // import cannot share its name.
        let binding_ids = find_pat_ids(&declarator.name);
        if !binding_ids
            .iter()
            .any(|id| uses.has_direct_write(id) || !uses.has_single_declaration(id))
        {
            new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))));
            continue;
        }

        let Some(init) = declarator.init.take() else {
            new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))));
            continue;
        };
        let Some((base_name, _)) = binding_ids.first() else {
            declarator.init = Some(init);
            new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))));
            continue;
        };

        let import_local =
            fresh_binding_ident(fresh_prefixed_name(base_name, &mut used_names), DUMMY_SP);
        declarator.init = Some(Box::new(Expr::Ident(import_local.clone())));

        let capture = VarDecl {
            span: var.span,
            ctxt: var.ctxt,
            kind: var.kind,
            declare: false,
            decls: vec![VarDeclarator {
                span: declarator.span,
                name: Pat::Ident(BindingIdent {
                    id: import_local,
                    type_ann: None,
                }),
                init: Some(init),
                definite: false,
            }],
        };
        new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(capture)))));
        new_body.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))));
    }

    module.body = new_body;
}

fn export_specifiers_for_pat(pat: &Pat) -> Vec<ExportSpecifier> {
    find_pat_ids(pat)
        .into_iter()
        .map(|(sym, ctxt)| {
            ExportSpecifier::Named(ExportNamedSpecifier {
                span: DUMMY_SP,
                orig: ModuleExportName::Ident(Ident::new(sym, DUMMY_SP, ctxt)),
                exported: None,
                is_type_only: false,
            })
        })
        .collect()
}

/// Extract `exports.X` from `exports.X = expr`, returning `(X, expr)`.
fn try_extract_exports_assign(expr: &Expr, unresolved_mark: Mark) -> Option<(Atom, Box<Expr>)> {
    let Expr::Assign(assign) = expr else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assign.left else {
        return None;
    };
    let Expr::Ident(obj_id) = member.obj.as_ref() else {
        return None;
    };
    if !is_unresolved_ident(obj_id, "exports", unresolved_mark) {
        return None;
    }
    let prop_name = static_member_name(&member.prop)?;
    Some((prop_name, assign.right.clone()))
}

/// Try to classify as a CJS export statement
fn try_classify_cjs_export(
    stmt: &Stmt,
    unresolved_mark: Mark,
    require_bindings: &HashMap<BindingId, String>,
    whole_value_sources: &HashMap<String, Vec<Atom>>,
) -> Option<CjsExportKind> {
    let Stmt::Expr(expr_stmt) = stmt else {
        return None;
    };
    if let Some(kind) = try_classify_define_property_export(
        expr_stmt.expr.as_ref(),
        unresolved_mark,
        require_bindings,
        whole_value_sources,
    ) {
        return Some(kind);
    }

    let Expr::Assign(assign) = expr_stmt.expr.as_ref() else {
        return None;
    };

    // Must be simple `=` assignment (not +=, etc.)
    if assign.op != AssignOp::Assign {
        return None;
    }

    let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assign.left else {
        return None;
    };

    // Check if obj is `module.exports` or `exports`.
    if is_cjs_export_object_expr(&member.obj, unresolved_mark) {
        if let Some(prop) = static_member_name(&member.prop) {
            if prop.as_ref() == "default" {
                // module.exports.default = module.exports → self-ref
                if is_module_exports_expr(&assign.right, unresolved_mark) {
                    return Some(CjsExportKind::SelfRef);
                }
                return Some(CjsExportKind::NamedDefault {
                    expr: assign.right.clone(),
                });
            }
            // `exports.__proto__ = value` triggers the prototype setter and
            // creates no own property, so an `export const __proto__` both
            // fabricates an export and erases the prototype change. Keep the
            // assignment as an honest CommonJS residual.
            if is_prototype_mutating_member_name(prop.as_ref()) {
                return None;
            }
            let is_void = is_void_or_undefined(&assign.right, unresolved_mark);
            return Some(CjsExportKind::Named {
                name: prop,
                expr: assign.right.clone(),
                is_void,
                is_live: false,
            });
        }
        // bracket notation on module.exports — skip
        return None;
    }

    // Check if member is exactly `module.exports` (obj=module, prop=exports)
    if let Expr::Ident(obj_id) = member.obj.as_ref() {
        if is_unresolved_ident(obj_id, "module", unresolved_mark) {
            if let MemberProp::Ident(IdentName { sym, .. }) = &member.prop {
                if sym.as_ref() == "exports" {
                    // module.exports = expr (module.exports as an assignment target)
                    return Some(CjsExportKind::ModuleExportsDefault {
                        expr: assign.right.clone(),
                    });
                }
            }
            // module["exports"] = expr — skip (bracket notation)
            return None;
        }
    }

    None
}

fn try_classify_define_property_export(
    expr: &Expr,
    unresolved_mark: Mark,
    require_bindings: &HashMap<BindingId, String>,
    whole_value_sources: &HashMap<String, Vec<Atom>>,
) -> Option<CjsExportKind> {
    let Expr::Call(call) = expr else {
        return None;
    };
    if !is_object_define_property_global_call(call, unresolved_mark) || call.args.len() != 3 {
        return None;
    }
    if !is_cjs_export_object_expr(call.args[0].expr.as_ref(), unresolved_mark) {
        return None;
    }
    if is_esmodule_name_arg(call.args[1].expr.as_ref())
        && is_esmodule_descriptor(call.args[2].expr.as_ref())
    {
        return Some(CjsExportKind::EsModuleFlag);
    }

    let export_name = literal_export_name_arg(call.args[1].expr.as_ref())?;
    if let Some(ident) =
        extract_define_property_getter_ident(call.args[2].expr.as_ref(), unresolved_mark)
    {
        return Some(CjsExportKind::Named {
            name: export_name,
            expr: Box::new(Expr::Ident(ident)),
            is_void: false,
            is_live: true,
        });
    }

    let (base, imported) = extract_define_property_getter_member(call.args[2].expr.as_ref())?;
    let binding = (base.sym.clone(), base.ctxt);
    let source = require_bindings.get(&binding)?.clone();
    // A whole-value provider exports by name only the names it adds to its
    // value; any other member, `default` included, is a member of its
    // default import, which no live ES form reads. The getter stays.
    if whole_value_sources
        .get(&source)
        .is_some_and(|added| !added.contains(&imported))
    {
        return None;
    }
    Some(CjsExportKind::ReExport {
        name: export_name,
        imported,
        source,
        binding,
    })
}

/// Try to classify as a CJS require statement
fn try_classify_cjs_require(stmt: &Stmt, unresolved_mark: Mark) -> Option<CjsRequireKind> {
    match stmt {
        // Bare require: require('foo');
        Stmt::Expr(expr_stmt) => {
            if let Expr::Call(call) = expr_stmt.expr.as_ref() {
                if let Some(source) = is_require_call(call, unresolved_mark) {
                    return Some(CjsRequireKind::Bare { source });
                }
            }
            None
        }
        // var ... = require(...)[...]
        Stmt::Decl(Decl::Var(var)) => {
            // Must be a single declarator
            if var.decls.len() != 1 {
                return None;
            }
            try_classify_cjs_require_declarator(&var.decls[0], unresolved_mark)
        }
        _ => None,
    }
}

fn try_classify_cjs_require_declarator(
    decl: &VarDeclarator,
    unresolved_mark: Mark,
) -> Option<CjsRequireKind> {
    let Some(init) = &decl.init else { return None };

    match &decl.name {
        Pat::Ident(binding) => {
            let local = binding.id.clone();
            // var foo = require('bar')
            if let Expr::Call(call) = init.as_ref() {
                if let Some(source) = is_require_call(call, unresolved_mark) {
                    return Some(CjsRequireKind::Default {
                        local,
                        source,
                        call: call.span,
                    });
                }
            }
            // var foo = require('bar').baz or require('bar').default
            if let Expr::Member(member) = init.as_ref() {
                if let Expr::Call(call) = member.obj.as_ref() {
                    if let Some(source) = is_require_call(call, unresolved_mark) {
                        if let Some(prop) = is_ident_prop(&member.prop) {
                            if prop.as_ref() == "default" {
                                return Some(CjsRequireKind::DefaultProp {
                                    local,
                                    source,
                                    call: call.span,
                                });
                            } else {
                                return Some(CjsRequireKind::NamedProp {
                                    prop,
                                    local,
                                    source,
                                    call: call.span,
                                });
                            }
                        }
                        // Invalid ident prop or bracket notation → skip
                        return None;
                    }
                }
            }
            None
        }
        Pat::Object(obj_pat) => {
            // var { a, b: c } = require('foo')
            if let Expr::Call(call) = init.as_ref() {
                if let Some(source) = is_require_call(call, unresolved_mark) {
                    let mut specifiers: Vec<(Atom, Ident)> = Vec::new();
                    for prop in &obj_pat.props {
                        match prop {
                            ObjectPatProp::KeyValue(kv) => {
                                // { b: c } → import { b as c }
                                let imported = match &kv.key {
                                    swc_core::ecma::ast::PropName::Ident(i) => i.sym.clone(),
                                    swc_core::ecma::ast::PropName::Str(s) => {
                                        Atom::from(s.value.as_str().unwrap_or(""))
                                    }
                                    _ => return None,
                                };
                                let local = extract_binding_ident(&kv.value)?;
                                specifiers.push((imported, local));
                            }
                            ObjectPatProp::Assign(a) => {
                                // { foo } → import { foo }
                                let ident = a.key.id.clone();
                                let name = ident.sym.clone();
                                specifiers.push((name, ident));
                            }
                            ObjectPatProp::Rest(_) => {
                                // rest spread — skip transformation
                                return None;
                            }
                        }
                    }
                    // var {} = require('foo') binds nothing but still loads
                    if specifiers.is_empty() {
                        return Some(CjsRequireKind::Bare { source });
                    }
                    return Some(CjsRequireKind::Named {
                        specifiers,
                        source,
                        call: call.span,
                    });
                }
            }
            // var { bar } = require('foo').baz — complex, skip
            None
        }
        _ => None,
    }
}

fn extract_binding_ident(pat: &Pat) -> Option<Ident> {
    match pat {
        Pat::Ident(bi) => Some(bi.id.clone()),
        Pat::Assign(a) => extract_binding_ident(&a.left),
        _ => None,
    }
}

// ============================================================
// Helper functions
// ============================================================

/// Check if call is `require('...')` and return the source string
fn is_require_call(call: &CallExpr, unresolved_mark: Mark) -> Option<String> {
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let Expr::Ident(id) = callee.as_ref() else {
        return None;
    };
    if !is_unresolved_ident(id, "require", unresolved_mark) {
        return None;
    }
    if call.args.len() != 1 {
        return None;
    }
    let arg = &call.args[0];
    if arg.spread.is_some() {
        return None;
    }
    if let Expr::Lit(Lit::Str(s)) = arg.expr.as_ref() {
        Some(s.value.as_str().unwrap_or("").to_string())
    } else {
        None
    }
}

/// Check if prop is an identifier (dot notation) and return name
/// Also accepts computed access with a valid JS identifier string literal
fn is_ident_prop(prop: &MemberProp) -> Option<Atom> {
    match prop {
        MemberProp::Ident(ident_name) => Some(ident_name.sym.clone()),
        MemberProp::Computed(computed) => {
            if let Expr::Lit(Lit::Str(s)) = computed.expr.as_ref() {
                let s_str = s.value.as_str()?;
                if is_valid_js_ident(s_str) {
                    Some(Atom::from(s_str))
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Check if expr is `void <literal>` or `undefined`. `void f()` still calls
/// `f`, so it is not a placeholder.
fn is_void_or_undefined(expr: &Expr, unresolved_mark: Mark) -> bool {
    is_undefined_value(expr, unresolved_mark, VoidArg::Literal)
}

/// Check if expr is `module.exports`
fn is_module_exports_expr(expr: &Expr, unresolved_mark: Mark) -> bool {
    if let Expr::Member(MemberExpr { obj, prop, .. }) = expr {
        if let Expr::Ident(id) = obj.as_ref() {
            if is_unresolved_ident(id, "module", unresolved_mark) {
                if let MemberProp::Ident(IdentName { sym, .. }) = prop {
                    return sym.as_ref() == "exports";
                }
            }
        }
    }
    false
}

fn is_cjs_export_object_expr(expr: &Expr, unresolved_mark: Mark) -> bool {
    let expr = strip_parens(expr);
    if is_module_exports_expr(expr, unresolved_mark) {
        return true;
    }
    let Expr::Ident(id) = expr else {
        return false;
    };
    is_unresolved_ident(id, "exports", unresolved_mark)
}

fn is_object_define_property_global_call(call: &CallExpr, unresolved_mark: Mark) -> bool {
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    is_unresolved_member_expr(callee.as_ref(), "Object", "defineProperty", unresolved_mark)
}

fn is_esmodule_name_arg(expr: &Expr) -> bool {
    matches!(strip_parens(expr), Expr::Lit(Lit::Str(str)) if str.value.as_str() == Some("__esModule"))
}

/// The export name of a getter definition. Any string works: a getter only
/// becomes a live export or a re-export, whose specifier can quote it.
fn literal_export_name_arg(expr: &Expr) -> Option<Atom> {
    let Expr::Lit(Lit::Str(str)) = strip_parens(expr) else {
        return None;
    };
    Some(str.value.as_str()?.into())
}

/// An export specifier name, quoted when it is not an identifier name.
fn export_specifier_name(name: Atom) -> ModuleExportName {
    if is_valid_js_ident(name.as_ref()) {
        ModuleExportName::Ident(make_name_ident(name))
    } else {
        ModuleExportName::Str(make_str(name.as_ref()))
    }
}

fn is_esmodule_descriptor(expr: &Expr) -> bool {
    let Expr::Object(object) = strip_parens(expr) else {
        return false;
    };
    let mut has_value_true = false;
    for prop in &object.props {
        let PropOrSpread::Prop(prop) = prop else {
            return false;
        };
        let Prop::KeyValue(entry) = prop.as_ref() else {
            return false;
        };
        let Some(name) = prop_name_as_atom(&entry.key) else {
            return false;
        };
        match name.as_ref() {
            "value" => {
                if !matches!(entry.value.as_ref(), Expr::Lit(Lit::Bool(value)) if value.value) {
                    return false;
                }
                has_value_true = true;
            }
            "enumerable" | "configurable" | "writable" => {
                if !matches!(entry.value.as_ref(), Expr::Lit(Lit::Bool(_))) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    has_value_true
}

fn extract_define_property_getter_ident(expr: &Expr, unresolved_mark: Mark) -> Option<Ident> {
    let expr = extract_define_property_getter_expr(expr)?;
    let Expr::Ident(ident) = expr.as_ref() else {
        return None;
    };
    if ident.ctxt.outer() == unresolved_mark {
        return None;
    }
    Some(ident.clone())
}

fn extract_define_property_getter_member(expr: &Expr) -> Option<(Ident, Atom)> {
    let expr = extract_define_property_getter_expr(expr)?;
    let Expr::Member(member) = strip_parens(&expr) else {
        return None;
    };
    let Expr::Ident(base) = strip_parens(&member.obj) else {
        return None;
    };
    Some((base.clone(), static_member_name(&member.prop)?))
}

/// The value the getter of an export descriptor returns. A setter is allowed
/// when it writes the binding the getter returns (Parcel's
/// `set: (v) => (add = v)`): only code outside the module calls it
/// (`exports_object_closed_to_consumers`), and the binding stays live.
fn extract_define_property_getter_expr(expr: &Expr) -> Option<Box<Expr>> {
    let Expr::Object(object) = strip_parens(expr) else {
        return None;
    };
    let mut has_enumerable_true = false;
    let mut has_enumerable = false;
    let mut has_configurable = false;
    let mut getter_expr = None;
    let mut setter_target = None;

    for prop in &object.props {
        let PropOrSpread::Prop(prop) = prop else {
            return None;
        };
        match prop.as_ref() {
            Prop::KeyValue(entry) => match prop_name_as_atom(&entry.key).as_deref() {
                Some("enumerable") => {
                    if has_enumerable || !matches!(entry.value.as_ref(), Expr::Lit(Lit::Bool(_))) {
                        return None;
                    }
                    has_enumerable = true;
                    has_enumerable_true =
                        matches!(entry.value.as_ref(), Expr::Lit(Lit::Bool(value)) if value.value);
                }
                Some("get") => {
                    if getter_expr.is_some() {
                        return None;
                    }
                    getter_expr = Some(extract_getter_expr_return_expr(entry.value.as_ref())?);
                }
                Some("configurable") => {
                    if has_configurable {
                        return None;
                    }
                    if !matches!(entry.value.as_ref(), Expr::Lit(Lit::Bool(_))) {
                        return None;
                    }
                    has_configurable = true;
                }
                Some("set") if setter_target.is_none() => {
                    setter_target = Some(extract_setter_target(&entry.value)?);
                }
                _ => return None,
            },
            Prop::Method(method) => {
                if matches!(prop_name_as_atom(&method.key).as_deref(), Some("get")) {
                    if getter_expr.is_some() {
                        return None;
                    }
                    if !method.function.params.is_empty()
                        || method.function.is_async
                        || method.function.is_generator
                    {
                        return None;
                    }
                    getter_expr = Some(extract_single_return_expr(method.function.body.as_ref()?)?);
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }

    if let Some(target) = &setter_target {
        if !matches!(getter_expr.as_deref().map(strip_parens), Some(Expr::Ident(binding))
            if same_ident(binding, target))
        {
            return None;
        }
    }
    has_enumerable_true.then_some(getter_expr).flatten()
}

/// Whether a property descriptor literal has a `set` entry.
fn descriptor_has_setter(expr: &Expr) -> bool {
    matches!(strip_parens(expr), Expr::Object(object) if object.props.iter().any(|prop| {
        matches!(prop, PropOrSpread::Prop(prop) if matches!(prop.as_ref(), Prop::KeyValue(entry)
            if prop_name_as_atom(&entry.key).as_deref() == Some("set")))
    }))
}

/// The binding a setter function assigns its argument to, when it does
/// nothing else: `(v) => (add = v)` or `function (v) { add = v; }`.
fn extract_setter_target(expr: &Expr) -> Option<Ident> {
    let (param, body) = match strip_parens(expr) {
        Expr::Arrow(arrow) if !arrow.is_async && !arrow.is_generator => {
            let [Pat::Ident(param)] = arrow.params.as_slice() else {
                return None;
            };
            let body = match arrow.body.as_ref() {
                ArrowFunctionBody::Expr(expr) => expr.as_ref(),
                ArrowFunctionBody::FunctionBody(body) => single_effect(&body.stmts)?,
            };
            (&param.id, body)
        }
        Expr::Fn(fn_expr) if !fn_expr.function.is_async && !fn_expr.function.is_generator => {
            let function = &fn_expr.function;
            let [param] = function.params.as_slice() else {
                return None;
            };
            let Pat::Ident(param) = &param.pat else {
                return None;
            };
            (&param.id, single_effect(&function.body.as_ref()?.stmts)?)
        }
        _ => return None,
    };
    let Expr::Assign(assign) = strip_parens(body) else {
        return None;
    };
    let AssignTarget::Simple(SimpleAssignTarget::Ident(target)) = &assign.left else {
        return None;
    };
    (assign.op == AssignOp::Assign
        && !same_ident(&target.id, param)
        && matches!(strip_parens(&assign.right), Expr::Ident(value) if same_ident(value, param)))
    .then(|| target.id.clone())
}

/// The expression of a body that is one expression or `return` statement.
fn single_effect(stmts: &[Stmt]) -> Option<&Expr> {
    match stmts {
        [Stmt::Expr(ExprStmt { expr, .. })]
        | [Stmt::Return(ReturnStmt {
            arg: Some(expr), ..
        })] => Some(expr),
        _ => None,
    }
}

fn is_undefined_ident(id: &Ident, unresolved_mark: Mark) -> bool {
    is_unresolved_ident(id, "undefined", unresolved_mark)
}

/// Check if a string is a valid JS identifier
fn is_valid_js_ident(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut chars = s.chars();
    let first = chars.next().unwrap();
    if !first.is_alphabetic() && first != '_' && first != '$' {
        return false;
    }
    chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

fn make_str(value: &str) -> Str {
    Str {
        span: DUMMY_SP,
        value: value.into(),
        raw: None,
    }
}

/// An identifier that names something but binds nothing: the `imported` or
/// `exported` half of a specifier. Not a reference, so it carries no context.
fn make_name_ident(sym: Atom) -> Ident {
    Ident::new_no_ctxt(sym, DUMMY_SP)
}

fn make_unresolved_ident(sym: Atom, unresolved_mark: Mark) -> Ident {
    Ident::new(
        sym,
        DUMMY_SP,
        SyntaxContext::empty().apply_mark(unresolved_mark),
    )
}

/// Extract the span from a ModuleItem. Returns DUMMY_SP for items without
/// a meaningful span (e.g. synthesized items).
fn module_item_span(item: &ModuleItem) -> Span {
    match item {
        ModuleItem::Stmt(stmt) => match stmt {
            Stmt::Expr(expr_stmt) => expr_stmt.span,
            Stmt::Decl(Decl::Var(var)) => var.span,
            Stmt::Decl(Decl::Fn(f)) => f.function.span,
            _ => DUMMY_SP,
        },
        ModuleItem::ModuleDecl(decl) => match decl {
            ModuleDecl::Import(i) => i.span,
            ModuleDecl::ExportDecl(e) => e.span,
            ModuleDecl::ExportNamed(e) => e.span,
            ModuleDecl::ExportDefaultExpr(e) => e.span,
            ModuleDecl::ExportDefaultDecl(e) => e.span,
            ModuleDecl::ExportAll(e) => e.span,
            _ => DUMMY_SP,
        },
    }
}

fn wtf8_to_string(value: &swc_core::atoms::Wtf8Atom) -> String {
    value.as_str().unwrap_or("").to_string()
}

fn collect_all_declared_names(module: &Module) -> HashSet<Atom> {
    struct Collector {
        names: HashSet<Atom>,
    }

    impl Visit for Collector {
        fn visit_pat(&mut self, pat: &Pat) {
            collect_pat_names(pat, &mut self.names);
            pat.visit_children_with(self);
        }

        fn visit_import_decl(&mut self, import: &ImportDecl) {
            for spec in &import.specifiers {
                match spec {
                    ImportSpecifier::Named(named) => {
                        self.names.insert(named.local.sym.clone());
                    }
                    ImportSpecifier::Default(default) => {
                        self.names.insert(default.local.sym.clone());
                    }
                    ImportSpecifier::Namespace(namespace) => {
                        self.names.insert(namespace.local.sym.clone());
                    }
                }
            }
        }

        fn visit_decl(&mut self, decl: &Decl) {
            match decl {
                Decl::Fn(function) => {
                    self.names.insert(function.ident.sym.clone());
                    function.function.visit_with(self);
                }
                Decl::Class(class) => {
                    self.names.insert(class.ident.sym.clone());
                    class.class.visit_with(self);
                }
                _ => decl.visit_children_with(self),
            }
        }
    }

    let mut collector = Collector {
        names: collect_module_names(module),
    };
    module.visit_with(&mut collector);
    collector.names
}

fn collect_all_identifier_names(module: &Module) -> HashSet<Atom> {
    struct Collector {
        names: HashSet<Atom>,
    }

    impl Visit for Collector {
        fn visit_ident(&mut self, ident: &Ident) {
            self.names.insert(ident.sym.clone());
        }
    }

    let mut collector = Collector {
        names: HashSet::default(),
    };
    module.visit_with(&mut collector);
    collector.names
}

fn collect_conflicting_import_renames(
    items: &[ModuleItem],
    conflicts: &HashSet<Atom>,
    used_names: &mut HashSet<Atom>,
    renames: &mut Vec<BindingRename>,
) {
    for item in items {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        for spec in &import.specifiers {
            let local = match spec {
                ImportSpecifier::Named(named) => &named.local,
                ImportSpecifier::Default(default) => &default.local,
                ImportSpecifier::Namespace(namespace) => &namespace.local,
            };
            collect_conflicting_ident_rename(local, conflicts, used_names, renames);
        }
    }
}

fn collect_conflicting_decl_renames(
    decl: &Decl,
    conflicts: &HashSet<Atom>,
    used_names: &mut HashSet<Atom>,
    renames: &mut Vec<BindingRename>,
) {
    match decl {
        Decl::Var(var) => {
            for d in &var.decls {
                collect_conflicting_pat_renames(&d.name, conflicts, used_names, renames);
            }
        }
        Decl::Fn(f) => collect_conflicting_ident_rename(&f.ident, conflicts, used_names, renames),
        Decl::Class(c) => {
            collect_conflicting_ident_rename(&c.ident, conflicts, used_names, renames)
        }
        _ => {}
    }
}

/// A `var` nested in a module-level loop head, block, `if`, `try`, `switch`,
/// or label still binds at module scope, so it collides with an export name
/// exactly like a top-level declaration. Stop at function, arrow, and class
/// boundaries: their `var` declarations belong to another scope (a class
/// static block's vars are local to the block).
fn for_each_nested_module_var_pat(stmt: &Stmt, on_pat: &mut dyn FnMut(&Pat)) {
    struct Collector<'a> {
        on_pat: &'a mut dyn FnMut(&Pat),
    }

    impl Visit for Collector<'_> {
        fn visit_var_decl(&mut self, var: &VarDecl) {
            if var.kind == VarDeclKind::Var {
                for declarator in &var.decls {
                    (self.on_pat)(&declarator.name);
                }
            }
            var.visit_children_with(self);
        }

        fn visit_function(&mut self, _: &Function) {}

        fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}

        fn visit_class(&mut self, _: &swc_core::ecma::ast::Class) {}
    }

    stmt.visit_with(&mut Collector { on_pat });
}

fn collect_conflicting_pat_renames(
    pat: &Pat,
    conflicts: &HashSet<Atom>,
    used_names: &mut HashSet<Atom>,
    renames: &mut Vec<BindingRename>,
) {
    match pat {
        Pat::Ident(id) => collect_conflicting_ident_rename(&id.id, conflicts, used_names, renames),
        Pat::Array(arr) => {
            for p in arr.elems.iter().flatten() {
                collect_conflicting_pat_renames(p, conflicts, used_names, renames);
            }
        }
        Pat::Object(obj) => {
            for prop in &obj.props {
                match prop {
                    ObjectPatProp::KeyValue(kv) => {
                        collect_conflicting_pat_renames(&kv.value, conflicts, used_names, renames);
                    }
                    ObjectPatProp::Assign(a) => {
                        collect_conflicting_ident_rename(&a.key.id, conflicts, used_names, renames);
                    }
                    ObjectPatProp::Rest(r) => {
                        collect_conflicting_pat_renames(&r.arg, conflicts, used_names, renames);
                    }
                }
            }
        }
        Pat::Assign(a) => collect_conflicting_pat_renames(&a.left, conflicts, used_names, renames),
        Pat::Rest(r) => collect_conflicting_pat_renames(&r.arg, conflicts, used_names, renames),
        _ => {}
    }
}

fn collect_conflicting_ident_rename(
    ident: &Ident,
    conflicts: &HashSet<Atom>,
    used_names: &mut HashSet<Atom>,
    renames: &mut Vec<BindingRename>,
) {
    if !conflicts.contains(&ident.sym) {
        return;
    }
    let old = (ident.sym.clone(), ident.ctxt);
    // A `var` binding may be declared more than once; rename it once.
    if renames.iter().any(|rename| rename.old == old) {
        return;
    }
    let new = fresh_prefixed_name(&ident.sym, used_names);
    renames.push(BindingRename { old, new });
}

fn fresh_prefixed_name(name: &Atom, used_names: &mut HashSet<Atom>) -> Atom {
    let base = format!("_{name}");
    let atom = Atom::from(base);
    if used_names.insert(atom.clone()) {
        return atom;
    }

    let mut index = 2usize;
    loop {
        let candidate = Atom::from(format!("_{name}_{index}"));
        if used_names.insert(candidate.clone()) {
            return candidate;
        }
        index += 1;
    }
}

fn rename_export_kind(kind: &mut CjsExportKind, renames: &[BindingRename]) {
    match kind {
        CjsExportKind::ModuleExportsDefault { expr }
        | CjsExportKind::Named { expr, .. }
        | CjsExportKind::NamedDefault { expr } => {
            rename_bindings(expr.as_mut(), renames);
        }
        CjsExportKind::EsModuleFlag
        | CjsExportKind::ReExport { .. }
        | CjsExportKind::DefaultMirror
        | CjsExportKind::SelfRef => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unpack's plan tells consumers that a module stays CommonJS when
    /// [`keeps_whole_value_commonjs`] holds; `UnEsm` must then leave it
    /// CommonJS, and a module outside the class may still convert.
    #[test]
    fn whole_value_prediction_agrees_with_the_conversion() {
        let run = |source: &str| -> (bool, bool) {
            swc_core::common::GLOBALS.set(&Default::default(), || {
                let mut module =
                    crate::unpacker::parse_es_module(source, "provider.js", Default::default())
                        .unwrap();
                let unresolved_mark = Mark::new();
                module.visit_mut_with(&mut swc_core::ecma::transforms::base::resolver(
                    unresolved_mark,
                    Mark::new(),
                    false,
                ));
                let predicted = keeps_whole_value_commonjs(&module, unresolved_mark);
                module.visit_mut_with(&mut UnEsm::new(unresolved_mark, RewriteLevel::Standard));
                (predicted, has_module_decl(&module))
            })
        };
        for source in [
            "var p = require('./p'); if (c) { module.exports = p.a; } else { module.exports = 1; }",
            "if (c) module.exports = f; module.exports.tag = 1;",
            "var p = require('./p'); c ? module.exports = p.a : module.exports = {}; exports.x = 1;",
            "var p = require('./p'); c && (module.exports = p.a);",
            "for (var k in o) { module.exports = o[k]; } exports.y = 2;",
            "try { module.exports = require('./native'); } catch (e) { module.exports = {}; }",
            "switch (m) { case 1: module.exports = 1; break; default: module.exports = 2; }",
            // Function bodies: an IIFE, a function called at the top level,
            // and one called only later.
            "var p = require('./p'); (function () { module.exports = p.a; })();",
            "var p = require('./p'); (function () { var v = p.a; module.exports = v; }).call(this);",
            "function install(v) { module.exports = v; } install(require('./p').a);",
            "exports.install = function () { module.exports = api; }; exports.x = 1;",
        ] {
            assert_eq!(run(source), (true, false), "{source}");
        }
        for source in [
            // A top-level assignment, a value read from `exports`, a literal
            // branch, a body that only returns, an arrow's expression body,
            // a lazy default helper, and a webpack harmony module are
            // outside the class.
            "var p = require('./p'); module.exports = p.a;",
            "(function () { return module.exports = f; })();",
            "(() => module.exports = f)();",
            "function helper(v) { module.exports = helper = g; module.exports.default = module.exports; return helper(v); } module.exports = helper; module.exports.default = module.exports;",
            "function sp(o, p) { return module.exports = sp = Object.setPrototypeOf || f, module.exports.__esModule = true, module.exports.default = module.exports, sp(o, p); } module.exports = sp, module.exports.__esModule = true, module.exports.default = module.exports;",
            "require.r(exports); function later() { module.exports = f; }",
            "exports.default = 1; if (exports.default) { module.exports = exports.default; }",
            "exports.a = 1; 0 && (module.exports = { a });",
            "import x from './x'; if (c) { module.exports = x; }",
        ] {
            assert!(!run(source).0, "{source}");
        }
    }

    #[test]
    fn unmatched_commonjs_prepasses_do_not_build_binding_use_indexes() {
        let (_, spans) = crate::test_tracing::record_spans(|| {
            swc_core::common::GLOBALS.set(&Default::default(), || {
                let mut module = crate::unpacker::parse_es_module(
                    "import { value } from 'source'; var copy = value; \
                     function nested(require) { var local = require('other'); return local; } \
                     var ordinary = makeValue(); use(copy, ordinary, nested);",
                    "no-commonjs-candidate.js",
                    Default::default(),
                )
                .unwrap();
                let unresolved_mark = Mark::new();
                module.visit_mut_with(&mut swc_core::ecma::transforms::base::resolver(
                    unresolved_mark,
                    Mark::new(),
                    false,
                ));
                let original = module.clone();
                rewrite_commonjs_export_stars(&mut module, unresolved_mark, |_| false);
                preserve_written_cjs_require_bindings(&mut module, unresolved_mark);
                assert!(
                    collect_default_only_inline_interop_bindings(&module, unresolved_mark)
                        .is_empty()
                );
                assert_eq!(module, original);
                module.visit_mut_with(&mut UnEsm::new(unresolved_mark, RewriteLevel::Standard));
                assert_eq!(module, original);
            });
        });
        assert!(
            !spans.iter().any(|name| name == "binding_use_index"),
            "a module without a candidate must not pay for full binding analysis: {spans:?}"
        );
    }

    /// Runs `UnEsm` on `source` and returns, per import local, its tag:
    /// the sources of the requires it came from (`merged` for a specifier
    /// the input wrote), next to each require's source by its call key.
    fn import_tags_of(source: &str) -> Vec<(String, String)> {
        swc_core::common::GLOBALS.set(&Default::default(), || {
            let mut module =
                crate::unpacker::parse_es_module(source, "consumer.js", Default::default())
                    .unwrap();
            let unresolved_mark = Mark::new();
            module.visit_mut_with(&mut swc_core::ecma::transforms::base::resolver(
                unresolved_mark,
                Mark::new(),
                false,
            ));
            let edges = crate::require_edges::RequireEdges::collect(&module, unresolved_mark);
            let mut rule = UnEsm::new(unresolved_mark, RewriteLevel::Standard);
            module.visit_mut_with(&mut rule);
            let tags = rule.take_import_tags();
            let mut out = Vec::new();
            for item in &module.body {
                let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
                    continue;
                };
                for specifier in &import.specifiers {
                    let local = binding_id(match specifier {
                        ImportSpecifier::Default(default) => &default.local,
                        ImportSpecifier::Named(named) => &named.local,
                        ImportSpecifier::Namespace(namespace) => &namespace.local,
                    });
                    let tag = if tags.is_tagged(&local) {
                        tags.edges_of(&local)
                            .iter()
                            .map(|key| edges.get(*key).unwrap().source.to_string())
                            .collect::<Vec<_>>()
                            .join(",")
                    } else if tags.is_synthesized(&local) {
                        "merged".to_string()
                    } else {
                        "untagged".to_string()
                    };
                    out.push((local.0.to_string(), tag));
                }
            }
            out.sort();
            out
        })
    }

    #[test]
    fn import_tags_name_the_require_each_import_local_came_from() {
        let tags = import_tags_of(
            r#"import { authored } from "./alpha.js";
import * as spaced from "./beta.js";
var alpha = require("./alpha.js");
var { beta, gamma: delta } = require("./beta.js");
var epsilon = require("./epsilon.js").zeta;
use(authored, spaced, alpha, beta, delta, epsilon);"#,
        );
        let expect = |local: &str, tag: &str| (local.to_string(), tag.to_string());
        assert_eq!(
            tags,
            vec![
                expect("alpha", "./alpha.js"),
                expect("authored", "merged"),
                expect("beta", "./beta.js"),
                expect("delta", "./beta.js"),
                expect("epsilon", "./epsilon.js"),
                expect("spaced", "untagged"),
            ]
        );
    }

    #[test]
    fn import_tags_follow_a_collision_rename() {
        // The export name `alpha` wins, so the import local is renamed.
        let tags = import_tags_of(
            r#"var alpha = require("./alpha.js");
exports.alpha = alpha.value + 1;"#,
        );
        assert_eq!(tags.len(), 1);
        assert_ne!(tags[0].0, "alpha");
        assert_eq!(tags[0].1, "./alpha.js");
    }

    #[test]
    fn import_tags_are_dropped_when_the_module_stays_commonjs() {
        let tags = import_tags_of(
            r#"var alpha = require("./alpha.js");
function later() { return require("./beta.js"); }
exports.value = alpha.value;"#,
        );
        assert_eq!(tags, vec![]);
    }

    #[test]
    fn default_import_fallback_uses_delimited_suffixes() {
        let mut used_names = HashSet::default();

        assert_eq!(fresh_default_import_name(&mut used_names), "defaultExport");
        assert_eq!(
            fresh_default_import_name(&mut used_names),
            "defaultExport_1"
        );
        assert_eq!(
            fresh_default_import_name(&mut used_names),
            "defaultExport_2"
        );
    }

    #[test]
    fn prefixed_name_uses_delimited_suffix() {
        let mut used_names = HashSet::from_iter([Atom::from("_value")]);

        assert_eq!(
            fresh_prefixed_name(&Atom::from("value"), &mut used_names),
            "_value_2"
        );
    }

    #[test]
    fn get_or_insert_records_source_order_once() {
        let mut order = Vec::new();
        let mut map = HashMap::default();

        get_or_insert(&mut order, &mut map, "react".to_string());
        get_or_insert(&mut order, &mut map, "react".to_string());
        get_or_insert(&mut order, &mut map, "lodash".to_string());

        assert_eq!(order, vec!["react", "lodash"]);
        assert!(map.contains_key("react"));
        assert!(map.contains_key("lodash"));
    }
}
