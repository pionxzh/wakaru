//! webpack 5's `__webpack_require__.cw` CommonJS wrapper: each wrapped
//! CommonJS module splits into its own file and every accessor call becomes
//! `require()` of it.

use wakaru_core::driver::test_support::{unpack, unpack_raw};
use wakaru_core::{validate_output_modules, DecompileOptions};

fn raw_modules(source: &str) -> Vec<(String, String)> {
    let output = unpack_raw(
        source,
        &DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("raw unpack should succeed");
    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    output.modules
}

fn module<'a>(modules: &'a [(String, String)], filename: &str) -> &'a str {
    modules
        .iter()
        .find(|(name, _)| name == filename)
        .map(|(_, code)| code.as_str())
        .unwrap_or_else(|| {
            panic!(
                "missing {filename}, got {:?}",
                modules.iter().map(|(name, _)| name).collect::<Vec<_>>()
            )
        })
}

fn filenames(modules: &[(String, String)]) -> Vec<&str> {
    let mut names: Vec<&str> = modules.iter().map(|(name, _)| name.as_str()).collect();
    names.sort_unstable();
    names
}

/// Asserts the input stayed one file that still holds the wrapper.
fn assert_not_split(source: &str) {
    let modules = raw_modules(source);
    assert_eq!(
        modules.len(),
        1,
        "the bundle must stay one file, got {:?}",
        filenames(&modules)
    );
    assert!(
        modules[0].1.contains(".call("),
        "the runtime must stay, got:\n{}",
        modules[0].1
    );
}

const RUNTIME: &str = "(body) => {
    var mod;
    return () => {
      if (body) {
        var fn = body;
        body = 0;
        mod = { exports: {} };
        fn.call(mod.exports, mod, mod.exports);
      }
      return mod.exports;
    };
  }";

/// The unminified bootstrap around `wrapped`, which declares the accessors
/// with `__webpack_require__.cw`, and `entry`.
fn unminified(wrapped: &str, entry: &str) -> String {
    format!(
        "(() => {{
  \"use strict\";
  const __webpack_require__ = {{}};
  __webpack_require__.cw = {RUNTIME};
{wrapped}
{entry}
}})();
"
    )
}

const PROVIDER: &str = "
// MODULE: ./lib/provider.js
var provider_namespaceFn = /*#__PURE__*/__webpack_require__.cw(function(module, exports) {
exports.U9 = 0;
exports.$p = bump;
function bump() { exports.U9 += 1; }
exports.Ay = class Widget {
  constructor(name) { this.name = name; }
  label() { return \"widget:\" + this.name; }
};
});
";

const CONSUMER: &str = "
provider_namespaceFn();
function run() {
  const before = (provider_namespaceFn().U9);
  (0,provider_namespaceFn().$p)();
  return [new (provider_namespaceFn().Ay)(\"x\").label(), before];
}
globalThis.sink = Object.freeze({ get run() { return run; } });
";

#[test]
fn unminified_wrapper_splits_into_its_module_comment_path() {
    let modules = raw_modules(&unminified(PROVIDER, CONSUMER));
    assert_eq!(filenames(&modules), ["entry.js", "lib/provider.js"]);

    let provider = module(&modules, "lib/provider.js");
    assert!(
        provider.contains("exports.U9 = 0") && provider.contains("exports.U9 += 1"),
        "the body becomes the module, got:\n{provider}"
    );
    assert!(
        provider.trim_start().starts_with("\"use strict\""),
        "the body ran in the strict bootstrap and stays strict, got:\n{provider}"
    );

    let entry = module(&modules, "entry.js");
    assert!(
        !entry.contains(".cw")
            && !entry.contains("fn.call")
            && !entry.contains("__webpack_require__"),
        "the runtime and the unused require scope leave entry.js, got:\n{entry}"
    );
    // The import-position stub runs first, so it becomes a binding that every
    // later accessor call reads.
    assert!(
        entry.contains("var provider_namespaceFn = require(\"./lib/provider.js\");"),
        "got:\n{entry}"
    );
    assert_eq!(entry.matches("require(").count(), 1, "got:\n{entry}");
    assert!(
        entry.contains("provider_namespaceFn.U9")
            && entry.contains("new provider_namespaceFn.Ay(\"x\")")
            && !entry.contains("provider_namespaceFn()"),
        "got:\n{entry}"
    );
    let stub = entry.find("= require(").unwrap();
    assert!(stub < entry.find("function run").unwrap(), "got:\n{entry}");
}

#[test]
fn accessor_calls_stay_requires_when_the_body_replaces_its_exports_later() {
    // A later call would return the replaced exports; a binding would not.
    let modules = raw_modules(&unminified(
        "var provider_namespaceFn = __webpack_require__.cw(function(module, exports) {
  exports.ready = false;
  setTimeout(() => { module.exports = { ready: true }; });
});",
        "provider_namespaceFn();\nglobalThis.check = () => provider_namespaceFn().ready;",
    ));
    let entry = module(&modules, "entry.js");
    assert_eq!(
        entry.matches("require(\"./module-cw-0.js\")").count(),
        2,
        "got:\n{entry}"
    );
}

#[test]
fn accessor_calls_stay_requires_when_code_runs_before_the_stub() {
    // `setup` could call the accessor before the stub does.
    let modules = raw_modules(&unminified(
        PROVIDER,
        "function setup() { return provider_namespaceFn().U9; }
globalThis.early = setup();
provider_namespaceFn();
globalThis.late = provider_namespaceFn().U9;",
    ));
    let entry = module(&modules, "entry.js");
    assert!(
        !entry.contains("var provider_namespaceFn")
            && entry.matches("require(\"./lib/provider.js\")").count() == 3,
        "got:\n{entry}"
    );
}

#[test]
fn a_pass_through_load_binds_the_module_it_completes() {
    // The relay's body loads the helper on every run, so after the relay's
    // stub the helper is loaded too and the entry can bind it.
    let modules = raw_modules(&unminified(
        "var helper_namespaceFn = __webpack_require__.cw((__unused_webpack_module, exports) => {
  exports.describe = (value) => \"helper:\" + value;
});
var relay_namespaceFn = __webpack_require__.cw((module) => {
  module.exports = (helper_namespaceFn());
});",
        "relay_namespaceFn();
function run() { return (0, helper_namespaceFn().describe)(\"y\"); }
globalThis.sink = { run };",
    ));
    assert_eq!(
        filenames(&modules),
        ["entry.js", "module-cw-0.js", "module-cw-1.js"]
    );
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("var relay_namespaceFn = require(\"./module-cw-1.js\");")
            && entry.contains("var helper_namespaceFn = require(\"./module-cw-0.js\");")
            && entry.contains("(0, helper_namespaceFn.describe)"),
        "got:\n{entry}"
    );
    let relay = module(&modules, "module-cw-1.js");
    assert!(
        relay.contains("module.exports = require(\"./module-cw-0.js\")"),
        "got:\n{relay}"
    );
}

