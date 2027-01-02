mod packer;

use anyhow::Result;
use swc_core::common::{sync::Lrc, Mark, SourceMap, GLOBALS};
use swc_core::ecma::transforms::base::resolver;
use swc_core::ecma::visit::VisitMutWith;

use super::diagnostics::{
    collect_commonjs_export_residual_warnings, collect_commonjs_require_residual_warnings,
    collect_es_source_kept_commonjs_warnings, collect_input_parse_warnings,
    collect_output_diagnostics,
};
use super::error::DriverErrorKind;
use super::io::{
    apply_fixer, build_output_sourcemap, parse_js_with_recovery_owned, print_js,
    print_js_with_srcmap,
};
use super::output_finalize::strip_redundant_module_use_strict;
use super::types::{DecompileOptions, DecompileOutput};
use crate::rules::{
    apply_rules, ImportDedup, PipelineMode, RulePipelineOptions, UnEsbuildKeepNames, UnImportRename,
};
use crate::sourcemap_rename::{apply_sourcemap_renames, parse_sourcemap};

pub fn decompile(source: &str, options: DecompileOptions) -> Result<DecompileOutput> {
    decompile_owned(source.to_string(), options).map_err(|failure| failure.error)
}

#[derive(Debug)]
pub struct OwnedDecompileFailure {
    pub kind: DriverErrorKind,
    pub error: anyhow::Error,
    pub original_source: String,
}

