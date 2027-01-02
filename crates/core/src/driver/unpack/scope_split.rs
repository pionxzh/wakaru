//! Heuristic splitting of scope-hoisted modules inside detected bundles.
//!
//! Detector output modules can themselves be scope-hoisted concatenations
//! (esbuild/Bun style). When this aggressive-only pass is enabled, each
//! extracted module is re-examined and split further when the result still
//! resolves.

use crate::collections::HashSet;

use swc_core::common::{sync::Lrc, Mark, SourceMap, GLOBALS};
use swc_core::ecma::ast::{
    CallExpr, Callee, ExportAll, Expr, Ident, ImportDecl, Lit, NamedExport, Str, UnaryExpr, UnaryOp,
};
use swc_core::ecma::transforms::base::resolver;
use swc_core::ecma::visit::{Visit, VisitMutWith, VisitWith};

use super::super::io::parse_js;
use super::super::output::sanitize_relative_path;
use super::source_index::InputOrigin;
use super::{recover_late_esm_from_factory_iifes, LateEsmRecoveryOptions};
use crate::rules::{apply_rules, PipelineMode, RewriteLevel, RulePipelineOptions};
use crate::unpacker::{
    scope_hoist, GeneratedSourceMapPoint, InputOffsets, SourcePositions, UnpackResult,
    UnpackedModule,
};

pub(super) fn maybe_split_scope_hoisted_modules(
    result: UnpackResult,
    enabled: bool,
    render_mode: scope_hoist::ScopeHoistRenderMode,
    positions: SourcePositions,
    level: RewriteLevel,
) -> UnpackResult {
    if !enabled {
        return result;
    }
    maybe_split_scope_hoisted_modules_excluding(
        result,
        render_mode,
        &HashSet::default(),
        positions,
        level,
        None,
        false,
    )
}

/// With `moves_to_public_path`, the bundle's modules move below their input's
/// public path later, and [`super::filename_recovery::rewrite_import_sources_after_move`]
/// reads every specifier that names no module of the bundle as the input wrote
/// it. The children then carry such a specifier unchanged, as the detector's
/// own modules do; otherwise it is rebased to the child's directory here.
pub(super) fn maybe_split_scope_hoisted_modules_excluding(
    result: UnpackResult,
    render_mode: scope_hoist::ScopeHoistRenderMode,
    excluded_filenames: &HashSet<String>,
    positions: SourcePositions,
    level: RewriteLevel,
    by_source: Option<&InputOrigin>,
    moves_to_public_path: bool,
) -> UnpackResult {
    // Splitting along an input map's files links the modules without cycle
    // merging, so only the inspection policy uses it.
    let by_source = by_source.filter(|origin| {
        render_mode == scope_hoist::ScopeHoistRenderMode::Inspect && origin.input_map().is_some()
    });

    let mut modules = Vec::new();
    let mut did_split = false;
    let original_filenames: HashSet<String> = result
        .modules
        .iter()
        .map(|module| module.filename.clone())
        .collect();
    let mut taken = original_filenames.clone();

    for module in result.modules {
        if excluded_filenames.contains(&module.filename) {
            modules.push(module);
            continue;
        }
        if let Some(origin) = by_source {
            if let Some(split) =
                split_nested_module_by_source(&module, origin, &taken, positions, level)
            {
                let outside = OutsideImports::of(
                    &module,
                    &parent_imports(&module),
                    &taken,
                    moves_to_public_path,
                );
                let split_modules = adopt_source_split(&module, split.modules, &outside);
                let mut available_filenames = taken.clone();
                available_filenames
                    .extend(split_modules.iter().map(|module| module.filename.clone()));
                if scope_split_imports_resolve(&split_modules, &available_filenames, &outside) {
                    did_split = true;
                    taken.extend(split_modules.iter().map(|module| module.filename.clone()));
                    modules.extend(split_modules);
                    continue;
                }
            }
        }
        let split = split_nested_scope_hoisted_module(&module, render_mode, positions, level)
            .map(|split| (split, parent_imports(&module)));
        match split {
            // The split names its modules before it is namespaced, and a
            // specifier of the parent that spells such a name would then read
            // as an import of that module.
            Some((split, imports)) if !imports_a_split_name(&imports, &split.modules) => {
                let parent_filename = module.filename.clone();
                let outside = OutsideImports::of(
                    &module,
                    &imports,
                    &original_filenames,
                    moves_to_public_path,
                );
                let split_modules = namespace_scope_hoisted_split(&module, split.modules, &outside);
                let mut available_filenames = original_filenames.clone();
                available_filenames.remove(&parent_filename);
                available_filenames
                    .extend(split_modules.iter().map(|module| module.filename.clone()));
                if scope_split_imports_resolve(&split_modules, &available_filenames, &outside) {
                    did_split = true;
                    modules.extend(split_modules);
                } else {
                    modules.push(module);
                }
            }
            _ => modules.push(module),
        }
    }

    UnpackResult {
        modules,
        report_import_cycle_warnings: result.report_import_cycle_warnings && !did_split,
        external_consumers: result.external_consumers,
        format: result.format,
    }
}

/// The imports of a module, before it is split, that name no module of its
/// bundle: another input, or an id outside the input. A split may keep them;
/// any other import its modules hold must resolve.
#[derive(Default)]
struct OutsideImports {
    /// The specifiers as written, when the children carry them unchanged
    /// (see [`maybe_split_scope_hoisted_modules_excluding`]).
    carried: HashSet<String>,
    /// The paths they resolve to from the unsplit module.
    targets: HashSet<String>,
}

impl OutsideImports {
    fn of(
        module: &UnpackedModule,
        imports: &[RelativeImport],
        bundle_filenames: &HashSet<String>,
        moves_to_public_path: bool,
    ) -> Self {
        let mut outside = Self::default();
        for RelativeImport { specifier, .. } in imports {
            let target = resolve_relative_module_filename(&module.filename, specifier);
            if bundle_filenames.contains(&target) {
                continue;
            }
            outside.targets.insert(target);
            if moves_to_public_path {
                outside.carried.insert(specifier.clone());
            }
        }
        outside
    }
}

/// The relative imports of a module that a split was made of. A split exists
/// only for a module that parses.
fn parent_imports(parent: &UnpackedModule) -> Vec<RelativeImport> {
    relative_imports(&parent.code, &parent.filename).unwrap_or_default()
}

fn imports_a_split_name(imports: &[RelativeImport], split_modules: &[UnpackedModule]) -> bool {
    imports
        .iter()
        .filter_map(|import| import.specifier.strip_prefix("./"))
        .any(|name| split_modules.iter().any(|module| module.filename == name))
}

