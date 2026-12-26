use crate::common::{self, assert_eq_normalized, render, render_pipeline_until};
use wakaru_core::facts::{
    HelperExportFact, HelperKind, ModuleFacts, ModuleFactsMap, TypeScriptHelperExportFact,
    TypeScriptHelperKind,
};
use wakaru_core::rules::UnSlicedToArray;
use wakaru_core::RewriteLevel;

#[test]
fn unwraps_sliced_to_array() {
    let input = r#"
var _slicedToArray = require("@babel/runtime/helpers/slicedToArray");
var _ref = _slicedToArray(a, 2);
var name = _ref[0];
var value = _ref[1];
"#;
    // The helper and all indexed bindings are recovered together.
    let output = render(input);
    insta::assert_snapshot!(output);
}

#[test]
fn handles_zero_length() {
    let input = r#"
var _slicedToArray = require("@babel/runtime/helpers/slicedToArray");
var _ref = _slicedToArray(a, 0);
"#;
    let expected = r#"
var [] = a;
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn preserves_elision_only_slice_side_effects() {
    let input = r#"
function _arrayWithHoles(arr) {
    if (Array.isArray(arr)) return arr;
}
function _slicedToArray(arr, i) {
    return _arrayWithHoles(arr) || _iterableToArrayLimit(arr, i) || _unsupportedIterableToArray(arr, i) || _nonIterableRest();
}
function read(iter) {
    var _ref = _slicedToArray(iter, 1);
    return done();
}
"#;
    let expected = r#"
function read(iter) {
    var [,] = iter;
    return done();
}
"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnSlicedToArray"), expected);
}

/// Babel lowers a `for (const [k, v] of …)` head into a `var` temp and
/// `const` element declarations in the loop body. The folded pattern declares
/// the elements, so it keeps their block-scoped kind: a `var` would hoist the
/// element names into the function scope beside the outer bindings Terser
/// gave the same short names. Shape: producer @babel/core@7.28.5
/// plugin-transform-destructuring + plugin-transform-modules-commonjs, then
/// terser@5.51.2 (default options); wild-observed.
#[test]
fn folded_pattern_keeps_block_scoped_element_kind_through_pipeline() {
    let input = r#""use strict";function _slicedToArray(r,t){return _arrayWithHoles(r)||_iterableToArrayLimit(r,t)||_unsupportedIterableToArray(r,t)||_nonIterableRest()}function _nonIterableRest(){throw new TypeError("Invalid attempt to destructure non-iterable instance.\nIn order to be iterable, non-array objects must have a [Symbol.iterator]() method.")}function _unsupportedIterableToArray(r,t){if(r){if("string"==typeof r)return _arrayLikeToArray(r,t);var e={}.toString.call(r).slice(8,-1);return"Object"===e&&r.constructor&&(e=r.constructor.name),"Map"===e||"Set"===e?Array.from(r):"Arguments"===e||/^(?:Ui|I)nt(?:8|16|32)(?:Clamped)?Array$/.test(e)?_arrayLikeToArray(r,t):void 0}}function _arrayLikeToArray(r,t){(null==t||t>r.length)&&(t=r.length);for(var e=0,n=Array(t);e<t;e++)n[e]=r[e];return n}function _iterableToArrayLimit(r,t){var e=null==r?null:"undefined"!=typeof Symbol&&r[Symbol.iterator]||r["@@iterator"];if(null!=e){var n,o,a,i,l=[],s=!0,u=!1;try{if(a=(e=e.call(r)).next,0===t){if(Object(e)!==e)return;s=!1}else for(;!(s=(n=a.call(e)).done)&&(l.push(n.value),l.length!==t);s=!0);}catch(r){u=!0,o=r}finally{try{if(!s&&null!=e.return&&(i=e.return(),Object(i)!==i))return}finally{if(u)throw o}}return l}}function _arrayWithHoles(r){if(Array.isArray(r))return r}Object.defineProperty(exports,"__esModule",{value:!0}),exports.collectPairs=void 0;const collectPairs=r=>{const t=new Map(r),e=[];for(const r of t.entries()){var n=_slicedToArray(r,2);const t=n[0],o=n[1];t.startsWith("_")?e.push(t,o):e.push(`_${t}`,o)}return e.join(",")};exports.collectPairs=collectPairs;"#;
    let expected = r#"
export const collectPairs = (r)=>{
    const t = new Map(r);
    const e = [];
    for (const r of t.entries()){
        const [t, o] = r;
        if (t.startsWith("_")) {
            e.push(t, o);
        } else {
            e.push(`_${t}`, o);
        }
    }
    return e.join(",");
};
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn folded_pattern_takes_element_kind_not_temp_kind() {
    let input = r#"
var _slicedToArray = require("@babel/runtime/helpers/slicedToArray");
function read(pairs) {
    for (const pair of pairs) {
        var _ref = _slicedToArray(pair, 2);
        const key = _ref[0];
        const value = _ref[1];
        use(key, value);
    }
    const _ref2 = _slicedToArray(pairs, 1);
    var first = _ref2[0];
    return first;
}
"#;
    let expected = r#"
function read(pairs) {
    for (const pair of pairs) {
        const [key, value] = pair;
        use(key, value);
    }
    var [first] = pairs;
    return first;
}
"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnSlicedToArray"), expected);
}

/// Elements of different kinds cannot share one declaration; keep the group
/// (hypothetical, a soundness check).
#[test]
fn keeps_group_whose_elements_differ_in_kind() {
    let input = r#"
var _slicedToArray = require("@babel/runtime/helpers/slicedToArray");
function read(pair) {
    var _ref = _slicedToArray(pair, 2);
    const key = _ref[0];
    let value = _ref[1];
    value = key;
    return value;
}
"#;
    let output = render_pipeline_until(input, "UnSlicedToArray");
    assert!(
        output.contains("const key = _ref[0]") && output.contains("let value = _ref[1]"),
        "mixed-kind group was folded:\n{output}"
    );
}

