//! Tests for the emitted-module graph validator.
//!
//! The validator is a development/benchmark tool that checks normal unpack
//! output for structural defects that would make it fail to load as ESM.
//! Raw output is deliberately out of scope: raw carries no quality contract.

use wakaru_core::{validate_output_modules, OutputFindingKind};

fn modules(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, code)| (name.to_string(), code.to_string()))
        .collect()
}

fn kinds(pairs: &[(&str, &str)]) -> Vec<(OutputFindingKind, String)> {
    validate_output_modules(&modules(pairs))
        .into_iter()
        .map(|finding| (finding.kind, finding.filename))
        .collect()
}

fn locations(pairs: &[(&str, &str)]) -> Vec<(OutputFindingKind, String, usize, usize)> {
    validate_output_modules(&modules(pairs))
        .into_iter()
        .map(|finding| (finding.kind, finding.filename, finding.line, finding.column))
        .collect()
}

#[test]
fn clean_module_graph_reports_nothing() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"
import { helper } from "./util.js";
import fallback from "./default.js";
console.log(helper(), fallback);
"#,
        ),
        ("util.js", "export function helper() { return 1; }\n"),
        ("default.js", "export default 42;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn esm_commonjs_runtime_residuals_are_reported_at_each_use() {
    let findings = validate_output_modules(&modules(&[(
        "entry.js",
        r#"
export const ready = true;
if (typeof window !== "undefined") window.library = module.exports;
exports.start();
module.exports = ready;
"#,
    )]));

    assert_eq!(
        findings
            .iter()
            .map(|finding| (
                finding.kind,
                finding.line,
                finding.column,
                finding.message.as_str(),
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                OutputFindingKind::EsmCommonJsResidual,
                3,
                53,
                "unresolved CommonJS runtime binding \"module\" remains in ESM output",
            ),
            (
                OutputFindingKind::EsmCommonJsResidual,
                4,
                1,
                "unresolved CommonJS runtime binding \"exports\" remains in ESM output",
            ),
            (
                OutputFindingKind::EsmCommonJsResidual,
                5,
                1,
                "unresolved CommonJS runtime binding \"module\" remains in ESM output",
            ),
        ]
    );
}

