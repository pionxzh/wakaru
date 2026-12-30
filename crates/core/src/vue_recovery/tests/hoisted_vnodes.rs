use super::*;

fn recover(input: &str) -> String {
    recover_vue_sfc_source_from_js(input, VueSfcRecoveryOptions::default())
        .unwrap()
        .unwrap()
}

#[test]
fn recovers_cached_static_markup_from_a_runtime_chunk() {
    // Vue 3.5 caches static content in the render function.
    let output = recover(
        r#"
import { c, g, h, o } from "./vendor-vue.js";
export default {
  __name: "Icons",
  setup() {
    return (_ctx, _cache) => (o(), c("section", null, [
      _cache[0] || (_cache[0] = h('<svg><path d="M1 1"></path></svg><p>a &amp; b</p>', 2)),
      g("div", null, [..._cache[1] || (_cache[1] = [h("<i></i><b></b>", 2)])])
    ]));
  }
};
"#,
    );

    assert_eq!(
        output,
        "<template>\n  <section>\n    <svg><path d=\"M1 1\"></path></svg><p>a &amp; b</p>\n    <div>\n      <i></i><b></b>\n    </div>\n  </section>\n</template>\n"
    );
}

#[test]
fn keeps_text_that_contains_an_angle_bracket_as_text() {
    let output = recover(
        r#"
import { c, g, o, t, x } from "./vendor-vue.js";
export default {
  __name: "Compare",
  setup() {
    return (_ctx, _cache) => (o(), c("p", null, [
      _cache[0] || (_cache[0] = g("b", null, "Rule", -1)),
      _cache[1] || (_cache[1] = x(" 1 < 2 ", -1)),
      g("i", null, t(_ctx.value), 1)
    ]));
  }
};
"#,
    );

    assert!(output.contains("1 &lt; 2"), "{output}");
}

#[test]
fn recovers_vnodes_hoisted_to_module_scope() {
    // Vue 3.4 and earlier hoist static content out of the render function.
    let output = recover(
        r#"
import { a, c, f, g, k, o, s, w, x } from "./vendor-vue.js";
import Box from "./Box.vue";
const _1 = g("h1", null, "Title", -1);
const _2 = k("<svg></svg><i></i>", 2);
const _3 = g("span", null, "only", -1);
const _4 = [_3];
const _5 = g("em", null, "In slot", -1);
const _6 = x(" tail");
const _7 = g("small", null, "Fallback", -1);
export default {
  __name: "Page",
  setup() {
    return (_ctx, _cache) => (o(), c("article", null, [
      _1,
      _2,
      g("div", { class: "one" }, _4),
      a(Box, null, { default: w(() => [_5, _6]), _: 1 }),
      s(_ctx.$slots, "default", {}, () => [_7])
    ]));
  }
};
"#,
    );

    assert!(!output.contains("wakaru:"), "{output}");
    assert!(!output.contains("{{"), "{output}");
    assert!(!output.contains("const _"), "{output}");
    for markup in [
        "<h1>Title</h1>",
        "<svg></svg><i></i>",
        "<span>only</span>",
        "<em>In slot</em>",
        "tail",
        "<small>Fallback</small>",
    ] {
        assert!(output.contains(markup), "missing {markup}: {output}");
    }
}

#[test]
fn keeps_module_constants_that_are_not_vnodes() {
    // `label` has the shape of a hoisted text vnode, but `translate` is not a
    // Vue helper and the template prints the value.
    let output = recover(
        r#"
import { openBlock, createElementBlock, toDisplayString } from "vue";
import { translate } from "./i18n.js";
const label = translate("hello");
export default {
  __name: "Label",
  setup() {
    return (_ctx, _cache) => (openBlock(), createElementBlock("p", null, [toDisplayString(label)]));
  }
};
"#,
    );

    assert!(output.contains("{{ label }}"), "{output}");
    assert!(
        output.contains(r#"const label = translate("hello");"#),
        "{output}"
    );
}

#[test]
fn does_not_follow_a_vnode_that_refers_to_itself() {
    let output = recover(
        r#"
import { openBlock, createElementBlock, createElementVNode } from "vue";
const node = createElementVNode("b", null, [node], -1);
export function render(_ctx) {
  return openBlock(), createElementBlock("p", null, [node]);
}
"#,
    );

    assert!(output.contains("<b>"), "{output}");
}