#[test]
fn handles_esm_import() {
    let input = r#"
var _slicedToArray = require("@babel/runtime/helpers/esm/slicedToArray");
var _ref = _slicedToArray(expr, 3);
var x = _ref[0];
"#;
    let output = render(input);
    insta::assert_snapshot!(output);
}

#[test]
fn handles_babel_runtime_esm_import() {
    let input = r#"
import _slicedToArray from "@babel/runtime/helpers/slicedToArray";
var _ref = _slicedToArray(pair, 2);
var key = _ref[0];
var value = _ref[1];
"#;
    let output = render(input);
    insta::assert_snapshot!(output);
}

#[test]
fn handles_swc_external_helper_import() {
    let input = r#"
import { _ as _sliced_to_array } from "@swc/helpers/_/_sliced_to_array";
var _ref = _sliced_to_array(pair, 2);
var key = _ref[0];
var value = _ref[1];
"#;
    let expected = r#"
const [key, value] = pair;
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn handles_cross_module_default_object_helper_member_fact() {
    let mut facts = ModuleFactsMap::new();
    facts.insert(
        "helpers.js",
        ModuleFacts {
            default_object_helper_exports: vec![HelperExportFact {
                exported: "_".into(),
                local: Some("sliced".into()),
                kind: HelperKind::SlicedToArray,
            }],
            ..Default::default()
        },
    );

    let input = r#"
import helpers from "./helpers.js";
var _useState = helpers._(useState(value), 2);
var current = _useState[0];
var setCurrent = _useState[1];
use(current, setCurrent);
"#;
    let expected = r#"
import helpers from "./helpers.js";
var [current, setCurrent] = useState(value);
use(current, setCurrent);
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new_with_facts(&facts)),
        expected,
    );
}

#[test]
fn folds_cross_module_helper_assignment_group() {
    let mut facts = ModuleFactsMap::new();
    facts.insert(
        "helpers.js",
        ModuleFacts {
            default_object_helper_exports: vec![HelperExportFact {
                exported: "_".into(),
                local: Some("sliced".into()),
                kind: HelperKind::SlicedToArray,
            }],
            ..Default::default()
        },
    );

    let input = r#"
import helpers from "./helpers.js";
function Component() {
    var tuple;
    var value;
    var setter;
    value = (tuple = helpers._(React.useState(undefined), 2))[0];
    setter = tuple[1];
    setter(value);
}
"#;
    let expected = r#"
import helpers from "./helpers.js";
function Component() {
    var [value, setter] = React.useState(undefined);
    setter(value);
}
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new_with_facts(&facts)),
        expected,
    );
}

#[test]
fn keeps_assignment_group_when_prior_var_temp_is_read() {
    let input = r#"
import _slicedToArray from "@babel/runtime/helpers/slicedToArray";
function Component(pair) {
    var tuple;
    var value;
    var setter;
    before(tuple);
    value = (tuple = _slicedToArray(pair, 2))[0];
    setter = tuple[1];
    setter(value);
}
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        input,
    );
}

#[test]
fn keeps_assignment_group_for_prior_let_decls() {
    let input = r#"
import _slicedToArray from "@babel/runtime/helpers/slicedToArray";
function Component(pair) {
    let tuple;
    let value;
    let setter;
    value = (tuple = _slicedToArray(pair, 2))[0];
    setter = tuple[1];
    setter(value);
}
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        input,
    );
}

#[test]
fn folds_helper_decl_followed_by_assignment_group() {
    let input = r#"
import _slicedToArray from "@babel/runtime/helpers/slicedToArray";
function Component() {
    var current;
    var setCurrent;
    var tuple = _slicedToArray(useState(value), 2);
    current = tuple[0];
    setCurrent = tuple[1];
    use(current, setCurrent);
}
"#;
    let expected = r#"
function Component() {
    var [current, setCurrent] = useState(value);
    use(current, setCurrent);
}
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        expected,
    );
}

#[test]
fn minimal_keeps_helper_decl_followed_by_assignment_group() {
    let input = r#"
import _slicedToArray from "@babel/runtime/helpers/slicedToArray";
function Component() {
    var current;
    var setCurrent;
    var tuple = _slicedToArray(useState(value), 2);
    current = tuple[0];
    setCurrent = tuple[1];
    use(current, setCurrent);
}
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| {
            UnSlicedToArray::new_with_level(RewriteLevel::Minimal)
        }),
        input,
    );
}

#[test]
fn minimal_keeps_nested_assignment_group() {
    let input = r#"
import _slicedToArray from "@babel/runtime/helpers/slicedToArray";
function Component(pair) {
    var tuple;
    var value;
    var setter;
    value = (tuple = _slicedToArray(pair, 2))[0];
    setter = tuple[1];
    setter(value);
}
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| {
            UnSlicedToArray::new_with_level(RewriteLevel::Minimal)
        }),
        input,
    );
}

#[test]
fn folds_helper_ref_assignment_followed_by_assignment_group() {
    let input = r#"
import { _ as _sliced_to_array } from "@swc/helpers/_/_sliced_to_array";
function Component() {
    var current;
    var setCurrent;
    var ref;
    ref = _sliced_to_array(useState(value), 2);
    current = ref[0];
    setCurrent = ref[1];
    use(current, setCurrent);
}
"#;
    let expected = r#"
function Component() {
    var [current, setCurrent] = useState(value);
    use(current, setCurrent);
}
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        expected,
    );
}

