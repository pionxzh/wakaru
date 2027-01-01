use crate::collections::{HashMap, HashSet};
use anyhow::{anyhow, bail, Result};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use swc_core::common::{sync::Lrc, Mark, SourceMap, GLOBALS};
use swc_core::ecma::ast::Module;
use swc_core::ecma::transforms::base::resolver;
use swc_core::ecma::visit::VisitMutWith;

use super::io::{apply_fixer, parse_js, print_js};
use super::types::{
    DecompileOptions, ModuleProvenance, PreparedInputId, PreparedUnpackOutput, UnpackInput,
    UnpackOutput, UnpackWarning, UnpackWarningKind,
};
#[cfg(test)]
use super::unpack_cycles::{collect_import_cycle_warnings, scan_local_import_dependencies};
use super::{DriverError, DriverErrorKind, DriverResult};
use crate::facts::ModuleFactsMap;
use crate::require_edges::ImportTags;
use crate::rules::{
    apply_rules, ArrowFunction, ArrowReturn, PipelineMode, RewriteLevel, RulePipelineOptions,
    SmartRename, UnEsm, UnExportRename, UnIife,
};
pub use crate::unpacker::refusal::{SplitRefusal, SplitRefusalReason};
use crate::unpacker::webpack5_runtime_id::UndetectedWebpackRuntime;
use crate::unpacker::{
    scope_hoist, try_prepare_bundle, try_prepare_source, BundleFormat, DetectedBundle,
    LazyHelperKind, LazyHelperLinkFacts, PreparedModuleAst, PreparedSource, SourcePositions,
    UnpackResult, UnpackedModule,
};
pub use helper_link::{link_imported_lazy_helpers, InputHelperExports};

mod dead_module;
mod filename_recovery;
mod helper_link;
mod interop_report;
mod link_check;
mod merge;
mod phases;
mod schedule;
mod scope_split;
mod source_index;
mod webpack_commonjs_runtime;

use interop_report::InteropSink;
pub use interop_report::{
    explain_interop, EdgeReport, InteropReport, ModuleInterop, ProviderReport,
};
use merge::{
    emit_raw_modules_with_numeric_rewrites, input_group_for_filename, prepare_multi_source_modules,
    MultiSourceModule,
};
#[cfg(test)]
use phases::unpack_multi_module;
use phases::{link_late_imports, unpack_multi_module_with_plan};
use scope_split::{maybe_split_scope_hoisted_modules, maybe_split_scope_hoisted_modules_excluding};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparedInputDetection {
    Bundle(BundleFormat),
    ScopeHoisted,
    Plain,
}

/// Internal scope-hoist profile used by the public façade.
///
/// This is exported through `wakaru_core::driver` only because the façade is a
/// separate lockstep crate. It is not a supported integration surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScopeHoistPolicy {
    Disabled,
    #[default]
    Fallback,
    Recursive,
    Inspect,
}

impl ScopeHoistPolicy {
    fn heuristic_enabled(self) -> bool {
        self != Self::Disabled
    }

    fn recursive(self) -> bool {
        matches!(self, Self::Recursive | Self::Inspect)
    }

    fn render_mode(self) -> scope_hoist::ScopeHoistRenderMode {
        match self {
            Self::Inspect => scope_hoist::ScopeHoistRenderMode::Inspect,
            Self::Disabled | Self::Fallback | Self::Recursive => {
                scope_hoist::ScopeHoistRenderMode::Executable
            }
        }
    }
}

/// Opaque input prepared by the public façade's incremental intake path.
///
/// Structural bundle detection is complete, but the shared cross-module
/// phases are deferred until the whole logical input set is available.
pub struct PreparedUnpackInput {
    filename: String,
    source: Option<String>,
    detection: PreparedInputDetection,
    detected: Option<DetectedBundle>,
    scope_hoisted: Option<UnpackResult>,
    plain_prepared: Option<PreparedModuleAst>,
    public_path_candidate: bool,
    /// Present only when output source maps were requested or the input has
    /// a source map of its own.
    origin: Option<Arc<source_index::InputOrigin>>,
    /// Set on a plain input when a detector matched its format and then
    /// refused to split it.
    refusal: Option<SplitRefusal>,
    /// Exports this input proves to be lazy-factory helpers (see
    /// [`helper_link`]).
    lazy_helper_exports: Vec<(String, LazyHelperKind)>,
    /// Set while this input calls a name imported from a relative path in
    /// factory position and waits for [`link_imported_lazy_helpers`].
    helper_link: Option<Box<helper_link::PendingHelperLink>>,
    /// The webpack 5 runtime an input no detector split holds (a runtime-only
    /// chunk): its ids decide the runtime-id conditions of its build's
    /// modules in the other inputs.
    webpack_runtime: Option<Box<UndetectedWebpackRuntime>>,
}

impl PreparedUnpackInput {
    pub fn detection(&self) -> PreparedInputDetection {
        self.detection
    }

    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// Why a detector that matched this plain input's format refused to
    /// split it. `None` for a bundle, and for an input no detector matched.
    pub fn refusal(&self) -> Option<SplitRefusal> {
        self.refusal
    }

    /// This input's proven lazy-helper exports, for a caller to keep when it
    /// does not retain the input itself.
    pub fn helper_exports(&self) -> InputHelperExports {
        InputHelperExports {
            filename: self.filename.clone(),
            exports: self.lazy_helper_exports.clone(),
        }
    }