#[test]
fn safe_commonjs_typeof_probes_and_shadowed_bindings_are_not_reported() {
    let findings = kinds(&[(
        "entry.js",
        r#"
export const runtimeAvailable =
    typeof module !== "undefined" || typeof exports !== "undefined";
export function inspect(module, exports) {
    return [module.exports, exports.value, globalThis.module];
}
"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn typeof_member_dereference_is_still_a_commonjs_residual() {
    let findings = kinds(&[("entry.js", r#"export const kind = typeof module.exports;"#)]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::EsmCommonJsResidual, "entry.js".into())]
    );
}

#[test]
fn commonjs_script_output_is_outside_the_esm_residual_check() {
    let findings = kinds(&[(
        "entry.js",
        r#"module.exports = function() { return exports.value; };"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn dangling_static_import_is_reported() {
    let findings = kinds(&[(
        "entry.js",
        r#"import { gone } from "./missing.js"; console.log(gone);"#,
    )]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::DanglingRelativeRef, "entry.js".into())]
    );
}

#[test]
fn findings_include_one_based_source_locations() {
    let findings = locations(&[
        (
            "entry.js",
            r#"
import { missing } from "./util.js";
missing = 1;
export const duplicate = 1;
export { missing as duplicate };
"#,
        ),
        ("util.js", "export const other = 1;\n"),
    ]);
    assert_eq!(
        findings,
        vec![
            (OutputFindingKind::DuplicateExport, "entry.js".into(), 5, 10,),
            (OutputFindingKind::AssignToImport, "entry.js".into(), 3, 1,),
            (
                OutputFindingKind::MissingImportedName,
                "entry.js".into(),
                2,
                10,
            ),
        ]
    );
}

#[test]
fn a_url_query_or_fragment_names_the_file_without_it() {
    for source in ["./dep.js?v=1", "./dep.js#part"] {
        let entry =
            format!("import {{ present, gone }} from \"{source}\"; console.log(present, gone);");
        assert_eq!(
            kinds(&[
                ("entry.js", &entry),
                ("dep.js", "export const present = 1;\n"),
            ]),
            vec![(OutputFindingKind::MissingImportedName, "entry.js".into())],
            "{source}"
        );
        assert_eq!(
            kinds(&[("entry.js", &format!("import \"{source}\";"))]),
            vec![(OutputFindingKind::DanglingRelativeRef, "entry.js".into())],
            "{source}"
        );
    }
}

#[test]
fn a_query_without_a_value_needs_the_file_but_not_its_exports() {
    let entry = "import text from \"./dep.js?raw\"; console.log(text);";
    assert_eq!(
        kinds(&[
            ("entry.js", entry),
            ("dep.js", "export const present = 1;\n"),
        ]),
        vec![]
    );
    assert_eq!(
        kinds(&[("entry.js", entry)]),
        vec![(OutputFindingKind::DanglingRelativeRef, "entry.js".into())]
    );
}

#[test]
fn dangling_reference_location_points_to_the_specifier() {
    let findings = locations(&[("entry.js", "\nimport \"./missing.js\";\n")]);
    assert_eq!(
        findings,
        vec![(
            OutputFindingKind::DanglingRelativeRef,
            "entry.js".into(),
            2,
            8,
        )]
    );
}

#[test]
fn dangling_dynamic_import_and_require_are_reported() {
    let findings = kinds(&[(
        "entry.js",
        r#"
import("./gone.js");
const lib = require("./also-gone.js");
console.log(lib);
"#,
    )]);
    assert_eq!(
        findings,
        vec![
            (OutputFindingKind::DanglingRelativeRef, "entry.js".into()),
            (OutputFindingKind::DanglingRelativeRef, "entry.js".into()),
        ]
    );
}

#[test]
fn bare_and_external_specifiers_are_ignored() {
    let findings = kinds(&[(
        "entry.js",
        r#"
import react from "react";
import("some-pkg/lazy");
const fs = require("fs");
console.log(react, fs);
"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn locally_bound_require_is_not_treated_as_module_ref() {
    let findings = kinds(&[(
        "entry.js",
        r#"
function require(spec) { return spec; }
require("./not-a-module.js");
"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn missing_named_import_is_reported() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { missing } from "./util.js"; console.log(missing);"#,
        ),
        ("util.js", "export const other = 1;\n"),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::MissingImportedName, "entry.js".into())]
    );
}

#[test]
fn missing_default_import_is_reported() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import util from "./util.js"; console.log(util);"#,
        ),
        ("util.js", "export const named = 1;\n"),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::MissingImportedName, "entry.js".into())]
    );
}

#[test]
fn import_alias_checks_the_external_name() {
    // `import { une as Une }` must check `une` against the provider, not `Une`.
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { une as Une } from "./util.js"; console.log(Une);"#,
        ),
        ("util.js", "export const une = 1;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn export_star_provides_names_transitively() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { deep } from "./a.js"; console.log(deep);"#,
        ),
        ("a.js", "export * from \"./b.js\";\n"),
        ("b.js", "export const deep = 1;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn conflicting_export_stars_do_not_provide_the_ambiguous_name() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { shared } from "./facade.js"; console.log(shared);"#,
        ),
        (
            "facade.js",
            r#"
export * from "./left.js";
export * from "./right.js";
"#,
        ),
        ("left.js", "export const shared = 1;\n"),
        ("right.js", "export const shared = 2;\n"),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::MissingImportedName, "entry.js".into())]
    );
}

#[test]
fn explicit_reexport_resolves_an_export_star_conflict() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { shared } from "./facade.js"; console.log(shared);"#,
        ),
        (
            "facade.js",
            r#"
export { shared } from "./left.js";
export * from "./left.js";
export * from "./right.js";
"#,
        ),
        ("left.js", "export const shared = 1;\n"),
        ("right.js", "export const shared = 2;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn diamond_export_stars_forward_the_same_origin_once() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { shared } from "./facade.js"; console.log(shared);"#,
        ),
        (
            "facade.js",
            r#"
export * from "./left.js";
export * from "./right.js";
"#,
        ),
        ("left.js", "export * from \"./base.js\";\n"),
        ("right.js", "export * from \"./base.js\";\n"),
        ("base.js", "export const shared = 1;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn export_star_ambiguity_propagates_transitively() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { shared } from "./top.js"; console.log(shared);"#,
        ),
        ("top.js", "export * from \"./facade.js\";\n"),
        (
            "facade.js",
            r#"
export * from "./left.js";
export * from "./right.js";
"#,
        ),
        ("left.js", "export const shared = 1;\n"),
        ("right.js", "export const shared = 2;\n"),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::MissingImportedName, "entry.js".into())]
    );
}