#[test]
fn folds_helper_ref_assignment_with_trailing_ref_value() {
    // swc lowers the statement `[a, b] = f()` to a sequence that ends with
    // `ref`, the value of the assignment expression. The statement discards
    // that value, so the trailing read belongs to the lowered form.
    let input = r#"
import { _ as _sliced_to_array } from "@swc/helpers/_/_sliced_to_array";
function Component() {
    var current;
    var setCurrent;
    var ref;
    ref = _sliced_to_array(useState(value), 2);
    current = ref[0];
    setCurrent = ref[1];
    ref;
    use(current, setCurrent);
}
"#;
    let expected = r#"
function Component() {
    var [current, setCurrent] = useState(value);
    use(current, setCurrent);
}
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        expected,
    );
}

#[test]
fn keeps_helper_ref_assignment_when_ref_is_read_after_its_value() {
    let input = r#"
import { _ as _sliced_to_array } from "@swc/helpers/_/_sliced_to_array";
function Component() {
    var current;
    var setCurrent;
    var ref;
    ref = _sliced_to_array(useState(value), 2);
    current = ref[0];
    setCurrent = ref[1];
    ref;
    use(ref);
}
"#;
    let output = common::render_rule(input, |_| UnSlicedToArray::new());
    assert!(output.contains("ref = _sliced_to_array("), "{output}");
}

#[test]
fn unwraps_tslib_namespace_read_require() {
    let input = r#"
var tslib_1 = require("tslib");
var _pair = tslib_1.__read(pair, 2);
var key = _pair[0];
var value = _pair[1];
"#;
    let expected = r#"
import tslib_1 from "tslib";
const [key, value] = pair;
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn unwraps_tslib_direct_read_require() {
    let input = r#"
var _pair = require("tslib").__read(pair, 2);
var key = _pair[0];
var value = _pair[1];
"#;
    let expected = r#"
const [key, value] = pair;
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn unwraps_cross_module_ts_read_helper_fact() {
    let mut facts = ModuleFactsMap::new();
    facts.insert(
        "helpers.js",
        ModuleFacts {
            ts_helper_exports: vec![TypeScriptHelperExportFact {
                exported: "__read".into(),
                local: Some("__read".into()),
                kind: TypeScriptHelperKind::Read,
            }],
            ..Default::default()
        },
    );

    let input = r#"
import { __read } from "./helpers.js";
var _a = __read(pair, 2);
var first = _a[0];
var second = _a[1];
use(first, second);
"#;
    let expected = r#"
import { __read } from "./helpers.js";
var [first, second] = pair;
use(first, second);
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new_with_facts(&facts)),
        expected,
    );
}

#[test]
fn unwraps_typescript_read_helper() {
    let input = r#"
var __read = (this && this.__read) || function (o, n) {
    var m = typeof Symbol === "function" && o[Symbol.iterator];
    if (!m) return o;
    var i = m.call(o), r, ar = [], e;
    try {
        while ((n === void 0 || n-- > 0) && !(r = i.next()).done) ar.push(r.value);
    }
    catch (error) { e = { error: error }; }
    finally {
        try {
            if (r && !r.done && (m = i["return"])) m.call(i);
        }
        finally {
            if (e) throw e.error;
        }
    }
    return ar;
};
var _a = __read(pair, 2);
var first = _a[0];
var second = _a[1];
use(first, second);
"#;
    let expected = r#"
const [first, second] = pair;
use(first, second);
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn unwraps_minified_typescript_read_iife() {
    let input = r#"
var __read, _a = (this && this.__read || function (o, n) {
    var m = typeof Symbol === "function" && o[Symbol.iterator];
    if (!m) return o;
    var i = m.call(o), r, ar = [], e;
    try {
        while ((n === void 0 || n-- > 0) && !(r = i.next()).done) ar.push(r.value);
    }
    catch (error) { e = { error: error }; }
    finally {
        try {
            if (r && !r.done && (m = i["return"])) m.call(i);
        }
        finally {
            if (e) throw e.error;
        }
    }
    return ar;
})(pair, 2), first = _a[0], second = _a[1];
use(first, second);
"#;
    let expected = r#"
const [first, second] = pair;
use(first, second);
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn skips_invalid_arg_counts() {
    let input = r#"
var _slicedToArray = require("@babel/runtime/helpers/slicedToArray");
_slicedToArray();
_slicedToArray(a);
_slicedToArray(a, 2, 3);
"#;
    let output = render(input);
    insta::assert_snapshot!(output);
}

#[test]
fn incomplete_group_retains_helper_declaration() {
    let input = r#"
var _slicedToArray = require("@babel/runtime/helpers/slicedToArray");
var _ref = _slicedToArray(a, 2);
var name = _ref[0];
"#;
    let output = render(input);
    insta::assert_snapshot!("removes_helper_declaration", output);
}

// ---------------------------------------------------------------------------
// Body-shape detection: inlined helper forms
// ---------------------------------------------------------------------------

#[test]
fn detects_inlined_babel6_sliced_to_array() {
    // Babel 6: references Symbol.iterator
    let input = r#"
function _slicedToArray(arr, i) {
    if (Array.isArray(arr)) {
        return arr;
    } else if (Symbol.iterator in Object(arr)) {
        var _arr = [];
        var _n = true;
        var _d = false;
        var _e = undefined;
        try {
            for (var _i = arr[Symbol.iterator](), _s; !(_n = (_s = _i.next()).done); _n = true) {
                _arr.push(_s.value);
                if (i && _arr.length === i) break;
            }
        } catch (err) { _d = true; _e = err; }
        finally { try { if (!_n && _i["return"]) _i["return"](); } finally { if (_d) throw _e; } }
        return _arr;
    } else {
        throw new TypeError("Invalid attempt to destructure non-iterable instance");
    }
}
var _ref = _slicedToArray(pair, 2);
var key = _ref[0];
var value = _ref[1];
"#;
    let output = render(input);
    insta::assert_snapshot!(output);
}

#[test]
fn detects_inlined_babel7_sliced_to_array() {
    // Babel 7+: logical-OR chain of sub-helper calls.
    // Module must also contain a sub-helper with Array.isArray for corroboration.
    let input = r#"
function _arrayWithHoles(arr) {
    if (Array.isArray(arr)) return arr;
}
function _slicedToArray(arr, i) {
    return _arrayWithHoles(arr) || _iterableToArrayLimit(arr, i) || _unsupportedIterableToArray(arr, i) || _nonIterableRest();
}
var _ref = _slicedToArray(pair, 2);
var key = _ref[0];
var value = _ref[1];
"#;
    let output = render(input);
    insta::assert_snapshot!(output);
}

#[test]
fn detects_minified_sliced_to_array() {
    let input = r#"
function c(e) {
    if (Array.isArray(e)) return e;
}
function r(e, t) {
    return c(e) || o(e, t) || s(e, t) || l();
}
var _ref = r(pair, 2);
var key = _ref[0];
"#;
    let output = render(input);
    insta::assert_snapshot!(output);
}

#[test]
fn folds_inline_sliced_helper_chain_with_temp_length() {
    let input = r#"
function read() {
    var e;
    var t;
    e = useState("counter");
    t = 2;
    var b = ((e) => {
        if (Array.isArray(e)) {
            return e;
        }
    })(e) || ((e, t) => {
        var r = e == null ? null : typeof Symbol !== "undefined" && e[Symbol.iterator] || e["@@iterator"];
        if (r != null) {
            var n;
            var o;
            var l;
            var a;
            var u = [];
            var i = true;
            var c = false;
            try {
                l = (r = r.call(e)).next;
                if (t === 0) {
                    if (Object(r) !== r) {
                        return;
                    }
                    i = false;
                } else {
                    for(; !(i = (n = l.call(r)).done) && (u.push(n.value), u.length !== t); i = true);
                }
            } catch (e) {
                c = true;
                o = e;
            } finally {
                try {
                    if (!i && r.return != null && (a = r.return(), Object(a) !== a)) {
                        return;
                    }
                } finally {
                    if (c) {
                        throw o;
                    }
                }
            }
            return u;
        }
    })(e, t) || ((e, t) => {
        if (e) {
            if (typeof e === "string") {
                return c(e, t);
            }
            var r = Object.prototype.toString.call(e).slice(8, -1);
            return r === "Map" || r === "Set" ? Array.from(e) : undefined;
        }
    })(e, t) || (() => {
        throw new TypeError("Invalid attempt to destructure non-iterable instance.");
    })();
    var p = b[0];
    var d = b[1];
    return use(p, d);
}
"#;
    let expected = r#"
function read() {
    var e;
    var t;
    e = useState("counter");
    t = 2;
    var [p, d] = e;
    return use(p, d);
}
"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnSlicedToArray"), expected);
}