fn split_nested_scope_hoisted_module(
    module: &UnpackedModule,
    render_mode: scope_hoist::ScopeHoistRenderMode,
    positions: SourcePositions,
    level: RewriteLevel,
) -> Option<UnpackResult> {
    let raw_split = scope_hoist::split_scope_hoisted_with_mode(
        &module.code,
        render_mode,
        scope_hoist::ScopeHoistSource::NestedModule,
        positions,
    );
    if raw_split
        .as_ref()
        .is_some_and(|split| is_usable_heuristic_split(split, render_mode))
    {
        // The split cost is already paid; the format check runs only for a
        // usable candidate.
        return recovers_without_commonjs(&module.code, &module.filename, level)
            .then_some(raw_split)
            .flatten();
    }
    if !module.mapped_in_every_mode {
        return None;
    }

    split_esm_recovered_scope_hoisted_module(
        &module.code,
        &module.filename,
        render_mode,
        positions,
        level,
    )
    .filter(|split| is_usable_heuristic_split(split, render_mode))
}

/// Split `module` along the original files its input's source map names,
/// after ESM recovery and after the map's names replace the minified ones.
/// The input map makes positions recorded in every run, so the recovered
/// module's provenance is always known.
fn split_nested_module_by_source(
    module: &UnpackedModule,
    origin: &InputOrigin,
    taken: &HashSet<String>,
    positions: SourcePositions,
    level: RewriteLevel,
) -> Option<UnpackResult> {
    let input_map = origin.input_map()?;
    let offsets = InputOffsets::of(module)?;
    let source_at = |offset: u32| -> Option<u32> {
        let (line, col) = origin.position(offsets.input_offset(offset)?)?;
        let token = input_map.lookup_token(line, col)?;
        token.has_source().then(|| token.get_src_id())
    };
    let filename = |source: u32| source_output_filename(input_map.get_source(source).unwrap_or(""));
    let partition = scope_hoist::SourcePartition {
        source_at: &source_at,
        filename: &filename,
        entry_filename: &module.filename,
        taken,
    };
    with_recovered_module(
        &module.code,
        &module.filename,
        level,
        |recovered, cm, unresolved_mark| {
            if references_commonjs_beyond_esmodule_marker(recovered, unresolved_mark) {
                return None;
            }
            // Names first: the split links its modules by the names their
            // bindings have, so recovered names become the imported ones.
            let file = cm.files().first().cloned()?;
            let position = |pos: swc_core::common::BytePos| {
                if pos < file.start_pos || pos >= file.end_pos {
                    return None;
                }
                origin.position(offsets.input_offset(pos.0 - file.start_pos.0)?)
            };
            let mut renamed = recovered.clone();
            crate::sourcemap_rename::apply_sourcemap_renames_at(
                &mut renamed,
                input_map,
                unresolved_mark,
                &position,
            );
            // The rules drop parentheses the printer needs back.
            renamed.visit_mut_with(&mut swc_core::ecma::transforms::base::fixer::fixer(None));
            scope_hoist::split_module_by_source(&renamed, cm, &partition, positions)
        },
    )
    .filter(is_usable_nested_split)
}

/// [`references_commonjs_wrapper`] outside top-level ES module markers
/// ([`scope_hoist::is_esmodule_marker`]). The source split keeps those in the entry, which keeps the
/// parent's identity, so the entry reads as the unsplit module did.
fn references_commonjs_beyond_esmodule_marker(
    module: &swc_core::ecma::ast::Module,
    unresolved_mark: Mark,
) -> bool {
    let rest = swc_core::ecma::ast::Module {
        span: module.span,
        body: module
            .body
            .iter()
            .filter(|item| !scope_hoist::is_esmodule_marker(item))
            .cloned()
            .collect(),
        shebang: None,
    };
    references_commonjs_wrapper(&rest, unresolved_mark)
}

