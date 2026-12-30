use super::*;

const CONSUMER: &str = r#"
import { c, a, w, o, X, G, K } from "./index.js";
export default {
  __name: "Page",
  setup() {
    return (_ctx, _cache) => (o(), c("main", null, [
      a(X, { name: "fade" }, { default: w(() => [_ctx.open ? (o(), c("p", { key: 0 }, "A")) : null]), _: 1 }),
      a(G, { name: "list" }, null, -1),
      a(K, { to: "body" }, null, -1)
    ]));
  }
};
"#;

fn recover_with_runtime(runtime: &str) -> String {
    recover_source_with_imports(CONSUMER, |specifier| {
        (specifier == "./index.js").then(|| runtime.to_string())
    })
    .unwrap()
    .unwrap()
}

fn assert_builtins(output: &str) {
    assert!(output.contains("<Transition name=\"fade\">"), "{output}");
    assert!(
        output.contains("<TransitionGroup name=\"list\" />"),
        "{output}"
    );
    assert!(output.contains("<Teleport to=\"body\" />"), "{output}");
    // Templates use Vue's own components without an import.
    assert!(!output.contains("import"), "{output}");
}

#[test]
fn names_builtins_set_up_by_assignment() {
    // Vue 3.4.
    assert_builtins(&recover_with_runtime(
        r#"
const isVNode = (e) => e.__v_isVNode === true;
const Tele = { name: "Teleport", __isTeleport: true };
const Tr = (e, { slots }) => h(Base, resolve(e), slots);
Tr.displayName = "Transition";
const GroupImpl = { name: "TransitionGroup", props: {} };
const Group = GroupImpl;
export { c, a, w, o, Tr as X, Group as G, Tele as K };
"#,
    ));
}

#[test]
fn names_builtins_set_up_by_a_decorator() {
    // Vue 3.5, with the decorator kept as a function.
    assert_builtins(&recover_with_runtime(
        r#"
const isVNode = (e) => e.__v_isVNode === true;
const TeleImpl = { name: "Teleport", __isTeleport: true };
const Tele = TeleImpl;
const named = (e) => { e.displayName = "Transition"; e.props = P; return e; };
const Tr = named((e, { slots }) => h(Base, resolve(e), slots));
const drop = (e) => { delete e.props.mode; return e; };
const Group = drop({ name: "TransitionGroup", props: {} });
export { c, a, w, o, Tr as X, Group as G, Tele as K };
"#,
    ));
}

#[test]
fn names_builtins_set_up_by_an_inlined_decorator() {
    // Vue 3.5, with the decorator inlined by the minifier.
    assert_builtins(&recover_with_runtime(
        r#"
const isVNode = (e) => e.__v_isVNode === true;
const Tele = { name: "Teleport", __isTeleport: true };
const Tr = ((e) => (e.displayName = "Transition", e.props = P, e))((e, { slots }) => h(Base, e, slots));
const Group = ((e) => (delete e.props.mode, e))({ name: "TransitionGroup", props: {} });
export { c, a, w, o, Tr as X, Group as G, Tele as K };
"#,
    ));
}

#[test]
fn keeps_the_import_of_a_component_that_shares_a_builtin_name() {
    let input = r#"
import { openBlock, createElementBlock, createVNode } from "vue";
import { t } from "./motion.js";
export default {
  __name: "Page",
  setup() {
    return (_ctx, _cache) => (openBlock(), createElementBlock("main", null, [createVNode(t, { name: "fade" })]));
  }
};
"#;
    let output = recover_source_with_imports(input, |specifier| {
        (specifier == "./motion.js")
            .then(|| r#"const T = { name: "Transition", props: {} }; export { T as t };"#.into())
    })
    .unwrap()
    .unwrap();

    assert!(
        output.contains(r#"import { t as Transition } from "./motion.js";"#),
        "{output}"
    );
}

#[test]
fn infers_transitions_from_their_props_without_the_runtime_source() {
    let output = recover_vue_sfc_source_from_js(
        r#"
import { c, a, o, T, G, V } from "./vendor-vue.js";
export default {
  __name: "Page",
  setup() {
    return (_ctx, _cache) => (o(), c("main", null, [
      a(T, { name: "page", mode: "out-in" }, null, -1),
      a(V, { persisted: "" }, null, -1),
      a(G, { tag: "ul", onAfterLeave: _ctx.done }, null, 8, ["onAfterLeave"])
    ]));
  }
};
"#,
        VueSfcRecoveryOptions::default(),
    )
    .unwrap()
    .unwrap();

    assert!(
        output.contains("<Transition name=\"page\" mode=\"out-in\" />"),
        "{output}"
    );
    assert!(output.contains("<Transition persisted />"), "{output}");
    assert!(output.contains("<TransitionGroup tag=\"ul\""), "{output}");
}