#[test]
fn folds_repro_derived_inline_sliced_helper_chain_with_assigned_source() {
    let input = r#"
const pairRef = function(value) {
    if (Array.isArray(value)) {
        return value;
    }
}(pairTemp = readPair()) || function(value) {
    var iterator = value == null ? null : typeof Symbol !== "undefined" && value[Symbol.iterator] || value["@@iterator"];
    if (iterator != null) {
        return Array.from(value).slice(0, 2);
    }
}(pairTemp) || function(value) {
    if (value) {
        return Array.from(value);
    }
}(pairTemp) || function() {
    throw new TypeError("Invalid attempt to destructure non-iterable instance.");
}();
var first = pairRef[0];
var second = pairRef[1];
var pairTemp;
use(first, second);
"#;
    // The elements were `var`; `VarDeclToLetConst` narrows them later.
    let expected = r#"
var [first, second] = readPair();
var pairTemp;
use(first, second);
"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnSlicedToArray"), expected);
}

#[test]
fn keeps_inline_sliced_helper_chain_when_assigned_source_temp_escapes() {
    let input = r#"
const pairRef = function(value) {
    if (Array.isArray(value)) {
        return value;
    }
}(pairTemp = readPair()) || function(value) {
    var iterator = value == null ? null : typeof Symbol !== "undefined" && value[Symbol.iterator] || value["@@iterator"];
    if (iterator != null) {
        return Array.from(value).slice(0, 2);
    }
}(pairTemp) || function(value) {
    if (value) {
        return Array.from(value);
    }
}(pairTemp) || function() {
    throw new TypeError("Invalid attempt to destructure non-iterable instance.");
}();
var first = pairRef[0];
var second = pairRef[1];
use(first, second, pairTemp);
"#;
    let output = render_pipeline_until(input, "UnSlicedToArray");
    assert_eq_normalized(&output, input);
}

#[test]
fn detects_var_assigned_sliced_to_array() {
    let input = r#"
function _arrayWithHoles(arr) {
    if (Array.isArray(arr)) return arr;
}
var _slicedToArray = function(arr, i) {
    return _arrayWithHoles(arr) || _iterableToArrayLimit(arr, i) || _unsupportedIterableToArray(arr, i) || _nonIterableRest();
};
var _ref = _slicedToArray(pair, 2);
var key = _ref[0];
"#;
    let output = render(input);
    insta::assert_snapshot!(output);
}