#[test]
fn minified_inline_runtime_splits() {
    // Terser inlines the runtime into its only call.
    let source = r#"(()=>{"use strict";var r=(r=>{var t;return()=>{if(r){var e=r;r=0,t={exports:{}},e.call(t.exports,t,t.exports)}return t.exports}})(function(r,t){function e(r){return"label:"+r}t.U9=void 0,t.$p=function(){t.U9+=1},t.B$=e,t.U9=0,t.Ay=class{constructor(r){this.name=r}label(){return e(this.name)}}});function t(){const t=r().U9;return(0,r().$p)(),[new(r().Ay)("x").label(),(0,r().B$)("x"),t,r().U9]}r(),globalThis.sink=Object.freeze({get run(){return t}})})();"#;
    let modules = raw_modules(source);
    assert_eq!(filenames(&modules), ["entry.js", "module-cw-0.js"]);

    let provider = module(&modules, "module-cw-0.js");
    assert!(
        provider.contains("exports.U9 = 0") && provider.contains("exports.$p"),
        "the factory parameters become module and exports, got:\n{provider}"
    );
    let entry = module(&modules, "entry.js");
    // The stub leads a comma sequence after a function declaration; the
    // sequence splits at it.
    assert!(
        entry.contains("var r = require(\"./module-cw-0.js\");\nglobalThis.sink")
            && entry.contains("const t = r.U9")
            && !entry.contains("r()")
            && !entry.contains(".call("),
        "got:\n{entry}"
    );
}

#[test]
fn shared_runtime_binding_and_module_exports_reassignment() {
    // Terser with several wrapped modules keeps the runtime in a binding.
    // The second body replaces its exports, which the accessor returns.
    let source = r#"(()=>{"use strict";const t=t=>{var r;return()=>{if(t){var e=t;t=0,r={exports:{}},e.call(r.exports,r,r.exports)}return r.exports}};var r=t(function(t,r){r.describe=function(t){return"helper:"+t}}),e=t(function(t,e){t.exports=r()});e();const{describe:n}=e();globalThis.sink={run:n}})();"#;
    let modules = raw_modules(source);
    assert_eq!(
        filenames(&modules),
        ["entry.js", "module-cw-0.js", "module-cw-1.js"]
    );
    let relay = module(&modules, "module-cw-1.js");
    assert!(
        relay.contains("module.exports = require(\"./module-cw-0.js\")"),
        "a call inside a wrapped body becomes a require too, got:\n{relay}"
    );
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("var e = require(\"./module-cw-1.js\");")
            && entry.contains("} = e;")
            && !entry.contains("const t"),
        "the runtime binding leaves with its accessors, got:\n{entry}"
    );
}

#[test]
fn runtime_in_object_literal_keeps_the_other_helpers() {
    let source = r#"(()=>{"use strict";const e={n:t=>{const n=t&&t.__esModule?()=>t.default:()=>t;return e.d(n,{a:n}),n},cw:e=>{var t;return()=>{if(e){var n=e;e=0,t={exports:{}},n.call(t.exports,t,t.exports)}return t.exports}},d:(t,n)=>{for(var r in n)e.o(n,r)&&!e.o(t,r)&&Object.defineProperty(t,r,{enumerable:!0,get:n[r]})},o:(e,t)=>Object.prototype.hasOwnProperty.call(e,t)};var t=e.cw(function(e,t){t.value=1});function n(){return n.c||(n.c=e.n(t()))}t(),globalThis.sink={run:()=>[n()(),t().value]}})();"#;
    let modules = raw_modules(source);
    assert_eq!(filenames(&modules), ["entry.js", "module-cw-0.js"]);
    let entry = module(&modules, "entry.js");
    // `e.n` reads the provider's `__esModule` marker, so the accessor calls
    // stay requires of the CommonJS exports.
    assert!(
        entry.contains("e.n(require(\"./module-cw-0.js\"))")
            && entry.contains("require(\"./module-cw-0.js\").value")
            && entry.contains("d: ")
            && entry.contains("o: ")
            && !entry.contains("cw:"),
        "only the wrapper runtime leaves the require-scope object, got:\n{entry}"
    );
}

#[test]
fn full_pipeline_recovers_the_provider_module() {
    let output = unpack(
        &unminified(PROVIDER, CONSUMER),
        DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    let modules = output.modules;
    assert_eq!(filenames(&modules), ["entry.js", "lib/provider.js"]);
    let provider = module(&modules, "lib/provider.js");
    assert!(
        provider.contains("export"),
        "the provider becomes a module with exports, got:\n{provider}"
    );
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("./lib/provider.js") && !entry.contains("namespaceFn"),
        "got:\n{entry}"
    );
}

// ========================================================================
// An accessor whose module exports a function: `X()()`
// ========================================================================

/// The fully decompiled modules of `source`, which must form a valid graph.
fn validated_modules(source: &str) -> Vec<(String, String)> {
    let output = unpack(
        source,
        DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    assert_eq!(validate_output_modules(&output.modules), vec![]);
    output.modules
}

/// The local name of `entry`'s default import of `specifier`.
fn default_import<'a>(entry: &'a str, specifier: &str) -> &'a str {
    let suffix = format!(" from \"{specifier}\";");
    entry
        .lines()
        .find_map(|line| line.strip_prefix("import ")?.strip_suffix(suffix.as_str()))
        .unwrap_or_else(|| panic!("no default import of {specifier}, got:\n{entry}"))
}

// shape: producer webpack@5.113.0 mode production (default optimization),
// Terser inlines the runtime into its only call
const INLINE_CALLED_EXPORT: &str = r#"(()=>{"use strict";var r=(r=>{var t;return()=>{if(r){var e=r;r=0,t={exports:{}},e.call(t.exports,t,t.exports)}return t.exports}})(r=>{var t=0;r.exports=function(){return"label:"+(t+=1)+":"+(void 0===this)}});r(),globalThis.result=[r()(),typeof r(),r()()].join()})();"#;

#[test]
fn call_of_an_accessor_result_stays_a_call_of_the_binding() {
    // `r()` is the exports, a function; `r()()` calls it. Once the stub
    // binds `r` to the exports, `r()()` is `r()`, not `r`.
    let modules = raw_modules(INLINE_CALLED_EXPORT);
    assert_eq!(filenames(&modules), ["entry.js", "module-cw-0.js"]);
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("var r = require(\"./module-cw-0.js\");")
            && entry.matches("    r(),").count() == 1
            && entry.contains("typeof r,")
            && entry.contains("    r()\n"),
        "got:\n{entry}"
    );
    assert_eq!(validate_output_modules(&modules), vec![]);

    let modules = validated_modules(INLINE_CALLED_EXPORT);
    let entry = module(&modules, "entry.js");
    let local = default_import(entry, "./module-cw-0.js");
    assert_eq!(
        entry.matches(&format!("{local}()")).count(),
        2,
        "got:\n{entry}"
    );
    assert!(entry.contains(&format!("typeof {local},")), "got:\n{entry}");
}