    /// Whether this input's detection is provisional: it calls a name imported
    /// from a relative path in factory position, and
    /// [`link_imported_lazy_helpers`] may detect it again. It keeps its
    /// source until then.
    pub fn awaits_helper_link(&self) -> bool {
        self.helper_link.is_some()
    }

    pub fn into_plain_source(self) -> Option<(String, String)> {
        (self.detection == PreparedInputDetection::Plain).then(|| {
            (
                self.filename,
                self.source.expect("plain input retains source"),
            )
        })
    }
}

pub fn prepare_unpack_input(
    filename: String,
    source: String,
    heuristic_scope_hoist: bool,
    prepare_plain_ast: bool,
) -> DriverResult<PreparedUnpackInput> {
    prepare_unpack_input_with_policy(
        filename,
        source,
        prepare_plain_ast,
        if heuristic_scope_hoist {
            ScopeHoistPolicy::Fallback
        } else {
            ScopeHoistPolicy::Disabled
        },
        false,
    )
}

pub fn prepare_unpack_input_with_policy(
    filename: String,
    source: String,
    prepare_plain_ast: bool,
    scope_hoist_policy: ScopeHoistPolicy,
    output_source_maps: bool,
) -> DriverResult<PreparedUnpackInput> {
    prepare_unpack_input_with_source_map(
        filename,
        source,
        prepare_plain_ast,
        scope_hoist_policy,
        output_source_maps,
        None,
    )
}

/// [`prepare_unpack_input_with_policy`] for an input with a source map of
/// its own (`input_source_map`, the map's bytes). Every module extracted
/// from the input then recovers identifier names from that map, by the same
/// rules as single-file decompilation with a source map.
pub fn prepare_unpack_input_with_source_map(
    filename: String,
    source: String,
    prepare_plain_ast: bool,
    scope_hoist_policy: ScopeHoistPolicy,
    output_source_maps: bool,
    input_source_map: Option<&[u8]>,
) -> DriverResult<PreparedUnpackInput> {
    let input_map = input_source_map
        .map(crate::sourcemap_rename::parse_sourcemap)
        .transpose()
        .map_err(|error| DriverError::new(DriverErrorKind::SourceMap, error))?;
    // Name recovery reads each module's positions in the input, which are
    // recorded for output source maps.
    let record_positions = output_source_maps || input_map.is_some();
    let mut link = None;
    let mut input = prepare_detected_input(
        filename,
        source,
        prepare_plain_ast,
        scope_hoist_policy,
        record_positions,
        input_map,
        &mut link,
    )?;
    if let Some((facts, link_source)) = link {
        helper_link::attach(
            &mut input,
            facts,
            link_source,
            helper_link::PrepareSettings {
                prepare_plain_ast,
                scope_hoist_policy,
                record_positions,
            },
        );
    }
    Ok(input)
}