#[test]
fn folds_swc_sliced_to_array_declaration_group() {
    let input = r#"
function _array_like_to_array(arr, len) {
    return arr;
}
function _array_with_holes(arr) {
    if (Array.isArray(arr)) return arr;
}
function _iterable_to_array_limit(arr, i) {
    return arr;
}
function _unsupported_iterable_to_array(o, minLen) {
    return _array_like_to_array(o, minLen);
}
function _non_iterable_rest() {
    throw new TypeError("Invalid attempt to destructure non-iterable instance.");
}
function _sliced_to_array(arr, i) {
    return _array_with_holes(arr) || _iterable_to_array_limit(arr, i) || _unsupported_iterable_to_array(arr, i) || _non_iterable_rest();
}
var _useState = _sliced_to_array(useState(value), 2), current = _useState[0], setCurrent = _useState[1];
use(current, setCurrent);
"#;
    let expected = r#"
const [current, setCurrent] = useState(value);
use(current, setCurrent);
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn folds_nested_sliced_to_array_statement_group() {
    let input = r#"
function _arrayWithHoles(arr) {
    if (Array.isArray(arr)) return arr;
}
function _slicedToArray(arr, i) {
    return _arrayWithHoles(arr) || _iterableToArrayLimit(arr, i) || _unsupportedIterableToArray(arr, i) || _nonIterableRest();
}
function read(pair) {
    var _ref = _slicedToArray(pair, 2);
    var key = _ref[0];
    var value = _ref[1];
    return use(key, value);
}
"#;
    let expected = r#"
function read(pair) {
    var [key, value] = pair;
    return use(key, value);
}
"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnSlicedToArray"), expected);
}

#[test]
fn recovers_array_destructured_default_parameter_from_nested_helper() {
    // UnSlicedToArray leaves the default element to UnDestructuring, which
    // drops the proven helper once the pattern covers both materialized
    // elements; UnParameters2 then folds the pattern into the parameter.
    let input = r#"
function _arrayWithHoles(arr) {
    if (Array.isArray(arr)) return arr;
}
function _slicedToArray(arr, i) {
    return _arrayWithHoles(arr) || _iterableToArrayLimit(arr, i) || _unsupportedIterableToArray(arr, i) || _nonIterableRest();
}
function first() {
    let _ref = arguments.length > 0 && arguments[0] !== undefined ? arguments[0] : [],
        _ref2 = _slicedToArray(_ref, 2),
        head = _ref2[0],
        _ref2$ = _ref2[1],
        second = _ref2$ === void 0 ? fallback : _ref2$;
    return use(head, second);
}
"#;
    let expected = r#"
function first([head, second = fallback] = []) {
    return use(head, second);
}
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn preserves_ref_when_sliced_to_array_temp_is_reused() {
    let input = r#"
function _arrayWithHoles(arr) {
    if (Array.isArray(arr)) return arr;
}
function _slicedToArray(arr, i) {
    return _arrayWithHoles(arr) || _iterableToArrayLimit(arr, i) || _unsupportedIterableToArray(arr, i) || _nonIterableRest();
}
var _ref = _slicedToArray(pair, 2), key = _ref[0], value = _ref[1];
use(key, value, _ref);
"#;
    let output = render(input);
    assert!(output.contains("_slicedToArray(pair, 2)"), "{output}");
    assert!(output.contains("use(key, value, _ref)"), "{output}");
}

#[test]
fn does_not_fold_plain_ref_index_reads_without_helper_call() {
    let input = r#"
var _ref = arr;
var key = _ref[0];
var value = _ref[1];
use(key, value);
"#;
    let expected = r#"
const _ref = arr;
const key = _ref[0];
const value = _ref[1];
use(key, value);
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn preserves_unreferenced_name_collision_dependency() {
    let input = r#"
var _slicedToArray = require("@babel/runtime/helpers/slicedToArray");
function _arrayWithHoles(arr) {
    return custom(arr);
}
var _ref = _slicedToArray(pair, 2);
var key = _ref[0];
var value = _ref[1];
use(key, value);
"#;
    let expected = r#"
function _arrayWithHoles(arr) {
    return custom(arr);
}
const [key, value] = pair;
use(key, value);
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn preserves_dependencies_when_sliced_to_array_helper_call_remains() {
    let input = r#"
function _arrayWithHoles(arr) {
    if (Array.isArray(arr)) return arr;
}
function _slicedToArray(arr, i) {
    return _arrayWithHoles(arr) || _iterableToArrayLimit(arr, i) || _unsupportedIterableToArray(arr, i) || _nonIterableRest();
}
_slicedToArray(pair);
"#;
    let output = render(input);

    assert!(
        output.contains("function _arrayWithHoles"),
        "retained slicedToArray helper must keep _arrayWithHoles dependency:\n{output}"
    );
    assert!(
        output.contains("function _slicedToArray"),
        "untransformed slicedToArray helper should remain:\n{output}"
    );
}

#[test]
fn no_false_positive_two_param_unrelated() {
    // A two-param function that doesn't match the helper shape
    let input = r#"
function slice(arr, count) {
    return arr.slice(0, count);
}
var x = slice(items, 3);
"#;
    let output = render(input);
    insta::assert_snapshot!(output);
}

#[test]
fn no_false_positive_symbol_iterator_utility() {
    // A 2-param function that references Symbol.iterator but isn't slicedToArray
    let input = r#"
function maybeIter(arr, count) {
    if (Symbol.iterator in Object(arr)) return take(arr, count);
    return arr.slice(0, count);
}
var x = maybeIter(items, 2);
"#;
    let output = render(input);
    insta::assert_snapshot!(output);
}

#[test]
fn no_false_positive_or_chain_two_params() {
    // A 2-param OR chain that isn't slicedToArray
    let input = r#"
function resolve(a, b) {
    return tryFirst(a) || trySecond(a, b) || tryThird(a, b) || giveUp();
}
var x = resolve(items, 2);
"#;
    let output = render(input);
    insta::assert_snapshot!(output);
}

#[test]
fn unwraps_maybe_array_like_sliced_to_array() {
    let input = r#"
function _maybeArrayLike(r, a, e) {
    if (a && !Array.isArray(a) && typeof a.length === "number") {
        return a;
    }
    return r(a, e);
}
function _slicedToArray(r, e) {
    return _arrayWithHoles(r) || _iterableToArrayLimit(r, e) || _nonIterableRest();
}
function _nonIterableRest() { throw new TypeError("Invalid attempt"); }
function _iterableToArrayLimit(r, l) { return [].slice.call(r, 0, l); }
function _arrayWithHoles(r) { if (Array.isArray(r)) return r; }
const _pair = pair;
const _pair2 = _maybeArrayLike(_slicedToArray, _pair, 2);
const a = _pair2[0];
const b = _pair2[1];
use(a, b);
"#;
    let output = render(input);
    assert!(
        output.contains("const [a, b] = "),
        "should recover tuple destructuring through _maybeArrayLike:\n{output}"
    );
    assert!(
        !output.contains("_pair2[0]"),
        "should not have indexed access:\n{output}"
    );
}

#[test]
fn preserves_local_maybe_array_like_parameter() {
    let input = r#"
function f(_maybeArrayLike, _slicedToArray, pair) {
    const _pair2 = _maybeArrayLike(_slicedToArray, pair, 2);
    const a = _pair2[0];
    const b = _pair2[1];
    use(a, b);
}
"#;
    assert_eq_normalized(&render(input), input);
}

#[test]
fn unwraps_parent_with_imported_sub_helpers_present() {
    // Sub-helper imports are pre-existing dead code (no references in the
    // consumer module). The parent _sliced_to_array import is removed because
    // UnSlicedToArray consumed it. The sub-helpers stay — DeadImports handles
    // them when DceMode is enabled.
    let input = r#"
import { _ as _sliced_to_array } from "@swc/helpers/_/_sliced_to_array";
import { _ as _array_with_holes } from "@swc/helpers/_/_array_with_holes";
import { _ as _iterable_to_array_limit } from "@swc/helpers/_/_iterable_to_array_limit";
import { _ as _non_iterable_rest } from "@swc/helpers/_/_non_iterable_rest";
var _ref = _sliced_to_array(iter(), 2);
var a = _ref[0], b = _ref[1];
use(a, b);
"#;
    let output = render(input);
    assert!(
        output.contains("const [a, b] = iter()"),
        "should destructure: {output}"
    );
    assert!(
        !output.contains("_sliced_to_array"),
        "consumed helper should be removed: {output}"
    );
    assert!(
        output.contains("@swc/helpers/_/_array_with_holes"),
        "pre-existing dead sub-helper imports should survive: {output}"
    );
}

#[test]
fn recovers_sliced_callback_prologue_as_parameter_pattern() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const out = entries.filter(function(entry) {
    const value = sliced(entry, 2)[1];
    return value != null;
});
"#;
    let expected = r#"
const out = entries.filter(([, value]) => value != null);
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn direct_strict_callback_preserves_simple_parameter() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const out = entries.filter(function(entry) {
    "use strict";
    const value = sliced(entry, 2)[1];
    return value != null;
});
"#;

    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        input,
    );
}

#[test]
fn callback_recovery_does_not_promote_later_strict_string_to_directive() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const out = entries.filter(function(entry) {
    const value = sliced(entry, 2)[1];
    "use strict";
    return value != null;
});
const out2 = entries.filter((entry) => {
    const value = sliced(entry, 2)[1];
    "use strict";
    return value != null;
});
"#;

    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        input,
    );
}

