//! Vnode calls with a single argument, where only the position of the call tells
//! the helpers of a runtime chunk apart.

use super::*;

fn recover_template(render_body: &str) -> String {
    let input = format!(
        r#"
import {{ a, b, c, f, g, k, l, o, r, t, w, x }} from "./vendor-vue.js";
import Box from "./Box.vue";
import Leaf from "./Leaf.vue";
const label = "fixed";
export default {{
  __name: "Page",
  props: {{ view: Object, on: Boolean }},
  setup(props) {{
    return (_ctx, _cache) => {render_body};
  }}
}};
"#
    );
    let output = recover_vue_sfc_source_from_js(&input, VueSfcRecoveryOptions::default())
        .unwrap()
        .unwrap();
    let start = output.find("<template>").expect("template");
    output[start..].to_string()
}

#[test]
fn recovers_dynamic_component_block() {
    assert_eq!(
        recover_template(r#"(o(), c("section", null, [(o(), b(r(props.view)))]))"#),
        "<template>\n  <section>\n    <component :is=\"view\" />\n  </section>\n</template>\n"
    );
}

#[test]
fn recovers_dynamic_component_as_the_returned_block() {
    assert_eq!(
        recover_template("{ o(); return b(r(props.view)); }"),
        "<template>\n  <component :is=\"view\" />\n</template>\n"
    );
}

#[test]
fn recovers_component_as_the_returned_block() {
    assert_eq!(
        recover_template("(o(), b(Leaf))"),
        "<template>\n  <Leaf />\n</template>\n"
    );
}

#[test]
fn recovers_components_without_props_in_a_children_list() {
    assert_eq!(
        recover_template(r#"(o(), c("div", null, [a(Leaf), a(Box)]))"#),
        "<template>\n  <div>\n    <Leaf />\n    <Box />\n  </div>\n</template>\n"
    );
}

#[test]
fn single_argument_block_does_not_hide_later_components() {
    let template = recover_template(
        r#"(o(), c("div", null, [
      (o(), b(r(props.view))),
      (o(), b(r(props.view), { class: "x" }, { default: w(() => [a(Leaf)]), _: 1 })),
      (o(), b(Box, { key: 0 }))
    ]))"#,
    );

    assert!(
        template.contains("<component :is=\"view\" />"),
        "{template}"
    );
    assert!(
        template.contains("<component :is=\"view\" class=\"x\">"),
        "{template}"
    );
    assert!(template.contains("<Leaf />"), "{template}");
    assert!(template.contains("<Box"), "{template}");
    assert!(!template.contains("{{"), "{template}");
}

#[test]
fn keeps_constant_text_beside_an_element() {
    // `createTextVNode(toDisplayString(label))` has no patch flag when the value
    // is constant.
    assert_eq!(
        recover_template(r#"(o(), c("p", null, [g("b", null, "x", -1), x(t(label))]))"#),
        "<template>\n  <p>\n    <b>x</b>\n    {{ label }}\n  </p>\n</template>\n"
    );
}

#[test]
fn keeps_interpolated_text_as_text() {
    assert_eq!(
        recover_template(r#"(o(), c("div", null, [g("i", null, t(props.view), 1), g("p", null, t(label))]))"#),
        "<template>\n  <div>\n    <i>{{ view }}</i>\n    <p>{{ label }}</p>\n  </div>\n</template>\n"
    );
}

#[test]
fn binds_a_slot_prop_to_a_dynamic_component() {
    // The second slot prop reuses the local name of an import.
    let template = recover_template(
        r#"(o(), c("main", null, [
      a(Box, null, { default: w(({ Component }) => [(o(), b(r(Component)))]), _: 1 }),
      a(Box, null, { default: w(({ item: Leaf }) => [(o(), b(r(Leaf)))]), _: 1 })
    ]))"#,
    );

    assert!(
        template.contains("<component :is=\"Component\" />"),
        "{template}"
    );
    assert!(!template.contains("<Leaf"), "{template}");
}

#[test]
fn keeps_a_dynamic_component_name_as_a_static_attribute() {
    assert_eq!(
        recover_template(r#"(o(), b(r("section")))"#),
        "<template>\n  <component is=\"section\" />\n</template>\n"
    );
}

#[test]
fn recovers_a_component_of_the_same_module_behind_unref() {
    let output = recover_vue_sfc_source_from_js(
        r#"
import { a, c, l, o } from "./vendor-vue.js";
import Box from "./Box.vue";
const Inner = { __name: "InnerPanel", props: {} };
export default {
  __name: "Page",
  setup(props) {
    return (_ctx, _cache) => (o(), c("div", null, [
      a(l(Inner)),
      a(Box, { size: "l" }, null, 8, ["size"])
    ]));
  }
};
"#,
        VueSfcRecoveryOptions::default(),
    )
    .unwrap()
    .unwrap();

    assert!(output.contains("<InnerPanel />"), "{output}");
    assert!(output.contains("<Box size=\"l\" />"), "{output}");
}

#[test]
fn a_call_with_props_outweighs_an_earlier_single_argument_call() {
    // `a(l(value))` alone reads as text.
    let template = recover_template(
        r#"(o(), c("div", null, [a(l(props.view)), a(Box, { size: "l" }, null, 8, ["size"])]))"#,
    );

    assert!(template.contains("<Box size=\"l\" />"), "{template}");
}

#[test]
fn keeps_an_inlined_string_constant_as_text() {
    // Terser inlines the constant, which makes `t("fixed")` look like
    // `resolveComponent("fixed")`.
    let template = recover_template(
        r#"(o(), c("div", null, [x(t("fixed")), g("i", null, t(props.view), 1)]))"#,
    );

    assert!(template.contains("fixed"), "{template}");
    assert!(!template.contains("t("), "{template}");
    assert!(template.contains("<i>{{ view }}</i>"), "{template}");
}

#[test]
fn recovers_text_of_a_slot_cached_as_a_whole_list() {
    // Early Vue 3.5 releases cache the list itself and pass text without a flag.
    let template = recover_template(
        r#"(o(), c("div", null, [
      a(Box, null, { tag: w(() => _cache[0] || (_cache[0] = [x("Sale")])), _: 1 })
    ]))"#,
    );

    assert!(
        template.contains("<template v-slot:tag>Sale</template>"),
        "{template}"
    );
}

#[test]
fn binds_an_unnamed_component_object_to_a_dynamic_component() {
    let output = recover_vue_sfc_source_from_js(
        r#"
import { a, c, l, o } from "./vendor-vue.js";
import { draw } from "./draw.js";
const Icon = { render: draw };
export default {
  __name: "Page",
  setup() {
    return (_ctx, _cache) => (o(), c("div", null, [a(l(Icon))]));
  }
};
"#,
        VueSfcRecoveryOptions::default(),
    )
    .unwrap()
    .unwrap();

    assert!(!output.contains("{{"), "{output}");
    assert!(
        output.contains("<Icon />") || output.contains("<component :is=\"Icon\" />"),
        "{output}"
    );
}