/// [`prepare_unpack_input_with_policy`] before the lazy-helper link facts
/// are attached. `link` receives the facts read during detection, with a copy
/// of the source when the input may be detected again.
fn prepare_detected_input(
    filename: String,
    source: String,
    prepare_plain_ast: bool,
    scope_hoist_policy: ScopeHoistPolicy,
    record_positions: bool,
    input_map: Option<sourcemap::SourceMap>,
    link: &mut Option<(LazyHelperLinkFacts, Option<String>)>,
) -> DriverResult<PreparedUnpackInput> {
    // A nested split maps each child's ranges to the input through the
    // positions of its parent, whether or not output source maps need them.
    let positions = SourcePositions::from_output_source_maps(
        record_positions || scope_hoist_policy.recursive(),
    );
    let origin = record_positions.then(|| {
        Arc::new(source_index::InputOrigin::new(
            filename.clone(),
            &source,
            input_map,
        ))
    });
    let prepared = match try_prepare_source(&source, &filename, prepare_plain_ast, positions) {
        Ok((prepared, facts)) => {
            let link_source = (!facts.factory_imports.is_empty()).then(|| source.clone());
            *link = Some((facts, link_source));
            prepared
        }
        Err(bundle_parse_error) => {
            // Bundle detection deliberately uses the ES/JSX grammar. Preserve
            // filename-driven syntax (for example TypeScript) as a valid plain
            // input, but do not pretend its incompatible AST can be reused.
            let input_parse_result = GLOBALS.set(&Default::default(), || {
                let cm: Lrc<SourceMap> = Default::default();
                parse_js(&source, &filename, cm)
            });
            match input_parse_result {
                Ok(_) => {
                    return Ok(PreparedUnpackInput {
                        filename,
                        source: Some(source),
                        detection: PreparedInputDetection::Plain,
                        detected: None,
                        scope_hoisted: None,
                        plain_prepared: None,
                        public_path_candidate: false,
                        origin,
                        refusal: None,
                        lazy_helper_exports: Vec::new(),
                        helper_link: None,
                        webpack_runtime: None,
                    });
                }
                Err(input_parse_error) => {
                    return Err(DriverError::new(
                        DriverErrorKind::Parse,
                        anyhow!(
                            "{input_parse_error}; bundle detection also failed: {bundle_parse_error}"
                        ),
                    ));
                }
            }
        }
    };

    let (mut plain_prepared, refusal, webpack_runtime) = match prepared {
        PreparedSource::Bundle(detected) => {
            let format = detected.result.format;
            let public_path_candidate =
                format == BundleFormat::Esbuild && detected.input_has_esm_declarations;
            let needs_boundary_fallback = public_path_candidate
                && detected
                    .result
                    .modules
                    .iter()
                    .filter(|module| module.is_entry)
                    .count()
                    != 1;
            let fallback_prepared = needs_boundary_fallback
                .then(|| prepare_plain_ast_for_filename(&source, &filename))
                .transpose()
                .map_err(|error| DriverError::new(DriverErrorKind::Parse, error))?;
            return Ok(PreparedUnpackInput {
                filename,
                source: needs_boundary_fallback.then_some(source),
                detection: PreparedInputDetection::Bundle(format),
                detected: Some(*detected),
                scope_hoisted: None,
                plain_prepared: fallback_prepared,
                public_path_candidate,
                origin,
                refusal: None,
                lazy_helper_exports: Vec::new(),
                helper_link: None,
                webpack_runtime: None,
            });
        }
        PreparedSource::Plain {
            prepared,
            refusal,
            webpack_runtime,
        } => (prepared, refusal, webpack_runtime),
    };

    // Detection always starts with the ES/JSX grammar. If that parser only
    // produced an AST by recovering errors, prefer a clean filename-driven
    // parse (notably for TypeScript) before deciding the AST is reusable.
    if matches!(
        std::path::Path::new(&filename)
            .extension()
            .and_then(|extension| extension.to_str()),
        Some("ts" | "tsx")
    ) && plain_prepared
        .as_ref()
        .is_some_and(|prepared| !prepared.recoverable_parse_errors.is_empty())
    {
        if let Ok(prepared) = prepare_plain_ast_for_filename(&source, &filename) {
            plain_prepared = Some(prepared);
        }
    }

    if scope_hoist_policy.heuristic_enabled() {
        if let Some(result) = scope_hoist::split_scope_hoisted_with_mode(
            &source,
            scope_hoist_policy.render_mode(),
            scope_hoist::ScopeHoistSource::DirectAsset,
            positions,
        )
        .filter(|result| result.modules.len() > 1)
        {
            let needs_boundary_fallback = result
                .modules
                .iter()
                .filter(|module| module.is_entry)
                .count()
                != 1;
            let fallback_prepared = needs_boundary_fallback
                .then(|| prepare_plain_ast_for_filename(&source, &filename))
                .transpose()
                .map_err(|error| DriverError::new(DriverErrorKind::Parse, error))?;
            return Ok(PreparedUnpackInput {
                filename,
                source: needs_boundary_fallback.then_some(source),
                detection: PreparedInputDetection::ScopeHoisted,
                detected: None,
                scope_hoisted: Some(result),
                plain_prepared: fallback_prepared,
                public_path_candidate: true,
                origin,
                refusal: None,
                lazy_helper_exports: Vec::new(),
                helper_link: None,
                webpack_runtime,
            });
        }
    }

    Ok(PreparedUnpackInput {
        filename,
        source: Some(source),
        detection: PreparedInputDetection::Plain,
        detected: None,
        scope_hoisted: None,
        plain_prepared,
        public_path_candidate: false,
        origin,
        refusal,
        lazy_helper_exports: Vec::new(),
        helper_link: None,
        webpack_runtime,
    })
}

fn prepare_plain_ast_for_filename(source: &str, filename: &str) -> Result<PreparedModuleAst> {
    let globals = swc_core::common::Globals::new();
    let (module, unresolved_mark) = GLOBALS.set(&globals, || {
        let cm: Lrc<SourceMap> = Default::default();
        let mut module = parse_js(source, filename, cm)?;
        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));
        Ok::<_, anyhow::Error>((module, unresolved_mark))
    })?;
    Ok(PreparedModuleAst {
        globals,
        module,
        unresolved_mark,
        recoverable_parse_errors: Vec::new(),
    })
}

fn plan_public_paths(
    inputs: &[PreparedUnpackInput],
    raw: bool,
) -> Result<merge::PlannedPublicPaths> {
    let mut planned = merge::PlannedPublicPaths::default();
    if raw || inputs.len() < 2 {
        return Ok(planned);
    }

    let absolute_root = common_absolute_input_parent(inputs);
    let mut claimed = HashSet::default();
    // Every physical ESM identity claims its public path before generated
    // names are assigned. This includes reusable facades and plain inputs;
    // script-loaded bundle inputs have no relative-ESM identity in output.
    // Any collision is fatal because suffixing either physical input would
    // silently break author-written references from sibling inputs.
    for (index, input) in inputs.iter().enumerate() {
        let is_facade = input.public_path_candidate;
        if !is_facade && input.detection != PreparedInputDetection::Plain {
            continue;
        }
        let public_path = public_path_for_input(&input.filename, absolute_root.as_deref())?;
        let collision_key = super::filename_case_key(&public_path);
        if !claimed.insert(collision_key) {
            return Err(anyhow!(
                "ambiguous public module path {:?}: multiple processed inputs claim the same normalized path",
                public_path
            ));
        }
        let input_id = PreparedInputId::from_index(index);
        if is_facade {
            planned.facade.insert(input_id, public_path.clone());
        }
        planned.input.insert(input_id, public_path);
    }
    Ok(planned)
}