#[test]
fn recovers_direct_sliced_callback_comparison() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const out = entries.filter(function(entry) {
    return sliced(entry, 2)[1] != null;
});
"#;
    let expected = r#"
const out = entries.filter(([, entry]) => entry != null);
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn recovers_direct_callback_with_inlined_babel_dispatcher() {
    let input = r#"
function arrayWithHoles(value) {
    if (Array.isArray(value)) return value;
}
function sliced(value, limit) {
    return arrayWithHoles(value) || iterable(value, limit) || unsupported(value, limit) || fail();
}
const out = entries.filter(function(entry) {
    return sliced(entry, 2)[1] != null;
});
"#;
    let expected = r#"
const out = entries.filter(([, entry]) => entry != null);
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn recovers_direct_callback_after_unused_temp_declarations() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const out = entries.filter(function(entry) {
    let tuple, value;
    return sliced(entry, 2)[1] != null;
});
"#;
    let expected = r#"
const out = entries.filter(([, entry]) => {
    return entry != null;
});
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn recovers_multiple_sliced_sort_parameters() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
entries.sort(function(left, right) {
    const leftKey = sliced(left, 1)[0];
    const rightKey = sliced(right, 1)[0];
    return leftKey.localeCompare(rightKey);
});
"#;
    let expected = r#"
entries.sort(([leftKey], [rightKey]) => leftKey.localeCompare(rightKey));
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn preserves_callback_when_source_parameter_has_another_use() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const out = entries.map(function(entry) {
    const first = sliced(entry, 1)[0];
    return [first, entry.length];
});
"#;
    let output = render(input);
    assert!(output.contains("sliced(entry, 1)[0]"), "{output}");
    assert!(output.contains("entry.length"), "{output}");
}

#[test]
fn preserves_callback_when_recovered_binding_collides_with_parameter() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const out = entries.map(function(entry, value) {
    var value = sliced(entry, 1)[0];
    return value;
});
"#;
    let output = render(input);
    assert!(output.contains("sliced(entry, 1)[0]"), "{output}");
}

#[test]
fn preserves_lazy_callback_helper_access() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const out = entries.map(function(entry) {
    return enabled ? sliced(entry, 1)[0] : fallback;
});
"#;
    let output = render(input);
    assert!(output.contains("sliced(entry, 1)[0]"), "{output}");
}