#[test]
fn import_then_reexport_diamond_resolves_to_the_same_origin() {
    // `import { x } ...; export { x };` is an indirect export of the source
    // binding, so two star paths carrying it from the same origin are not
    // ambiguous — the runtime loads this graph.
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { shared } from "./facade.js"; console.log(shared);"#,
        ),
        (
            "facade.js",
            r#"
export * from "./left.js";
export * from "./right.js";
"#,
        ),
        (
            "left.js",
            "import { shared } from \"./base.js\";\nexport { shared };\n",
        ),
        (
            "right.js",
            "import { shared } from \"./base.js\";\nexport { shared };\n",
        ),
        ("base.js", "export const shared = 1;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn import_then_reexport_of_distinct_origins_stays_ambiguous() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { shared } from "./facade.js"; console.log(shared);"#,
        ),
        (
            "facade.js",
            r#"
export * from "./left.js";
export * from "./right.js";
"#,
        ),
        (
            "left.js",
            "import { shared } from \"./base1.js\";\nexport { shared };\n",
        ),
        (
            "right.js",
            "import { shared } from \"./base2.js\";\nexport { shared };\n",
        ),
        ("base1.js", "export const shared = 1;\n"),
        ("base2.js", "export const shared = 2;\n"),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::MissingImportedName, "entry.js".into())]
    );
}

#[test]
fn namespace_import_reexport_diamond_resolves_to_the_same_origin() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { ns } from "./facade.js"; console.log(ns);"#,
        ),
        (
            "facade.js",
            r#"
export * from "./left.js";
export * from "./right.js";
"#,
        ),
        (
            "left.js",
            "import * as ns from \"./base.js\";\nexport { ns };\n",
        ),
        (
            "right.js",
            "import * as ns from \"./base.js\";\nexport { ns };\n",
        ),
        ("base.js", "export const shared = 1;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn external_import_reexport_is_not_claimed_ambiguous() {
    // Both re-exports resolve through an external package; the surface is
    // unknowable, so the validator must not claim ambiguity either way.
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { shared } from "./facade.js"; console.log(shared);"#,
        ),
        (
            "facade.js",
            r#"
export * from "./left.js";
export * from "./right.js";
"#,
        ),
        (
            "left.js",
            "import { shared } from \"some-pkg\";\nexport { shared };\n",
        ),
        (
            "right.js",
            "import { shared } from \"some-pkg\";\nexport { shared };\n",
        ),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn export_star_does_not_forward_default() {
    let findings = kinds(&[
        ("entry.js", r#"import a from "./a.js"; console.log(a);"#),
        ("a.js", "export * from \"./b.js\";\n"),
        ("b.js", "export default 1;\n"),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::MissingImportedName, "entry.js".into())]
    );
}

#[test]
fn external_star_export_suppresses_name_checks() {
    // A provider re-exporting an external package has an unknowable export
    // set; imports from it must not be flagged.
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { anything } from "./a.js"; console.log(anything);"#,
        ),
        ("a.js", "export * from \"some-pkg\";\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn external_star_export_does_not_forward_default() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import fallback from "./a.js"; console.log(fallback);"#,
        ),
        ("a.js", "export * from \"some-pkg\";\n"),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::MissingImportedName, "entry.js".into())]
    );
}

#[test]
fn reexport_of_missing_name_is_reported() {
    let findings = kinds(&[
        ("a.js", "export { nope } from \"./b.js\";\n"),
        ("b.js", "export const yep = 1;\n"),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::MissingImportedName, "a.js".into())]
    );
}

#[test]
fn export_of_missing_local_binding_is_reported() {
    let findings = validate_output_modules(&modules(&[(
        "entry.js",
        "const present = 1;\nexport { present, missing as public_name };\n",
    )]));

    assert_eq!(findings.len(), 1, "unexpected findings: {findings:#?}");
    assert_eq!(findings[0].kind, OutputFindingKind::MissingLocalExport);
    assert_eq!(findings[0].kind.as_str(), "missing_local_export");
    assert_eq!(findings[0].filename, "entry.js");
    assert_eq!(findings[0].line, 2);
    assert_eq!(
        findings[0].message,
        "local export binding \"missing\" is not declared"
    );
}

#[test]
fn imported_and_declared_local_exports_are_valid() {
    let findings = kinds(&[
        (
            "entry.js",
            "import { imported } from \"./provider.js\";\nconst local = 1;\nexport { imported, local };\n",
        ),
        ("provider.js", "export const imported = 1;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn namespace_reexport_provides_its_alias() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { ns } from "./a.js"; console.log(ns);"#,
        ),
        ("a.js", "export * as ns from \"./b.js\";\n"),
        ("b.js", "export const inner = 1;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn duplicate_export_is_reported() {
    let findings = kinds(&[(
        "entry.js",
        r#"
export const twice = 1;
const other = 2;
export { other as twice };
"#,
    )]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::DuplicateExport, "entry.js".into())]
    );
}

#[test]
fn duplicate_export_location_points_to_the_repeated_declarator() {
    let findings = locations(&[(
        "entry.js",
        "export { second };\nexport const first = 1, second = 2;\n",
    )]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::DuplicateExport, "entry.js".into(), 2, 25,)]
    );
}

