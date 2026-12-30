//! What a component imports from `vue` when it shares a module with the Vue
//! runtime, where Vue's public functions are local functions with minified names.

use super::*;

const RUNTIME: &str = r#"
import { S as s } from "./chunk_shared.js";
let scope, instance = null, rendering = null, current;
const stack = [];
class Ref {
  constructor(e, t) { this.dep = new Dep(); this.__v_isRef = true; this._rawValue = t ? e : raw(e); this._value = t ? e : rx(e); }
  get value() { return this._value; }
  set value(e) { this._rawValue = raw(e); }
}
class Computed {
  constructor(e, t, n) { this.fn = e; this.setter = t; this.__v_isRef = true; this.__v_isReadonly = !t; }
}
function raw(e) { const t = e && e.__v_raw; return t ? raw(t) : e; }
function ir(e) { return e ? e.__v_isRef === true : false; }
function cr(e, t) { return ir(e) ? e : new Ref(e, t); }
function q(e) { return cr(e, false); }
function sq(e) { return cr(e, true); }
function uq(e) { return ir(e) ? e.value : e; }
function cc(e, t, n = false) { let r, o; typeof e === "function" ? r = e : (r = e.get, o = e.set); return new Computed(r, o, n); }
const cw = (e, t) => cc(e, t, ssr);
function gi() { return instance || rendering; }
const hook = (e) => (t, n = instance) => { if (!ssr || e === "sp") inject(e, (...o) => t(...o), n); };
const om = hook("m");
const ou = hook("um");
function dw(e, t, n = {}) { const { flush: r } = n; if (r === "post") queue(e); else if (r !== "sync") pre(e); return run(e, t, n); }
function wt(e, t, n) { return dw(e, t, n); }
function ve(e, t) { return dw(e, null, t); }
const F = Symbol.for("v-fgt");
const C = Symbol.for("v-cmt");
function W(e = false) { stack.push(current = e ? null : []); }
function base(e, t = null, n = null, r = 0) {
  return { __v_isVNode: true, type: e, props: t, children: n, patchFlag: r };
}
function clone(e, t) { return { __v_isVNode: true, type: e.type, props: t || e.props, children: e.children }; }
function oe(e, t, n, r) { return track(base(e, t, n, r)); }
function Ae(e, t, n, r) { return track(vu(e, t, n, r)); }
function vu(e, t = null, n = null, r = 0, o = null, i = false) {
  if (isVNode(e)) return clone(e, t);
  return base(e, t, n, r, o, i);
}
const se = vu;
function hh(e, t, n) {
  const r = arguments.length;
  return r === 2 ? vu(e, t) : (r > 3 ? n = Array.prototype.slice.call(arguments, 2) : r === 3 && (n = [n]), vu(e, null, n));
}
"#;

fn recover_with(runtime: &str, component: &str) -> Vec<RecoveredVueSfc> {
    recover_vue_sfcs_from_js(
        &format!("{runtime}{component}"),
        VueSfcRecoveryOptions::default(),
    )
    .unwrap()
}

fn recover_page_with(runtime: &str, component: &str) -> String {
    let recovered = recover_with(runtime, component);
    recovered
        .iter()
        .map(|sfc| sfc.sfc.print())
        .find(|output| output.contains("page"))
        .unwrap_or_else(|| panic!("no page in {} components", recovered.len()))
}

fn recover_page(component: &str) -> String {
    recover_page_with(RUNTIME, component)
}

/// The sorted `imported as local` names of the import from `vue`.
fn vue_imports(output: &str) -> Vec<&str> {
    let line = output
        .lines()
        .find(|line| line.ends_with("from \"vue\";"))
        .unwrap_or_else(|| panic!("no import from vue: {output}"));
    let start = line.find('{').expect("named imports") + 1;
    let end = line.find('}').expect("named imports");
    line[start..end].split(',').map(str::trim).collect()
}

#[test]
fn script_imports_public_functions() {
    let output = recover_page(
        r#"
const Page = {
  __name: "Page",
  setup(e) {
    const t = q(1), n = cw(() => t.value * 2), r = sq(null);
    om(() => { t.value++; });
    ou(() => { r.value = null; });
    wt(t, (e) => console.log(e));
    ve(() => console.log(n.value));
    return (e, o) => (W(), oe("div", { class: "page" }, s(n.value), 1));
  }
};
"#,
    );
    assert_eq!(
        vue_imports(&output),
        [
            "computed",
            "onMounted",
            "onUnmounted",
            "ref",
            "shallowRef",
            "watch",
            "watchEffect"
        ],
        "{output}"
    );
    for runtime in ["class ", "function ", "_rawValue", "flush"] {
        assert!(!output.contains(runtime), "{runtime}: {output}");
    }
}