#[test]
fn call_of_an_accessor_result_in_a_shared_runtime_bundle() {
    // shape: producer webpack@5.113.0 mode production (default optimization),
    // two wrapped modules, Terser keeps the runtime in a binding
    let source = r#"(()=>{"use strict";const r=r=>{var e;return()=>{if(r){var t=r;r=0,e={exports:{}},t.call(e.exports,e,e.exports)}return e.exports}};var e=r(r=>{var e=0;r.exports=function(){return"label:"+(e+=1)+":"+(void 0===this)}}),t=r((r,e)=>{e.read=function(){return"meter:"+(this===e)},e.level=7});e(),t(),globalThis.result=[e()(),(0,t().read)(),t().level,t().read(),e()()].join()})();"#;
    let modules = raw_modules(source);
    assert_eq!(
        filenames(&modules),
        ["entry.js", "module-cw-0.js", "module-cw-1.js"]
    );
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("var e = require(\"./module-cw-0.js\");")
            && entry.contains("var t = require(\"./module-cw-1.js\");")
            && entry.matches("    e()").count() == 2
            && entry.contains("(0, t.read)()")
            && entry.contains("t.read()"),
        "got:\n{entry}"
    );
    assert_eq!(validate_output_modules(&modules), vec![]);

    let modules = validated_modules(source);
    let entry = module(&modules, "entry.js");
    let local = default_import(entry, "./module-cw-0.js");
    assert_eq!(
        entry.matches(&format!("{local}()")).count(),
        2,
        "got:\n{entry}"
    );
}

#[test]
fn call_of_an_accessor_result_from_two_concatenated_importers() {
    // Two concatenated modules import the same wrapped module; Terser inlines
    // one importer's function and the other's expression.
    // shape: producer webpack@5.113.0 mode production (default optimization)
    let source = r#"(()=>{"use strict";var r=(r=>{var t;return()=>{if(r){var e=r;r=0,t={exports:{}},e.call(t.exports,t,t.exports)}return t.exports}})(r=>{var t=0;r.exports=function(){return"label:"+(t+=1)+":"+(void 0===this)}});r();const t=()=>"L"+r()();globalThis.result=[t(),"R"+r()(),t()].join()})();"#;
    let modules = raw_modules(source);
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("const t = ()=>\"L\" + r();") && entry.contains("\"R\" + r(),"),
        "got:\n{entry}"
    );
    assert_eq!(validate_output_modules(&modules), vec![]);

    let modules = validated_modules(source);
    let entry = module(&modules, "entry.js");
    let local = default_import(entry, "./module-cw-0.js");
    assert_eq!(
        entry.matches(&format!("{local}()")).count(),
        2,
        "got:\n{entry}"
    );
}

#[test]
fn call_of_an_accessor_result_in_the_unminified_runtime() {
    // shape: producer webpack@5.113.0 mode development, concatenateModules
    let source = unminified(
        "
// MODULE: ./src/counter.cjs
var counter_namespaceFn = /*#__PURE__*/__webpack_require__.cw((module) => {
var calls = 0;
module.exports = function makeLabel() { calls += 1; return \"label:\" + calls + \":\" + (this === undefined); };
});
",
        "counter_namespaceFn();
globalThis.result = [counter_namespaceFn()(), typeof (counter_namespaceFn()), counter_namespaceFn()()].join();",
    );
    let modules = raw_modules(&source);
    assert_eq!(filenames(&modules), ["entry.js", "src/counter.cjs"]);
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("var counter_namespaceFn = require(\"./src/counter.cjs\");")
            && entry.matches("counter_namespaceFn()").count() == 2
            && entry.contains("typeof counter_namespaceFn,"),
        "got:\n{entry}"
    );
    assert_eq!(validate_output_modules(&modules), vec![]);
}

#[test]
fn call_of_an_accessor_result_stays_a_call_of_the_require() {
    // When the accessor calls stay `require()` calls, `X()()` is
    // `require(…)()`.
    let modules = raw_modules(&unminified(
        "var provider_namespaceFn = __webpack_require__.cw(function(module, exports) {
  module.exports = () => \"ready\";
  setTimeout(() => { module.exports = () => \"later\"; });
});",
        "provider_namespaceFn();\nglobalThis.check = () => provider_namespaceFn()();",
    ));
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("require(\"./module-cw-0.js\")()"),
        "got:\n{entry}"
    );
}

#[test]
fn accessor_used_as_a_value_keeps_the_bundle_whole() {
    assert_not_split(&unminified(
        PROVIDER,
        "provider_namespaceFn();\nglobalThis.keep = provider_namespaceFn;",
    ));
}

#[test]
fn accessor_called_with_arguments_keeps_the_bundle_whole() {
    assert_not_split(&unminified(
        PROVIDER,
        "globalThis.v = provider_namespaceFn(1).U9;",
    ));
}

#[test]
fn reassigned_accessor_keeps_the_bundle_whole() {
    assert_not_split(&unminified(
        PROVIDER,
        "provider_namespaceFn = () => ({});\nglobalThis.v = provider_namespaceFn().U9;",
    ));
}

#[test]
fn body_reading_a_bootstrap_binding_keeps_the_bundle_whole() {
    assert_not_split(&unminified(
        "const shared = { n: 1 };
var provider_namespaceFn = __webpack_require__.cw(function(module, exports) {
  exports.n = shared.n;
});",
        "globalThis.v = provider_namespaceFn().n;",
    ));
}

#[test]
fn body_reading_the_require_scope_object_keeps_the_bundle_whole() {
    assert_not_split(&unminified(
        "var provider_namespaceFn = __webpack_require__.cw(function(module, exports) {
  exports.global = __webpack_require__.g;
});",
        "globalThis.v = provider_namespaceFn().global;",
    ));
}

#[test]
fn arrow_body_reading_this_keeps_the_bundle_whole() {
    // An arrow's `this` is the bootstrap's, not the exports object.
    assert_not_split(&unminified(
        "var provider_namespaceFn = __webpack_require__.cw((module, exports) => {
  exports.self = this;
});",
        "globalThis.v = provider_namespaceFn().self;",
    ));
}

#[test]
fn function_body_reading_this_splits() {
    // A function body's `this` is the exports object, as in a CommonJS file.
    let modules = raw_modules(&unminified(
        "var provider_namespaceFn = __webpack_require__.cw(function(module, exports) {
  exports.self = this === exports;
});",
        "globalThis.v = provider_namespaceFn().self;",
    ));
    assert_eq!(filenames(&modules), ["entry.js", "module-cw-0.js"]);
}