fn common_absolute_input_parent(inputs: &[PreparedUnpackInput]) -> Option<PathBuf> {
    // Relative inputs derive their public paths from their own relative
    // structure; they must not veto the shared root of the absolute inputs
    // (collapsing those to bare basenames invites spurious collisions).
    let normalized = inputs
        .iter()
        .map(|input| merge::normalize_path_lexically(Path::new(&input.filename)))
        .filter(|path| path.is_absolute())
        .collect::<Vec<_>>();
    if normalized.is_empty() {
        return None;
    }

    let mut common = normalized[0].parent()?.to_path_buf();
    for path in &normalized[1..] {
        while !path.starts_with(&common) {
            if !common.pop() {
                return None;
            }
        }
    }
    Some(common)
}

fn public_path_for_input(filename: &str, absolute_root: Option<&Path>) -> Result<String> {
    let host_path = Path::new(filename);
    if host_path.is_absolute() {
        // An absolute input is compared with the common root on the host's own terms.
        let normalized = merge::normalize_path_lexically(host_path);
        let candidate = absolute_root
            .and_then(|root| normalized.strip_prefix(root).ok())
            .map(Path::to_path_buf)
            .or_else(|| normalized.file_name().map(PathBuf::from))
            .ok_or_else(|| anyhow!("cannot derive a public output path from {filename:?}"))?;
        return public_name(filename, &candidate.to_string_lossy());
    }
    // `wakaru --unpack ../pkg/bundle.js` is an ordinary invocation; the
    // traversal prefix cannot be mirrored under the output root, so keep the
    // in-bounds remainder rather than failing the whole run. `..` resolves
    // against the segments before it, and one with nothing left to climb is
    // dropped.
    let mut parts = Vec::new();
    for segment in super::split_logical_path(filename).segments {
        match segment {
            super::PathSegment::Normal(part) => parts.push(part),
            super::PathSegment::Parent => {
                parts.pop();
            }
        }
    }
    public_name(filename, &parts.join("/"))
}

/// Clean `candidate` with the drop policy, so a name such as `src/a:b.js` from
/// below the common root, or a drive-like segment left first, cannot fail the
/// run; nothing left is still an error.
fn public_name(filename: &str, candidate: &str) -> Result<String> {
    let name = super::sanitize_relative_path(candidate, "");
    if name.is_empty() {
        bail!("cannot derive a public output path from {filename:?}");
    }
    Ok(name)
}

fn public_boundary_fallback_module(
    input: PreparedInputId,
    public_path: String,
    source: String,
    prepared: Option<PreparedModuleAst>,
) -> MultiSourceModule {
    let source_len = source.len() as u32;
    MultiSourceModule::fallback_with_ast_from_input(
        UnpackedModule {
            id: public_path.clone(),
            is_entry: true,
            filename: public_path,
            source_ranges: vec![(0, source_len)],
            inspection_context_ranges: Vec::new(),
            source_input: String::new(),
            generated_source_map: Vec::new(),
            verbatim_source_offset: Some(0),
            mapped_in_every_mode: false,
            code: source,
            to_esm_namespace_imports: false,
        },
        prepared,
        Some(input),
    )
}

pub fn unpack_prepared_inputs(
    inputs: Vec<PreparedUnpackInput>,
    options: DecompileOptions,
    raw: bool,
    recursive_scope_hoist: bool,
) -> Result<PreparedUnpackOutput> {
    unpack_prepared_inputs_with_policy(
        inputs,
        options,
        raw,
        if recursive_scope_hoist {
            ScopeHoistPolicy::Recursive
        } else {
            ScopeHoistPolicy::Fallback
        },
    )
}

pub fn unpack_prepared_inputs_with_policy(
    inputs: Vec<PreparedUnpackInput>,
    options: DecompileOptions,
    raw: bool,
    scope_hoist_policy: ScopeHoistPolicy,
) -> Result<PreparedUnpackOutput> {
    unpack_prepared_inputs_impl(inputs, options, raw, scope_hoist_policy, None)
}