#[test]
fn preserves_callback_with_arguments_or_direct_eval() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const first = entries.map(function(entry) {
    const value = sliced(entry, 1)[0];
    return [value, arguments.length];
});
const second = entries.map(function(entry) {
    const value = sliced(entry, 1)[0];
    eval(code);
    return value;
});
"#;
    let output = render(input);
    assert_eq!(output.matches("sliced(entry, 1)[0]").count(), 2, "{output}");
}

#[test]
fn preserves_generator_callback_parameter_timing() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const iterate = function* (entry) {
    const value = sliced(entry, 1)[0];
    yield value;
};
"#;
    let output = render(input);
    assert!(output.contains("sliced(entry, 1)[0]"), "{output}");
}

#[test]
fn minimal_preserves_sliced_callback_parameter_shape() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const out = entries.filter(function(entry) {
    const value = sliced(entry, 2)[1];
    return value != null;
});
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| {
            UnSlicedToArray::new_with_level(RewriteLevel::Minimal)
        }),
        input,
    );
}

#[test]
fn spread_sliced_helper_arguments_are_preserved() {
    let input = r#"
import sliced from "@babel/runtime/helpers/slicedToArray";
const tuple = sliced(...args);
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        input,
    );
}

#[test]
fn complete_indexed_return_recovers_a_destructuring_group() {
    let input = r#"
import { __read } from "tslib";
function read(items) {
    var pair = __read(items, 2);
    return pair[0] + pair[1];
}
"#;
    let output = common::render_rule(input, |_| UnSlicedToArray::new());
    assert_eq_normalized(
        &output,
        "function read(items) { var [_item, _item2] = items; return _item + _item2; }",
    );
    assert!(!render(input).contains("__read(items, 2)"));
}

#[test]
fn escaping_zero_length_result_keeps_its_binding() {
    let input = r#"
import { __read } from "tslib";
var result = __read(items, 0);
consume(result);
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        input,
    );
}

#[test]
fn incomplete_or_observable_indexed_returns_keep_materialization() {
    for body in [
        "return pair[0];",
        "return pair[1] + pair[0];",
        "return pair[0] + pair[0];",
        "return pair[0] + pair[2];",
        "return pair[0] + consume(pair[1]);",
        "return pair[0] || pair[1];",
        "return pair[0] + (() => pair[1])();",
        "return pair[0] + pair[1]++;",
        "consume(pair); return pair[0] + pair[1];",
        "return pair[0] + pair[1]; function later() { return pair; }",
        "eval('pair'); return pair[0] + pair[1];",
        "with (scope) { return pair[0] + pair[1]; }",
    ] {
        let input = format!(
            "import {{ __read }} from 'tslib'; function read(items) {{ var pair = __read(items, 2); {body} }}"
        );
        assert_eq_normalized(
            &common::render_rule(&input, |_| UnSlicedToArray::new()),
            &input,
        );
    }
}

#[test]
fn indexed_return_requires_stable_helper_identity() {
    for (header, callee) in [
        ("function custom(items, n) { return items; }", "custom"),
        ("var h = require('tslib').__read; h = custom;", "h"),
        (
            "var h = require('tslib').__read; function replace() { h = custom; }",
            "h",
        ),
        (
            "var ts = require('tslib'); ts.__read = custom;",
            "ts.__read",
        ),
        ("var ts = require('tslib'); consume(ts);", "ts.__read"),
        ("var ts = require('tslib'); var ts = custom;", "ts.__read"),
        ("var h = require('tslib').__read; var h = custom;", "h"),
    ] {
        let input = format!(
            "{header} function read(items) {{ var pair = {callee}(items, 2); return pair[0] + pair[1]; }}"
        );
        assert_eq_normalized(
            &common::render_rule(&input, |_| UnSlicedToArray::new()),
            &input,
        );
    }
}

#[test]
fn indexed_return_generated_names_do_not_capture_existing_names() {
    let input = "import { __read } from 'tslib'; function read(items, _item) { var pair = __read(items, 2); return pair[0] + pair[1]; } function other() { return _item2; }";
    let expected = "function read(items, _item) { var [_item3, _item4] = items; return _item3 + _item4; } function other() { return _item2; }";
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        expected,
    );
}

#[test]
fn minimal_indexed_return_retains_materialization() {
    let input = "import { __read } from 'tslib'; function read(items) { var pair = __read(items, 2); return pair[0] + pair[1]; }";
    assert_eq_normalized(
        &common::render_rule(input, |_| {
            UnSlicedToArray::new_with_level(RewriteLevel::Minimal)
        }),
        input,
    );
}

#[test]
fn indexed_return_requires_matching_limit_and_preserves_hoisted_vars() {
    let input = "import { __read } from 'tslib'; function read(items) { var pair = __read(items, 2); var unused; return pair[0] + pair[1]; }";
    let expected =
        "function read(items) { var [_item, _item2] = items; var unused; return _item + _item2; }";
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        expected,
    );
    for limit in ["3", "count", "2.5", "...counts"] {
        let input = input.replace("items, 2", &format!("items, {limit}"));
        assert_eq_normalized(
            &common::render_rule(&input, |_| UnSlicedToArray::new()),
            &input,
        );
    }
    let input = "import { __read } from 'tslib'; function read(items) { var pair = __read(items, 3); return pair[0] + (pair[1] * pair[2]); }";
    let expected = "function read(items) { var [_item, _item2, _item3] = items; return _item + _item2 * _item3; }";
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        expected,
    );
}

#[test]
fn indexed_return_tracks_shadowed_helpers_and_temporary_bindings() {
    let input = "import { __read } from 'tslib'; function read(items) { var pair = __read(items, 2); return pair[0] + pair[1]; } function other(__read, pair) { __read = custom; return pair[0]; }";
    let expected = "function read(items) { var [_item, _item2] = items; return _item + _item2; } function other(__read, pair) { __read = custom; return pair[0]; }";
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        expected,
    );
    let input = "import { __read } from 'tslib'; function read(items, __read) { var pair = __read(items, 2); return pair[0] + pair[1]; }";
    let output = common::render_rule(input, |_| UnSlicedToArray::new());
    assert!(output.contains("__read(items, 2)"), "{output}");
}