#[test]
fn body_reading_arguments_keeps_the_bundle_whole() {
    assert_not_split(&unminified(
        "var provider_namespaceFn = __webpack_require__.cw(function(module, exports) {
  exports.count = arguments.length;
});",
        "globalThis.v = provider_namespaceFn().count;",
    ));
}

#[test]
fn bootstrap_this_keeps_the_bundle_whole() {
    assert_not_split(&unminified(
        PROVIDER,
        "globalThis.v = [provider_namespaceFn().U9, this];",
    ));
}

#[test]
fn bootstrap_binding_named_require_keeps_the_bundle_whole() {
    assert_not_split(&unminified(
        PROVIDER,
        "function load(require) { return require; }\nglobalThis.v = [provider_namespaceFn().U9, load];",
    ));
}

#[test]
fn replaced_runtime_member_keeps_the_bundle_whole() {
    // A later write could make the accessor something else.
    assert_not_split(&unminified(
        PROVIDER,
        "__webpack_require__.cw = (f) => f;\nglobalThis.v = provider_namespaceFn().U9;",
    ));
}

#[test]
fn escaping_require_scope_object_keeps_the_bundle_whole() {
    assert_not_split(&unminified(
        PROVIDER,
        "globalThis.scope = __webpack_require__;\nglobalThis.v = provider_namespaceFn().U9;",
    ));
}

// ========================================================================
// Wrapped modules beside a module table
// ========================================================================

/// A minified bootstrap with a module table (module 10, CommonJS, and module
/// 20, which replaces its exports later) around `startup`, which runs after
/// webpack's runtime helpers on the require function `n`.
// shape: producer webpack@5.112.2 mode production, concatenateModules, Terser
// (the table, the `n.cw` install, and the declarations reduced to a minimum)
fn table_bootstrap(startup: &str) -> String {
    format!(
        "(()=>{{\"use strict\";var e={{10(e,t){{t.tag=function(e){{return\"[\"+e+\"]\"}}}},\
20(e,t){{e.exports={{v:1}},globalThis.later=()=>{{e.exports={{v:2}}}}}}}};\
const t={{}};function n(o){{const s=t[o];if(void 0!==s)return s.exports;\
const r=t[o]={{exports:{{}}}};return e[o].call(r.exports,r,r.exports,n),r.exports}}\
n.m=e,n.cw=e=>{{var t;return()=>{{if(e){{var n=e;e=0,t={{exports:{{}}}},n.call(t.exports,t,t.exports)}}return t.exports}}}},\
n.d=(e,t)=>{{for(var o in t)n.o(t,o)&&!n.o(e,o)&&Object.defineProperty(e,o,{{enumerable:!0,get:t[o]}})}},\
n.o=(e,t)=>Object.prototype.hasOwnProperty.call(e,t),\
n.r=e=>{{Object.defineProperty(e,\"__esModule\",{{value:!0}})}};\
{startup}}})();"
    )
}

/// Asserts the table split without moving a wrapped module: the wrappers
/// stay in entry.js, each built by a copy of the runtime, since entry.js no
/// longer holds the runtime member.
fn assert_wrappers_stay(source: &str) {
    let modules = raw_modules(source);
    assert!(
        filenames(&modules).contains(&"module-10.js")
            && !filenames(&modules)
                .iter()
                .any(|name| name.starts_with("module-cw")),
        "the table splits, the wrapped modules stay, got {:?}",
        filenames(&modules)
    );
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("n.call(t.exports, t, t.exports)") && !entry.contains(".cw"),
        "got:\n{entry}"
    );
}

/// A wrapped ES module exporting through `n.d`, an accessor of table module
/// 10 it reads, and the entry code that requires it.
const TABLE_STARTUP: &str = "var a=()=>n(10),o=n.cw(function(e,t){n.r(t),\
n.d(t,{label:()=>s});function s(e){return(0,a().tag)(\"widget:\"+e)}});\
const i=o();globalThis.sink={run:()=>i.label(\"x\")};";

#[test]
fn table_wrapped_body_becomes_a_table_module() {
    let modules = raw_modules(&table_bootstrap(TABLE_STARTUP));
    assert_eq!(
        filenames(&modules),
        ["entry.js", "module-10.js", "module-20.js", "module-cw-0.js"]
    );
    let wrapped = module(&modules, "module-cw-0.js");
    assert!(
        wrapped.contains("require.r(exports)")
            && wrapped.contains("require.d(exports")
            && wrapped.contains("require(\"./module-10.js\").tag")
            && !wrapped.contains("a()"),
        "the body is a factory of the table and the accessor call a require, got:\n{wrapped}"
    );
    assert!(
        wrapped.trim_start().starts_with("\"use strict\""),
        "got:\n{wrapped}"
    );
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("const i = require(\"./module-cw-0.js\")")
            && !entry.contains(".cw")
            && !entry.contains("n(10)"),
        "got:\n{entry}"
    );
}

#[test]
fn table_wrapped_esm_body_with_array_define_becomes_esm() {
    // webpack 5.108+ defines a harmony export with a fixed value through the
    // array form of `require.d`.
    // shape: producer webpack@5.112.2 mode production, concatenateModules
    let source = table_bootstrap(
        "var o=n.cw(function(e,t){n.r(t),n.d(t,[\"A\",0,\"circle\",\"b\",0,()=>1])});\
const i=o();globalThis.sink={run:()=>[i.A,i.b()]};",
    );
    let output = unpack(
        &source,
        DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    let wrapped = module(&output.modules, "module-cw-0.js");
    assert!(
        wrapped.contains("export") && !wrapped.contains("require.d"),
        "the harmony exports become ESM exports, got:\n{wrapped}"
    );
    let entry = module(&output.modules, "entry.js");
    assert!(
        entry.contains("./module-cw-0.js") && !entry.contains(".cw"),
        "got:\n{entry}"
    );
}

#[test]
fn table_wrapper_reading_another_wrapper_requires_it() {
    let modules = raw_modules(&table_bootstrap(
        "var o=n.cw(function(e,t){t.label=e=>\"widget:\"+e}),\
s=n.cw(function(e,t){t.run=()=>(0,o().label)(\"x\")});\
globalThis.sink={run:()=>s().run()};",
    ));
    assert_eq!(
        filenames(&modules),
        [
            "entry.js",
            "module-10.js",
            "module-20.js",
            "module-cw-0.js",
            "module-cw-1.js"
        ]
    );
    let second = module(&modules, "module-cw-1.js");
    assert!(
        second.contains("require(\"./module-cw-0.js\").label"),
        "got:\n{second}"
    );
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("require(\"./module-cw-1.js\").run()"),
        "got:\n{entry}"
    );
}