pub fn decompile_owned(
    source: String,
    options: DecompileOptions,
) -> std::result::Result<DecompileOutput, OwnedDecompileFailure> {
    let span = tracing::info_span!("decompile", filename = %options.filename);
    let _enter = span.enter();

    let cm: Lrc<SourceMap> = Default::default();
    let result = GLOBALS.set(&Default::default(), || {
        let parsed = {
            let span = tracing::info_span!("parse");
            let _enter = span.enter();
            parse_js_with_recovery_owned(source, &options.filename, cm.clone())
                .map_err(|error| (DriverErrorKind::Parse, error))?
        };
        let mut module = parsed.module;
        if parsed.recoverable_errors.is_empty()
            && options.sourcemap.is_none()
            && !options.emit_source_map
        {
            if let Some(decoded) = packer::recover(&module, cm.clone()) {
                module = decoded;
            }
        }

        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        {
            let span = tracing::info_span!("resolver");
            let _enter = span.enter();
            module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));
        }

        // Read before the rules rewrite what marks an ES-source module. Only
        // where `UnEsm` runs: below standard and in a `.cjs` file every module
        // stays CommonJS by design.
        let es_source_evidence = (options.diagnostics
            && crate::rules::single_file_runs_un_esm(Some(&options.filename), options.level))
        .then(|| crate::kept_require::es_source_evidence(&module, unresolved_mark));

        {
            let span = tracing::info_span!("rules");
            let _enter = span.enter();
            apply_rules(
                &mut module,
                unresolved_mark,
                RulePipelineOptions::default()
                    .with_mode(PipelineMode::SingleFile)
                    .with_dce_mode(options.dce_mode)
                    .with_rewrite_level(options.level)
                    .with_current_filename(&options.filename),
            );
        }

        // Source-map-enhanced passes (only when sourcemap bytes are supplied).
        if let Some(bytes) = &options.sourcemap {
            let span = tracing::info_span!("sourcemap_renames");
            let _enter = span.enter();
            let sm = parse_sourcemap(bytes).map_err(|error| (DriverErrorKind::SourceMap, error))?;
            module.visit_mut_with(&mut ImportDedup);
            apply_sourcemap_renames(&mut module, &sm, &cm, unresolved_mark);
            module.visit_mut_with(&mut UnImportRename::new(unresolved_mark));
            // Source-map names can make a keep-names wrapper's string match
            // the binding it names.
            module.visit_mut_with(&mut UnEsbuildKeepNames::new(unresolved_mark));
        }

        if options.level >= crate::rules::RewriteLevel::Standard {
            crate::rules::strip_redundant_sentry_source_file(&mut module, &options.filename);
        }
        strip_redundant_module_use_strict(&mut module, &options.filename, true);

        let mut warnings = collect_input_parse_warnings(&parsed.recoverable_errors);
        warnings.extend(collect_commonjs_export_residual_warnings(
            &module,
            unresolved_mark,
            &options.filename,
        ));
        warnings.extend(collect_commonjs_require_residual_warnings(
            &module,
            unresolved_mark,
            &options.filename,
        ));
        if let Some(evidence) = &es_source_evidence {
            warnings.extend(collect_es_source_kept_commonjs_warnings(
                &module,
                unresolved_mark,
                evidence,
                &options.filename,
            ));
        }

        {
            let span = tracing::info_span!("fixer");
            let _enter = span.enter();
            apply_fixer(&mut module).map_err(|error| (DriverErrorKind::Internal, error))?;
        }

        let (code, source_map) = {
            let span = tracing::info_span!("emit");
            let _enter = span.enter();
            if options.emit_source_map {
                let (code, srcmap_buf) = print_js_with_srcmap(&module, cm.clone())
                    .map_err(|error| (DriverErrorKind::Internal, error))?;
                let map_json = build_output_sourcemap(&srcmap_buf, &cm, &options.filename)
                    .map_err(|error| (DriverErrorKind::Internal, error))?;
                (code, Some(map_json))
            } else {
                (
                    print_js(&module, cm.clone())
                        .map_err(|error| (DriverErrorKind::Internal, error))?,
                    None,
                )
            }
        };

        if options.diagnostics {
            warnings.extend(collect_output_diagnostics(&code, &options.filename));
        }

        Ok(DecompileOutput {
            code,
            warnings,
            source_map,
        })
    });

    result.map_err(|(kind, error)| {
        let original_source = cm
            .files()
            .first()
            .map(|file| file.src.to_string())
            .unwrap_or_default();
        OwnedDecompileFailure {
            kind,
            error,
            original_source,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::super::types::UnpackWarningKind;
    use super::*;

    #[test]
    fn diagnostics_off_by_default() {
        let output = decompile("console.log(x);\nlet x = 1;", DecompileOptions::default())
            .expect("decompile should succeed");
        assert!(
            output.warnings.is_empty(),
            "default decompile should produce no diagnostic warnings"
        );
    }

    /// The module goal rejects these sloppy scripts outright; they parse as
    /// scripts instead, with no recovered error to report.
    #[test]
    fn input_only_a_script_accepts_parses_as_a_script() {
        for source in [
            "var yield = 2;\nexports.read = function () { return yield; };",
            "function read(static) { return static; }\nexports.read = read;",
            "var await = 3;\nexports.read = function () { return await; };",
            "outer: for (;;) { yield: for (;;) break yield; }",
        ] {
            let output = decompile(source, DecompileOptions::default())
                .unwrap_or_else(|error| panic!("{source}\n{error}"));
            assert!(
                output.warnings.is_empty(),
                "{source}\n{:#?}",
                output.warnings
            );
            assert!(
                !output.code.contains("export "),
                "{source}\n{}",
                output.code
            );
        }
    }

    /// Input neither goal accepts reports the module parse error.
    #[test]
    fn input_neither_goal_accepts_reports_the_module_error() {
        let error = decompile("var yield = ;", DecompileOptions::default())
            .expect_err("invalid input should fail");
        let message = error.to_string();
        assert!(message.contains("InvalidIdentInStrict"), "{message}");
    }

    #[test]
    fn commonjs_export_residuals_are_reported_without_diagnostics() {
        let output = decompile(
            "exports.run = function () { return this.state; };\nexports.state = 1;\nfunction go() { return exports.run(); }\nexports.go = go;",
            DecompileOptions::default(),
        )
        .expect("decompile should succeed");
        let residuals = output
            .warnings
            .iter()
            .filter(|w| w.kind == UnpackWarningKind::CommonJsExportUnrecovered)
            .collect::<Vec<_>>();
        assert_eq!(
            residuals.len(),
            1,
            "{:#?}\n{}",
            output.warnings,
            output.code
        );
        assert!(residuals[0].message.contains("`run`"));
    }

    #[test]
    fn require_calls_in_es_module_output_are_reported_without_diagnostics() {
        // ES module input: `UnEsm` cannot keep it CommonJS.
        let output = decompile(
            "import h from \"./h\";\nvar x = h(require(\"./p\"));\nexport { x };",
            DecompileOptions::default(),
        )
        .expect("decompile should succeed");
        let residuals = output
            .warnings
            .iter()
            .filter(|w| w.kind == UnpackWarningKind::CommonJsRequireUnrecovered)
            .collect::<Vec<_>>();
        assert_eq!(residuals.len(), 1, "{:#?}", output.warnings);
        assert!(residuals[0].message.contains("\"./p\""));
        assert!(!residuals[0].kind.is_error());

        // A CommonJS module that keeps a require stays CommonJS: nothing to
        // report.
        let output = decompile(
            "exports.load = function () { return require(\"./p\"); };",
            DecompileOptions::default(),
        )
        .expect("decompile should succeed");
        assert!(output.warnings.is_empty(), "{:#?}", output.warnings);
    }

    #[test]
    fn diagnostics_report_an_es_source_module_kept_commonjs() {
        let source = "require.r(exports);\nglobalThis.x = 1;\nvar d = require(\"./d\");\nrequire.d(exports, { a: () => d });";
        let kept = |diagnostics: bool| {
            decompile(
                source,
                DecompileOptions {
                    diagnostics,
                    ..Default::default()
                },
            )
            .expect("decompile should succeed")
            .warnings
            .into_iter()
            .filter(|w| w.kind == UnpackWarningKind::EsSourceKeptCommonJs)
            .collect::<Vec<_>>()
        };
        assert!(kept(false).is_empty());
        let warnings = kept(true);
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(warnings[0].message.contains("require.r, require.d"));
        assert!(warnings[0].message.contains("\"./d\" (top-level)"));

        // Kept only in a function: the source wrote it that way.
        let output = decompile(
            "require.r(exports);\nfunction o() { return require(\"./p\"); }\nrequire.d(exports, { q: () => o });",
            DecompileOptions {
                diagnostics: true,
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        assert!(
            !output
                .warnings
                .iter()
                .any(|w| w.kind == UnpackWarningKind::EsSourceKeptCommonJs),
            "{:#?}",
            output.warnings
        );
    }

    #[test]
    fn diagnostics_skip_es_source_modules_where_single_file_keeps_commonjs() {
        // hypothetical: the CommonJS output of an ES module with a plain
        // top-level require, which `standard` turns into ESM.
        let source = "Object.defineProperty(exports, \"__esModule\", { value: true });\nvar a = require(\"./a\");\nexports.x = a.y;";
        let kept = |filename: &str, level: crate::rules::RewriteLevel| {
            decompile(
                source,
                DecompileOptions {
                    diagnostics: true,
                    filename: filename.into(),
                    level,
                    ..Default::default()
                },
            )
            .expect("decompile should succeed")
            .warnings
            .into_iter()
            .filter(|w| w.kind == UnpackWarningKind::EsSourceKeptCommonJs)
            .count()
        };
        // Below standard and in a `.cjs` file it stays CommonJS by design.
        assert_eq!(kept("input.js", crate::rules::RewriteLevel::Minimal), 0);
        assert_eq!(kept("input.cjs", crate::rules::RewriteLevel::Standard), 0);
        assert_eq!(kept("input.js", crate::rules::RewriteLevel::Standard), 0);
        // The barrier module the test above reports at `standard`.
        let barrier = "require.r(exports);\nglobalThis.x = 1;\nvar d = require(\"./d\");\nrequire.d(exports, { a: () => d });";
        let output = decompile(
            barrier,
            DecompileOptions {
                diagnostics: true,
                filename: "input.js".into(),
                level: crate::rules::RewriteLevel::Minimal,
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        assert!(
            !output
                .warnings
                .iter()
                .any(|w| w.kind == UnpackWarningKind::EsSourceKeptCommonJs),
            "{:#?}",
            output.warnings
        );
    }

    #[test]
    fn owned_decompile_returns_original_source_on_failure() {
        let source = "function (".to_string();
        let failure = decompile_owned(source.clone(), DecompileOptions::default())
            .expect_err("invalid input should fail");
        assert_eq!(failure.original_source, source);
        assert_eq!(failure.kind, DriverErrorKind::Parse);
        assert!(failure.error.to_string().contains("failed to parse"));
    }

    #[test]
    fn owned_decompile_classifies_invalid_source_map_without_message_matching() {
        let failure = decompile_owned(
            "const value = 1;".to_string(),
            DecompileOptions {
                sourcemap: Some(b"not a source map".to_vec()),
                ..Default::default()
            },
        )
        .expect_err("invalid source map should fail");

        assert_eq!(failure.kind, DriverErrorKind::SourceMap);
    }

    #[test]
    fn diagnostics_opt_in_reports_tdz() {
        let output = decompile(
            "console.log(x);\nlet x = 1;",
            DecompileOptions {
                diagnostics: true,
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        assert!(
            output
                .warnings
                .iter()
                .any(|w| w.kind == UnpackWarningKind::TdzViolation),
            "diagnostics should report TDZ violation"
        );
    }

    #[test]
    fn diagnostics_opt_in_reports_recovered_input_parse_errors() {
        let output = decompile(
            "label: label: break label;",
            DecompileOptions {
                diagnostics: true,
                filename: "duplicate-label.js".to_string(),
                ..Default::default()
            },
        )
        .expect("recovered input parse should still decompile");
        assert!(
            output
                .warnings
                .iter()
                .any(|w| w.kind == UnpackWarningKind::InputParseRecovered),
            "diagnostics should report recovered input parse error: {:?}",
            output.warnings
        );
    }

    #[test]
    fn recovered_input_parse_errors_are_operational_diagnostics() {
        let output = decompile(
            "label: label: break label;",
            DecompileOptions {
                filename: "duplicate-label.js".to_string(),
                ..Default::default()
            },
        )
        .expect("recovered input parse should still decompile");
        assert!(output
            .warnings
            .iter()
            .any(|warning| warning.kind == UnpackWarningKind::InputParseRecovered));
    }

    #[test]
    fn repeated_input_parse_signatures_are_coalesced() {
        let output = decompile(
            "with (first) { consume(first); }\nwith (second) { consume(second); }",
            DecompileOptions {
                filename: "classic-script.js".to_string(),
                ..Default::default()
            },
        )
        .expect("classic script should recover under the module parser");
        let warnings = output
            .warnings
            .iter()
            .filter(|warning| warning.kind == UnpackWarningKind::InputParseRecovered)
            .collect::<Vec<_>>();

        assert_eq!(warnings.len(), 1, "warnings should coalesce: {warnings:#?}");
        assert!(warnings[0].message.contains("WithInStrict"));
        assert!(warnings[0].message.contains("2 occurrences"));
        assert!(warnings[0].message.contains("classic-script.js:1:1"));
    }

    #[test]
    fn diagnostics_opt_in_reports_recovered_output_parse_errors() {
        let output = decompile(
            "label: label: break label;",
            DecompileOptions {
                diagnostics: true,
                filename: "duplicate-label.js".to_string(),
                ..Default::default()
            },
        )
        .expect("recovered output parse should still return emitted code");
        assert!(
            output
                .warnings
                .iter()
                .any(|w| w.kind == UnpackWarningKind::OutputParseRecovered),
            "diagnostics should report recovered output parse error: {:?}",
            output.warnings
        );
        assert!(
            output.has_errors(),
            "recovered output parse errors should be error-severity diagnostics"
        );
    }

    #[test]
    fn diagnostics_opt_in_reports_duplicate_lexical_declarations() {
        let output = decompile(
            "let a = 1;\nlet a = 2;",
            DecompileOptions {
                diagnostics: true,
                filename: "duplicate.js".to_string(),
                ..Default::default()
            },
        )
        .expect("duplicate declarations should still return emitted code");
        assert!(
            output
                .warnings
                .iter()
                .any(|w| w.kind == UnpackWarningKind::DuplicateDeclaration),
            "diagnostics should report duplicate declaration: {:?}",
            output.warnings
        );
        assert!(
            output.has_errors(),
            "duplicate declarations should be error-severity diagnostics"
        );
    }

    #[test]
    fn diagnostics_var_const_conflicts_are_error_severity() {
        for source in [
            "export const value = 1; export var value = 2;",
            "export var value = 1; export const value = 2;",
        ] {
            // Direct eval keeps the var declaration from being upgraded to
            // const, so this exercises the mixed declaration conflict.
            let source = format!("{source} function dynamic(code) {{ return eval(code); }}");
            let output = decompile(
                &source,
                DecompileOptions {
                    diagnostics: true,
                    filename: "duplicate.js".into(),
                    ..Default::default()
                },
            )
            .expect("diagnostics retain the emitted code");
            assert!(
                output
                    .warnings
                    .iter()
                    .any(|warning| { warning.kind == UnpackWarningKind::DuplicateDeclaration }),
                "{source}\n{:?}",
                output.warnings
            );
            assert!(output.code.contains("export var value"), "{}", output.code);
            assert!(output.has_errors(), "{source}");
        }
    }

    #[test]
    fn diagnostics_duplicate_declarations_inside_block() {
        let output = decompile(
            "{ const x = 1; const x = 2; }",
            DecompileOptions {
                diagnostics: true,
                filename: "block-dup.js".to_string(),
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        assert!(
            output
                .warnings
                .iter()
                .any(|w| w.kind == UnpackWarningKind::DuplicateDeclaration),
            "should detect duplicate declarations inside block: {:?}",
            output.warnings
        );
    }

    #[test]
    fn diagnostics_no_false_positive_across_block_scopes() {
        let output = decompile(
            "{ const x = 1; } { const x = 2; }",
            DecompileOptions {
                diagnostics: true,
                filename: "separate-scopes.js".to_string(),
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        assert!(
            !output
                .warnings
                .iter()
                .any(|w| w.kind == UnpackWarningKind::DuplicateDeclaration),
            "separate block scopes should not report duplicate: {:?}",
            output.warnings
        );
    }

    #[test]
    fn diagnostics_no_false_positive_across_for_of_loops() {
        let output = decompile(
            "function f(items) { for (const x of items) { } for (const x of items) { } }",
            DecompileOptions {
                diagnostics: true,
                filename: "for-of-scopes.js".to_string(),
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        assert!(
            !output
                .warnings
                .iter()
                .any(|w| w.kind == UnpackWarningKind::DuplicateDeclaration),
            "separate for-of loop scopes should not report duplicate: {:?}",
            output.warnings
        );
    }

    #[test]
    fn diagnostics_valid_output_no_parse_warning() {
        let output = decompile(
            "const x = 1;",
            DecompileOptions {
                diagnostics: true,
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        assert!(
            !output.warnings.iter().any(|w| matches!(
                w.kind,
                UnpackWarningKind::OutputParseRecovered | UnpackWarningKind::OutputParseFailed
            )),
            "valid output should not produce parse warning"
        );
    }

    #[test]
    fn diagnostics_verify_sloppy_output_as_script_when_no_module_syntax_exists() {
        for (filename, source) in [
            ("with.js", "with (scope) { value = key; }"),
            (
                "arguments.js",
                "function read(arguments) { return arguments.value; }",
            ),
            ("delete.js", "delete removable;"),
        ] {
            let output = decompile(
                source,
                DecompileOptions {
                    diagnostics: true,
                    filename: filename.to_string(),
                    ..Default::default()
                },
            )
            .expect("sloppy script should decompile");
            assert!(
                !output.warnings.iter().any(|warning| matches!(
                    warning.kind,
                    UnpackWarningKind::OutputParseRecovered | UnpackWarningKind::OutputParseFailed
                )),
                "valid sloppy-script output must not be rejected as a strict module: {:?}",
                output.warnings
            );
        }
    }

    #[test]
    fn diagnostics_keep_module_output_under_strict_source_goal() {
        let output = decompile(
            "export const marker = 1; with (scope) { value = key; }",
            DecompileOptions {
                diagnostics: true,
                filename: "strict-module.js".to_string(),
                ..Default::default()
            },
        )
        .expect("recovered module parse should still emit diagnostics");
        assert!(
            output
                .warnings
                .iter()
                .any(|warning| warning.kind == UnpackWarningKind::OutputParseRecovered),
            "module syntax must keep strict-mode parse validation: {:?}",
            output.warnings
        );
    }

    #[test]
    fn emit_source_map_off_by_default() {
        let output = decompile("const x = 1;", DecompileOptions::default())
            .expect("decompile should succeed");
        assert!(
            output.source_map.is_none(),
            "source map should not be generated by default"
        );
    }

    #[test]
    fn emit_source_map_produces_valid_v3_map() {
        let output = decompile(
            "var a = 1;\nvar b = a && a.x && a.x.y;",
            DecompileOptions {
                filename: "test-input.js".to_string(),
                emit_source_map: true,
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        let map_json = output
            .source_map
            .expect("source map should be generated when emit_source_map is true");

        let sm = sourcemap::SourceMap::from_reader(map_json.as_bytes())
            .expect("source map JSON should parse as valid v3");
        assert_eq!(sm.get_file(), Some("test-input.js"));
        assert!(sm.get_source_count() > 0, "should have at least one source");
        assert!(sm.get_token_count() > 0, "should have mapping tokens");
    }

    #[test]
    fn emit_source_map_includes_source_content() {
        let input = "const greeting = 'hello';";
        let output = decompile(
            input,
            DecompileOptions {
                filename: "content-test.js".to_string(),
                emit_source_map: true,
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        let map_json = output.source_map.expect("source map should be generated");
        let sm = sourcemap::SourceMap::from_reader(map_json.as_bytes())
            .expect("source map JSON should parse");
        assert_eq!(
            sm.get_source_contents(0),
            Some(input),
            "source map should embed the original input as sourcesContent"
        );
    }

    #[test]
    fn emit_source_map_tokens_map_back_to_input() {
        let input = "var x = 42;\nvar y = x + 1;";
        let output = decompile(
            input,
            DecompileOptions {
                filename: "mapping-test.js".to_string(),
                emit_source_map: true,
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        let map_json = output.source_map.expect("source map should be generated");
        let sm = sourcemap::SourceMap::from_reader(map_json.as_bytes())
            .expect("source map JSON should parse");

        let has_line_0 = sm.tokens().any(|t| t.get_src_line() == 0);
        let has_line_1 = sm.tokens().any(|t| t.get_src_line() == 1);
        assert!(has_line_0, "should have tokens mapping to input line 0");
        assert!(has_line_1, "should have tokens mapping to input line 1");
    }

    #[test]
    fn emit_source_map_keeps_the_innermost_mapping_per_output_position() {
        // Flipping the comparison moves `a.length` ahead of `1`, while the
        // binary expression keeps its span starting at `1`.
        let input = "function f(a){if(1===a.length)return a}";
        let output = decompile(
            input,
            DecompileOptions {
                filename: "flip.js".to_string(),
                emit_source_map: true,
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        let map_json = output.source_map.expect("source map should be generated");
        let sm = sourcemap::SourceMap::from_reader(map_json.as_bytes())
            .expect("source map JSON should parse");

        let mut positions: Vec<_> = sm
            .tokens()
            .map(|t| (t.get_dst_line(), t.get_dst_col()))
            .collect();
        let total = positions.len();
        positions.dedup();
        assert_eq!(positions.len(), total, "one mapping per output position");

        let (line, text) = output
            .code
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains("a.length === 1"))
            .expect("comparison should be flipped");
        let col = text.find("a.length").expect("flipped operand") as u32;
        let token = sm
            .lookup_token(line as u32, col)
            .expect("flipped operand should be mapped");
        assert_eq!(
            (token.get_dst_line(), token.get_dst_col()),
            (line as u32, col)
        );
        assert_eq!(
            (token.get_src_line(), token.get_src_col()),
            (0, input.find("a.length").unwrap() as u32),
            "the operand should map to itself, not to the constant it was swapped with"
        );
    }

    #[test]
    fn emit_source_map_counts_input_columns_in_utf16_units() {
        // "中文字" is 9 UTF-8 bytes, 3 UTF-16 units, and 6 display columns.
        let input = "var s = \"中文字\", t = foo(s);";
        let output = decompile(
            input,
            DecompileOptions {
                filename: "wide.js".to_string(),
                emit_source_map: true,
                ..Default::default()
            },
        )
        .expect("decompile should succeed");
        let map_json = output.source_map.expect("source map should be generated");
        let sm = sourcemap::SourceMap::from_reader(map_json.as_bytes())
            .expect("source map JSON should parse");

        let foo_line = output
            .code
            .lines()
            .position(|line| line.contains("foo(s)"))
            .expect("output should keep the call") as u32;
        let foo_col = output
            .code
            .lines()
            .nth(foo_line as usize)
            .unwrap()
            .find("foo")
            .unwrap() as u32;
        let token = sm
            .lookup_token(foo_line, foo_col)
            .expect("the call should be mapped");
        let utf16_col = input[..input.find("foo").unwrap()].encode_utf16().count() as u32;
        assert_eq!((token.get_src_line(), token.get_src_col()), (0, utf16_col));
    }
}
