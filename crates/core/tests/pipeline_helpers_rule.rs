mod common;
use common::{
    assert_eq_normalized, changed_rules, render, render_pipeline_between, render_pipeline_until,
    trace_pipeline,
};
use wakaru_core::{
    format_trace_events, trace_rules, DecompileOptions, RewriteLevel, RuleTraceEvent,
    RuleTraceOptions, UnpackWarningKind,
};

// ============================================================
// render_pipeline_until tests
// ============================================================

#[test]
fn pipeline_until_stops_before_later_rules() {
    // `!0` is normalized to `true` by UnminifyBooleans.
    // VarDeclToLetConst converts `var` to `const`.
    // Stopping before VarDeclToLetConst should leave `var`.
    let input = r#"var x = !0;"#;
    let after_booleans = render_pipeline_until(input, "UnminifyBooleans");
    // UnminifyBooleans ran: !0 → true
    assert!(
        after_booleans.contains("true"),
        "UnminifyBooleans should have converted !0 to true, got: {}",
        after_booleans
    );
    // VarDeclToLetConst has NOT run yet: still `var`
    assert!(
        after_booleans.contains("var "),
        "VarDeclToLetConst should not have run yet, got: {}",
        after_booleans
    );
}

#[test]
fn pipeline_until_full_matches_render() {
    // Stopping at the last rule should produce the same output as the full pipeline.
    let input = r#"var x = !0;"#;
    let full = render(input);
    let until_last = render_pipeline_until(input, "UnReturn");
    assert_eq_normalized(&full, &until_last);
}

