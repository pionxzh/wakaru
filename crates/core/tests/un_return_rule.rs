mod common;

use common::{assert_eq_normalized, render, render_rule};
use wakaru_core::rules::UnReturn;

fn apply(input: &str) -> String {
    render_rule(input, UnReturn::new)
}

#[test]
fn transforms_return_void_expr_to_expression_statement() {
    // Reused from packages/unminify/src/transformations/__tests__/un-return.spec.ts
    let input = r#"
function foo() {
  return void a()
}
"#;
    let expected = r#"
function foo() {
  a();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn removes_redundant_tail_return() {
    // Reused from packages/unminify/src/transformations/__tests__/un-return.spec.ts
    let input = r#"
function foo() {
  const a = 1
  return undefined
}

const bar = () => {
  const a = 1
  if (a) return void 0
  return void 0
}
"#;
    let expected = r#"
function foo() {
  const a = 1;
}

const bar = ()=>{
  const a = 1;
  if (a) return void 0;
};
"#;

    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn preserves_tail_return_of_shadowed_undefined() {
    let input = r#"
function fromParam(undefined) {
  return undefined;
}
function fromLocal(value) {
  const undefined = value;
  return undefined;
}
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn preserves_value_bearing_returns_in_async_generators() {
    let input = r#"
async function* bare() {
  return;
}
async function* explicitUndefined() {
  return undefined;
}
async function* explicitVoid() {
  return void 0;
}
async function* explicitEffect() {
  return void sideEffect();
}
"#;
    let expected = r#"
async function* bare() {}
async function* explicitUndefined() {
  return undefined;
}
async function* explicitVoid() {
  return void 0;
}
async function* explicitEffect() {
  return void sideEffect();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn does_not_transform_non_tail_returns() {
    // Reused from packages/unminify/src/transformations/__tests__/un-return.spec.ts
    let input = r#"
function foo() {
  const count = 5;
  while (count--) {
    return void 0;
  }

  for (let i = 0; i < 10; i++) {
    return void foo();
  }
}
"#;
    let expected = r#"
function foo() {
  const count = 5;
  while (count--) {
    return void 0;
  }

  for(let i = 0; i < 10; i++){
    return void foo();
  }
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn keeps_tail_return_undefined_when_eval_can_rebind_it() {
    let input = r#"
function f(s) {
    eval(s);
    g();
    return undefined;
}
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn keeps_tail_return_undefined_in_module_with_with_statement() {
    let input = r#"
function h() {
    with (o) {
        return function() {
            g();
            return undefined;
        };
    }
}
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn drops_tail_return_void_0_when_module_has_direct_eval() {
    // `void 0` cannot be rebound, so a module that never names `undefined`
    // keeps the rewrite.
    let input = r#"
function f(s) {
    eval(s);
    g();
    return void 0;
}
"#;
    let expected = r#"
function f(s) {
    eval(s);
    g();
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn drops_tail_return_undefined_when_known_eval_source_does_not_name_it() {
    let input = r#"
function f() {
    eval("g()");
    return undefined;
}
"#;
    let expected = r#"
function f() {
    eval("g()");
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn trailing_return_void_of_a_short_circuit_becomes_an_if_in_the_pipeline() {
    // UnReturn leaves `(a && b())` as the statement; the late conditional
    // pass converts it in the same run.
    let input = r#"
export function f(x, d) {
  if (x) return void (d.v = 1);
  k(d);
  return void (false === d.w && (delete d.w, m(d)));
}
"#;
    let expected = r#"
export function f(x, d) {
  if (x) {
    return void (d.v = 1);
  }
  k(d);
  if (d.w === false) {
    delete d.w;
    m(d);
  }
}
"#;
    assert_eq_normalized(&render(input), expected);
}
