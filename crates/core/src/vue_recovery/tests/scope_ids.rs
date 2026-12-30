//! Components with `<style scoped>`, for which the compiler wraps hoisted vnodes
//! and slots.

use super::*;

fn recover(input: &str) -> String {
    recover_vue_sfc_source_from_js(input, VueSfcRecoveryOptions::default())
        .unwrap()
        .unwrap()
}

/// A component with hoisted vnodes that `wrapper` wraps.
fn page_with_wrapper(wrapper: &str) -> String {
    format!(
        r#"
import {{ a, c, g, o, p, q, s, w }} from "./vendor-vue.js";
import Box from "./Box.vue";
{wrapper}
const _1 = W(() => g("h1", {{ class: "head" }}, "Title", -1));
const _2 = W(() => g("div", null, [g("i", null, "one"), g("b", null, "two")], -1));
const _3 = [W(() => g("em", null, "only", -1))];
const _4 = W(() => g("span", null, "In slot", -1));
const _5 = W(() => g("small", null, "Fallback", -1));
export default {{
  __name: "Page",
  setup() {{
    return (_ctx, _cache) => (o(), c("article", null, [
      _1,
      _2,
      g("div", {{ class: "one" }}, _3),
      a(Box, null, {{ default: w(() => [_4]), _: 1 }}),
      s(_ctx.$slots, "default", {{}}, () => [_5])
    ]));
  }}
}};
"#
    )
}

#[test]
fn recovers_vnodes_hoisted_through_a_scope_id_wrapper() {
    for wrapper in [
        r#"const W = (n) => (p("data-v-aaaa1111"), n = n(), q(), n);"#,
        r#"const W = (n) => { p("data-v-aaaa1111"); n = n(); q(); return n; };"#,
    ] {
        let output = recover(&page_with_wrapper(wrapper));
        for markup in [
            "<h1 class=\"head\">Title</h1>",
            "<i>one</i>",
            "<b>two</b>",
            "<em>only</em>",
            "<span>In slot</span>",
            "<small>Fallback</small>",
        ] {
            assert!(output.contains(markup), "missing {markup}: {output}");
        }
        for rest in ["wakaru:", "{{", "const ", "data-v-"] {
            assert!(!output.contains(rest), "{rest}: {output}");
        }
    }
}

#[test]
fn keeps_calls_of_a_function_that_does_more_than_set_the_scope_id() {
    for wrapper in [
        r#"const W = (n) => (p("other"), n = n(), q(), n);"#,
        r#"const W = (n) => (p("data-v-aaaa1111"), n = n(), q(n), n);"#,
        r#"const W = (n) => { p("data-v-aaaa1111"); n = n(); q(); if (p.off) { n = null; } return n; };"#,
    ] {
        let output = recover(&page_with_wrapper(wrapper));
        assert!(!output.contains("<h1"), "{wrapper}: {output}");
    }
}

fn page_with_slot_wrapper(wrapper: &str) -> String {
    format!(
        r#"
import {{ a, c, f, g, o, p, q }} from "./vendor-vue.js";
import Box from "./Box.vue";
{wrapper}
const _1 = g("span", null, "In slot", -1);
q();
export default {{
  __name: "Page",
  setup() {{
    return (_ctx, _cache) => (o(), c("article", null, [
      a(Box, null, {{ default: P(() => [_1]), _: 1 }})
    ]));
  }}
}};
"#
    )
}

#[test]
fn recovers_slots_wrapped_for_the_scope_id() {
    // Vue 3.0 and 3.1, with and without the argument that bundlers drop.
    for wrapper in [
        r#"const P = f("data-v-aaaa1111");"#,
        r#"const P = f(); p("data-v-aaaa1111");"#,
    ] {
        let output = recover(&page_with_slot_wrapper(wrapper));
        assert!(output.contains("<span>In slot</span>"), "{output}");
        assert!(!output.contains("wakaru:"), "{output}");
    }
}

#[test]
fn static_html_loses_the_scope_id() {
    let output = recover(
        r#"
import { c, h, o } from "./vendor-vue.js";
const _1 = h('<ul class="a" data-v-aaaa1111><li data-v-aaaa1111>1</li><li title="data-v-x" data-v-aaaa1111> data-v-text </li></ul><br data-v-aaaa1111>', 2);
export default {
  __name: "Page",
  setup() {
    return (_ctx, _cache) => (o(), c("article", null, [_1]));
  }
};
"#,
    );
    assert!(
        output.contains(
            r#"<ul class="a"><li>1</li><li title="data-v-x"> data-v-text </li></ul><br>"#
        ),
        "{output}"
    );
}