#[test]
fn pipeline_until_early_stage_preserves_later_patterns() {
    // `void 0` is converted by RemoveVoid. `typeof x == "string"` is converted by UnTypeofStrict.
    // If we stop after FlipComparisons (before RemoveVoid and before UnTypeofStrict),
    // then `void 0` should remain. UnTypeofStrict runs before FlipComparisons? No —
    // looking at pipeline: SimplifySequence, FlipComparisons, UnTypeofStrict...
    // So stopping at FlipComparisons means UnTypeofStrict has NOT run.
    let input = r#"const x = typeof y == "string";"#;
    let result = render_pipeline_until(input, "FlipComparisons");
    // FlipComparisons flips == to ==, but UnTypeofStrict hasn't run so == stays
    assert!(
        result.contains(r#"== "string""#),
        "UnTypeofStrict should not have run, got: {}",
        result
    );

    // Now stop after UnTypeofStrict — should be ===
    let result2 = render_pipeline_until(input, "UnTypeofStrict");
    assert!(
        result2.contains(r#"=== "string""#),
        "UnTypeofStrict should have run, got: {}",
        result2
    );
}

// ============================================================
// render_pipeline_between tests
// ============================================================

#[test]
fn pipeline_between_runs_only_specified_range() {
    // Start from VarDeclToLetConst through SmartRename.
    // Input has `var` which VarDeclToLetConst should convert,
    // but SimplifySequence/FlipComparisons/etc should NOT run
    // (they're before the range).
    let input = r#"var x = !0;"#;
    let result = render_pipeline_between(input, "VarDeclToLetConst", "SmartRename");
    // VarDeclToLetConst ran: var → const
    assert!(
        result.contains("const "),
        "VarDeclToLetConst should have run, got: {}",
        result
    );
    // UnminifyBooleans did NOT run: !0 stays as !0
    assert!(
        result.contains("!0"),
        "UnminifyBooleans should not have run (before range), got: {}",
        result
    );
}

#[test]
fn pipeline_between_single_rule() {
    // Range of one rule: start = stop
    let input = r#"var x = !0;"#;
    let result = render_pipeline_between(input, "UnminifyBooleans", "UnminifyBooleans");
    // UnminifyBooleans ran
    assert!(
        result.contains("true"),
        "UnminifyBooleans should have run, got: {}",
        result
    );
    // VarDeclToLetConst did NOT run
    assert!(
        result.contains("var "),
        "VarDeclToLetConst should not have run, got: {}",
        result
    );
}

#[test]
fn late_decl_init_merge_recovers_const_after_early_kind_pass() {
    let input = "function build(){ var value; value = {}; return value; }";
    let result = render_pipeline_between(input, "VarDeclToLetConst", "MergeDeclarationInit");

    assert!(
        result.contains("const value = {};"),
        "the late merge should recover the declaration kind: {result}"
    );
}

#[test]
fn diagnostics_resolve_smart_rename_output_before_tdz_check() {
    let input = r#"
const api = {
  visit: function (v) {
    for (var queue = [{ entry: v }], index = 0; index < queue.length; index++) {
      var entry = queue[index].entry;
      consume(entry);
    }
  },
};
"#;
    let expected = r#"
const api = {
  visit: function(entry) {
    for (let queue = [{ entry }], index = 0; index < queue.length; index++) {
      const entry = queue[index].entry;
      consume(entry);
    }
  },
};
"#;

    assert_eq_normalized(
        &render_pipeline_between(input, "VarDeclToLetConst", "SmartRename"),
        expected,
    );
    let output = wakaru_core::decompile(
        input,
        DecompileOptions {
            diagnostics: true,
            ..Default::default()
        },
    )
    .expect("fixture should decompile");
    assert!(
        output
            .warnings
            .iter()
            .all(|warning| warning.kind != UnpackWarningKind::TdzViolation),
        "diagnostics must use the binding identities in emitted output: {:?}",
        output.warnings
    );
}

#[test]
fn import_rename_runs_after_export_rename_frees_name() {
    let input = r#"
import { a as a_2 } from "./effects.js";
function a() {}
export { a as takeLatest };
export const actionChannel = a_2;
"#;
    let expected = r#"
import { a } from "./effects.js";
export function takeLatest() {}
export const actionChannel = a;
"#;
    let result = render_pipeline_between(input, "ImportDedup", "UnImportRename");
    assert_eq_normalized(&result, expected);
}

#[test]
fn late_export_rename_runs_after_smart_rename_frees_name() {
    let input = r#"
const v = Object.prototype.hasOwnProperty;
function has(e, t) {
    return v.call(e, t);
}
const w = { assign(e, t) { return Object.assign(e, t); } };
export { w as v };
"#;
    let expected = r#"
const hasOwnProperty = Object.prototype.hasOwnProperty;
function has(e, t) {
    return hasOwnProperty.call(e, t);
}
export const v = { assign(e, t) { return Object.assign(e, t); } };
"#;
    let result = render_pipeline_until(input, "UnExportRename2");
    assert_eq_normalized(&result, expected);
}

#[test]
fn late_parameters_fold_destructuring_after_smart_rename() {
    let input = r#"
const cfg = (B) => {
    const { theme: t } = B;
    return t("blur");
};
"#;
    let expected = r#"
const cfg = ({ theme })=>theme("blur");
"#;
    let result = render_pipeline_until(input, "ArrowReturn2");
    assert_eq_normalized(&result, expected);
}

#[test]
fn jsx_alias_rename_runs_after_late_jsx_recovery() {
    let input = r#"
function render(U) {
    const { widget } = U;
    const W = widget;
    return <W value={payload}/>;
}
"#;
    let expected = r#"
function render(U) {
    const { widget } = U;
    const Widget = widget;
    return <Widget value={payload}/>;
}
"#;
    let result = render_pipeline_between(input, "UnJsx2", "SmartRename2");
    assert_eq_normalized(&result, expected);
}

#[test]
fn default_interop_exposes_runtime_helper_for_later_helper_rule() {
    let input = r#"
var _interopRequireDefault = require("@babel/runtime/helpers/interopRequireDefault");
var _interopRequireWildcard = _interopRequireDefault(require("@babel/runtime/helpers/interopRequireWildcard"));
var foo = (0, _interopRequireWildcard.default)(require("foo"));
"#;
    let expected = r#"
import * as foo from "foo";
"#;

    // The wildcard call itself is unwrapped when UnEsm converts the module.
    let result = render_pipeline_until(input, "UnEsm");
    assert_eq_normalized(&result, expected);
}

// ============================================================
// rule_names test
// ============================================================

#[test]
fn rule_names_contains_key_rules() {
    let names = wakaru_core::rule_names();
    assert!(
        names.contains(&"SimplifySequence"),
        "missing SimplifySequence"
    );
    assert!(names.contains(&"SmartInline"), "missing SmartInline");
    assert!(names.contains(&"SmartRename"), "missing SmartRename");
    assert!(
        names.contains(&"SmartRename2"),
        "missing SmartRename2 (second pass)"
    );
    assert!(
        names.contains(&"UnConditionals2"),
        "missing UnConditionals2 (late full pass)"
    );
    assert!(names.contains(&"UnReturn"), "missing UnReturn");
    assert!(names.contains(&"UnIife2"), "missing UnIife2 (second pass)");
    assert!(
        names.contains(&"UnWebpackInterop2"),
        "missing UnWebpackInterop2 (second pass)"
    );
    assert!(
        names.contains(&"UnWebpackInterop3"),
        "missing UnWebpackInterop3 (third pass)"
    );
    assert!(
        names.contains(&"UnParameters2"),
        "missing UnParameters2 (second pass)"
    );
    assert!(
        names.contains(&"UnParameters3"),
        "missing UnParameters3 (third pass)"
    );
    assert!(
        names.contains(&"ArrowReturn2"),
        "missing ArrowReturn2 (second pass)"
    );
    // UnComputedProperties runs first: it folds Babel's loose
    // computed-properties sequence back into an object literal, which
    // SimplifySequence would otherwise split into statements.
    assert_eq!(names[0], "UnComputedProperties");
    assert_eq!(names[1], "SimplifySequence");
    // Last element should be the late full conditional cleanup.
    assert_eq!(names[names.len() - 1], "UnConditionals2");
}

#[test]
fn rule_descriptors_match_rule_names() {
    let descriptor_names: Vec<&str> = wakaru_core::rule_descriptors()
        .iter()
        .map(|descriptor| descriptor.id)
        .collect();
    assert_eq!(descriptor_names, wakaru_core::rule_names());
}

#[test]
fn rule_descriptors_expose_stage_metadata() {
    let descriptors = wakaru_core::rule_descriptors();

    assert_eq!(descriptors[0].stage, wakaru_core::RuleStage::Syntax);
    assert_eq!(
        descriptors
            .iter()
            .find(|descriptor| descriptor.id == "UnObjectSpread")
            .map(|descriptor| descriptor.stage),
        Some(wakaru_core::RuleStage::Helpers)
    );
    assert_eq!(
        descriptors.last().map(|descriptor| descriptor.stage),
        Some(wakaru_core::RuleStage::Cleanup)
    );
}

#[test]
fn rule_descriptor_dependencies_point_to_earlier_rules() {
    let descriptors = wakaru_core::rule_descriptors();

    for (index, descriptor) in descriptors.iter().enumerate() {
        for required in descriptor.requires {
            let required_index = descriptors
                .iter()
                .position(|candidate| candidate.id == *required)
                .unwrap_or_else(|| {
                    panic!("{} declares unknown dependency {}", descriptor.id, required)
                });
            assert!(
                required_index < index,
                "{} depends on {}, but it does not run earlier",
                descriptor.id,
                required
            );
        }
    }
}

#[test]
fn rule_descriptors_expose_dependency_metadata() {
    let descriptors = wakaru_core::rule_descriptors();
    let requires = |id: &str| {
        descriptors
            .iter()
            .find(|descriptor| descriptor.id == id)
            .map(|descriptor| descriptor.requires)
            .unwrap_or_else(|| panic!("missing descriptor {id}"))
    };

    assert_eq!(
        requires("UnEsm"),
        &[
            "UnInteropRequireDefault",
            "UnInteropRequireWildcard",
            "UnCurlyBraces",
            "UnAssignmentMerging",
            "UnVariableMergingDeclsOnly",
            "UnWebpackInterop"
        ]
    );
    assert_eq!(requires("UnObjectRest3"), &["UnAsyncAwait"]);
    assert_eq!(requires("UnNullishCoalescing2"), &["UnDestructuring"]);
    assert_eq!(requires("UnWebpackInterop2"), &["UnObjectRest3"]);
    assert_eq!(requires("UnWebpackInterop3"), &["UnEsm"]);
    assert_eq!(requires("UnParameters2"), &["UnDestructuring"]);
    assert_eq!(requires("UnParameters3"), &["SmartRename"]);
    assert_eq!(requires("ArrowReturn2"), &["UnParameters3"]);
    assert_eq!(requires("UnExportRename2"), &["SmartRename"]);
    assert_eq!(requires("ExtractInlinedFunction"), &["UnIife2"]);
    assert_eq!(
        requires("UnJsx2"),
        &["SmartRename", "ExtractInlinedFunction"]
    );
    assert_eq!(requires("DeadImports"), &["DeadDecls"]);
}

/// The hard chains and confirmed edges in docs/rule-dependency-inventory.md,
/// as (producer, consumer) pairs: each consumer declares its producer.
#[test]
fn documented_rule_dependencies_are_declared() {
    let descriptors = wakaru_core::rule_descriptors();
    let requires = |id: &str| {
        descriptors
            .iter()
            .find(|descriptor| descriptor.id == id)
            .map(|descriptor| descriptor.requires)
            .unwrap_or_else(|| panic!("missing descriptor {id}"))
    };

    for (producer, consumer) in [
        ("UnBracketNotation", "UnInteropRequireDefault"),
        ("UnIndirectCall", "UnInteropRequireWildcard"),
        ("UnAssignmentMerging", "UnEsm"),
        ("UnVariableMergingDeclsOnly", "UnEsm"),
        ("UnWebpackInterop", "UnEsm"),
        ("UnInteropRequireDefault", "UnEsm"),
        ("UnInteropRequireWildcard", "UnEsm"),
        ("UnEsm", "UnAsyncAwait"),
        ("UnComputedProperties", "SimplifySequence"),
        ("UnPossibleConstructorReturn", "UnEs6Class"),
        ("UnIife", "UnEs6Class"),
        ("UnSpreadArrayLiteral2", "UnEs6Class"),
        ("UnEs6Class", "UnClassFields"),
        ("UnPrototypeClass", "UnClassCallCheck2"),
        ("VarDeclToLetConst", "UnPrototypeClass"),
        ("UnPrototypeClass", "ArrowFunction"),
        ("ArgRest", "UnRestArrayCopy"),
        ("ArrowFunction", "ArrowReturn"),
        ("UnWebpackDefineGetters", "UnWebpackObjectGetters"),
        ("SmartInline", "UnIife2"),
        ("UnNullishCoalescing", "UnConditionals"),
        ("UnOptionalChaining", "UnConditionals"),
        ("UnToConsumableArray", "UnSpreadArrayLiteral"),
        ("UnArgumentSpread", "UnSpreadArrayLiteral"),
        ("UnArrayConcatSpread", "UnSpreadArrayLiteral"),
        ("UnParameters", "UnArrayConcatSpreadRest"),
        ("UnArrayConcatSpreadRest", "UnSpreadArrayLiteral2"),
        ("FlipComparisons", "UnParameters"),
        ("RemoveVoid", "UnParameters"),
        ("UnConditionals", "UnParameters"),
        ("UnCurlyBraces", "UnParameters"),
    ] {
        assert!(
            requires(consumer).contains(&producer),
            "{consumer} must declare {producer}"
        );
    }
}

#[test]
fn rule_names_matches_trace_execution_order() {
    let events = trace_rules(
        "const x = 1;",
        DecompileOptions {
            filename: "fixture.js".to_string(),
            level: RewriteLevel::Aggressive,
            ..Default::default()
        },
        RuleTraceOptions {
            only_changed: false,
            ..Default::default()
        },
    )
    .expect("trace should succeed");

    let expected: Vec<&str> = wakaru_core::rule_names()
        .iter()
        .copied()
        .filter(|&name| name != "DeadImports" && name != "DeadDecls")
        .collect();
    assert_eq!(
        events.iter().map(|event| event.rule).collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn trace_reports_changed_rules_only_by_default() {
    let events = trace_pipeline(
        "const x = void 0;",
        RuleTraceOptions {
            only_changed: true,
            ..Default::default()
        },
    );

    assert!(events.iter().all(|event| event.changed));
    assert!(
        events.iter().any(|event| event.rule == "RemoveVoid"),
        "expected RemoveVoid in changed trace, got: {:?}",
        events.iter().map(|event| event.rule).collect::<Vec<_>>()
    );
    assert!(
        events
            .iter()
            .any(|event| event.before.contains("void 0") && event.after.contains("undefined")),
        "expected before/after code around void replacement"
    );
}

#[test]
fn trace_can_include_unchanged_rules() {
    let events = trace_pipeline(
        "const x = 1;",
        RuleTraceOptions {
            stop_after: Some("FlipComparisons".to_string()),
            only_changed: false,
            ..Default::default()
        },
    );

    assert_eq!(
        events.iter().map(|event| event.rule).collect::<Vec<_>>(),
        vec![
            "UnComputedProperties",
            "SimplifySequence",
            "UnInfinity",
            "FlipComparisons"
        ]
    );
    assert!(events.iter().any(|event| !event.changed));
}

#[test]
fn trace_includes_unchanged_remove_void_when_requested() {
    let events = trace_pipeline(
        "const undefined = 1;",
        RuleTraceOptions {
            stop_after: Some("RemoveVoid".to_string()),
            only_changed: false,
            ..Default::default()
        },
    );

    assert_eq!(
        events.iter().map(|event| event.rule).collect::<Vec<_>>(),
        vec![
            "UnComputedProperties",
            "SimplifySequence",
            "UnInfinity",
            "FlipComparisons",
            "UnTypeofStrict",
            "RemoveVoid"
        ]
    );
    assert!(events
        .iter()
        .any(|event| event.rule == "RemoveVoid" && !event.changed));
}

#[test]
fn trace_supports_rule_ranges() {
    let events = trace_pipeline(
        "const x = void 0;",
        RuleTraceOptions {
            start_from: Some("RemoveVoid".to_string()),
            stop_after: Some("UnminifyBooleans".to_string()),
            only_changed: false,
        },
    );

    assert_eq!(
        events.iter().map(|event| event.rule).collect::<Vec<_>>(),
        vec!["RemoveVoid", "UnminifyBooleans"]
    );
}

#[test]
fn trace_stopping_at_un_esm_matches_the_single_file_decompile() {
    // A trace is a single-file pipeline: stopping it at `UnEsm` must not
    // make `UnEsm` run as unpack does, at every level and with a require
    // left to stages that run only after unpack's fact barrier.
    for (source, level) in [
        ("module.exports = 1;", RewriteLevel::Minimal),
        (
            r#"var helpers = require("./helpers.js");
var alpha = helpers.wrap(require("./alpha.js"));
exports.read = read;
function read() { return alpha; }"#,
            RewriteLevel::Standard,
        ),
    ] {
        let options = || DecompileOptions {
            filename: "fixture.js".to_string(),
            level,
            ..Default::default()
        };
        let events = trace_rules(
            source,
            options(),
            RuleTraceOptions {
                stop_after: Some("UnEsm".to_string()),
                only_changed: false,
                ..Default::default()
            },
        )
        .expect("trace should succeed");
        let traced = &events.last().expect("the trace reaches UnEsm").after;
        let decompiled = wakaru_core::decompile(source, options())
            .expect("decompile should succeed")
            .code;
        assert!(
            !decompiled.contains("export "),
            "the decompile keeps CommonJS:\n{decompiled}"
        );
        assert!(
            !traced.contains("export "),
            "the trace keeps CommonJS as the decompile does:\n{traced}"
        );
    }
}

#[test]
fn changed_rules_helper_returns_only_names() {
    let names = changed_rules("const x = void 0;");
    assert!(names.contains(&"RemoveVoid"));
}

// ============================================================
// format_trace_events tests
// ============================================================

fn event(rule: &'static str, before: &str, after: &str) -> RuleTraceEvent {
    RuleTraceEvent {
        rule,
        changed: before != after,
        before: before.to_string(),
        after: after.to_string(),
    }
}

#[test]
fn format_trace_prints_initial_source_once() {
    let events = vec![
        event("RuleA", "const x = 1;\n", "const x = 2;\n"),
        event("RuleB", "const x = 2;\n", "const x = 3;\n"),
    ];
    let output = format_trace_events(&events);

    // Exactly one "=== initial ===" block.
    assert_eq!(output.matches("=== initial ===").count(), 1);
    // The initial source line appears twice total: once in the initial block
    // and once as "-const x = 1;" inside RuleA's hunk — not three times.
    assert_eq!(output.matches("const x = 1;").count(), 2);
    // Intermediate state "const x = 2;" shows up only as diff body lines
    // (+ in RuleA, - in RuleB) — never as a full duplicated block.
    assert_eq!(output.matches("const x = 2;").count(), 2);
}

#[test]
fn format_trace_emits_unified_diff_for_changed_rules() {
    let events = vec![event(
        "RemoveVoid",
        "const x = void 0;\n",
        "const x = undefined;\n",
    )];
    let output = format_trace_events(&events);

    assert!(
        output.contains("=== RemoveVoid ===\n"),
        "missing rule header: {output}"
    );
    assert!(
        output.contains("@@"),
        "missing unified diff hunk header: {output}"
    );
    assert!(
        output.contains("-const x = void 0;"),
        "missing removed line: {output}"
    );
    assert!(
        output.contains("+const x = undefined;"),
        "missing added line: {output}"
    );
}

#[test]
fn format_trace_unchanged_rule_prints_only_header() {
    let events = vec![event("Noop", "const x = 1;\n", "const x = 1;\n")];
    let output = format_trace_events(&events);

    assert!(output.contains("=== Noop (unchanged) ===\n"), "{output}");
    assert!(
        !output.contains("@@"),
        "unchanged rule should not emit a diff hunk: {output}"
    );
    assert!(
        !output.contains("-const"),
        "unchanged rule should not emit removed lines: {output}"
    );
}

#[test]
fn format_trace_empty_returns_empty_string() {
    assert_eq!(format_trace_events(&[]), "");
}

#[test]
fn trace_rejects_unknown_rule_names() {
    let err = trace_rules(
        "const x = 1;",
        DecompileOptions {
            filename: "fixture.js".to_string(),
            ..Default::default()
        },
        RuleTraceOptions {
            stop_after: Some("NoSuchRule".to_string()),
            ..Default::default()
        },
    )
    .expect_err("unknown trace rule should fail");

    assert_eq!(
        err.kind(),
        wakaru_core::driver::DriverErrorKind::InvalidOptions
    );
    assert!(err.to_string().contains("NoSuchRule"));
}

#[test]
fn trace_rejects_start_rule_after_stop_rule() {
    let err = trace_rules(
        "const x = void 0;",
        DecompileOptions {
            filename: "fixture.js".to_string(),
            ..Default::default()
        },
        RuleTraceOptions {
            start_from: Some("UnminifyBooleans".to_string()),
            stop_after: Some("RemoveVoid".to_string()),
            only_changed: false,
        },
    )
    .expect_err("inverted trace range should fail");
    let message = err.to_string();
    assert!(
        message.contains("UnminifyBooleans") && message.contains("RemoveVoid"),
        "error should name both rules, got: {message}"
    );
}

#[test]
fn trace_accepts_same_start_and_stop_rule() {
    let events = trace_pipeline(
        "const x = void 0;",
        RuleTraceOptions {
            start_from: Some("RemoveVoid".to_string()),
            stop_after: Some("RemoveVoid".to_string()),
            only_changed: false,
        },
    );
    assert_eq!(
        events.iter().map(|event| event.rule).collect::<Vec<_>>(),
        vec!["RemoveVoid"]
    );
}

#[test]
fn trace_accepts_un_parameters_second_pass() {
    trace_rules(
        "function fn(a) { return a; }",
        DecompileOptions {
            filename: "fixture.js".to_string(),
            ..Default::default()
        },
        RuleTraceOptions {
            start_from: Some("UnParameters2".to_string()),
            stop_after: Some("UnParameters2".to_string()),
            only_changed: false,
        },
    )
    .expect("UnParameters2 should be accepted as a trace rule");
}

#[test]
fn babel_maybe_array_like_rest_cleans_all_helpers() {
    let input = r#"
function _maybeArrayLike(r, a, e) { if (a && !Array.isArray(a) && "number" == typeof a.length) { var y = a.length; return _arrayLikeToArray(a, void 0 !== e && e < y ? e : y); } return r(a, e); }
function _toArray(r) { return _arrayWithHoles(r) || _iterableToArray(r) || _unsupportedIterableToArray(r) || _nonIterableRest(); }
function _nonIterableRest() { throw new TypeError("Invalid attempt to destructure non-iterable instance."); }
function _unsupportedIterableToArray(r, a) { if (r) { if ("string" == typeof r) return _arrayLikeToArray(r, a); var t = {}.toString.call(r).slice(8, -1); return "Object" === t && r.constructor && (t = r.constructor.name), "Map" === t || "Set" === t ? Array.from(r) : "Arguments" === t || /^(?:Ui|I)nt(?:8|16|32)(?:Clamped)?Array$/.test(t) ? _arrayLikeToArray(r, a) : void 0; } }
function _arrayLikeToArray(r, a) { (null == a || a > r.length) && (a = r.length); for (var e = 0, n = Array(a); e < a; e++) n[e] = r[e]; return n; }
function _iterableToArray(r) { if ("undefined" != typeof Symbol && null != r[Symbol.iterator] || null != r["@@iterator"]) return Array.from(r); }
function _arrayWithHoles(r) { if (Array.isArray(r)) return r; }
const _items = items;
const _items2 = _maybeArrayLike(_toArray, _items);
const first = _items2[0];
const rest = _arrayLikeToArray(_items2).slice(1);
use(first, rest);
"#;
    let expected = "const _items = items;\nconst [first, ...rest] = _items;\nuse(first, rest);\n";
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn babel_maybe_array_like_tuple_cleans_all_helpers() {
    let input = r#"
function _maybeArrayLike(r, a, e) { if (a && !Array.isArray(a) && "number" == typeof a.length) { var y = a.length; return _arrayLikeToArray(a, void 0 !== e && e < y ? e : y); } return r(a, e); }
function _slicedToArray(r, e) { return _arrayWithHoles(r) || _iterableToArrayLimit(r, e) || _unsupportedIterableToArray(r, e) || _nonIterableRest(); }
function _nonIterableRest() { throw new TypeError("Invalid attempt to destructure non-iterable instance."); }
function _unsupportedIterableToArray(r, a) { if (r) { if ("string" == typeof r) return _arrayLikeToArray(r, a); var t = {}.toString.call(r).slice(8, -1); return "Object" === t && r.constructor && (t = r.constructor.name), "Map" === t || "Set" === t ? Array.from(r) : "Arguments" === t || /^(?:Ui|I)nt(?:8|16|32)(?:Clamped)?Array$/.test(t) ? _arrayLikeToArray(r, a) : void 0; } }
function _arrayLikeToArray(r, a) { (null == a || a > r.length) && (a = r.length); for (var e = 0, n = Array(a); e < a; e++) n[e] = r[e]; return n; }
function _iterableToArrayLimit(r, l) { var t = null == r ? null : "undefined" != typeof Symbol && r[Symbol.iterator] || r["@@iterator"]; if (null != t) { var e, n, i, u, a = [], f = !0, o = !1; try { if (i = (t = t.call(r)).next, 0 === l) { if (Object(t) !== t) return; f = !1; } else for (; !(f = (e = i.call(t)).done) && (a.push(e.value), a.length !== l); f = !0); } catch (r) { o = !0, n = r; } finally { try { if (!f && null != t.return && (u = t.return(), Object(u) !== u)) return; } finally { if (o) throw n; } } return a; } }
function _arrayWithHoles(r) { if (Array.isArray(r)) return r; }
const _pair = pair;
const _pair2 = _maybeArrayLike(_slicedToArray, _pair, 2);
const a = _pair2[0];
const b = _pair2[1];
use(a, b);
"#;
    let expected = "const _pair = pair;\nconst [a, b] = _pair;\nuse(a, b);\n";
    assert_eq_normalized(&render(input), expected);
}
