use wakaru_core::driver::test_support::{unpack, unpack_files, unpack_raw, UnpackInput};
use wakaru_core::{validate_output_modules, DecompileOptions};

fn options(filename: &str) -> DecompileOptions {
    DecompileOptions {
        filename: filename.to_string(),
        ..Default::default()
    }
}

fn expect_unpack(source: &str) -> Vec<(String, String)> {
    let output = unpack(source, options("bundle.js")).expect("unpack should succeed");
    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    let findings = validate_output_modules(&output.modules);
    assert!(findings.is_empty(), "{findings:#?}\n{:#?}", output.modules);
    output.modules
}

fn raw_modules(source: &str) -> Vec<(String, String)> {
    unpack_raw(source, &options("bundle.js"))
        .expect("raw unpack should succeed")
        .modules
}

fn code<'a>(modules: &'a [(String, String)], filename: &str) -> &'a str {
    &modules
        .iter()
        .find(|(name, _)| name == filename)
        .unwrap_or_else(|| panic!("no {filename} in {:?}", filenames(modules)))
        .1
}

fn filenames(modules: &[(String, String)]) -> Vec<&str> {
    modules.iter().map(|(name, _)| name.as_str()).collect()
}

/// Producer `webpack@5.111.1` + Terser: a UMD library whose entry needs no
/// runtime helper, bundled again with `ProvidePlugin({ Buffer: … })`.
const DIRECT_ENTRY_LIBRARY: &str = r#"(()=>{var e={671(e,t,r){"use strict";r.d(t,{h:()=>o});var o={from:e=>({length:"shim:"+e.length})}},885(e,t,r){const o=r(136);console.log(o.shout("a"),o.bytes("abc")),r(115)},115(e,t,r){e.exports=r(671).h.from("zz").length},136(e,t,r){var o=r(671).h;self,e.exports=(()=>{var e={566(e,t,r){const s=r(869);e.exports={shout:e=>s.up(e)+"!",bytes:e=>o.from(e).length}},869(e,t){t.up=e=>e.toUpperCase()}};const t={};return function r(o){const s=t[o];if(void 0!==s)return s.exports;const n=t[o]={id:o,exports:{}};return e[o](n,n.exports,r),n.exports}(566)})()}};const t={};function r(o){const s=t[o];if(void 0!==s)return s.exports;const n=t[o]={exports:{}};return e[o](n,n.exports,r),n.exports}r.d=(e,t)=>{for(var o in t)r.o(t,o)&&!r.o(e,o)&&Object.defineProperty(e,o,{enumerable:!0,get:t[o]})},r.o=(e,t)=>Object.prototype.hasOwnProperty.call(e,t),r(885)})();"#;

/// A chunk whose module 40 holds a library bootstrap that defines runtime
/// helpers before `return …, require(id)` (wild-observed).
fn chunk_with_library(prefix: &str, table: &str, startup: &str) -> String {
    format!(
        r#"(self.webpackChunkapp = self.webpackChunkapp || []).push([[7], {{
  40: function (t, e, r) {{
    {prefix}
    self, (t.exports = (function () {{
      var t = {{ {table} }}, e = {{}};
      function r(n) {{
        var i = e[n];
        if (void 0 !== i) return i.exports;
        var a = (e[n] = {{ exports: {{}} }});
        return t[n].call(a.exports, a, a.exports, r), a.exports;
      }}
      {startup}
    }})());
  }},
  50: function (t, e) {{ e.make = function (v) {{ return [v]; }}; }}
}}]);"#
    )
}

const TABLE: &str = r#"
  5: function (t, e, r) { var i = r(6); t.exports = function (v) { return i.wrap(v); }; },
  6: function (t, e) { e.wrap = function (v) { return "<" + v + ">"; }; }"#;

const STARTUP: &str = r#"return (r.g = globalThis), (r.o = function (t, e) {
        return Object.prototype.hasOwnProperty.call(t, e);
      }), r(5);"#;