/// The output path for an original file a source map names: the path below
/// any scheme and project prefix (`webpack://app/./src/a.ts` gives
/// `src/a.js`), cleaned like every other name from the bundle
/// (`sanitize_relative_path`) and with a script extension replaced by `.js`.
fn source_output_filename(source: &str) -> String {
    let path = source.split(['?', '#']).next().unwrap_or("");
    let path = path.split_once("://").map_or(path, |(_, rest)| rest);
    let path = path.split_once("/./").map_or(path, |(_, rest)| rest);
    let path = sanitize_relative_path(path, "module.js");
    let (dir, last) = path.rsplit_once('/').unwrap_or(("", &path));
    let stem = [".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .find_map(|extension| last.strip_suffix(extension))
        .filter(|stem| !stem.is_empty())
        .unwrap_or(last);
    let mut filename = dir.to_string();
    if !filename.is_empty() {
        filename.push('/');
    }
    filename.push_str(stem);
    filename.push_str(".js");
    filename
}

/// Carry a source split's modules over to the parent's identity and input
/// positions, and move each child's relative specifiers, written from the
/// parent's directory, to the child's own.
fn adopt_source_split(
    parent: &UnpackedModule,
    split_modules: Vec<UnpackedModule>,
    outside: &OutsideImports,
) -> Vec<UnpackedModule> {
    split_modules
        .into_iter()
        .map(|mut module| {
            module.source_ranges = input_ranges(parent, &module.source_ranges)
                .unwrap_or_else(|| parent.source_ranges.clone());
            module.inspection_context_ranges = Vec::new();
            module.source_input = parent.source_input.clone();
            module.generated_source_map = InputOffsets::of(parent)
                .map(|offsets| offsets.compose(&module.generated_source_map))
                .unwrap_or_default();
            module.verbatim_source_offset = None;
            if module.is_entry {
                module.id = parent.id.clone();
                module.is_entry = parent.is_entry;
            } else {
                module.id = format!("{}/{}", parent.id, module.id);
                let edits = rebase_relative_imports(
                    &module.code,
                    &parent.filename,
                    &module.filename,
                    &outside.carried,
                );
                apply_text_edits(&mut module, edits);
            }
            module
        })
        .collect()
}

/// Edits that rewrite each relative specifier of `code`, written for a module
/// at `from_filename`, for a module at `to_filename` instead. Those in
/// `carried` stay as written. Code that does not parse gets none;
/// [`scope_split_imports_resolve`] refuses it.
fn rebase_relative_imports(
    code: &str,
    from_filename: &str,
    to_filename: &str,
    carried: &HashSet<String>,
) -> Vec<(usize, usize, String)> {
    relative_imports(code, from_filename)
        .unwrap_or_default()
        .into_iter()
        .filter(|import| !carried.contains(&import.specifier))
        .filter_map(|import| {
            let target = relative_target(from_filename, &import.specifier);
            let rebased = scope_hoist::relative_import_specifier(to_filename, &target);
            (rebased != import.specifier).then_some((import.start, import.end, rebased))
        })
        .collect()
}

/// Whether a heuristic split is worth keeping.
///
/// An Executable split is: its plan already has at least two groups of the
/// module's code, and its entry holds none by design, so an entry that only
/// loads the children says nothing about the split.
///
/// An Inspect entry collects what belongs to no cluster, so it is the evidence
/// that the clusters are parts of one module. It has to link to another module
/// beyond the children it imports solely for their effects. Without such a
/// link, the split moves the module's whole body into children and leaves an
/// entry that holds little else.
fn is_usable_heuristic_split(
    split: &UnpackResult,
    render_mode: scope_hoist::ScopeHoistRenderMode,
) -> bool {
    if !is_usable_nested_split(split) {
        return false;
    }
    render_mode == scope_hoist::ScopeHoistRenderMode::Executable
        || split
            .modules
            .iter()
            .find(|module| module.is_entry)
            .is_some_and(|entry| {
                entry.code.contains("from \"./")
                    || entry
                        .code
                        .match_indices("import \"./")
                        .any(|(start, prefix)| {
                            let specifier = &entry.code[start + prefix.len()..];
                            !split.modules.iter().any(|module| {
                                specifier
                                    .strip_prefix(module.filename.as_str())
                                    .is_some_and(|rest| rest.starts_with('"'))
                            })
                        })
            })
}

fn is_usable_nested_split(split: &UnpackResult) -> bool {
    split.modules.len() > 1 && has_nontrivial_scope_split_entry(split)
}

fn has_nontrivial_scope_split_entry(split: &UnpackResult) -> bool {
    split
        .modules
        .iter()
        .find(|module| module.is_entry)
        .is_some_and(|module| {
            module.code.contains("from \"./") || module.code.contains("import \"./")
        })
}

fn split_esm_recovered_scope_hoisted_module(
    source: &str,
    filename: &str,
    render_mode: scope_hoist::ScopeHoistRenderMode,
    positions: SourcePositions,
    level: RewriteLevel,
) -> Option<UnpackResult> {
    with_recovered_module(source, filename, level, |module, cm, unresolved_mark| {
        if references_commonjs_wrapper(module, unresolved_mark) {
            return None;
        }
        scope_hoist::split_scope_hoisted_module_with_mode(
            module,
            cm,
            render_mode,
            scope_hoist::ScopeHoistSource::NestedModule,
            positions,
        )
    })
}

/// Whether the module, run through the same recovery the nested split uses,
/// keeps no CommonJS wrapper reference. Splitting writes the parent and its
/// children as ES modules linked by `import`; a parent that still reads or
/// writes `module` / `exports` would mix both module systems and could not
/// load.
fn recovers_without_commonjs(source: &str, filename: &str, level: RewriteLevel) -> bool {
    with_recovered_module(source, filename, level, |module, _, unresolved_mark| {
        (!references_commonjs_wrapper(module, unresolved_mark)).then_some(())
    })
    .is_some()
}

/// Parse `source`, then run the rule registry through `UnEsm` and the late
/// factory-IIFE ESM recovery, as Phase 1 does for a module with no facts.
fn with_recovered_module<R>(
    source: &str,
    filename: &str,
    level: RewriteLevel,
    then: impl FnOnce(&swc_core::ecma::ast::Module, Lrc<SourceMap>, Mark) -> Option<R>,
) -> Option<R> {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let mut module = parse_js(source, filename, cm.clone()).ok()?;
        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));
        apply_rules(
            &mut module,
            unresolved_mark,
            RulePipelineOptions::until("UnEsm")
                .with_mode(PipelineMode::UnpackPhase1)
                .with_rewrite_level(level)
                .with_current_filename(filename),
        );
        recover_late_esm_from_factory_iifes(
            &mut module,
            unresolved_mark,
            level,
            filename,
            PipelineMode::UnpackPhase1,
            LateEsmRecoveryOptions {
                smart_rename: false,
                export_rename: false,
                arrow_functions: true,
                interface_plan: None,
                module_facts: None,
                keep_commonjs: false,
            },
        );
        then(&module, cm, unresolved_mark)
    })
}

/// A free `module` or `exports` reference other than a `typeof` operand. A
/// `typeof module` probe (UMD detection) is valid in an ES module.
fn references_commonjs_wrapper(
    module: &swc_core::ecma::ast::Module,
    unresolved_mark: Mark,
) -> bool {
    struct Finder {
        unresolved_mark: Mark,
        found: bool,
    }

    impl Visit for Finder {
        fn visit_unary_expr(&mut self, unary: &UnaryExpr) {
            if unary.op == UnaryOp::TypeOf {
                if let Expr::Ident(_) = crate::utils::paren::strip_parens(&unary.arg) {
                    return;
                }
            }
            unary.visit_children_with(self);
        }

        fn visit_ident(&mut self, ident: &Ident) {
            if ident.ctxt.outer() == self.unresolved_mark
                && matches!(ident.sym.as_ref(), "module" | "exports")
            {
                self.found = true;
            }
        }
    }

    let mut finder = Finder {
        unresolved_mark,
        found: false,
    };
    module.visit_with(&mut finder);
    finder.found
}

fn namespace_scope_hoisted_split(
    parent: &UnpackedModule,
    split_modules: Vec<UnpackedModule>,
    outside: &OutsideImports,
) -> Vec<UnpackedModule> {
    let (_, parent_stem, parent_basename) = split_parent_path_parts(&parent.filename);
    let entry_import_dir = parent_stem;
    let child_filenames: HashSet<String> = split_modules
        .iter()
        .filter(|module| !module.is_entry)
        .map(|module| module.filename.clone())
        .collect();

    let mut modules = Vec::with_capacity(split_modules.len());
    for mut module in split_modules {
        module.source_ranges = input_ranges(parent, &module.source_ranges)
            .unwrap_or_else(|| parent.source_ranges.clone());
        // Copying the parent's whole provenance is a conservative module
        // fallback, but would falsely merge every nested context. Context
        // is useful only when its narrower ranges map back exactly.
        module.inspection_context_ranges =
            input_ranges(parent, &module.inspection_context_ranges).unwrap_or_default();
        module.source_input = parent.source_input.clone();
        // The child's points target the parent's code; carry them through the
        // parent's own offsets to the input.
        module.generated_source_map = InputOffsets::of(parent)
            .map(|offsets| offsets.compose(&module.generated_source_map))
            .unwrap_or_default();
        module.verbatim_source_offset = None;
        let edits = if module.is_entry {
            module.id = parent.id.clone();
            module.is_entry = parent.is_entry;
            module.filename = parent.filename.clone();
            scope_entry_import_edits(&module.code, &entry_import_dir, &child_filenames)
        } else {
            module.id = format!("{}/{}", parent.id, module.id);
            module.filename = public_path_child_filename(&parent.filename, &module.filename);
            scope_child_import_edits(
                &module.code,
                &parent_basename,
                &child_filenames,
                &outside.carried,
            )
        };
        apply_text_edits(&mut module, edits);
        modules.push(module);
    }
    modules
}

