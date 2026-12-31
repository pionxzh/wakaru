mod diagnostics;
mod discovery;
mod error;
mod export_storage;
pub(crate) mod io;
pub(crate) mod line_index;
mod normalize;
mod output;
mod output_finalize;
mod single_file;
mod trace;
mod types;
mod unpack;
mod unpack_cycles;

pub use crate::unpacker::BundleFormat;
pub use discovery::is_detected_unpack_input;
pub use error::{DriverError, DriverErrorKind, DriverResult};
pub use export_storage::{explain_commonjs_exports, CommonJsExportDecision, CommonJsExportReport};
pub use normalize::{normalize, NormalizeOptions};
pub use output::{
    deduplicate_path, filename_case_key, safe_relative_module_name, safe_relative_module_path,
    sanitize_file_name, sanitize_relative_path,
};
pub(crate) use output::{split_logical_path, DirectorySpellings, PathSegment};
pub use single_file::{decompile, decompile_owned, OwnedDecompileFailure};
pub use trace::{format_trace_events, trace_rules, RuleTraceEvent, RuleTraceOptions};
pub use types::{
    DceMode, DecompileOptions, DecompileOutput, PreparedInputId, PreparedModuleOutput,
    PreparedModuleProvenance, PreparedUnpackOutput, UnpackWarning, UnpackWarningKind,
};
pub use unpack::{
    explain_interop, link_imported_lazy_helpers, prepare_unpack_input,
    prepare_unpack_input_with_policy, prepare_unpack_input_with_source_map, unpack_prepared_inputs,
    unpack_prepared_inputs_with_policy, EdgeReport, InputHelperExports, InteropReport,
    ModuleInterop, PreparedInputDetection, PreparedUnpackInput, ProviderReport, ScopeHoistPolicy,
    SplitRefusal, SplitRefusalReason,
};

/// Legacy adapters retained for `wakaru-core`'s integration tests.
///
/// Production callers should use the published `wakaru` facade. This module
/// remains public only because Cargo integration tests are separate crates.
#[doc(hidden)]
pub mod test_support {
    pub use super::types::{ModuleProvenance, UnpackInput, UnpackOutput};
    pub use super::unpack::{unpack, unpack_files, unpack_files_raw, unpack_raw};
}
