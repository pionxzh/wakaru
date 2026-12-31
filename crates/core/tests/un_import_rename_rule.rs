use crate::common::{assert_eq_normalized, render_rule};
use wakaru_core::{rules::UnImportRename, validate_output_modules};

fn apply(input: &str) -> String {
    render_rule(input, UnImportRename::new)
}

#[test]
fn renames_short_import_alias_to_original() {
    let input = r#"
import { foo as ab } from 'bar';
ab();
"#;
    let expected = r#"
import { foo } from 'bar';
foo();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn renames_multiple_import_aliases() {
    let input = r#"
import { alpha as a, beta as b } from 'mod';
a();
b();
"#;
    let expected = r#"
import { alpha, beta } from 'mod';
alpha();
beta();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn keeps_already_shorthand_import() {
    let input = r#"
import { foo } from 'bar';
foo();
"#;
    let expected = r#"
import { foo } from 'bar';
foo();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn generates_unique_name_on_conflict() {
    // 'foo' is already declared locally — should rename to 'foo_1'
    let input = r#"
import { foo as ab } from 'bar';
const foo = 42;
ab();
"#;
    let expected = r#"
import { foo as foo_1 } from 'bar';
const foo = 42;
foo_1();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn module_scope_for_var_reserves_the_imported_name() {
    let input = r#"
import { i as at } from 'bar';
for (var i = 0; i < items.length; i++) {
  consume(items[i]);
}
at();
"#;
    let expected = r#"
import { i as i_1 } from 'bar';
for (var i = 0; i < items.length; i++) {
  consume(items[i]);
}
i_1();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
    assert_eq!(
        validate_output_modules(&[("entry.js".to_string(), output)]),
        vec![],
        "the loop binding must not become an imported binding"
    );
}

#[test]
fn module_scope_for_in_and_for_of_vars_reserve_imported_names() {
    let input = r#"
import { key as importedKey, value as importedValue } from 'bar';
for (var key in object) {
  consumeKey(key);
}
for (var value of values) {
  consumeValue(value);
}
use(importedKey, importedValue);
"#;
    let expected = r#"
import { key as key_1, value as value_1 } from 'bar';
for (var key in object) {
  consumeKey(key);
}
for (var value of values) {
  consumeValue(value);
}
use(key_1, value_1);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn var_in_top_level_control_flow_reserves_the_imported_name() {
    let input = r#"
import { item as importedItem } from 'bar';
if (enabled) {
  var item = buildItem();
}
use(importedItem, item);
"#;
    let expected = r#"
import { item as item_1 } from 'bar';
if (enabled) {
  var item = buildItem();
}
use(item_1, item);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn nested_function_var_does_not_reserve_a_module_import_name() {
    let input = r#"
import { item as importedItem } from 'bar';
function build() {
  var item = 1;
  return item;
}
use(importedItem, build());
"#;
    let expected = r#"
import { item } from 'bar';
function build() {
  var item = 1;
  return item;
}
use(item, build());
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn unreferenced_block_let_does_not_reserve_a_module_import_name() {
    let input = r#"
import { item as importedItem } from 'bar';
if (enabled) {
  let item = buildItem();
  consume(item);
}
use(importedItem);
"#;
    let expected = r#"
import { item } from 'bar';
if (enabled) {
  let item = buildItem();
  consume(item);
}
use(item);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn keeps_alias_when_imported_name_conflicts_with_default_import() {
    let input = r#"
import a from './module-12.js';
import { a as a_2 } from './module-9.js';
a.a();
a_2.fixed();
"#;
    let expected = r#"
import a from './module-12.js';
import { a as a_1 } from './module-9.js';
a.a();
a_1.fixed();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn keeps_default_and_namespace_imports_unchanged() {
    let input = r#"
import defaultExport from 'mod';
import * as ns from 'mod';
defaultExport();
ns.foo();
"#;
    let expected = r#"
import defaultExport from 'mod';
import * as ns from 'mod';
defaultExport();
ns.foo();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn generates_unique_name_when_target_shadowed_by_nested_scope() {
    // `foo` is not declared at module scope, but a nested function binds it —
    // renaming the import to `foo` would silently shadow references to the
    // import inside that scope. Must pick `foo_1` instead.
    let input = r#"
import { foo as ab } from 'bar';
function outer() {
  const foo = 1;
  return ab();
}
ab();
"#;
    let expected = r#"
import { foo as foo_1 } from 'bar';
function outer() {
  const foo = 1;
  return foo_1();
}
foo_1();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn generates_unique_name_when_target_shadowed_by_nested_function_declaration() {
    let input = r#"
import { shuffle as _shuffle } from 'lodash-es';
export default {
  setup() {
    function shuffle(items) {
      return _shuffle(items);
    }
    return { shuffle };
  }
};
"#;
    let expected = r#"
import { shuffle as shuffle_1 } from 'lodash-es';
export default {
  setup() {
    function shuffle(items) {
      return shuffle_1(items);
    }
    return { shuffle };
  }
};
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn generates_unique_name_when_target_shadowed_by_top_level_block() {
    // A `const foo` inside a module-level `if` block shadows references
    // to the renamed import within that block. The rename must account for
    // top-level block/catch scopes, not just function bodies.
    let input = r#"
import { foo as ab } from 'bar';
if (cond) {
  const foo = 1;
  ab();
}
ab();
"#;
    let expected = r#"
import { foo as foo_1 } from 'bar';
if (cond) {
  const foo = 1;
  foo_1();
}
foo_1();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn generates_unique_name_when_target_shadowed_by_catch_binding() {
    // Same concern for `catch (foo)` at module scope: the catch binding
    // shadows the renamed import inside the handler body.
    let input = r#"
import { foo as ab } from 'bar';
try {
  doThing();
} catch (foo) {
  ab();
}
ab();
"#;
    let expected = r#"
import { foo as foo_1 } from 'bar';
try {
  doThing();
} catch (foo) {
  foo_1();
}
foo_1();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn import_rename_does_not_touch_shadowed_local() {
    let input = r#"
import { foo as ab } from 'bar';
function inner() {
  const ab = 1;
  return ab;
}
ab();
"#;
    let expected = r#"
import { foo } from 'bar';
function inner() {
  const ab = 1;
  return ab;
}
foo();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn keeps_alias_when_imported_name_is_reserved() {
    let input = r#"
import {
  if as if_,
  import as import_,
  let as let_,
  static as static_,
  await as await_,
  arguments as arguments_,
  eval as eval_
} from './module.js';
assert.sameValue(if_, 1);
assert.sameValue(import_, 2);
assert.sameValue(let_, 3);
assert.sameValue(static_, 4);
assert.sameValue(await_, 5);
assert.sameValue(arguments_, 6);
assert.sameValue(eval_, 7);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn avoids_capturing_unresolved_reference_with_imported_name() {
    let input = r#"
import { A as A2 } from './self.js';
try {
  A;
} catch (error) {
  results.push(error.name);
}
export { A2 as B };
"#;
    let expected = r#"
import { A as A_1 } from './self.js';
try {
  A;
} catch (error) {
  results.push(error.name);
}
export { A_1 as B };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn does_not_worsen_alias_suffix() {
    // When the bare name and _1 are both taken, the alias should stay at _1
    // rather than being bumped to _2.
    let input = r#"
import { setTimeout as setTimeout_1 } from 'node:timers/promises';
const setTimeout = ()=>{};
setTimeout_1(100);
setTimeout();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn nested_local_reference_does_not_block_top_level_import_rename() {
    let input = r#"
import { b as b_2 } from './module.js';
b_2("topLeft", "topRight");
function Component() {
  const b = useValue();
  return b;
}
"#;
    let expected = r#"
import { b } from './module.js';
b("topLeft", "topRight");
function Component() {
  const b = useValue();
  return b;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn keeps_capitalized_alias_for_jsx_component_import() {
    // Restoring the lowercase external name would turn the JSX element into
    // an intrinsic-tag reference (`<kb/>` means the string tag "kb", not the
    // component binding), so the capitalized alias must survive.
    let input = r#"
import { kb as Kb } from './dep.js';
export const view = <Kb/>;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn non_ascii_lowercase_import_used_as_jsx_tag_is_still_restored() {
    // JSX transforms treat only ASCII-lowercase-initial names as intrinsic
    // tags (`/^[a-z]/`), so `<σButton/>` references the component binding and
    // restoring the external name is safe.
    let input = r#"
import { σButton as Button_ } from './dep.js';
export const view = <Button_/>;
"#;
    let expected = r#"
import { σButton } from './dep.js';
export const view = <σButton/>;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn still_dealiases_lowercase_import_not_used_as_jsx_tag() {
    let input = r#"
import { kb as Kb } from './dep.js';
export const view = <Widget prop={Kb}/>;
"#;
    let expected = r#"
import { kb } from './dep.js';
export const view = <Widget prop={kb}/>;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn keeps_a_name_a_direct_eval_may_read() {
    for input in [
        r#"import { total as a } from "./x"; export const read = () => eval("a") + a;"#,
        r#"import { total as a } from "./x"; export const read = (code) => eval(code) + a;"#,
    ] {
        assert_eq_normalized(&apply(input), input);
    }
}

#[test]
fn takes_no_name_a_direct_eval_mentions() {
    let input = r#"import { total as a, count as b } from "./x"; use(a, b, eval("typeof total"));"#;
    let expected = r#"import { total as total_1, count } from "./x"; use(total_1, count, eval("typeof total"));"#;
    assert_eq_normalized(&apply(input), expected);
}