#[test]
fn unknown_function_stays_in_the_script() {
    let output = recover_page(
        r#"
function changed(e) { return e.__v_isNew ? 1 : 2; }
const Page = {
  __name: "Page",
  setup(e) {
    const t = q(changed(e));
    return (e, o) => (W(), oe("div", { class: "page" }, s(t.value), 1));
  }
};
"#,
    );
    assert_eq!(vue_imports(&output), ["ref"], "{output}");
    assert!(output.contains("function changed(e)"), "{output}");
}

#[test]
fn two_functions_that_look_like_one_api_stay_in_the_script() {
    let output = recover_page(
        r#"
function other(e) { return cr(e, false); }
const Page = {
  __name: "Page",
  setup(e) {
    const t = q(1), n = other(2), r = cw(() => t.value + n.value);
    return (e, o) => (W(), oe("div", { class: "page" }, s(r.value), 1));
  }
};
"#,
    );
    // `isRef` and `toRaw` are what the functions that stay use.
    assert_eq!(
        vue_imports(&output),
        ["computed", "isRef", "toRaw"],
        "{output}"
    );
    assert!(output.contains("function q(e)"), "{output}");
    assert!(output.contains("function other(e)"), "{output}");
}

#[test]
fn import_keeps_the_local_name_when_the_public_name_is_taken() {
    let output = recover_page(
        r#"
const computed = [1, 2];
const Page = {
  __name: "Page",
  setup(e) {
    const t = q(computed), n = cw(() => t.value.length + computed.length);
    return (e, o) => (W(), oe("div", { class: "page" }, s(n.value), 1));
  }
};
"#,
    );
    assert_eq!(vue_imports(&output), ["computed as cw", "ref"], "{output}");
}

#[test]
fn base_class_of_ref_is_shallow_ref() {
    let runtime = RUNTIME
        .replace(
            "class Ref {",
            "class Shallow { constructor(e) { this._value = e; } }\nclass Ref extends Shallow {",
        )
        .replace(
            "function sq(e) { return cr(e, true); }",
            "function sq(e) { return new Shallow(e); }",
        )
        .replace(
            "function q(e) { return cr(e, false); }",
            "function q(e) { return new Ref(e); }",
        );
    let output = recover_page_with(
        &runtime,
        r#"
const Page = {
  __name: "Page",
  setup(e) {
    const t = q(1), n = sq(2);
    om(() => { t.value = n.value; });
    return (e, o) => (W(), oe("div", { class: "page" }, s(t.value), 1));
  }
};
"#,
    );
    assert_eq!(
        vue_imports(&output),
        ["onMounted", "ref", "shallowRef"],
        "{output}"
    );
}

#[test]
fn create_vnode_that_creates_the_vnode_itself() {
    // Vue 3.0 and 3.1 have no `createElementVNode`.
    let runtime = RUNTIME
        .replace(
            "return base(e, t, n, r, o, i);",
            "return { __v_isVNode: true, type: e, props: t, children: n, patchFlag: r };",
        )
        .replace("track(base(", "track(vu(")
        .replace("function base(", "function unused(")
        .replace(
            "return { __v_isVNode: true, type: e, props: t, children: n, patchFlag: r };\n}\nfunction clone",
            "return e;\n}\nfunction clone",
        );
    let output = recover_page_with(
        &runtime,
        r#"
const Child = {
  setup(e) { return (e, t) => (W(), oe("i", null, "child")); }
};
const Page = {
  setup(e) {
    return (e, t) => (W(), oe("div", { class: "page" }, [se(Child, { title: "x" })]));
  }
};
"#,
    );
    assert!(output.contains("<Child title=\"x\" />"), "{output}");
}

#[test]
fn component_wrapped_in_unref_is_a_tag() {
    let output = recover_page(
        r#"
import Icon from "./Icon.js";
const Page = {
  __name: "Page",
  setup(e) {
    return (e, t) => (W(), oe("div", { class: "page" }, [se(uq(Icon), { name: "x" })]));
  }
};
"#,
    );
    assert!(output.contains("<Icon name=\"x\" />"), "{output}");
}

#[test]
fn app_component_with_the_name_of_a_builtin_is_recovered() {
    let recovered = recover_with(
        RUNTIME,
        r#"
const Tp = {
  __name: "Teleport",
  setup(e) { return (e, t) => (W(), oe("p", null, "moved")); }
};
const Page = {
  __name: "Page",
  setup(e) { return (e, t) => (W(), oe("div", { class: "page" }, [se(Tp)])); }
};
"#,
    );
    let outputs = recovered
        .iter()
        .map(|sfc| sfc.sfc.print())
        .collect::<Vec<_>>();
    assert!(
        outputs.iter().any(|output| output.contains("<p>moved</p>")),
        "{outputs:?}"
    );
}

#[test]
fn hand_written_render_function_imports_h() {
    let output = recover_page(
        r#"
const Page = {
  __name: "Page",
  setup(e) {
    const t = () => hh("b", null, "x");
    return (e, n) => (W(), oe("div", { class: "page" }, [se(t)]));
  }
};
"#,
    );
    assert_eq!(vue_imports(&output), ["h"], "{output}");
    assert!(!output.contains("arguments"), "{output}");
}
