use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::anyhow;
use rayon::prelude::*;

use crate::decompile::diagnostic_from_core;
use crate::error::{from_core_driver_error, Error, ErrorKind, Result};
use crate::options::{
    DceMode, ModuleMode, RewriteLevel, UnmatchedInput, UnpackMode, UnpackOptions,
};
use crate::output::{
    BundleFormat, Diagnostic, EntryStatus, InputAction, InputDetection, InputId, InputReceipt,
    InputReport, ModuleOutput, ModuleStatus, OutputSafety, SourceSpan, SplitRefusal,
    SplitRefusalReason, UnpackOutput,
};
use crate::source::Source;

/// Split one or more bundle/chunk inputs into modules and process each.
///
/// The inputs are treated as one logical bundle/chunk set: under
/// `ModuleMode::Decompile`, modules selected for processing participate in
/// the same cross-module fact graph.
///
/// This function is semantically equivalent to pushing the sources into one
/// [`UnpackJob`] in order and finishing it; the contract does not require a
/// literally serial push loop. Each physical input is detected at most once
/// per call, except that an input which imports esbuild/Bun/rolldown
/// lazy-module helpers (`__commonJS`, `__esm`) from another input is detected
/// once more when that input proves them (see [`UnpackJob::push`]). A
/// compatible plain JavaScript input is parsed at most once before rules.
pub fn unpack(inputs: Vec<Source>, options: UnpackOptions) -> Result<UnpackOutput> {
    let mut job = UnpackJob::new(options)?;
    let unmatched = job.options.unmatched();
    let inputs = inputs.into_iter().map(|input| (input, unmatched));
    for receipt in job.push_all(inputs.collect()) {
        receipt?;
    }
    job.finish()
}

/// Incremental intake form of [`unpack`] for directory walkers and other
/// producers that should not retain every candidate source simultaneously.
///
/// [`push`](UnpackJob::push) detects and prepares one input immediately; a
/// skipped plain input's source is released before `push` returns, so peak
/// intake memory is bounded by retained detected/processed inputs rather
/// than every file visited by a walk. No separate boolean detection preflight
/// is needed. The one exception is an input whose detection is provisional
/// (see [`push`](UnpackJob::push)): it keeps its source until `finish`.
pub struct UnpackJob {
    options: UnpackOptions,
    reports: Vec<InputReport>,
    retained: Vec<RetainedInput>,
    /// The first input, by ID, that violates [`UnmatchedInput::Error`].
    unmatched_error: Option<(InputId, String)>,
    /// Lazy-helper exports of every pushed input, retained or not.
    helper_exports: Vec<wakaru_core::driver::InputHelperExports>,
}

struct RetainedInput {
    id: InputId,
    prepared: wakaru_core::driver::PreparedUnpackInput,
    preserve: bool,
    /// The plain-input policy of an input whose detection `finish` may
    /// change; its push action stands only if detection does not change.
    provisional: Option<UnmatchedInput>,
}

impl std::fmt::Debug for UnpackJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnpackJob")
            .field("options", &self.options)
            .field("reports", &self.reports)
            .field("retained_count", &self.retained.len())
            .field("unmatched_error", &self.unmatched_error)
            .finish()
    }
}

/// Detects and prepares one input. Reads only that input, so many can run at
/// the same time.
fn prepare(
    options: &UnpackOptions,
    input: Source,
    unmatched: UnmatchedInput,
) -> Result<wakaru_core::driver::PreparedUnpackInput> {
    if input.source_map().is_some() && matches!(options.modules(), ModuleMode::Raw) {
        return Err(Error::new(
            ErrorKind::InvalidOptions,
            Some(input.filename().to_string()),
            anyhow!("raw unpack mode does not apply input source maps"),
        ));
    }

    let parts = input.into_parts();
    let input_filename = parts.filename.clone();
    wakaru_core::driver::prepare_unpack_input_with_source_map(
        parts.filename,
        parts.code,
        matches!(options.modules(), ModuleMode::Decompile(_))
            && unmatched == UnmatchedInput::Process,
        core_scope_hoist_policy(options),
        options.output_source_maps(),
        parts.source_map.as_deref(),
    )
    .map_err(|error| {
        let kind = from_core_driver_error(error.kind());
        Error::new(kind, Some(input_filename), error.into_inner())
    })
}

struct ProcessedInput {
    id: InputId,
}

impl UnpackJob {
    /// Create a job, validating option combinations (for example, raw mode
    /// with requested output source maps is `ErrorKind::InvalidOptions`).
    pub fn new(options: UnpackOptions) -> Result<Self> {
        if matches!(options.modules(), ModuleMode::Raw) && options.output_source_maps() {
            return Err(Error::new(
                ErrorKind::InvalidOptions,
                None,
                anyhow!("raw unpack mode does not support output source maps"),
            ));
        }
        Ok(Self {
            options,
            reports: Vec::new(),
            retained: Vec::new(),
            unmatched_error: None,
            helper_exports: Vec::new(),
        })
    }

    /// Detect and prepare one input immediately.
    ///
    /// A skipped plain input's source is released before this method returns.
    /// A failed push does not add an input or consume an [`InputId`]; the job
    /// remains usable. A successful push returns the assigned ID and
    /// detection result so a walker can report progress before `finish`.
    ///
    /// The receipt is provisional for an input that calls a name it imports
    /// from a relative path the way a lazy-module helper is called (`var x =
    /// name(factory)` where the input also calls `x()` or exports `x`, or the
    /// inlined `name(factory)()`): with code splitting, esbuild, Bun, and rolldown import
    /// `__commonJS` and `__esm` from a shared chunk. Such an input is kept,
    /// with its source, whatever the plain-input policy, and
    /// [`finish`](UnpackJob::finish) detects it again once every input is
    /// known, treating the names it imports from another input's proven
    /// helper exports as helpers. It may then move from
    /// [`InputDetection::Plain`] or [`InputDetection::HeuristicScopeHoisted`]
    /// to an esbuild/Bun [`InputDetection::Structural`] split; the
    /// [`InputReport`] in the output is final. When the detection does not
    /// change, the input gets the action its receipt implied, and a skipped
    /// one is released at `finish`. An import whose path names no pushed input,
    /// when the input calls such an `x` with no arguments (or inlines the
    /// call), gets a
    /// [`DiagnosticCode::LazyHelperImportUnresolved`](crate::DiagnosticCode::LazyHelperImportUnresolved)
    /// warning.
    pub fn push(&mut self, input: Source) -> Result<InputReceipt> {
        self.push_with_unmatched(input, self.options.unmatched())
    }

    /// Detects and prepares one input using an input-specific plain-source
    /// policy while retaining every other job option.
    ///
    /// This lets a single cross-module job process explicit files while
    /// treating directory-walk candidates as detection-only inputs.
    pub fn push_with_unmatched(
        &mut self,
        input: Source,
        unmatched: UnmatchedInput,
    ) -> Result<InputReceipt> {
        let prepared = prepare(&self.options, input, unmatched)?;
        Ok(self.register(prepared, unmatched))
    }