#[test]
fn indexed_return_retains_array_like_wrapper_and_its_helper_argument() {
    let input = r#"
function _maybeArrayLike(r, a, e) {
    if (a && !Array.isArray(a) && typeof a.length === "number") return a;
    return r(a, e);
}
var sliced = require("@babel/runtime/helpers/slicedToArray");
sliced = custom;
function read(items) {
    var pair = _maybeArrayLike(sliced, items, 2);
    return pair[0] + pair[1];
}
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| UnSlicedToArray::new()),
        input,
    );
}

#[test]
fn indexed_return_recovers_eager_suffix_leaves_after_all_elements() {
    for suffix in ["1", "other", "(other * 2)", "'tail'", "null", "true", "1n"] {
        let input = format!(
            "import {{ __read }} from 'tslib'; function read(items, other) {{ var pair = __read(items, 2); return pair[0] + pair[1] + {suffix}; }}"
        );
        let expected_suffix = suffix.trim_matches(['(', ')']);
        let expected = format!(
            "function read(items, other) {{ var [_item, _item2] = items; return _item + _item2 + {expected_suffix}; }}"
        );
        assert_eq_normalized(
            &common::render_rule(&input, |_| UnSlicedToArray::new()),
            &expected,
        );
    }
}

#[test]
fn indexed_return_keeps_suffix_effects_and_interleaved_leaves() {
    for expression in [
        "pair[0] + other + pair[1]",
        "pair[0] + 1 + pair[1]",
        "other + pair[0] + pair[1]",
        "pair[0] + pair[1] + read()",
        "pair[0] + pair[1] + obj.value",
        "pair[0] + pair[1] + (other || fallback)",
        "pair[0] + pair[1] + pair",
    ] {
        let input = format!(
            "import {{ __read }} from 'tslib'; function read(items, other) {{ var pair = __read(items, 2); return {expression}; }}"
        );
        assert_eq_normalized(
            &common::render_rule(&input, |_| UnSlicedToArray::new()),
            &input,
        );
    }
}

#[test]
fn minimal_keeps_a_generic_iterable_group() {
    // Babel's and swc's helpers take any iterable (a Set, a string); native
    // destructuring of one is standard recovery.
    for input in [
        r#"
import _slicedToArray from "@babel/runtime/helpers/slicedToArray";
function firstTwo(source) {
    var _source = _slicedToArray(source, 2);
    var a = _source[0];
    var b = _source[1];
    return [a, b];
}
"#,
        r#"
import { _ as _sliced_to_array } from "@swc/helpers/_/_sliced_to_array";
function firstTwo(source) {
    var _source = _sliced_to_array(source, 2);
    var a = _source[0];
    var b = _source[1];
    return [a, b];
}
"#,
    ] {
        assert_eq_normalized(
            &common::render_rule(input, |_| {
                UnSlicedToArray::new_with_level(RewriteLevel::Minimal)
            }),
            input,
        );
        let standard = common::render_rule(input, |_| {
            UnSlicedToArray::new_with_level(RewriteLevel::Standard)
        });
        assert!(standard.contains("[a, b] = source"), "{standard}");
    }
}

#[test]
fn minimal_recovers_an_array_literal_group() {
    let input = r#"
import _slicedToArray from "@babel/runtime/helpers/slicedToArray";
function pair(x, y) {
    var _ref = _slicedToArray([x, y], 2);
    var a = _ref[0];
    var b = _ref[1];
    return [b, a];
}
"#;
    let output = common::render_rule(input, |_| {
        UnSlicedToArray::new_with_level(RewriteLevel::Minimal)
    });
    assert!(
        output.contains("[a, b] = [") && !output.contains("_slicedToArray("),
        "{output}"
    );
}

#[test]
fn minimal_keeps_the_inlined_babel_helper_chain_for_a_generic_iterable() {
    let input = r#"
function firstTwo(source) {
    var _source = function(value) {
        if (Array.isArray(value)) {
            return value;
        }
    }(source) || function(value) {
        var iterator = value == null ? null : typeof Symbol !== "undefined" && value[Symbol.iterator] || value["@@iterator"];
        if (iterator != null) {
            return Array.from(value).slice(0, 2);
        }
    }(source) || function(value) {
        if (value) {
            return Array.from(value);
        }
    }(source) || function() {
        throw new TypeError("Invalid attempt to destructure non-iterable instance.");
    }();
    var a = _source[0];
    var b = _source[1];
    return [a, b];
}
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| {
            UnSlicedToArray::new_with_level(RewriteLevel::Minimal)
        }),
        input,
    );
    let standard = common::render_rule(input, |_| {
        UnSlicedToArray::new_with_level(RewriteLevel::Standard)
    });
    assert!(standard.contains("[a, b] = source"), "{standard}");
}

#[test]
fn minimal_keeps_a_typescript_read_group_over_a_generic_iterable() {
    // `__read` takes any iterable too.
    let input = r#"
import { __read } from "tslib";
function firstTwo(source) {
    var _a = __read(source, 2);
    var a = _a[0];
    var b = _a[1];
    return [a, b];
}
"#;
    assert_eq_normalized(
        &common::render_rule(input, |_| {
            UnSlicedToArray::new_with_level(RewriteLevel::Minimal)
        }),
        input,
    );
    let standard = common::render_rule(input, |_| {
        UnSlicedToArray::new_with_level(RewriteLevel::Standard)
    });
    assert!(standard.contains("[a, b] = source"), "{standard}");
}
