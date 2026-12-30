//! Components that share a module with the Vue runtime, so that the helpers are
//! local functions instead of imports.

use super::*;

const RUNTIME: &str = r#"
import { S as s } from "./chunk_shared.js";
const F = Symbol.for("v-fgt");
function W(e = false) { stack.push(current = e ? null : []); }
function base(e, t = null, n = null, r = 0) {
  return { __v_isVNode: true, type: e, props: t, children: n, patchFlag: r };
}
function oe(e, t, n, r) { return track(base(e, t, n, r)); }
function Ae(e, t, n, r) { return track(vu(e, t, n, r)); }
function vu(e, t = null, n = null, r = 0) { return base(e, t, n, r); }
const se = vu;
function X(e = "", t = false) { return t ? (W(), Ae(Comment, null, e)) : se(Comment, null, e); }
function ss(e, t) { return e.map(t); }
function Me(e) { return e; }
const Ka = { name: "KeepAlive", __isKeepAlive: true, setup(e, { slots }) { return () => slots.default(); } };
const Tg = { name: "TransitionGroup", setup(e, { slots }) { return () => se(e.tag, null, slots.default()); } };
const View = { name: "RouterView", setup(e, { slots }) { return () => slots.default(); } };
const Rv = View;
"#;

fn recover_app(component: &str) -> Vec<RecoveredVueSfc> {
    recover_vue_sfcs_from_js(
        &format!("{RUNTIME}{component}"),
        VueSfcRecoveryOptions::default(),
    )
    .unwrap()
}

fn recover_template(component: &str) -> String {
    let recovered = recover_app(component);
    let [page] = recovered.as_slice() else {
        panic!("expected one component, got {}", recovered.len());
    };
    let output = page.sfc.print();
    output[output.find("<template>").expect("template")..].to_string()
}

#[test]
fn recovers_component_with_local_helpers() {
    assert_eq!(
        recover_template(
            r#"
const Page = {
  __name: "Page",
  props: { open: Boolean, items: Array, label: String },
  setup(e) {
    return (t, n) => (W(), oe("div", null, [
      e.open ? (W(), oe("p", { key: 0 }, s(e.label), 1)) : X("", true),
      (W(true), oe(F, null, ss(e.items, (r) => (W(), oe("li", { key: r.id }, s(r.id), 1))), 128))
    ]));
  }
};
"#
        ),
        "<template>\n  <div>\n    <p v-if=\"open\">{{ label }}</p>\n    <li v-for=\"item in items\" :key=\"item.id\">{{ item.id }}</li>\n  </div>\n</template>\n"
    );
}

#[test]
fn names_local_components_and_builtins() {
    let template = recover_template(
        r#"
const Page = {
  __name: "Page",
  setup(e) {
    return (t, n) => (W(), oe("div", null, [
      se(Rv, null, { default: Me(() => [oe("i")]), _: 1 }),
      (W(), Ae(Ka, null, [(W(), oe("p", { key: 0 }, "A"))], 1024)),
      se(Tg, { name: "list", tag: "ul" }, { default: Me(() => [oe("b", null, "x")]), _: 1 })
    ]));
  }
};
"#,
    );
    assert!(template.contains("<RouterView>"), "{template}");
    assert!(template.contains("<KeepAlive>"), "{template}");
    assert!(
        template.contains("<TransitionGroup name=\"list\" tag=\"ul\">"),
        "{template}"
    );
    assert!(!template.contains("wakaru:"), "{template}");
}

#[test]
fn hand_written_components_of_the_runtime_are_not_recovered() {
    assert!(recover_app("").is_empty());
}

#[test]
fn local_functions_are_not_helpers_without_the_runtime() {
    let source = r#"
function W() {}
function oe(e, t, n) { return [e, t, n]; }
export const Page = {
  __name: "Page",
  setup(e) {
    return () => (W(), oe("div", null, "x"));
  }
};
"#;
    assert!(
        recover_vue_sfcs_from_js(source, VueSfcRecoveryOptions::default())
            .unwrap()
            .is_empty()
    );
}
