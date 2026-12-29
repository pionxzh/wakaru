//! Heuristic splitting of scope-hoisted modules inside detected bundles.
//!
//! Detector output modules can themselves be scope-hoisted concatenations
//! (esbuild/Bun style). When this aggressive-only pass is enabled, each
//! extracted module is re-examined and split further when the result still
//! resolves.

use crate::collections::HashSet;

use swc_core::common::{sync::Lrc, Mark, SourceMap, GLOBALS};
use swc_core::ecma::transforms::base::resolver;
use swc_core::ecma::visit::VisitMutWith;

use super::super::io::parse_js;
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
    maybe_split_scope_hoisted_modules_excluding(
        result,
        enabled,
        render_mode,
        &HashSet::default(),
        positions,
        level,
        None,
    )
}

pub(super) fn maybe_split_scope_hoisted_modules_excluding(
    result: UnpackResult,
    enabled: bool,
    render_mode: scope_hoist::ScopeHoistRenderMode,
    excluded_filenames: &HashSet<String>,
    positions: SourcePositions,
    level: RewriteLevel,
    by_source: Option<&InputOrigin>,
) -> UnpackResult {
    if !enabled {
        return result;
    }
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
                let split_modules = adopt_source_split(&module, split.modules);
                let mut available_filenames = taken.clone();
                available_filenames
                    .extend(split_modules.iter().map(|module| module.filename.clone()));
                // A specifier the unsplit module could not resolve either
                // (an id outside the input) may stay unresolved.
                available_filenames.extend(
                    extract_static_relative_imports(&module.code)
                        .into_iter()
                        .filter_map(|spec| {
                            resolve_relative_module_filename(&module.filename, &spec)
                        })
                        .filter(|filename| !taken.contains(filename)),
                );
                if scope_split_imports_resolve(&split_modules, &available_filenames)
                    && scope_split_modules_parse(&split_modules)
                {
                    did_split = true;
                    taken.extend(split_modules.iter().map(|module| module.filename.clone()));
                    modules.extend(split_modules);
                    continue;
                }
            }
        }
        match split_nested_scope_hoisted_module(&module, render_mode, positions, level) {
            Some(split) => {
                let parent_filename = module.filename.clone();
                let split_modules = namespace_scope_hoisted_split(&module, split.modules);
                let mut available_filenames = original_filenames.clone();
                available_filenames.remove(&parent_filename);
                available_filenames
                    .extend(split_modules.iter().map(|module| module.filename.clone()));
                if scope_split_imports_resolve(&split_modules, &available_filenames)
                    && scope_split_modules_parse(&split_modules)
                {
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
    if raw_split.as_ref().is_some_and(is_usable_nested_split) {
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
    .filter(is_usable_nested_split)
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
/// `src/a.js`), with `.` and `..` segments dropped and a script extension
/// replaced by `.js`.
fn source_output_filename(source: &str) -> String {
    let path = source.split(['?', '#']).next().unwrap_or("");
    let path = path.split_once("://").map_or(path, |(_, rest)| rest);
    let path = path.split_once("/./").map_or(path, |(_, rest)| rest);
    let segments: Vec<String> = path
        .replace('\\', "/")
        .split('/')
        .filter(|segment| !matches!(*segment, "" | "." | ".."))
        .map(|segment| {
            segment
                .chars()
                .map(|ch| match ch {
                    ':' | '*' | '"' | '<' | '>' | '|' => '_',
                    ch if ch.is_control() => '_',
                    ch => ch,
                })
                .collect()
        })
        .collect();
    let Some((last, dirs)) = segments.split_last() else {
        return "module.js".to_string();
    };
    let stem = [".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .find_map(|extension| last.strip_suffix(extension))
        .filter(|stem| !stem.is_empty())
        .unwrap_or(last);
    let mut filename = dirs.join("/");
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
) -> Vec<UnpackedModule> {
    split_modules
        .into_iter()
        .map(|mut module| {
            module.source_ranges = if parent.mapped_in_every_mode {
                map_generated_ranges_to_source(&parent.generated_source_map, &module.source_ranges)
                    .unwrap_or_default()
            } else {
                parent.source_ranges.clone()
            };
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
                let edits =
                    rebase_relative_imports(&module.code, &parent.filename, &module.filename);
                apply_text_edits(&mut module, edits);
            }
            module
        })
        .collect()
}

/// Edits that rewrite each relative specifier of `code`, written for a module
/// at `from_filename`, for a module at `to_filename` instead.
fn rebase_relative_imports(
    code: &str,
    from_filename: &str,
    to_filename: &str,
) -> Vec<(usize, usize, String)> {
    let from_dir: Vec<&str> = from_filename
        .rsplit_once('/')
        .map(|(dir, _)| dir.split('/').filter(|part| !part.is_empty()).collect())
        .unwrap_or_default();
    scan_static_relative_imports(code)
        .into_iter()
        .filter_map(|import| {
            // The target relative to the output root; `..` segments that
            // climb above it stay in front.
            let mut climbs = 0usize;
            let mut parts: Vec<&str> = from_dir.clone();
            for part in import.specifier.split('/') {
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
            let target = std::iter::repeat_n("..", climbs)
                .chain(parts)
                .collect::<Vec<_>>()
                .join("/");
            let rebased = scope_hoist::relative_import_specifier(to_filename, &target);
            (rebased != import.specifier).then_some((import.start, import.end, rebased))
        })
        .collect()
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
    use swc_core::ecma::ast::{Expr, Ident, UnaryExpr, UnaryOp};
    use swc_core::ecma::visit::{Visit, VisitWith};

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
        let has_generated_map = parent.mapped_in_every_mode;
        let source_ranges = if has_generated_map {
            map_generated_ranges_to_source(&parent.generated_source_map, &module.source_ranges)
                .unwrap_or_default()
        } else {
            parent.source_ranges.clone()
        };
        let inspection_context_ranges = if has_generated_map {
            map_generated_ranges_to_source(
                &parent.generated_source_map,
                &module.inspection_context_ranges,
            )
            .unwrap_or_default()
        } else {
            // Copying the parent's whole provenance is a conservative module
            // fallback, but would falsely merge every nested context. Context
            // is useful only when its narrower ranges map back exactly.
            Vec::new()
        };
        module.source_ranges = source_ranges;
        module.inspection_context_ranges = inspection_context_ranges;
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
            scope_child_import_edits(&module.code, &parent_basename, &child_filenames)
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
    let stem = basename
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        // `...js` would otherwise give the stem `..`, and children named below it would
        // climb out of the parent's directory.
        .filter(|stem| !matches!(*stem, "" | "." | ".."))
        .unwrap_or("module")
        .to_string();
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
        let old = format!("from \"./{child_filename}\"");
        let new = format!("from \"./{entry_import_dir}/{child_filename}\"");
        edits.extend(
            code.match_indices(&old)
                .map(|(start, _)| (start, start + old.len(), new.clone())),
        );
    }
    edits.sort_by_key(|&(start, ..)| start);
    edits
}

fn scope_child_import_edits(
    code: &str,
    parent_basename: &str,
    child_filenames: &HashSet<String>,
) -> Vec<(usize, usize, String)> {
    scan_static_relative_imports(code)
        .into_iter()
        .filter_map(|import| {
            if import.specifier == "./entry.js" {
                return Some((import.start, import.end, format!("../{parent_basename}")));
            }

            let child_or_sibling = import.specifier.strip_prefix("./")?;
            if child_filenames.contains(child_or_sibling) {
                return None;
            }
            Some((import.start, import.end, format!("../{child_or_sibling}")))
        })
        .collect()
}

fn scope_split_imports_resolve(
    modules: &[UnpackedModule],
    available_filenames: &HashSet<String>,
) -> bool {
    modules.iter().all(|module| {
        extract_static_relative_imports(&module.code)
            .into_iter()
            .all(|spec| {
                resolve_relative_module_filename(&module.filename, &spec)
                    .is_some_and(|filename| available_filenames.contains(&filename))
            })
    })
}

fn scope_split_modules_parse(modules: &[UnpackedModule]) -> bool {
    modules.iter().all(|module| {
        GLOBALS.set(&Default::default(), || {
            let cm: Lrc<SourceMap> = Default::default();
            parse_js(&module.code, &module.filename, cm).is_ok()
        })
    })
}

fn extract_static_relative_imports(code: &str) -> Vec<String> {
    scan_static_relative_imports(code)
        .into_iter()
        .map(|import| import.specifier)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StaticRelativeImport {
    specifier: String,
    start: usize,
    end: usize,
}

fn scan_static_relative_imports(code: &str) -> Vec<StaticRelativeImport> {
    let mut imports = Vec::new();
    let bytes = code.as_bytes();
    let mut index = 0;

    while index < bytes.len() {
        match bytes[index] {
            b'\'' | b'"' => {
                index = skip_quoted(code, index);
                continue;
            }
            b'`' => {
                index = skip_template_literal(code, index);
                continue;
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                index = skip_line_comment(code, index + 2);
                continue;
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index = skip_block_comment(code, index + 2);
                continue;
            }
            _ => {}
        }

        if starts_with_keyword(code, index, "from") {
            if let Some(import) = scan_quoted_specifier(code, skip_ascii_ws(code, index + 4)) {
                imports.push(import);
                index += 4;
                continue;
            }
        } else if starts_with_keyword(code, index, "import") {
            if let Some(import) = scan_quoted_specifier(code, skip_ascii_ws(code, index + 6)) {
                imports.push(import);
                index += 6;
                continue;
            }
        } else if starts_with_keyword(code, index, "require") {
            if let Some(import) = scan_require_specifier(code, index + 7) {
                imports.push(import);
                index += 7;
                continue;
            }
        }

        index += 1;
    }

    imports
}

fn starts_with_keyword(code: &str, index: usize, keyword: &str) -> bool {
    let after = index + keyword.len();
    if after > code.len() || !code.is_char_boundary(index) || !code.is_char_boundary(after) {
        return false;
    }

    code[index..].starts_with(keyword)
        && !code[..index]
            .bytes()
            .next_back()
            .is_some_and(is_js_ident_continue)
        && !code[index + keyword.len()..]
            .bytes()
            .next()
            .is_some_and(is_js_ident_continue)
}

fn is_js_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$')
}

fn skip_ascii_ws(code: &str, mut index: usize) -> usize {
    let bytes = code.as_bytes();
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    index
}

fn scan_require_specifier(code: &str, index: usize) -> Option<StaticRelativeImport> {
    let index = skip_ascii_ws(code, index);
    if code.as_bytes().get(index) != Some(&b'(') {
        return None;
    }
    scan_quoted_specifier(code, skip_ascii_ws(code, index + 1))
}

fn scan_quoted_specifier(code: &str, index: usize) -> Option<StaticRelativeImport> {
    let quote = *code.as_bytes().get(index)?;
    if !matches!(quote, b'\'' | b'"') {
        return None;
    }
    let start = index + 1;
    let end = find_quoted_end(code, index)?;
    let specifier = &code[start..end];
    if !(specifier.starts_with("./") || specifier.starts_with("../")) {
        return None;
    }
    Some(StaticRelativeImport {
        specifier: specifier.to_string(),
        start,
        end,
    })
}

fn find_quoted_end(code: &str, index: usize) -> Option<usize> {
    let quote = *code.as_bytes().get(index)?;
    let bytes = code.as_bytes();
    let mut cursor = index + 1;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'\\' => cursor = cursor.saturating_add(2),
            byte if byte == quote => return Some(cursor),
            _ => cursor += 1,
        }
    }
    None
}

fn skip_quoted(code: &str, index: usize) -> usize {
    find_quoted_end(code, index)
        .map(|end| end + 1)
        .unwrap_or(code.len())
}

fn skip_template_literal(code: &str, index: usize) -> usize {
    let bytes = code.as_bytes();
    let mut cursor = index + 1;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'\\' => cursor = cursor.saturating_add(2),
            b'`' => return cursor + 1,
            _ => cursor += 1,
        }
    }
    code.len()
}