/// Namespace a generated child beneath the public entry's stem.
///
/// Top-level public-path promotion and recursive scope splitting share this
/// layout so `assets/chunk.js` owns children below `assets/chunk/`.
pub(super) fn public_path_child_filename(
    public_entry_filename: &str,
    child_filename: &str,
) -> String {
    let (parent_dir, parent_stem, _) = split_parent_path_parts(public_entry_filename);
    if parent_dir.is_empty() {
        format!("{parent_stem}/{child_filename}")
    } else {
        format!("{parent_dir}/{parent_stem}/{child_filename}")
    }
}

/// The input ranges that `ranges` of the parent's code came from, or `None`
/// when the parent has no input offsets. Every run that splits nested modules
/// records them (see `prepare_detected_input`), so the result does not depend
/// on whether output source maps were requested.
fn input_ranges(parent: &UnpackedModule, ranges: &[(u32, u32)]) -> Option<Vec<(u32, u32)>> {
    Some(match InputOffsets::of(parent)? {
        InputOffsets::Verbatim(start) => ranges
            .iter()
            .map(|&(lo, hi)| (start + lo, start + hi))
            .collect(),
        InputOffsets::Printed(points) => {
            map_generated_ranges_to_source(points, ranges).unwrap_or_default()
        }
    })
}

fn map_generated_ranges_to_source(
    mappings: &[GeneratedSourceMapPoint],
    generated_ranges: &[(u32, u32)],
) -> Option<Vec<(u32, u32)>> {
    if mappings.is_empty() || generated_ranges.is_empty() {
        return None;
    }

    let mut source_ranges = Vec::new();
    for &(generated_start, generated_end) in generated_ranges {
        if generated_start >= generated_end {
            continue;
        }

        let start = mappings.partition_point(|point| point.generated_offset < generated_start);
        let end = mappings.partition_point(|point| point.generated_offset < generated_end);
        if start >= end {
            continue;
        }

        for idx in start..end {
            let source_start = mappings[idx].source_offset;
            // Only use the next mapping's source_offset as our end when it
            // falls inside the same generated range (idx + 1 < end).
            // Beyond that boundary the next mapping belongs to a different
            // child module and would over-claim provenance.
            let source_end = if idx + 1 < end {
                mappings[idx + 1].source_offset.max(source_start)
            } else {
                let generated_remaining = generated_end - mappings[idx].generated_offset;
                source_start.saturating_add(generated_remaining)
            };
            if source_start < source_end {
                source_ranges.push((source_start, source_end));
            }
        }
    }

    if source_ranges.is_empty() {
        return None;
    }
    Some(coalesce_ranges(source_ranges))
}

fn coalesce_ranges(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    ranges.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for (start, end) in ranges {
        match out.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out
}

fn split_parent_path_parts(filename: &str) -> (String, String, String) {
    let normalized = filename.replace('\\', "/");
    let (parent, basename) = normalized
        .rsplit_once('/')
        .map(|(parent, basename)| (parent.to_string(), basename))
        .unwrap_or_else(|| (String::new(), normalized.as_str()));
    // The stem names the children's directory. `...js` would otherwise give
    // the stem `..`, and children named below it would climb out of the
    // parent's directory; `a..js` gives `a.`, which Windows strips to `a`.
    let stem = basename.rsplit_once('.').map_or("", |(stem, _)| stem);
    let stem = sanitize_relative_path(stem, "module");
    (parent, stem, basename.to_string())
}

/// Replace `start..end` ranges (sorted, non-overlapping) and keep the
/// module's points aligned: points after an edit shift, points inside drop.
fn apply_text_edits(module: &mut UnpackedModule, edits: Vec<(usize, usize, String)>) {
    for (start, end, replacement) in edits.into_iter().rev() {
        let delta = replacement.len() as i64 - (end - start) as i64;
        module.code.replace_range(start..end, &replacement);
        module.generated_source_map.retain_mut(|point| {
            let offset = point.generated_offset as usize;
            if offset < start {
                true
            } else if offset < end {
                offset == start
            } else {
                point.generated_offset = (offset as i64 + delta) as u32;
                true
            }
        });
    }
}

fn scope_entry_import_edits(
    code: &str,
    entry_import_dir: &str,
    child_filenames: &HashSet<String>,
) -> Vec<(usize, usize, String)> {
    let mut edits = Vec::new();
    for child_filename in child_filenames {
        for keyword in ["from", "import"] {
            let old = format!("{keyword} \"./{child_filename}\"");
            let new = format!("{keyword} \"./{entry_import_dir}/{child_filename}\"");
            edits.extend(
                code.match_indices(&old)
                    .map(|(start, _)| (start, start + old.len(), new.clone())),
            );
        }
    }
    edits.sort_by_key(|&(start, ..)| start);
    edits
}

fn scope_child_import_edits(
    code: &str,
    parent_basename: &str,
    child_filenames: &HashSet<String>,
    carried: &HashSet<String>,
) -> Vec<(usize, usize, String)> {
    relative_imports(code, parent_basename)
        .unwrap_or_default()
        .into_iter()
        .filter(|import| !carried.contains(&import.specifier))
        .filter_map(|import| {
            if import.specifier == "./entry.js" {
                return Some((import.start, import.end, format!("../{parent_basename}")));
            }

            // A child sits one directory below its parent, whose directory
            // every specifier but a child's name is written from.
            let specifier = import.specifier.as_str();
            let from_parent = specifier.strip_prefix("./").unwrap_or(specifier);
            if child_filenames.contains(from_parent) {
                return None;
            }
            Some((import.start, import.end, format!("../{from_parent}")))
        })
        .collect()
}

/// Whether every module of a split parses and each relative import it holds
/// names an available module or one the unsplit module already imported.
fn scope_split_imports_resolve(
    modules: &[UnpackedModule],
    available_filenames: &HashSet<String>,
    outside: &OutsideImports,
) -> bool {
    // An outside import of a path that a split module now has would read as a
    // link to that module.
    if modules
        .iter()
        .any(|module| outside.targets.contains(&module.filename))
    {
        return false;
    }
    modules.iter().all(|module| {
        relative_imports(&module.code, &module.filename).is_some_and(|imports| {
            imports.iter().all(|import| {
                let target = resolve_relative_module_filename(&module.filename, &import.specifier);
                available_filenames.contains(&target)
                    || outside.targets.contains(&target)
                    || outside.carried.contains(&import.specifier)
            })
        })
    })
}

/// A `./` or `../` specifier a module names: the text between the quotes as
/// written, and its byte range.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RelativeImport {
    specifier: String,
    start: usize,
    end: usize,
}