/// [`unpack_prepared_inputs_with_policy`], recording each module's interop
/// report in `interop` when one is given (`wakaru debug interop`).
fn unpack_prepared_inputs_impl(
    inputs: Vec<PreparedUnpackInput>,
    mut options: DecompileOptions,
    raw: bool,
    scope_hoist_policy: ScopeHoistPolicy,
    interop: Option<&InteropSink>,
) -> Result<PreparedUnpackOutput> {
    if inputs.is_empty() {
        return Err(anyhow!("at least one prepared input is required"));
    }

    let public_paths = plan_public_paths(&inputs, raw)?;

    let mut modules = Vec::new();
    let mut detected_formats = Vec::new();
    let mut preparation_warnings = Vec::new();
    let mut origins = Vec::with_capacity(inputs.len());
    let mut undetected_runtimes = Vec::new();
    let mut detected_build_has_global = false;
    for (input_index, input) in inputs.into_iter().enumerate() {
        let input_id = PreparedInputId::from_index(input_index);
        let PreparedUnpackInput {
            filename,
            source,
            detection,
            detected,
            scope_hoisted,
            plain_prepared,
            public_path_candidate: _,
            origin,
            refusal: _,
            lazy_helper_exports: _,
            helper_link: _,
            webpack_runtime,
        } = input;
        let has_input_map = origin
            .as_ref()
            .is_some_and(|origin| origin.input_map().is_some());
        origins.push(origin);
        if let Some(runtime) = webpack_runtime {
            undetected_runtimes.push(*runtime);
        }
        if let Some(detected) = &detected {
            detected_build_has_global |= !detected.chunk_loading_globals.is_empty();
        }
        match detection {
            PreparedInputDetection::Bundle(format) => {
                if !detected_formats.contains(&format) {
                    detected_formats.push(format);
                }
                let detected = detected.expect("bundle detection carries prepared result");
                if format == BundleFormat::Esbuild
                    && public_paths.facade.contains_key(&input_id)
                    && detected
                        .result
                        .modules
                        .iter()
                        .filter(|module| module.is_entry)
                        .count()
                        != 1
                {
                    modules.push(public_boundary_fallback_module(
                        input_id,
                        public_paths.facade[&input_id].clone(),
                        source.expect("unprovable esbuild boundary retains source"),
                        plain_prepared,
                    ));
                    continue;
                }
                let chunk_ids = Arc::new(detected.chunk_ids.clone());
                let chunk_loading_globals: Arc<[String]> =
                    detected.chunk_loading_globals.as_slice().into();
                let webpack_runtime_ids: Arc<[_]> = detected.webpack_runtime_ids.as_slice().into();
                // Capture this detector-owned fact before optional materialization or
                // recursive scope splitting. Empty webpack factories cannot split, so
                // their stable `(id, filename)` identity survives both paths, while an
                // empty synthetic child can never acquire the factory runtime fact.
                // Turbopack factories are translated into webpack's calling
                // convention, and its runtime also starts every module with an
                // empty `module.exports` object shared as `exports`.
                let implicit_commonjs_default_objects = if matches!(
                    format,
                    BundleFormat::Webpack4 | BundleFormat::Webpack5 | BundleFormat::Turbopack
                ) {
                    detected
                        .result
                        .modules
                        .iter()
                        .zip(&detected.prepared)
                        .filter(|(module, prepared)| {
                            prepared
                                .as_ref()
                                .map(|prepared| prepared.module.body.is_empty())
                                .unwrap_or_else(|| module.code.trim().is_empty())
                        })
                        .map(|(module, _)| (module.id.clone(), module.filename.clone()))
                        .collect::<HashSet<_>>()
                } else {
                    HashSet::default()
                };
                // Keep this proof on modules whose original detector identity
                // survives optional recursive splitting. Synthetic children do
                // not automatically inherit a webpack factory runtime.
                let webpack_commonjs_runtime_modules =
                    if matches!(format, BundleFormat::Webpack4 | BundleFormat::Webpack5) {
                        detected
                            .result
                            .modules
                            .iter()
                            .filter(|module| !detected.script_modules.contains(&module.filename))
                            .map(|module| (module.id.clone(), module.filename.clone()))
                            .collect::<HashSet<_>>()
                    } else {
                        HashSet::default()
                    };
                let webpack_numeric_module_ids = detected
                    .result
                    .modules
                    .iter()
                    .filter_map(|module| {
                        detected
                            .webpack_numeric_module_ids
                            .get(&module.filename)
                            .copied()
                            .map(|runtime_id| {
                                ((module.id.clone(), module.filename.clone()), runtime_id)
                            })
                    })
                    .collect::<HashMap<_, _>>();
                let mut webpack_absent_string_ids = detected
                    .result
                    .modules
                    .iter()
                    .filter_map(|module| {
                        detected
                            .webpack_absent_string_ids
                            .get(&module.filename)
                            .map(|ids| {
                                (
                                    (module.id.clone(), module.filename.clone()),
                                    Arc::new(ids.clone()),
                                )
                            })
                    })
                    .collect::<HashMap<_, _>>();
                let webpack_legacy_module_i = detected
                    .result
                    .modules
                    .iter()
                    .filter(|module| detected.webpack_legacy_module_i.contains(&module.filename))
                    .map(|module| (module.id.clone(), module.filename.clone()))
                    .collect::<HashSet<_>>();
                let detected = if raw {
                    let result = detected.materialize()?;
                    // Raw output skips the readability pipeline, so `--level`
                    // does not apply to it.
                    DetectedBundle::from_result(maybe_split_scope_hoisted_modules(
                        result,
                        scope_hoist_policy.recursive(),
                        scope_hoist_policy.render_mode(),
                        SourcePositions::Discard,
                        RewriteLevel::Minimal,
                    ))
                } else {
                    maybe_split_detected_bundle(
                        detected,
                        scope_hoist_policy.recursive(),
                        options.emit_source_map || has_input_map,
                        scope_hoist_policy.render_mode(),
                        options.level,
                        origins.last().and_then(Option::as_deref),
                        public_paths.facade.contains_key(&input_id),
                    )?
                };
                let (result, prepared, module_failures, module_notes) = detected.into_parts();
                let report_import_cycle_warnings = result.report_import_cycle_warnings;
                let external_consumers = result.external_consumers;
                let input_group = input_group_for_filename(&filename);
                modules.extend(
                    result
                        .modules
                        .into_iter()
                        .zip(prepared)
                        .map(|(module, ast)| {
                            let detector_failure = module_failures.get(&module.filename).copied();
                            let detector_note = module_notes.get(&module.filename).copied();
                            let implicit_commonjs_default_object =
                                implicit_commonjs_default_objects
                                    .contains(&(module.id.clone(), module.filename.clone()));
                            let webpack_commonjs_runtime = webpack_commonjs_runtime_modules
                                .contains(&(module.id.clone(), module.filename.clone()));
                            let webpack_numeric_module_id = webpack_numeric_module_ids
                                .get(&(module.id.clone(), module.filename.clone()))
                                .copied();
                            let webpack_legacy_module_i = webpack_legacy_module_i
                                .contains(&(module.id.clone(), module.filename.clone()));
                            let webpack_absent_string_ids = webpack_absent_string_ids
                                .remove(&(module.id.clone(), module.filename.clone()))
                                .unwrap_or_default();
                            MultiSourceModule::detected_with_ast_from_input(
                                module,
                                ast,
                                chunk_ids.clone(),
                                filename.clone(),
                                Some(input_id),
                                input_group.clone(),
                                report_import_cycle_warnings,
                            )
                            .with_implicit_commonjs_default_object(implicit_commonjs_default_object)
                            .with_webpack_commonjs_runtime(webpack_commonjs_runtime)
                            .with_webpack_numeric_module_id(webpack_numeric_module_id)
                            .with_webpack_legacy_module_i(webpack_legacy_module_i)
                            .with_webpack_absent_string_ids(webpack_absent_string_ids)
                            .with_chunk_loading_globals(chunk_loading_globals.clone())
                            .with_webpack_runtime_ids(
                                webpack_runtime_ids.clone(),
                                format == BundleFormat::Webpack5 && webpack_commonjs_runtime,
                            )
                            .with_detector_failure(detector_failure)
                            .with_detector_note(detector_note)
                            .with_external_consumers(external_consumers)
                        }),
                );
            }
            PreparedInputDetection::ScopeHoisted => {
                if !detected_formats.contains(&BundleFormat::ScopeHoisted) {
                    detected_formats.push(BundleFormat::ScopeHoisted);
                }
                let result = scope_hoisted.expect("scope-hoist detection carries result");
                if public_paths.facade.contains_key(&input_id)
                    && result
                        .modules
                        .iter()
                        .filter(|module| module.is_entry)
                        .count()
                        != 1
                {
                    modules.push(public_boundary_fallback_module(
                        input_id,
                        public_paths.facade[&input_id].clone(),
                        source.expect("unprovable scope boundary retains source"),
                        plain_prepared,
                    ));
                    continue;
                }
                modules.extend(result.modules.into_iter().map(|mut module| {
                    if raw {
                        match normalize_raw_unpacked_module(&module.code, &module.filename) {
                            Ok(normalized) => module.code = normalized,
                            Err(error) => preparation_warnings.push(UnpackWarning::new(
                                module.filename.clone(),
                                UnpackWarningKind::RawNormalizationFailed,
                                format!(
                                    "raw normalization failed, preserving unparsed code: {error}"
                                ),
                            )),
                        }
                    }
                    MultiSourceModule::fallback_with_ast_from_input(module, None, Some(input_id))
                }));
            }
            PreparedInputDetection::Plain => {
                let source = source.expect("plain input retains source");
                let source_len = source.len() as u32;
                modules.push(MultiSourceModule::fallback_with_ast_from_input(
                    UnpackedModule {
                        id: filename.clone(),
                        is_entry: false,
                        filename: public_paths
                            .input
                            .get(&input_id)
                            .cloned()
                            .unwrap_or_else(|| filename_for_fallback_input(&filename)),
                        source_ranges: vec![(0, source_len)],
                        inspection_context_ranges: Vec::new(),
                        source_input: String::new(),
                        generated_source_map: Vec::new(),
                        verbatim_source_offset: Some(0),
                        mapped_in_every_mode: false,
                        code: source,
                        to_esm_namespace_imports: false,
                    },
                    (!raw).then_some(plain_prepared).flatten(),
                    Some(input_id),
                ));
            }
        }
    }

    if !raw && detected_formats == [BundleFormat::ScopeHoisted] && modules.len() > 1 {
        options.dce_mode = super::types::DceMode::Off;
    }
    // A runtime with no chunk-loading global of its own is attributed to the
    // build without one only when no detected input names a global: with any
    // named build on the page, it cannot be told which build it runs.
    if detected_build_has_global {
        undetected_runtimes.retain(|runtime| !runtime.chunk_loading_globals.is_empty());
    }
    let (modules, numeric_rewrite_plan) =
        prepare_multi_source_modules(modules, &public_paths, &undetected_runtimes);
    let mut output = if raw {
        emit_raw_modules_with_numeric_rewrites(modules, numeric_rewrite_plan)?
    } else {
        unpack_multi_module_with_plan(
            modules,
            numeric_rewrite_plan,
            options.clone(),
            &origins,
            interop,
        )?
    };
    output.warnings.splice(0..0, preparation_warnings);
    output.detected_formats = detected_formats;
    Ok(output)
}