#[test]
fn a_library_started_after_its_runtime_splits_below_its_factory() {
    let modules = expect_unpack(&chunk_with_library("", TABLE, STARTUP));
    assert_eq!(
        filenames(&modules),
        [
            "module-40.js",
            "module-40/module-5.js",
            "module-40/module-6.js",
            "module-50.js"
        ]
    );
    let parent = code(&modules, "module-40.js");
    assert!(parent.contains("./module-40/module-5.js"), "{parent}");
    assert!(!parent.contains("<"), "{parent}");
    let entry = code(&modules, "module-40/module-5.js");
    assert!(entry.contains(r#"from "./module-6.js""#), "{entry}");
}

#[test]
fn a_directly_started_library_splits_and_loads_the_provided_binding() {
    let modules = expect_unpack(DIRECT_ENTRY_LIBRARY);
    assert_eq!(
        filenames(&modules),
        [
            "module-671.js",
            "module-885.js",
            "module-115.js",
            "module-136.js",
            "module-136/module-566.js",
            "module-136/module-869.js",
            "entry.js"
        ]
    );
    let entry = code(&modules, "module-136/module-566.js");
    assert!(entry.contains(r#""../module-671.js""#), "{entry}");
    assert!(entry.contains(r#""./module-869.js""#), "{entry}");
    // Only the module that reads the binding loads it.
    let helper = code(&modules, "module-136/module-869.js");
    assert!(!helper.contains("module-671"), "{helper}");
}

#[test]
fn raw_output_splits_a_nested_library_too() {
    let modules = raw_modules(DIRECT_ENTRY_LIBRARY);
    let parent = code(&modules, "module-136.js");
    assert!(
        parent.contains(r#"module.exports = require("./module-136/module-566.js")"#),
        "{parent}"
    );
    let entry = code(&modules, "module-136/module-566.js");
    assert!(
        entry.contains(r#"var o = require("../module-671.js").h"#),
        "{entry}"
    );
}

#[test]
fn a_label_in_a_nested_factory_is_no_outer_binding() {
    let table = r#"
  5: function (t, e, r) { var i = r(6); n: for (;;) { for (;;) { if (i()) continue n; break n; } } },
  6: function (t) { t.exports = Math.random; }"#;
    let modules = raw_modules(&chunk_with_library("var n = make();", table, STARTUP));
    assert!(
        filenames(&modules).contains(&"module-40/module-5.js"),
        "{:?}",
        filenames(&modules)
    );
}

/// Producer `webpack@5.111.1`: `define(factory)` in a library module.
#[test]
fn an_amd_factory_that_takes_the_loader_splits() {
    let table = r#"
  5: function (t, e, r) { var i, o = r(6); void 0 === (i = "function" == typeof (i = o) ? i.call(e, r, e, t) : i) || (t.exports = i); },
  6: function (t) { t.exports = function () { return 1; }; }"#;
    let modules = raw_modules(&chunk_with_library("", table, STARTUP));
    assert!(
        filenames(&modules).contains(&"module-40/module-5.js"),
        "{:?}",
        filenames(&modules)
    );
}

#[test]
fn a_library_inside_a_library_splits_again() {
    let inner = r#"
  5: function (t, e, r) { t.exports = r(6); },
  6: function (t) {
    t.exports = (function () {
      var t = { 8: function (t, e, r) { t.exports = r(9) + 1; }, 9: function (t) { t.exports = 41; } }, e = {};
      return (function r(n) {
        var i = e[n];
        if (void 0 !== i) return i.exports;
        var a = (e[n] = { exports: {} });
        return t[n](a, a.exports, r), a.exports;
      })(8);
    })();
  }"#;
    let modules = expect_unpack(&chunk_with_library("", inner, STARTUP));
    let names = filenames(&modules);
    assert!(
        names.contains(&"module-40/module-6/module-8.js")
            && names.contains(&"module-40/module-6/module-9.js"),
        "{names:?}"
    );
}

#[test]
fn a_provided_binding_and_nested_ids_link_across_inputs() {
    // `50` lives in both chunks' id space: the outer 5 must not be taken for
    // the library's own module 5, and the provided 60 is in the other input.
    let table = r#"
  5: function (t, e, r) { t.exports = n.from(r(6)); },
  6: function (t) { t.exports = "six"; }"#;
    let library = chunk_with_library("var n = r(60).Buffer;", table, STARTUP);
    let other = r#"(self.webpackChunkapp = self.webpackChunkapp || []).push([[8], {
  5: function (t, e) { e.outer = "five"; },
  60: function (t, e) { e.Buffer = { from: function (v) { return v; } }; },
  70: function (t, e, r) { e.five = r(5).outer; }
}]);"#;
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "7.js".to_string(),
                source: library.to_string(),
            },
            UnpackInput {
                filename: "8.js".to_string(),
                source: other.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("unpack should succeed");
    assert!(!output.has_errors(), "{:?}", output.warnings);
    let modules = output.modules;
    let entry = code(&modules, "module-40/module-5.js");
    assert!(entry.contains(r#""../module-60.js""#), "{entry}");
    assert!(entry.contains(r#""./module-6.js""#), "{entry}");
    let consumer = code(&modules, "module-70.js");
    assert!(consumer.contains(r#""./module-5.js""#), "{consumer}");
}

#[track_caller]
fn assert_stays_whole(source: &str) {
    let modules = raw_modules(source);
    assert_eq!(filenames(&modules), ["module-40.js", "module-50.js"]);
    let parent = code(&modules, "module-40.js");
    assert!(parent.contains("hasOwnProperty"), "{parent}");
}

#[test]
fn a_bootstrap_that_returns_something_else_stays_whole() {
    for startup in [
        // Startup code besides the entry module.
        r#"r.o = function (t, e) { return Object.prototype.hasOwnProperty.call(t, e); };
           return setup(), r(5);"#,
        r#"r.o = function (t, e) { return Object.prototype.hasOwnProperty.call(t, e); };
           var n = r(6); return r(5);"#,
        // Not the entry module's exports.
        r#"r.o = function (t, e) { return Object.prototype.hasOwnProperty.call(t, e); };
           return r(5).default;"#,
        r#"r.o = function (t, e) { return Object.prototype.hasOwnProperty.call(t, e); };
           r(5);"#,
    ] {
        assert_stays_whole(&chunk_with_library("", TABLE, startup));
    }
}

#[test]
fn factories_that_need_their_surroundings_stay_whole() {
    let table = |body: &str| format!("5: function (t, e, r) {{ {body} }}, 6: function () {{}}");
    for (prefix, body) in [
        // An outer binding that is not a plain load.
        ("var n = make();", "t.exports = n;"),
        ("var n = r(50).make(1);", "t.exports = n;"),
        // A written outer binding.
        ("var n = r(50); n = 1;", "t.exports = n;"),
        ("var n = r(50);", "n = 1; t.exports = n;"),
        // The outer factory's own parameters.
        ("", "t.exports = u;"),
        // An id the library's table lacks.
        ("", "t.exports = r(50);"),
        // Chunk loading and runtime ids of the library's own runtime.
        ("", "t.exports = r.e(7);"),
        ("", "t.exports = r.j;"),
        ("", "t.exports = r;"),
    ] {
        let source = chunk_with_library(prefix, &table(body), STARTUP)
            .replace("40: function (t, e, r) {", "40: function (t, u, r) {");
        assert_stays_whole(&source);
    }
}

#[test]
fn a_factory_reading_the_bootstrap_stays_whole() {
    let table = "5: function (n) { n.exports = e; }, 6: function () {}";
    assert_stays_whole(&chunk_with_library("", table, STARTUP));
}

#[test]
fn a_local_named_module_is_not_the_factory_module() {
    let source = chunk_with_library("var module = {};", TABLE, STARTUP)
        .replace("(t.exports = (function", "(module.exports = (function");
    assert_stays_whole(&source);
}