#[test]
fn table_wrapper_called_where_it_is_built_splits() {
    // Terser inlines a one-use accessor into its call, here inside the
    // startup IIFE.
    let modules = raw_modules(&table_bootstrap(
        "(()=>{\"use strict\";n.cw(function(e,t){globalThis.polyfilled||(globalThis.polyfilled=!0)})();\
var i=n(10);globalThis.sink={run:()=>(0,i.tag)(\"x\")}})();",
    ));
    assert!(
        filenames(&modules).contains(&"module-cw-0.js"),
        "got {:?}",
        filenames(&modules)
    );
    let wrapped = module(&modules, "module-cw-0.js");
    assert!(wrapped.contains("globalThis.polyfilled"), "got:\n{wrapped}");
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("require(\"./module-cw-0.js\")") && !entry.contains(".cw"),
        "got:\n{entry}"
    );
}

#[test]
fn table_wrappers_in_a_startup_iife_before_a_library_assignment_split() {
    // `output.library` with an assignment type writes the exports after the
    // startup IIFE: `let x = {}; (() => {…})(); Lib = x;`.
    // shape: hypothetical (the startup of the table bootstrap above moved
    // into an IIFE followed by an `output.library` assignment)
    let modules = raw_modules(&table_bootstrap(
        "let x={};(()=>{\"use strict\";var a=()=>n(10),o=n.cw(function(e,t){t.label=function(e){return(0,a().tag)(e)}});\
globalThis.sink={run:()=>o().label(\"x\")}})();globalThis.Lib=x;",
    ));
    assert!(
        filenames(&modules).contains(&"module-cw-0.js"),
        "got {:?}",
        filenames(&modules)
    );
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("require(\"./module-cw-0.js\")")
            && !entry.contains(".cw")
            && entry.contains("globalThis.Lib"),
        "the wrapper leaves the IIFE and the assignment after it stays, got:\n{entry}"
    );
}

#[test]
fn table_namespace_object_a_body_reads_becomes_a_module() {
    // webpack declares a namespace object for `import * as ns` of a wrapped
    // module beside the accessors; its getters call the accessor.
    // shape: producer webpack@5.112.2 mode production, concatenateModules
    let modules = raw_modules(&table_bootstrap(
        "var o=n.cw(function(e,t){n.r(t),n.d(t,{circle:()=>s});const s=\"circle\"}),c={};\
n.r(c),n.d(c,{circle:()=>o().circle});\
var l=n.cw(function(e,t){n.d(t,{kinds:()=>s});function s(){return Object.keys(c)}});\
const i=l();globalThis.sink={run:()=>i.kinds()};",
    ));
    let namespace = module(&modules, "module-cw-namespace-0.js");
    assert!(
        namespace.contains("require.r(exports)")
            && namespace.contains("require(\"./module-cw-0.js\").circle"),
        "the namespace object is a module of its own, got:\n{namespace}"
    );
    let reader = module(&modules, "module-cw-1.js");
    assert!(
        reader.contains("Object.keys(require(\"./module-cw-namespace-0.js\"))"),
        "got:\n{reader}"
    );
}

#[test]
fn table_loaded_binding_a_body_reads_becomes_a_require() {
    let modules = raw_modules(&table_bootstrap(
        "var o=n.cw(function(e,t){t.run=()=>(0,q.tag)(\"x\")});\
var q=n(10);globalThis.sink={run:()=>o().run()};",
    ));
    let wrapped = module(&modules, "module-cw-0.js");
    assert!(
        wrapped.contains("require(\"./module-10.js\").tag") && !wrapped.contains("q."),
        "got:\n{wrapped}"
    );
}

#[test]
fn table_loaded_binding_of_a_module_that_replaces_its_exports_later_stays() {
    // Module 20 replaces `module.exports` after it loads: the binding keeps
    // the first object, a fresh load would return the second.
    assert_wrappers_stay(&table_bootstrap(
        "var o=n.cw(function(e,t){t.run=()=>q.v});\
var q=n(20);globalThis.sink={run:()=>o().run()};",
    ));
}

#[test]
fn table_accessor_used_as_a_value_keeps_the_wrappers() {
    assert_wrappers_stay(&table_bootstrap(&format!(
        "{TABLE_STARTUP}globalThis.keep=o;"
    )));
}

#[test]
fn table_body_reading_another_bootstrap_binding_keeps_the_wrappers() {
    assert_wrappers_stay(&table_bootstrap(
        "var k=[1],o=n.cw(function(e,t){t.run=()=>k[0]});globalThis.sink={run:()=>o().run()};",
    ));
}

#[test]
fn table_body_reading_arguments_keeps_the_wrappers() {
    assert_wrappers_stay(&table_bootstrap(
        "var o=n.cw(function(e,t){t.count=arguments.length});globalThis.sink={run:()=>o().count};",
    ));
}

#[test]
fn table_arrow_body_reading_this_keeps_the_wrappers() {
    assert_wrappers_stay(&table_bootstrap(
        "var o=n.cw((e,t)=>{t.self=this});globalThis.sink={run:()=>o().self};",
    ));
}

#[test]
fn table_accessor_called_before_it_is_declared_keeps_the_wrappers() {
    // `o()` runs before `s` is defined: the original throws there.
    assert_wrappers_stay(&table_bootstrap(
        "var o=n.cw(function(e,t){t.run=()=>s().v});globalThis.early=o().run;\
var s=n.cw(function(e,t){t.v=1});globalThis.sink={run:()=>o().run()};",
    ));
}

#[test]
fn table_module_reaching_entry_code_keeps_the_wrappers() {
    // Module 30 can call the entry function, which calls an accessor, from
    // wherever it loads.
    assert_wrappers_stay(
        &table_bootstrap(&format!(
            "{TABLE_STARTUP}function g(){{return o().label(\"y\")}}"
        ))
        .replacen("20(e,t){", "30(e,t){t.f=()=>g()},20(e,t){", 1),
    );
}

#[test]
fn table_replaced_runtime_member_keeps_the_bundle_whole() {
    // The wrappers cannot move, and entry.js could not hold the runtime the
    // later write replaces: the input stays one file.
    assert_not_split(&table_bootstrap(&format!("{TABLE_STARTUP}n.cw=e=>e;")));
}

#[test]
fn table_runtime_member_read_as_a_value_keeps_the_bundle_whole() {
    // shape: hypothetical
    assert_not_split(&table_bootstrap(&format!(
        "{TABLE_STARTUP}globalThis.wrap=n.cw;"
    )));
}

#[test]
fn table_written_require_function_keeps_the_bundle_whole() {
    // After the write, `n.cw` reads another object; a copy of the runtime
    // would not.
    assert_not_split(&table_bootstrap(&format!(
        "{TABLE_STARTUP}globalThis.reset=()=>{{n=null}};"
    )));
}

#[test]
fn table_import_stub_becomes_a_binding() {
    let modules = raw_modules(&table_bootstrap(
        "var o=n.cw(function(e,t){t.v=1});o();globalThis.sink={run:()=>o().v};",
    ));
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("var o = require(\"./module-cw-0.js\")")
            && entry.contains("o.v")
            && !entry.contains("o()"),
        "got:\n{entry}"
    );
}