    /// Detects and prepares many inputs on the current Rayon pool, each with
    /// its own plain-source policy, and adds them in the given order.
    ///
    /// Equivalent to calling
    /// [`push_with_unmatched`](UnpackJob::push_with_unmatched) on each: the
    /// results stand in input order, and a failed input takes no
    /// [`InputId`].
    ///
    /// All sources are in memory at once, and as many inputs are prepared at
    /// a time as the pool has threads, largest first: peak memory grows with
    /// the largest inputs together, where one push after another holds the
    /// working state of one input.
    pub fn push_all(&mut self, inputs: Vec<(Source, UnmatchedInput)>) -> Vec<Result<InputReceipt>> {
        // One input gains nothing from the pool, whose threads may have a
        // smaller stack than the caller's.
        if inputs.len() == 1 {
            return inputs
                .into_iter()
                .map(|(input, unmatched)| self.push_with_unmatched(input, unmatched))
                .collect();
        }
        let options = &self.options;
        let parent = tracing::Span::current();
        // Largest first, so that one large input does not start last and
        // hold up the rest.
        let mut ordered: Vec<_> = inputs.into_iter().enumerate().collect();
        ordered.sort_by_key(|(_, (input, _))| std::cmp::Reverse(input.code().len()));
        let mut prepared: Vec<_> = ordered
            .into_iter()
            .par_bridge()
            .map(|(index, (input, unmatched))| {
                let _enter = tracing::info_span!(
                    parent: &parent,
                    "prepare_input",
                    file = input.filename(),
                    bytes = input.code().len()
                )
                .entered();
                (index, unmatched, prepare(options, input, unmatched))
            })
            .collect();
        prepared.sort_unstable_by_key(|(index, ..)| *index);
        prepared
            .into_iter()
            .map(|(_, unmatched, prepared)| Ok(self.register(prepared?, unmatched)))
            .collect()
    }

    /// Adds a prepared input to the job under the next [`InputId`].
    fn register(
        &mut self,
        prepared: wakaru_core::driver::PreparedUnpackInput,
        unmatched: UnmatchedInput,
    ) -> InputReceipt {
        let detection = map_prepared_detection(prepared.detection());
        let refusal = prepared.refusal().and_then(map_split_refusal);
        let id = InputId::from_index(self.reports.len());
        let provisional = prepared.awaits_helper_link().then_some(unmatched);
        let (action, retain, preserve) = match detection {
            InputDetection::Structural(_) | InputDetection::HeuristicScopeHoisted => {
                (InputAction::Unpacked, true, false)
            }
            InputDetection::Plain => match unmatched {
                UnmatchedInput::Skip => (InputAction::Skipped, false, false),
                UnmatchedInput::SkipUnrecognized if refusal.is_none() => {
                    (InputAction::Skipped, false, false)
                }
                UnmatchedInput::Process | UnmatchedInput::SkipUnrecognized => {
                    (InputAction::Processed, true, false)
                }
                UnmatchedInput::Preserve => (InputAction::Preserved, true, true),
                UnmatchedInput::Error => {
                    // A provisional input is judged at `finish`.
                    if provisional.is_none() {
                        self.record_unmatched_error(id, prepared.filename());
                    }
                    (InputAction::Processed, false, false)
                }
            },
        };

        self.reports.push(InputReport {
            id,
            filename: prepared.filename().to_string(),
            detection,
            refusal,
            action,
            module_indices: Vec::new(),
        });
        self.helper_exports.push(prepared.helper_exports());
        if retain || provisional.is_some() {
            self.retained.push(RetainedInput {
                id,
                prepared,
                preserve,
                provisional,
            });
        }

        InputReceipt {
            id,
            detection,
            refusal,
        }
    }

    /// Run the shared cross-module phases and materialize final output.
    ///
    /// Finishing a job with no successfully pushed inputs returns
    /// `ErrorKind::InvalidInput`. Finishing a non-empty job whose inputs were
    /// all skipped returns `Ok(UnpackOutput)` with zero modules and one
    /// skipped [`InputReport`] per input. If the job's
    /// [`UnmatchedInput::Error`] policy was violated by any pushed input,
    /// this returns `ErrorKind::InvalidInput`. All output ordering is
    /// deterministic regardless of thread scheduling.
    ///
    /// An input whose push receipt was provisional is detected again here
    /// first (see [`push`](UnpackJob::push)); the policy is applied to its
    /// final detection.
    pub fn finish(mut self) -> Result<UnpackOutput> {
        if self.reports.is_empty() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                None,
                anyhow!("at least one input is required"),
            ));
        }
        let link_diagnostics = self.link_imported_lazy_helpers()?;
        if let Some((_, filename)) = self.unmatched_error {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                Some(filename.clone()),
                anyhow!("input {filename:?} is not a recognized bundle"),
            ));
        }

        let mut processed = Vec::new();
        let mut preserved = Vec::new();
        for input in self.retained {
            if input.preserve {
                preserved.push(input);
            } else {
                processed.push(input);
            }
        }

        let mut modules = Vec::new();
        let mut diagnostics = Vec::new();
        if !processed.is_empty() {
            let processed_meta = processed
                .iter()
                .map(|input| ProcessedInput { id: input.id })
                .collect::<Vec<_>>();
            let core_output = run_core_unpack(processed, &self.options)?;
            let converted = convert_core_output(
                core_output,
                &processed_meta,
                &mut self.reports,
                matches!(self.options.modules(), ModuleMode::Raw),
            );
            modules = converted.modules;
            diagnostics = converted.diagnostics;
        }
        diagnostics.splice(0..0, link_diagnostics);

        append_preserved_modules(&mut modules, &mut self.reports, preserved);
        ensure_module_filenames_are_safe(&modules)?;

        Ok(UnpackOutput {
            modules,
            inputs: self.reports,
            diagnostics,
            safety: if self.options.mode() == UnpackMode::Inspect {
                OutputSafety::InspectionOnly
            } else {
                OutputSafety::Normal
            },
        })
    }

    fn record_unmatched_error(&mut self, id: InputId, filename: &str) {
        if self
            .unmatched_error
            .as_ref()
            .is_none_or(|(first, _)| id.get() < first.get())
        {
            self.unmatched_error = Some((id, filename.to_string()));
        }
    }

    /// Detects every provisional input again with the helpers other inputs
    /// prove, settles its report and retention, and returns the warnings for
    /// helper imports that name no input.
    fn link_imported_lazy_helpers(&mut self) -> Result<Vec<Diagnostic>> {
        let mut diagnostics = Vec::new();
        if self
            .retained
            .iter()
            .all(|input| input.provisional.is_none())
        {
            return Ok(diagnostics);
        }
        let exports = std::mem::take(&mut self.helper_exports);
        let mut kept = Vec::with_capacity(self.retained.len());
        for mut input in std::mem::take(&mut self.retained) {
            let Some(unmatched) = input.provisional.take() else {
                kept.push(input);
                continue;
            };
            let warnings =
                wakaru_core::driver::link_imported_lazy_helpers(&mut input.prepared, &exports)
                    .map_err(|error| {
                        Error::new(
                            from_core_driver_error(error.kind()),
                            Some(input.prepared.filename().to_string()),
                            error.into_inner(),
                        )
                    })?;
            diagnostics.extend(warnings.into_iter().map(|warning| {
                let mut diagnostic = diagnostic_from_core(warning, None);
                diagnostic.input = Some(input.id);
                diagnostic
            }));

            let detection = map_prepared_detection(input.prepared.detection());
            let report = &mut self.reports[input.id.get() as usize];
            if detection != report.detection {
                // Only an esbuild/Bun split replaces the first detection.
                report.detection = detection;
                report.refusal = input.prepared.refusal().and_then(map_split_refusal);
                report.action = InputAction::Unpacked;
                input.preserve = false;
                kept.push(input);
                continue;
            }
            // The first detection stands, and with it the push action.
            if detection == InputDetection::Plain && unmatched == UnmatchedInput::Error {
                self.record_unmatched_error(input.id, input.prepared.filename());
                continue;
            }
            if report.action != InputAction::Skipped {
                kept.push(input);
            }
        }
        self.retained = kept;
        Ok(diagnostics)
    }
}