pub fn unpack(source: &str, options: DecompileOptions) -> Result<UnpackOutput> {
    let span = tracing::info_span!("unpack");
    let _enter = span.enter();
    unpack_legacy_inputs(
        vec![UnpackInput {
            filename: options.filename.clone(),
            source: source.to_string(),
        }],
        options,
        false,
    )
}

pub fn unpack_files(inputs: Vec<UnpackInput>, options: DecompileOptions) -> Result<UnpackOutput> {
    let span = tracing::info_span!("unpack_files", count = inputs.len());
    let _enter = span.enter();
    unpack_legacy_inputs(inputs, options, false)
}

/// Unpack a bundle without running the decompiler rule pipeline.
///
/// This returns raw module output after detector-specific extraction and
/// bundler-coupled normalization. Cross-module analysis and the normal
/// decompile rule pipeline are skipped.
pub fn unpack_raw(source: &str, options: &DecompileOptions) -> Result<UnpackOutput> {
    unpack_legacy_inputs(
        vec![UnpackInput {
            filename: options.filename.clone(),
            source: source.to_string(),
        }],
        options.clone(),
        true,
    )
}

fn nested_scope_split_enabled(options: &DecompileOptions) -> bool {
    options.heuristic_split && options.level == RewriteLevel::Aggressive
}