// ========================================================================
// Table module loads merged into the wrapper declarations
// ========================================================================

// shape: producer webpack@5.113.0 mode production (default optimization),
// target node: Terser merges the wrapper and the load of a table module
// into one declaration
const MERGED_LOAD: &str = r#"(()=>{var r={338(r,t){t.E=3,t.W=function(){return 2*t.E}}};const t={};function o(e){const s=t[e];if(void 0!==s)return s.exports;const n=t[e]={exports:{}};return r[e](n,n.exports,o),n.exports}o.cw=r=>{var t;return()=>{if(r){var o=r;r=0,t={exports:{}},o.call(t.exports,t,t.exports)}return t.exports}},(()=>{"use strict";var r=o.cw(r=>{var t=0;r.exports=function(){return"label:"+(t+=1)+":"+(void 0===this)}}),t=o(338);r(),globalThis.result=[t.E,(0,t.W)(),r()()].join()})()})();"#;

#[test]
fn table_wrapper_merged_with_a_table_load_splits() {
    let modules = raw_modules(MERGED_LOAD);
    assert_eq!(
        filenames(&modules),
        ["entry.js", "module-338.js", "module-cw-0.js"]
    );
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("var t = require(\"./module-338.js\");")
            && entry.contains("var r = require(\"./module-cw-0.js\");")
            && !entry.contains(".cw"),
        "got:\n{entry}"
    );
    assert_eq!(validate_output_modules(&modules), vec![]);

    let modules = validated_modules(MERGED_LOAD);
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("./module-cw-0.js") && !entry.contains(".cw"),
        "got:\n{entry}"
    );
}

#[test]
fn table_wrappers_merged_with_a_load_before_another_load_split() {
    // Two wrappers and a load in one declaration, then the first stub, a
    // second load, and the second stub.
    // shape: producer webpack@5.113.0 mode production (default optimization),
    // target node
    let source = r#"(()=>{var r={338(r,t){t.E=3,t.W=function(){return 2*t.E}},566(r,t){t.V=4}};const t={};function e(o){const n=t[o];if(void 0!==n)return n.exports;const s=t[o]={exports:{}};return r[o](s,s.exports,e),s.exports}e.cw=r=>{var t;return()=>{if(r){var e=r;r=0,t={exports:{}},e.call(t.exports,t,t.exports)}return t.exports}},(()=>{"use strict";var r=e.cw(r=>{var t=0;r.exports=function(){return"label:"+(t+=1)+":"+(void 0===this)}}),t=e.cw((r,t)=>{t.read=function(){return"meter:"+(this===t)},t.level=7}),o=e(566);r();var n=e(338);t(),globalThis.result=[o.V,r()(),(0,n.W)(),(0,t().read)(),r()()].join()})()})();"#;
    let modules = raw_modules(source);
    assert_eq!(
        filenames(&modules),
        [
            "entry.js",
            "module-338.js",
            "module-566.js",
            "module-cw-0.js",
            "module-cw-1.js"
        ]
    );
    let entry = module(&modules, "entry.js");
    let order: Vec<usize> = [
        "require(\"./module-566.js\")",
        "require(\"./module-cw-0.js\")",
        "require(\"./module-338.js\")",
        "require(\"./module-cw-1.js\")",
    ]
    .iter()
    .map(|load| {
        entry
            .find(load)
            .unwrap_or_else(|| panic!("no {load}, got:\n{entry}"))
    })
    .collect();
    assert!(
        order.is_sorted() && !entry.contains(".cw"),
        "the loads keep their order, got:\n{entry}"
    );
    assert_eq!(validate_output_modules(&modules), vec![]);
    validated_modules(source);
}

#[test]
fn table_wrapper_merged_with_a_load_and_an_interop_namespace_splits() {
    // `o = r.t(t, 2)` in the same declaration calls a runtime helper.
    // shape: producer webpack@5.113.0 mode production (default optimization),
    // target node, `import * as ns` of a CommonJS module
    let source = r#"(()=>{var e={338(e,t){t.size=3,t.area=function(){return 2*t.size}}};const t={};function r(o){const n=t[o];if(void 0!==n)return n.exports;const s=t[o]={exports:{}};return e[o](s,s.exports,r),s.exports}r.cw=e=>{var t;return()=>{if(e){var r=e;e=0,t={exports:{}},r.call(t.exports,t,t.exports)}return t.exports}},(()=>{const e=Object.getPrototypeOf;let t;r.t=function(o,n){if(1&n&&(o=this(o)),8&n)return o;if("object"==typeof o&&o){if(4&n&&o.__esModule)return o;if(16&n&&"function"==typeof o.then)return o}const s=Object.create(null);r.r(s);const c=Object.create(null);t=t||[null,e({}),e([]),e(e)];for(var i=2&n&&o;("object"==typeof i||"function"==typeof i)&&!~t.indexOf(i);i=e(i))Object.getOwnPropertyNames(i).forEach(e=>c[e]=()=>o[e]);return c.default=()=>o,r.d(s,c),s}})(),r.d=(e,t)=>{for(var o in t)r.o(t,o)&&!r.o(e,o)&&Object.defineProperty(e,o,{enumerable:!0,get:t[o]})},r.o=(e,t)=>Object.prototype.hasOwnProperty.call(e,t),r.r=e=>{Object.defineProperties(e,{[Symbol.toStringTag]:{value:"Module"},__esModule:{value:!0}})},(()=>{"use strict";var e=r.cw(e=>{var t=0;e.exports=function(){return"label:"+(t+=1)+":"+(void 0===this)}}),t=r(338),o=r.t(t,2);e();const n={make:e(),ns:o};globalThis.result=[typeof o,e()(),n.make(),Object.keys(n.ns).sort().join("|"),n.ns.area()].join()})()})();"#;
    let modules = raw_modules(source);
    assert_eq!(
        filenames(&modules),
        ["entry.js", "module-338.js", "module-cw-0.js"]
    );
    let entry = module(&modules, "entry.js");
    assert!(!entry.contains(".cw"), "got:\n{entry}");
    assert_eq!(validate_output_modules(&modules), vec![]);

    // The namespace object holds `default`, the `exports` object: the
    // provider stays CommonJS, whose namespace import holds it too.
    let modules = validated_modules(source);
    assert_namespace_import_of_commonjs(&modules, "module-338.js");
}

/// Asserts entry.js reads `provider` through a namespace import and no
/// `require.t`, and `provider` stayed CommonJS.
fn assert_namespace_import_of_commonjs(modules: &[(String, String)], provider: &str) {
    let entry = module(modules, "entry.js");
    let specifier = format!("\"./{provider}\";");
    assert!(
        entry
            .lines()
            .any(|line| line.starts_with("import * as ") && line.ends_with(&specifier))
            && !entry.contains("require"),
        "got:\n{entry}"
    );
    let shapes = module(modules, provider);
    assert!(
        shapes.contains("exports.size") && !shapes.contains("export "),
        "got:\n{shapes}"
    );
}

