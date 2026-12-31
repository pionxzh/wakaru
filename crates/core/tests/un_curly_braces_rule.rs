use crate::common::{assert_eq_normalized, render_rule};
use wakaru_core::rules::UnCurlyBraces;

fn apply(input: &str) -> String {
    render_rule(input, |_| UnCurlyBraces)
}

#[test]
fn wraps_if_body_in_block() {
    // Reused from packages/unminify/src/transformations/__tests__/un-curly-braces.spec.ts
    let input = r#"
if (a) b();
"#;
    let expected = r#"
if (a) {
    b();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn wraps_if_else_bodies_in_blocks() {
    // Reused from packages/unminify/src/transformations/__tests__/un-curly-braces.spec.ts
    let input = r#"
if (a) b();
else c();
"#;
    let expected = r#"
if (a) {
    b();
} else {
    c();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn preserves_else_if_chain_without_extra_wrapping() {
    // Reused from packages/unminify/src/transformations/__tests__/un-curly-braces.spec.ts
    let input = r#"
if (a) b();
else if (c) d();
else e();
"#;
    let expected = r#"
if (a) {
    b();
} else if (c) {
    d();
} else {
    e();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn wraps_for_loop_body_in_block() {
    // Reused from packages/unminify/src/transformations/__tests__/un-curly-braces.spec.ts
    let input = r#"
for (let i = 0; i < 10; i++) doSomething(i);
"#;
    let expected = r#"
for (let i = 0; i < 10; i++) {
    doSomething(i);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn wraps_while_loop_body_in_block() {
    // Reused from packages/unminify/src/transformations/__tests__/un-curly-braces.spec.ts
    let input = r#"
while (x) doSomething();
"#;
    let expected = r#"
while (x) {
    doSomething();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn wraps_do_while_body_in_block() {
    // Reused from packages/unminify/src/transformations/__tests__/un-curly-braces.spec.ts
    let input = r#"
do doSomething(); while (x);
"#;
    let expected = r#"
do {
    doSomething();
} while (x);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn skips_arrow_expr_body_without_sequence() {
    // A simple call expression does not need block normalization — downstream
    // rules have no work to do on the single statement.
    let input = r#"
const fn = () => b();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn wraps_arrow_sequence_body_in_block_with_return() {
    // Sequence expressions need block form so SimplifySequence can split them.
    let input = r#"
const fn = () => (a(), b(), c);
"#;
    let expected = r#"
const fn = () => {
    return a(), b(), c;
};
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn wraps_var_declaration_body() {
    // `var` is function-scoped, so the block declares the same binding; the
    // block form lets later rules split declarators and decide let/const.
    let input = r#"
if (a) var b = 1;
for (;;) var c = f(), d = g(c);
"#;
    let expected = r#"
if (a) {
    var b = 1;
}
for (;;) {
    var c = f(), d = g(c);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn does_not_double_wrap_existing_block() {
    // Reused from packages/unminify/src/transformations/__tests__/un-curly-braces.spec.ts
    let input = r#"
if (a) {
    b();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn keeps_arrow_ternary_body_with_simple_branches() {
    let input = r#"
const pick = (alpha) => alpha ? first : second.value;
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn wraps_arrow_ternary_body_that_unconditionals_splits() {
    let input = r#"
const call = (alpha) => alpha ? first() : second;
const chain = (alpha, beta) => alpha ? first : beta ? second : third;
const inner = (alpha, beta) => alpha ? (beta ? first : second) : third;
"#;
    let expected = r#"
const call = (alpha) => {
    return alpha ? first() : second;
};
const chain = (alpha, beta) => {
    return alpha ? first : beta ? second : third;
};
const inner = (alpha, beta) => {
    return alpha ? beta ? first : second : third;
};
"#;
    assert_eq_normalized(&apply(input), expected);
}
