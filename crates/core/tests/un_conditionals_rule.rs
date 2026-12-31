use crate::common::{self, assert_eq_normalized, inspect_rule_output, render, render_rule};
use swc_core::ecma::ast::IfStmt;
use swc_core::ecma::visit::{Visit, VisitWith};
use wakaru_core::rules::{
    UnConditionals, UnConditionalsAssignmentOnly, UnConditionalsExprStmtOnly,
};

fn apply(input: &str) -> String {
    render_rule(input, UnConditionals::new)
}

fn apply_nested(input: &str) -> String {
    render_rule(input, UnConditionals::with_nested_actions)
}

fn apply_assignment_only(input: &str) -> String {
    render_rule(input, UnConditionalsAssignmentOnly::new)
}

fn apply_expr_stmt_only(input: &str) -> String {
    render_rule(input, |_| UnConditionalsExprStmtOnly)
}

#[test]
fn simple_ternary_to_if_else() {
    let input = r#"
x ? a() : b()
"#;
    let expected = r#"
if (x) {
  a();
} else {
  b();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn ternary_not_at_top_level_stays() {
    let input = r#"
obj[foo] = cond ? 10 : 20;
cond ? obj[bar] = 10 : obj[bar] = 20;
"#;
    let expected = r#"
obj[foo] = cond ? 10 : 20;

if (cond) {
  obj[bar] = 10;
} else {
  obj[bar] = 20;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn logical_and_or_converted_nullish_stays() {
    let input = r#"
x && a();
x || b();
x ?? c();

!x && a();
!x || b();
!x ?? c();
"#;
    let expected = r#"
if (x) {
  a();
}

if (!x) {
  b();
}

x ?? c();

if (!x) {
  a();
}

if (x) {
  b();
}

!x ?? c();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn assignment_only_converts_short_circuit_assignments_without_call_statements() {
    let input = r#"
x && call();
x || call();
x && (value = null);
x || (value = 1);
x && (a = 1, b = 2);
x && (call(), value = 3);
"#;
    let expected = r#"
x && call();
x || call();

if (x) {
  value = null;
}

if (!x) {
  value = 1;
}

if (x) {
  a = 1;
  b = 2;
}

x && (call(), value = 3);
"#;
    let output = apply_assignment_only(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn expr_stmt_only_converts_standalone_ternary_but_not_returns_or_logicals() {
    let input = r#"
condition ? (changed = true, notify()) : (changed = true, count++, count && (state = next));
flag && call();
function choose() {
  return condition ? first() : second();
}
"#;
    let expected = r#"
if (condition) {
  changed = true;
  notify();
} else {
  changed = true;
  count++;
  if (count) {
    state = next;
  }
}

flag && call();

function choose() {
  return condition ? first() : second();
}
"#;
    let output = apply_expr_stmt_only(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn nested_ternary_to_else_if_chain() {
    let input = r#"
a ? b() : c ? d() : e() ? g ? h() : i() : j()
"#;
    let expected = r#"
if (a) {
  b();
} else if (c) {
  d();
} else if (e()) {
  if (g) {
    h();
  } else {
    i();
  }
} else {
  j();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn return_ternary_split_into_if_return_chain() {
    let input = r#"
function fn() {
  return 2 == e ? foo() : 3 == f ? bar() : 4 == g ? baz() : fail(e)
}
"#;
    let expected = r#"
function fn() {
  if (2 == e) {
    return foo();
  }

  if (3 == f) {
    return bar();
  }

  if (4 == g) {
    return baz();
  }

  return fail(e);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn strict_return_ternary_chain_to_switch() {
    let input = r#"
function fn(kind) {
  return kind === "bar" ? bar() : kind === "baz" ? baz() : kind === "qux" ? qux() : quux();
}
"#;
    let expected = r#"
function fn(kind) {
  switch (kind) {
    case "bar":
      return bar();
    case "baz":
      return baz();
    case "qux":
      return qux();
    default:
      return quux();
  }
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn strict_statement_ternary_chain_to_switch() {
    let input = r#"
kind === "bar" ? bar() : kind === "baz" ? baz() : kind === "qux" ? qux() : quux();
"#;
    let expected = r#"
switch (kind) {
  case "bar":
    bar();
    break;
  case "baz":
    baz();
    break;
  case "qux":
    qux();
    break;
  default:
    quux();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn switch_case_sequence_body_expands_without_block_wrapper() {
    let input = r#"
kind === "bar" ? (console.log(1), alert(2)) : kind === "baz" ? baz() : quux();
"#;
    let expected = r#"
switch (kind) {
  case "bar":
    console.log(1);
    alert(2);
    break;
  case "baz":
    baz();
    break;
  default:
    quux();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn switch_case_body_expands_nested_ternary() {
    let input = r#"
kind === "bar" ? (flag ? bar() : baz()) : kind === "qux" ? qux() : quux();
"#;
    let expected = r#"
switch (kind) {
  case "bar":
    if (flag) {
      bar();
    } else {
      baz();
    }
    break;
  case "qux":
    qux();
    break;
  default:
    quux();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn strict_literal_left_ternary_chain_to_switch() {
    let input = r#"
function fn(kind) {
  return "bar" === kind ? bar() : "baz" === kind ? baz() : quux();
}
"#;
    let expected = r#"
function fn(kind) {
  switch (kind) {
    case "bar":
      return bar();
    case "baz":
      return baz();
    default:
      return quux();
  }
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn strict_signed_numeric_return_chain_to_switch() {
    // Produced by Terser, SWC, and esbuild from a switch with a negative case.
    let input = r#"
function fn(code) {
  return -1 === code ? negative() : code === 0 ? zero() : code === +2 ? two() : other();
}
"#;
    let expected = r#"
function fn(code) {
  switch (code) {
    case -1:
      return negative();
    case 0:
      return zero();
    case +2:
      return two();
    default:
      return other();
  }
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn unary_non_numeric_case_chain_stays_if_return_chain() {
    let input = r#"
function fn(kind) {
  return kind === -value ? negative() : kind === 0 ? zero() : other();
}
"#;
    let expected = r#"
function fn(kind) {
  if (kind === -value) {
    return negative();
  }

  if (kind === 0) {
    return zero();
  }

  return other();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn loose_equality_ternary_chain_stays_if_return_chain() {
    let input = r#"
function fn(kind) {
  return kind == "bar" ? bar() : kind == "baz" ? baz() : quux();
}
"#;
    let expected = r#"
function fn(kind) {
  if (kind == "bar") {
    return bar();
  }

  if (kind == "baz") {
    return baz();
  }

  return quux();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn member_discriminant_ternary_chain_stays_if_return_chain() {
    let input = r#"
function fn(obj) {
  return obj.kind === "bar" ? bar() : obj.kind === "baz" ? baz() : quux();
}
"#;
    let expected = r#"
function fn(obj) {
  if (obj.kind === "bar") {
    return bar();
  }

  if (obj.kind === "baz") {
    return baz();
  }

  return quux();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn mixed_discriminant_ternary_chain_stays_if_return_chain() {
    let input = r#"
function fn(kind, other) {
  return kind === "bar" ? bar() : other === "baz" ? baz() : quux();
}
"#;
    let expected = r#"
function fn(kind, other) {
  if (kind === "bar") {
    return bar();
  }

  if (other === "baz") {
    return baz();
  }

  return quux();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn return_simple_ternary_split() {
    let input = r#"
function fn() {
  return a ? b() : c ? d() : e()
}
"#;
    let expected = r#"
function fn() {
  if (a) {
    return b();
  }

  if (c) {
    return d();
  }

  return e();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn return_nested_consequent_ternary_split() {
    let input = r#"
function fn(match, Component, props, render, children) {
  return Component ? match ? createElement(Component, props) : null : render ? match ? render(props) : null : children;
}
"#;
    let expected = r#"
function fn(match, Component, props, render, children) {
  if (Component) {
    if (match) {
      return createElement(Component, props);
    }

    return null;
  }

  if (render) {
    if (match) {
      return render(props);
    }

    return null;
  }

  return children;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn ternary_with_sequence_branches_converted() {
    // cond ? (a(), b()) : (c(), d()) → if (cond) { a(); b(); } else { c(); d(); }
    // Common webpack pattern for conditional side-effect blocks
    let input = r#"
arguments.length > 1 ? (check(a), check(b)) : (check(c), x = 0);
"#;
    let expected = r#"
if (arguments.length > 1) {
    check(a);
    check(b);
} else {
    check(c);
    x = 0;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn sequence_branch_conditionals_are_converted_recursively() {
    let input = r#"
a ? (b ? c() : d || (e(), f = 5), g()) : h();
"#;
    let expected = r#"
if (a) {
  if (b) {
    c();
  } else if (!d) {
    e();
    f = 5;
  }
  g();
} else {
  h();
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

/// The input text each `if` statement's span starts at, in source order.
fn if_span_starts(input: &str) -> Vec<Option<String>> {
    struct Ifs(Vec<swc_core::common::Span>);
    impl Visit for Ifs {
        fn visit_if_stmt(&mut self, node: &IfStmt) {
            self.0.push(node.span);
            node.visit_children_with(self);
        }
    }
    inspect_rule_output(input, UnConditionals::new, |module, text| {
        let mut ifs = Ifs(Vec::new());
        module.visit_with(&mut ifs);
        ifs.0
            .into_iter()
            .map(|span| {
                text.starting_at(span)
                    .map(|rest| rest.chars().take(8).collect())
            })
            .collect()
    })
}

#[test]
fn else_if_from_a_logical_alternate_keeps_its_input_span() {
    assert_eq!(
        if_span_starts("x ? a() : y && b(); z ? c() : w || d();"),
        [
            Some("x ? a() ".to_string()),
            Some("y && b()".to_string()),
            Some("z ? c() ".to_string()),
            Some("w || d()".to_string()),
        ]
    );
}

#[test]
fn split_return_ternary_ifs_keep_their_ternary_spans() {
    assert_eq!(
        if_span_starts("function f() { return a ? 1 : b ? 2 : 3; }"),
        [Some("a ? 1 : ".to_string()), Some("b ? 2 : ".to_string())]
    );
}

#[test]
fn negates_equality_by_flipping_the_operator() {
    let input = r#"
a == null || a.m();
b === c || f();
d != e || g();
h !== i || k();
j < l || m();
"#;
    let expected = r#"
if (a != null) {
    a.m();
}
if (b !== c) {
    f();
}
if (d == e) {
    g();
}
if (h === i) {
    k();
}
if (!(j < l)) {
    m();
}
"#;

    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn converts_logical_statements_with_nested_actions() {
    let input = r#"
r && (c ? f() : g());
a && (b && f(), c);
a && delete o[k];
a && i++;
a && b?.();
x ? a && f() : b || g();
"#;
    let expected = r#"
if (r) {
    if (c) {
        f();
    } else {
        g();
    }
}
if (a) {
    if (b) {
        f();
    }
    c;
}
if (a) {
    delete o[k];
}
if (a) {
    i++;
}
if (a) {
    b?.();
}
if (x) {
    if (a) {
        f();
    }
} else if (!b) {
    g();
}
"#;

    let output = apply_nested(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn keeps_logical_statements_without_nested_actions() {
    let input = r#"
v && (w ? 1 : 2);
a && (f() || b);
a && b?.c;
"#;
    let expected = r#"
v && (w ? 1 : 2);
a && (f() || b);
a && b?.c;
"#;

    let output = apply_nested(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn default_pass_leaves_nested_actions_for_the_cleanup_pass() {
    // Class and helper recovery match inlined helpers in expression form, so
    // only the nested-actions pass rewrites them.
    let input = r#"
t && (Object.setPrototypeOf ? Object.setPrototypeOf(e, t) : e.__proto__ = t);
a && delete o[k];
"#;
    let expected = r#"
t && (Object.setPrototypeOf ? Object.setPrototypeOf(e, t) : e.__proto__ = t);
if (a) {
    delete o[k];
}
"#;

    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn return_ternary_splits_sequence_branches() {
    let input = r#"
function f() {
  return c ? (a(), 1) : (b(), x && y(), 2);
}
"#;
    let expected = r#"
function f() {
  if (c) {
    a();
    return 1;
  }
  b();
  if (x) {
    y();
  }
  return 2;
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn return_ternary_chain_and_switch_split_sequence_branches() {
    let input = r#"
function f() {
  return p ? (a(), 1) : q ? (b(), 2) : 3;
}
function g() {
  return k === "a" ? (a(), 1) : k === "b" ? (b(), 2) : (c(), 3);
}
"#;
    let expected = r#"
function f() {
  if (p) {
    a();
    return 1;
  }
  if (q) {
    b();
    return 2;
  }
  return 3;
}
function g() {
  switch (k) {
    case "a":
      a();
      return 1;
    case "b":
      b();
      return 2;
    default:
      c();
      return 3;
  }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn nested_pass_converts_split_off_nested_actions() {
    let input = r#"
function f() {
  return c ? (x && (p ? g() : h()), 1) : 2;
}
"#;
    let expected = r#"
function f() {
  if (c) {
    if (x) {
      if (p) {
        g();
      } else {
        h();
      }
    }
    return 1;
  }
  return 2;
}
"#;
    assert_eq_normalized(&apply_nested(input), expected);
}

#[test]
fn built_blocks_split_member_assignment_on_an_assigned_object() {
    let input = r#"
done ? tag = 17 : ((node = create()).tag = 2, attach(node));
"#;
    let expected = r#"
if (done) {
  tag = 17;
} else {
  node = create();
  node.tag = 2;
  attach(node);
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn built_blocks_keep_member_assignment_in_a_module_with_with() {
    // Splitting re-reads `node`, which a `with` object's accessor can observe.
    let input = r#"
with (scope) {}
done ? tag = 17 : ((node = create()).tag = 2, attach(node));
"#;
    let expected = r#"
with (scope) {}
if (done) {
  tag = 17;
} else {
  (node = create()).tag = 2;
  attach(node);
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn built_blocks_split_chained_assignments() {
    // UnAssignmentMerging has already run, so a chain the rule would split
    // stays chained unless the built block splits it.
    let input = r#"
let a;
let b;
done ? a = b = 0 : ready && (a = b = undefined, use(a));
"#;
    let expected = r#"
let a;
let b;
if (done) {
  b = 0;
  a = 0;
} else if (ready) {
  b = undefined;
  a = undefined;
  use(a);
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn built_blocks_keep_chains_the_merging_rule_keeps() {
    // A member target outside the CommonJS roots keeps its chain, and a
    // module with `with` keeps every chain, as UnAssignmentMerging does.
    let input = r#"
let a;
done && (obj.x = a = 1, use(a));
"#;
    let expected = r#"
let a;
if (done) {
  obj.x = a = 1;
  use(a);
}
"#;
    assert_eq_normalized(&apply(input), expected);

    let input = r#"
with (scope) {}
let a;
let b;
done && (a = b = 1, use(a));
"#;
    let expected = r#"
with (scope) {}
let a;
let b;
if (done) {
  a = b = 1;
  use(a);
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn assignment_only_blocks_split_chained_assignments() {
    let input = r#"
let a;
let b;
x && (a = b = 0);
x || (a = b = 1, c = 2);
"#;
    let expected = r#"
let a;
let b;
if (x) {
  b = 0;
  a = 0;
}
if (!x) {
  b = 1;
  a = 1;
  c = 2;
}
"#;
    assert_eq_normalized(&apply_assignment_only(input), expected);

    let input = r#"
with (scope) {}
let a;
let b;
x && (a = b = 0);
"#;
    let expected = r#"
with (scope) {}
let a;
let b;
if (x) {
  a = b = 0;
}
"#;
    assert_eq_normalized(&apply_assignment_only(input), expected);
}

#[test]
fn sequence_test_prefix_moves_before_the_built_if() {
    let input = r#"
(p && list.push("x"), list.length) && use(list);
(reset(), ready) || wait();
(log(), flag) ? on() : off();
"#;
    let expected = r#"
if (p) {
  list.push("x");
}
if (list.length) {
  use(list);
}
reset();
if (!ready) {
  wait();
}
log();
if (flag) {
  on();
} else {
  off();
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn return_ternary_branch_ending_in_a_ternary_splits_again() {
    let input = r#"
function f() {
  return hook ? got : (c = el.value, typeof c === "string" ? c.trim() : c ?? "");
}
"#;
    let expected = r#"
function f() {
  if (hook) {
    return got;
  }
  c = el.value;
  if (typeof c === "string") {
    return c.trim();
  }
  return c ?? "";
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn parenthesized_statement_expression_converts() {
    let input = r#"
(d.v === false && (delete d.v, reset(d)));
(ready || wait());
(plain, value);
"#;
    let expected = r#"
if (d.v === false) {
  delete d.v;
  reset(d);
}
if (!ready) {
  wait();
}
plain, value;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn built_statement_drops_discarded_iife_prefix() {
    // A branch or sequence element becomes a statement whose value is
    // discarded, so `!` and `void` on an IIFE do nothing. `+` runs ToNumber
    // and stays; a `!` on a plain call is not an IIFE prefix.
    let input = r#"
x ? (!function() { a(); }(), b()) : void function() { c(); }();
y && (+function() { d(); }(), !e(), f());
"#;
    let expected = r#"
if (x) {
  (function() { a(); })();
  b();
} else {
  (function() { c(); })();
}
if (y) {
  +function() { d(); }();
  !e();
  f();
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn pipeline_nested_branch_iife_statement_loses_bang_prefix() {
    // The late nested-action pass builds this statement after both UnIife
    // passes, so it has to drop the discarded `!` itself.
    let input = r#"
export function run(a, b, c, d) {
  a == b && (c ? (!function(e, t) { t.x = e.y; }(d, b), check(b) && done()) : fail());
}
"#;
    let output = render(input);
    assert!(!output.contains("!("), "{output}");
    assert!(output.contains("((e, t)=>{"), "{output}");
}

#[test]
fn built_if_drops_double_negation() {
    let input = r#"
!!(flags & 4) && run();
!!!ready || wait();
mode ? !!(bits & 2) && (start(), stop()) : idle();
"#;
    let expected = r#"
if (flags & 4) {
  run();
}
if (ready) {
  wait();
}
if (mode) {
  if (bits & 2) {
    start();
    stop();
  }
} else {
  idle();
}
"#;
    assert_eq_normalized(&apply_nested(input), expected);
}

#[test]
fn assignment_only_if_drops_double_negation() {
    let input = "!!state.flag && (count = 1);";
    let expected = "if (state.flag) { count = 1; }";
    assert_eq_normalized(&apply_assignment_only(input), expected);
}

#[test]
fn pipeline_short_circuit_to_if_drops_double_negation() {
    let input = r#"
export function step(value, next) {
  !!(3 & value) && next();
}
"#;
    let output = common::render(input);
    assert!(output.contains("if (3 & value)"), "{output}");
    assert!(!output.contains("!!"), "{output}");
}

#[test]
fn return_ternary_with_simple_branches_stays_concise() {
    let input = r#"
function pick(alpha) {
  return alpha ? first : second.value;
}
function flag(alpha, beta) {
  return !alpha[beta] ? -1 : typeof beta;
}
function lookup(alpha) {
  return check(alpha) ? this.first : alpha?.second;
}
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn return_ternary_nested_alternate_chain_still_splits() {
    let input = r#"
function pick(alpha, beta) {
  return alpha ? first : beta ? second : third;
}
"#;
    let expected = r#"
function pick(alpha, beta) {
  if (alpha) {
    return first;
  }
  if (beta) {
    return second;
  }
  return third;
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn return_ternary_splits_outer_level_and_keeps_concise_consequent() {
    let input = r#"
function inner(alpha, beta) {
  return alpha ? beta ? first : second : third;
}
function call(alpha, beta) {
  return alpha ? (beta ? first : second.value) : compute(alpha);
}
function tail(alpha, beta) {
  return alpha ? beta ? 1 : 2 : void 0;
}
function chain(alpha, beta, gamma) {
  return alpha ? first : beta ? gamma ? second : third : fourth;
}
"#;
    let expected = r#"
function inner(alpha, beta) {
  if (alpha) {
    return beta ? first : second;
  }
  return third;
}
function call(alpha, beta) {
  if (alpha) {
    return beta ? first : second.value;
  }
  return compute(alpha);
}
function tail(alpha, beta) {
  if (alpha) {
    return beta ? 1 : 2;
  }
  return void 0;
}
function chain(alpha, beta, gamma) {
  if (alpha) {
    return first;
  }
  if (beta) {
    return gamma ? second : third;
  }
  return fourth;
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn return_ternary_with_consequent_that_is_not_concise_splits_fully() {
    let input = r#"
function call(alpha, beta) {
  return alpha ? beta ? first() : second : third;
}
function deeper(alpha, beta, gamma) {
  return alpha ? beta ? first : gamma ? second : third : fourth;
}
function tail(alpha, beta) {
  return alpha ? beta ? first : void 0 : second;
}
"#;
    let expected = r#"
function call(alpha, beta) {
  if (alpha) {
    if (beta) {
      return first();
    }
    return second;
  }
  return third;
}
function deeper(alpha, beta, gamma) {
  if (alpha) {
    if (beta) {
      return first;
    }
    if (gamma) {
      return second;
    }
    return third;
  }
  return fourth;
}
function tail(alpha, beta) {
  if (alpha) {
    if (beta) {
      return first;
    }
    return void 0;
  }
  return second;
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn pipeline_splits_outer_level_of_consequent_ternary() {
    let input = r#"
export function pick(alpha, beta) {
  return alpha ? beta ? 1 : 2 : 3;
}
export const choose = (alpha, beta) => alpha ? (beta ? first : second) : third;
export function tail(alpha, beta) {
  return alpha ? beta ? first : second : void 0;
}
"#;
    let expected = r#"
export function pick(alpha, beta) {
  if (alpha) {
    return beta ? 1 : 2;
  }
  return 3;
}
export const choose = (alpha, beta) => {
  if (alpha) {
    return beta ? first : second;
  }
  return third;
};
export function tail(alpha, beta) {
  if (alpha) {
    return beta ? first : second;
  }
}
"#;
    assert_eq_normalized(&common::render(input), expected);
}

#[test]
fn return_ternary_with_action_branch_or_effectful_test_still_splits() {
    let input = r#"
function call(alpha) {
  return alpha ? first() : second;
}
function assign(alpha) {
  return alpha ? (beta = first) : second;
}
function test(alpha) {
  return (alpha = next()) ? first : second;
}
function nested(alpha, beta) {
  return (alpha ? beta : first) ? second : third;
}
"#;
    let expected = r#"
function call(alpha) {
  if (alpha) {
    return first();
  }
  return second;
}
function assign(alpha) {
  if (alpha) {
    return beta = first;
  }
  return second;
}
function test(alpha) {
  if (alpha = next()) {
    return first;
  }
  return second;
}
function nested(alpha, beta) {
  if (alpha ? beta : first) {
    return second;
  }
  return third;
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn return_ternary_with_one_binary_operator_per_branch_stays_concise() {
    let input = r#"
function compare(alpha, beta) {
  return alpha.rank === beta.rank ? alpha.pos - beta.pos : alpha.rank - beta.rank;
}
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn return_ternary_with_deeper_binary_branch_still_splits() {
    let input = r#"
function total(alpha) {
  return alpha ? first + second + third : count(alpha) - 1;
}
"#;
    let expected = r#"
function total(alpha) {
  if (alpha) {
    return first + second + third;
  }
  return count(alpha) - 1;
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn pipeline_keeps_simple_return_ternaries_concise() {
    let input = r#"
list.sort(function (alpha, beta) {
  return alpha.rank === beta.rank ? alpha.pos - beta.pos : alpha.rank - beta.rank;
});
export function pick(alpha) {
  return alpha ? 1 : 2;
}
export const choose = (alpha) => alpha ? first : second;
"#;
    let expected = r#"
list.sort((alpha, beta) => alpha.rank === beta.rank ? alpha.pos - beta.pos : alpha.rank - beta.rank);
export function pick(alpha) {
  return alpha ? 1 : 2;
}
export const choose = (alpha) => alpha ? first : second;
"#;
    assert_eq_normalized(&common::render(input), expected);
}

#[test]
fn return_ternary_with_undefined_alternate_or_function_test_still_splits() {
    let input = r#"
function tail(alpha) {
  return alpha ? first : void 0;
}
function head(alpha) {
  return alpha ? undefined : first;
}
function inline(alpha) {
  return (() => alpha)() ? first : second;
}
"#;
    let expected = r#"
function tail(alpha) {
  if (alpha) {
    return first;
  }
  return void 0;
}
function head(alpha) {
  return alpha ? undefined : first;
}
function inline(alpha) {
  if ((() => alpha)()) {
    return first;
  }
  return second;
}
"#;
    assert_eq_normalized(&apply(input), expected);
}