/// An unminified concatenated entry that loads table module `id` (a
/// CommonJS provider) and builds its namespace object before the stub of
/// the wrapped module `wrapped`.
// shape: producer webpack@5.113.0 mode production, minimize false, target
// node (runtime comments dropped)
fn unminified_namespace_object(id: &str, wrapped: &str) -> String {
    format!(
        r#"(() => {{
var __webpack_modules__ = ({{
{id}
(__unused_webpack_module, exports) {{
exports.size = 3;
exports.area = function () {{ return exports.size * 2; }};
}}
}});
const __webpack_module_cache__ = {{}};
function __webpack_require__(moduleId) {{
	const cachedModule = __webpack_module_cache__[moduleId];
	if (cachedModule !== undefined) {{
		return cachedModule.exports;
	}}
	const module = __webpack_module_cache__[moduleId] = {{
		exports: {{}}
	}};
	__webpack_modules__[moduleId](module, module.exports, __webpack_require__);
	return module.exports;
}}
__webpack_require__.cw = (body) => {{
	var mod;
	return () => {{
		if (body) {{
			var fn = body;
			body = 0;
			mod = {{ exports: {{}} }};
			fn.call(mod.exports, mod, mod.exports);
		}}
		return mod.exports;
	}};
}};
(() => {{
	const getProto = Object.getPrototypeOf;
	let leafPrototypes;
	__webpack_require__.t = function(value, mode) {{
		if(mode & 1) value = this(value);
		if(mode & 8) return value;
		if(typeof value === 'object' && value) {{
			if((mode & 4) && value.__esModule) return value;
			if((mode & 16) && typeof value.then === 'function') return value;
		}}
		const ns = Object.create(null);
		__webpack_require__.r(ns);
		const def = Object.create(null);
		leafPrototypes = leafPrototypes || [null, getProto({{}}), getProto([]), getProto(getProto)];
		for(var current = mode & 2 && value; (typeof current == 'object' || typeof current == 'function') && !~leafPrototypes.indexOf(current); current = getProto(current)) {{
			Object.getOwnPropertyNames(current).forEach((key) => (def[key] = () => (value[key])));
		}}
		def['default'] = () => (value);
		__webpack_require__.d(ns, def);
		return ns;
	}};
}})();
__webpack_require__.d = (exports, definition) => {{
	for(var key in definition) {{
		if(__webpack_require__.o(definition, key) && !__webpack_require__.o(exports, key)) {{
			Object.defineProperty(exports, key, {{ enumerable: true, get: definition[key] }});
		}}
	}}
}};
__webpack_require__.o = (obj, prop) => (Object.prototype.hasOwnProperty.call(obj, prop));
__webpack_require__.r = (exports) => {{
	Object.defineProperties(exports, {{ [Symbol.toStringTag]: {{ value: 'Module' }}, __esModule: {{ value: true }} }});
}};
let __webpack_exports__ = {{}};
(() => {{
"use strict";

// MODULE: {wrapped}
var counter_namespaceFn = /*#__PURE__*/__webpack_require__.cw((module) => {{
var calls = 0;
module.exports = function makeLabel() {{ calls += 1; return "label:" + calls; }};
}});

// EXTERNAL MODULE: ./src/shapes
var shapes = __webpack_require__({id});
var shapes_namespaceObject = /*#__PURE__*/__webpack_require__.t(shapes, 2);
;// {wrapped}
counter_namespaceFn();

;// ./src/main.mjs
const keep = {{ make: (counter_namespaceFn()), ns: shapes_namespaceObject }};
globalThis.result = [typeof shapes_namespaceObject, keep.make(), Object.keys(keep.ns).sort().join("|"), keep.ns.area()].join();
}})();
}})()
;"#
    )
}

#[test]
fn table_stub_after_a_namespace_object_binds_its_module() {
    // `R.t(x, 2)` runs no code of the bundle, so the stub after it still
    // loads the wrapped module first, and entry.js can become ESM.
    let source = unminified_namespace_object("338", "./src/counter.js");
    let modules = raw_modules(&source);
    assert_eq!(
        filenames(&modules),
        ["entry.js", "module-338.js", "src/counter.js"]
    );
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("var counter_namespaceFn = require(\"./src/counter.js\")")
            && entry.contains("make: counter_namespaceFn,"),
        "got:\n{entry}"
    );
    assert_eq!(validate_output_modules(&modules), vec![]);

    let modules = validated_modules(&source);
    assert_namespace_import_of_commonjs(&modules, "module-338.js");
}

#[test]
fn table_namespace_object_of_a_provider_named_cjs() {
    // shape: producer webpack@5.113.0 mode development, concatenateModules,
    // target node (module ids are paths)
    let source = unminified_namespace_object("\"./src/shapes.cjs\"", "./src/counter.cjs");
    let modules = validated_modules(&source);
    assert_eq!(
        filenames(&modules),
        ["entry.js", "src/counter.cjs", "src/shapes.cjs"]
    );
    assert_namespace_import_of_commonjs(&modules, "src/shapes.cjs");
}

#[test]
fn table_load_merged_before_the_wrapper_a_body_reads_becomes_a_require() {
    // shape: hypothetical (the load first, read by the body)
    let modules = raw_modules(&table_bootstrap(
        "var q=n(10),o=n.cw(function(e,t){t.run=()=>(0,q.tag)(\"x\")});\
globalThis.sink={run:()=>o().run()};",
    ));
    let wrapped = module(&modules, "module-cw-0.js");
    assert!(
        wrapped.contains("require(\"./module-10.js\").tag") && !wrapped.contains("q."),
        "got:\n{wrapped}"
    );
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("require(\"./module-10.js\")") && !entry.contains(".cw"),
        "got:\n{entry}"
    );
}

#[test]
fn table_load_merged_after_the_wrapper_a_body_reads_becomes_a_require() {
    // shape: hypothetical (the producer's order, read by the body)
    let modules = raw_modules(&table_bootstrap(
        "var o=n.cw(function(e,t){t.run=()=>(0,q.tag)(\"x\")}),q=n(10);\
globalThis.sink={run:()=>o().run()};",
    ));
    let wrapped = module(&modules, "module-cw-0.js");
    assert!(
        wrapped.contains("require(\"./module-10.js\").tag") && !wrapped.contains("q."),
        "got:\n{wrapped}"
    );
}

// ========================================================================
// Wrapped modules that stay in entry.js beside a module table
// ========================================================================

