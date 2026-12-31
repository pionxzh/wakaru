use crate::common::{assert_eq_normalized, render_pipeline, render_rule};
use wakaru_core::rules::ImportDedup;

#[test]
fn removes_exact_duplicate_named_imports() {
    let input = r#"
import { foo } from "pkg";
import { foo } from "pkg";
use(foo);
"#;
    let expected = r#"
import { foo } from "pkg";
use(foo);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), expected);
}

#[test]
fn removes_duplicate_named_import_and_renames_uses() {
    let input = r#"
import { foo } from "pkg";
import { foo as bar } from "pkg";
use(foo, bar);
"#;
    let expected = r#"
import { foo } from "pkg";
use(foo, foo);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), expected);
}

#[test]
fn keeps_duplicate_import_when_canonical_name_is_shadowed_at_use() {
    let input = r#"
import primary from "pkg";
import alternate from "pkg";
function read() {
  use(alternate);
  const primary = makeLocal();
  return primary;
}
use(primary);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), input);
}

#[test]
fn keeps_duplicate_specifiers_with_different_import_attributes() {
    let input = r#"
import jsonValue from "./resource" with { type: "json" };
import cssValue from "./resource" with { type: "css" };
sink(jsonValue, cssValue);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), input);
}

#[test]
fn does_not_merge_imports_with_different_import_attributes() {
    let input = r#"
import { jsonValue } from "./resource" with { type: "json" };
import { cssValue } from "./resource" with { type: "css" };
sink(jsonValue, cssValue);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), input);
}

#[test]
fn does_not_merge_imports_with_different_phases() {
    let input = r#"
import source sourceValue from "./resource";
import { evaluatedValue } from "./resource";
sink(sourceValue, evaluatedValue);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), input);
}

#[test]
fn keeps_duplicate_specifiers_with_different_phases() {
    let input = r#"
import source sourceValue from "./resource";
import evaluatedValue from "./resource";
sink(sourceValue, evaluatedValue);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), input);
}

#[test]
fn merges_imports_with_identical_request_metadata() {
    let input = r#"
import { first } from "./resource" with { type: "json" };
import { second } from "./resource" with { type: "json" };
sink(first, second);
"#;
    let expected = r#"
import { first, second } from "./resource" with { type: "json" };
sink(first, second);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), expected);
}

#[test]
fn merges_imports_whose_attributes_differ_only_in_order() {
    let input = r#"
import { first } from "./resource" with { type: "json", integrity: "sha256-x" };
import { second } from "./resource" with { integrity: "sha256-x", type: "json" };
sink(first, second);
"#;
    let expected = r#"
import { first, second } from "./resource" with { type: "json", integrity: "sha256-x" };
sink(first, second);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), expected);
}

#[test]
fn does_not_merge_reordered_attributes_with_different_values() {
    let input = r#"
import { first } from "./resource" with { type: "json", integrity: "sha256-x" };
import { second } from "./resource" with { integrity: "sha256-y", type: "json" };
sink(first, second);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), input);
}

#[test]
fn invalid_duplicate_import_attribute_keys_fail_closed() {
    let input = r#"
import { a } from "m" with { type: "json", type: "css" };
import { b } from "m" with { type: "json", type: "css" };
use(a, b);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), input);
}

#[test]
fn a_removed_duplicate_leaves_side_effect_imports() {
    // shape: wild-observed (webpack `n(62);` beside two requires of one module)
    let input = r#"
import "./first.js";
import a from "./dep.js";
import b from "./dep.js";
import "./setup.js";
use(a, b);
"#;
    let expected = r#"
import "./first.js";
import a from "./dep.js";
import "./setup.js";
use(a, a);
"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), expected);
}

#[test]
fn a_merged_import_is_one_binding_for_later_renames() {
    // shape: wild-observed (TypeScript `export * as DomUtils` beside two
    // requires of the same module)
    let input = r#"
var h = require("./utils.js"), b = require("./utils.js");
exports.parse = function(e) { return h.read(e) + b.x; };
exports.DomUtils = require("./utils.js");
"#;
    let expected = r#"
import DomUtils from "./utils.js";
export const parse = function(e) {
    return DomUtils.read(e) + DomUtils.x;
};
export { DomUtils };
"#;
    assert_eq_normalized(&render_pipeline(input), expected);
}

#[test]
fn a_merged_import_under_two_object_keys_follows_a_rename() {
    let input = r#"
module.exports = locales;
var c = { en: require("./module-142.js"), en_GB: require("./module-142.js") };
function locales(e) { return c[e]; }
"#;
    let expected = r#"
import en_GB from "./module-142.js";
export default locales;
const c = { en: en_GB, en_GB };
function locales(e) {
    return c[e];
}
"#;
    assert_eq_normalized(&render_pipeline(input), expected);
}

#[test]
fn keeps_a_duplicate_a_direct_eval_may_read() {
    for source in [r#""bar""#, "code"] {
        let input =
            format!(r#"import {{ foo, foo as bar }} from "pkg"; use(foo, bar, eval({source}));"#);
        assert_eq_normalized(&render_rule(&input, |_| ImportDedup), &input);
    }
    let input = r#"import { foo, foo as bar } from "pkg"; use(foo, bar, eval("foo"));"#;
    let expected = r#"import { foo } from "pkg"; use(foo, foo, eval("foo"));"#;
    assert_eq_normalized(&render_rule(input, |_| ImportDedup), expected);
}