pub fn unpack_files_raw(
    inputs: Vec<UnpackInput>,
    options: &DecompileOptions,
) -> Result<UnpackOutput> {
    unpack_legacy_inputs(inputs, options.clone(), true)
}

fn unpack_legacy_inputs(
    inputs: Vec<UnpackInput>,
    mut options: DecompileOptions,
    raw: bool,
) -> Result<UnpackOutput> {
    if inputs.is_empty() {
        return Err(anyhow!("at least one input file is required"));
    }

    let input_names = inputs
        .iter()
        .map(|input| input.filename.clone())
        .collect::<Vec<_>>();
    let single_input = inputs.len() == 1;
    if single_input {
        options.filename = input_names[0].clone();
    }
    // The options carry one map, which can only belong to a single input.
    let input_map = options.sourcemap.take();
    if input_map.is_some() && (!single_input || raw) {
        bail!("an input source map needs exactly one input and the readability pipeline");
    }
    let mut prepared = inputs
        .into_iter()
        .map(|input| {
            prepare_unpack_input_with_source_map(
                input.filename,
                input.source,
                !raw,
                if nested_scope_split_enabled(&options) {
                    ScopeHoistPolicy::Recursive
                } else if options.heuristic_split {
                    ScopeHoistPolicy::Fallback
                } else {
                    ScopeHoistPolicy::Disabled
                },
                options.emit_source_map && !raw,
                input_map.as_deref(),
            )
            .map_err(DriverError::into_inner)
        })
        .collect::<Result<Vec<_>>>()?;
    let helper_exports = prepared
        .iter()
        .map(PreparedUnpackInput::helper_exports)
        .collect::<Vec<_>>();
    let mut link_warnings = Vec::new();
    for input in &mut prepared {
        link_warnings.extend(
            link_imported_lazy_helpers(input, &helper_exports).map_err(DriverError::into_inner)?,
        );
    }
    let plain_single = single_input && prepared[0].detection() == PreparedInputDetection::Plain;
    let prepared_output = unpack_prepared_inputs(
        prepared,
        options.clone(),
        raw,
        nested_scope_split_enabled(&options),
    )?;
    let mut output = into_legacy_unpack_output(prepared_output, &input_names, single_input);
    output.warnings.splice(0..0, link_warnings);
    if plain_single {
        let emitted_name = output.modules[0].0.clone();
        output.modules[0].0 = "module.js".to_string();
        for provenance in &mut output.provenance {
            if provenance.filename == emitted_name {
                provenance.filename = "module.js".to_string();
            }
        }
        for (filename, _) in &mut output.source_maps {
            if *filename == emitted_name {
                *filename = "module.js".to_string();
            }
        }
    }
    Ok(output)
}

fn into_legacy_unpack_output(
    output: PreparedUnpackOutput,
    input_names: &[String],
    single_input: bool,
) -> UnpackOutput {
    let mut legacy = UnpackOutput {
        warnings: output.warnings,
        detected_formats: output.detected_formats,
        ..Default::default()
    };
    for module in output.modules {
        let input = module
            .provenance
            .input
            .filter(|_| !single_input)
            .and_then(|input| input_names.get(input.index()))
            .cloned()
            .unwrap_or_default();
        legacy.provenance.push(ModuleProvenance {
            filename: module.filename.clone(),
            input,
            ranges: module.provenance.ranges,
            inspection_context_ranges: module.provenance.inspection_context_ranges,
            is_entry: module.provenance.is_entry,
        });
        if let Some(source_map) = module.source_map {
            legacy
                .source_maps
                .push((module.filename.clone(), source_map));
        }
        legacy.modules.push((module.filename, module.code));
    }
    legacy
}

fn filename_for_fallback_input(filename: &str) -> String {
    super::sanitize_file_name(filename, "module.js")
}

pub(super) fn detect_bundle(source: &str, filename: &str) -> Result<Option<DetectedBundle>> {
    let span = tracing::info_span!("detect_bundle");
    let _enter = span.enter();

    match try_prepare_bundle(source, SourcePositions::Discard) {
        Ok(result) => Ok(result),
        Err(bundle_parse_error) => {
            // Bundle detection intentionally parses only ES/JSX. Preserve the
            // single-file fallback for valid inputs that use filename-driven
            // syntax such as TypeScript. That means a second parse here is
            // intentional: it distinguishes unsupported bundle syntax from
            // genuinely invalid input.
            let input_parse_result = GLOBALS.set(&Default::default(), || {
                let cm: Lrc<SourceMap> = Default::default();
                parse_js(source, filename, cm)
            });
            match input_parse_result {
                Ok(_) => Ok(None),
                Err(input_parse_error) => Err(anyhow!(
                    "{input_parse_error}; bundle detection also failed: {bundle_parse_error}"
                )),
            }
        }
    }
}