#[test]
fn table_wrappers_that_stay_keep_a_copy_of_the_runtime() {
    // The entry module's exports are defined before the wrapper, so the
    // wrapper stays in entry.js; entry.js builds it with the runtime's
    // function, since the runtime member is gone with the rest of the runtime.
    // shape: producer webpack@5.113.0 mode development, concatenateModules,
    // target node
    let source = r##"/******/ (() => { // webpackBootstrap
/******/ 	var __webpack_modules__ = ({

/***/ "./src/shapes.cjs"
/*!************************!*\
  !*** ./src/shapes.cjs ***!
  \************************/
(__unused_webpack_module, exports) {

exports.size = 3;
exports.area = function () { return exports.size * 2; };


/***/ }

/******/ 	});
/************************************************************************/
/******/ 	// The module cache
/******/ 	const __webpack_module_cache__ = {};
/******/ 	
/******/ 	// The require function
/******/ 	function __webpack_require__(moduleId) {
/******/ 		// Check if module is in cache
/******/ 		const cachedModule = __webpack_module_cache__[moduleId];
/******/ 		if (cachedModule !== undefined) {
/******/ 			return cachedModule.exports;
/******/ 		}
/******/ 		// Create a new module (and put it into the cache)
/******/ 		const module = __webpack_module_cache__[moduleId] = {
/******/ 			// no module.id needed
/******/ 			// no module.loaded needed
/******/ 			exports: {}
/******/ 		};
/******/ 	
/******/ 		// Execute the module function
/******/ 		if (!(moduleId in __webpack_modules__)) {
/******/ 			delete __webpack_module_cache__[moduleId];
/******/ 			const e = new Error("Cannot find module '" + moduleId + "'");
/******/ 			e.code = 'MODULE_NOT_FOUND';
/******/ 			throw e;
/******/ 		}
/******/ 		__webpack_modules__[moduleId](module, module.exports, __webpack_require__);
/******/ 	
/******/ 		// Return the exports of the module
/******/ 		return module.exports;
/******/ 	}
/******/ 	
/************************************************************************/
/******/ 	/* webpack/runtime/concatenation wrap */
/******/ 	// wrap a concatenated module body as a lazy, memoized accessor; mod is
/******/ 	// set before the body runs so re-entrant calls (require cycles) observe
/******/ 	// the partial exports like Node.js
/******/ 	__webpack_require__.cw = (body) => {
/******/ 		var mod;
/******/ 		return () => {
/******/ 			if (body) {
/******/ 				var fn = body;
/******/ 				body = 0;
/******/ 				mod = { exports: {} };
/******/ 				fn.call(mod.exports, mod, mod.exports);
/******/ 			}
/******/ 			return mod.exports;
/******/ 		};
/******/ 	};
/******/ 	
/******/ 	/* webpack/runtime/define property getters */
/******/ 	// define getter/value functions for harmony exports
/******/ 	__webpack_require__.d = (exports, definition) => {
/******/ 		for(var key in definition) {
/******/ 			if(__webpack_require__.o(definition, key) && !__webpack_require__.o(exports, key)) {
/******/ 				Object.defineProperty(exports, key, { enumerable: true, get: definition[key] });
/******/ 			}
/******/ 		}
/******/ 	};
/******/ 	
/******/ 	/* webpack/runtime/hasOwnProperty shorthand */
/******/ 	__webpack_require__.o = (obj, prop) => (Object.prototype.hasOwnProperty.call(obj, prop));
/******/ 	
/******/ 	/* webpack/runtime/make namespace object */
/******/ 	// define __esModule on exports
/******/ 	__webpack_require__.r = (exports) => {
/******/ 		Object.defineProperties(exports, { [Symbol.toStringTag]: { value: 'Module' }, __esModule: { value: true } });
/******/ 	};
/******/ 	
/************************************************************************/
let __webpack_exports__ = {};
// This entry needs to be wrapped in an IIFE because it needs to be in strict mode.
(() => {
"use strict";
/*!********************************!*\
  !*** ./src/e6.mjs + 1 modules ***!
  \********************************/
// ESM COMPAT FLAG
__webpack_require__.r(__webpack_exports__);

// EXPORTS
__webpack_require__.d(__webpack_exports__, {
  run: () => (/* binding */ run)
});

// MODULE: ./src/counter.cjs
var counter_namespaceFn = /*#__PURE__*/__webpack_require__.cw((module) => {

var calls = 0;
module.exports = function makeLabel() { calls += 1; return "label:" + calls + ":" + (this === undefined); };

});

;// ./src/counter.cjs
counter_namespaceFn();

// EXTERNAL MODULE: ./src/shapes.cjs
var shapes = __webpack_require__("./src/shapes.cjs");
;// ./src/e6.mjs


function run() { return counter_namespaceFn()() + shapes.size; }
globalThis.result = [run(), (0, (counter_namespaceFn()))(), (counter_namespaceFn().call)(undefined)].join();

})();

/******/ })()
;"##;
    let modules = raw_modules(source);
    assert_eq!(filenames(&modules), ["entry.js", "src/shapes.cjs"]);
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("fn.call(mod.exports, mod, mod.exports)")
            && entry.contains("counter_namespaceFn()")
            && !entry.contains(".cw"),
        "got:\n{entry}"
    );
    assert_eq!(validate_output_modules(&modules), vec![]);

    let modules = validated_modules(source);
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("fn.call(mod.exports, mod, mod.exports)") && !entry.contains(".cw"),
        "got:\n{entry}"
    );
}

#[test]
fn top_level_bootstrap_wrappers_keep_a_copy_of_the_runtime() {
    // `output.iife: false` puts the bootstrap at the file's top level, where
    // the wrapped modules always stay in entry.js.
    // shape: producer webpack@5.113.0 mode production (default optimization),
    // target node, output.iife false
    let source = r#"var __webpack_modules__={338(_,e){e.E=3}};const __webpack_module_cache__={};function __webpack_require__(_){const e=__webpack_module_cache__[_];if(void 0!==e)return e.exports;const r=__webpack_module_cache__[_]={exports:{}};return __webpack_modules__[_](r,r.exports,__webpack_require__),r.exports}__webpack_require__.cw=_=>{var e;return()=>{if(_){var r=_;_=0,e={exports:{}},r.call(e.exports,e,e.exports)}return e.exports}};let __webpack_exports__={};(()=>{"use strict";var _=__webpack_require__.cw(_=>{var e=0;_.exports=function(){return"label:"+(e+=1)+":"+(void 0===this)}}),e=__webpack_require__(338);_(),globalThis.result=[e.E,_()(),_()()].join()})();"#;
    let modules = raw_modules(source);
    assert_eq!(filenames(&modules), ["entry.js", "module-338.js"]);
    let entry = module(&modules, "entry.js");
    assert!(
        entry.contains("r.call(e.exports, e, e.exports)") && !entry.contains(".cw"),
        "got:\n{entry}"
    );
    assert_eq!(validate_output_modules(&modules), vec![]);
    validated_modules(source);
}
