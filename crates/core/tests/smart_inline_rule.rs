use crate::common::{self, assert_eq_normalized, render_pipeline, render_rule};
use wakaru_core::{
    decompile, rules::SmartInline, validate_output_modules, DecompileOptions, RewriteLevel,
};

fn apply(input: &str) -> String {
    apply_with_level(input, RewriteLevel::Standard)
}

fn apply_with_level(input: &str, level: RewriteLevel) -> String {
    render_rule(input, |unresolved_mark| {
        SmartInline::new_with_mark(level, unresolved_mark)
    })
}

fn apply_pipeline(input: &str) -> String {
    render_pipeline(input)
}

fn apply_pipeline_with_level(input: &str, level: RewriteLevel) -> String {
    decompile(
        input,
        DecompileOptions {
            filename: "fixture.js".to_string(),
            level,
            ..Default::default()
        },
    )
    .expect("decompile should succeed")
    .code
}

#[test]
fn inline_generated_temp_from_local_parameter() {
    let input = r#"
function read(foo) {
    const t = foo;
    const { value } = t;
    use(value);
}
"#;
    let expected = r#"
function read(foo) {
    const { value } = foo;
    use(value);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn no_inline_when_nested_function_can_write_source() {
    let input = r#"
let source = first;
function mutateSource() {
    source = second;
}
const t = source;
consume(mutateSource(), t);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_outer_parameter_in_nested_function() {
    let input = r#"
function outer(source) {
    function inner() {
        const t = source;
        consume(t);
    }
    return inner;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_parameter_in_block_when_sibling_closure_writes_it() {
    let input = r#"
function read(source) {
    function mutateSource() {
        source = other;
    }
    {
        const t = source;
        consume(mutateSource(), t);
    }
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_catch_parameter_when_sibling_closure_writes_it() {
    let input = r#"
function run() {
    try {
        throw first;
    } catch (e) {
        function mutate() {
            e = second;
        }
        {
            const o = e;
            consume(mutate(), o);
        }
    }
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_parameter_written_by_default_closure() {
    let input = r#"
function run(p, q = () => {
    p = second;
}) {
    const o = p;
    consume(q(), o);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_arrow_parameter_written_by_default_closure() {
    let input = r#"
const run = (p, q = () => {
    p = second;
}) => {
    const o = p;
    consume(q(), o);
};
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_outer_parameter_inside_constructor() {
    // The yielded class can be instantiated after the generator resumes and
    // changes `p`; a constructor is not ordered with its class declaration.
    let input = r#"
function* make(p) {
    class C {
        constructor() {
            const o = p;
            consume(o);
        }
    }
    yield C;
    p = second;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_outer_parameter_inside_static_block() {
    // A separately analyzed statement list must not inherit write-order facts
    // from its containing function.
    let input = r#"
function run(p) {
    class C {
        static {
            const o = p;
            consume(o);
        }
    }
    p = second;
    return C;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_source_written_by_object_getter() {
    let input = r#"
function run(s) {
    const obj = {
        get x() {
            s = second;
            return 0;
        }
    };
    const o = s;
    consume(obj.x, o);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_source_written_by_object_setter() {
    let input = r#"
function run(s) {
    const obj = {
        set x(value) {
            s = value;
        }
    };
    const o = s;
    consume(obj.x = second, o);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_outer_parameter_inside_object_getter() {
    let input = r#"
function* outer(p) {
    const obj = {
        get x() {
            const o = p;
            return consume(fire(), o);
        }
    };
    yield obj;
    p = 1;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_outer_parameter_inside_object_setter() {
    let input = r#"
function* outer(p) {
    const obj = {
        set x(value) {
            const o = p;
            consume(fire(value), o);
        }
    };
    yield obj;
    p = 1;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_with_direct_eval_in_statement_list() {
    let input = r#"
function read(source) {
    const t = source;
    eval("source = other");
    consume(t);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_parameter_when_arguments_can_rebind_it() {
    let input = r#"
function read(source) {
    const t = source;
    consume(arguments[0] = other, t);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn inline_frozen_parameter_after_call() {
    let input = r#"
function read(source) {
    const t = source;
    consume(observe(), t);
}
"#;
    let expected = r#"
function read(source) {
    consume(observe(), source);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn inline_local_function_binding_after_call() {
    let input = r#"
function read() {
    function source() {}
    const t = source;
    consume(observe(), t);
}
"#;
    let expected = r#"
function read() {
    function source() {}
    consume(observe(), source);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn meaningful_alias_is_preserved() {
    let input = r#"
function read(source) {
    const snapshot = source;
    return snapshot;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn long_lived_generated_const_alias_is_preserved() {
    // SmartRename can recover intent from a later use even though the source
    // is frozen. Generic temp inlining is deliberately statement-local.
    let input = r#"
function read(source) {
    const t = source;
    observe();
    consume(t);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn alias_used_after_another_inlined_alias_is_inlined() {
    // Once `c` goes, `l` is used in the statement right after it.
    let input = r#"
function dist(e, t, a) {
    const l = a;
    const c = t;
    return measure(e, l, c);
}
"#;
    let expected = r#"
function dist(e, t, a) {
    return measure(e, a, t);
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn alias_kept_apart_by_a_kept_statement_is_preserved() {
    let input = r#"
function dist(e, t, a) {
    const l = a;
    const c = t;
    observe();
    return measure(e, l, c);
}
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn pipeline_inlines_consecutive_split_aliases() {
    let input = r#"
export var dist = wrap(function (e, t, a) {
    var s = a.length, l = a, c = t;
    return measure(e, s, l, c);
});
"#;
    let output = apply_pipeline(input);
    assert!(output.contains("measure(e, a_length, a, t)"), "{output}");
}

#[test]
fn generated_alias_of_live_import_is_preserved() {
    let input = r#"
import { value } from "./state.js";
const t = value;
const result = t;
consume(result);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn single_read_let_temp_var_is_preserved() {
    // SmartRename may recover a meaningful name for an existing `let` after
    // SmartInline. Preserve it instead of predicting that later naming pass.
    let input = r#"
function transform(app_info) {
    let o = app_info;
    let { name, ...rest } = o;
    rest = mutate(rest);
    use(name, rest);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn inline_temp_when_plain_assignment_target_precedes_use() {
    let input = r#"
function run(handler, value) {
    const t = handler;
    result = t(value);
}
"#;
    let expected = r#"
function run(handler, value) {
    result = handler(value);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn let_temp_written_by_assignment_is_not_inlined() {
    // The single reference is a write target; inlining would rewrite the
    // assignment onto the init expression.
    let input = r#"
let t = app_info;
t = other;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn let_temp_written_by_destructuring_assignment_is_not_inlined() {
    let input = r#"
let t = app_info;
[t] = items;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn let_temp_written_by_update_is_not_inlined() {
    let input = r#"
let t = counter;
t++;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn let_temp_written_by_for_of_head_is_not_inlined() {
    let input = r#"
let t = app_info;
for (t of items) {}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn module_decl_keeps_statement_run_order() {
    let input = r#"
const first = source.first;
const second = source.second;
export class ExportedClass {}
decorate(ExportedClass.prototype);
"#;
    let expected = r#"
const { first, second } = source;
export class ExportedClass {
}
decorate(ExportedClass.prototype);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn minimal_does_not_inline_single_use_temp_var() {
    let input = r#"
const t = foo;
bar(t);
"#;
    let output = apply_with_level(input, RewriteLevel::Minimal);
    assert_eq_normalized(&output, input);
}

#[test]
fn standard_forwards_adjacent_assignment_alias() {
    let input = r#"
async function loadValue(id) {
    let h;
    let value;
    h = cached ?? await load_backup(id);
    value = h;
    return value;
}
"#;
    let expected = r#"
async function loadValue(id) {
    let h;
    let value;
    value = cached ?? await load_backup(id);
    return value;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn preserves_unmatched_statements_between_owned_rewrites() {
    let input = r#"
const { useState } = React;
function Component(id) {
    let h;
    let value;
    const config = {
        nested: { values: [1, 2, 3] },
        read() { return this.nested.values; }
    };
    h = load(id);
    value = h;
    let count;
    let setCount;
    const pair = useState(0);
    count = pair[0];
    setCount = pair[1];
    consume(config, value, count, setCount);
}
"#;
    let expected = r#"
const { useState } = React;
function Component(id) {
    let h;
    let value;
    const config = {
        nested: { values: [1, 2, 3] },
        read() { return this.nested.values; }
    };
    value = load(id);
    const [count, setCount] = useState(0);
    consume(config, value, count, setCount);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn minimal_preserves_adjacent_assignment_alias() {
    let input = r#"
async function loadValue(id) {
    let h;
    let value;
    h = cached ?? await load_backup(id);
    value = h;
    return value;
}
"#;
    let output = apply_with_level(input, RewriteLevel::Minimal);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_forward_assignment_alias_when_temp_read_later() {
    let input = r#"
async function loadValue(id) {
    let h;
    let value;
    h = await load_backup(id);
    value = h;
    observe(h);
    return value;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_forward_assignment_alias_when_temp_captured() {
    let input = r#"
async function loadValue(id) {
    let h;
    let value;
    const read = () => h;
    h = await load_backup(id);
    value = h;
    return read();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_forward_assignment_alias_with_direct_eval() {
    let input = r#"
async function loadValue(id) {
    let h;
    let value;
    h = await load_backup(id);
    value = h;
    eval("h");
    return value;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_forward_assignment_alias_from_initialized_temp() {
    let input = r#"
async function loadValue(id) {
    let h = cached;
    let value;
    h = await load_backup(id);
    value = h;
    return value;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_forward_assignment_alias_to_unresolved_target() {
    let input = r#"
async function loadValue(id) {
    let h;
    h = await load_backup(id);
    value = h;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_multi_use_temp_var() {
    // t is used twice — should NOT be inlined
    let input = r#"
const t = foo;
bar(t);
baz(t);
"#;
    let expected = r#"
const t = foo;
bar(t);
baz(t);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn no_inline_literal_const() {
    // Literal constants are intentionally named — keep them
    let input = r#"
const n = 42;
process(n);
"#;
    let expected = r#"
const n = 42;
process(n);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn no_inline_into_nested_function() {
    // t used inside nested fn — top-level count is 0, shouldn't inline.
    // Named exports keep a constructable function expression.
    let input = r#"
const t = foo;
export const fn2 = function() { return t; };
"#;
    let expected = r#"
const t = foo;
export const fn2 = function() {
    return t;
};
"#;
    let output = apply_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn no_inline_when_temp_is_captured_by_nested_function() {
    let input = r#"
function restoreLater(value) {
    const target = value;
    const oldToJSON = target.toJSON;
    if (oldToJSON) {
        delete target.toJSON;
        return () => {
            target.toJSON = oldToJSON;
        };
    }
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_use_above_declaration() {
    // A pre-declaration const read would throw via TDZ at runtime. Inlining the
    // initializer would erase that observable failure.
    let input = r#"
consume(t);
const t = foo;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_when_source_binding_declared_after_temp() {
    // The temp read throws before `source` is initialized. Inlining would move
    // the read to the later use site and erase that TDZ failure.
    let input = r#"
const t = source;
const source = value;
consume(t);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_when_source_binding_used_above_own_declaration() {
    let input = r#"
observe(source);
const source = value;
const t = source;
consume(t);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_when_source_binding_declared_in_for_init() {
    let input = r#"
for (let source = value; active; source = next()) {
    const t = source;
    consume(t);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn inline_frozen_local_alias_used_in_loop_body() {
    // The local binding has no writes after capture, including in closures, so
    // re-reading it on each iteration cannot change the value.
    let input = r#"
let source = value;
const t = source;
for (let i = 0; i < 3; i++) {
    consume(t);
    mutateSource();
}
"#;
    let expected = r#"
let source = value;
for (let i = 0; i < 3; i++) {
    consume(source);
    mutateSource();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn no_inline_when_loop_binding_shadows_source_name() {
    let input = r#"
function read(source, items) {
    const t = source;
    for (const source of items) {
        consume(t);
    }
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn chained_generated_aliases_do_not_leave_unbound_references() {
    let input = r#"
function read(source) {
    const t = source;
    consume(t);
    const o = t;
    consumeAgain(o);
}
"#;
    let expected = r#"
function read(source) {
    const t = source;
    consume(t);
    consumeAgain(t);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn inline_frozen_loop_alias_without_expression_order_analysis() {
    let input = r#"
const source = value;
const t = source;
for (let i = 0; i < 3; i++) {
    consume(t);
    observe();
}
"#;
    let expected = r#"
const source = value;
for (let i = 0; i < 3; i++) {
    consume(source);
    observe();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn group_property_destructuring() {
    // aliases a/b/c are ≤2 chars → SmartRename converts them to shorthand x/y/z
    let input = r#"
const a = obj.x;
const b = obj.y;
const c = obj.z;
"#;
    let expected = r#"
const { x, y, z } = obj;
"#;
    let output = apply_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn group_array_destructuring() {
    let input = r#"
const a = arr[0];
const b = arr[1];
const c = arr[2];
"#;
    let expected = r#"
const [a, b, c] = arr;
"#;
    let output = apply_with_level(input, RewriteLevel::Aggressive);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_does_not_group_array_destructuring() {
    let input = r#"
const a = arr[0];
const b = arr[1];
const c = arr[2];
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn minimal_does_not_group_array_destructuring() {
    let input = r#"
const a = arr[0];
const b = arr[1];
const c = arr[2];
"#;
    let output = apply_with_level(input, RewriteLevel::Minimal);
    assert_eq_normalized(&output, input);
}

#[test]
fn group_array_destructuring_with_holes() {
    let input = r#"
const a = arr[0];
const c = arr[2];
"#;
    let expected = r#"
const [a, , c] = arr;
"#;
    let output = apply_with_level(input, RewriteLevel::Aggressive);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_folds_use_state_tuple_reads() {
    let input = r#"
const { useState } = React;
function Component() {
    const pair = useState(0);
    const count = pair[0];
    const setCount = pair[1];
    return count;
}
"#;
    let expected = r#"
const { useState } = React;
function Component() {
    const [count, setCount] = useState(0);
    return count;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_folds_member_use_state_tuple_reads() {
    let input = r#"
function Component() {
    const pair = React.useState(false);
    const open = pair[0];
    const setOpen = pair[1];
    return open;
}
"#;
    let expected = r#"
function Component() {
    const [open, setOpen] = React.useState(false);
    return open;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_folds_length_two_helper_wrapped_use_state_tuple_reads() {
    let input = r#"
function Component() {
    const pair = helper(React.useState(false), 2);
    const open = pair[0];
    const setOpen = pair[1];
    return open;
}
"#;
    let expected = r#"
function Component() {
    const [open, setOpen] = helper(React.useState(false), 2);
    return open;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_folds_use_state_assignment_tuple_reads() {
    let input = r#"
function Component() {
    let count;
    let setCount;
    const pair = React.useState(false);
    count = pair[0];
    setCount = pair[1];
    return count;
}
"#;
    let expected = r#"
function Component() {
    const [count, setCount] = React.useState(false);
    return count;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_folds_use_state_ref_assignment_tuple_reads() {
    let input = r#"
function Component() {
    let pair;
    let count;
    let setCount;
    pair = React.useState(false);
    count = pair[0];
    setCount = pair[1];
    return count;
}
"#;
    let expected = r#"
function Component() {
    const [count, setCount] = React.useState(false);
    return count;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_folds_use_state_nested_assignment_tuple_reads() {
    let input = r#"
function Component() {
    let pair;
    let count;
    let setCount;
    count = (pair = React.useState(false))[0];
    setCount = pair[1];
    return count;
}
"#;
    let expected = r#"
function Component() {
    const [count, setCount] = React.useState(false);
    return count;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn use_state_assignment_tuple_keeps_prior_read() {
    let input = r#"
function Component() {
    let pair;
    let count;
    let setCount;
    console.log(pair);
    count = (pair = React.useState(false))[0];
    setCount = pair[1];
    return count;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn use_state_assignment_tuple_keeps_later_write() {
    let input = r#"
function Component() {
    let pair;
    let count;
    let setCount;
    count = (pair = React.useState(false))[0];
    setCount = pair[1];
    count = 1;
    return count;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn standard_does_not_fold_local_function_named_use_state() {
    let input = r#"
function useState(value) {
    return {
        0: value,
        1: function () {}
    };
}
function Component() {
    const pair = useState(0);
    const count = pair[0];
    const setCount = pair[1];
    return count;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn standard_does_not_fold_nested_destructured_use_state_property() {
    let input = r#"
const { useState: { value } } = React;
function Component() {
    const pair = value(0);
    const count = pair[0];
    const setCount = pair[1];
    return count;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn use_state_tuple_keeps_temp_when_reused() {
    let input = r#"
const { useState } = React;
function Component() {
    const pair = useState(0);
    const count = pair[0];
    const setCount = pair[1];
    console.log(pair);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_group_single_property_access() {
    // Only one access — not worth destructuring
    let input = r#"
const a = obj.x;
"#;
    let expected = r#"
const a = obj.x;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn no_group_single_index_access() {
    let input = r#"
const a = arr[0];
"#;
    let expected = r#"
const a = arr[0];
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn group_property_shorthand_after_rename() {
    // When alias == prop key name, smart-rename converts to shorthand
    let input = r#"
const x = obj.x;
const y = obj.y;
"#;
    let expected = r#"
const { x, y } = obj;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

// ============================================================
// Zero-param arrow wrapper inlining (require.n / webpack4 pattern)
// ============================================================

#[test]
fn inline_arrow_wrapper_into_nested_function() {
    // `const o = () => r` used once inside a nested function should be inlined
    // globally across the function boundary, and the resulting (() => r)() call
    // should collapse to just `r` via the second UnIife pass.
    let input = r#"
const o = () => r;
export function foo() {
    return o();
}
"#;
    let expected = r#"
export function foo() {
    return r;
}
"#;
    let output = apply_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn inline_arrow_wrapper_at_all_use_sites() {
    // Arrow wrappers are inlined everywhere regardless of use count —
    // they are pure aliases with no semantic value (e.g. require.n wrappers).
    let input = r#"
const o = () => r;
export function foo() { return o(); }
export function bar() { return o(); }
"#;
    let expected = r#"
export function foo() { return r; }
export function bar() { return r; }
"#;
    let output = apply_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn arrow_wrapper_stays_when_a_caller_shadows_its_target() {
    let input = r#"
let active = true;
const isActive = () => active;
export function inParameter(active) { return [isActive(), active]; }
export function unaffected() { return isActive(); }
"#;
    let output = apply_pipeline(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn arrow_wrapper_stays_when_its_call_initializes_a_same_named_local() {
    let input = r#"
let scope;
const getScope = () => scope;
export function enter(value) {
    scope = value;
}
export function create(parent) {
    const scope = {
        parent: parent ? parent.scope : getScope()
    };
    scope.self = scope;
    return scope;
}
"#;
    let output = apply_pipeline(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn arrow_wrapper_stays_when_an_accessor_shadows_its_target() {
    let input = r#"
let active = true;
const isActive = () => active;
const readActive = () => active;
export const inSetter = {
    set value(active) {
        report(isActive(), active);
    }
};
export const inGetter = {
    get value() {
        const active = load();
        return [readActive(), active];
    }
};
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn arrow_wrapper_is_inlined_beside_an_unrelated_shadow() {
    let input = r#"
let active = true;
const isActive = () => active;
export function shadows(active) { return active; }
export function reads() { return isActive(); }
"#;
    let expected = r#"
let active = true;
export function shadows(active) { return active; }
export function reads() { return active; }
"#;
    let output = apply_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn arrow_wrapper_dot_a_accessor_stays_as_is() {
    let input = r#"
const o = () => r;
function foo() {
    return o.a;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn known_bug_arrow_wrapper_dot_a_non_webpack_shape_not_inlined() {
    let input = r#"
const o = () => r;
console.log(o.a);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_when_source_ident_mutated_between_def_and_use() {
    // Regression: const e = Ju; Ju = null; e.forEach(...)
    // SmartInline inlined e → Ju, producing Ju.forEach(null) — a null dereference.
    // The temp var exists to capture Ju's value before mutation.
    let input = r#"
if (Ju !== null) {
    const e = Ju;
    Ju = null;
    e.forEach((v, k) => { process(k, v); });
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_ident_snapshot_across_side_effectful_call() {
    let input = r#"
let foo = 1;
function mutate() {
    foo = 2;
}
const t = foo;
mutate();
returnValue(t);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn inline_when_nested_write_is_to_shadowed_binding() {
    let input = r#"
let foo = value;
function mutate(foo) {
    foo = other;
}
const t = foo;
consume(t);
"#;
    let expected = r#"
let foo = value;
function mutate(foo) {
    foo = other;
}
consume(foo);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn no_inline_when_source_ident_reassigned_in_finally() {
    // Pattern: var n = Nu; Nu = ku; ... finally { (Nu = n) === xu }
    // n captures old Nu before mutation — must not inline to Nu
    let input = r#"
const n = Nu;
Nu = ku;
try { doWork(); } finally { Nu = n; check(Nu); }
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_unresolved_source() {
    let input = r#"
const t = foo;
bar(t);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn global_undefined_alias_can_inline_after_callee_read() {
    // The unresolved global `undefined` is the one stable global source allowed
    // by generic temp inlining, but the alias must still look generated.
    let input = r#"
const t = undefined;
side(t);
"#;
    let expected = r#"
side(undefined);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn shadowed_undefined_parameter_can_inline_as_frozen_local() {
    let input = r#"
function read(undefined) {
    const t = undefined;
    side(t);
}
"#;
    let expected = r#"
function read(undefined) {
    side(undefined);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn long_lived_alias_across_unrelated_assignment_is_preserved() {
    let input = r#"
function f(foo) {
  const t = foo;
  flag = true;
  return t;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn standard_inlines_builtin_global_member_aliases() {
    // stable_builtins: standard mode assumes Object.defineProperty and
    // Object.getOwnPropertyNames are not patched between alias capture and use.
    let input = r#"
const a = Object.defineProperty;
const b = Object.getOwnPropertyNames;
a(target, key, desc);
b(source);
"#;
    let expected = r#"
Object.defineProperty(target, key, desc);
Object.getOwnPropertyNames(source);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn minimal_preserves_builtin_global_member_aliases() {
    let input = r#"
const a = Object.defineProperty;
a(target, key, desc);
"#;
    let output = apply_with_level(input, RewriteLevel::Minimal);
    assert_eq_normalized(&output, input);
}

#[test]
fn aggressive_keeps_builtin_global_member_alias_inlining() {
    let input = r#"
const a = Object.defineProperty;
const b = Object.getOwnPropertyNames;
a(target, key, desc);
b(source);
"#;
    let expected = r#"
Object.defineProperty(target, key, desc);
Object.getOwnPropertyNames(source);
"#;
    let output = apply_with_level(input, RewriteLevel::Aggressive);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_inlines_builtin_global_ident_aliases() {
    // stable_builtins: standard mode opts into re-reading Object/TypeError at
    // the use site instead of preserving the captured alias value.
    let input = r#"
const O = Object;
const E = TypeError;
const x = O.create(null);
throw new E("bad");
"#;
    let expected = r#"
const x = Object.create(null);
throw new TypeError("bad");
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_does_not_remove_builtin_alias_with_blocked_shorthand_use() {
    let input = r#"
const E = TypeError;
const errors = { E };
throw new E("bad");
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn builtin_alias_with_a_blocked_use_in_another_statement_run_is_kept() {
    // The `export` splits the module body into two statement runs. The run
    // holding the declaration has only replaceable uses; the shorthand that
    // pins the binding is in the other one.
    let input = r#"
const assign = Object.assign;
function first(e) {
    return assign({}, e);
}
export const mid = 1;
function second(e) {
    return [assign({}, e), { assign }];
}
export { first, second };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn builtin_alias_used_in_several_statement_runs_is_inlined() {
    let input = r#"
const assign = Object.assign;
function first(e) {
    return assign({}, e);
}
export const mid = 1;
function second(e) {
    return assign({}, e);
}
export { first, second };
"#;
    let expected = r#"
function first(e) {
    return Object.assign({}, e);
}
export const mid = 1;
function second(e) {
    return Object.assign({}, e);
}
export { first, second };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_inlines_builtin_global_math_member_aliases() {
    let input = r#"
const a = Math.ceil;
const b = Math.floor;
a(1.5);
b(2.5);
"#;
    let expected = r#"
Math.ceil(1.5);
Math.floor(2.5);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_does_not_inline_member_alias_from_local_builtin_name() {
    let input = r#"
let Object = customObject;
const a = Object.defineProperty;
a(t1, k1, d1);
a(t2, k2, d2);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn standard_does_not_inline_member_alias_from_imported_builtin_name() {
    let input = r#"
import { Object } from "custom";
const a = Object.defineProperty;
a(t1, k1, d1);
a(t2, k2, d2);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn standard_does_not_inline_bare_alias_from_local_builtin_name() {
    let input = r#"
const TypeError = CustomError;
const E = TypeError;
throw new E("bad");
handle(E);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn standard_builtin_global_multi_use_also_inlined() {
    // Even when used multiple times, builtin aliases can be inlined under
    // stable_builtins.
    let input = r#"
const a = Object.defineProperty;
a(t1, k1, d1);
a(t2, k2, d2);
"#;
    let expected = r#"
Object.defineProperty(t1, k1, d1);
Object.defineProperty(t2, k2, d2);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_does_not_inline_environment_global_member_aliases() {
    let input = r#"
const q = document.querySelector;
q(".one");
q(".two");
const cwd = process.cwd;
cwd();
cwd();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn standard_inlines_newer_standard_builtin_alias_roots() {
    let input = r#"
const B = BigInt;
B(1);
B(2);
const add = Atomics.add;
add(i32, 0, 1);
add(i32, 0, 2);
const W = WeakRef;
new W(target);
new W(otherTarget);
const F = FinalizationRegistry;
new F(cleanup);
new F(otherCleanup);
"#;
    let expected = r#"
BigInt(1);
BigInt(2);
Atomics.add(i32, 0, 1);
Atomics.add(i32, 0, 2);
new WeakRef(target);
new WeakRef(otherTarget);
new FinalizationRegistry(cleanup);
new FinalizationRegistry(otherCleanup);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_does_not_destructure_newer_standard_builtin_roots() {
    let input = r#"
const add = Atomics.add;
const wait = Atomics.wait;
const deref = WeakRef.prototype.deref;
const cleanup = FinalizationRegistry.prototype.cleanupSome;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn standard_does_not_inline_broad_builtin_global_function_aliases() {
    let input = r#"
const p = parseInt;
p("1", 10);
p("2", 10);
const d = decodeURI;
d(url);
d(nextUrl);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn standard_builtin_global_accesses_inlined_through_pipeline() {
    // All builtin global aliases are inlined back to Object.X(...) form in
    // standard mode.
    let input = r#"
const i = Object.defineProperty;
const c = Object.getPrototypeOf;
const s = c && c(Object);
i(target, key, desc);
"#;
    let expected = r#"
const s = Object.getPrototypeOf && Object.getPrototypeOf(Object);
Object.defineProperty(target, key, desc);
"#;
    let output = apply_pipeline_with_level(input, RewriteLevel::Standard);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_builtin_alias_inlined_in_function_scope() {
    // Math.floor/Math.ceil aliases declared inside a function body can be
    // inlined in standard mode.
    let input = r#"
const x = (function() {
    const Math_ceil = Math.ceil;
    const Math_floor = Math.floor;
    function compute(n) {
        return Math_floor(n) + Math_ceil(n * 2);
    }
    return compute(3.5);
})();
"#;
    let expected = r#"
const x = (()=>{
    function compute(n) {
        return Math.floor(n) + Math.ceil(n * 2);
    }
    return compute(3.5);
})();
"#;
    let output = apply_pipeline_with_level(input, RewriteLevel::Standard);
    assert_eq_normalized(&output, expected);
}

#[test]
fn standard_inlines_builtin_alias_exposed_by_inlining_another() {
    // Inlining `a` turns `u` into an alias of `Object.prototype`.
    let input = r#"
function getProto(value) {
    const a = Object;
    const u = a.prototype;
    return value instanceof a ? u : a.create(u);
}
const b = Math;
const floor = b.floor;
export const half = (n) => floor(n / 2);
"#;
    let expected = r#"
function getProto(value) {
    return value instanceof Object ? Object.prototype : Object.create(Object.prototype);
}
export const half = (n) => Math.floor(n / 2);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn standard_keeps_exposed_builtin_alias_with_blocked_use() {
    let input = r#"
function getProto() {
    const a = Object;
    const u = a.prototype;
    return { u };
}
"#;
    let expected = r#"
function getProto() {
    const u = Object.prototype;
    return { u };
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn pipeline_inlines_builtin_alias_chain_in_function_scope() {
    let input = r#"
export function make(r) {
    var o = Object, c = o.create;
    return c.call(o, r, {});
}
"#;
    let output = apply_pipeline_with_level(input, RewriteLevel::Standard);
    assert!(
        output.contains("Object.create.call(Object, r, {})"),
        "{output}"
    );
    assert!(!output.contains("Object_create"), "{output}");
}

#[test]
fn standard_keeps_function_scope_alias_of_builtin_the_module_restores() {
    // Save/restore of a builtin property: inlining `c` would turn the
    // restore into `Error.prepareStackTrace = Error.prepareStackTrace`.
    let input = r#"
function describe(fn) {
    const c = Error.prepareStackTrace;
    Error.prepareStackTrace = undefined;
    try {
        return fn();
    } finally {
        Error.prepareStackTrace = c;
    }
}
"#;
    let output = apply_with_level(input, RewriteLevel::Standard);
    assert_eq_normalized(&output, input);
}

#[test]
fn standard_keeps_module_const_alias_of_builtin_patched_in_a_function() {
    let input = r#"
const origLog = console.log;
function install() {
    console.log = function(...args) {
        origLog(prefix, ...args);
    };
}
"#;
    let output = apply_with_level(input, RewriteLevel::Standard);
    assert_eq_normalized(&output, input);
}

#[test]
fn no_inline_when_source_mutated_after_def_in_try_finally() {
    // Save/restore pattern: const r = M; try { mutate M } finally { M = r; }
    // Must NOT inline because M is mutated inside the try block.
    let input = r#"
const M = initial;
const r = M;
try {
    M = newValue;
} finally {
    M = r;
}
"#;
    let output = apply_pipeline(input);
    // r must be preserved — inlining would produce M = M (self-assignment)
    insta::assert_snapshot!(output);
}

#[test]
fn inline_when_source_mutated_only_before_capture() {
    let input = r#"
let e = first;
e = second;
const u = e;
console.log(u);
"#;
    let expected = r#"
let e = first;
e = second;
console.log(e);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn exported_builtin_alias_declaration_is_kept() {
    // `export { o }` names the alias binding. Inlining the uses is fine, but
    // removing the declaration leaves the export specifier dangling and the
    // module fails to link.
    let input = r#"
const o = Object.create;
const d = Object.defineProperty;
function f(q) {
    return d(o(q), "x", { value: 1 });
}
export { o, f };
"#;
    let output = apply(input);
    assert!(
        output.contains("const o = Object.create"),
        "exported alias declaration must survive, got:\n{output}"
    );
    assert!(
        !output.contains("const d ="),
        "non-exported alias should still be inlined, got:\n{output}"
    );
    assert!(output.contains("export { o, f }"), "{output}");
}

#[test]
fn exported_builtin_alias_declaration_is_kept_through_pipeline() {
    let input = r#"
var o = Object.create;
function f(q) {
    return o(q);
}
export { o, f };
"#;
    // SmartRename may respell the binding; the export must still name a
    // declared binding and the module must validate as a graph.
    let output = apply_pipeline(input);
    assert!(
        output.contains("= Object.create;"),
        "exported alias declaration must survive, got:\n{output}"
    );
    assert!(output.contains("as o, f }"), "{output}");
    let findings = validate_output_modules(&[("input.js".to_string(), output)]);
    assert!(findings.is_empty(), "{findings:#?}");
}

#[test]
fn temp_read_in_a_computed_object_key_counts_as_a_use() {
    // The computed key is the second read of `t`; the declaration must not be
    // removed on the strength of the first one alone.
    let input = r#"
function read(foo) {
    const t = foo;
    use(t.value);
    return { [t.key]: 1 };
}
"#;
    let output = apply(input);
    assert!(
        !output.contains("[t.key]") || output.contains("const t = foo"),
        "{output}"
    );
    assert!(
        output.contains("[foo.key]: 1") || output.contains("const t = foo"),
        "{output}"
    );
}

#[test]
fn single_read_temp_in_a_computed_object_key_is_inlined() {
    let input = r#"
function read(foo) {
    const t = foo;
    return { [t.key]: 1 };
}
"#;
    let expected = r#"
function read(foo) {
    return {
        [foo.key]: 1
    };
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn generated_alias_chain_inlines_to_its_source() {
    // `$` is replaced by its init `x`, and `x` by `D`; the replacement for `$`
    // must already be `D`, or the removed middle link is left behind.
    let input = r#"
function factory(l) {
    var D = function() {};
    D.foo = 1;
    const x = D;
    const $ = x;
    l.default = $;
}
"#;
    let output = apply(input);
    assert!(output.contains("l.default = D;"), "{output}");
    assert!(!output.contains("const x"), "{output}");
    assert!(!output.contains("const $"), "{output}");
}

#[test]
fn generated_alias_chain_preserves_shadowed_source_at_final_use() {
    let input = r#"
function f(D) {
    const x = D;
    const y = x;
    { let D = 2; console.log(y, D); }
}
"#;
    let expected = r#"
function f(D) {
    const y = D;
    { let D = 2; console.log(y, D); }
}
"#;
    assert_eq_normalized(&apply(input), expected);
    assert_eq_normalized(&apply_pipeline(input), expected);
}

#[test]
fn longer_alias_chain_preserves_shadowed_source_at_final_use() {
    let input = r#"
function f(D) {
    const x = D;
    const y = x;
    const z = y;
    { let D = 2; console.log(z, D); }
}
"#;
    let expected = r#"
function f(D) {
    const z = D;
    { let D = 2; console.log(z, D); }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn exported_generated_alias_declaration_is_kept() {
    // `export { qo as Text }` is a use the statement-run analysis cannot see.
    // Inlining the one visible use is fine; the declaration must stay.
    let input = r#"
const Uo = create();
const qo = Uo;
const Yo = uo(qo);
export { qo as Text, Yo };
"#;
    let output = apply(input);
    assert!(output.contains("const qo = Uo"), "{output}");
    assert!(output.contains("export { qo as Text, Yo }"), "{output}");
}

#[test]
fn generated_alias_used_in_a_later_statement_run_is_kept() {
    // The `import` splits the module body into two statement runs. The alias
    // has one use in its own run and another in the function declared after
    // the import; inlining it would leave that later use dangling.
    let input = r#"
const To = create();
const Ko1 = To;
const Po = uo(Ko1);
import x from "./x.js";
function View() {
  return render(Ko1, x);
}
export { Po, View };
"#;
    let output = apply(input);
    assert!(output.contains("const Ko1 = To"), "{output}");
    assert!(output.contains("render(Ko1, x)"), "{output}");
}

#[test]
fn alias_used_as_a_jsx_tag_keeps_its_declaration() {
    // The temp inliner rewrites expression positions; a JSX tag name is not
    // one. Counting the tag as the single use and then removing the
    // declaration leaves `<I/>` naming nothing.
    let input = r#"
function View({ TypographyComponent, rest }) {
  if (TypographyComponent) {
    const I = TypographyComponent;
    return <I Component="div" {...rest}/>;
  }
  return null;
}
"#;
    let output = apply(input);
    assert!(output.contains("const I = TypographyComponent"), "{output}");
    assert!(output.contains("<I Component"), "{output}");
}

#[test]
fn no_builtin_alias_inline_when_module_has_dynamic_scope() {
    for hazard in ["eval(code);", "with (scope) { observe(); }"] {
        let input = format!("const e = Object.freeze;\n{hazard}\nuse(e(value));\nuse(e(other));\n");
        assert_eq_normalized(&apply(&input), &input);
    }
}

#[test]
fn no_builtin_alias_inline_inside_a_with_body() {
    // The statement-list pass sees only the `with` body, where the enclosing
    // `with` is invisible; the module-wide hazard has to reach it. Inlining
    // here would read `Object` from the `with` object once per use instead of
    // once at the alias.
    let input = r#"
with ({ get Object() { log('lookup'); return globalThis.Object; } }) {
    const freeze = Object.freeze;
    log(freeze({}));
    log(freeze({}));
}
"#;
    assert_eq_normalized(&apply(input), input);
    assert_eq_normalized(&apply_pipeline(input), input);
}

#[test]
fn no_builtin_alias_inline_in_function_body_when_module_has_direct_eval() {
    // A sloppy direct eval at module level can declare `Object` in the scope
    // the function body resolves against; the body's own scan cannot see it.
    let input = r#"
eval(code);
function run() {
    const freeze = Object.freeze;
    return [freeze({}), freeze({})];
}
"#;
    assert_eq_normalized(&apply(input), input);
}

// Grouping the reads of a temp into one destructuring leaves the temp with a
// single use; the same run inlines it, and the destructuring then reaches the
// parameter it reads.
#[test]
fn temp_made_single_use_by_grouping_is_inlined() {
    let input = r#"
function f(e) {
  const t = e;
  const r = t.first;
  const s = t.second;
  return r(s);
}
"#;
    let expected = r#"
function f(e) {
  const { first: r, second: s } = e;
  return r(s);
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn defaulted_param_read_through_temp_folds_in_one_pipeline_run() {
    let input = r#"
export function f(e) {
  var t = void 0 === e ? {} : e, r = t.first, s = t.second;
  return r(s);
}
"#;
    let expected = r#"
export function f({ first, second } = {}) {
    return first(second);
}
"#;
    assert_eq_normalized(&common::render(input), expected);
}
