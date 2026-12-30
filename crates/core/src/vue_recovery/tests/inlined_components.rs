//! Components that are not constants of their own.

use super::*;

const IMPORTS: &str = r#"
import { _ as x, b, c, d, g, o, t } from "./vendor-vue.js";
"#;

fn component(name: &str) -> String {
    format!(
        r#"{{
  __name: "{name}",
  setup(e) {{ return (n, r) => (o(), c("p", {{ class: "a" }}, "{name}")); }}
}}"#
    )
}

fn recovered_names(source: &str) -> Vec<String> {
    recover_vue_sfcs_from_js(
        &format!("{IMPORTS}{source}"),
        VueSfcRecoveryOptions::default(),
    )
    .unwrap()
    .into_iter()
    .map(|recovered| {
        let name = recovered.name.expect("component name");
        let output = recovered.sfc.print();
        assert_eq!(
            output,
            format!("<template>\n  <p class=\"a\">{name}</p>\n</template>\n")
        );
        name
    })
    .collect()
}

#[test]
fn recovers_root_component_inside_create_app() {
    let app = component("App");
    for source in [
        format!("d({app}).mount(\"#app\");"),
        format!(
            "d(x({app}, [[\"__scopeId\", \"data-v-aaaa1111\"]]), {{ on: true }}).mount(\"#app\");"
        ),
        format!("const app = d({app}).use(b);\napp.mount(\"#app\");"),
        format!("((...e) => b.createApp(...e))({app}).mount(\"#app\");"),
    ] {
        assert_eq!(recovered_names(&source), ["App"], "{source}");
    }
}

#[test]
fn recovers_components_inside_route_records() {
    let source = format!(
        r#"
const Home = {};
const router = b({{
  history: g(),
  routes: [
    {{ path: "/", component: Home }},
    {{ path: "/a", component: {} }},
    {{ path: "/b", component: x({}, [["__scopeId", "data-v-aaaa1111"]]) }}
  ]
}});
"#,
        component("Home"),
        component("First"),
        component("Second")
    );
    let mut names = recovered_names(&source);
    names.sort();
    assert_eq!(names, ["First", "Home", "Second"]);
}

#[test]
fn component_in_a_function_is_not_recovered() {
    let source = format!("function start(e) {{ d({}).mount(e); }}", component("App"));
    assert!(recovered_names(&source).is_empty());
}