/// The relative specifiers of `code` in source order: static imports,
/// re-exports, and `import(...)` and `require(...)` calls whose first argument
/// is a string literal. `None` when `code` does not parse.
///
/// The parser finds them, since telling code from the text of a string,
/// template, comment or regex literal (`/["']/`) takes a full tokenizer.
fn relative_imports(code: &str, filename: &str) -> Option<Vec<RelativeImport>> {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let module = parse_js(code, filename, cm.clone()).ok()?;
        let mut collector = RelativeImportCollector {
            code,
            file_start: cm.files().first()?.start_pos.0,
            imports: Vec::new(),
        };
        module.visit_with(&mut collector);
        collector.imports.sort_by_key(|import| import.start);
        Some(collector.imports)
    })
}

struct RelativeImportCollector<'a> {
    code: &'a str,
    file_start: u32,
    imports: Vec<RelativeImport>,
}

impl RelativeImportCollector<'_> {
    fn add(&mut self, source: &Str) {
        let start = (source.span.lo.0 - self.file_start) as usize + 1;
        let end = (source.span.hi.0 - self.file_start) as usize - 1;
        let specifier = &self.code[start..end];
        if specifier.starts_with("./") || specifier.starts_with("../") {
            self.imports.push(RelativeImport {
                specifier: specifier.to_string(),
                start,
                end,
            });
        }
    }
}

impl Visit for RelativeImportCollector<'_> {
    fn visit_import_decl(&mut self, import: &ImportDecl) {
        self.add(&import.src);
    }

    fn visit_named_export(&mut self, export: &NamedExport) {
        if let Some(source) = &export.src {
            self.add(source);
        }
    }

    fn visit_export_all(&mut self, export: &ExportAll) {
        self.add(&export.src);
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        let loads_a_module = match &call.callee {
            Callee::Import(_) => true,
            Callee::Expr(callee) => {
                matches!(&**callee, Expr::Ident(callee) if callee.sym == *"require")
            }
            Callee::Super(_) => false,
        };
        if loads_a_module {
            if let Some(Expr::Lit(Lit::Str(source))) = call.args.first().map(|arg| &*arg.expr) {
                self.add(source);
            }
        }
        call.visit_children_with(self);
    }
}

/// The path `specifier`, written in `from_filename`, names relative to the
/// output root. `..` segments that climb above the root stay in front.
fn relative_target(from_filename: &str, specifier: &str) -> String {
    let normalized = from_filename.replace('\\', "/");
    let mut climbs = 0usize;
    let mut parts: Vec<&str> = normalized
        .rsplit_once('/')
        .map(|(parent, _)| parent.split('/').filter(|part| !part.is_empty()).collect())
        .unwrap_or_default();
    for part in specifier.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    climbs += 1;
                }
            }
            part => parts.push(part),
        }
    }
    std::iter::repeat_n("..", climbs)
        .chain(parts)
        .collect::<Vec<_>>()
        .join("/")
}