fn map_prepared_detection(
    detection: wakaru_core::driver::PreparedInputDetection,
) -> InputDetection {
    match detection {
        wakaru_core::driver::PreparedInputDetection::Bundle(format) => map_bundle_detection(format),
        wakaru_core::driver::PreparedInputDetection::ScopeHoisted => {
            InputDetection::HeuristicScopeHoisted
        }
        wakaru_core::driver::PreparedInputDetection::Plain => InputDetection::Plain,
    }
}

fn map_split_refusal(refusal: wakaru_core::driver::SplitRefusal) -> Option<SplitRefusal> {
    let InputDetection::Structural(format) = map_bundle_detection(refusal.format) else {
        return None;
    };
    let reason = match refusal.reason {
        wakaru_core::driver::SplitRefusalReason::SurroundingCode => {
            SplitRefusalReason::SurroundingCode
        }
        wakaru_core::driver::SplitRefusalReason::FactoryRecovery => {
            SplitRefusalReason::FactoryRecovery
        }
        wakaru_core::driver::SplitRefusalReason::EsmDeclarations => {
            SplitRefusalReason::EsmDeclarations
        }
        wakaru_core::driver::SplitRefusalReason::Other => SplitRefusalReason::Other,
    };
    Some(SplitRefusal { format, reason })
}

fn map_bundle_detection(format: wakaru_core::BundleFormat) -> InputDetection {
    match format {
        wakaru_core::BundleFormat::Webpack5 => InputDetection::Structural(BundleFormat::Webpack5),
        wakaru_core::BundleFormat::Webpack4 => InputDetection::Structural(BundleFormat::Webpack4),
        wakaru_core::BundleFormat::Browserify => {
            InputDetection::Structural(BundleFormat::Browserify)
        }
        wakaru_core::BundleFormat::ClosureModuleManager => {
            InputDetection::Structural(BundleFormat::ClosureModuleManager)
        }
        wakaru_core::BundleFormat::Metro => InputDetection::Structural(BundleFormat::Metro),
        wakaru_core::BundleFormat::SystemJs => InputDetection::Structural(BundleFormat::SystemJs),
        wakaru_core::BundleFormat::Esbuild => InputDetection::Structural(BundleFormat::Esbuild),
        wakaru_core::BundleFormat::Amd => InputDetection::Structural(BundleFormat::Amd),
        wakaru_core::BundleFormat::Turbopack => InputDetection::Structural(BundleFormat::Turbopack),
        wakaru_core::BundleFormat::ScopeHoisted => InputDetection::HeuristicScopeHoisted,
    }
}

fn run_core_unpack(
    inputs: Vec<RetainedInput>,
    options: &UnpackOptions,
) -> Result<wakaru_core::driver::PreparedUnpackOutput> {
    let span = tracing::info_span!("public_unpack_core");
    let _enter = span.enter();
    let (level, dce_mode, raw) = match options.modules() {
        ModuleMode::Raw => (RewriteLevel::Standard, DceMode::Off, true),
        ModuleMode::Decompile(rewrite) => (rewrite.level(), rewrite.dce(), false),
    };
    let core_options = wakaru_core::DecompileOptions {
        filename: inputs[0].prepared.filename().to_string(),
        sourcemap: None,
        dce_mode: dce_mode.into_core(),
        level: level.into_core(),
        heuristic_split: options.mode() != UnpackMode::Strict,
        diagnostics: !raw && options.diagnostics(),
        emit_source_map: options.output_source_maps(),
    };
    let core_inputs = inputs.into_iter().map(|input| input.prepared).collect();

    let result = wakaru_core::driver::unpack_prepared_inputs_with_policy(
        core_inputs,
        core_options,
        raw,
        core_scope_hoist_policy(options),
    );
    result.map_err(|error| Error::new(ErrorKind::Internal, None, error))
}

fn core_scope_hoist_policy(options: &UnpackOptions) -> wakaru_core::driver::ScopeHoistPolicy {
    match options.mode() {
        UnpackMode::Strict => wakaru_core::driver::ScopeHoistPolicy::Disabled,
        UnpackMode::Inspect => wakaru_core::driver::ScopeHoistPolicy::Inspect,
        UnpackMode::Auto => match options.modules() {
            ModuleMode::Decompile(rewrite) if rewrite.level() == RewriteLevel::Aggressive => {
                wakaru_core::driver::ScopeHoistPolicy::Recursive
            }
            ModuleMode::Raw | ModuleMode::Decompile(_) => {
                wakaru_core::driver::ScopeHoistPolicy::Fallback
            }
        },
    }
}

struct ConvertedOutput {
    modules: Vec<ModuleOutput>,
    diagnostics: Vec<Diagnostic>,
}

