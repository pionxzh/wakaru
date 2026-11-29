mod common;

use common::{assert_eq_normalized, render_pipeline, render_rule, render_with_level};
use wakaru_core::{rules::VarDeclToLetConst, RewriteLevel};

fn apply_rule(input: &str) -> String {
    render_rule(input, VarDeclToLetConst::new)
}

fn apply_rule_with_level(input: &str, level: RewriteLevel) -> String {
    render_rule(input, |mark| VarDeclToLetConst::new_with_level(mark, level))
}

#[test]
fn var_never_reassigned_becomes_const() {
    let input = r#"
var x = 1;
"#;
    let expected = r#"
const x = 1;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_reassigned_becomes_let() {
    let input = r#"
var x = 1;
x = 2;
"#;
    let expected = r#"
let x = 1;
x = 2;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_updated_becomes_let() {
    let input = r#"
var i = 0;
i++;
"#;
    let expected = r#"
let i = 0;
i++;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_parenthesized_assignment_becomes_let() {
    let input = r#"
var value = 1;
(value) = 2;
"#;
    let expected = r#"
let value = 1;
value = 2;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_parenthesized_update_becomes_let() {
    let input = r#"
var value = 1;
(value)++;
"#;
    let expected = r#"
let value = 1;
value++;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_without_init_becomes_let() {
    let input = r#"
var x;
x = 10;
"#;
    let expected = r#"
let x;
x = 10;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_inside_function_scope() {
    let input = r#"
function foo() {
    var a = 1;
    var b = 2;
    b = 3;
    return a + b;
}
"#;
    let expected = r#"
function foo() {
    const a = 1;
    let b = 2;
    b = 3;
    return a + b;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_assigned_in_nested_closure_becomes_let() {
    let input = r#"
var counter = 0;
function inc() {
    counter++;
}
"#;
    let expected = r#"
let counter = 0;
function inc() {
    counter++;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_self_referenced_only_inside_arrow_initializer_becomes_const() {
    let input = r#"
var r = (e, t) => {
    if (r.dependsOnOwnProps) {
        return r.mapToProps(e, t);
    }
    return r.mapToProps(e);
};
r.dependsOnOwnProps = true;
"#;
    let expected = r#"
const r = (e, t) => {
    if (r.dependsOnOwnProps) {
        return r.mapToProps(e, t);
    }
    return r.mapToProps(e);
};
r.dependsOnOwnProps = true;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_referenced_by_nested_callback_in_initializer_stays_var() {
    let input = r#"
function eventChannel(subscribe) {
    var unsubscribe = subscribe(() => {
        if (unsubscribe) {
            unsubscribe();
        }
    });
    return unsubscribe;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_captured_by_earlier_closure_used_during_initializer_stays_var() {
    let input = r#"
function eventChannel(subscribe) {
    const close = () => {
        if (unsubscribe) {
            unsubscribe();
        }
    };
    var unsubscribe = subscribe(() => close());
    return unsubscribe;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_read_by_hoisted_function_called_before_initializer_stays_var() {
    let input = r#"
function readBeforeInit() {
    var value = read();
    var limit = 1;
    function read() { return limit; }
    return value;
}
"#;
    let expected = r#"
function readBeforeInit() {
    const value = read();
    var limit = 1;
    function read() { return limit; }
    return value;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_read_by_hoisted_function_called_before_later_decl_stays_var() {
    let input = r#"
function readBeforeInit() {
    read();
    var limit = 1;
    function read() { return limit; }
    return limit;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_read_by_parenthesized_hoisted_function_called_before_initializer_stays_var() {
    let input = r#"
function readBeforeInit() {
    var value = (read)();
    var limit = 1;
    function read() { return limit; }
    return value;
}
"#;
    let expected = r#"
function readBeforeInit() {
    const value = read();
    var limit = 1;
    function read() { return limit; }
    return value;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_read_by_hoisted_constructor_called_before_initializer_stays_var() {
    let input = r#"
function readBeforeInit() {
    var value = new Read();
    var limit = 1;
    function Read() { this.value = limit; }
    return value;
}
"#;
    let expected = r#"
function readBeforeInit() {
    const value = new Read();
    var limit = 1;
    function Read() { this.value = limit; }
    return value;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_read_by_parenthesized_hoisted_constructor_called_before_initializer_stays_var() {
    let input = r#"
function readBeforeInit() {
    var value = new (Read)();
    var limit = 1;
    function Read() { this.value = limit; }
    return value;
}
"#;
    let expected = r#"
function readBeforeInit() {
    const value = new Read();
    var limit = 1;
    function Read() { this.value = limit; }
    return value;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn earlier_hoisted_function_call_allows_already_initialized_var_to_be_const() {
    let input = r#"
function readAfterInit() {
    var limit = 1;
    var value = read();
    function read() { return limit; }
    return value;
}
"#;
    let expected = r#"
function readAfterInit() {
    const limit = 1;
    const value = read();
    function read() { return limit; }
    return value;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn earlier_function_initializer_reference_to_later_var_stays_var() {
    let input = r#"
var read = function() {
    return value;
};
var value = 1;
"#;
    let expected = r#"
const read = function() {
    return value;
};
var value = 1;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_same_name_different_scope_no_false_let() {
    // Outer `r` is never reassigned in its own scope.
    // Inner function has a shadowing `r` that IS reassigned.
    // Scope-aware tracking must not conflate the two: outer → const, inner → let.
    let input = r#"
var r = outerModule;
function factory() {
    var r = innerModule;
    r = otherModule;
    return r;
}
"#;
    let expected = r#"
const r = outerModule;
function factory() {
    let r = innerModule;
    r = otherModule;
    return r;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn duplicate_function_and_var_binding_stays_var() {
    let input = r#"
function _dead() {}
var _dead = sideEffect();
use(_dead);
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn duplicate_for_head_and_var_binding_stays_var() {
    let input = r#"
function f(xs) {
    var fns = [];
    for (var i = 0; i < xs.length; i++) {
        fns.push(function() {
            return i;
        });
    }
    var i = 10;
    return fns[0]();
}
"#;
    let expected = r#"
function f(xs) {
    const fns = [];
    for (var i = 0; i < xs.length; i++) {
        fns.push(function() {
            return i;
        });
    }
    var i = 10;
    return fns[0]();
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn for_head_var_referenced_after_loop_stays_var() {
    let input = r#"
function walk(node) {
    for (var parent = node.parent; parent !== null;) {
        node = parent;
        parent = parent.parent;
    }
    if (node.kind === "root") {
        parent = node.state;
        return parent;
    }
    return null;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn for_in_head_var_referenced_after_loop_stays_var() {
    let input = r#"
function lastKey(obj) {
    for (var key in obj) {
        visit(key);
    }
    return key;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn for_of_head_var_referenced_after_loop_stays_var() {
    let input = r#"
function lastValue(values) {
    for (var value of values) {
        visit(value);
    }
    return value;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_used_by_lexical_decl_before_for_head_stays_var() {
    let input = r#"
const re = new RegExp(`[${items.map((item) => item.name).join("")}]`);
for (var items = [{ name: "a" }], i = 0; i < items.length; i++) {
    use(items[i]);
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_used_by_lexical_decl_initializer_before_declaration_stays_var() {
    let input = r#"
const y = x + 1;
var x = 1;
"#;
    let expected = r#"
const y = x + 1;
var x = 1;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_named_let_stays_var() {
    let input = r#"
var let = 1;
var object = { let };
"#;
    let expected = r#"
var let = 1;
const object = { let };
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn module_var_observed_through_global_this_stays_var() {
    let input = r#"
var v = 1;
assert.sameValue(globalThis.v, 1);
"#;
    let expected = r#"
var v = 1;
assert.sameValue(globalThis.v, 1);
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn module_var_observed_through_top_level_this_stays_var() {
    let input = r#"
var v = 1;
delete this.v;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn module_var_observed_by_top_level_global_for_in_stays_var() {
    let input = r#"
var enumed;
for (var key in this) {
    if (key === "__declared__var") {
        enumed = true;
    }
}
var __declared__var;
"#;
    let expected = r#"
var enumed;
for (var key in this) {
    if (key === "__declared__var") {
        enumed = true;
    }
}
var __declared__var;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn module_var_observed_in_global_with_stays_var() {
    let input = r#"
var v = 1;
with (globalThis) {
    assert.sameValue(v, 1);
}
"#;
    let expected = r#"
var v = 1;
with (globalThis) {
    assert.sameValue(v, 1);
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_inside_with_body_stays_var() {
    let input = r#"
with (obj) {
    var value = "set";
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn module_var_referenced_from_with_body_stays_var() {
    let input = r#"
var b;
with (obj) {
    b = true;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn exported_module_var_stays_var_in_minimal() {
    let input = r#"
import { x as y } from './self.js';
assert.sameValue(y, undefined);
export var x = 23;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(
        &output,
        r#"
import { x as y } from './self.js';
assert.sameValue(y, undefined);
export const x = 23;
"#,
    );

    let output = apply_rule_with_level(input, RewriteLevel::Minimal);
    assert_eq_normalized(&output, input);
}

#[test]
fn module_var_exported_by_named_export_stays_var_in_minimal() {
    let input = r#"
import { x as y } from './self.js';
assert.sameValue(y, undefined);
var x = 23;
export { x };
"#;
    let output = apply_rule(input);
    assert_eq_normalized(
        &output,
        r#"
import { x as y } from './self.js';
assert.sameValue(y, undefined);
const x = 23;
export { x };
"#,
    );

    let output = apply_rule_with_level(input, RewriteLevel::Minimal);
    assert_eq_normalized(&output, input);
}

#[test]
fn for_of_var_named_let_stays_var() {
    let input = r#"
var iterCount = 0;
for (var let of [23]) {
    iterCount += let;
}
"#;
    let expected = r#"
let iterCount = 0;
for (var let of [23]) {
    iterCount += let;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

// --- multi-variable declarations ---

#[test]
fn multi_var_none_reassigned_each_becomes_const() {
    // UnVariableMerging runs before VarDeclToLetConst and splits multi-var declarations.
    // Each individual declarator is then analyzed and upgraded independently.
    let input = r#"
var x = 1, y = 2;
"#;
    let expected = r#"
const x = 1;
const y = 2;
"#;
    let output = render_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn multi_var_all_reassigned_each_becomes_let() {
    // After UnVariableMerging splits the declaration, each var is converted to let
    // because both are reassigned
    let input = r#"
var x = 1, y = 2;
x = 3;
y = 4;
"#;
    let expected = r#"
let x = 1;
let y = 2;
x = 3;
y = 4;
"#;
    let output = render_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn multi_var_mixed_splits_into_separate_decls() {
    // When declarators need different keywords, split into separate declarations
    let input = r#"
var x = 1, y = 2;
y = 4;
"#;
    let expected = r#"
const x = 1;
let y = 2;
y = 4;
"#;
    let output = render_pipeline(input);
    assert_eq_normalized(&output, expected);
}

// --- for-loop heads ---

#[test]
fn for_loop_var_becomes_let() {
    // Loop counter is reassigned on every iteration — must be `let`
    let input = r#"
for (var i = 0; i < 10; i++) { foo(i); }
"#;
    let expected = r#"
for (let i = 0; i < 10; i++) { foo(i); }
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn for_in_var_becomes_const() {
    // The iteration variable in `for...in` is assigned once per iteration and
    // never reassigned inside the body — use `const`
    let input = r#"
for (var key in obj) { foo(key); }
"#;
    let expected = r#"
for (const key in obj) { foo(key); }
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn for_of_assignment_destructuring_marks_existing_binding_assigned() {
    // `for ([x] of values)` assigns to the existing `x` binding. Keeping the
    // initializer as `const x = null` would throw on the first iteration.
    let input = r#"
var x = null;
for ([x] of values) {
    use(x);
}
"#;
    let expected = r#"
let x = null;
for ([x] of values) {
    use(x);
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn for_of_parenthesized_target_marks_existing_binding_assigned() {
    let input = r#"
var value = null;
for ((value) of values) {
    use(value);
}
"#;
    let expected = r#"
let value = null;
for (value of values) {
    use(value);
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn for_of_assignment_destructuring_default_marks_side_effect_assignment() {
    let input = r#"
var flag = false;
var x;
for ([x = flag = true] of values) {
    use(flag, x);
}
"#;
    let expected = r#"
let flag = false;
let x;
for ([x = flag = true] of values) {
    use(flag, x);
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn for_of_var_destructuring_default_marks_side_effect_assignment() {
    let input = r#"
var initCount = 0;
for (var [x = initCount += 1] of values) {
    use(x);
}
"#;
    let expected = r#"
let initCount = 0;
for (const [x = initCount += 1] of values) {
    use(x);
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn for_of_var_destructuring_with_duplicate_binding_stays_var() {
    // `var [x, x]` is valid legacy syntax; `const [x, x]` is a SyntaxError.
    let input = r#"
for (var [x, x] of values) {
    use(x);
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

// --- block-scope escape analysis ---

#[test]
fn var_inside_block_referenced_outside_stays_var() {
    // `var` is function-scoped; if it's referenced outside the block it was
    // declared in, converting to `let`/`const` would change semantics
    let input = r#"
if (true) {
    var a = 1;
}
foo(a);
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_inside_block_not_used_outside_becomes_const() {
    // When the `var` never escapes its block, it can safely become block-scoped
    let input = r#"
if (true) {
    var a = 1;
    foo(a);
}
"#;
    let expected = r#"
if (true) {
    const a = 1;
    foo(a);
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_inside_try_block_referenced_outside_stays_var() {
    // Babel helpers commonly probe inside try/catch and read the var after the
    // try statement. Converting the try-local `var` to `const` would make the
    // trailing read see a different binding.
    let input = r#"
function isNativeReflectConstruct() {
    try {
        var t = Boolean.prototype.valueOf.call(Reflect.construct(Boolean, [], function() {}));
    } catch (t) {}
    return !!t;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_inside_try_block_referenced_by_later_closure_stays_var() {
    // Babel's _isNativeReflectConstruct helper memoizes a closure after a
    // try/catch probe. The closure still closes over the function-scoped `var`.
    let input = r#"
function isNativeReflectConstruct() {
    try {
        var t = Boolean.prototype.valueOf.call(Reflect.construct(Boolean, [], function() {}));
    } catch (t) {}
    return function isNativeReflectConstruct() {
        return !!t;
    }();
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

// --- use-before-declaration (var hoisting) ---

#[test]
fn var_used_before_declaration_stays_var() {
    // `var` hoists, so referencing before the declaration is valid.
    // Converting to let/const would create a TDZ violation.
    let input = r#"
foo(x);
var x = 1;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn export_default_before_var_declaration_stays_var() {
    // export default references `o` before its declaration — `o` must stay var.
    // `r` is declared before its use (in `var o = r`), so it converts to const.
    let input = r#"
export default o;
var r = { a: 1 };
var o = r;
"#;
    let expected = r#"
export default o;
const r = { a: 1 };
var o = r;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn export_named_function_body_before_var_declaration_stays_var() {
    let input = r#"
export function H(B) {
    const cache = B.cache || ti;
    const serializer = B.serializer || tn;
    return { cache, serializer };
}
var tn = function() {
    return JSON.stringify(arguments);
};
var ti = {
    create() { return {}; }
};
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn export_class_before_var_declaration_stays_var() {
    let input = r#"
export class Foo {
    constructor() {
        this.bar = bar;
    }
}
var bar = 42;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn export_var_before_other_var_stays_var() {
    let input = r#"
export var x = y + 1;
var y = 10;
"#;
    let expected = r#"
export const x = y + 1;
var y = 10;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn export_default_function_body_before_var_declaration_stays_var() {
    // Keep the later var hoisted when an earlier default-exported function
    // closes over it.
    let input = r#"
export default function(value) {
  return read(value);
}
var read = (value) => value;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn export_default_function_member_ref_before_var_declaration_stays_var() {
    let input = r#"
import dep from "dep";
export default function(value) {
  return read.default(value);
}
var read = dep;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn pipeline_export_default_function_callback_before_var_declaration_stays_var() {
    let input = r#"
import dep from "dep";
export default function(target, values) {
  return values.map((value) => read.default(target, value)).filter(Boolean);
}
let alias;
alias = dep;
var read = alias;
"#;
    let expected = r#"
import dep from "dep";
export default function(target, values) {
  return values.map((value) => read.default(target, value)).filter(Boolean);
}
let alias;
alias = dep;
var read = alias;
"#;
    let output = render_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn pipeline_cjs_default_interop_recovers_import_before_callback_use() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", {
    value: true
});
exports.default = function(target, values) {
    return values.map((value) => read.default(target, value)).filter(Boolean);
};
var dep, read = (dep = require("./dep.js")) && dep.__esModule ? dep : {
    default: dep
};
    module.exports = exports.default;
"#;
    let expected = r#"
import read from "./dep.js";
export default function(target, values) {
    return values.map((value) => read(target, value)).filter(Boolean);
};
"#;
    let output = render_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn export_default_function_nested_callback_before_var_declaration_stays_var() {
    let input = r#"
import dep from "dep";
export default function(values) {
  return values.map((value) => read.default(value));
}
var read = dep;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn function_decl_nested_callback_before_var_declaration_stays_var() {
    let input = r#"
function exported(values) {
  return values.map((value) => read.default(value));
}
var read = dep;
export { exported as default };
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_after_return_in_function_stays_var() {
    // Unreachable var still hoists; references before it rely on hoisting.
    let input = r#"
function foo(t) {
    r = t;
    return r;
    var r;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn for_head_var_referenced_by_prior_function_stays_var() {
    let input = r#"
function read() {
    return arr[i];
}
for (var i = 0, arr = [1]; i < arr.length; i++) {
    read();
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn for_head_var_referenced_by_prior_function_expression_stays_var() {
    let input = r#"
var read = function() {
    return arr[i];
};
for (var i = 0, arr = [1]; i < arr.length; i++) {
    read();
}
"#;
    let expected = r#"
const read = function() {
    return arr[i];
};
for (var i = 0, arr = [1]; i < arr.length; i++) {
    read();
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn for_head_var_referenced_by_prior_arrow_expression_stays_var() {
    let input = r#"
var read = () => arr[i];
for (var i = 0, arr = [1]; i < arr.length; i++) {
    read();
}
"#;
    let expected = r#"
const read = () => arr[i];
for (var i = 0, arr = [1]; i < arr.length; i++) {
    read();
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn module_for_head_var_referenced_by_prior_function_expression_stays_var() {
    let input = r#"
import * as ns from "./define-own-property.js";
export var local1;
var local2;
export { local2 as renamed };
var read = function() {
    return arr[i];
};
for (var i = 0, arr = [1]; i < arr.length; i++) {
    read();
}
"#;
    let expected = r#"
import * as ns from "./define-own-property.js";
export let local1;
let local2;
export { local2 as renamed };
const read = function() {
    return arr[i];
};
for (var i = 0, arr = [1]; i < arr.length; i++) {
    read();
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);

    let minimal_expected = r#"
import * as ns from "./define-own-property.js";
export var local1;
var local2;
export { local2 as renamed };
const read = function() {
    return arr[i];
};
for (var i = 0, arr = [1]; i < arr.length; i++) {
    read();
}
"#;
    let minimal_output = apply_rule_with_level(input, RewriteLevel::Minimal);
    assert_eq_normalized(&minimal_output, minimal_expected);
}

#[test]
fn var_self_reference_in_initializer_stays_var() {
    // TypeScript enum IIFE pattern: `var Foo = ((q) => { ... })(Foo || {})`
    // The self-reference `Foo || {}` relies on var hoisting (Foo is undefined).
    let input = r#"
var Sjq = ((q) => {
    q.A = "a";
    return q;
})(Sjq || {});
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn for_loop_head_self_reference_stays_var() {
    // `var i = i || 0` relies on hoisting (i is undefined), converting to
    // `let i = i || 0` would throw in TDZ.
    let input = r#"
for (var i = i || 0; i < 1; i++) {}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn destructuring_default_self_reference_stays_var() {
    // `var { a = a } = {}` — the default `a` references the hoisted binding.
    let input = r#"
var { a = a } = {};
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn destructuring_default_forward_reference_keeps_referenced_var() {
    // `b` in the default references a later var — `b` must stay var (hoisted).
    // `a` can safely convert since `b` remains hoisted.
    let input = r#"
var { a = b } = {};
var b = 1;
"#;
    let expected = r#"
const { a = b } = {};
var b = 1;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn nested_for_head_self_reference_stays_var() {
    // For-head self-references must be caught even when nested inside
    // another compound statement (if/block/etc).
    let input = r#"
if (cond) {
    for (var i = i || 0; i < 1; i++) {}
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn ref_in_earlier_block_to_later_var_stays_var() {
    // Reference inside a block to a later function-scoped var.
    let input = r#"
{
    foo(x);
}
var x = 1;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn ref_in_if_body_to_later_var_stays_var() {
    let input = r#"
if (cond) foo(x);
var x = 1;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_declared_before_use_converts_normally() {
    // When the declaration comes first, conversion is safe.
    let input = r#"
var x = 1;
foo(x);
"#;
    let expected = r#"
const x = 1;
foo(x);
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn known_bug_var_inside_block_used_in_sibling_block_stays_var() {
    let input = r#"
function foo(x, y) {
    if (x) {
        var a = 1;
    }
    if (y) {
        use(a);
    }
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_used_in_for_body_before_declaration_stays_var() {
    // nv8 is used in the loop body but declared after the loop.
    // Converting to let would cause a TDZ violation.
    let input = r#"
for(var vC = 0; vC < items.length; ++vC){
    nv8 = items[vC];
    use(nv8);
}
var nv8;
"#;
    let expected = r#"
for(let vC = 0; vC < items.length; ++vC){
    nv8 = items[vC];
    use(nv8);
}
var nv8;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_used_in_for_in_body_before_declaration_stays_var() {
    let input = r#"
for(var key in obj){
    tmp = { value: obj[key] };
    use(tmp);
}
var tmp;
"#;
    let expected = r#"
for(const key in obj){
    tmp = { value: obj[key] };
    use(tmp);
}
var tmp;
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn cross_declarator_for_head_reference_stays_var() {
    // `var i = j, j = 1` — i's init references j which is declared later
    // in the same for-head.  With var, j is hoisted (reads undefined).
    // With let, j is in TDZ → ReferenceError.
    let input = "for (var i = j, j = 1; i < 1; i++) {}";
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_used_before_decl_inside_same_block_stays_var() {
    // Compound statements currently predeclare all inner vars before scanning
    // the statement body. A same-block read before the declaration still relies
    // on var hoisting and must not become `const`.
    let input = r#"
function f(cond) {
    if (cond) {
        use(x);
        var x = 1;
    }
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_used_before_decl_inside_plain_block_stays_var() {
    let input = r#"
function f() {
    {
        use(x);
        var x = 1;
    }
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_inside_switch_case_referenced_after_switch_stays_var() {
    // `switch` case lists are not BlockStmt nodes, but a `var` declared in a
    // case still hoists to the enclosing function/module scope.
    let input = r#"
function f(tag) {
    switch (tag) {
        case 1:
            var value = compute();
            break;
    }
    return value;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_inside_switch_case_referenced_by_other_case_stays_var() {
    let input = r#"
function recover(kind, state) {
    switch (kind) {
        case 1:
            var status = state.status;
            handle(status);
            break;
        default:
            status = state.fallback;
            handle(status);
    }
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_inside_switch_case_used_only_in_same_case_can_be_const() {
    let input = r#"
function recover(kind, state) {
    switch (kind) {
        case 1:
            var status = state.status;
            handle(status);
            break;
    }
}
"#;
    let expected = r#"
function recover(kind, state) {
    switch (kind) {
        case 1:
            const status = state.status;
            handle(status);
            break;
    }
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_for_counter_captured_by_closure_stays_var() {
    // `var` loop counters are one shared function-scoped binding. Converting
    // this to `let` creates a fresh binding per iteration and changes closures.
    let input = r#"
function f(xs) {
    var fns = [];
    for (var i = 0; i < xs.length; i++) {
        fns.push(function() {
            return i;
        });
    }
    return fns[0]();
}
"#;
    let expected = r#"
function f(xs) {
    const fns = [];
    for (var i = 0; i < xs.length; i++) {
        fns.push(function() {
            return i;
        });
    }
    return fns[0]();
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_inside_loop_body_captured_by_closure_stays_var() {
    // Moving a loop-body `var` to block scope gives each iteration its own
    // binding, while original `var` closures all observe the same binding.
    let input = r#"
function f(xs) {
    var fns = [];
    for (var i = 0; i < xs.length; i++) {
        var value = xs[i];
        fns.push(function() {
            return value;
        });
    }
    return fns[0]();
}
"#;
    let expected = r#"
function f(xs) {
    const fns = [];
    for (let i = 0; i < xs.length; i++) {
        var value = xs[i];
        fns.push(function() {
            return value;
        });
    }
    return fns[0]();
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn for_of_var_captured_by_closure_stays_var() {
    let input = r#"
function f(xs) {
    var fns = [];
    for (var value of xs) {
        fns.push(function() {
            return value;
        });
    }
    return fns[0]();
}
"#;
    let expected = r#"
function f(xs) {
    const fns = [];
    for (var value of xs) {
        fns.push(function() {
            return value;
        });
    }
    return fns[0]();
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn for_in_var_captured_by_closure_stays_var() {
    let input = r#"
function f(obj) {
    var fns = [];
    for (var key in obj) {
        fns.push(function() {
            return key;
        });
    }
    return fns[0]();
}
"#;
    let expected = r#"
function f(obj) {
    const fns = [];
    for (var key in obj) {
        fns.push(function() {
            return key;
        });
    }
    return fns[0]();
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_duplicate_with_function_param_stays_var() {
    // `var x` and parameter `x` are the same function binding in sloppy-mode
    // inputs. Converting the var to a lexical declaration creates a duplicate
    // binding and changes parse/runtime semantics.
    let input = r#"
function f(x) {
    var x = 1;
    return x;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_duplicate_with_catch_param_stays_var() {
    // Catch parameters are block-scoped bindings. A `var` with the same name in
    // the catch body is still allowed in legacy inputs, but `let`/`const` would
    // create a duplicate lexical binding.
    let input = r#"
function f() {
    try {
        throw 1;
    } catch (error) {
        var error = 2;
        return error;
    }
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn direct_eval_keeps_scope_vars_as_var() {
    // A direct eval can read or write bindings that are invisible to static
    // assignment collection, so upgrading to `const` is not conservative.
    let input = r#"
function f() {
    var x = 1;
    eval("x = 2");
    return x;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn parenthesized_direct_eval_keeps_scope_vars_as_var() {
    let input = r#"
function f() {
    var x = 1;
    (eval)("x = 2");
    return x;
}
"#;
    let expected = r#"
function f() {
    var x = 1;
    eval("x = 2");
    return x;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn direct_eval_with_spread_keeps_scope_vars_as_var() {
    let input = r#"
function f(iter) {
    var x = 1;
    eval(...iter, "x = 2");
    return x;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn dynamic_direct_eval_keeps_scope_vars_as_var() {
    let input = r#"
function f(source) {
    var x = 1;
    eval(source);
    return x;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn nested_direct_eval_argument_keeps_scope_vars_as_var() {
    let input = r#"
function f(source) {
    var x = 1;
    eval("0", eval(source));
    return x;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn dynamic_parenthesized_direct_eval_keeps_scope_vars_as_var() {
    let input = r#"
function f(source) {
    var x = 1;
    (eval)(source);
    return x;
}
"#;
    let expected = r#"
function f(source) {
    var x = 1;
    eval(source);
    return x;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn top_level_indirect_eval_keeps_referenced_var() {
    let input = r#"
var count = 0;
(0, eval)("count += 1");
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn function_indirect_eval_does_not_block_local_var() {
    let input = r#"
function f() {
    var count = 0;
    (0, eval)("count += 1");
    return count;
}
"#;
    let expected = r#"
function f() {
    const count = 0;
    (0, eval)("count += 1");
    return count;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn top_level_object_wrapped_eval_keeps_referenced_var() {
    let input = r#"
var count = 0;
Object(eval)("count += 1");
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn direct_eval_hidden_require_does_not_block_unrelated_var() {
    let input = r#"
function f(moduleName) {
    var mod = moduleName === "fs" ? require("fs") : eval("quire".replace(/^/, "re"))(moduleName);
    return mod;
}
"#;
    let expected = r#"
function f(moduleName) {
    const mod = moduleName === "fs" ? require("fs") : eval("quire".replace(/^/, "re"))(moduleName);
    return mod;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn direct_eval_hidden_require_keeps_referenced_var() {
    let input = r#"
function f() {
    var require = getRequire();
    eval("quire".replace(/^/, "re"));
    return require;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

// Capture/reference analysis must not depend on call syntax.
#[test]
fn early_function_value_uses_preserve_captured_vars() {
    for invocation in [
        "write.call(null)",
        "write.apply(null, [])",
        "write[method](null)",
        "Reflect.apply(write, null, [])",
        "consume(write)",
        "const alias = write",
    ] {
        let input = format!("{invocation}; var value; function write() {{ value = 1; }}");
        assert_eq_normalized(&apply_rule(&input), &input);
    }
}

#[test]
fn transitive_function_value_uses_preserve_captured_vars() {
    let input =
        "start(); var value; function start() { consume(write); } function write() { value = 1; }";
    assert_eq_normalized(&apply_rule(input), input);
}

#[test]
fn recursive_function_value_uses_preserve_captured_vars() {
    let input = "start(); var value; function start() { write(); } function write() { if (again) start(); value = 1; }";
    assert_eq_normalized(&apply_rule(input), input);
}

#[test]
fn initialized_capture_still_modernizes_with_indirect_use() {
    let input = "var value = 1; consume(read); function read() { return value; }";
    let expected = "const value = 1; consume(read); function read() { return value; }";
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn same_spelling_different_binding_does_not_block_capture() {
    let input = "(function(read) { consume(read); })(other); var value = 1; function read() { return value; } consume(read);";
    let expected = "(function(read) { consume(read); })(other); const value = 1; function read() { return value; } consume(read);";
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn deferred_parameter_default_preserves_capture_before_initialization() {
    let input = "read(); var value; function read(arg = value) { return arg; }";
    assert_eq_normalized(&apply_rule(input), input);
}

#[test]
fn nested_deferred_capture_in_initializer_stays_var() {
    let input = "var value = consume(() => () => () => value);";
    assert_eq_normalized(&apply_rule(input), input);
}

#[test]
fn same_block_initialized_capture_still_modernizes() {
    let input = "if (condition) { var value = 1; consume(() => value); }";
    let expected = "if (condition) { const value = 1; consume(() => value); }";
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn indirect_early_write_preserves_hoisting_at_every_level() {
    let input = "hoge.call(this, []); var zzz, xxx; function hoge() { xxx = 'ok'; zzz = 'x'; }";
    for level in [
        RewriteLevel::Minimal,
        RewriteLevel::Standard,
        RewriteLevel::Aggressive,
    ] {
        assert_eq_normalized(&apply_rule_with_level(input, level), input);
    }
}

#[test]
fn block_function_reference_before_capture_declaration_stays_var() {
    let input =
        "if (condition) { consume(read); var value = 1; function read() { return value; } }";
    assert_eq_normalized(&apply_rule(input), input);
}

#[test]
fn block_function_reference_after_capture_declaration_modernizes() {
    let input =
        "if (condition) { var value = 1; consume(read); function read() { return value; } }";
    let expected =
        "if (condition) { const value = 1; consume(read); function read() { return value; } }";
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn capture_initialization_does_not_flow_across_branches() {
    let input = "if (condition) { var value = 1; } else { consume(() => value); }";
    assert_eq_normalized(&apply_rule(input), input);
}

#[test]
fn capture_in_later_declarator_can_use_completed_declaration() {
    let input = "var value = 1, read = () => value; consume(read);";
    let expected = "const value = 1, read = () => value; consume(read);";
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn function_reference_in_pattern_default_preserves_capture() {
    let input =
        "var { result = read.call(null) } = source; var value; function read() { return value; }";
    let expected =
        "const { result = read.call(null) } = source; var value; function read() { return value; }";
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn deeply_nested_callback_and_computed_key_preserve_capture() {
    for expression in [
        "consume(() => () => () => value)",
        "consume({ [read()]: 1 })",
        "consume(class { method() { return () => value; } })",
    ] {
        let input = format!("{expression}; var value; function read() {{ return value; }}");
        assert_eq_normalized(&apply_rule(&input), &input);
    }
}

#[test]
fn safe_self_reference_through_nested_closure_still_modernizes() {
    let input = "var read = () => () => read; consume(read);";
    let expected = "const read = () => () => read; consume(read);";
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn reference_graph_handles_dense_cycles_and_many_exposures() {
    let mut input = String::new();
    for _ in 0..32 {
        input.push_str("consume(f0); ");
    }
    input.push_str("var value; ");
    for i in 0..32 {
        input.push_str(&format!("function f{i}() {{ "));
        for j in 0..32 {
            input.push_str(&format!("consume(f{j}); "));
        }
        if i == 31 {
            input.push_str("value = 1; ");
        }
        input.push_str("} ");
    }
    assert_eq_normalized(&apply_rule(&input), &input);
}

#[test]
fn deeply_nested_capture_reaches_outer_binding() {
    let mut expression = String::from("value");
    for _ in 0..64 {
        expression = format!("() => {expression}");
    }
    let input = format!("consume({expression}); var value;");
    assert_eq_normalized(&apply_rule(&input), &input);
}

#[test]
fn export_specifiers_do_not_execute_local_functions() {
    for export in [
        "export { read };",
        "export { read as default };",
        "export { read as renamed };",
    ] {
        let input = format!("{export} var value = 42; function read() {{ return value; }}");
        for level in [
            RewriteLevel::Minimal,
            RewriteLevel::Standard,
            RewriteLevel::Aggressive,
        ] {
            assert_eq_normalized(
                &apply_rule_with_level(&input, level),
                &input.replace("var value", "const value"),
            );
        }
    }
}

#[test]
fn export_specifier_does_not_hide_an_early_local_call() {
    let input =
        "export { read }; read.call(null); var value = 42; function read() { return value; }";
    assert_eq_normalized(&apply_rule(input), input);
}

#[test]
fn default_export_identifier_does_not_execute_function_body() {
    for expression in ["read", "(read)", "((read))"] {
        let input = format!(
            "export default {expression}; var value = 42; function read() {{ return value; }}"
        );
        for level in [
            RewriteLevel::Minimal,
            RewriteLevel::Standard,
            RewriteLevel::Aggressive,
        ] {
            assert_eq_normalized(
                &apply_rule_with_level(&input, level),
                "export default read; const value = 42; function read() { return value; }",
            );
        }
    }
}

#[test]
fn default_export_identifier_does_not_execute_simple_class_body() {
    for input in [
        "class Reader { read() { return value; } } export default Reader; var value = 42;",
        // Reading the class before initialization still throws; only captures defer.
        "export default (Reader); var value = 42; class Reader { read() { return value; } }",
    ] {
        for level in [
            RewriteLevel::Minimal,
            RewriteLevel::Standard,
            RewriteLevel::Aggressive,
        ] {
            assert_eq_normalized(
                &apply_rule_with_level(input, level),
                &input
                    .replace("var value", "const value")
                    .replace("(Reader)", "Reader"),
            );
        }
    }
}

#[test]
fn complex_default_exports_still_expose_function_captures() {
    for expression in [
        "read()",
        "read.call(null)",
        "{ read }",
        "[read]",
        "(() => read)",
        "(0, read)",
    ] {
        let input = format!(
            "export default {expression}; var value = 42; function read() {{ return value; }}"
        );
        assert_eq_normalized(&apply_rule(&input), &input);
    }
}

#[test]
fn default_export_identifier_does_not_hide_local_execution() {
    let input =
        "export default read; read.call(null); var value = 42; function read() { return value; }";
    assert_eq_normalized(&apply_rule(input), input);
    let eager_class = "class Reader { static read() { return value; } static { this.read(); } } export default Reader; var value = 42;";
    assert_eq_normalized(&apply_rule(eager_class), eager_class);
}

#[test]
fn default_export_still_reads_variable_binding_before_declaration() {
    let input = "export default (value); var value = 42;";
    assert_eq_normalized(&apply_rule(input), "export default value; var value = 42;");
}

#[test]
fn pipeline_cjs_default_function_export_keeps_initialized_capture_lexical() {
    let input = "exports.default = run; var LIMIT = 10; function run() { return LIMIT; }";
    let expected = "export default run; const LIMIT = 10; function run() { return LIMIT; }";
    assert_eq_normalized(&render_pipeline(input), expected);
}

#[test]
fn property_stores_and_getters_preserve_early_capture() {
    for exposure in [
        "const api = {}; api.read = read; console.log(api.read());",
        "const api = { set read(fn) { fn(); } }; api.read = read;",
        "const api = {}; Object.defineProperty(api, 'read', { get: () => read }); api.read();",
        // Accepted residual: a local exports alias is not proof of deferred use.
        "const exportsAlias = {}; exportsAlias.read = read;",
    ] {
        let input = format!("{exposure} var value = 42; function read() {{ return value; }}");
        for level in [
            RewriteLevel::Minimal,
            RewriteLevel::Standard,
            RewriteLevel::Aggressive,
        ] {
            assert_eq_normalized(&apply_rule_with_level(&input, level), &input);
        }
    }
}

#[test]
fn simple_class_captures_wait_for_a_value_reference() {
    for body in [
        "read() { return value; }",
        "constructor(arg = value) { this.arg = arg; }",
        "get read() { return value; }",
        "static read() { return value; }",
        "field = value;",
        "#field = value; read() { return this.#field; }",
        "#read() { return value; } read() { return this.#read(); }",
        "read() { return () => ({ [value]: value }); }",
    ] {
        let input = format!("class Reader {{ {body} }} var value = 42; consume(Reader);");
        assert_eq_normalized(
            &apply_rule(&input),
            &input.replace("var value", "const value"),
        );
    }
}

#[test]
fn early_simple_class_references_preserve_captures() {
    for reference in [
        "new Reader()",
        "Reader.read()",
        "consume(Reader)",
        "const alias = Reader",
        "api.Reader = Reader",
    ] {
        let input = format!(
            "class Reader {{ static read() {{ return value; }} }} {reference}; var value = 42;"
        );
        assert_eq_normalized(&apply_rule(&input), &input);
    }
}

#[test]
fn simple_class_and_function_summaries_connect_in_both_directions() {
    for input in [
        "class Reader { read() { return read(); } } consume(Reader); var value = 42; function read() { return value; }",
        "consume(start); class Reader { read() { return value; } } var value = 42; function start() { return new Reader(); }",
        "class Reader { read() { return read(); } } consume(Reader); var value = 42; function read() { if (again) consume(Reader); return value; }",
    ] {
        assert_eq_normalized(&apply_rule(input), input);
    }
}

#[test]
fn simple_class_order_proof_stays_within_its_block() {
    let safe = "if (condition) { class Reader { read() { return value; } } var value = 42; consume(Reader); }";
    assert_eq_normalized(&apply_rule(safe), &safe.replace("var value", "const value"));
    for input in [
        "class Reader { read() { return value; } } if (condition) { var value = 42; consume(Reader); } consume(Reader);",
        "class Reader { read() { return value; } } if (condition) { var value = 42; } else { consume(Reader); }",
        "for (var value = 0; value < 2; value++) { class Reader { read() { return value; } } consume(Reader); }",
    ] {
        assert_eq_normalized(&apply_rule(input), input);
    }
}

#[test]
fn simple_class_matching_uses_resolver_identity() {
    let input = "class Reader { read() { return value; } } function consumeOther(Reader) { consume(Reader); } var value = 42; consume(Reader);";
    assert_eq_normalized(
        &apply_rule(input),
        &input.replace("var value", "const value"),
    );
}

#[test]
fn class_eager_parts_keep_declaration_exposure() {
    for class in [
        "class Reader extends Base { read() { return value; } }",
        "class Reader { [key]() { return value; } }",
        "class Reader { [key] = value; }",
        "class Reader { static field = value; }",
        "class Reader { static field; read() { return value; } }",
        "class Reader { static #field = value; }",
        "class Reader { static read() { return value; } static { this.read(); } }",
        "class Reader { static read() { return value; } static field = this.read(); }",
    ] {
        let input = format!("{class} var value = 42;");
        assert_eq_normalized(&apply_rule(&input), &input);
    }
}

#[test]
fn class_bound_by_declarator_waits_for_a_value_reference() {
    let input = "var Reader = class { read() { return value; } }; var value = 42; consume(Reader);";
    let output = apply_rule(input);
    assert!(output.contains("const value"), "{output}");
    assert!(output.contains("const Reader"), "{output}");

    for input in [
        // Referenced before `value` completes.
        "var Reader = class { read() { return value; } }; consume(Reader); var value = 42;",
        // Creation runs a static initializer.
        "var Reader = class { static field = value; }; var value = 42;",
        // A second declaration gives the name another value.
        "var Reader = class { read() { return value; } }; var Reader = make(); var value = 42; consume(Reader);",
        // Passed to a call at creation, not bound by the declarator.
        "var Reader = wrap(class { read() { return value; } }); var value = 42;",
    ] {
        let output = apply_rule(input);
        assert!(output.contains("var value"), "{input}\n{output}");
    }
}

#[test]
fn pipeline_declares_class_whose_earlier_sibling_reads_it() {
    let input = r#"
var Queue = class {
    timers = new Map;
    add(key, delay) {
        this.timers.set(key, new Timer(() => key, delay));
    }
}, Timer = class {
    constructor(callback, delay) {
        this.callback = callback;
        this.delay = delay;
    }
};
export { Queue };
"#;
    let output = render_pipeline(input);
    assert!(output.contains("class Queue {"), "{output}");
    assert!(output.contains("class Timer {"), "{output}");
    assert!(!output.contains("= class"), "{output}");
}

#[test]
fn class_expressions_still_expose_captures_at_creation() {
    let input = "consume(class Reader { read() { return value; } }); var value = 42;";
    assert_eq_normalized(&apply_rule(input), input);
}

#[test]
fn named_default_class_uses_local_reference_boundary() {
    let input =
        "export default class Reader { read() { return value; } } var value = 42; consume(Reader);";
    assert_eq_normalized(
        &apply_rule(input),
        &input.replace("var value", "const value"),
    );
    let early =
        "export default class Reader { read() { return value; } } consume(Reader); var value = 42;";
    assert_eq_normalized(&apply_rule(early), early);
    let anonymous = "export default class { read() { return value; } } var value = 42;";
    assert_eq_normalized(&apply_rule(anonymous), anonymous);
}

#[test]
fn simple_exported_class_methods_wait_for_local_reference() {
    let input = "export class Reader { read() { return value; } } var value = 42; consume(Reader);";
    assert_eq_normalized(
        &apply_rule(input),
        &input.replace("var value", "const value"),
    );
}

#[test]
fn early_class_references_wait_for_class_initialization() {
    let input = "consume(start); var value = 42; class Reader { read() { return value; } } function start() { return new Reader(); }";
    assert_eq_normalized(
        &apply_rule(input),
        &input.replace("var value", "const value"),
    );
    let chained = "consume(start); class First { read() { return new Second().read(); } } var value = 42; class Second { read() { return value; } } function start() { return new First(); }";
    assert_eq_normalized(
        &apply_rule(chained),
        &chained.replace("var value", "const value"),
    );
    let late = "consume(start); class First { read() { return new Second().read(); } } class Second { read() { if (again) return new First().read(); return value; } } var value = 42; function start() { return new First(); }";
    assert_eq_normalized(&apply_rule(late), late);
}

// A cached object can expose a hoisted function before its captures initialize.
// Check both the rule and the pipeline: an early property store must not become
// a deferred link merely because the surrounding function resembles a loader.
fn assert_cached_capture_remains_var(input: &str) {
    for level in [
        RewriteLevel::Minimal,
        RewriteLevel::Standard,
        RewriteLevel::Aggressive,
    ] {
        for output in [
            apply_rule_with_level(input, level),
            render_with_level(input, level),
        ] {
            assert!(output.contains("var value = 42;"), "{level:?}: {output}");
        }
    }
}

#[test]
fn cached_object_aliases_and_setters_can_read_uninitialized_captures() {
    for (setup, before_store, after_store) in [
        ("", "var alias = out;", "console.log(alias.read());"),
        (
            "",
            "Object.defineProperty(out, 'read', { set(fn) { console.log(fn()); } });",
            "",
        ),
        (
            "var saved; function save(object) { saved = object; } function invoke() { console.log(saved.read()); }",
            "save(out);",
            "invoke();",
        ),
        (
            "",
            "Object.setPrototypeOf(out, { set read(fn) { console.log(fn()); } });",
            "",
        ),
    ] {
        let input = format!(
            r#"
            {setup}
            var cache;
            function factory() {{
                if (cache) return cache;
                var out = {{}};
                cache = out;
                {before_store}
                out.read = read;
                {after_store}
                var value = 42;
                function read() {{ return value; }}
                return out;
            }}
            factory();
            "#
        );
        assert_cached_capture_remains_var(&input);
    }
}

#[test]
fn cached_object_reentry_can_read_uninitialized_captures() {
    assert_cached_capture_remains_var(
        r#"
        var cache;
        function factory(callback) {
            if (cache) return cache;
            var out = {};
            cache = out;
            out.read = read;
            callback();
            var value = 42;
            function read() { return value; }
            return out;
        }
        factory(() => console.log(factory().read()));
        "#,
    );
}

#[test]
fn cached_object_survives_exception_before_capture_initialization() {
    assert_cached_capture_remains_var(
        r#"
        var cache;
        function factory() {
            if (cache) return cache;
            var out = {};
            cache = out;
            out.read = read;
            JSON.parse("invalid");
            var value = 42;
            function read() { return value; }
            return out;
        }
        try { factory(); } catch {}
        console.log(factory().read());
        "#,
    );
}

#[test]
fn var_redeclared_in_catch_with_same_param_stays_var() {
    // `var e` inside `catch (e)` assigns to the catch parameter, but its declaration
    // still hoists to the function, so the outer `var e` cannot become `let`/`const`.
    let input = r#"
function f() {
  var e = 1;
  try {
    throw 2;
  } catch (e) {
    var e = 3;
  }
  return e;
}
"#;
    let expected = r#"
function f() {
  var e = 1;
  try {
    throw 2;
  } catch (e) {
    var e = 3;
  }
  return e;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn module_var_redeclared_in_catch_with_same_param_stays_var() {
    let input = r#"
var e = 1;
try {
  throw 2;
} catch (e) {
  var e = 3;
}
console.log(e);
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_redeclared_in_catch_without_outer_decl_stays_var() {
    // Only the catch body declares `var e`. It still hoists to the function, and
    // `let e` inside `catch (e)` would be a redeclaration error.
    let input = r#"
function f() {
  try {
    throw 2;
  } catch (e) {
    var e = 3;
  }
  return e;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn var_in_catch_with_other_param_name_still_converts() {
    let input = r#"
function f() {
  var e = 1;
  try {
    throw 2;
  } catch (err) {
    var x = 3;
    console.log(x);
  }
  return e;
}
"#;
    let expected = r#"
function f() {
  const e = 1;
  try {
    throw 2;
  } catch (err) {
    const x = 3;
    console.log(x);
  }
  return e;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn var_redeclared_in_nested_block_of_catch_stays_var() {
    let input = r#"
function f(a) {
  var e = 1;
  try {
    throw 2;
  } catch (e) {
    if (a) {
      var e = 3;
    }
  }
  return e;
}
"#;
    let output = apply_rule(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn loop_body_var_without_init_read_before_write_stays_var() {
    // The var keeps the previous iteration's value; a `let` would reset it.
    let input = r#"
for (var i = 0; i < 2; i++) {
  var x;
  console.log(x);
  x = i;
}
"#;
    let expected = r#"
for (let i = 0; i < 2; i++) {
  var x;
  console.log(x);
  x = i;
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_without_init_in_nested_block_stays_var() {
    let input = r#"
while (next()) {
  if (ready()) {
    var last;
    if (ok()) last = 1;
    use(last);
  }
}
"#;
    assert_eq_normalized(&apply_rule(input), input);
}

#[test]
fn loop_body_var_without_init_never_assigned_becomes_let() {
    let input = r#"
for (var i = 0; i < 2; i++) {
  var x;
  console.log(x);
}
"#;
    let expected = r#"
for (let i = 0; i < 2; i++) {
  let x;
  console.log(x);
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_with_undefined_init_becomes_bare_let() {
    // `= void 0` resets the var every iteration, which a bare `let` also does.
    let input = r#"
for (var i = 0; i < 2; i++) {
  var x = void 0;
  console.log(x);
  x = i;
}
"#;
    let expected = r#"
for (let i = 0; i < 2; i++) {
  let x;
  console.log(x);
  x = i;
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn assigned_var_with_undefined_init_becomes_bare_let() {
    // `UnUndefinedInit` keeps `= void 0` on a var a closure writes; a `let`
    // starts as `undefined` on its own.
    let input = r#"
function f(cb) {
  var x = void 0;
  cb(() => {
    x = 1;
  });
  return x;
}
"#;
    let expected = r#"
function f(cb) {
  let x;
  cb(() => {
    x = 1;
  });
  return x;
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn unassigned_var_with_undefined_init_becomes_const() {
    let input = r#"
var x = void 0;
use(x);
"#;
    let expected = r#"
const x = void 0;
use(x);
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_reset_semantics_survive_pipeline() {
    let input = r#"
for (var i = 0; i < 2; i++) {
  var a;
  var b = void 0;
  console.log(a, b);
  a = i;
  b = i;
}
console.log(b);
"#;
    let expected = r#"
for (let i = 0; i < 2; i++) {
  var a;
  var b = undefined;
  console.log(a, b);
  a = i;
  b = i;
}
console.log(b);
"#;
    assert_eq_normalized(&render_pipeline(input), expected);
}

#[test]
fn loop_body_var_written_before_any_read_becomes_let() {
    let input = r#"
for (var i = 0; i < 2; i++) {
  var x;
  console.log(i);
  x = i;
  console.log(x);
  var y;
  if (y = next()) use(y);
}
"#;
    let expected = r#"
for (let i = 0; i < 2; i++) {
  let x;
  console.log(i);
  x = i;
  console.log(x);
  let y;
  if (y = next()) use(y);
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_first_write_reads_itself_stays_var() {
    let input = r#"
for (var i = 0; i < 2; i++) {
  var x;
  x = (x || 0) + 1;
  var y;
  if (ok()) y = 1;
  use(y);
}
"#;
    let expected = r#"
for (let i = 0; i < 2; i++) {
  var x;
  x = (x || 0) + 1;
  var y;
  if (ok()) y = 1;
  use(y);
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_read_by_later_declarator_stays_var() {
    // `y` sees the value the previous iteration wrote to `x`.
    let input = r#"
for (var i = 0; i < 3; i++) {
  var x, y = x;
  use(y);
  x = i;
}
"#;
    let expected = r#"
for (let i = 0; i < 3; i++) {
  var x, y = x;
  use(y);
  x = i;
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_written_on_every_path_before_a_read_becomes_let() {
    let input = r#"
for (var i = 0; i < 2; i++) {
  var x;
  if (ready(i)) {
    x = i;
    use(x);
  }
  var y;
  if (ok(i)) y = 1;
  else y = 2;
  use(y);
}
"#;
    let expected = r#"
for (let i = 0; i < 2; i++) {
  let x;
  if (ready(i)) {
    x = i;
    use(x);
  }
  let y;
  if (ok(i)) y = 1;
  else y = 2;
  use(y);
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_a_jump_can_skip_the_write_of_stays_var() {
    // Each read can run before this iteration's write, so it sees the value
    // an earlier iteration left.
    let input = r#"
for (var i = 0; i < 2; i++) {
  var a;
  done: {
    if (stop(i)) break done;
    a = i;
  }
  use(a);
  var b;
  while (more()) b = i;
  use(b);
  var c;
  try {
    risky();
    c = i;
  } catch (e) {}
  use(c);
}
"#;
    let expected = r#"
for (let i = 0; i < 2; i++) {
  var a;
  done: {
    if (stop(i)) break done;
    a = i;
  }
  use(a);
  var b;
  while (more()) b = i;
  use(b);
  var c;
  try {
    risky();
    c = i;
  } catch (e) {}
  use(c);
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_written_inside_a_loop_test_operand_becomes_let() {
    // The test assigns `w` before every pass of the inner loop and before it
    // exits, so the read after it never sees an earlier iteration's value.
    let input = r#"
for (var i = 0; i < 3; i++) {
  var w;
  while ((w = next()) !== null) use(w);
  use(w);
}
"#;
    let expected = r#"
for (let i = 0; i < 3; i++) {
  let w;
  while ((w = next()) !== null) use(w);
  use(w);
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_written_only_on_a_logical_right_side_stays_var() {
    let input = r#"
for (var i = 0; i < 3; i++) {
  var w;
  if (ready(i) && (w = next()) !== null) use(w);
  use(w);
}
"#;
    let expected = r#"
for (let i = 0; i < 3; i++) {
  var w;
  if (ready(i) && (w = next()) !== null) use(w);
  use(w);
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_written_in_every_switch_case_becomes_let() {
    let input = r#"
while (more()) {
  var a, b;
  switch (kind()) {
    case 1:
      a = one();
      b = two();
      use(a, b);
      break;
    case 2:
      prepare();
    case 3:
      a = three();
      b = four();
      use(a, b);
      break;
    default:
      a = b = 0;
  }
  use(a, b);
}
"#;
    let expected = r#"
while (more()) {
  let a, b;
  switch (kind()) {
    case 1:
      a = one();
      b = two();
      use(a, b);
      break;
    case 2:
      prepare();
    case 3:
      a = three();
      b = four();
      use(a, b);
      break;
    default:
      a = b = 0;
  }
  use(a, b);
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_written_in_both_if_branches_becomes_let() {
    let input = r#"
while (more()) {
  var a, b;
  if (size() < 16) {
    b = first();
    a = second();
  } else {
    b = third();
    a = fourth();
  }
  use(a, b);
}
"#;
    let expected = r#"
while (more()) {
  let a, b;
  if (size() < 16) {
    b = first();
    a = second();
  } else {
    b = third();
    a = fourth();
  }
  use(a, b);
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_written_inside_call_argument_becomes_let() {
    let input = r#"
while (more()) {
  var a, b;
  out.push(a = make());
  check() ? (b = 1) : (b = 2);
  use(a, b);
}
"#;
    let expected = r#"
while (more()) {
  let a, b;
  out.push(a = make());
  check() ? b = 1 : b = 2;
  use(a, b);
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_for_head_var_written_in_test_becomes_let() {
    let input = r#"
while (more()) {
  for (var item; item = next(), !item.done; ) {
    use(item.value);
  }
}
"#;
    let expected = r#"
while (more()) {
  for (let item; item = next(), !item.done; ) {
    use(item.value);
  }
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_written_in_do_while_body_or_object_literal_becomes_let() {
    let input = r#"
while (more()) {
  var a, b;
  do {
    a = read();
    out.push(a);
  } while (again());
  sink({ ...base, flag: (b = load()) != null && b, last: a });
}
"#;
    let expected = r#"
while (more()) {
  let a, b;
  do {
    a = read();
    out.push(a);
  } while (again());
  sink({ ...base, flag: (b = load()) != null && b, last: a });
}
"#;
    assert_eq_normalized(&apply_rule(input), expected);
}

#[test]
fn loop_body_var_written_on_every_path_survives_pipeline() {
    let input = r#"
while (more()) {
  var a;
  if (check()) {
    a = first();
  } else {
    a = second();
  }
  use(a);
}
"#;
    let expected = r#"
while (more()) {
  let a;
  if (check()) {
    a = first();
  } else {
    a = second();
  }
  use(a);
}
"#;
    assert_eq_normalized(&render_pipeline(input), expected);
}

/// Each input leaves the previous iteration's value visible on some path, so
/// every loop-body `var` stays.
#[test]
fn loop_body_var_not_written_on_every_path_stays_var() {
    let inputs = [
        // only one branch writes
        "while (more()) { var a; if (check()) { a = 1; } else { other(); } use(a); }",
        // `if` without `else`
        "while (more()) { var a; if (check()) { a = 1; } use(a); }",
        // no `default`
        "while (more()) { var a; switch (kind()) { case 1: a = 1; break; case 2: a = 2; break; } use(a); }",
        // a case without a write
        "while (more()) { var a; switch (kind()) { case 1: a = 1; break; case 2: other(); break; default: a = 2; } use(a); }",
        // read before write inside a case
        "while (more()) { var a; switch (kind()) { case 1: use(a); a = 1; break; default: a = 2; } }",
        // a case entered directly reads before any write
        "while (more()) { var a; switch (kind()) { case 1: a = 1; case 2: use(a); break; default: a = 2; } }",
        // a `break` skips the write
        "while (more()) { var a; switch (kind()) { case 1: if (check()) break; a = 1; break; default: a = 2; } use(a); }",
        // a labeled `break` skips the write
        "while (more()) { var a; block: { if (check()) break block; a = 1; } use(a); }",
        // the write sits on the right of `&&`
        "while (more()) { var a; check() && (a = 1); use(a); }",
        // the write is in a nested loop body that may not run
        "while (more()) { var a; while (check()) a = 1; use(a); }",
        // the write is inside `try`
        "while (more()) { var a; try { a = load(); } catch (e) {} use(a); }",
        // a closure reads before the write
        "while (more()) { var a; run(() => a); a = 1; }",
        // the write reads the carried value
        "while (more()) { var a; out.push(a = a + 1); }",
        // a for-head var read in the test before any write
        "while (more()) { for (var item; check(item); item = next()) use(item); }",
        // a `break` leaves the `do` body before the write
        "while (more()) { var a; do { if (check()) break; a = 1; } while (again()); use(a); }",
        // a `continue` reaches the `do` test before the write
        "while (more()) { var a; do { if (check()) continue; a = 1; } while (again(a)); }",
        // an object literal reads before its later property writes
        "while (more()) { var a; sink({ first: a, second: a = 1 }); }",
        // a shorthand property reads
        "while (more()) { var a; sink({ a }); a = 1; }",
    ];
    for input in inputs {
        assert_eq_normalized(&apply_rule(input), input);
    }
}

#[test]
fn loop_body_for_head_var_read_after_its_loop_stays_var() {
    // `let` in the head would end at the loop; the read after it needs the
    // function-scoped var.
    let input = r#"
while (more()) {
  for (var item; (item = next()) && !item.done; ) use(item.value);
  use(item);
}
"#;
    assert_eq_normalized(&apply_rule(input), input);
}