fn normalize_raw_unpacked_module(source: &str, filename: &str) -> Result<String> {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let mut module = parse_js(source, filename, cm.clone())?;
        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));
        // Raw output skips the readability pipeline, so `--level` does not
        // apply: the module is only made linkable as ESM, at the minimal
        // level. The late recovery below is required: its rule range holds
        // `UnEsm`'s prerequisites, which split `var a = require(…), b = …`
        // so the require becomes an import. They also add braces and split
        // sequences module-wide.
        module.visit_mut_with(
            &mut UnEsm::new(unresolved_mark, RewriteLevel::Minimal)
                .with_current_filename(Some(filename)),
        );
        recover_late_esm_from_factory_iifes(
            &mut module,
            unresolved_mark,
            RewriteLevel::Minimal,
            filename,
            PipelineMode::UnpackRaw,
            LateEsmRecoveryOptions {
                smart_rename: false,
                export_rename: false,
                arrow_functions: false,
                interface_plan: None,
                module_facts: None,
                keep_commonjs: false,
            },
        );
        apply_fixer(&mut module)?;
        print_js(&module, cm)
    })
}

fn recover_late_esm_from_factory_iifes(
    module: &mut Module,
    unresolved_mark: Mark,
    level: RewriteLevel,
    current_filename: &str,
    mode: PipelineMode,
    options: LateEsmRecoveryOptions<'_>,
) {
    let _static_scope = crate::rules::StaticScope::enter(module);
    // A factory's `.call(this, …)` wrapper is an IIFE callee, which
    // `ArrowFunction` converts at every level, so `UnIife` can drop its
    // receiver argument and the body can be recovered as ESM. Raw output
    // converts only that wrapper.
    if options.arrow_functions {
        crate::rules::run_named(
            "ArrowFunction",
            module,
            &mut ArrowFunction::new_with_level(unresolved_mark, level),
        );
    } else {
        crate::rules::convert_top_level_call_wrappers(module);
    }
    module.visit_mut_with(&mut ArrowReturn);
    crate::rules::run_named("UnIife", module, &mut UnIife::new(level));
    let pipeline_options = RulePipelineOptions::between("UnCurlyBraces", "UnEsm")
        .with_mode(mode)
        .with_rewrite_level(level)
        .with_current_filename(current_filename)
        .with_interface_plan(options.interface_plan)
        .with_keep_commonjs(options.keep_commonjs);
    match options.module_facts {
        // Before the renames below: the tags name the bindings as they are now.
        Some(module_facts) => {
            let import_tags = RefCell::new(ImportTags::default());
            apply_rules(
                module,
                unresolved_mark,
                pipeline_options.with_import_tags(&import_tags),
            );
            link_late_imports(
                module,
                module_facts,
                current_filename,
                unresolved_mark,
                import_tags.into_inner(),
            );
        }
        None => apply_rules(module, unresolved_mark, pipeline_options),
    }
    // Gated like its registry entry.
    if options.smart_rename && level >= RewriteLevel::Standard {
        crate::rules::run_named(
            "SmartRename",
            module,
            &mut SmartRename::new(unresolved_mark),
        );
    }
    if options.export_rename {
        crate::rules::run_named(
            "UnExportRename",
            module,
            &mut UnExportRename::new(unresolved_mark),
        );
    }
    module.visit_mut_with(&mut ArrowReturn);
}

#[derive(Clone, Copy)]
struct LateEsmRecoveryOptions<'a> {
    smart_rename: bool,
    export_rename: bool,
    /// Runs `ArrowFunction` over the module. Raw output, which skips
    /// readability rewrites, converts only a factory's `.call` wrapper.
    arrow_functions: bool,
    /// The unpack plan from barrier 0, which `UnEsm` reads again here.
    interface_plan: Option<&'a crate::interface_plan::InterfacePlan>,
    /// The facts of all modules, to link the imports the recovery makes.
    /// `None` before the fact barrier.
    module_facts: Option<&'a ModuleFactsMap>,
    /// `UnEsm` keeps the module CommonJS (a written provider it left
    /// CommonJS before the fact barrier).
    keep_commonjs: bool,
}

impl Default for LateEsmRecoveryOptions<'_> {
    fn default() -> Self {
        Self {
            smart_rename: true,
            export_rename: true,
            arrow_functions: true,
            interface_plan: None,
            module_facts: None,
            keep_commonjs: false,
        }
    }
}

impl<'a> LateEsmRecoveryOptions<'a> {
    fn with_interface_plan(self, interface_plan: &'a crate::interface_plan::InterfacePlan) -> Self {
        Self {
            interface_plan: Some(interface_plan),
            ..self
        }
    }

    fn with_module_facts(self, module_facts: &'a ModuleFactsMap) -> Self {
        Self {
            module_facts: Some(module_facts),
            ..self
        }
    }

    fn with_keep_commonjs(self, keep_commonjs: bool) -> Self {
        Self {
            keep_commonjs,
            ..self
        }
    }
}

fn maybe_split_detected_bundle(
    result: DetectedBundle,
    split_nested_scope: bool,
    materialize: bool,
    render_mode: scope_hoist::ScopeHoistRenderMode,
    level: RewriteLevel,
    origin: Option<&source_index::InputOrigin>,
    moves_to_public_path: bool,
) -> Result<DetectedBundle> {
    if !split_nested_scope && !materialize {
        return Ok(result);
    }
    let mut detected = result.materialize_prepared()?;
    if split_nested_scope {
        let excluded = detected
            .module_failures
            .keys()
            .cloned()
            .collect::<HashSet<_>>();
        detected.result = maybe_split_scope_hoisted_modules_excluding(
            detected.result,
            render_mode,
            &excluded,
            SourcePositions::from_output_source_maps(materialize),
            level,
            origin,
            moves_to_public_path,
        );
        detected.prepared = std::iter::repeat_with(|| None)
            .take(detected.result.modules.len())
            .collect();
    }
    Ok(detected)
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