fn convert_core_output(
    output: wakaru_core::driver::PreparedUnpackOutput,
    processed: &[ProcessedInput],
    reports: &mut [InputReport],
    raw: bool,
) -> ConvertedOutput {
    let span = tracing::info_span!("public_unpack_convert_output");
    let _enter = span.enter();
    let only_input = (processed.len() == 1).then_some(processed[0].id);
    let mut module_inputs: Vec<Option<InputId>> = Vec::new();
    let failed: HashSet<&str> = output
        .warnings
        .iter()
        .filter(|warning| {
            matches!(
                warning.kind,
                wakaru_core::UnpackWarningKind::DecompileFailed
                    | wakaru_core::UnpackWarningKind::WebpackFactoryRecoveryFailed
            )
        })
        .map(|warning| warning.filename.as_str())
        .collect();

    let modules: Vec<_> = output
        .modules
        .into_iter()
        .enumerate()
        .map(|(index, module)| {
            let provenance_input = module
                .provenance
                .input
                .and_then(|input| processed.get(input.index()).map(|input| input.id))
                .or(only_input);
            let spans = provenance_input
                .into_iter()
                .flat_map(|input| {
                    module
                        .provenance
                        .ranges
                        .iter()
                        .map(move |&(start, end)| SourceSpan { input, start, end })
                })
                .collect::<Vec<_>>();
            let inspection_context = provenance_input
                .into_iter()
                .flat_map(|input| {
                    module
                        .provenance
                        .inspection_context_ranges
                        .iter()
                        .map(move |&(start, end)| SourceSpan { input, start, end })
                })
                .collect::<Vec<_>>();
            let mut associated: HashSet<_> = spans.iter().map(|span| span.input).collect();
            if associated.is_empty() {
                if let Some(input) = provenance_input {
                    associated.insert(input);
                } else {
                    associated.extend(processed.iter().map(|input| input.id));
                }
            }
            // A module without spans (an empty factory body) still belongs to
            // one input, so diagnostics key on the association, not the spans.
            module_inputs.push(
                associated
                    .iter()
                    .copied()
                    .next()
                    .filter(|_| associated.len() == 1),
            );
            for input in associated {
                reports[input.get() as usize].module_indices.push(index);
            }
            let entry =
                entry_status_from_provenance(Some(module.provenance.is_entry), &spans, reports);
            ModuleOutput {
                source_map: module.source_map,
                entry,
                status: if failed.contains(module.filename.as_str()) {
                    ModuleStatus::DecompileFailed
                } else if raw {
                    ModuleStatus::Raw
                } else {
                    ModuleStatus::Decompiled
                },
                filename: module.filename,
                code: module.code,
                provenance: spans,
                inspection_context,
            }
        })
        .collect();

    let module_by_filename: HashMap<&str, usize> = modules
        .iter()
        .enumerate()
        .map(|(index, module)| (module.filename.as_str(), index))
        .collect();
    let diagnostics = output
        .warnings
        .into_iter()
        .map(|warning| {
            let module = module_by_filename.get(warning.filename.as_str()).copied();
            let mut diagnostic = diagnostic_from_core(warning, module);
            diagnostic.input = module.and_then(|index| module_inputs[index]);
            diagnostic
        })
        .collect();

    ConvertedOutput {
        modules,
        diagnostics,
    }
}

fn entry_status_from_provenance(
    is_entry: Option<bool>,
    spans: &[SourceSpan],
    reports: &[InputReport],
) -> EntryStatus {
    let Some(is_entry) = is_entry else {
        return EntryStatus::Unknown;
    };
    let mut associated = spans.iter().filter_map(|span| {
        reports
            .get(span.input.get() as usize)
            .map(|report| report.detection)
    });
    let Some(first) = associated.next() else {
        return EntryStatus::Unknown;
    };
    if !entry_status_is_definitive(first) || !associated.all(entry_status_is_definitive) {
        return EntryStatus::Unknown;
    }
    if is_entry {
        EntryStatus::Entry
    } else {
        EntryStatus::NonEntry
    }
}

fn entry_status_is_definitive(detection: InputDetection) -> bool {
    matches!(
        detection,
        InputDetection::Structural(
            BundleFormat::Webpack5
                | BundleFormat::Webpack4
                | BundleFormat::Browserify
                | BundleFormat::ClosureModuleManager
                | BundleFormat::Metro
        )
    )
}

fn append_preserved_modules(
    modules: &mut Vec<ModuleOutput>,
    reports: &mut [InputReport],
    preserved: Vec<RetainedInput>,
) {
    let mut seen: HashSet<String> = modules
        .iter()
        .map(|module| wakaru_core::filename_case_key(&module.filename))
        .collect();
    for input in preserved {
        let (source_filename, source_code) = input
            .prepared
            .into_plain_source()
            .expect("only plain inputs can be preserved");
        let filename = unique_preserved_filename(&source_filename, &mut seen);
        let source_len = source_code.len() as u32;
        let index = modules.len();
        reports[input.id.get() as usize].module_indices.push(index);
        modules.push(ModuleOutput {
            filename,
            code: source_code,
            source_map: None,
            provenance: vec![SourceSpan {
                input: input.id,
                start: 0,
                end: source_len,
            }],
            inspection_context: Vec::new(),
            entry: EntryStatus::Unknown,
            status: ModuleStatus::Preserved,
        });
    }
}

/// Every filename an unpack returns is a normalized relative name (see
/// [`ModuleOutput::filename`]). Producers sanitize bundle-derived names on their
/// own; this is the one place that holds all of them to it, so a producer that
/// misses a case fails here instead of handing a caller a path that escapes.
fn ensure_module_filenames_are_safe(modules: &[ModuleOutput]) -> Result<()> {
    for module in modules {
        let safe = wakaru_core::safe_relative_module_name(&module.filename)
            .map_err(|error| Error::new(ErrorKind::Internal, None, error))?;
        if safe != module.filename {
            return Err(Error::new(
                ErrorKind::Internal,
                None,
                anyhow::anyhow!(
                    "module filename {:?} is not normalized (expected {safe:?})",
                    module.filename
                ),
            ));
        }
    }
    Ok(())
}

