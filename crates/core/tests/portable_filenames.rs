//! A name a producer builds around a module id or a binding is writable on
//! Windows, on every platform, and the edges between modules use that name.

use wakaru_core::driver::test_support::{unpack, unpack_raw};
use wakaru_core::{
    sanitize_relative_path, validate_output_modules, DecompileOptions, RewriteLevel,
};

/// Unpack `source` normally, at `Minimal`, and raw. Every run must give the
/// files `names`, and `edges` lists `(file, specifier)` pairs.
fn assert_names(label: &str, source: &str, names: &[&str], edges: &[(&str, &str)]) {
    let options = |level| DecompileOptions {
        filename: "input.js".to_string(),
        level,
        ..Default::default()
    };
    let runs = [
        (
            "standard",
            unpack(source, options(RewriteLevel::Standard)).expect(label),
        ),
        (
            "minimal",
            unpack(source, options(RewriteLevel::Minimal)).expect(label),
        ),
        (
            "raw",
            unpack_raw(source, &options(RewriteLevel::Standard)).expect(label),
        ),
    ];
    for (mode, output) in runs {
        let mut actual: Vec<&str> = output.modules.iter().map(|(name, _)| &**name).collect();
        actual.sort_unstable();
        let mut expected = names.to_vec();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{label}, {mode}");
        for name in &actual {
            assert_eq!(sanitize_relative_path(name, ""), *name, "{label}, {mode}");
        }
        for (file, specifier) in edges {
            let code = output
                .modules
                .iter()
                .find(|(name, _)| name == file)
                .map(|(_, code)| code)
                .expect("the file is listed");
            assert!(
                code.contains(&format!("\"{specifier}\"")),
                "{label}, {mode}: {file} should name {specifier}:\n{code}"
            );
        }
        assert_eq!(
            validate_output_modules(&output.modules),
            vec![],
            "{label}, {mode}"
        );
    }
}

#[test]
fn webpack_ids_without_a_path() {
    // shape: hypothetical for `*` and `|`; webpack's `moduleIds: "named"`
    // gives an external such as `node:fs` an id with a colon.
    let table = r#"{
    "pkg:core": (module) => { module.exports = "core"; },
    "a*b": (module) => { module.exports = "star"; },
    "a|b": (module) => { module.exports = "bar"; },
    "./src/index.js": (module, exports, __webpack_require__) => {
      const core = __webpack_require__("pkg:core");
      module.exports = [core, __webpack_require__("a*b"), __webpack_require__("a|b")];
    }
  }"#;
    let names = [
        "module-pkg_core.js",
        "module-a_b.js",
        "module-a_b_2.js",
        "src/index.js",
        "entry.js",
    ];
    let edges = [
        ("src/index.js", "../module-pkg_core.js"),
        ("src/index.js", "../module-a_b.js"),
        ("src/index.js", "../module-a_b_2.js"),
    ];
    let webpack5 = format!(
        r#"(() => {{
  var __webpack_modules__ = {table};
  var __webpack_module_cache__ = {{}};
  function __webpack_require__(moduleId) {{
    var module = __webpack_module_cache__[moduleId] = {{ exports: {{}} }};
    __webpack_modules__[moduleId](module, module.exports, __webpack_require__);
    return module.exports;
  }}
  __webpack_require__("./src/index.js");
}})();"#
    );
    assert_names("webpack 5", &webpack5, &names, &edges);

    let webpack4 = format!(
        r#"(function(modules) {{
  var installedModules = {{}};
  function __webpack_require__(moduleId) {{
    if (installedModules[moduleId]) return installedModules[moduleId].exports;
    var module = installedModules[moduleId] = {{ i: moduleId, l: false, exports: {{}} }};
    modules[moduleId].call(module.exports, module, module.exports, __webpack_require__);
    module.l = true;
    return module.exports;
  }}
  __webpack_require__.m = modules;
  __webpack_require__.c = installedModules;
  return __webpack_require__(__webpack_require__.s = "./src/index.js");
}})({});"#,
        table
            .replace(
                "(module, exports, __webpack_require__) =>",
                "function(module, exports, __webpack_require__)"
            )
            .replace("(module) =>", "function(module)")
    );
    assert_names("webpack 4", &webpack4, &names[..4], &edges);
}

#[test]
fn esbuild_bindings_that_are_device_names() {
    // shape: hypothetical (a minified esbuild bundle large enough to reach
    // three-letter names, which include `con` and `aux`).
    let source = r#"
var __defProp = Object.defineProperty;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __commonJS = (cb, mod) => function __require() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};
var __export = (target, all) => {
  for (var name in all) __defProp(target, name, { get: all[name], enumerable: true });
};
var con = __commonJS((exports, module) => { module.exports = 41; });
var aux = {};
__export(aux, { go: () => go });
function go() { return con() + 1; }
console.log(aux, go());
"#;
    assert_names(
        "esbuild",
        source,
        &["_con.js", "_aux.js", "entry.js"],
        &[("_aux.js", "./_con.js")],
    );
}