#[test]
fn duplicate_module_declarations_are_reported() {
    let findings = kinds(&[(
        "entry.js",
        r#"
import { direct, hoisted, looped, lexical } from "pkg";
var direct;
if (ready) {
    var hoisted;
}
for (var looped of values) {}
let lexical;
"#,
    )]);
    assert_eq!(
        findings,
        vec![
            (OutputFindingKind::DuplicateDeclaration, "entry.js".into()),
            (OutputFindingKind::DuplicateDeclaration, "entry.js".into()),
            (OutputFindingKind::DuplicateDeclaration, "entry.js".into()),
            (OutputFindingKind::DuplicateDeclaration, "entry.js".into()),
        ]
    );
}

#[test]
fn duplicate_declaration_location_points_to_the_conflicting_binding() {
    let findings = locations(&[("entry.js", "import { state } from \"pkg\";\nvar state;\n")]);
    assert_eq!(
        findings,
        vec![(
            OutputFindingKind::DuplicateDeclaration,
            "entry.js".into(),
            2,
            5,
        )]
    );
}

#[test]
fn duplicate_top_level_lexical_declarations_are_reported() {
    let findings = kinds(&[(
        "entry.js",
        "export let duplicate = 1;\nlet duplicate = 2;\n",
    )]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::DuplicateDeclaration, "entry.js".into())]
    );
}

#[test]
fn var_const_conflicts_are_reported_in_either_order() {
    for source in [
        "export const value = 1; var value = 2;",
        "var value = 1; export const value = 2;",
    ] {
        assert_eq!(
            kinds(&[("entry.js", source)]),
            vec![(OutputFindingKind::DuplicateDeclaration, "entry.js".into())],
            "{source}",
        );
    }
}