fn skip_line_comment(code: &str, index: usize) -> usize {
    code[index..]
        .find('\n')
        .map(|offset| index + offset + 1)
        .unwrap_or(code.len())
}

fn skip_block_comment(code: &str, index: usize) -> usize {
    code[index..]
        .find("*/")
        .map(|offset| index + offset + 2)
        .unwrap_or(code.len())
}

fn resolve_relative_module_filename(current_filename: &str, specifier: &str) -> Option<String> {
    let normalized_current = current_filename.replace('\\', "/");
    let mut parts: Vec<&str> = normalized_current
        .rsplit_once('/')
        .map(|(parent, _)| parent.split('/').filter(|part| !part.is_empty()).collect())
        .unwrap_or_default();

    for part in specifier.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }

    let mut resolved = parts.join("/");
    let has_script_extension = [".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .any(|extension| resolved.ends_with(extension));
    if !has_script_extension {
        resolved.push_str(".js");
    }
    Some(resolved)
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
        assert_eq!(source_output_filename("a:b/c*d.js"), "a_b/c_d.js");
    }

    #[test]
    fn relative_specifiers_move_with_the_module_that_holds_them() {
        let edits = rebase_relative_imports(
            r#"import a from "./lib/a.js"; require("../vendor/b.js"); import "./c.js";"#,
            "src/entry.js",
            "src/feature/deep/child.js",
        );
        let rebased: Vec<&str> = edits.iter().map(|(_, _, new)| new.as_str()).collect();
        assert_eq!(
            rebased,
            ["../../lib/a.js", "../../../vendor/b.js", "../../c.js"]
        );
        // A specifier that climbs above the output root keeps climbing.
        let edits = rebase_relative_imports(r#"import x from "../x.js";"#, "entry.js", "a/b.js");
        assert_eq!(edits[0].2, "../../x.js");
    }

    #[test]
    fn script_extensions_resolve_as_written() {
        assert_eq!(
            resolve_relative_module_filename("src/app/view.js", "../Shell.jsx").as_deref(),
            Some("src/Shell.jsx")
        );
        assert_eq!(
            resolve_relative_module_filename("src/app/view.js", "./data.json").as_deref(),
            Some("src/app/data.json.js")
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
        // Longer dot runs are ordinary directory names.
        assert_eq!(
            public_path_child_filename("....js", "chunk_x.js"),
            ".../chunk_x.js"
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

        assert_eq!(safe.modules.len(), 5, "safe mode should merge the cycle");
        assert_eq!(
            inspection.modules.len(),
            6,
            "inspection mode should retain the finer cyclic clusters"
        );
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

        let modules = namespace_scope_hoisted_split(&parent, split_modules);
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
        assert!(scope_split_imports_resolve(&modules, &available));

        let missing_entry = HashSet::from_iter(["module-11111/chunk_value.js".to_string()]);
        assert!(!scope_split_imports_resolve(&modules, &missing_entry));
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

        let modules = namespace_scope_hoisted_split(&parent, split_modules);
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

        assert!(
            !scope_split_modules_parse(&modules),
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