fn unique_preserved_filename(filename: &str, seen: &mut HashSet<String>) -> String {
    let basename = wakaru_core::sanitize_file_name(filename, "module.js");
    let basename = basename.as_str();
    let mut candidate = basename.to_string();
    let mut suffix = 2;
    while !seen.insert(wakaru_core::filename_case_key(&candidate)) {
        let path = Path::new(basename);
        let stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("module");
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("js");
        candidate = format!("{stem}_{suffix}.{extension}");
        suffix += 1;
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLOSURE_MODULE_MANAGER_FIXTURE: &str =
        include_str!("../../core/tests/bundles/closure-module-manager/synthetic.js");
    const METRO_FIXTURE: &str = r#"
        __d(function(global, require, importDefault, importAll, module, exports, dependencyMap) {
            module.exports = 1;
        }, 1, [], "index.js");
        __r(1);
    "#;

    #[test]
    fn bundle_level_scope_hoisted_detection_is_mapped_without_panicking() {
        assert_eq!(
            map_prepared_detection(wakaru_core::driver::PreparedInputDetection::Bundle(
                wakaru_core::BundleFormat::ScopeHoisted,
            )),
            InputDetection::HeuristicScopeHoisted
        );
    }

    #[test]
    fn push_all_matches_pushing_one_at_a_time() {
        // Sizes differ, so the order of work is not the order of input.
        let sources = || {
            vec![
                Source::new("small.js", "export const a = 1;"),
                Source::new("broken.js", "export const = ;"),
                Source::new("metro.js", METRO_FIXTURE),
                Source::new("last.js", "export const b = 2; export const c = 3;"),
            ]
        };
        let mut one_by_one = UnpackJob::new(UnpackOptions::default()).unwrap();
        let expected: Vec<_> = sources()
            .into_iter()
            .map(|source| one_by_one.push_with_unmatched(source, UnmatchedInput::Process))
            .collect();
        let mut together = UnpackJob::new(UnpackOptions::default()).unwrap();
        let receipts = together.push_all(
            sources()
                .into_iter()
                .map(|source| (source, UnmatchedInput::Process))
                .collect(),
        );

        assert_eq!(receipts.len(), 4);
        assert!(receipts[1].is_err());
        for (receipt, expected) in receipts.iter().zip(&expected) {
            match (receipt, expected) {
                (Ok(receipt), Ok(expected)) => {
                    assert_eq!(receipt.id, expected.id);
                    assert_eq!(receipt.detection, expected.detection);
                }
                (Err(error), Err(expected)) => {
                    assert_eq!(error.kind(), expected.kind());
                    assert_eq!(error.to_string(), expected.to_string());
                }
                _ => panic!("one way failed and the other did not"),
            }
        }
        let code = |job: UnpackJob| -> Vec<_> {
            let output = job.finish().unwrap();
            output
                .modules
                .into_iter()
                .map(|module| (module.filename, module.code))
                .collect()
        };
        assert_eq!(code(together), code(one_by_one));
    }

    #[test]
    fn inspect_mode_exposes_fine_grained_clusters_and_marks_output() {
        let source = r#"
            class A {}
            const x1 = 1; function f1() { return x1; }
            const x2 = 2; function f2() { return x2; }
            const x3 = 3; function f3() { return x3; }
            const x4 = 4; function f4() { return x4; }
            function make() { return new A(); }
            const result = make();
            console.log(result, f1(), f2(), f3(), f4());
            export { result };
        "#;
        let options = UnpackOptions::default()
            .with_modules(ModuleMode::Raw)
            .with_mode(UnpackMode::Inspect);

        let output = unpack(vec![Source::new("bundle.js", source)], options)
            .expect("inspection split should unpack");

        assert_eq!(output.modules.len(), 6);
        assert_eq!(output.safety, OutputSafety::InspectionOnly);
        assert!(output
            .modules
            .iter()
            .any(|module| module.code.contains("from \"./entry.js\"")));
    }

    #[test]
    fn inspect_mode_exposes_shared_coarse_context_for_split_write_components() {
        let mut source = String::new();
        for owner in 0..8 {
            source.push_str(&format!(
                "var state{owner} = 0; function read{owner}() {{ return state{owner}; }}\n"
            ));
        }
        source.push_str(
            r#"
                function spacer0() { return 0; }
                function spacer1() { return spacer0() + 1; }
                function spacer2() { return spacer1() + 1; }
                function spacer3() { return spacer2() + 1; }
                function mutateAll() {
            "#,
        );
        for owner in 0..8 {
            source.push_str(&format!("state{owner}++;\n"));
        }
        source.push_str("} console.log(mutateAll(), spacer3());");

        let inspect = unpack(
            vec![Source::new("bundle.js", source.clone())],
            UnpackOptions::default()
                .with_modules(ModuleMode::Raw)
                .with_mode(UnpackMode::Inspect),
        )
        .expect("inspection split should unpack");
        let contexts = inspect
            .modules
            .iter()
            .filter(|module| !module.inspection_context.is_empty())
            .map(|module| &module.inspection_context)
            .collect::<Vec<_>>();
        assert!(contexts.len() > 1, "fine siblings should expose context");
        assert!(contexts.iter().all(|context| *context == contexts[0]));
        assert!(contexts[0].iter().all(|span| span.input.get() == 0));

        let normal = unpack(
            vec![Source::new("bundle.js", source)],
            UnpackOptions::default().with_modules(ModuleMode::Raw),
        )
        .expect("normal split should unpack");
        assert!(normal
            .modules
            .iter()
            .all(|module| module.inspection_context.is_empty()));
    }

    #[test]
    fn unpack_profiles_map_to_valid_internal_policies() {
        assert_eq!(
            core_scope_hoist_policy(&UnpackOptions::default()),
            wakaru_core::driver::ScopeHoistPolicy::Fallback
        );
        assert_eq!(
            core_scope_hoist_policy(
                &UnpackOptions::default().with_modules(ModuleMode::Decompile(
                    crate::RewriteOptions::default().with_level(RewriteLevel::Aggressive),
                )),
            ),
            wakaru_core::driver::ScopeHoistPolicy::Recursive
        );
        assert_eq!(
            core_scope_hoist_policy(&UnpackOptions::default().with_mode(UnpackMode::Strict)),
            wakaru_core::driver::ScopeHoistPolicy::Disabled
        );
        assert_eq!(
            core_scope_hoist_policy(&UnpackOptions::default().with_mode(UnpackMode::Inspect)),
            wakaru_core::driver::ScopeHoistPolicy::Inspect
        );
    }

    #[test]
    fn reports_closure_module_manager_detection() {
        let mut job = UnpackJob::new(UnpackOptions::default().with_modules(ModuleMode::Raw))
            .expect("options should be valid");
        let receipt = job
            .push(Source::new(
                "closure-bundle.js",
                CLOSURE_MODULE_MANAGER_FIXTURE,
            ))
            .expect("Closure bundle should be detected");

        assert_eq!(
            receipt.detection,
            InputDetection::Structural(BundleFormat::ClosureModuleManager)
        );
        let output = job.finish().expect("Closure bundle should unpack");
        assert!(!output.modules.is_empty());
        assert_eq!(output.inputs[0].detection, receipt.detection);
    }

    #[test]
    fn reports_metro_detection() {
        let mut job = UnpackJob::new(UnpackOptions::default().with_modules(ModuleMode::Raw))
            .expect("options should be valid");
        let receipt = job
            .push(Source::new("metro-bundle.js", METRO_FIXTURE))
            .expect("Metro bundle should be detected");

        assert_eq!(
            receipt.detection,
            InputDetection::Structural(BundleFormat::Metro)
        );
        assert_eq!(BundleFormat::Metro.as_str(), "metro");
        let output = job.finish().expect("Metro bundle should unpack");
        assert!(!output.modules.is_empty());
        assert!(
            output
                .modules
                .iter()
                .any(|module| module.entry == EntryStatus::Entry),
            "Metro run statements establish entry status"
        );
        assert_eq!(output.inputs[0].detection, receipt.detection);
    }

    #[test]
    fn entry_status_is_unknown_without_definitive_detector_knowledge() {
        let span = SourceSpan {
            input: InputId::from_index(0),
            start: 0,
            end: 1,
        };
        let report = |format| InputReport {
            id: InputId::from_index(0),
            filename: "bundle.js".to_string(),
            detection: InputDetection::Structural(format),
            refusal: None,
            action: InputAction::Unpacked,
            module_indices: Vec::new(),
        };

        assert_eq!(
            entry_status_from_provenance(
                Some(false),
                std::slice::from_ref(&span),
                &[report(BundleFormat::Webpack5)],
            ),
            EntryStatus::NonEntry
        );
        assert_eq!(
            entry_status_from_provenance(
                Some(false),
                std::slice::from_ref(&span),
                &[report(BundleFormat::Esbuild)],
            ),
            EntryStatus::Unknown
        );
        assert_eq!(
            entry_status_from_provenance(
                Some(true),
                std::slice::from_ref(&span),
                &[report(BundleFormat::Amd)],
            ),
            EntryStatus::Unknown
        );
        assert_eq!(
            entry_status_from_provenance(Some(true), &[], &[report(BundleFormat::Metro)]),
            EntryStatus::Unknown
        );
    }

    #[test]
    fn per_push_unmatched_policy_composes_explicit_and_candidate_inputs() {
        let mut job = UnpackJob::new(
            UnpackOptions::default()
                .with_mode(UnpackMode::Strict)
                .with_unmatched(UnmatchedInput::Process),
        )
        .expect("options should be valid");

        job.push(Source::new("explicit.js", "const explicit = 1;"))
            .expect("explicit source should be processed");
        job.push_with_unmatched(
            Source::new("candidate.js", "const candidate = 2;"),
            UnmatchedInput::Skip,
        )
        .expect("plain candidate should be skipped");

        let output = job.finish().expect("mixed intake should finish");
        assert_eq!(output.inputs[0].action, InputAction::Processed);
        assert_eq!(output.inputs[1].action, InputAction::Skipped);
        assert_eq!(output.inputs[0].module_indices, vec![0]);
        assert!(output.inputs[1].module_indices.is_empty());
        assert_eq!(output.modules.len(), 1);
        assert!(output.modules[0].code.contains("explicit"));
    }

    /// A webpack 4 bootstrap whose factory reads a function declared after
    /// it: detection matches the format and refuses the split.
    const REFUSED_WEBPACK4: &str = r#"!function(modules){var cache={};function load(id){if(cache[id])return cache[id].exports;var module=cache[id]={exports:{}};return modules[id].call(module.exports,module,module.exports,load),module.exports}load.s=0,load(0)}([function(module,exports){module.exports=greeting()}]);
function greeting(){return "hello"}"#;

    #[test]
    fn skip_unrecognized_processes_a_refused_bundle_and_skips_a_plain_input() {
        let mut job = UnpackJob::new(
            UnpackOptions::default()
                .with_mode(UnpackMode::Strict)
                .with_unmatched(UnmatchedInput::SkipUnrecognized),
        )
        .expect("options should be valid");
        let refused = job
            .push(Source::new("refused.js", REFUSED_WEBPACK4))
            .expect("refused bundle should be accepted");
        let plain = job
            .push(Source::new("plain.js", "const value = 1;"))
            .expect("plain input should be accepted");

        let expected = Some(SplitRefusal {
            format: BundleFormat::Webpack4,
            reason: SplitRefusalReason::SurroundingCode,
        });
        assert_eq!(refused.detection, InputDetection::Plain);
        assert_eq!(refused.refusal, expected);
        assert_eq!(plain.refusal, None);

        let output = job.finish().expect("job should finish");
        assert_eq!(output.inputs[0].action, InputAction::Processed);
        assert_eq!(output.inputs[0].refusal, expected);
        assert_eq!(output.inputs[1].action, InputAction::Skipped);
        assert_eq!(output.modules.len(), 1);
        assert!(output.modules[0].code.contains("greeting"));
    }

    /// A code-split chunk declaring `__commonJS` (`b`) and the chunk that
    /// imports it.
    const SPLIT_RUNTIME: &str =
        "var n=(b,a)=>()=>(a||b((a={exports:{}}).exports,a),a.exports);export{n as b};\n";
    const SPLIT_CONSUMER: &str = r#"import{b as e}from"./runtime.js";var l=e((f,o)=>{o.exports={label:"split-alpha"}});var s=e((f,o)=>{o.exports=l().label+"-beta"});console.log(s());
"#;

    #[test]
    fn imported_helper_split_is_final_at_finish_under_every_plain_policy() {
        for policy in [
            UnmatchedInput::Skip,
            UnmatchedInput::SkipUnrecognized,
            UnmatchedInput::Process,
            UnmatchedInput::Preserve,
            UnmatchedInput::Error,
        ] {
            let mut job =
                UnpackJob::new(UnpackOptions::default()).expect("options should be valid");
            // The consumer arrives first, before the runtime it imports from.
            let consumer = job
                .push_with_unmatched(Source::new("entry.js", SPLIT_CONSUMER), policy)
                .expect("consumer should be accepted");
            assert_eq!(consumer.detection, InputDetection::Plain, "{policy:?}");
            job.push_with_unmatched(
                Source::new("runtime.js", SPLIT_RUNTIME),
                UnmatchedInput::Process,
            )
            .expect("runtime should be accepted");

            let output = job.finish().expect("job should finish");
            let report = &output.inputs[0];
            assert_eq!(
                report.detection,
                InputDetection::Structural(BundleFormat::Esbuild),
                "{policy:?}"
            );
            assert_eq!(report.action, InputAction::Unpacked, "{policy:?}");
            let alpha = output
                .modules
                .iter()
                .filter(|module| module.code.contains("\"split-alpha\""))
                .collect::<Vec<_>>();
            assert!(
                matches!(alpha.as_slice(), [module] if module.filename != "entry.js"),
                "{policy:?}: {:?}",
                output.modules
            );
            assert!(output.diagnostics.is_empty(), "{:?}", output.diagnostics);
        }
    }

    #[test]
    fn component_wrapper_chunk_is_released_at_push_under_skip() {
        let mut job = UnpackJob::new(UnpackOptions::default()).expect("options should be valid");
        job.push_with_unmatched(
            Source::new(
                "page.js",
                r#"import{d as w,m as memo}from"./index.js";var C=w({setup(){}});var M=memo(()=>1);console.log(C,M);"#,
            ),
            UnmatchedInput::Skip,
        )
        .expect("chunk should be accepted");
        assert!(format!("{job:?}").contains("retained_count: 0"), "{job:?}");
        let output = job.finish().expect("job should finish");
        assert_eq!(output.inputs[0].action, InputAction::Skipped);
        assert!(output.diagnostics.is_empty(), "{:?}", output.diagnostics);
    }

    #[test]
    fn unlinked_helper_import_keeps_the_push_action_and_warns() {
        for (policy, action) in [
            (UnmatchedInput::Skip, InputAction::Skipped),
            (UnmatchedInput::Process, InputAction::Processed),
            (UnmatchedInput::Preserve, InputAction::Preserved),
        ] {
            let mut job =
                UnpackJob::new(UnpackOptions::default()).expect("options should be valid");
            job.push_with_unmatched(Source::new("entry.js", SPLIT_CONSUMER), policy)
                .expect("consumer should be accepted");
            let output = job.finish().expect("job should finish");
            assert_eq!(output.inputs[0].detection, InputDetection::Plain);
            assert_eq!(output.inputs[0].action, action, "{policy:?}");
            assert_eq!(
                output.modules.len(),
                usize::from(action != InputAction::Skipped),
                "{policy:?}"
            );
            assert!(
                matches!(output.diagnostics.as_slice(), [diagnostic]
                    if diagnostic.code == crate::DiagnosticCode::LazyHelperImportUnresolved
                        && diagnostic.severity == crate::DiagnosticSeverity::Warning
                        && diagnostic.input == Some(output.inputs[0].id)
                        && diagnostic.message.contains("\"./runtime.js\"")),
                "{policy:?}: {:?}",
                output.diagnostics
            );
        }

        let mut job =
            UnpackJob::new(UnpackOptions::default().with_unmatched(UnmatchedInput::Error))
                .expect("options should be valid");
        job.push(Source::new("entry.js", SPLIT_CONSUMER))
            .expect("consumer should be accepted");
        let error = job
            .finish()
            .expect_err("an unlinked plain input still fails");
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn skip_still_skips_a_refused_bundle() {
        let mut job = UnpackJob::new(
            UnpackOptions::default()
                .with_mode(UnpackMode::Strict)
                .with_unmatched(UnmatchedInput::Skip),
        )
        .expect("options should be valid");
        let receipt = job
            .push(Source::new("refused.js", REFUSED_WEBPACK4))
            .expect("refused bundle should be accepted");
        assert!(receipt.refusal.is_some());

        let output = job.finish().expect("job should finish");
        assert_eq!(output.inputs[0].action, InputAction::Skipped);
        assert!(output.modules.is_empty());
    }

    #[test]
    fn all_skipped_inputs_return_an_empty_successful_output() {
        let mut job = UnpackJob::new(
            UnpackOptions::default()
                .with_mode(UnpackMode::Strict)
                .with_unmatched(UnmatchedInput::Skip),
        )
        .expect("options should be valid");
        let receipt = job
            .push(Source::new("plain.js", "const value = 1;"))
            .expect("plain input should be accepted");
        assert_eq!(receipt.id.get(), 0);
        assert_eq!(receipt.detection, InputDetection::Plain);

        let output = job.finish().expect("all-skipped is a valid result");
        assert!(output.modules.is_empty());
        assert_eq!(output.inputs.len(), 1);
        assert_eq!(output.inputs[0].action, InputAction::Skipped);
    }

    #[test]
    fn unmatched_error_is_deferred_until_finish() {
        let mut job = UnpackJob::new(
            UnpackOptions::default()
                .with_mode(UnpackMode::Strict)
                .with_unmatched(UnmatchedInput::Error),
        )
        .expect("options should be valid");
        let first = job
            .push(Source::new("plain.js", "const value = 1;"))
            .expect("plain detection should not fail push");
        let second = job
            .push(Source::new("also-plain.js", "const other = 2;"))
            .expect("job remains usable");
        assert_eq!(first.id.get(), 0);
        assert_eq!(second.id.get(), 1);

        let error = job.finish().expect_err("plain input should fail the job");
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert_eq!(error.input_filename(), Some("plain.js"));
    }

    #[test]
    fn unrecoverable_input_parse_is_a_typed_push_error() {
        let mut job =
            UnpackJob::new(UnpackOptions::default()).expect("default options should be valid");
        let error = job
            .push(Source::new("broken.js", "function ("))
            .expect_err("invalid input should fail during push");

        assert_eq!(error.kind(), ErrorKind::Parse);
        assert_eq!(error.input_filename(), Some("broken.js"));
    }

    #[test]
    fn preserved_plain_input_is_returned_without_rewriting() {
        let source = "var untouched = 1;";
        let output = unpack(
            vec![Source::new("plain.js", source)],
            UnpackOptions::default()
                .with_mode(UnpackMode::Strict)
                .with_unmatched(UnmatchedInput::Preserve),
        )
        .expect("preserve should succeed");

        assert_eq!(output.modules.len(), 1);
        assert_eq!(output.modules[0].code, source);
        assert_eq!(output.modules[0].status, ModuleStatus::Preserved);
        assert_eq!(output.inputs[0].module_indices, vec![0]);
    }

    #[test]
    fn a_plain_input_gets_a_name_every_platform_can_write() {
        for (input, expected) in [
            ("<stdin>", "_stdin_"),
            ("src/node:fs.js", "node_fs.js"),
            (r"src\plain.js", "plain.js"),
        ] {
            for unmatched in [UnmatchedInput::Preserve, UnmatchedInput::Process] {
                let output = unpack(
                    vec![Source::new(input, "console.log(1);")],
                    UnpackOptions::default().with_unmatched(unmatched),
                )
                .expect("a plain input is one module");
                assert_eq!(output.modules.len(), 1);
                assert_eq!(
                    output.modules[0].filename, expected,
                    "{input}, {unmatched:?}"
                );
            }
        }
    }

    // `a` at column 4 maps to the original name `count`.
    const COUNT_MAP: &[u8] =
        br#"{"version":3,"sources":["orig.js"],"names":["count"],"mappings":"IAAAA"}"#;

    #[test]
    fn an_input_source_map_names_the_modules_of_its_input() {
        let output = unpack(
            vec![Source::new("plain.js", "var a = 1;\nuse(a);\n").with_source_map(COUNT_MAP)],
            UnpackOptions::default()
                .with_mode(UnpackMode::Strict)
                .with_unmatched(UnmatchedInput::Process),
        )
        .expect("an input source map is accepted");
        let code = &output.modules[0].code;
        assert!(code.contains("use(count)"), "{code}");
    }

    #[test]
    fn an_input_source_map_that_does_not_parse_is_a_source_map_error() {
        let error = unpack(
            vec![Source::new("plain.js", "var a = 1;").with_source_map(b"not a map".to_vec())],
            UnpackOptions::default(),
        )
        .expect_err("a broken map fails");
        assert_eq!(error.kind(), ErrorKind::SourceMap);
    }

    #[test]
    fn raw_mode_rejects_an_input_source_map() {
        let mut job = UnpackJob::new(UnpackOptions::default().with_modules(ModuleMode::Raw))
            .expect("raw job");
        let error = job
            .push(Source::new("plain.js", "var a = 1;").with_source_map(COUNT_MAP))
            .expect_err("raw output runs no renaming");
        assert_eq!(error.kind(), ErrorKind::InvalidOptions);
    }

    #[test]
    fn raw_output_maps_are_rejected_during_job_creation() {
        let error = UnpackJob::new(
            UnpackOptions::default()
                .with_modules(ModuleMode::Raw)
                .with_output_source_maps(true),
        )
        .expect_err("invalid combination should fail");
        assert_eq!(error.kind(), ErrorKind::InvalidOptions);
    }

    #[test]
    fn duplicate_input_filenames_fail_as_ambiguous_public_paths() {
        let error = unpack(
            vec![
                Source::new("same.js", "export const first = 1;"),
                Source::new("same.js", "export const second = 2;"),
            ],
            UnpackOptions::default().with_mode(UnpackMode::Strict),
        )
        .expect_err("duplicate physical identities must fail before emission");

        assert!(
            error.to_string().contains("ambiguous public module path"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn distinct_input_paths_keep_distinct_ids_and_provenance() {
        let output = unpack(
            vec![
                Source::new("first/same.js", "export const first = 1;"),
                Source::new("second/same.js", "export const second = 2;"),
            ],
            UnpackOptions::default().with_mode(UnpackMode::Strict),
        )
        .expect("distinct physical filenames should remain distinguishable");

        assert_eq!(output.inputs.len(), 2);
        assert_eq!(output.inputs[0].id.get(), 0);
        assert_eq!(output.inputs[1].id.get(), 1);
        assert_eq!(output.inputs[0].module_indices.len(), 1);
        assert_eq!(output.inputs[1].module_indices.len(), 1);
        assert_ne!(
            output.inputs[0].module_indices,
            output.inputs[1].module_indices
        );
        let first_module = output.inputs[0].module_indices[0];
        let second_module = output.inputs[1].module_indices[0];
        assert_eq!(output.modules[first_module].provenance[0].input.get(), 0);
        assert_eq!(output.modules[second_module].provenance[0].input.get(), 1);
    }

    #[test]
    fn provenance_less_synthesized_module_is_associated_with_all_processed_inputs() {
        let processed = vec![
            ProcessedInput {
                id: InputId::from_index(0),
            },
            ProcessedInput {
                id: InputId::from_index(1),
            },
        ];
        let mut reports = ["first.js", "second.js"]
            .into_iter()
            .zip(&processed)
            .map(|(filename, input)| InputReport {
                id: input.id,
                filename: filename.to_string(),
                detection: InputDetection::Plain,
                refusal: None,
                action: InputAction::Processed,
                module_indices: Vec::new(),
            })
            .collect::<Vec<_>>();
        let output = wakaru_core::driver::PreparedUnpackOutput {
            modules: vec![wakaru_core::driver::PreparedModuleOutput {
                filename: "synthesized.js".to_string(),
                code: "export {};".to_string(),
                ..Default::default()
            }],
            warnings: vec![decompile_failed_warning("synthesized.js")],
            ..Default::default()
        };

        let converted = convert_core_output(output, &processed, &mut reports, false);

        assert_eq!(converted.modules.len(), 1);
        assert!(converted.modules[0].provenance.is_empty());
        assert_eq!(reports[0].module_indices, vec![0]);
        assert_eq!(reports[1].module_indices, vec![0]);
        assert_eq!(converted.diagnostics[0].input, None);
    }

    #[test]
    fn span_less_module_diagnostic_keeps_its_input() {
        let processed = vec![ProcessedInput {
            id: InputId::from_index(0),
        }];
        let mut reports = vec![InputReport {
            id: processed[0].id,
            filename: "chunk.js".to_string(),
            detection: InputDetection::Structural(BundleFormat::Webpack5),
            refusal: None,
            action: InputAction::Processed,
            module_indices: Vec::new(),
        }];
        let output = wakaru_core::driver::PreparedUnpackOutput {
            modules: vec![wakaru_core::driver::PreparedModuleOutput {
                filename: "module-1.js".to_string(),
                ..Default::default()
            }],
            warnings: vec![decompile_failed_warning("module-1.js")],
            ..Default::default()
        };

        let converted = convert_core_output(output, &processed, &mut reports, false);

        assert!(converted.modules[0].provenance.is_empty());
        assert_eq!(reports[0].module_indices, vec![0]);
        assert_eq!(converted.diagnostics[0].module, Some(0));
        assert_eq!(converted.diagnostics[0].input, Some(processed[0].id));
    }

    /// `102:()=>{}` is the factory of an empty required file (producer
    /// webpack@5.98.0 mode=production).
    #[test]
    fn empty_factory_in_one_of_several_inputs_is_reported_by_that_input() {
        let output = unpack(
            vec![
                Source::new(
                    "chunk-a.js",
                    r#"(self.webpackChunkdemo=self.webpackChunkdemo||[]).push([[100],{101:(e,t,r)=>{"use strict";r(102);e.exports=function(){return"a"}},102:()=>{}}]);"#,
                ),
                Source::new(
                    "chunk-b.js",
                    r#"(self.webpackChunkdemo=self.webpackChunkdemo||[]).push([[200],{201:(e,t,r)=>{"use strict";e.exports=function(){return"b"}}}]);"#,
                ),
            ],
            UnpackOptions::default().with_mode(UnpackMode::Strict),
        )
        .expect("webpack chunks should unpack");

        let empty = output
            .modules
            .iter()
            .position(|module| module.filename == "module-102.js")
            .expect("empty factory should be emitted");
        assert!(output.modules[empty].provenance.is_empty());
        assert!(output.inputs[0].module_indices.contains(&empty));
        assert!(!output.inputs[1].module_indices.contains(&empty));
    }

    fn decompile_failed_warning(filename: &str) -> wakaru_core::UnpackWarning {
        wakaru_core::UnpackWarning {
            filename: filename.to_string(),
            kind: wakaru_core::UnpackWarningKind::DecompileFailed,
            message: "decompile failed".to_string(),
        }
    }

    #[test]
    fn parse_recovery_is_reported_without_optional_diagnostics() {
        let output = unpack(
            vec![Source::new(
                "duplicate-label.js",
                "label: label: break label;",
            )],
            UnpackOptions::default().with_mode(UnpackMode::Strict),
        )
        .expect("recoverable input should produce output");

        assert!(output
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == crate::DiagnosticCode::InputParseRecovered));
    }

    #[test]
    fn opaque_webpack_factory_has_failed_status_and_stable_diagnostic() {
        let source = r#"
(() => {
  var modules = ({
    0: ((module, exports, load) => {
      if (globalThis.useAlternate) load = globalThis.alternateLoader;
      module.exports = load;
    }),
    1: ((module) => { module.exports = "stable"; })
  });
  var cache = {};
  function __nccwpck_require__(id) {
    var module = cache[id] = { exports: {} };
    modules[id](module, module.exports, __nccwpck_require__);
    return module.exports;
  }
  module.exports = __nccwpck_require__(0);
})();
"#;

        let output = unpack(
            vec![Source::new("webpack5-opaque-factory.js", source)],
            UnpackOptions::default().with_mode(UnpackMode::Strict),
        )
        .expect("partial structural recovery should remain successful");

        let failed = output
            .modules
            .iter()
            .find(|module| module.filename == "module-0.js")
            .expect("opaque module should be present");
        assert_eq!(failed.status, ModuleStatus::DecompileFailed);
        assert_eq!(failed.entry, EntryStatus::Entry);
        assert!(output.diagnostics.iter().any(|diagnostic| {
            diagnostic
                .module
                .is_some_and(|index| output.modules[index].filename == "module-0.js")
                && diagnostic.code == crate::DiagnosticCode::WebpackFactoryRecoveryFailed
                && diagnostic.code.as_str() == "webpack_factory_recovery_failed"
        }));
        assert_eq!(
            output
                .modules
                .iter()
                .find(|module| module.filename == "module-1.js")
                .map(|module| module.status),
            Some(ModuleStatus::Decompiled)
        );
    }

    #[test]
    fn runtime_residual_is_a_warning_on_a_decompiled_module() {
        let source = r#"(globalThis.TURBOPACK || (globalThis.TURBOPACK = [])).push([document.currentScript,
101, t => { t.v(function (url) { return t.L(url); }); }
]);"#;

        let output = unpack(
            vec![Source::new("turbopack-chunk.js", source)],
            UnpackOptions::default(),
        )
        .expect("unpack should succeed");

        let index = output
            .modules
            .iter()
            .position(|module| module.filename == "module-101.js")
            .expect("module should be present");
        assert_eq!(output.modules[index].status, ModuleStatus::Decompiled);
        let [diagnostic] = output.diagnostics.as_slice() else {
            panic!("expected one diagnostic: {:?}", output.diagnostics);
        };
        assert_eq!(diagnostic.module, Some(index));
        assert_eq!(diagnostic.code, crate::DiagnosticCode::RuntimeResidual);
        assert_eq!(diagnostic.code.as_str(), "runtime_residual");
        assert_eq!(diagnostic.severity, crate::DiagnosticSeverity::Warning);
    }
}