#[test]
fn repeated_hoisted_var_declarations_are_legal() {
    let findings = kinds(&[(
        "entry.js",
        r#"
export const marker = true;
var repeated;
if (marker) {
    var repeated;
}
for (var repeated of []) {}
"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn nested_lexical_and_function_bindings_may_shadow_imports() {
    let findings = kinds(&[(
        "entry.js",
        r#"
import { block_local, function_local, loop_local } from "pkg";
{
    let block_local = 1;
}
function nested() {
    var function_local;
}
for (let loop_local of []) {}
"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn nested_lexical_var_conflicts_are_reported() {
    let findings = kinds(&[
        (
            "block.js",
            "export {};\n{ let state; if (ready) { var state; } }\n",
        ),
        (
            "switch.js",
            "export {};\nswitch (kind) { case 0: let item; break; case 1: var item; }\n",
        ),
        (
            "for.js",
            "export {};\nfor (let value of values) { var value; }\n",
        ),
        (
            "function.js",
            "export function run() { let result; if (ready) { var result; } }\n",
        ),
    ]);
    assert_eq!(
        findings,
        vec![
            (OutputFindingKind::DuplicateDeclaration, "block.js".into()),
            (OutputFindingKind::DuplicateDeclaration, "switch.js".into()),
            (OutputFindingKind::DuplicateDeclaration, "for.js".into()),
            (
                OutputFindingKind::DuplicateDeclaration,
                "function.js".into(),
            ),
        ]
    );
}

#[test]
fn function_parameters_conflict_with_each_other_and_direct_body_lexicals() {
    let findings = kinds(&[
        (
            "body-lexical.js",
            "export {};\nfunction run(value) { let value; }\n",
        ),
        (
            "duplicate-parameter.js",
            "export {};\nfunction run(value, value) {}\n",
        ),
    ]);
    assert_eq!(
        findings,
        vec![
            (
                OutputFindingKind::DuplicateDeclaration,
                "body-lexical.js".into(),
            ),
            (
                OutputFindingKind::DuplicateDeclaration,
                "duplicate-parameter.js".into(),
            ),
        ]
    );
}

#[test]
fn function_parameters_may_share_names_with_var_and_function_declarations() {
    let findings = kinds(&[(
        "entry.js",
        r#"
export {};
function withVar(value) { var value; return value; }
function withFunction(value) { function value() {} return value; }
"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn arrow_and_constructor_parameters_conflict_with_direct_body_lexicals() {
    let findings = kinds(&[
        (
            "arrow.js",
            "export const run = (value) => { let value; };\n",
        ),
        (
            "constructor.js",
            "export class Example { constructor(value) { let value; } }\n",
        ),
    ]);
    assert_eq!(
        findings,
        vec![
            (OutputFindingKind::DuplicateDeclaration, "arrow.js".into()),
            (
                OutputFindingKind::DuplicateDeclaration,
                "constructor.js".into(),
            ),
        ]
    );
}

#[test]
fn catch_parameters_conflict_only_with_direct_body_lexicals() {
    let findings = kinds(&[
        (
            "invalid.js",
            "export {};\ntry {} catch (error) { let error; }\n",
        ),
        (
            "valid.js",
            "export {};\ntry {} catch (error) { var error; { let error; } }\n",
        ),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::DuplicateDeclaration, "invalid.js".into(),)]
    );
}

#[test]
fn nested_sibling_lexicals_and_repeated_vars_are_legal() {
    let findings = kinds(&[(
        "entry.js",
        r#"
export {};
{ let state; }
{ let state; }
switch (kind) {
    case 0: { let item; } break;
    case 1: { let item; } break;
}
for (let value of values) { let value; var other; }
function run() { var result; if (ready) { var result; } }
"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn assign_to_import_is_reported() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"
import { helper } from "./util.js";
helper = 1;
helper++;
({ helper } = {});
"#,
        ),
        ("util.js", "export let helper = 0;\n"),
    ]);
    assert_eq!(
        findings,
        vec![
            (OutputFindingKind::AssignToImport, "entry.js".into()),
            (OutputFindingKind::AssignToImport, "entry.js".into()),
            (OutputFindingKind::AssignToImport, "entry.js".into()),
        ]
    );
}

#[test]
fn namespace_import_write_is_reported() {
    let findings = kinds(&[
        ("entry.js", r#"import * as ns from "./util.js"; ns = 1;"#),
        ("util.js", "export const x = 1;\n"),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::AssignToImport, "entry.js".into())]
    );
}

#[test]
fn shadowed_import_write_is_not_reported() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"
import { helper } from "./util.js";
function local(helper) {
    helper = 1;
    return helper;
}
console.log(helper, local(2));
"#,
        ),
        ("util.js", "export const helper = 0;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn assign_to_const_is_reported() {
    let findings = kinds(&[(
        "entry.js",
        r#"
const top = 1;
top = 2;
function nested() {
    const inner = 1;
    inner += 1;
}
nested();
"#,
    )]);
    assert_eq!(
        findings,
        vec![
            (OutputFindingKind::AssignToConst, "entry.js".into()),
            (OutputFindingKind::AssignToConst, "entry.js".into()),
        ]
    );
}

#[test]
fn unresolved_global_writes_are_not_definite_without_an_environment_model() {
    let findings = kinds(&[(
        "entry.js",
        r#"
export const ready = true;
globalThis = globalThis;
process = process;
console = console;
onmessage = onmessage;
environment_specific_global = 1;
"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn writes_to_declared_and_shadowed_bindings_are_not_undeclared() {
    let findings = kinds(&[(
        "entry.js",
        r#"
export let state = 0;
state = 1;
function update(state) {
    let local = state;
    local++;
    return local;
}
"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn sloppy_script_global_writes_are_outside_the_esm_check() {
    let findings = kinds(&[(
        "entry.js",
        "implicit_global = 1;\nfunction update() { later_global++; }\n",
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn let_reassignment_is_not_reported() {
    let findings = kinds(&[(
        "entry.js",
        r#"
let counter = 0;
counter = 1;
counter++;
for (const item of [1, 2]) {
    console.log(item, counter);
}
"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn for_of_write_to_const_binding_is_scoped_correctly() {
    // `for (const item of ...)` re-binds per iteration; only a write inside
    // the body to that same binding is invalid.
    let findings = kinds(&[(
        "entry.js",
        r#"
for (const item of [1, 2]) {
    item = 3;
}
"#,
    )]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::AssignToConst, "entry.js".into())]
    );
}

#[test]
fn parse_error_is_reported() {
    let findings = locations(&[("entry.js", "const ok = 1;\nfunction {\n")]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::ParseError, "entry.js".into(), 2, 10,)]
    );
}

#[test]
fn sloppy_script_output_falls_back_to_script_goal() {
    // Single-file decompile output can legitimately be a classic script;
    // module-goal-only constructs like `with` must not be parse findings.
    let findings = kinds(&[(
        "entry.js",
        r#"
var scope = { x: 1 };
with (scope) {
    console.log(x);
}
"#,
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn mjs_and_mts_extensions_force_module_goal() {
    let findings = kinds(&[
        ("plain.mjs", "with ({ value: 1 }) { value; }\n"),
        ("typed.mts", "with ({ value: 1 }) { value; }\n"),
    ]);
    assert_eq!(
        findings,
        vec![
            (OutputFindingKind::ParseError, "plain.mjs".into()),
            (OutputFindingKind::ParseError, "typed.mts".into()),
        ]
    );
}

#[test]
fn syntaxless_import_targets_follow_node_syntax_detection() {
    // With no `package.json`, Node runs a `.js` file without module syntax
    // as CommonJS, also when an ES module imports it.
    let findings = kinds(&[
        ("static-entry.js", "import \"./static-leaf.js\";\n"),
        ("static-leaf.js", "with ({ value: 1 }) { value; }\n"),
        ("dynamic-entry.js", "import(\"./dynamic-leaf.js\");\n"),
        ("dynamic-leaf.js", "with ({ value: 1 }) { value; }\n"),
        (
            "reexport-entry.js",
            "export * from \"./reexport-leaf.js\";\n",
        ),
        ("reexport-leaf.js", "with ({ value: 1 }) { value; }\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn imports_of_a_commonjs_sibling_are_not_checked_against_esm_exports() {
    // Node gives the importer `module.exports` as the default and the names
    // cjs-module-lexer detects; the provider keeps its CommonJS runtime.
    let findings = kinds(&[
        (
            "entry.js",
            "import provider, { value } from \"./provider.js\";\nconsole.log(provider, value);\n",
        ),
        (
            "provider.js",
            "const dep = require(\"./dep.js\");\nexports.value = dep.x;\n",
        ),
        ("dep.js", "export const x = 1;\n"),
    ]);
    assert_eq!(findings, vec![]);

    // An ES module provider is still checked.
    let findings = kinds(&[
        (
            "entry.js",
            "import provider from \"./provider.js\";\nconsole.log(provider);\n",
        ),
        ("provider.js", "export const value = 1;\n"),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::MissingImportedName, "entry.js".into())]
    );
}

#[test]
fn explicit_commonjs_extensions_are_not_promoted_to_module_goal() {
    let findings = kinds(&[
        ("entry.mjs", "import \"./provider.cjs\";\n"),
        ("provider.cjs", "module.exports = { value: 1 };\n"),
        ("typed-entry.mts", "import \"./provider.cts\";\n"),
        ("provider.cts", "exports.value = 1;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn explicit_commonjs_extensions_reject_module_only_syntax() {
    let findings = kinds(&[
        ("provider.cjs", "export const value = 1;\n"),
        ("provider.cts", "import \"./side-effect.js\";\n"),
        ("side-effect.js", "console.log('loaded');\n"),
    ]);
    assert_eq!(
        findings,
        vec![
            (OutputFindingKind::ParseError, "provider.cjs".into()),
            (OutputFindingKind::ParseError, "provider.cts".into()),
        ]
    );
}

#[test]
fn syntaxless_mjs_still_gets_esm_runtime_checks() {
    let findings = kinds(&[("entry.mjs", "module.exports = 1;\n")]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::EsmCommonJsResidual, "entry.mjs".into())]
    );
}

#[test]
fn jsx_in_js_output_parses_and_participates_in_graph() {
    // Standard-level UnJsx emits JSX syntax in .js files; the validator must
    // parse it and still catch graph defects in the same file.
    let findings = kinds(&[
        (
            "app.js",
            r#"
import { widget } from "./missing.js";
export function App() {
    return <div className="x">{widget}</div>;
}
"#,
        ),
        ("util.js", "export const helper = 1;\n"),
    ]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::DanglingRelativeRef, "app.js".into())]
    );
}

#[test]
fn extensionless_module_files_resolve() {
    // Some emitted trees carry extensionless module filenames.
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { helper } from "./util"; console.log(helper);"#,
        ),
        ("util", "export const helper = 1;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn extensionless_relative_ref_resolves_to_js_sibling() {
    let findings = kinds(&[
        (
            "entry.js",
            r#"import { helper } from "./util"; console.log(helper);"#,
        ),
        ("util.js", "export const helper = 1;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn nested_directory_references_resolve() {
    let findings = kinds(&[
        (
            "src/entry.js",
            r#"import { a } from "./lib/a.js"; import { b } from "../b.js"; console.log(a, b);"#,
        ),
        ("src/lib/a.js", "export const a = 1;\n"),
        ("b.js", "export const b = 2;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn relative_ref_escaping_the_root_is_dangling() {
    let findings = kinds(&[(
        "entry.js",
        r#"import { x } from "../outside.js"; console.log(x);"#,
    )]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::DanglingRelativeRef, "entry.js".into())]
    );
}

#[test]
fn name_checks_are_skipped_for_dangling_targets() {
    // A missing module already produces a dangling finding; don't stack a
    // missing-name finding on top of it.
    let findings = kinds(&[(
        "entry.js",
        r#"import { x } from "./missing.js"; console.log(x);"#,
    )]);
    assert_eq!(
        findings,
        vec![(OutputFindingKind::DanglingRelativeRef, "entry.js".into())]
    );
}

#[test]
fn unresolved_reference_declared_only_by_one_sibling_is_reported() {
    let findings = validate_output_modules(&modules(&[
        (
            "entry.js",
            r#"
import { load } from "./chunk.js";
const lazyNamespace = {};
export function helper() {}
load();
"#,
        ),
        (
            "chunk.js",
            r#"
export function load() {
    helper();
    return Promise.resolve().then(() => lazyNamespace);
}
if (typeof helper === "function") {}
"#,
        ),
    ]));

    assert_eq!(
        findings
            .iter()
            .map(|f| (f.kind, f.filename.as_str(), f.line, f.column))
            .collect::<Vec<_>>(),
        vec![
            (OutputFindingKind::UnresolvedReference, "chunk.js", 3, 5),
            (OutputFindingKind::UnresolvedReference, "chunk.js", 4, 41),
        ]
    );
    assert_eq!(
        findings[0].message,
        "unresolved identifier \"helper\" is declared at module scope only by entry.js, which this module does not import"
    );
}

#[test]
fn unresolved_reference_declared_by_several_modules_is_ambiguous() {
    // Reused minified locals: `B` is a module-scope name in two modules, so
    // the free `B` in the third proves nothing without the input.
    let findings = kinds(&[
        ("a.js", "const B = 1;\nexport { B };\n"),
        ("b.js", "function B() {}\nexport default B;\n"),
        ("c.js", "export default B;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn ecmascript_builtins_declared_by_a_polyfill_module_are_not_sibling_matched() {
    let findings = kinds(&[
        (
            "polyfill.js",
            "var Promise = function Promise() {};\nexport { Promise };\n",
        ),
        ("user.js", "export const ready = Promise.resolve(1);\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn input_free_identifiers_excuse_the_same_free_names_in_output() {
    let inputs = modules(&[(
        "bundle.js",
        r#"
(() => {
    var q = typeof Bun !== "undefined" ? Bun.version : null;
    try { regeneratorRuntime = q; } catch (e) {}
    console.log(q, void 0);
})();
"#,
    )]);
    let outputs = modules(&[(
        "entry.js",
        r#"
const q = typeof Bun !== "undefined" ? Bun.version : null;
try {
    regeneratorRuntime = q;
} catch (e) {}
console.log(q, undefined, <div />);
export default B;
"#,
    )]);

    let findings = wakaru_core::validate_output_modules_with_inputs(&outputs, &inputs);
    assert_eq!(
        findings
            .iter()
            .map(|f| (f.kind, f.filename.as_str(), f.line, f.column))
            .collect::<Vec<_>>(),
        vec![(OutputFindingKind::UnresolvedReference, "entry.js", 7, 16)]
    );
    assert_eq!(
        findings[0].message,
        "unresolved identifier \"B\" is not a free identifier anywhere in the input"
    );
}

#[test]
fn input_comparison_does_not_duplicate_export_specifier_findings() {
    let inputs = modules(&[("bundle.js", "console.log(1);\n")]);
    let outputs = modules(&[("entry.js", "export { missing };\n")]);

    let findings = wakaru_core::validate_output_modules_with_inputs(&outputs, &inputs);
    assert_eq!(
        findings.iter().map(|f| f.kind).collect::<Vec<_>>(),
        vec![OutputFindingKind::MissingLocalExport]
    );
}

#[test]
fn unparsable_input_is_reported_on_the_input_filename() {
    let inputs = modules(&[("bundle.js", "function (\n")]);
    let outputs = modules(&[("entry.js", "export const ok = 1;\n")]);

    let findings = wakaru_core::validate_output_modules_with_inputs(&outputs, &inputs);
    assert_eq!(
        findings
            .iter()
            .map(|f| (f.kind, f.filename.as_str()))
            .collect::<Vec<_>>(),
        vec![(OutputFindingKind::ParseError, "bundle.js")]
    );
    assert!(findings[0].message.starts_with("input parse failed"));
}

#[test]
fn without_inputs_free_host_globals_are_not_reported() {
    let findings = kinds(&[(
        "entry.js",
        "export const isBun = typeof Bun !== \"undefined\" && Bun.version;\n",
    )]);
    assert_eq!(findings, vec![]);
}

#[test]
fn host_globals_declared_by_a_shim_module_are_not_sibling_matched() {
    let findings = kinds(&[
        (
            "console-shim.js",
            "var console = { log() {} };\nexport default console;\n",
        ),
        ("user.js", "console.log(1);\nexport const done = true;\n"),
    ]);
    assert_eq!(findings, vec![]);
}

#[test]
fn module_runtime_names_are_not_compared_against_the_input() {
    // Webpack factories receive `require` and friends as parameters, so the
    // input never uses them freely; the output keeps them for edges the
    // pipeline could not convert.
    let inputs = modules(&[(
        "bundle.js",
        "(function(e,t,n){ n.g.x = 1; if (typeof n.amdD === \"function\") n.amdD(); })();\n",
    )]);
    let outputs = modules(&[
        (
            "module-1.js",
            r#"
global.x = 1;
if (typeof define === "function") define();
function load() { return require("./module-2.js"); }
export { load };
"#,
        ),
        ("module-2.js", "export const two = 2;\n"),
    ]);

    let findings = wakaru_core::validate_output_modules_with_inputs(&outputs, &inputs);
    assert_eq!(findings, vec![]);
}

#[test]
fn input_free_name_suppresses_a_same_spelled_sibling_declaration() {
    // The input uses `SDK` as an environment global; an unrelated output
    // module declares its own local `SDK`. Spelling is not binding identity,
    // and the input evidence wins.
    let inputs = modules(&[(
        "bundle.js",
        "(function () { const SDK = 1; console.log(SDK); })();\nSDK();\n",
    )]);
    let outputs = modules(&[
        (
            "provider.js",
            "const SDK = 1;\nconsole.log(SDK);\nexport {};\n",
        ),
        ("consumer.js", "SDK();\nexport {};\n"),
    ]);

    assert_eq!(
        wakaru_core::validate_output_modules_with_inputs(&outputs, &inputs),
        vec![]
    );
    // Without the input, the sibling heuristic still reports it.
    assert_eq!(
        validate_output_modules(&outputs)
            .iter()
            .map(|f| (f.kind, f.filename.as_str()))
            .collect::<Vec<_>>(),
        vec![(OutputFindingKind::UnresolvedReference, "consumer.js")]
    );
}

#[test]
fn unparsable_input_disables_the_input_comparison() {
    let inputs = modules(&[("good.js", "console.log(1);\n"), ("bad.js", "function (\n")]);
    // `Bun` may well be free in bad.js; a partial baseline must not call it
    // absent.
    let outputs = modules(&[("entry.js", "export const v = Bun.version;\n")]);

    let findings = wakaru_core::validate_output_modules_with_inputs(&outputs, &inputs);
    assert_eq!(
        findings
            .iter()
            .map(|f| (f.kind, f.filename.as_str()))
            .collect::<Vec<_>>(),
        vec![(OutputFindingKind::ParseError, "bad.js")]
    );
}

#[test]
fn scripts_inside_a_gtm_container_are_input_evidence() {
    let inputs = modules(&[(
        "gtm.js",
        r#"var data = {"resource": {"version": "1",
  "macros": [
    {"function": "__v", "vtp_name": "user"},
    {"function": "__jsm", "vtp_javascript": ["template", "(function(){return pageKind})();"]}
  ],
  "tags": [
    {"function": "__html", "tag_id": 7,
      "vtp_html": ["template", "<script>trackVisit(", ["escape", ["macro", 0], 8, 16], ");</script>"]},
    {"function": "__html", "tag_id": 8, "vtp_html": "<script>if (broken {</script>"}
  ],
  "predicates": [], "rules": []}};"#,
    )]);
    let outputs = modules(&[
        ("gtm/tags/html-7-0.js", "trackVisit(__gtm_macro_0);\n"),
        ("gtm/variables/macro-1.js", "(() => pageKind)();\n"),
        ("entry.js", "leftover();\n"),
    ]);

    let findings = wakaru_core::validate_output_modules_with_inputs(&outputs, &inputs);
    assert_eq!(
        findings
            .iter()
            .map(|f| (f.kind, f.filename.as_str()))
            .collect::<Vec<_>>(),
        vec![(OutputFindingKind::UnresolvedReference, "entry.js")]
    );
}