/// [`relative_target`] with `.js` added when the path has no script extension.
fn resolve_relative_module_filename(current_filename: &str, specifier: &str) -> String {
    let mut resolved = relative_target(current_filename, specifier);
    let has_script_extension = [".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .any(|extension| resolved.ends_with(extension));
    if !has_script_extension {
        resolved.push_str(".js");
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unpacker::BundleFormat;

    #[test]
    fn source_paths_become_output_paths_below_scheme_and_project() {
        assert_eq!(
            source_output_filename("webpack://app/./src/api/request.ts"),
            "src/api/request.js"
        );
        assert_eq!(
            source_output_filename("webpack:///./src/view.jsx?abcd"),
            "src/view.js"
        );
        assert_eq!(
            source_output_filename("../../src/styles.less"),
            "src/styles.less.js"
        );
        assert_eq!(source_output_filename("webpack:///"), "module.js");
        assert_eq!(source_output_filename("src/a:b/c*d.js"), "src/a_b/c_d.js");
        assert_eq!(source_output_filename("C:/proj/a.ts"), "proj/a.js");
        assert_eq!(source_output_filename("src/aux.ts"), "src/_aux.js");
    }

    #[test]
    fn relative_specifiers_move_with_the_module_that_holds_them() {
        let edits = rebase_relative_imports(
            r#"import a from "./lib/a.js"; require("../vendor/b.js"); import "./c.js";"#,
            "src/entry.js",
            "src/feature/deep/child.js",
            &HashSet::default(),
        );
        let rebased: Vec<&str> = edits.iter().map(|(_, _, new)| new.as_str()).collect();
        assert_eq!(
            rebased,
            ["../../lib/a.js", "../../../vendor/b.js", "../../c.js"]
        );
        // A specifier that climbs above the output root keeps climbing.
        let source = r#"import x from "../x.js"; const y = import("./y.js");"#;
        let edits = rebase_relative_imports(source, "entry.js", "a/b.js", &HashSet::default());
        assert_eq!(edits[0].2, "../../x.js");
        assert_eq!(edits[1].2, "../y.js");
        // One the public-path move reads as the input wrote it stays.
        let carried = HashSet::from_iter(["../x.js".to_string()]);
        let edits = rebase_relative_imports(source, "entry.js", "a/b.js", &carried);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].2, "../y.js");
    }

    #[test]
    fn relative_imports_are_read_from_the_syntax() {
        let specifiers = |code: &str| -> Vec<String> {
            relative_imports(code, "module.js")
                .expect("the code parses")
                .into_iter()
                .map(|import| {
                    assert_eq!(&code[import.start..import.end], import.specifier);
                    import.specifier
                })
                .collect()
        };
        assert_eq!(
            specifiers(
                r#"import a from "./a.js"; import './b.js'; export { c } from "../c.js";
                export * from "./d.js"; import e from "pkg";
                const f = import(/* lazy */ "./f.js").then(() => require("./g.js"));"#
            ),
            ["./a.js", "./b.js", "../c.js", "./d.js", "./f.js", "./g.js"]
        );
        // Quotes, backticks and comment openers inside another literal.
        for literal in [
            r#"/[&<>"']/gu"#,
            r#"/["]/"#,
            "/[`]/",
            r#"/^https?:\/\//u"#,
            r#"/[/*]/"#,
            r#"`a ${b ? `"` : "'"} c`"#,
        ] {
            assert_eq!(
                specifiers(&format!("const é = {literal}; import(\"./lazy.js\");")),
                ["./lazy.js"],
                "{literal}"
            );
        }
        // Text that only looks like an import.
        assert!(specifiers(
            r#"const a = 'import("./a.js")'; // import "./b.js"
            const c = `from "./c.js"`; const d = /from "./;"#
        )
        .is_empty());
        assert_eq!(relative_imports("const = ;", "module.js"), None);
    }

    #[test]
    fn script_extensions_resolve_as_written() {
        assert_eq!(
            resolve_relative_module_filename("src/app/view.js", "../Shell.jsx"),
            "src/Shell.jsx"
        );
        assert_eq!(
            resolve_relative_module_filename("src/app/view.js", "./data.json"),
            "src/app/data.json.js"
        );
        assert_eq!(
            resolve_relative_module_filename("view.js", "../lib/a.js"),
            "../lib/a.js"
        );
    }

    #[test]
    fn child_filenames_never_climb_out_of_a_dot_stem_parent() {
        assert_eq!(
            public_path_child_filename("a/...js", "chunk_x.js"),
            "a/module/chunk_x.js"
        );
        assert_eq!(
            public_path_child_filename("..js", "chunk_x.js"),
            "module/chunk_x.js"
        );
        assert_eq!(
            public_path_child_filename("assets/chunk.js", "chunk_x.js"),
            "assets/chunk/chunk_x.js"
        );
        // A directory name keeps no trailing dot or space.
        assert_eq!(
            public_path_child_filename("....js", "chunk_x.js"),
            ".._/chunk_x.js"
        );
    }

    #[test]
    fn text_edits_shift_later_points_and_drop_replaced_ones() {
        let mut module = UnpackedModule {
            code: "import a from \"./x.js\";\nuse(a);".to_string(),
            generated_source_map: vec![
                GeneratedSourceMapPoint {
                    generated_offset: 0,
                    source_offset: 100,
                },
                GeneratedSourceMapPoint {
                    generated_offset: 14,
                    source_offset: 114,
                },
                GeneratedSourceMapPoint {
                    generated_offset: 17,
                    source_offset: 117,
                },
                GeneratedSourceMapPoint {
                    generated_offset: 24,
                    source_offset: 124,
                },
            ],
            ..Default::default()
        };
        apply_text_edits(&mut module, vec![(14, 22, "\"../x.js\"".to_string())]);
        assert_eq!(module.code, "import a from \"../x.js\";\nuse(a);");
        let offsets: Vec<_> = module
            .generated_source_map
            .iter()
            .map(|point| (point.generated_offset, point.source_offset))
            .collect();
        // The specifier start keeps its point, 17 fell inside the replaced
        // text, and 24 (`use`) moved by the one added byte.
        assert_eq!(offsets, vec![(0, 100), (14, 114), (25, 124)]);
    }

    #[test]
    fn disabled_nested_scope_split_preserves_detected_module() {
        let result = UnpackResult {
            modules: vec![UnpackedModule {
                id: "100".to_string(),
                is_entry: false,
                code: nested_scope_hoist_fixture(),
                filename: "module-100.js".to_string(),
                ..Default::default()
            }],
            report_import_cycle_warnings: true,
            external_consumers: false,
            format: BundleFormat::Webpack5,
        };

        let output = maybe_split_scope_hoisted_modules(
            result,
            false,
            scope_hoist::ScopeHoistRenderMode::Executable,
            SourcePositions::Discard,
            RewriteLevel::Aggressive,
        );

        assert_eq!(output.modules.len(), 1);
        assert_eq!(output.modules[0].id, "100");
        assert_eq!(output.modules[0].filename, "module-100.js");
        assert!(output.report_import_cycle_warnings);
    }

    #[test]
    fn enabled_nested_scope_split_namespaces_child_modules() {
        let result = UnpackResult {
            modules: vec![UnpackedModule {
                id: "100".to_string(),
                is_entry: false,
                code: nested_scope_hoist_fixture(),
                filename: "module-100.js".to_string(),
                ..Default::default()
            }],
            report_import_cycle_warnings: true,
            external_consumers: false,
            format: BundleFormat::Webpack5,
        };

        let output = maybe_split_scope_hoisted_modules(
            result,
            true,
            scope_hoist::ScopeHoistRenderMode::Executable,
            SourcePositions::Discard,
            RewriteLevel::Aggressive,
        );
        let names: HashSet<_> = output
            .modules
            .iter()
            .map(|module| module.filename.as_str())
            .collect();

        assert!(
            output.modules.len() > 1,
            "aggressive nested split should split fixture, got {:?}",
            names
        );
        assert!(names.contains("module-100.js"));
        assert!(
            names.iter().any(|name| name.starts_with("module-100/")),
            "child modules should be namespaced under parent filename: {:?}",
            names
        );
        assert!(
            !output.report_import_cycle_warnings,
            "recursive scope split output should opt out of cycle diagnostics"
        );
    }

    /// The nested fixture with one helper that reads an import of `source`.
    fn nested_fixture_importing(source: &str) -> String {
        format!(
            "import {{ seed }} from \"{source}\";\n{}",
            nested_scope_hoist_fixture().replace("return 1;", "return seed;")
        )
    }

    fn split_nested(code: String, moves_to_public_path: bool) -> Vec<UnpackedModule> {
        maybe_split_scope_hoisted_modules_excluding(
            UnpackResult {
                modules: vec![UnpackedModule {
                    id: "100".to_string(),
                    code,
                    filename: "module-100.js".to_string(),
                    ..Default::default()
                }],
                report_import_cycle_warnings: true,
                external_consumers: false,
                format: BundleFormat::Esbuild,
            },
            scope_hoist::ScopeHoistRenderMode::Executable,
            &HashSet::default(),
            SourcePositions::Discard,
            RewriteLevel::Aggressive,
            None,
            moves_to_public_path,
        )
        .modules
    }

    #[test]
    fn nested_split_keeps_an_import_from_outside_the_bundle() {
        for (source, rebased) in [
            ("./shared.js", "../shared.js"),
            ("./shared.js?v=1", "../shared.js?v=1"),
            ("../lib/shared.js", "../../lib/shared.js"),
        ] {
            // Modules that move to a public path later keep the specifier as
            // the input wrote it: the move rebases it from the input's path.
            for (moves_to_public_path, expected) in [(false, rebased), (true, source)] {
                let modules = split_nested(nested_fixture_importing(source), moves_to_public_path);
                assert!(modules.len() > 1, "{source} keeps the module whole");
                let child = modules
                    .iter()
                    .find(|module| module.code.contains("return seed"))
                    .expect("one child holds the helper");
                assert!(child.filename.starts_with("module-100/"));
                assert!(
                    child.code.contains(&format!("from \"{expected}\"")),
                    "{expected}:\n{}",
                    child.code
                );
            }
        }
    }

    #[test]
    fn nested_split_keeps_a_dynamic_import_after_a_regex_with_a_quote() {
        let code = nested_scope_hoist_fixture()
            .replace("return 1;", r#"return /[&<>"']/u.test("x") ? 1 : 0;"#)
            .replace("return 10;", r#"import("./lazy.js"); return 10;"#);
        let modules = split_nested(code, false);
        assert!(modules.len() > 1, "the import keeps the module whole");
        let holder = modules
            .iter()
            .find(|module| module.code.contains("lazy.js"))
            .expect("one module holds the import");
        let imports = relative_imports(&holder.code, &holder.filename).expect("it parses");
        assert!(imports.iter().any(|import| {
            resolve_relative_module_filename(&holder.filename, &import.specifier) == "lazy.js"
        }));
    }

    #[test]
    fn nested_split_is_refused_when_the_module_imports_a_split_name() {
        // The split gives these names and this path to its own modules, so
        // the import could not be told from a link.
        let split = split_nested(nested_fixture_importing("./shared.js"), false);
        assert!(split
            .iter()
            .any(|module| module.filename == "module-100/chunk_helperA1.js"));
        for source in [
            "./chunk_helperA1.js",
            "./entry.js",
            "./module-100/chunk_helperA1.js",
        ] {
            for moves_to_public_path in [false, true] {
                let modules = split_nested(nested_fixture_importing(source), moves_to_public_path);
                assert_eq!(modules.len(), 1, "{source}");
            }
        }
    }

    #[test]
    fn an_import_only_the_split_has_must_resolve() {
        let parent = UnpackedModule {
            code: "import { seed } from \"./shared.js\";".to_string(),
            filename: "module-100.js".to_string(),
            ..Default::default()
        };
        let bundle = HashSet::from_iter([parent.filename.clone()]);
        for moves_to_public_path in [false, true] {
            let outside = OutsideImports::of(
                &parent,
                &parent_imports(&parent),
                &bundle,
                moves_to_public_path,
            );
            let resolves = |child_import: &str| {
                let split = vec![
                    UnpackedModule {
                        is_entry: true,
                        code: "import { a } from \"./chunk_a.js\";".to_string(),
                        filename: "entry.js".to_string(),
                        ..Default::default()
                    },
                    UnpackedModule {
                        code: format!(
                            "import {{ seed }} from \"./shared.js\"; import \"{child_import}\"; export const a = seed;"
                        ),
                        filename: "chunk_a.js".to_string(),
                        ..Default::default()
                    },
                ];
                let modules = namespace_scope_hoisted_split(&parent, split, &outside);
                let available = modules
                    .iter()
                    .map(|module| module.filename.clone())
                    .collect();
                scope_split_imports_resolve(&modules, &available, &outside)
            };
            assert!(resolves("./entry.js"));
            assert!(!resolves("./chunk_gone.js"));
        }
    }

    #[test]
    fn nested_inspection_split_keeps_cyclic_clusters_separate() {
        let split = |render_mode| {
            maybe_split_scope_hoisted_modules(
                UnpackResult {
                    modules: vec![UnpackedModule {
                        id: "100".to_string(),
                        is_entry: false,
                        code: nested_scope_hoist_cycle_fixture(),
                        filename: "module-100.js".to_string(),
                        ..Default::default()
                    }],
                    report_import_cycle_warnings: true,
                    external_consumers: false,
                    format: BundleFormat::Webpack5,
                },
                true,
                render_mode,
                crate::unpacker::SourcePositions::Discard,
                RewriteLevel::Aggressive,
            )
        };

        let safe = split(scope_hoist::ScopeHoistRenderMode::Executable);
        let inspection = split(scope_hoist::ScopeHoistRenderMode::Inspect);

        // The segments and the entry that loads them, with imports that only
        // point backwards.
        assert_eq!(safe.modules.len(), 6);
        assert!(safe
            .modules
            .iter()
            .all(|module| !module.code.contains("../module-100.js")));
        assert_eq!(
            inspection.modules.len(),
            6,
            "inspection mode should retain the finer cyclic clusters"
        );
        assert!(inspection
            .modules
            .iter()
            .any(|module| module.code.contains("../module-100.js")));
    }

    #[test]
    fn namespace_scope_split_keeps_parent_filename_and_rewrites_entry_imports() {
        let parent = UnpackedModule {
            id: "11111".to_string(),
            is_entry: false,
            code: String::new(),
            filename: "module-11111.js".to_string(),
            ..Default::default()
        };
        let split_modules = vec![
            UnpackedModule {
                id: "entry".to_string(),
                is_entry: true,
                code: r#"import { value } from "./chunk_value.js";
console.log(value);
"#
                .to_string(),
                filename: "entry.js".to_string(),
                ..Default::default()
            },
            UnpackedModule {
                id: "chunk_value".to_string(),
                is_entry: false,
                code: r#"import { init } from "./entry.js";
import { other } from "./chunk_other.js";
import sibling from "./module-44444.js";
const siblingCjs = require("./module-44444.js");
const literal = 'require("./module-44444.js")';
// from "./module-44444.js";
export const value = init + 1;
"#
                .to_string(),
                filename: "chunk_value.js".to_string(),
                ..Default::default()
            },
            UnpackedModule {
                id: "chunk_other".to_string(),
                is_entry: false,
                code: r#"export const other = 1;
"#
                .to_string(),
                filename: "chunk_other.js".to_string(),
                ..Default::default()
            },
        ];

        let outside = OutsideImports::default();
        let modules = namespace_scope_hoisted_split(&parent, split_modules, &outside);
        assert_eq!(modules[0].id, "11111");
        assert_eq!(modules[0].filename, "module-11111.js");
        assert!(
            modules[0]
                .code
                .contains(r#"from "./module-11111/chunk_value.js""#),
            "entry imports should target the namespaced child chunk:\n{}",
            modules[0].code
        );
        assert_eq!(modules[1].id, "11111/chunk_value");
        assert_eq!(modules[1].filename, "module-11111/chunk_value.js");
        assert!(
            modules[1].code.contains(r#"from "../module-11111.js""#),
            "child imports of split entry should target the preserved parent filename:\n{}",
            modules[1].code
        );
        assert!(
            modules[1].code.contains(r#"from "./chunk_other.js""#),
            "child-to-child imports should stay within the namespaced child dir:\n{}",
            modules[1].code
        );
        assert!(
            modules[1].code.contains(r#"from "../module-44444.js""#),
            "child imports of external sibling modules should point out of the child dir:\n{}",
            modules[1].code
        );
        assert!(
            modules[1].code.contains(r#"require("../module-44444.js")"#),
            "child require() calls of external sibling modules should point out of the child dir:\n{}",
            modules[1].code
        );
        assert!(
            modules[1]
                .code
                .contains(r#"const literal = 'require("./module-44444.js")';"#),
            "import-looking text in string literals should not be rewritten:\n{}",
            modules[1].code
        );
        assert!(
            modules[1].code.contains(r#"// from "./module-44444.js";"#),
            "import-looking text in comments should not be rewritten:\n{}",
            modules[1].code
        );

        let mut available: HashSet<String> = modules
            .iter()
            .map(|module| module.filename.clone())
            .collect();
        available.insert("module-44444.js".to_string());
        assert!(scope_split_imports_resolve(&modules, &available, &outside));

        let missing_entry = HashSet::from_iter(["module-11111/chunk_value.js".to_string()]);
        assert!(!scope_split_imports_resolve(
            &modules,
            &missing_entry,
            &outside
        ));
    }

    #[test]
    fn namespace_scope_split_maps_inspection_context_separately() {
        let parent = UnpackedModule {
            id: "100".to_string(),
            filename: "module-100.js".to_string(),
            source_input: "bundle.js".to_string(),
            mapped_in_every_mode: true,
            generated_source_map: vec![
                GeneratedSourceMapPoint {
                    generated_offset: 0,
                    source_offset: 100,
                },
                GeneratedSourceMapPoint {
                    generated_offset: 10,
                    source_offset: 110,
                },
                GeneratedSourceMapPoint {
                    generated_offset: 20,
                    source_offset: 120,
                },
                GeneratedSourceMapPoint {
                    generated_offset: 30,
                    source_offset: 130,
                },
            ],
            ..Default::default()
        };
        let split_modules = vec![
            UnpackedModule {
                id: "left".to_string(),
                filename: "chunk_left.js".to_string(),
                source_ranges: vec![(10, 20)],
                inspection_context_ranges: vec![(0, 30)],
                ..Default::default()
            },
            UnpackedModule {
                id: "right".to_string(),
                filename: "chunk_right.js".to_string(),
                source_ranges: vec![(20, 30)],
                inspection_context_ranges: vec![(0, 30)],
                ..Default::default()
            },
        ];

        let outside = OutsideImports::default();
        let modules = namespace_scope_hoisted_split(&parent, split_modules, &outside);
        assert_eq!(modules[0].source_ranges, vec![(110, 120)]);
        assert_eq!(modules[1].source_ranges, vec![(120, 130)]);
        assert_eq!(modules[0].inspection_context_ranges, vec![(100, 130)]);
        assert_eq!(
            modules[0].inspection_context_ranges,
            modules[1].inspection_context_ranges
        );
        assert!(modules
            .iter()
            .all(|module| module.generated_source_map.is_empty()
                && module.source_input == "bundle.js"));

        let without_map = namespace_scope_hoisted_split(
            &UnpackedModule {
                id: "200".to_string(),
                filename: "module-200.js".to_string(),
                source_ranges: vec![(500, 600)],
                ..Default::default()
            },
            vec![UnpackedModule {
                id: "child".to_string(),
                filename: "chunk_child.js".to_string(),
                source_ranges: vec![(10, 20)],
                inspection_context_ranges: vec![(0, 30)],
                ..Default::default()
            }],
            &outside,
        );
        assert_eq!(without_map[0].source_ranges, vec![(500, 600)]);
        assert!(without_map[0].inspection_context_ranges.is_empty());
    }

    #[test]
    fn scope_split_parse_guard_rejects_invalid_child_modules() {
        let modules = vec![
            UnpackedModule {
                id: "entry".to_string(),
                is_entry: true,
                code: r#"import { value } from "./chunk_value.js";
console.log(value);
"#
                .to_string(),
                filename: "entry.js".to_string(),
                ..Default::default()
            },
            UnpackedModule {
                id: "chunk_value".to_string(),
                is_entry: false,
                code: "const = ;".to_string(),
                filename: "chunk_value.js".to_string(),
                ..Default::default()
            },
        ];

        let available = modules
            .iter()
            .map(|module| module.filename.clone())
            .collect();
        assert!(
            !scope_split_imports_resolve(&modules, &available, &OutsideImports::default()),
            "invalid nested split output should be rejected before CLI unpack fails"
        );
    }

    #[test]
    fn esm_recovered_nested_split_runs_rules_at_requested_level() {
        let code = nested_scope_hoist_fixture().replace(
            "function helperA1() { return 1; }",
            "function helperA1() { return (0, Math.max)(1, 2); }",
        );
        let render = |level| {
            split_esm_recovered_scope_hoisted_module(
                &code,
                "module-100.js",
                scope_hoist::ScopeHoistRenderMode::Executable,
                SourcePositions::Discard,
                level,
            )
            .expect("fixture should split")
            .modules
            .into_iter()
            .map(|module| module.code)
            .collect::<Vec<_>>()
            .join("\n")
        };

        let minimal = render(RewriteLevel::Minimal);
        assert!(
            minimal.contains("(0, Math.max)(1, 2)"),
            "minimal keeps the receiverless member call:\n{minimal}"
        );
        let standard = render(RewriteLevel::Standard);
        assert!(
            standard.contains("Math.max(1, 2)") && !standard.contains("(0, Math.max)"),
            "standard folds the member call:\n{standard}"
        );
    }

    #[test]
    fn nested_inspection_split_needs_more_than_effect_imports() {
        let split = |exports: &str| {
            let code = format!(
                r#"
                function a1() {{ return 1; }}
                function a2() {{ return a1() + 1; }}
                function a3() {{ return a2() * 2; }}
                function a4() {{ return a3() + 3; }}
                function a5() {{ return a4() - 1; }}
                function a6() {{ return a5() - 1; }}
                function a7() {{ return a6() - 1; }}
                function a8() {{ return a7() - 1; }}
                function a9() {{ return a8() - 1; }}
                function a10() {{ return a9() - 1; }}
                track(a10());
                const label = "ready";
                {exports}
                "#
            );
            let module = UnpackedModule {
                id: "100".to_string(),
                filename: "module-100.js".to_string(),
                code,
                ..Default::default()
            };
            split_nested_scope_hoisted_module(
                &module,
                scope_hoist::ScopeHoistRenderMode::Inspect,
                SourcePositions::Discard,
                RewriteLevel::Standard,
            )
        };
        assert!(
            split("").is_none(),
            "an entry that only imports its child for effects is no split"
        );
        assert!(
            split("export { a3 };").is_some(),
            "an entry that links to its child by name keeps the split"
        );
    }

    fn nested_scope_hoist_fixture() -> String {
        r#"
            function helperA1() { return 1; }
            function helperA2() { return helperA1() + 1; }
            function helperA3() { return helperA2() * 2; }
            function helperA4() { return helperA3() + 5; }
            function publicA() { return helperA4(); }

            function helperB1() { return 10; }
            function helperB2() { return helperB1() + 10; }
            function helperB3() { return helperB2() * 20; }
            function helperB4() { return helperB3() + 50; }
            function publicB() { return helperB4(); }

            const result = publicA() + publicB();
            export { result };
        "#
        .to_string()
    }

    fn nested_scope_hoist_cycle_fixture() -> String {
        r#"
            class A {}
            const x1 = 1; function f1() { return x1; }
            const x2 = 2; function f2() { return x2; }
            const x3 = 3; function f3() { return x3; }
            const x4 = 4; function f4() { return x4; }
            function make() { return new A(); }
            const result = make();
            console.log(result, f1(), f2(), f3(), f4());
            export { result };
        "#
        .to_string()
    }
}
