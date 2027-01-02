use wakaru_core::driver::test_support::{unpack, unpack_raw};
use wakaru_core::{validate_output_modules, DecompileOptions, OutputFindingKind};

fn expect_unpack(source: &str, filename: &str) -> Vec<(String, String)> {
    let output = unpack(
        source,
        DecompileOptions {
            filename: filename.to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    output.modules
}

fn expect_heuristic_unpack(source: &str, filename: &str) -> Vec<(String, String)> {
    let output = unpack(
        source,
        DecompileOptions {
            filename: filename.to_string(),
            heuristic_split: true,
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    output.modules
}

fn expect_unpack_raw(source: &str) -> Vec<(String, String)> {
    let output =
        unpack_raw(source, &DecompileOptions::default()).expect("unpack_raw should succeed");
    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    output.modules
}

fn expect_heuristic_unpack_raw(source: &str) -> Vec<(String, String)> {
    let output = unpack_raw(
        source,
        &DecompileOptions {
            heuristic_split: true,
            ..Default::default()
        },
    )
    .expect("unpack_raw should succeed");
    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    output.modules
}

/// Minimal synthetic esbuild bundle: two lazy modules + entry code.
fn make_bundle(helper: &str, helper_name: &str) -> String {
    format!(
        r#"
var {helper_name} = {helper};
var mod_a = {helper_name}(() => {{
    mod_a_val = 42;
}});
var mod_b = {helper_name}(() => {{
    mod_b_val = "hello";
}});
var mod_c = {helper_name}(() => {{ mod_c_val = true; }});
var mod_d = {helper_name}(() => {{ mod_d_val = null; }});
var mod_e = {helper_name}(() => {{ mod_e_val = undefined; }});
// entry
mod_a();
mod_b();
mod_c();
mod_d();
mod_e();
console.log(mod_a_val);
"#
    )
}

#[test]
fn esbuild_detects_minified_lazy_helper() {
    // esbuild's minified __esm: (q, K) => () => (q && (K = q(q = 0)), K)
    let bundle = make_bundle("(q,K)=>()=>(q&&(K=q(q=0)),K)", "y");
    let pairs = expect_unpack(&bundle, "bundle.js");

    // Should split into factory modules + entry
    assert!(
        pairs.len() >= 6,
        "expected ≥6 modules (5 factories + entry), got {}",
        pairs.len()
    );

    let has_entry = pairs.iter().any(|(name, _)| name == "entry.js");
    assert!(
        has_entry,
        "entry.js not found: {:?}",
        pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );

    let has_mod_a = pairs.iter().any(|(name, _)| name == "mod_a.js");
    assert!(has_mod_a, "mod_a.js not found");
}

#[test]
fn esbuild_detects_minified_cjs_helper() {
    // esbuild's minified __commonJS: (q, K) => () => (K || q((K = {exports:{}}).exports, K), K.exports)
    let bundle = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let pairs = expect_unpack(&bundle, "bundle.js");

    assert!(pairs.len() >= 6, "expected ≥6 modules, got {}", pairs.len());
    assert!(
        pairs.iter().any(|(n, _)| n == "entry.js"),
        "missing entry.js"
    );
}

// rolldown's `__esmMin` takes a third parameter that keeps a thrown error.
const ESM_MIN_HELPER: &str = "(fn, res, err) => () => { if (err) throw err[0]; try { return fn && (res = fn(fn = 0)), res; } catch (e) { throw err = [e], e; } }";
const ESM_MIN_HELPER_MINIFIED: &str =
    "(e,t,n)=>()=>{if(n)throw n[0];try{return e&&(t=e(e=0)),t}catch(e){throw n=[e],e}}";

#[test]
fn rolldown_esm_min_helper_is_a_lazy_helper() {
    for helper in [ESM_MIN_HELPER, ESM_MIN_HELPER_MINIFIED] {
        let bundle = make_bundle(helper, "__esmMin");
        let pairs = expect_unpack(&bundle, "bundle.js");
        let names = module_names(&pairs);
        for module in ["mod_a.js", "mod_e.js", "entry.js"] {
            assert!(names.contains(&module), "{module} missing: {names:?}");
        }
    }
}

/// The emitted initializer of an `__esmMin` factory keeps a thrown error and
/// throws it again on later calls: `if (error) throw error[0]` before the
/// run-once guard, and a `try` whose `catch` stores the error and rethrows
/// it. One of esbuild's `__esm` keeps its plain guard.
fn assert_keeps_thrown_error(code: &str, name: &str, keeps: bool) {
    let error = format!("__wakaru_{name}_error");
    let shape = [
        format!("throw {error}[0]"),
        format!("{error} = ["),
        format!("catch (__wakaru_{name}_thrown)"),
        format!("throw __wakaru_{name}_thrown"),
    ];
    for part in &shape {
        assert_eq!(code.contains(part.as_str()), keeps, "{part:?} in:\n{code}");
    }
    if keeps {
        let rethrow = code.find(&format!("throw {error}[0]")).unwrap();
        let guard = code
            .find(&format!("if (__wakaru_{name}_initialized)"))
            .unwrap();
        assert!(rethrow < guard, "the kept error is checked first:\n{code}");
    }
}

#[test]
fn esm_min_initializer_keeps_a_thrown_error_and_esm_does_not() {
    for (helper, keeps) in [
        (ESM_MIN_HELPER, true),
        (ESM_MIN_HELPER_MINIFIED, true),
        (
            "(fn, value) => () => (fn && (value = fn(fn = 0)), value)",
            false,
        ),
    ] {
        let bundle = format!(
            r#"
var lazy = {helper};
var __commonJS = (cb, mod) => () => (mod || cb((mod = {{ exports: {{}} }}).exports, mod), mod.exports);
var calls = 0;
var init_failing = lazy(() => {{ calls++; throw new Error("init-failed"); }});
var require_reader = __commonJS((exports, module) => {{
  var first, second;
  try {{ init_failing(); }} catch (e) {{ first = e; }}
  try {{ init_failing(); }} catch (e) {{ second = e; }}
  module.exports = {{ same: first === second, calls }};
}});
console.log(require_reader());
"#
        );
        for pairs in [
            expect_unpack_raw(&bundle),
            expect_unpack(&bundle, "bundle.js"),
        ] {
            let init = &pairs
                .iter()
                .find(|(name, _)| name == "init_failing.js")
                .unwrap_or_else(|| panic!("initializer not split: {pairs:#?}"))
                .1;
            assert_keeps_thrown_error(init, "init_failing", keeps);
            assert!(init.contains("init-failed"), "{init}");
            assert_eq!(validate_output_modules(&pairs), vec![]);
        }
    }
}

#[test]
fn demoted_esm_min_initializer_keeps_a_thrown_error() {
    // An entry writer that cannot move cancels the split; the initializer
    // returns to the entry as a guarded function.
    for (helper, keeps) in [
        (ESM_MIN_HELPER, true),
        (
            "(fn, value) => () => (fn && (value = fn(fn = 0)), value)",
            false,
        ),
    ] {
        let bundle = format!(
            r#"
var lazy = {helper};
var __commonJS = (cb, mod) => () => (mod || cb((mod = {{ exports: {{}} }}).exports, mod), mod.exports);
var ready = 0;
var load = lazy(() => {{ ready = 1; throw new Error("load-failed"); }});
var reader = __commonJS((exports, module) => {{ module.exports = 1; }});
var reset = () => {{ ready = 2; }};
try {{ load(); }} catch (e) {{ record(e); }} reset(); record(ready, reader());
"#
        );
        for pairs in [
            expect_unpack_raw(&bundle),
            expect_unpack(&bundle, "bundle.js"),
        ] {
            assert!(
                pairs.iter().all(|(name, _)| name != "load.js"),
                "the initializer must demote into entry: {pairs:#?}"
            );
            let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
            assert!(entry.contains("function load()"), "{entry}");
            assert_keeps_thrown_error(entry, "load", keeps);
            assert_eq!(validate_output_modules(&pairs), vec![]);
        }
    }
}

#[test]
fn three_parameter_helper_with_another_body_is_not_a_lazy_helper() {
    // Each differs from `__esmMin` in one place.
    let near_misses = [
        // no rethrow guard
        "(fn, res, err) => () => { if (err) return; try { return fn && (res = fn(fn = 0)), res; } catch (e) { throw err = [e], e; } }",
        // runs `fn` on every call
        "(fn, res, err) => () => { if (err) throw err[0]; try { return (res = fn(fn = 0)), res; } catch (e) { throw err = [e], e; } }",
        // the catch keeps a different value
        "(fn, res, err) => () => { if (err) throw err[0]; try { return fn && (res = fn(fn = 0)), res; } catch (e) { throw err = [res], e; } }",
        // a parameter in the wrong role
        "(fn, res, err) => () => { if (err) throw err[0]; try { return fn && (err = fn(fn = 0)), res; } catch (e) { throw err = [e], e; } }",
    ];
    for helper in near_misses {
        let bundle = make_bundle(helper, "__esmMin");
        let output = wakaru_core::driver::test_support::unpack(
            &bundle,
            DecompileOptions {
                filename: "bundle.js".to_string(),
                ..Default::default()
            },
        )
        .expect("unpack should succeed");
        assert!(
            !output.modules.iter().any(|(name, _)| name == "mod_a.js"),
            "split on a helper that is not `__esmMin`:\n{helper}\n{:?}",
            output.modules.iter().map(|(n, _)| n).collect::<Vec<_>>()
        );
    }
}

#[test]
fn factory_passed_in_parentheses_unpacks_like_a_bare_factory() {
    // rolldown emits esbuild's lazy-factory helper but passes each factory in
    // an extra pair of parentheses: `__commonJSMin(((exports, module) => { … }))`.
    let helper = "var __commonJSMin = (cb, mod) => () => (mod || (cb((mod = { exports: {} }).exports, mod, mod.exports), cb = null), mod.exports);";
    let factories = [
        (
            "require_a",
            r#"(exports) => { exports.label = "provider-a"; }"#,
        ),
        (
            "require_b",
            r#"function(exports, module) { module.exports = { b: require_a().label + "-b" }; }"#,
        ),
    ];
    let bundle = |open: &str, close: &str| {
        let mut source = format!("{helper}\n");
        for (name, factory) in factories {
            source.push_str(&format!(
                "var {name} = __commonJSMin({open}{factory}{close});\n"
            ));
        }
        source.push_str("console.log(require_b().b);\n");
        source
    };

    let bare = expect_unpack(&bundle("", ""), "bundle.js");
    let parenthesized = expect_unpack(&bundle("(", ")"), "bundle.js");
    let twice = expect_unpack(&bundle("((", "))"), "bundle.js");

    let names =
        |pairs: &[(String, String)]| pairs.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
    assert!(
        names(&bare).iter().any(|n| n == "require_a.js"),
        "the bare form should split: {:?}",
        names(&bare)
    );
    assert_eq!(parenthesized, bare);
    assert_eq!(twice, bare);
}

// rolldown's minifier inlines a factory used once into the call that runs it.
const INLINE_HELPER: &str = "var o = (e, t) => () => (t || (e((t = { exports: {} }).exports, t, t.exports), e = null), t.exports), \
     l = (m) => ({ default: m });";

fn module_names(pairs: &[(String, String)]) -> Vec<&str> {
    pairs.iter().map(|(name, _)| name.as_str()).collect()
}

#[test]
fn inlined_factory_in_a_var_initializer_becomes_its_own_module() {
    let bundle = format!(
        "{INLINE_HELPER}\n\
         var c = l(o(((e, t) => {{ t.exports = {{ label: \"inlined-provider\" }}; }}))());\n\
         console.log(c.default.label);\n"
    );
    let pairs = expect_unpack(&bundle, "bundle.js");
    let provider = pairs
        .iter()
        .find(|(name, _)| name == "require_c.js")
        .unwrap_or_else(|| panic!("inlined factory not split: {:?}", module_names(&pairs)));
    assert!(
        provider.1.contains("inlined-provider"),
        "provider module holds the factory body:\n{}",
        provider.1
    );
    let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
    assert!(
        entry.contains("require_c()") && !entry.contains("inlined-provider"),
        "entry calls the named factory where the inlined call was:\n{entry}"
    );
}

#[test]
fn inlined_factory_in_an_expression_statement_becomes_its_own_module() {
    let bundle = format!(
        "{INLINE_HELPER}\n\
         o((e, t) => {{ globalThis.sideEffect = \"inlined-statement-provider\"; }})();\n"
    );
    let pairs = expect_unpack(&bundle, "bundle.js");
    assert!(
        pairs.iter().any(|(name, _)| name == "require_inline.js"),
        "inlined factory not split: {:?}",
        module_names(&pairs)
    );
}

#[test]
fn inlined_factory_that_may_run_more_than_once_is_left_in_place() {
    let cases = [
        // Each call of `read` builds a new closure, so the factory runs on
        // every call; one hoisted closure would run it once.
        "function read() { return l(o((e, t) => { t.exports = { label: \"per-call-provider\" }; })()); }\n\
         console.log(read(), read());\n",
        // The same holds for each turn of a top-level loop.
        "for (var i = 0; i < 2; i++) console.log(l(o((e, t) => { t.exports = { label: \"per-turn-provider\" }; })()));\n",
        // A helper written after its declaration may not be the one the
        // inlined call reads.
        "o = (e) => e;\n\
         var c = l(o((e, t) => { t.exports = { label: \"rewritten-helper-provider\" }; })());\n\
         console.log(c);\n",
    ];
    for tail in cases {
        let bundle = format!("{INLINE_HELPER}\n{tail}");
        let output = wakaru_core::driver::test_support::unpack(
            &bundle,
            DecompileOptions {
                filename: "bundle.js".to_string(),
                ..Default::default()
            },
        )
        .expect("unpack should succeed");
        assert!(
            !output
                .modules
                .iter()
                .any(|(name, code)| name.starts_with("require_") || code.contains("require_")),
            "factory moved out of code that may run it more than once:\n{tail}\n{:?}",
            output.modules
        );
    }
}

#[test]
fn commonjs_factory_emits_callable_module_exports_wrapper() {
    let bundle = r#"
var m = (q, K) => () => (K || q((K = { exports: {} }).exports, K), K.exports);
var f1 = m((exports, module) => { module.exports = function() { return 1; }; });
var f2 = m((exports, module) => { module.exports = 2; });
var f3 = m((exports) => { exports.value = 3; });
var f4 = m((exports, module) => { module.exports = 4; });
var f5 = m((exports, module) => { module.exports = 5; });
console.log(f1()());
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let f1_code = &raw_pairs.iter().find(|(n, _)| n == "f1.js").unwrap().1;
    assert!(
        f1_code.contains("export function f1()"),
        "CommonJS factory should emit a callable export:\n{f1_code}"
    );
    assert!(
        f1_code.contains("var __wakaru_f1_cache")
            && f1_code.contains("if (__wakaru_f1_cache)")
            && f1_code.contains("return __wakaru_f1_cache.exports")
            && f1_code.contains("var exports = {}")
            && f1_code.contains("var module =")
            && f1_code.contains("exports: exports")
            && f1_code.contains("__wakaru_f1_cache = module")
            && f1_code.contains("return module.exports"),
        "CommonJS factory should cache module state before running the body:\n{f1_code}"
    );

    let f3_code = &raw_pairs.iter().find(|(n, _)| n == "f3.js").unwrap().1;
    assert!(
        f3_code.contains("export function f3()")
            && f3_code.contains("var __wakaru_f3_cache")
            && f3_code.contains("if (__wakaru_f3_cache)")
            && f3_code.contains("return __wakaru_f3_cache")
            && f3_code.contains("var exports = {}")
            && f3_code.contains("__wakaru_f3_cache = exports")
            && f3_code.contains("exports.value = 3")
            && f3_code.contains("return exports"),
        "one-param CommonJS factory should cache and return the exports object:\n{f3_code}"
    );
}

#[test]
fn esbuild_factory_code_is_non_empty() {
    let bundle = make_bundle("(q,K)=>()=>(q&&(K=q(q=0)),K)", "y");
    let pairs = expect_unpack(&bundle, "bundle.js");

    for (name, code) in &pairs {
        assert!(!code.trim().is_empty(), "module {name} has empty code");
    }
}

#[test]
fn esbuild_scope_hoisted_modules_are_extracted() {
    // Synthetic bundle: 5 factory modules + scope-hoisted entry containing
    // an __export helper and 2 scope-hoisted modules.
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { greet: () => greet });
function greet() { return "hello"; }
var ns_b = {};
__export(ns_b, { add: () => add, PI: () => PI });
var PI = 3.14;
function add(a, b) { return a + b; }
console.log(greet(), add(1, 2));
export { ns_a, ns_b };
"#;
    // Use raw unpack first to verify extraction without pipeline interference
    let raw_pairs = expect_unpack_raw(bundle);
    let raw_names: Vec<&str> = raw_pairs.iter().map(|(n, _)| n.as_str()).collect();

    // 5 factory modules + 2 scope-hoisted modules + entry.js
    assert!(
        raw_pairs.len() >= 8,
        "expected ≥8 modules (5 factories + 2 scope-hoisted + entry), got {}: {raw_names:?}",
        raw_pairs.len()
    );

    assert!(
        raw_names.contains(&"ns_a.js"),
        "ns_a.js not found in {raw_names:?}"
    );
    assert!(
        raw_names.contains(&"ns_b.js"),
        "ns_b.js not found in {raw_names:?}"
    );

    // ns_a should contain the greet function
    let ns_a_code = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        ns_a_code.contains("greet"),
        "ns_a.js should contain 'greet': {ns_a_code}"
    );

    // ns_b should contain add, PI, and the console.log side effect
    let ns_b_code = &raw_pairs.iter().find(|(n, _)| n == "ns_b.js").unwrap().1;
    assert!(
        ns_b_code.contains("add") && ns_b_code.contains("3.14"),
        "ns_b.js should contain 'add' and PI: {ns_b_code}"
    );

    // console.log(greet(), add(1, 2)) references `add` from ns_b's exports,
    // so it stays with ns_b as a module-level side effect.
    assert!(
        ns_b_code.contains("console.log"),
        "ns_b.js should contain console.log (references module binding `add`): {ns_b_code}"
    );
}

#[test]
fn heuristic_scope_hoist_restores_esbuild_dynamic_require_imports() {
    let bundle = r#"
(()=>{
var H=Object.create;
var P=Object.defineProperty;
var q=Object.getOwnPropertyDescriptor;
var G=Object.getOwnPropertyNames;
var Q=Object.getPrototypeOf,W=Object.prototype.hasOwnProperty;
var r=(e=>typeof require<"u"?require:typeof Proxy<"u"?new Proxy(e,{get:(t,o)=>(typeof require<"u"?require:t)[o]}):e)(function(e){if(typeof require<"u")return require.apply(this,arguments);throw Error('Dynamic require of "'+e+'" is not supported')});
var X=(e,t,o,a)=>{if(t&&typeof t=="object"||typeof t=="function")for(let l of G(t))!W.call(e,l)&&l!==o&&P(e,l,{get:()=>t[l],enumerable:!(a=q(t,l))||a.enumerable});return e};
var Y=(e,t,o)=>(o=e!=null?H(Q(e)):{},X(t||!e||!e.__esModule?P(o,"default",{value:e,enumerable:!0}):o,e));
var Z=Math.max;
var react=r("react");
var jsx=r("react/jsx-runtime");
var D=(0,react.createContext)(null);
var wrapped=Y(r("react"));
function App(){return (0,jsx.jsx)(wrapped.default.Fragment,{children:(0,jsx.jsx)(D.Provider,{value:null,children:"ok"})})}
var Root=App;
console.log(Root);
})();
"#;

    let raw_pairs = expect_heuristic_unpack_raw(bundle);
    let raw_app = raw_pairs
        .iter()
        .find(|(_, code)| code.contains("createContext"))
        .expect("should split app chunk");
    assert!(
        !raw_app.1.contains("import { r }"),
        "dynamic require helper should not be synthesized as an import:\n{}",
        raw_app.1
    );
    assert!(
        (raw_app.1.contains("require(\"react\")")
            && raw_app.1.contains("require(\"react/jsx-runtime\")"))
            || (raw_app.1.contains("from \"react\"")
                && raw_app.1.contains("from \"react/jsx-runtime\"")),
        "dynamic require helper calls should be restored to direct module references:\n{}",
        raw_app.1
    );
    assert!(
        !raw_app.1.contains("import { Y }") && !raw_app.1.contains("Y(require("),
        "esbuild __toESM helper should not be synthesized as an import:\n{}",
        raw_app.1
    );
    assert!(
        raw_app.1.contains("wrapped.Fragment") && !raw_app.1.contains("wrapped.default"),
        "default interop member access should be unwrapped with the helper call:\n{}",
        raw_app.1
    );

    let pairs = expect_heuristic_unpack(bundle, "bundle.js");
    let app = pairs
        .iter()
        .find(|(_, code)| code.contains("createContext"))
        .expect("should decompile app chunk");
    assert!(
        app.1.contains("from \"react\"") && app.1.contains("from \"react/jsx-runtime\""),
        "require() calls should be restored to imports after UnEsm:\n{}",
        app.1
    );
    assert!(
        !app.1.contains("r(\"react\")"),
        "dynamic require alias should not survive decompilation:\n{}",
        app.1
    );
    assert!(
        !app.1.contains("Y(require(") && !app.1.contains(".default.Fragment"),
        "esbuild __toESM wrapper should not survive decompilation:\n{}",
        app.1
    );
}

const EXPORTED_RUNTIME_HELPER_BUNDLE: &str = r#"
var H=Object.create;
var P=Object.defineProperty;
var q=Object.getOwnPropertyDescriptor;
var G=Object.getOwnPropertyNames;
var Q=Object.getPrototypeOf,W=Object.prototype.hasOwnProperty;
var r=(e=>typeof require<"u"?require:typeof Proxy<"u"?new Proxy(e,{get:(t,o)=>(typeof require<"u"?require:t)[o]}):e)(function(e){if(typeof require<"u")return require.apply(this,arguments);throw Error('Dynamic require of "'+e+'" is not supported')});
var X=(e,t,o,a)=>{if(t&&typeof t=="object"||typeof t=="function")for(let l of G(t))!W.call(e,l)&&l!==o&&P(e,l,{get:()=>t[l],enumerable:!(a=q(t,l))||a.enumerable});return e};
var Y=(e,t,o)=>(o=e!=null?H(Q(e)):{},X(t||!e||!e.__esModule?P(o,"default",{value:e,enumerable:!0}):o,e));
var Z=Math.max;
var react=r("react");
var jsx=r("react/jsx-runtime");
var D=(0,react.createContext)(null);
var wrapped=Y(r("react"));
function App(){return (0,jsx.jsx)(wrapped.default.Fragment,{children:(0,jsx.jsx)(D.Provider,{value:null,children:"ok"})})}
var Root=App;
console.log(Root,Z(1,2));
export { __HELPER__ as __ALIAS__ };
"#;

fn assert_exported_runtime_helper_keeps_cross_cluster_link(helper: &str, alias: &str) {
    let bundle = EXPORTED_RUNTIME_HELPER_BUNDLE
        .replace("__HELPER__", helper)
        .replace("__ALIAS__", alias);

    let raw_pairs = expect_heuristic_unpack_raw(&bundle);
    assert!(
        raw_pairs.len() > 1,
        "fixture must exercise a cross-cluster link: {raw_pairs:#?}"
    );
    let public_module = raw_pairs
        .iter()
        .find(|(_, code)| code.contains(&format!("as {alias}")))
        .expect("public helper alias should survive raw emission");
    let imports_helper = public_module.1.lines().any(|line| {
        line.strip_prefix("import { ")
            .and_then(|rest| rest.split_once(" } from"))
            .is_some_and(|(names, _)| names.split(", ").any(|name| name == helper))
    });
    assert!(
        imports_helper,
        "public helper alias must import its surviving local reference:\n{}",
        public_module.1
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "raw scope modules should have a complete helper link"
    );

    let normal_pairs = expect_heuristic_unpack(&bundle, "bundle.js");
    assert!(
        normal_pairs
            .iter()
            .any(|(_, code)| code.contains(&format!("as {alias}"))),
        "normal cleanup must not prune the public helper alias: {normal_pairs:#?}"
    );
    assert_eq!(
        validate_output_modules(&normal_pairs),
        vec![],
        "normal scope modules should retain a valid helper export"
    );
}

#[test]
fn exported_esbuild_to_esm_helper_keeps_cross_cluster_link() {
    assert_exported_runtime_helper_keeps_cross_cluster_link("Y", "toEsmRuntime");
}

#[test]
fn exported_dynamic_require_helper_keeps_cross_cluster_link() {
    assert_exported_runtime_helper_keeps_cross_cluster_link("r", "dynamicRequireRuntime");
}

fn entry_code(pairs: &[(String, String)]) -> &str {
    &pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .unwrap_or_else(|| panic!("missing entry.js: {pairs:#?}"))
        .1
}

fn exports_name(code: &str, name: &str) -> bool {
    code.contains(&format!(" as {name},"))
        || code.contains(&format!(" as {name} }}"))
        || code.contains(&format!("export const {name} ="))
}

#[test]
fn exported_commonjs_helper_keeps_its_declaration() {
    // A code-splitting chunk shares its `__commonJS` helper with other chunks.
    let bundle = r#"
var v=(l,e)=>()=>(e||l((e={exports:{}}).exports,e),e.exports);
var b=v((g,u)=>{u.exports={value:42}});
console.log(b().value);
export{v as a,b as d};
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let raw_entry = entry_code(&raw_pairs);
    assert!(
        raw_entry.contains("var v = ") && raw_entry.contains("v as a"),
        "the exported helper should keep its declaration:\n{raw_entry}"
    );
    assert_eq!(validate_output_modules(&raw_pairs), vec![]);

    let normal_pairs = expect_unpack(bundle, "bundle.js");
    let normal_entry = entry_code(&normal_pairs);
    assert!(
        exports_name(normal_entry, "a"),
        "cleanup must keep the helper export:\n{normal_entry}"
    );
    assert_eq!(validate_output_modules(&normal_pairs), vec![]);
}

#[test]
fn entry_link_export_avoids_the_entrys_own_export_names() {
    // producer esbuild@0.28.0 `--bundle --format=esm --minify`: the class
    // `r` stays in the entry and the extracted `__export` module reads it,
    // while the entry's own export list already exports the constant `y`
    // under the name `r`.
    let bundle = r#"
var n=Object.defineProperty;var a=(o,c)=>{for(var s in c)n(o,s,{get:c[s],enumerable:!0})};var e=class{static describe(){return"alpha-core"}},r=class{static describe(){return"beta-core:"+e.describe()}},t=class{static describe(){return"gamma-core:"+r.describe()}};var i={};a(i,{combine:()=>p});function p(){return["helper-combine",e.describe(),r.describe(),t.describe()].join(",")}var x="entry-e",u="entry-t",y="entry-r",f="entry-n",h="entry-o";export{e as Alpha,r as Beta,t as Gamma,x as e,i as helpers,f as n,h as o,y as r,u as t};
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    assert!(
        raw_pairs.len() > 1,
        "the `__export` module should be extracted: {raw_pairs:#?}"
    );
    assert!(
        exports_name(entry_code(&raw_pairs), "r"),
        "the entry keeps its own `r` export:\n{raw_pairs:#?}"
    );
    assert_eq!(validate_output_modules(&raw_pairs), vec![]);

    let raw_module = raw_pairs
        .iter()
        .find(|(name, _)| name != "entry.js")
        .expect("extracted module");
    assert!(
        raw_module
            .1
            .contains(r#"import { Alpha as e, Beta as r, Gamma as t } from "./entry.js";"#),
        "the module should import through the entry's existing aliases:\n{}",
        raw_module.1
    );

    let normal_pairs = expect_unpack(bundle, "bundle.js");
    assert_eq!(validate_output_modules(&normal_pairs), vec![]);
}

#[test]
fn entry_link_export_takes_a_fresh_name_when_its_own_is_taken() {
    // producer esbuild@0.28.0 `--bundle --format=esm --minify`: the entry
    // imports the classes only for their side effects, so it exports none
    // of them, but its export list uses `e` and `r` for its constants.
    let bundle = r#"
var n=Object.defineProperty;var a=(t,o)=>{for(var s in o)n(t,s,{get:o[s],enumerable:!0})};var e=class{static describe(){return"alpha-core"}},r=class{static describe(){return"beta-core:"+e.describe()}},c=class{static describe(){return"gamma-core:"+r.describe()}};var i={};a(i,{combine:()=>b});function b(){return["helper-combine",e.describe(),r.describe(),c.describe()].join(",")}var x="entry-e",u="entry-t",y="entry-r",f="entry-n",h="entry-o";export{x as e,i as helpers,f as n,h as o,y as r,u as t};
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let raw_entry = entry_code(&raw_pairs);
    assert!(
        raw_entry.contains("export { c, e as e$2, r as r$2 };") && raw_entry.contains("y as r"),
        "the links take fresh names beside the entry's own exports:\n{raw_entry}"
    );
    assert_eq!(validate_output_modules(&raw_pairs), vec![]);

    let normal_pairs = expect_unpack(bundle, "bundle.js");
    assert_eq!(validate_output_modules(&normal_pairs), vec![]);
}

#[test]
fn exported_export_helper_keeps_its_dependencies() {
    // `__export` stays because the chunk exports it, so the property-define
    // alias it calls must stay too.
    let bundle = r#"
var o=Object.defineProperty;
var c=(l,e)=>{for(var r in e)o(l,r,{get:e[r],enumerable:!0})};
var ns={};c(ns,{one:()=>one,two:()=>two});var one=1;function two(){return 2}
var ns2={};c(ns2,{three:()=>three});var three=3;
console.log(ns,ns2);
export{c as b,ns as c,ns2 as d};
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let raw_entry = entry_code(&raw_pairs);
    assert!(
        raw_entry.contains("var o = Object.defineProperty;") && raw_entry.contains("c as b"),
        "the exported helper should keep its dependency:\n{raw_entry}"
    );
    assert_eq!(validate_output_modules(&raw_pairs), vec![]);

    let normal_pairs = expect_unpack(bundle, "bundle.js");
    let normal_entry = entry_code(&normal_pairs);
    assert!(
        exports_name(normal_entry, "b"),
        "cleanup must keep the helper export:\n{normal_entry}"
    );
    assert_eq!(validate_output_modules(&normal_pairs), vec![]);
}

#[test]
fn scope_module_imports_bindings_referenced_only_by_export_getters() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { source: () => source });
var source = 42;
var ns_b = {};
__export(ns_b, { reexported: () => source });
function local() { return "local"; }
var ns_c = {};
__export(ns_c, { tail: () => tail });
var tail = "tail";
export { ns_a, ns_b, ns_c };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_a_code = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        ns_a_code.contains("export") && ns_a_code.contains("source"),
        "ns_a.js should contain and export source:\n{ns_a_code}"
    );

    let ns_b_code = &raw_pairs.iter().find(|(n, _)| n == "ns_b.js").unwrap().1;
    assert!(
        ns_b_code.contains("import { source }") && ns_b_code.contains("./ns_a.js"),
        "ns_b.js should import source because its export getter references it:\n{ns_b_code}"
    );
    assert!(
        ns_b_code.contains("export { source"),
        "ns_b.js should re-export the imported source binding without dangling exports:\n{ns_b_code}"
    );
}

#[test]
fn scope_module_exports_namespace_object_when_referenced_by_another_module() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { renamed: () => value });
function value() { return 1; }
var ns_b = {};
__export(ns_b, { read: () => read });
function read() { return ns_a.renamed(); }
export { ns_a, ns_b };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_a_code = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        ns_a_code.contains("export var ns_a = {}")
            && ns_a_code.contains("\"renamed\"")
            && ns_a_code.contains("get: ()=>value"),
        "provider module should export its namespace object with getters:\n{ns_a_code}"
    );

    let ns_b_code = &raw_pairs.iter().find(|(n, _)| n == "ns_b.js").unwrap().1;
    assert!(
        ns_b_code.contains("import { ns_a }") && ns_b_code.contains("./ns_a.js"),
        "consumer module should import the namespace from the provider module, not entry:\n{ns_b_code}"
    );
}

#[test]
fn restored_entry_namespace_does_not_restore_late_export_helper() {
    let bundle = r#"
var ns_a = {};
T8(ns_a, { value: () => value });
function value() { return 1; }
var { defineProperty } = Object;
function KK5(target, name, getter) {
    defineProperty(target, name, { enumerable: true, get: getter });
}
var T8 = (target, all) => {
    for (var name in all)
        KK5(target, name, all[name]);
};
export { ns_a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let entry_code = &raw_pairs.iter().find(|(n, _)| n == "entry.js").unwrap().1;
    assert!(
        entry_code.contains("Object.defineProperty(ns_a")
            && entry_code.contains("\"value\"")
            && entry_code.contains("get: ()=>value"),
        "entry namespace should be restored with direct getters:\n{entry_code}"
    );
    assert!(
        !entry_code.contains("T8(ns_a")
            && !entry_code.contains("var T8")
            && !entry_code.contains("function KK5")
            && !entry_code.contains("defineProperty } = Object"),
        "entry should not keep the late export helper prelude:\n{entry_code}"
    );
}

#[test]
fn scope_module_imports_external_bindings_used_in_body() {
    let bundle = r#"
import { randomUUID as uid } from "crypto";
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { make: () => make });
function make() { return uid(); }
export { ns_a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_a_code = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        ns_a_code.contains("import { randomUUID as uid } from \"crypto\""),
        "scope module should preserve external imports referenced by its body:\n{ns_a_code}"
    );
    assert!(
        ns_a_code.contains("return uid()"),
        "scope module should keep the imported binding reference:\n{ns_a_code}"
    );
}

#[test]
fn scope_module_does_not_duplicate_external_import_already_in_body() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { make: () => make });
import { randomUUID as uid } from "crypto";
function make() { return uid(); }
var ns_b = {};
__export(ns_b, { value: () => value });
var value = 1;
export { ns_a, ns_b };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_a_code = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    let import_count = ns_a_code
        .matches("import { randomUUID as uid } from \"crypto\"")
        .count();
    assert_eq!(
        import_count, 1,
        "scope module should not duplicate package imports already present in its body:\n{ns_a_code}"
    );
}

/// Known limitation: entry expressions referencing a last-module binding
/// are absorbed into that module because minified bundles have no
/// structural marker distinguishing them from module-level side effects.
/// See the KNOWN LIMITATION comment in esbuild.rs.
#[test]
fn esbuild_last_module_entry_ref_absorbed() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { greet: () => greet });
function greet() { return "hello"; }
var ns_b = {};
__export(ns_b, { value: () => value });
var value = 42;
console.log("entry", value);
export { ns_a, ns_b };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    // The entry `console.log("entry", value)` references `value` from ns_b.
    // In minified output there is no structural marker to distinguish it
    // from a module-level side effect. It currently stays with ns_b.
    let ns_b_code = &raw_pairs.iter().find(|(n, _)| n == "ns_b.js").unwrap().1;
    assert!(
        ns_b_code.contains("console.log"),
        "known limitation: entry expression referencing last-module binding is absorbed into ns_b"
    );
}

#[test]
fn esbuild_member_property_does_not_extend_scope_module() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { read: () => read });
function read(obj) { return obj.value; }
var value = "entry";
export { ns_a, value };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_a_code = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        !ns_a_code.contains("value = \"entry\""),
        "member property name should not pull unrelated value binding into ns_a: {ns_a_code}"
    );
}

#[test]
fn esbuild_export_decl_extends_last_scope_module() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { value: () => value });
export var value = read();
function read() { return "module"; }
export { ns_a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_a_code = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        ns_a_code.contains("export var value") && ns_a_code.contains("function read"),
        "export declarations should count as module declarations and include referenced helpers: {ns_a_code}"
    );
}

#[test]
fn esbuild_shadowed_name_does_not_extend_last_scope_module() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { read: () => read });
function read() {
    function inner() {
        let helper = "local";
        return helper;
    }
    return inner();
}
function helper() { return "entry"; }
export { ns_a, helper };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_a_code = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        !ns_a_code.contains("function helper"),
        "shadowed local helper should not pull top-level helper into ns_a: {ns_a_code}"
    );
}

#[test]
fn esbuild_shadowed_trailing_expr_does_not_extend_last_scope_module() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { read: () => read });
function read() { return "module"; }
(function() {
    let read = "entry";
    console.log(read);
})();
export { ns_a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_a_code = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        !ns_a_code.contains("console.log"),
        "shadowed trailing expression should stay out of ns_a: {ns_a_code}"
    );
}

#[test]
fn esbuild_destructured_export_decl_extends_last_scope_module() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { value: () => value });
var source = { value: "module" };
export var { value } = source;
export { ns_a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_a_code = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        ns_a_code.contains("export var { value }"),
        "destructured export declarations should count as module declarations: {ns_a_code}"
    );
}

#[test]
fn esbuild_scope_hoisted_duplicate_namespace_names() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var a = {};
__export(a, { x: () => x });
var x = 1;
var a = {};
__export(a, { y: () => y2 });
var y2 = 2;
console.log(x, y2);
"#;
    let raw_pairs = expect_unpack_raw(bundle);
    let raw_names: Vec<&str> = raw_pairs.iter().map(|(n, _)| n.as_str()).collect();

    assert!(
        raw_names.contains(&"a.js"),
        "a.js not found in {raw_names:?}"
    );
    assert!(
        raw_names.contains(&"a_2.js"),
        "a_2.js (deduped) not found in {raw_names:?}"
    );
}

#[test]
fn scope_module_skips_factory_owned_suffixes() {
    // Factories own `a.js` (from `var a = y(...)`) and the scope boundary
    // also uses namespace atom `a`.  The counter-based dedup used to assign
    // `a_2.js` which shadows the CLI-deduped factory `a_2.js` when the
    // CLI separately deduplicates `a.js` → `a_2.js`.  The probe loop must
    // skip all taken names.
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var a = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var a = {};
__export(a, { greet: () => greet });
function greet() { return "hello"; }
export { a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);
    let raw_names: Vec<&str> = raw_pairs.iter().map(|(n, _)| n.as_str()).collect();

    // Factory gets `a.js`. Scope module must NOT also claim `a.js`;
    // it should get `a_2.js` (or higher if `a_2.js` is also taken).
    let scope_module = raw_pairs
        .iter()
        .find(|(_, code)| code.contains("greet"))
        .expect("should find scope module containing greet");
    assert_ne!(
        scope_module.0, "a.js",
        "scope module should not shadow factory a.js: {raw_names:?}"
    );

    // The scope module's filename must exist in the raw output (not orphaned).
    assert!(
        raw_names.contains(&scope_module.0.as_str()),
        "scope module filename {} should be in output: {raw_names:?}",
        scope_module.0
    );
}

#[test]
fn scope_module_skips_cli_deduped_factory_suffixes() {
    // Factories `a` and `A` produce raw filenames `a.js` and `A.js`.
    // The CLI case-dedup turns them into `a.js` and `A_2.js`.
    // A scope module with namespace `A_2` must not claim `A_2.js`;
    // it should probe past it to `A_2_2.js`.
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var a = y(() => { v1 = 1; });
var A = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var c = {};
__export(c, { use: () => use });
function use() { return greet(); }
var A_2 = {};
__export(A_2, { greet: () => greet });
function greet() { return "hello"; }
export { c, A_2 };
"#;
    let raw_pairs = expect_unpack_raw(bundle);
    let raw_names: Vec<&str> = raw_pairs.iter().map(|(n, _)| n.as_str()).collect();

    // The scope module exporting `greet` must not shadow the CLI-deduped
    // factory `A_2.js`.
    let greet_module = raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function greet()"))
        .expect("should find scope module declaring greet");

    assert_ne!(
        greet_module.0.to_ascii_lowercase(),
        "a_2.js",
        "scope module should not shadow CLI-deduped factory A_2.js: {raw_names:?}"
    );

    // The `c` module imports greet — verify its import target matches greet's actual filename.
    let c_module = raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function use()"))
        .expect("should find scope module declaring use");
    let import_target = c_module
        .1
        .lines()
        .find(|l| l.contains("import") && l.contains("greet"))
        .unwrap_or("");
    assert!(
        import_target.contains(&greet_module.0),
        "c module should import greet from {}, but import line is: {import_target}",
        greet_module.0
    );
}

#[test]
fn small_file_with_few_factories_is_not_detected() {
    // Only 2 factories — below the threshold of 5, so we should NOT detect as esbuild.
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var a = y(() => { x = 1; });
var b = y(() => { z = 2; });
a(); b();
"#;
    let pairs = expect_unpack(bundle, "bundle.js");

    // Falls through to single-module path
    assert_eq!(
        pairs.len(),
        1,
        "should not detect as esbuild bundle with only 2 factories"
    );
}

#[test]
fn single_boundary_without_esm_export_is_not_detected() {
    // One __export boundary but the namespace is NOT re-exported via ESM.
    // This pattern can appear in non-bundled code — it should NOT be
    // treated as an esbuild bundle.
    let code = r#"
var defProp = Object.defineProperty;
var helper = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var api = {};
helper(api, { greet: () => greet });
function greet() { return "hello"; }
console.log(api.greet());
"#;
    let pairs = expect_unpack(code, "app.js");

    assert_eq!(
        pairs.len(),
        1,
        "single boundary without ESM export should not split: {:?}",
        pairs.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>()
    );
}

/// Factory modules that reference bindings from scope-hoisted modules should
/// get synthesized imports, and the scope-hoisted modules should export those
/// bindings.  Without this, Dead Code Elimination incorrectly removes code
/// that appears unreferenced within its own module but is used by factories.
#[test]
fn factory_referencing_scope_hoisted_binding_gets_import() {
    // Synthetic bundle: 5 factory modules (f1..f4 are trivial, f5 references
    // `helperFn` which is declared in scope-hoisted module ns_a).
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { var result = helperFn(42); });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { greet: () => greet });
function greet() { return "hello"; }
function helperFn(x) { return x + 1; }
var ns_b = {};
__export(ns_b, { value: () => value });
var value = 99;
export { ns_a, ns_b };
"#;
    let raw_pairs = expect_unpack_raw(bundle);
    let raw_names: Vec<&str> = raw_pairs.iter().map(|(n, _)| n.as_str()).collect();

    // Verify we got the expected modules.
    assert!(
        raw_pairs.len() >= 7,
        "expected factories + scope modules + entry, got {}: {raw_names:?}",
        raw_pairs.len()
    );

    // f5 references helperFn from ns_a — it should have an import statement.
    let f5_code = &raw_pairs.iter().find(|(n, _)| n == "f5.js").unwrap().1;
    assert!(
        f5_code.contains("import") && f5_code.contains("helperFn"),
        "f5.js should import helperFn from the scope-hoisted module:\n{f5_code}"
    );

    // ns_a should export helperFn (it's referenced by f5, a factory module).
    let ns_a_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function greet"))
        .unwrap()
        .1;
    assert!(
        ns_a_code.contains("export") && ns_a_code.contains("helperFn"),
        "ns_a should export helperFn (referenced by factory f5):\n{ns_a_code}"
    );
}

/// When multiple factory modules reference different bindings from the same
/// scope-hoisted module, all referenced bindings should be exported.
#[test]
fn multiple_factories_referencing_scope_hoisted_bindings() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { var x = add(1, 2); });
var f5 = y(() => { var p = PI; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var math_exports = {};
__export(math_exports, { add: () => add, PI: () => PI });
var PI = 3.14;
function add(a, b) { return a + b; }
export { math_exports as math };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    // f4 should import add.
    let f4_code = &raw_pairs.iter().find(|(n, _)| n == "f4.js").unwrap().1;
    assert!(
        f4_code.contains("import") && f4_code.contains("add"),
        "f4.js should import add:\n{f4_code}"
    );

    // f5 should import PI.
    let f5_code = &raw_pairs.iter().find(|(n, _)| n == "f5.js").unwrap().1;
    assert!(
        f5_code.contains("import") && f5_code.contains("PI"),
        "f5.js should import PI:\n{f5_code}"
    );

    // The math module should export both add and PI (they were in the original
    // __export map, plus referenced by factories).
    let math_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("3.14"))
        .unwrap()
        .1;
    assert!(
        math_code.contains("export"),
        "math module should have exports:\n{math_code}"
    );
}

/// Factory modules that don't reference any scope-hoisted bindings should not
/// get any spurious import statements.
#[test]
fn factory_without_scope_hoisted_refs_gets_no_imports() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { greet: () => greet });
function greet() { return "hello"; }
export { ns_a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    // All factory modules should have no import statements.
    for (name, code) in &raw_pairs {
        if name.starts_with("f") && name.ends_with(".js") {
            assert!(
                !code.contains("import"),
                "{name} should not have import statements (no scope-hoisted refs):\n{code}"
            );
        }
    }
}

/// Factory modules that reference a scope-hoisted namespace object (e.g.
/// `ns_a.greet()`) should import it from the scope module that owns the
/// namespace getters, avoiding an entry.js cycle.
#[test]
fn factory_referencing_namespace_imports_from_entry() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { var result = ns_a.greet(); });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { greet: () => greet });
function greet() { return "hello"; }
export { ns_a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    // f5 should import ns_a from the restored namespace module.
    let f5_code = &raw_pairs.iter().find(|(n, _)| n == "f5.js").unwrap().1;
    assert!(
        f5_code.contains("import") && f5_code.contains("ns_a"),
        "f5.js should import ns_a:\n{f5_code}"
    );
    assert!(
        f5_code.contains("./ns_a.js"),
        "f5.js should import ns_a from the namespace module:\n{f5_code}"
    );

    // The scope-hoisted module should export the synthesized namespace object.
    let ns_a_module = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function greet"))
        .unwrap()
        .1;
    assert!(
        ns_a_module.contains("export var ns_a") && ns_a_module.contains("Object.defineProperty"),
        "scope module should export synthesized ns_a namespace:\n{ns_a_module}"
    );
}

/// When the bundle has no ESM `export { ns_a }` but a factory references the
/// namespace, the owning scope module must still export it so the factory
/// import resolves.
#[test]
fn factory_namespace_ref_without_entry_export_adds_export() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { var result = ns_a.greet(); });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { greet: () => greet });
function greet() { return "hello"; }
var ns_b = {};
__export(ns_b, { value: () => value });
var value = 99;
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    // f5 should import ns_a from the restored namespace module.
    let f5_code = &raw_pairs.iter().find(|(n, _)| n == "f5.js").unwrap().1;
    assert!(
        f5_code.contains("import") && f5_code.contains("ns_a") && f5_code.contains("./ns_a.js"),
        "f5.js should import ns_a from the namespace module:\n{f5_code}"
    );

    // The scope module must synthesize an ESM namespace export even though
    // the bundle had no direct `export { ns_a }` declaration.
    let ns_a_module = &raw_pairs
        .iter()
        .find(|(n, _)| n == "ns_a.js")
        .expect("ns_a module should exist")
        .1;
    assert!(
        ns_a_module.contains("export var ns_a") && ns_a_module.contains("Object.defineProperty"),
        "ns_a.js should synthesize a namespace export for the factory import:\n{ns_a_module}"
    );
}

/// When the entry has an aliased export like `export { math_exports as math }`,
/// `math_exports` is NOT directly importable by that name.  A factory that
/// references `math_exports` still needs a synthesized `export { math_exports }`.
#[test]
fn factory_namespace_ref_with_aliased_entry_export_adds_export() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { var result = math_exports.add(1, 2); });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var math_exports = {};
__export(math_exports, { add: () => add });
function add(a, b) { return a + b; }
export { math_exports as math };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    // f5 should import math_exports from entry.js.
    let f5_code = &raw_pairs.iter().find(|(n, _)| n == "f5.js").unwrap().1;
    assert!(
        f5_code.contains("import") && f5_code.contains("math_exports"),
        "f5.js should import math_exports:\n{f5_code}"
    );

    // entry.js must have an unaliased `export { math_exports }` in addition to
    // the existing `export { math_exports as math }`.
    let entry_code = &raw_pairs.iter().find(|(n, _)| n == "entry.js").unwrap().1;
    // Check there's an `export { math_exports }` (unaliased) — not just
    // `export { math_exports as math }`.
    let has_unaliased = entry_code.lines().any(|line| {
        line.contains("export {") && line.contains("math_exports") && !line.contains(" as ")
    });
    assert!(
        has_unaliased,
        "entry.js needs unaliased `export {{ math_exports }}`:\n{entry_code}"
    );
}

/// `export { ns_a as ns_a }` is semantically identical to `export { ns_a }` —
/// both make the binding importable as `ns_a`. No duplicate export should be
/// synthesized.
#[test]
fn same_name_alias_export_does_not_duplicate() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { var result = ns_a.greet(); });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { greet: () => greet });
function greet() { return "hello"; }
export { ns_a as ns_a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let entry_code = &raw_pairs.iter().find(|(n, _)| n == "entry.js").unwrap().1;
    // Count how many `export {` lines mention ns_a — should be exactly one.
    let export_ns_a_count = entry_code
        .lines()
        .filter(|line| line.contains("export {") && line.contains("ns_a"))
        .count();
    assert_eq!(
        export_ns_a_count, 1,
        "entry.js should have exactly one export of ns_a (no duplicate):\n{entry_code}"
    );
}

/// Private helpers only referenced by factory modules (not by other scope-
/// hoisted code) should still be absorbed into the last scope-hoisted module,
/// not left in entry.js.
#[test]
fn factory_only_ref_extends_last_scope_module() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { var x = privateHelper(1); });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { greet: () => greet });
function greet() { return "hello"; }
function privateHelper(x) { return x + 1; }
export { ns_a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    // privateHelper should be in the scope-hoisted module (ns_a), not entry.
    let ns_a_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function greet"))
        .unwrap()
        .1;
    assert!(
        ns_a_code.contains("privateHelper"),
        "privateHelper should be in the scope-hoisted module, not entry:\n{ns_a_code}"
    );

    // f5 should import privateHelper.
    let f5_code = &raw_pairs.iter().find(|(n, _)| n == "f5.js").unwrap().1;
    assert!(
        f5_code.contains("import") && f5_code.contains("privateHelper"),
        "f5.js should import privateHelper:\n{f5_code}"
    );

    // entry should NOT contain privateHelper.
    let entry_code = &raw_pairs.iter().find(|(n, _)| n == "entry.js").unwrap().1;
    assert!(
        !entry_code.contains("privateHelper"),
        "entry.js should NOT contain privateHelper:\n{entry_code}"
    );
}

/// Init factory that reads a binding from another scope module must synthesize
/// an import in the standalone lazy factory module.
#[test]
fn standalone_init_factory_imports_cross_module_reads() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var init_a = y(() => { target = source + 1; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var a_exports = {};
__export(a_exports, { target: () => target });
var target;
var b_exports = {};
__export(b_exports, { source: () => source });
var source = 42;
export { a_exports, b_exports };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let init_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_a.js")
        .expect("init_a module should exist")
        .1;
    // The init body uses `source` from b_exports — must have an import.
    assert!(
        init_code.contains("import { source } from \"./b_exports.js\""),
        "init_a should import `source` from b_exports:\n{init_code}"
    );
    assert!(
        init_code.contains("export function init_a")
            && init_code.contains("target = source + 1")
            && init_code.contains("__wakaru_init_a_initialized")
            && init_code.contains("export { target"),
        "init_a should contain the guarded lazy body and written export:\n{init_code}"
    );
}

/// A CommonJS factory that writes scope-owned state and also unclaimed entry
/// state merges into the scope module, which adopts the entry state. Left
/// standalone, the factory file would declare a second copy of the scope
/// module's state, and writes would no longer reach the reader.
#[test]
fn factory_writing_scope_and_entry_state_merges_and_adopts_the_entry_state() {
    let bundle = r#"
var __commonJS = (cb, mod) => () => (mod || cb((mod = { exports: {} }).exports, mod), mod.exports);
var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
var other = 0;
var first = __commonJS((exports, module) => { ready = 1; other = 2; module.exports = 1; });
var second = __commonJS((exports, module) => { ready = 3; module.exports = 2; });
var ns = {}; __export(ns, { get: () => get });
var ready = 0;
function get() { ready += 1; return ready; }
console.log(second(), first(), ns.get(), other);
export { ns };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let names: Vec<&String> = raw_pairs.iter().map(|(name, _)| name).collect();
    let (_, scope_code) = raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function get"))
        .expect("scope module should exist");
    assert!(
        scope_code.contains("export function first")
            && scope_code.contains("export function second")
            && scope_code.contains("var other")
            && scope_code.matches("var ready").count() == 1,
        "the scope module should absorb both factories and adopt `other`:\n{scope_code}"
    );
    assert!(
        !names.iter().any(|name| name.as_str() == "first.js"),
        "no standalone file should keep a copy of the state: {names:?}"
    );
    let declaring_ready = raw_pairs
        .iter()
        .filter(|(_, code)| code.contains("var ready"))
        .count();
    assert_eq!(
        declaring_ready, 1,
        "`ready` must be declared once: {raw_pairs:#?}"
    );
    assert_eq!(validate_output_modules(&raw_pairs), vec![]);

    let output = unpack(
        bundle,
        DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    assert!(!output.modules.is_empty());
}

/// Adopted state can make another factory an init of the same scope module.
/// That factory comes first in source order, so partition must revisit it.
#[test]
fn factory_writing_only_adopted_state_merges_on_a_later_round() {
    let bundle = r#"
var __commonJS = (cb, mod) => () => (mod || cb((mod = { exports: {} }).exports, mod), mod.exports);
var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
var other = 0;
var zero = __commonJS((exports, module) => { other = 7; module.exports = 0; });
var first = __commonJS((exports, module) => { ready = 1; other = 2; module.exports = 1; });
var second = __commonJS((exports, module) => { ready = 3; module.exports = 2; });
var ns = {}; __export(ns, { get: () => get });
var ready = 0;
function get() { ready += 1; return ready; }
console.log(zero(), second(), first(), ns.get(), other);
export { ns };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let (_, scope_code) = raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function get"))
        .expect("scope module should exist");
    let first_at = scope_code.find("export function first");
    let zero_at = scope_code.find("export function zero");
    assert!(
        zero_at.is_some() && first_at.is_some() && zero_at < first_at,
        "both writers of `other` merge, in source order:\n{scope_code}"
    );
    let declaring_other = raw_pairs
        .iter()
        .filter(|(_, code)| code.contains("var other"))
        .count();
    assert_eq!(
        declaring_other, 1,
        "`other` must be declared once: {raw_pairs:#?}"
    );
    assert_eq!(validate_output_modules(&raw_pairs), vec![]);
}

/// Entry state that an entry statement also writes cannot move into the scope
/// module, so the factory stays standalone. It must not declare its own copy
/// of the scope module's state: the unlinked write is left for output
/// validation to report.
#[test]
fn standalone_factory_does_not_copy_scope_owned_state() {
    let bundle = r#"
var __commonJS = (cb, mod) => () => (mod || cb((mod = { exports: {} }).exports, mod), mod.exports);
var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
var other = 0;
var first = __commonJS((exports, module) => { ready = 1; other = 2; module.exports = 1; });
var second = __commonJS((exports, module) => { ready = 3; module.exports = 2; });
var ns = {}; __export(ns, { get: () => get });
var ready = 0;
function get() { ready += 1; return ready; }
other = 5;
console.log(second(), first(), ns.get(), other);
export { ns };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let (_, first_code) = raw_pairs
        .iter()
        .find(|(name, _)| name == "first.js")
        .expect("the factory stays standalone");
    assert!(
        !first_code.contains("var ready") && !first_code.contains("export { other, ready }"),
        "the standalone factory must not declare the scope module's state:\n{first_code}"
    );
    let findings = validate_output_modules(&raw_pairs);
    assert!(
        findings.iter().any(|finding| {
            finding.kind == OutputFindingKind::UnresolvedReference && finding.filename == "first.js"
        }),
        "the unlinked write should be reported: {findings:?}"
    );
}

/// If a scope-hoisted module also writes state initialized by a lazy factory,
/// the factory must merge into that scope module. Otherwise the scope module
/// would assign to a read-only ESM import.
#[test]
fn scope_writer_claims_factory_owned_state_and_init() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var init_state = y(() => { shared = { count: 0 }; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_writer = {};
__export(ns_writer, { read: () => read, write: () => write });
var shared;
function read() { return shared; }
function write(value) { shared = value; }
init_state();
console.log(shared);
export { ns_writer };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    assert!(
        raw_pairs.iter().all(|(name, _)| name != "init_state.js"),
        "init factory should merge into the scope writer module: {:?}",
        raw_pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );

    let (writer_name, writer_code) = raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function write"))
        .expect("scope writer module should exist");
    assert!(
        writer_code.contains("var shared")
            && writer_code.contains("export { shared }")
            && writer_code.contains("export function init_state")
            && writer_code.contains("shared = value")
            && !writer_code.contains("import { shared"),
        "writer module should own the shared mutable state and init factory:\n{writer_code}"
    );

    let entry_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "entry.js")
        .expect("entry module should exist")
        .1;
    let writer_import = format!("from \"./{writer_name}\"");
    assert!(
        entry_code.contains(&writer_import) && !entry_code.contains("from \"./init_state.js\""),
        "entry should import claimed factory state from the scope writer:\n{entry_code}"
    );
}

/// esbuild hoists function declarations ahead of a module's namespace/export
/// boundary. Such support declarations are adopted into the recovered module
/// after the initial partition, so their writes must still participate in
/// factory-state ownership.
#[test]
fn adopted_scope_writer_claims_factory_owned_state_and_init() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var init_state = y(() => { shared = { count: 0 }; });
var shared;
function read() { return shared; }
function write(value) { shared = value; }
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_writer = {};
__export(ns_writer, { marker: () => marker, read: () => read, write: () => write });
var marker = "writer";
init_state();
console.log(marker, shared);
export { ns_writer };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    assert!(
        raw_pairs.iter().all(|(name, _)| name != "init_state.js"),
        "the adopted writer should claim the init factory: {:?}",
        raw_pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    let writer_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function write"))
        .expect("scope writer module should exist")
        .1;
    assert!(
        writer_code.contains("var shared")
            && writer_code.contains("export function init_state")
            && writer_code.contains("shared = value")
            && !writer_code.contains("import { shared"),
        "the adopted writer must own the mutable state and initializer:\n{writer_code}"
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "the adopted writer must not assign to an imported binding"
    );
}

/// When a scope writer claims a lazy factory, every support binding owned by
/// that factory moves with it. Other recovered modules must import those
/// bindings from the new owner rather than the removed factory filename.
#[test]
fn claimed_factory_support_bindings_follow_scope_owner() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
function seed() { return { count: 0 }; }
var init_state = y(() => { shared = seed(); });
var shared;
function write(value) { shared = value; }
function readSeed() { return seed(); }
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_writer = {};
__export(ns_writer, { marker: () => marker, write: () => write });
var marker = "writer";
var ns_reader = {};
__export(ns_reader, { markerReader: () => markerReader, readSeed: () => readSeed });
var markerReader = "reader";
init_state();
console.log(marker, markerReader, readSeed(), shared);
export { ns_writer, ns_reader };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    assert!(
        raw_pairs.iter().all(|(name, _)| name != "init_state.js"),
        "the claimed init factory should not leave a standalone module: {:?}",
        raw_pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    let owner_name = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("export function init_state"))
        .expect("scope owner should contain the init factory")
        .0;
    let reader_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function readSeed"))
        .expect("reader module should exist")
        .1;
    assert!(
        reader_code.contains(&format!("from \"./{owner_name}\""))
            && !reader_code.contains("from \"./init_state.js\""),
        "factory support imports must follow the claimed owner:\n{reader_code}"
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "claiming a factory must not leave dangling imports"
    );
}

/// A binding referenced by a claimed lazy factory may already belong to the
/// scope module that claims it. It must not be materialized a second time as
/// relocated factory support.
#[test]
fn claimed_factory_does_not_duplicate_existing_scope_binding() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var init_state = y(() => { shared = new Marker(); });
var shared;
function write(value) { shared = value; }
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_writer = {};
__export(ns_writer, { Marker: () => Marker, write: () => write });
class Marker {}
init_state();
console.log(shared);
export { ns_writer };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let owner_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("export function init_state"))
        .expect("scope owner should contain the init factory")
        .1;
    assert_eq!(
        owner_code.matches("class Marker").count(),
        1,
        "the scope-local class must not be copied as factory support:\n{owner_code}"
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "the claimed factory owner must remain valid ESM"
    );
}

/// A claimed factory can call support that already belongs to another scope
/// module. Keep that declaration with its existing mutable state instead of
/// relocating it into the factory's new owner.
#[test]
fn claimed_factory_preserves_existing_support_owner() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var init_target = y(() => { state = 1; register("ready"); });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_registry = {};
__export(ns_registry, { readRegistry: () => readRegistry, register: () => register });
var registry;
function readRegistry() { return registry; }
function register(value) { registry = value; }
var ns_target = {};
__export(ns_target, { readState: () => readState, writeState: () => writeState });
var state;
function readState() { return state; }
function writeState(value) { state = value; }
init_target();
console.log(readRegistry(), readState());
export { ns_registry, ns_target };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    assert!(
        raw_pairs.iter().all(|(name, _)| name != "init_target.js"),
        "the state writer should still claim its init factory: {raw_pairs:#?}"
    );
    let (registry_name, registry_code) = raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function register"))
        .expect("registry scope module should own its support function");
    let target_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("export function init_target"))
        .expect("target scope module should own the init factory")
        .1;
    assert!(
        registry_code.contains("var registry")
            && target_code.contains(&format!("from \"./{registry_name}\""))
            && !target_code.contains("function register"),
        "scope-owned support and its state must stay together:\nregistry:\n{registry_code}\ntarget:\n{target_code}"
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "preserving the support owner must avoid imported-binding writes"
    );
}

/// A standalone lazy factory can close over a hoisted support function that
/// writes state initialized by another lazy factory. Those factories and the
/// support declaration must share one ESM owner; otherwise both the writer
/// module and the retained entry copy assign to imported bindings.
#[test]
fn standalone_factory_support_writer_shares_mutable_state_owner() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
function writeBoth(value) { left = value; right = value; }
function runWrite(value) { writeBoth(value); }
var init_left = y(() => { left = 0; });
var init_right = y(() => { right = 0; runWrite(1); });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var left;
var right;
init_left();
init_right();
runWrite(2);
console.log(left, right);
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let owner_modules: Vec<_> = raw_pairs
        .iter()
        .filter(|(_, code)| {
            code.contains("export function init_left")
                || code.contains("export function init_right")
        })
        .collect();
    assert_eq!(
        owner_modules.len(),
        1,
        "cross-writing lazy factories should emit one owner module: {raw_pairs:#?}"
    );
    let owner_code = &owner_modules[0].1;
    assert!(
        owner_code.contains("export function init_left")
            && owner_code.contains("export function init_right")
            && owner_code.contains("function writeBoth")
            && owner_code.contains("function runWrite")
            && !owner_code.contains("import { left")
            && !owner_code.contains("import { right"),
        "the combined owner must contain both initializers, support writers, and state:\n{owner_code}"
    );
    let entry_code = &raw_pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        entry_code.contains("import {")
            && entry_code.contains("runWrite")
            && !entry_code.contains("function writeBoth")
            && !entry_code.contains("function runWrite"),
        "entry should call the relocated support function instead of retaining a writer copy:\n{entry_code}"
    );
    // The mutable state must relocate with its writers. A retained entry
    // declaration would fork the binding: writers mutate the owner's copy
    // while the entry reads its own dead one.
    assert!(
        !entry_code.contains("var left") && !entry_code.contains("var right"),
        "entry must not redeclare relocated mutable state:\n{entry_code}"
    );
    assert!(
        entry_code.contains("left") && entry_code.contains("right"),
        "entry reads must resolve through imports of the relocated state:\n{entry_code}"
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "factory support writers must not assign to imports"
    );
}

/// An adopted helper has the same write restrictions as an ordinary body
/// declaration: entry-owned state cannot become an immutable import, so the
/// module that needs the helper stays beside the state.
#[test]
fn module_whose_support_writes_entry_state_stays_in_the_entry() {
    for body in [
        "state = 1;",
        "state++;",
        "[state] = [1];",
        "for (state of [1]) {}",
    ] {
        let bundle = format!(
            r#"{SCOPE_HELPERS}
function write() {{ {body} }}
var ns = {{}}; __export(ns, {{ write: () => write }});
function start() {{ write(); }}
var extra = {{}}; __export(extra, {{ read: () => read }});
function read() {{ return 7; }}
var state = 0;
ns.write(); record(state); export {{ ns, extra }};
"#
        );
        for pairs in [
            expect_unpack_raw(&bundle),
            expect_unpack(&bundle, "bundle.js"),
        ] {
            assert_eq!(module_names(&pairs), ["extra.js", "entry.js"]);
            let entry = entry_code(&pairs);
            assert!(
                entry.contains("function write") && entry.contains("var ns = {}")
                    || entry.contains("const ns = {"),
                "{entry}"
            );
            assert_eq!(validate_output_modules(&pairs), vec![]);
        }
    }
}

/// The write inventory is binding-aware: local assignments and property
/// mutations do not prevent a deferred read of the imported object binding.
#[test]
fn adopted_support_reads_still_import_entry_state() {
    for body in [
        "return state;",
        "function local(state) { state = 1; } local(0); return state;",
        "state.value = 1; return state;",
    ] {
        let bundle = format!(
            r#"{SCOPE_HELPERS}
function read() {{ {body} }}
var ns = {{}}; __export(ns, {{ read: () => read }});
function start() {{ return read(); }}
var extra = {{}}; __export(extra, {{ other: () => other }});
function other() {{ return 7; }}
var state = {{ value: 0 }};
record(ns.read()); export {{ ns, extra }};
"#
        );
        for pairs in [
            expect_unpack_raw(&bundle),
            expect_unpack(&bundle, "bundle.js"),
        ] {
            let owner = &pairs.iter().find(|(name, _)| name == "ns.js").unwrap().1;
            assert!(
                owner.contains("from \"./entry.js\""),
                "deferred read stays linked: {owner}"
            );
            assert_eq!(validate_output_modules(&pairs), vec![]);
        }
    }
}

/// A CommonJS factory keeps its callable/cache boundary when its support
/// writer shares state with a lazy ESM initializer.
#[test]
fn cjs_support_writer_shares_lazy_state_owner() {
    let bundle = r#"
var __esm = (fn, value) => () => (fn && (value = fn(fn = 0)), value);
var __commonJS = (cb, mod) => () => (mod || cb((mod = { exports: {} }).exports, mod), mod.exports);
var ready;
function enable() { ready = true; return ready; }
var init_state = __esm(() => { record('state'); ready = false; });
var require_lib = __commonJS((exports, module) => {
  init_state(); record('lib');
  module.exports = { enable, read: () => ready };
});
record('before');
var one = require_lib(); var two = require_lib();
record([one === two, one.read(), one.enable(), two.read()]);
"#;
    let pairs = expect_unpack_raw(bundle);
    let owner = &pairs
        .iter()
        .find(|(_, code)| code.contains("function enable"))
        .unwrap()
        .1;
    assert!(
        owner.contains("export function init_state")
            && owner.contains("export function require_lib"),
        "state, writer, and both callable factories must share an owner: {pairs:#?}"
    );
    let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
    assert!(
        !entry.contains("function enable") && !entry.contains("var ready"),
        "entry must not retain a second copy of the mutable state: {entry}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
    assert_eq!(
        validate_output_modules(&expect_unpack(bundle, "bundle.js")),
        vec![]
    );
}

/// An entry-owned hoisted function may write state extracted into a namespace
/// module even when that module never calls the writer itself.
#[test]
fn scope_state_adopts_entry_hoisted_writer() {
    let bundle = r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
var ns = {}; __export(ns, { read: () => read });
function read() { return ready; }
var ready = false;
function enable() { if (!ready) { ready = true; record('enabled'); } }
record(read()); enable(); enable(); record(read());
export { ns };
"#;
    let pairs = expect_unpack_raw(bundle);
    let owner = &pairs
        .iter()
        .find(|(_, code)| code.contains("var ready"))
        .unwrap()
        .1;
    assert!(
        owner.contains("function enable"),
        "state must own its hoisted writer: {pairs:#?}"
    );
    let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
    assert!(
        !entry.contains("function enable"),
        "entry must call the relocated writer: {entry}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
    assert_eq!(
        validate_output_modules(&expect_unpack(bundle, "bundle.js")),
        vec![]
    );
}

#[test]
fn scope_writer_adoption_requires_local_dependencies_and_binding_writes() {
    let prefix = r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
var ns = {}; __export(ns, { read: () => read });
function read() { return state; }
var state = {};
"#;
    for tail in [
        "function write(state) { state = {}; } write({});",
        "function write() { state.value = true; } write();",
    ] {
        let pairs = expect_unpack_raw(&format!("{prefix} {tail} export {{ ns }};"));
        let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
        assert!(
            entry.contains("function write"),
            "shadowed/property writes must not nominate a writer: {pairs:#?}"
        );
    }
}

#[test]
fn scope_entry_writer_reads_entry_class_after_initialization() {
    let bundle = r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
var ns = {}; __export(ns, { read: () => read });
function read() { return ready; }
var ready = false;
class Value { static read() { return true; } }
function enable() { ready = Value.read(); }
enable(); record(read());
export { ns };
"#;
    let pairs = expect_unpack_raw(bundle);
    let owner = &pairs
        .iter()
        .find(|(_, code)| code.contains("var ready"))
        .unwrap()
        .1;
    assert!(
        owner.contains("function enable") && owner.contains("from \"./entry.js\""),
        "the deferred writer must import its entry dependency: {pairs:#?}"
    );
    let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
    assert!(
        entry.contains("class Value") && !entry.contains("function enable"),
        "entry retains the class initializer and calls the relocated function: {entry}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
    assert_eq!(
        validate_output_modules(&expect_unpack(bundle, "bundle.js")),
        vec![]
    );
}

#[test]
fn scope_writer_with_reassigned_function_binding_stays_in_entry() {
    let bundle = r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
var ns = {}; __export(ns, { read: () => read });
function read() { return ready; }
var ready = false;
function enable() { ready = true; }
enable = replacement;
enable();
export { ns };
"#;
    let pairs = expect_unpack_raw(bundle);
    let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
    assert!(
        entry.contains("function enable"),
        "moving a reassigned function would create a new import write: {pairs:#?}"
    );
}

#[test]
fn deferred_writer_import_is_independent_of_an_unsafe_sibling_consumer() {
    let bundle = r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
var early_ns = {}; __export(early_ns, { early: () => early });
function early() { return Value.read(); }
consume(early);
var late_ns = {}; __export(late_ns, { read: () => read });
function read() { return ready; }
var ready = false;
class Value { static read() { return true; } }
function enable() { ready = Value.read(); }
enable();
export { early_ns, late_ns };
"#;
    for pairs in [
        expect_unpack_raw(bundle),
        expect_unpack(bundle, "bundle.js"),
    ] {
        let late = &pairs
            .iter()
            .find(|(_, code)| code.contains("function enable"))
            .unwrap()
            .1;
        assert!(
            late.contains("from \"./entry.js\""),
            "safe consumer must get its import despite an unsafe sibling: {pairs:#?}"
        );
        let early = &pairs
            .iter()
            .find(|(_, code)| code.contains("function early"))
            .unwrap()
            .1;
        assert!(
            !early.contains("from \"./entry.js\""),
            "unsafe consumer must not acquire an eager entry edge: {early}"
        );
    }
}

#[test]
fn scope_entry_writer_does_not_adopt_a_reassigned_entry_dependency() {
    let bundle = r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
function value() { return false; }
var ns = {}; __export(ns, { read: () => read });
function read() { return ready; }
var ready = false;
function enable() { ready = value(); }
value = () => true;
enable();
export { ns };
"#;
    let pairs = expect_unpack_raw(bundle);
    let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
    assert!(
        entry.contains("function value") && !entry.contains("function enable"),
        "writer dependencies must keep their entry ownership and writes: {pairs:#?}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
    assert_eq!(
        validate_output_modules(&expect_unpack(bundle, "bundle.js")),
        vec![]
    );
}

#[test]
fn scope_entry_writer_keeps_external_import_dependency() {
    let bundle = r#"
import { notify } from "external";
var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
var ns = {}; __export(ns, { read: () => read });
function read() { return ready; }
var ready = false;
function enable() { ready = true; notify(); }
enable();
export { ns };
"#;
    let pairs = expect_unpack_raw(bundle);
    let owner = &pairs
        .iter()
        .find(|(_, code)| code.contains("var ready"))
        .unwrap()
        .1;
    assert!(
        owner.contains("function enable") && owner.contains("from \"external\""),
        "relocated writer must retain its external dependency: {pairs:#?}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

/// Factories that assign a top-level binding directly are writers of that
/// state, like support declarations. Every such factory joins one ownership
/// group, the group declares the state once, and entry.js re-imports it
/// instead of keeping a second copy.
#[test]
fn standalone_factories_writing_shared_state_share_one_owner() {
    let bundle = r#"
var __esm = (fn, value) => () => (fn && (value = fn(fn = 0)), value);
var __commonJS = (cb, mod) => () => (mod || cb((mod = { exports: {} }).exports, mod), mod.exports);
var ready = 0;
var require_lib = __commonJS((exports, module) => { ready = 1; module.exports = { read: () => ready }; });
var init_lib = __esm(() => { ready = 2; });
record(require_lib().read()); init_lib(); record(require_lib().read()); record(ready);
"#;
    for pairs in [
        expect_unpack_raw(bundle),
        expect_unpack(bundle, "bundle.js"),
    ] {
        let declarations: Vec<&String> = pairs
            .iter()
            .filter(|(_, code)| code.contains("var ready = 0") || code.contains("let ready = 0"))
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            declarations.len(),
            1,
            "the state must be declared exactly once: {pairs:#?}"
        );
        let owner = &pairs
            .iter()
            .find(|(name, _)| name == declarations[0])
            .unwrap()
            .1;
        assert!(
            owner.contains("export function require_lib")
                && owner.contains("export function init_lib"),
            "both writers must share the state owner: {owner}"
        );
        let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
        assert!(
            !entry.contains("var ready") && !entry.contains("let ready") && entry.contains("ready"),
            "entry must import the single mutable copy: {entry}"
        );
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

/// An entry function declaration that writes factory-owned state joins the
/// ownership unit like a support declaration: the group declares the state
/// and exports the writer, and entry calls it through an import.
#[test]
fn entry_function_writer_joins_factory_state_group() {
    for factory in [
        "var load = __commonJS((exports, module) => { ready = 1; module.exports = 1; });",
        "var load = __esm(() => { ready = 1; });",
    ] {
        let bundle = format!(
            r#"
var __esm = (fn, value) => () => (fn && (value = fn(fn = 0)), value);
var __commonJS = (cb, mod) => () => (mod || cb((mod = {{ exports: {{}} }}).exports, mod), mod.exports);
var require_dummy = __commonJS((exports, module) => {{ module.exports = {{}}; }});
var ready = 0;
{factory}
function reset() {{ ready = 2; }}
record(load()); reset(); record(ready); record(require_dummy());
export {{ reset }};
"#
        );
        for pairs in [
            expect_unpack_raw(&bundle),
            expect_unpack(&bundle, "bundle.js"),
        ] {
            let owners: Vec<&(String, String)> = pairs
                .iter()
                .filter(|(_, code)| code.contains("ready = 0"))
                .collect();
            assert_eq!(owners.len(), 1, "state declared once: {pairs:#?}");
            let owner = &owners[0].1;
            assert!(
                owner.contains("function reset") && owner.contains("export function load"),
                "writer and factory share the state owner: {owner}"
            );
            let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
            assert!(
                !entry.contains("ready = 0")
                    && !entry.contains("function reset")
                    && entry.contains("reset()")
                    && entry.contains("export { reset }"),
                "entry calls and re-exports the relocated writer: {entry}"
            );
            assert_eq!(validate_output_modules(&pairs), vec![]);
        }
    }
}

/// An entry writer that cannot move or join the group cancels the split. A
/// CommonJS factory demotes like a lazy ESM initializer: the entry keeps the
/// state, the writer, and a synthesized cached callable.
#[test]
fn unrelocatable_entry_writer_demotes_cjs_factory_group() {
    for writer in [
        "var reset = () => { ready = 2; };",
        "function reset() { ready = 2; } reset = () => { ready = 3; };",
    ] {
        let bundle = format!(
            r#"
var __commonJS = (cb, mod) => () => (mod || cb((mod = {{ exports: {{}} }}).exports, mod), mod.exports);
var ready = 0;
var load = __commonJS((exports, module) => {{ ready = 1; module.exports = {{ read: () => ready }}; }});
{writer}
record(load().read()); reset(); record(ready);
"#
        );
        for pairs in [
            expect_unpack_raw(&bundle),
            expect_unpack(&bundle, "bundle.js"),
        ] {
            assert!(
                pairs.iter().all(|(name, _)| name != "load.js"),
                "the group must demote into entry: {pairs:#?}"
            );
            let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
            assert!(
                entry.contains("ready = 0")
                    && entry.contains("function load()")
                    && entry.contains("__wakaru_load_cache")
                    && entry.contains("ready = 1")
                    && entry.contains("ready = 2"),
                "entry keeps state, writer, and the cached factory: {entry}"
            );
            assert_eq!(validate_output_modules(&pairs), vec![]);
        }
    }
}

/// Cancelling a multi-factory split must remove its compatibility aliases,
/// while aliases of a surviving writer group still point to a real owner.
#[test]
fn demoted_factory_group_leaves_no_forwarding_modules() {
    let bundle = format!(
        r#"{SCOPE_HELPERS}
var state = 0;
var first = __commonJS((exports, module) => {{ state = 1; module.exports = () => state; }});
var second = __commonJS((exports, module) => {{ state = 2; module.exports = () => state; }});
var reset = () => {{ state = 3; }};
var other = 0;
var keep_first = __commonJS((exports, module) => {{ other = 4; module.exports = () => other; }});
var keep_second = __commonJS((exports, module) => {{ other = 5; module.exports = () => other; }});
record(first()()); record(second()()); reset(); record(state);
record(keep_first()()); record(keep_second()());
"#
    );
    for pairs in [
        expect_unpack_raw(&bundle),
        expect_unpack(&bundle, "bundle.js"),
    ] {
        assert!(
            pairs
                .iter()
                .all(|(name, _)| name != "first.js" && name != "second.js"),
            "demoted members must leave no standalone or forwarding file: {pairs:#?}"
        );
        assert!(pairs.iter().any(|(name, _)| name == "keep_first.js"));
        assert!(pairs.iter().any(|(name, _)| name == "keep_second.js"));
        let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
        assert!(entry.contains("function first()") && entry.contains("function second()"));
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

/// Scope extraction precedes factory demotion. Imports for those provisional
/// owners must not survive after both state and callables return to entry.
#[test]
fn demoted_factory_state_has_no_stale_entry_import() {
    for factories in [
        "var first = __esm(() => { state = 1; }); var second = __esm(() => { state = 2; });",
        "var first = __commonJS(() => { state = 1; }); var second = __commonJS(() => { state = 2; });",
    ] {
        let bundle = format!(
            r#"{SCOPE_HELPERS}
var state = 0;
{factories}
var reset = () => {{ state = 3; }};
first(); record(state); second(); record(state); reset(); record(state);
var extra = {{}}; __export(extra, {{ get: () => get }});
function get() {{ return 7; }}
record(extra.get()); export {{ extra }};
"#
        );
        for pairs in [expect_unpack_raw(&bundle), expect_unpack(&bundle, "bundle.js")] {
            let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
            assert!(entry.contains("function first()") && entry.contains("function second()"));
            assert!(entry.contains("state = 0"));
            assert!(
                !entry.contains("from \"./first.js\"") && !entry.contains("from \"./second.js\""),
                "entry cannot import demoted factory state: {entry}"
            );
            assert_eq!(validate_output_modules(&pairs), vec![]);
        }
    }
}

/// A factory declared in a mixed declaration leaves its sibling declarator
/// in entry. With an unrelocatable entry writer the group still cancels its
/// split, and no assignment to an import survives.
#[test]
fn mixed_declaration_factory_group_demotes_with_entry_writer() {
    let bundle = r#"
var __commonJS = (cb, mod) => () => (mod || cb((mod = { exports: {} }).exports, mod), mod.exports);
var ready = 0, load = __commonJS((exports, module) => { ready = 1; module.exports = 1; });
var reset = () => { ready = 2; };
record(load()); reset(); record(ready);
"#;
    for pairs in [
        expect_unpack_raw(bundle),
        expect_unpack(bundle, "bundle.js"),
    ] {
        let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
        assert!(
            entry.contains("ready = 0") && entry.contains("ready = 2"),
            "entry keeps the state its writer assigns: {pairs:#?}"
        );
        assert!(
            validate_output_modules(&pairs)
                .iter()
                .all(|finding| finding.kind != OutputFindingKind::AssignToImport),
            "no import write may remain: {pairs:#?}"
        );
    }
}

/// A demoted factory's synthesized cache or guard must not reuse a name the
/// entry already declares: a `var` collision silently skips the factory body
/// and a lexical collision is a duplicate declaration.
#[test]
fn demoted_factory_helpers_avoid_entry_declarations() {
    let cjs = "var load = __commonJS((exports, module) => { ready = 1; module.exports = 1; });";
    let esm = "var load = __esm(() => { ready = 1; });";
    let cjs_local = "var load = __commonJS((exports, module) => { var __wakaru_load_cache$2 = 7; ready = 1; module.exports = __wakaru_load_cache$2; });";
    let esm_local = "var load = __esm(() => { var __wakaru_load_initialized$2 = 7; ready = __wakaru_load_initialized$2; });";
    for (factory, existing, helper, fresh) in [
        (
            cjs,
            "var __wakaru_load_cache = 42;",
            "__wakaru_load_cache",
            "$2",
        ),
        (
            cjs,
            "let __wakaru_load_cache = 42;",
            "__wakaru_load_cache",
            "$2",
        ),
        (
            esm,
            "var __wakaru_load_initialized = 42;",
            "__wakaru_load_initialized",
            "$2",
        ),
        (
            esm,
            "let __wakaru_load_initialized = 42;",
            "__wakaru_load_initialized",
            "$2",
        ),
        // A factory-local binding occupying the next candidate would shadow
        // the cache inside the callable and re-run the body on every call.
        (
            cjs_local,
            "var __wakaru_load_cache = 42;",
            "__wakaru_load_cache",
            "$3",
        ),
        (
            esm_local,
            "var __wakaru_load_initialized = 42;",
            "__wakaru_load_initialized",
            "$3",
        ),
    ] {
        let bundle = format!(
            r#"
var __esm = (fn, value) => () => (fn && (value = fn(fn = 0)), value);
var __commonJS = (cb, mod) => () => (mod || cb((mod = {{ exports: {{}} }}).exports, mod), mod.exports);
var require_dummy = __commonJS((exports, module) => {{ module.exports = {{}}; }});
{existing}
var ready = 0;
{factory}
var reset = () => {{ ready = 2; }};
load(); reset(); record([ready, {helper}]); record(require_dummy());
"#
        );
        let pairs = expect_unpack_raw(&bundle);
        let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
        assert!(
            entry.contains("function load()")
                && entry.contains(&format!("{helper} = 42"))
                && entry.contains(&format!("var {helper}{fresh}")),
            "the demoted helper must take a fresh name: {entry}"
        );
        assert_eq!(
            entry.matches(&format!("{helper} = 42")).count(),
            1,
            "the existing declaration stays untouched: {entry}"
        );
        assert_eq!(validate_output_modules(&pairs), vec![]);
        assert_eq!(
            validate_output_modules(&expect_unpack(&bundle, "bundle.js")),
            vec![]
        );
    }
}

/// A demoted factory's helper must not take a name the entry reads as a
/// free (global) reference, at top level or inside another restored body
/// named after it: the read would observe the helper instead of the global.
#[test]
fn demoted_factory_helpers_avoid_entry_free_references() {
    for (factories, calls, helper) in [
        (
            "var alpha = __commonJS((exports, module) => { ready = 1; module.exports = 1; });",
            "record(typeof __wakaru_alpha_cache); record(alpha()); record(typeof __wakaru_alpha_cache);",
            "__wakaru_alpha_cache",
        ),
        (
            "var alpha = __esm(() => { ready = 1; });",
            "record(typeof __wakaru_alpha_initialized); alpha(); record(typeof __wakaru_alpha_initialized);",
            "__wakaru_alpha_initialized",
        ),
        (
            "var alpha = __commonJS((exports, module) => { ready = 1; module.exports = 1; });\n\
             var beta = __commonJS((exports, module) => { ready = 3; module.exports = typeof __wakaru_alpha_cache; });",
            "record(alpha()); record(beta());",
            "__wakaru_alpha_cache",
        ),
    ] {
        let bundle = format!(
            r#"
var __esm = (fn, value) => () => (fn && (value = fn(fn = 0)), value);
var __commonJS = (cb, mod) => () => (mod || cb((mod = {{ exports: {{}} }}).exports, mod), mod.exports);
var require_dummy = __commonJS((exports, module) => {{ module.exports = {{}}; }});
var ready = 0;
{factories}
var reset = () => {{ ready = 2; }};
{calls} reset(); record(ready); record(require_dummy());
"#
        );
        let pairs = expect_unpack_raw(&bundle);
        let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
        assert!(
            entry.contains("function alpha()")
                && entry.contains(&format!("var {helper}$2"))
                && !entry.contains(&format!("{helper} =")),
            "the helper must not take the free reference's name: {entry}"
        );
        assert_eq!(validate_output_modules(&pairs), vec![]);
        assert_eq!(
            validate_output_modules(&expect_unpack(&bundle, "bundle.js")),
            vec![]
        );
    }
}

const SCOPE_HELPERS: &str = r#"
var __esm = (fn, value) => () => (fn && (value = fn(fn = 0)), value);
var __commonJS = (cb, mod) => () => (mod || cb((mod = { exports: {} }).exports, mod), mod.exports);
var __defProp = Object.defineProperty;
var __export = (target, all) => { for (var name in all) __defProp(target, name, { get: all[name], enumerable: true }); };
"#;

/// A CommonJS factory whose written state sits inside a scope module's
/// region follows the lazy ESM initializer path: the factory keeps its
/// cached callable next to the state it owns, and the module's call to it
/// resolves either locally or through an import.
#[test]
fn scope_module_reaches_cjs_factory_writing_region_state() {
    let bundle = format!(
        r#"{SCOPE_HELPERS}
var ns = {{}}; __export(ns, {{ get: () => get }});
function get() {{ return load(); }}
var ready = 0;
var load = __commonJS((exports, module) => {{ ready = 1; module.exports = 1; }});
record(ns.get()); record(ready);
export {{ ns }};
"#
    );
    for pairs in [
        expect_unpack_raw(&bundle),
        expect_unpack(&bundle, "bundle.js"),
    ] {
        let owners: Vec<&(String, String)> = pairs
            .iter()
            .filter(|(_, code)| code.contains("function load()"))
            .collect();
        assert_eq!(owners.len(), 1, "the factory is emitted once: {pairs:#?}");
        let (owner_name, owner) = owners[0];
        assert!(
            owner.contains("__wakaru_load_cache")
                && owner.contains("ready = 1")
                && owner.contains("ready = 0"),
            "the factory keeps its cached callable next to its state: {owner}"
        );
        let ns = &pairs.iter().find(|(name, _)| name == "ns.js").unwrap().1;
        assert!(
            owner_name == "ns.js" || ns.contains("import { load }"),
            "the scope module must reach the factory it calls: {ns}"
        );
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

/// A scope module that calls a standalone CommonJS factory imports it even
/// when that factory assigns entry-owned state.
#[test]
fn scope_module_imports_cjs_factory_that_writes_entry_state() {
    let bundle = format!(
        r#"{SCOPE_HELPERS}
var ready = 0;
var ns = {{}}; __export(ns, {{ get: () => get }});
function get() {{ return load(); }}
var load = __commonJS((exports, module) => {{ ready = 1; module.exports = 1; }});
record(ns.get()); record(ready);
export {{ ns }};
"#
    );
    for pairs in [
        expect_unpack_raw(&bundle),
        expect_unpack(&bundle, "bundle.js"),
    ] {
        let ns = &pairs.iter().find(|(name, _)| name == "ns.js").unwrap().1;
        assert!(
            ns.contains("import { load } from \"./load.js\""),
            "the scope module must import the factory it calls: {ns}"
        );
        let load = &pairs.iter().find(|(name, _)| name == "load.js").unwrap().1;
        assert!(
            load.contains("export function load()") && load.contains("ready = 0"),
            "the standalone factory owns the state it writes: {load}"
        );
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

/// A scope module that writes a CommonJS factory's state claims the factory.
/// The merged factory keeps its cached callable, is exported for entry
/// callers, and still imports the sibling factory its body calls.
#[test]
fn merged_cjs_factory_imports_sibling_factory() {
    let bundle = format!(
        r#"{SCOPE_HELPERS}
var ns = {{}}; __export(ns, {{ get: () => get }});
function get() {{ value += 1; return value; }}
var value = 0;
var fill = __commonJS((exports, module) => {{ value = load(); module.exports = 1; }});
var ready = 0;
var load = __commonJS((exports, module) => {{ ready = 1; module.exports = 1; }});
record(fill()); record(ns.get()); record(ready);
export {{ ns }};
"#
    );
    for pairs in [
        expect_unpack_raw(&bundle),
        expect_unpack(&bundle, "bundle.js"),
    ] {
        let ns = &pairs.iter().find(|(name, _)| name == "ns.js").unwrap().1;
        assert!(
            ns.contains("export function fill()")
                && ns.contains("__wakaru_fill_cache")
                && ns.contains("value = load()")
                && ns.contains("import { load } from \"./load.js\""),
            "the merged factory is emitted with its import: {ns}"
        );
        assert!(
            pairs.iter().all(|(name, _)| name != "fill.js"),
            "no standalone file remains for the merged factory: {pairs:#?}"
        );
        let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
        assert!(
            entry.contains("fill()"),
            "entry keeps calling the merged factory: {entry}"
        );
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

/// When a merged factory references a group that an unrelocatable entry
/// writer would demote, the split cannot be cancelled. The writer's
/// assignment to the imported state remains and output validation reports
/// it; the state is never forked into a second silent copy.
#[test]
fn undemotable_writer_group_keeps_validator_visible_residual() {
    let bundle = format!(
        r#"{SCOPE_HELPERS}
var ns = {{}}; __export(ns, {{ get: () => get }});
function get() {{ value += 1; return value; }}
var value = 0;
var fill = __commonJS((exports, module) => {{ value = load(); module.exports = 1; }});
var ready = 0;
var load = __commonJS((exports, module) => {{ ready = 1; module.exports = 1; }});
var reset = () => {{ ready = 2; }};
record(fill()); record(ns.get()); reset(); record(ready);
export {{ ns }};
"#
    );
    for pairs in [
        expect_unpack_raw(&bundle),
        expect_unpack(&bundle, "bundle.js"),
    ] {
        assert_eq!(
            pairs
                .iter()
                .filter(|(_, code)| code.contains("ready = 0"))
                .count(),
            1,
            "the state must not fork: {pairs:#?}"
        );
        let findings = validate_output_modules(&pairs);
        assert!(
            findings.len() == 1
                && findings[0].filename == "entry.js"
                && findings[0].kind == OutputFindingKind::AssignToImport,
            "the residual is exactly the entry writer's import assignment: {findings:#?}"
        );
    }
}

/// Synthesized factory caches and guards avoid names declared in the module
/// they are emitted into, for merged and standalone emission alike.
#[test]
fn factory_helpers_avoid_module_declarations() {
    let merged = format!(
        r#"{SCOPE_HELPERS}
var ns = {{}}; __export(ns, {{ get: () => get }});
function get() {{ ready = 5; return load() + __wakaru_load_cache; }}
var __wakaru_load_cache = 40;
var ready = 0;
var load = __commonJS((exports, module) => {{ ready = 1; module.exports = 2; }});
record(ns.get());
export {{ ns }};
"#
    );
    let standalone = format!(
        r#"{SCOPE_HELPERS}
var __wakaru_load_cache = 40;
var __wakaru_init_initialized = 40;
var load = __commonJS((exports, module) => {{ module.exports = __wakaru_load_cache; }});
var init = __esm(() => {{ record(__wakaru_init_initialized); }});
record(load()); init();
"#
    );
    // The factory bodies themselves declare the base name and the next
    // candidate, as a local and as a parameter.
    let body_locals = format!(
        r#"{SCOPE_HELPERS}
var load = __commonJS((exports, module) => {{ var __wakaru_load_cache = 40, __wakaru_load_cache$2 = 1; module.exports = __wakaru_load_cache; }});
var init = __esm(() => {{ var __wakaru_init_initialized = 40; record(((__wakaru_init_initialized$2) => __wakaru_init_initialized$2)(__wakaru_init_initialized)); }});
record(load()); init();
"#
    );
    for (bundle, owner, helper, fresh) in [
        (&merged, "ns.js", "__wakaru_load_cache", "$2"),
        (&standalone, "load.js", "__wakaru_load_cache", "$2"),
        (&standalone, "init.js", "__wakaru_init_initialized", "$2"),
        (&body_locals, "load.js", "__wakaru_load_cache", "$3"),
        (&body_locals, "init.js", "__wakaru_init_initialized", "$3"),
    ] {
        let pairs = expect_unpack_raw(bundle);
        let code = &pairs.iter().find(|(name, _)| name == owner).unwrap().1;
        assert!(
            code.contains(&format!("{helper} = 40"))
                && code.contains(&format!("var {helper}{fresh}")),
            "the helper must take a fresh name next to the user declaration: {code}"
        );
        assert_eq!(validate_output_modules(&pairs), vec![]);
        assert_eq!(
            validate_output_modules(&expect_unpack(bundle, "bundle.js")),
            vec![]
        );
    }
}

/// A factory merged into a scope module must not take a name the module
/// reads as a free (global) reference: after the first call the read would
/// observe the helper instead of the global.
#[test]
fn merged_factory_helpers_avoid_scope_module_free_references() {
    let bundle = format!(
        r#"{SCOPE_HELPERS}
var ns = {{}}; __export(ns, {{ get: () => get }});
function get() {{ ready = 5; return [alpha(), typeof __wakaru_alpha_cache]; }}
var ready = 0;
var alpha = __commonJS((exports, module) => {{ ready = 1; module.exports = 2; }});
record(ns.get()); record(typeof __wakaru_alpha_cache);
export {{ ns }};
"#
    );
    let pairs = expect_unpack_raw(&bundle);
    let ns = &pairs.iter().find(|(name, _)| name == "ns.js").unwrap().1;
    assert!(
        ns.contains("function alpha()")
            && ns.contains("var __wakaru_alpha_cache$2")
            && ns.contains("typeof __wakaru_alpha_cache\n")
            && !ns.contains("__wakaru_alpha_cache ="),
        "the helper must not take the module's free reference: {ns}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
    assert_eq!(
        validate_output_modules(&expect_unpack(&bundle, "bundle.js")),
        vec![]
    );
}

/// In a factory group module, a later factory body that reads an earlier
/// factory's helper name as a free reference keeps reading the global: the
/// earlier helper is named only after every body in the group is reserved.
#[test]
fn group_factory_helpers_avoid_later_body_free_references() {
    let bundle = format!(
        r#"{SCOPE_HELPERS}
var other = 0;
var alpha = __commonJS((exports, module) => {{ other = 4; module.exports = () => other; }});
var beta = __commonJS((exports, module) => {{ other = 5; module.exports = typeof __wakaru_alpha_cache; }});
record(alpha()()); record(beta());
"#
    );
    let pairs = expect_unpack_raw(&bundle);
    let (_, owner) = pairs
        .iter()
        .find(|(_, code)| code.contains("function alpha()"))
        .unwrap();
    assert!(
        owner.contains("function beta()")
            && owner.contains("var __wakaru_alpha_cache$2")
            && owner.contains("typeof __wakaru_alpha_cache;")
            && !owner.contains("__wakaru_alpha_cache ="),
        "the helper must not take the later body's free reference: {owner}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
    assert_eq!(
        validate_output_modules(&expect_unpack(&bundle, "bundle.js")),
        vec![]
    );
}

/// One factory writing top-level state is still a writer group: the entry
/// declaration moves into the factory and entry reads follow the import.
#[test]
fn single_factory_state_write_moves_entry_declaration() {
    for factory in [
        "var require_lib = __commonJS((exports, module) => { ready = true; module.exports = { read: () => ready }; });
record(require_lib().read()); record(ready);",
        "var init_lib = __esm(() => { ready = true; });
init_lib(); record(ready); record(require_dummy());",
    ] {
        let bundle = format!(
            r#"
var __esm = (fn, value) => () => (fn && (value = fn(fn = 0)), value);
var __commonJS = (cb, mod) => () => (mod || cb((mod = {{ exports: {{}} }}).exports, mod), mod.exports);
var require_dummy = __commonJS((exports, module) => {{ module.exports = {{}}; }});
var ready;
{factory}
"#
        );
        let pairs = expect_unpack_raw(&bundle);
        let entry = &pairs.iter().find(|(name, _)| name == "entry.js").unwrap().1;
        assert!(
            !entry.contains("var ready") && entry.contains("ready"),
            "entry must not fork the factory-owned state: {pairs:#?}"
        );
        assert_eq!(
            pairs
                .iter()
                .filter(|(_, code)| code.contains("var ready"))
                .count(),
            1,
            "the state must be declared exactly once: {pairs:#?}"
        );
        assert_eq!(validate_output_modules(&pairs), vec![]);
        assert_eq!(
            validate_output_modules(&expect_unpack(&bundle, "bundle.js")),
            vec![]
        );
    }
}

/// A top-level initialization assignment is part of the mutable binding's
/// ownership unit. If support writers make a standalone factory own the
/// declaration, leaving the initializer in entry.js creates an assignment to
/// an immutable synthesized import.
#[test]
fn standalone_factory_owns_top_level_state_initializer() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var first = y(() => { firstValue = 1; });
var second = y(() => { secondValue = 2; });
var third = y(() => { thirdValue = 3; });
var fourth = y(() => { fourthValue = 4; });
var ready = typeof window !== "undefined";
var state;
state = ready ? getComputedStyle(document.documentElement) : undefined;
function readState() { return state; }
function writeState(value) { state = value; }
var init_config = y(() => { use(ready, readState, writeState); });
init_config();
console.log(state);
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let owner_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("export function init_config"))
        .expect("config factory should own its mutable support closure")
        .1;
    assert!(
        owner_code.contains("var state")
            && owner_code
                .contains("state = ready ? getComputedStyle(document.documentElement) : undefined")
            && owner_code.contains("function writeState")
            && !owner_code.contains("import { state"),
        "the owner must contain the declaration, initializer, and later writer:\n{owner_code}"
    );

    let entry_code = &raw_pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        !entry_code.contains("state = ready ?") && !entry_code.contains("var state"),
        "entry must not retain a writer or duplicate declaration:\n{entry_code}"
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "relocating the mutable initialization must produce valid ESM"
    );
}

/// A conditional top-level writer is part of the mutable binding's ownership
/// unit exactly like a plain initializer: when a standalone factory owns the
/// declaration, leaving `if (ready) state = ...` in entry.js creates an
/// assignment to an immutable synthesized import.
#[test]
fn standalone_factory_owns_conditional_state_writer() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var first = y(() => { firstValue = 1; });
var second = y(() => { secondValue = 2; });
var third = y(() => { thirdValue = 3; });
var fourth = y(() => { fourthValue = 4; });
var ready = typeof window !== "undefined";
var state;
if (ready) state = getComputedStyle(document.documentElement);
function readState() { return state; }
function writeState(value) { state = value; }
var init_config = y(() => { use(ready, readState, writeState); });
init_config();
console.log(state);
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let owner_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("export function init_config"))
        .expect("config factory should own its mutable support closure")
        .1;
    assert!(
        owner_code.contains("var state")
            && owner_code.contains("if (ready) state = getComputedStyle(document.documentElement)")
            && !owner_code.contains("import { state"),
        "the owner must contain the declaration and the conditional writer:\n{owner_code}"
    );

    let entry_code = &raw_pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        !entry_code.contains("state = getComputedStyle") && !entry_code.contains("var state"),
        "entry must not retain a writer or duplicate declaration:\n{entry_code}"
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "relocating the conditional writer must produce valid ESM"
    );
}

/// When a top-level writer of factory-owned state cannot be relocated (here it
/// reads `flags`, an entry-owned binding nothing exports), the ownership split
/// must be cancelled as a unit: the factory group stays in entry.js instead of
/// leaving the writer behind as an assignment to an immutable import.
#[test]
fn unrelocatable_state_writer_demotes_the_factory_group() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var first = y(() => { firstValue = 1; });
var second = y(() => { secondValue = 2; });
var third = y(() => { thirdValue = 3; });
var fourth = y(() => { fourthValue = 4; });
var flags = readFlags();
flags.checked = true;
var state;
state = flags.enabled ? getComputedStyle(document.documentElement) : undefined;
function readState() { return state; }
function writeState(value) { state = value; }
var init_config = y(() => { use(readState, writeState); });
init_config();
console.log(state, flags);
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let entry_code = &raw_pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        entry_code.contains("var state")
            && entry_code.contains("state = flags.enabled ?")
            && entry_code.contains("init_config")
            && !entry_code.contains("import { state"),
        "the demoted group must stay in entry with its writer:\n{entry_code}"
    );
    assert!(
        !raw_pairs
            .iter()
            .any(|(name, code)| name != "entry.js" && code.contains("init_config")),
        "no other module may claim the demoted factory: {:?}",
        raw_pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "cancelling the split must produce valid ESM"
    );
}

/// A `for ... in` / `for ... of` assignment head writes its existing binding
/// even though SWC represents that target as a pattern rather than an
/// `AssignExpr`. Those writers must follow state owned by a standalone factory
/// just like ordinary assignment statements.
#[test]
fn standalone_factory_owns_for_head_state_writers() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var first = y(() => { firstValue = 1; });
var second = y(() => { secondValue = 2; });
var third = y(() => { thirdValue = 3; });
var fourth = y(() => { fourthValue = 4; });
var state;
for (state of globalThis.values) consume(state);
var key;
for (key in globalThis.values) consume(key);
function readState() { return state; }
function writeState(value) { state = value; }
function readKey() { return key; }
function writeKey(value) { key = value; }
var init_config = y(() => { use(readState, writeState, readKey, writeKey); });
init_config();
console.log(state, key);
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let owner_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("export function init_config"))
        .expect("config factory should own its mutable support closure")
        .1;
    assert!(
        owner_code.contains("var state")
            && owner_code.contains("for (state of globalThis.values)")
            && owner_code.contains("var key")
            && owner_code.contains("key in globalThis.values"),
        "for-head writers must move with their declarations:\n{owner_code}"
    );

    let entry_code = &raw_pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        !entry_code.contains("state of globalThis.values")
            && !entry_code.contains("key in globalThis.values"),
        "entry must not retain a writer of relocated state:\n{entry_code}"
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "relocating for-head writers must produce valid ESM"
    );
}

/// Demotion closure must use the references of top-level writer statements
/// already scheduled for relocation. Otherwise a writer can move into group A
/// while its dependency's group B is demoted back to entry, leaving an
/// unresolved binding in A.
#[test]
fn demotion_cascades_through_relocated_writer_dependencies() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var first = y(() => { firstValue = 1; });
var second = y(() => { secondValue = 2; });
var third = y(() => { thirdValue = 3; });
var fourth = y(() => { fourthValue = 4; });
var flags = readFlags();
flags.checked = true;
var stateB;
stateB = flags.enabled ? getComputedStyle(document.documentElement) : undefined;
function readB() { return stateB; }
function writeB(value) { stateB = value; }
var init_b = y(() => { use(readB, writeB); });
var stateA;
if (globalThis.ready) stateA = stateB;
function readA() { return stateA; }
function writeA(value) { stateA = value; }
var init_a = y(() => { use(readA, writeA); });
init_a();
init_b();
console.log(stateA, stateB, flags);
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let entry_code = &raw_pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        entry_code.contains("var stateA")
            && entry_code.contains("var stateB")
            && entry_code.contains("stateA = stateB")
            && entry_code.contains("function init_a")
            && entry_code.contains("function init_b"),
        "both dependent ownership groups must demote together:\n{entry_code}"
    );
    assert!(
        !raw_pairs.iter().any(|(name, code)| {
            name != "entry.js" && (code.contains("init_a") || code.contains("init_b"))
        }),
        "no standalone module may retain either demoted group: {:?}",
        raw_pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "cascading demotion must not leave an unresolved cross-group reference"
    );
}

/// The support declarations adopted by a standalone group participate in its
/// emitted dependency surface too. Their references must therefore drive the
/// same demotion closure as factory bodies and relocated writer statements.
#[test]
fn demotion_cascades_through_owned_support_dependencies() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var first = y(() => { firstValue = 1; });
var second = y(() => { secondValue = 2; });
var third = y(() => { thirdValue = 3; });
var fourth = y(() => { fourthValue = 4; });
var flags = readFlags();
flags.checked = true;
var stateB;
stateB = flags.enabled ? getComputedStyle(document.documentElement) : undefined;
function readB() { return stateB; }
function writeB(value) { stateB = value; }
var init_b = y(() => { use(readB, writeB); });
var stateA;
function readA() { return stateA === stateB; }
function writeA(value) { stateA = value; }
var init_a = y(() => { use(readA, writeA); });
init_a();
init_b();
console.log(stateA, stateB, flags);
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let entry_code = &raw_pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        entry_code.contains("var stateA")
            && entry_code.contains("var stateB")
            && entry_code.contains("stateA === stateB")
            && entry_code.contains("function init_a")
            && entry_code.contains("function init_b"),
        "a support-declaration dependency must demote both groups:\n{entry_code}"
    );
    assert!(
        !raw_pairs.iter().any(|(name, code)| {
            name != "entry.js" && (code.contains("init_a") || code.contains("init_b"))
        }),
        "no standalone module may retain either demoted group: {:?}",
        raw_pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "support-dependency demotion must not leave an unresolved reference"
    );
}

/// A lazy factory claimed by a scope module relocates its support-declaration
/// closure — including passive state declarations that the adoption pass
/// cannot claim (they are not function-shaped). The entry copy of such a
/// declaration must be dropped, not left behind as a silently forked binding.
#[test]
fn scope_claimed_factory_state_is_not_forked_into_the_entry() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var init_state = y(() => { shared = { count: 0 }; });
var shared;
function read() { return shared; }
function write(value) { shared = value; }
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_writer = {};
__export(ns_writer, { marker: () => marker, read: () => read, write: () => write });
var marker = "writer";
init_state();
console.log(marker, shared);
export { ns_writer };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let owner_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function init_state"))
        .expect("the claiming scope module should exist")
        .1;
    assert!(
        owner_code.contains("var shared"),
        "the claiming module must own the factory state declaration:\n{owner_code}"
    );
    let raw_entry = &raw_pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        !raw_entry.contains("var shared"),
        "entry must not keep a dead duplicate of relocated factory state:\n{raw_entry}"
    );

    // The full pipeline additionally dedups the synthesized imports, so the
    // entry read resolves through one unaliased live import of the owner's
    // single mutable binding.
    let decompiled = expect_unpack(bundle, "bundle.js");
    let entry_code = &decompiled
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        entry_code.contains("shared")
            && !entry_code.contains("shared as ")
            && !entry_code.contains("let shared")
            && !entry_code.contains("var shared"),
        "entry reads must resolve through an unaliased import of the owner's state:\n{entry_code}"
    );
    assert_eq!(
        validate_output_modules(&decompiled),
        vec![],
        "relocated factory state must produce a valid module graph"
    );
}

/// Multiple pre-boundary support writers for state seeded by one lazy factory
/// must merge just like writers discovered during the initial partition.
#[test]
fn adopted_conflicting_scope_writers_merge_with_shared_init_factory() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var init_state = y(() => { sharedA = 1; sharedB = 2; });
var sharedA;
var sharedB;
function readA() { return sharedA; }
function writeA(value) { sharedA = value; }
function readB() { return sharedB; }
function writeB(value) { sharedB = value; }
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { markerA: () => markerA, readA: () => readA, writeA: () => writeA });
var markerA = "a";
var ns_b = {};
__export(ns_b, { markerB: () => markerB, readB: () => readB, writeB: () => writeB });
var markerB = "b";
init_state();
console.log(markerA, markerB, readA(), readB());
export { ns_a, ns_b };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let combined = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function writeA") && code.contains("function writeB"))
        .expect("adopted writers should merge into one module")
        .1;
    assert!(
        combined.contains("var sharedA")
            && combined.contains("var sharedB")
            && combined.contains("export function init_state")
            && !combined.contains("import { sharedA")
            && !combined.contains("import { sharedB"),
        "the combined module must own both mutable bindings and their initializer:\n{combined}"
    );
    assert_eq!(
        validate_output_modules(&raw_pairs),
        vec![],
        "merged adopted writers must not assign to imports"
    );
}

/// Merged factories adopt top-level declarations that their init bodies read.
/// When the adopted binding shares a `var` statement with an unrelated
/// declarator, only the adopted declarator belongs in the merged module.
/// Emitting the sibling without following its dependencies can leave a
/// dangling reference in the recovered module.
#[test]
fn merged_factory_filters_unowned_siblings_from_mixed_declaration() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var other_dep = { count: 0 };
var seed_a = 1, seed_b = 2, wide_w = other_dep.count;
var init_state = y(() => { shared = seed_a + seed_b; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_writer = {};
__export(ns_writer, { read: () => read, write: () => write });
var shared;
function read() { return shared; }
function write(value) { shared = value; }
init_state();
console.log(wide_w);
export { ns_writer };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let writer_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function write"))
        .expect("scope writer module should exist")
        .1;
    assert!(
        writer_code.contains("var seed_a = 1, seed_b = 2")
            && !writer_code.contains("wide_w")
            && !writer_code.contains("other_dep"),
        "merged module should emit all adopted declarators but not their sibling:\n{writer_code}"
    );

    let entry_code = &raw_pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        entry_code.contains("other_dep") && entry_code.contains("wide_w = other_dep.count"),
        "unowned sibling and its dependency should remain in entry:\n{entry_code}"
    );
}

/// Inline ESM export declarations use a different AST wrapper than ordinary
/// declarations. Merged factories should still adopt the referenced
/// declarators without pulling unrelated exported siblings into the module.
#[test]
fn merged_factory_adopts_inline_exported_mixed_declaration() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var other_dep = { count: 0 };
export var seed_a = 1, seed_b = 2, wide_w = other_dep.count;
var init_state = y(() => { shared = seed_a + seed_b; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_writer = {};
__export(ns_writer, { read: () => read, write: () => write });
var shared;
function read() { return shared; }
function write(value) { shared = value; }
init_state();
console.log(wide_w);
export { ns_writer };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    let writer_code = &raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function write"))
        .expect("scope writer module should exist")
        .1;
    assert!(
        writer_code.contains("var seed_a = 1, seed_b = 2")
            && !writer_code.contains("wide_w")
            && !writer_code.contains("other_dep"),
        "merged module should unwrap and filter the inline export declaration:\n{writer_code}"
    );

    let entry_code = &raw_pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        entry_code.contains("other_dep") && entry_code.contains("wide_w = other_dep.count"),
        "unowned exported sibling and its dependency should remain in entry:\n{entry_code}"
    );
}

/// If a lazy init factory seeds mutable state written by multiple scope
/// modules, those writer modules must merge into one synthetic module. Keeping
/// them split would force at least one scope module to assign to an imported
/// binding, which is invalid ESM.
#[test]
fn conflicting_scope_writers_merge_with_shared_init_factory() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var init_state = y(() => { sharedA = 1; sharedB = 2; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { readA: () => readA, writeA: () => writeA });
var sharedA;
function readA() { return sharedA; }
function writeA(value) { sharedA = value; }
var ns_b = {};
__export(ns_b, { readB: () => readB, writeB: () => writeB });
var sharedB;
function readB() { return sharedB; }
function writeB(value) { sharedB = value; }
init_state();
console.log(readA(), readB());
export { ns_a, ns_b };
"#;

    let raw_pairs = expect_unpack_raw(bundle);
    assert!(
        raw_pairs.iter().all(|(name, _)| name != "init_state.js"),
        "shared init factory should merge into the combined writer module: {:?}",
        raw_pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );

    let (combined_name, combined_code) = raw_pairs
        .iter()
        .find(|(_, code)| code.contains("function writeA") && code.contains("function writeB"))
        .expect("combined writer module should exist");
    assert!(
        combined_code.contains("var sharedA")
            && combined_code.contains("var sharedB")
            && combined_code.contains("export function init_state")
            && combined_code.contains("sharedA = 1")
            && combined_code.contains("sharedB = 2")
            && combined_code.contains("sharedA = value")
            && combined_code.contains("sharedB = value")
            && combined_code.contains("export var ns_a")
            && combined_code.contains("export var ns_b"),
        "combined module should own both namespaces, mutable state, and init factory:\n{combined_code}"
    );
    assert!(
        !combined_code.contains("import { sharedA") && !combined_code.contains("import { sharedB"),
        "combined writer module must not assign to imported mutable state:\n{combined_code}"
    );

    let entry_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        entry_code.contains(&format!("from \"./{combined_name}\""))
            && !entry_code.contains("from \"./init_state.js\""),
        "entry should import init/state references from the combined writer module:\n{entry_code}"
    );
}

/// Split init factories remain callable guarded functions so other modules can
/// trigger the original lazy initializer without running the body at ESM
/// evaluation time.
#[test]
fn standalone_init_factory_preserves_callable_symbol() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var init_target = y(() => { target = 1; });
var init_other = y(() => { init_target(); other = target + 1; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var mod_exports = {};
__export(mod_exports, { target: () => target, other: () => other });
var target, other;
export { mod_exports };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let target_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_target.js")
        .expect("init_target module should exist")
        .1;
    assert!(
        target_code.contains("export function init_target"),
        "init_target should remain callable/exported:\n{target_code}"
    );
    assert!(
        target_code.contains("__wakaru_init_target_initialized")
            && target_code.contains("target = 1")
            && target_code.contains("export { target"),
        "init_target should remain guarded and export written state:\n{target_code}"
    );

    let other_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_other.js")
        .expect("init_other module should exist")
        .1;
    assert!(
        other_code.contains("import { init_target, target } from \"./init_target.js\"")
            && other_code.contains("init_target()")
            && other_code.contains("other = target + 1"),
        "init_other should import and call init_target:\n{other_code}"
    );
}

#[test]
fn standalone_init_factory_preserves_lazy_body() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var init_lazy = y(() => { value = compute(); });
function compute() { return 1; }
init_lazy();
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let lazy_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_lazy.js")
        .expect("init_lazy module should exist")
        .1;
    assert!(
        lazy_code.contains("var __wakaru_init_lazy_initialized = false")
            && lazy_code.contains("export function init_lazy")
            && lazy_code.contains("value = compute()"),
        "standalone init factory should preserve a guarded lazy body:\n{lazy_code}"
    );
}

/// Update expressions (count++) that write to a scope-hoisted binding should
/// stay in a standalone lazy factory and export the state they mutate.
#[test]
fn update_expr_write_stays_in_standalone_factory() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var init_counter = y(() => { count++; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var counter_exports = {};
__export(counter_exports, { count: () => count });
var count = 0;
export { counter_exports };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let counter_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_counter.js")
        .expect("init_counter module should exist")
        .1;
    assert!(
        counter_code.contains("count++")
            && counter_code.contains("var count = 0")
            && counter_code.contains("export { count }")
            && counter_code.contains("export function init_counter"),
        "init_counter should contain the guarded count++ and exported state:\n{counter_code}"
    );
}

/// Standalone lazy factories own the top-level state they initialize.  If the
/// state stays in entry.js, the emitted factory body assigns an undeclared ESM
/// binding and Node throws before the bundle can run.
#[test]
fn standalone_factory_exports_written_state_for_later_factories() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var a, b;
var init_a = y(() => { a = 1; });
var init_b = y(() => { init_a(); b = a + 1; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
init_b();
console.log(b);
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let init_a_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_a.js")
        .expect("init_a module should exist")
        .1;
    assert!(
        init_a_code.contains("var a") && init_a_code.contains("export { a"),
        "init_a should export its written state:\n{init_a_code}"
    );

    let init_b_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_b.js")
        .expect("init_b module should exist")
        .1;
    assert!(
        init_b_code.contains("import { a, init_a }") && init_b_code.contains("./init_a.js"),
        "init_b should import init_a and state a from init_a:\n{init_b_code}"
    );
    assert!(
        init_b_code.contains("var b") && init_b_code.contains("export { b"),
        "init_b should export its written state:\n{init_b_code}"
    );
}

#[test]
fn standalone_init_factory_decompiles_storage_before_callable_wrapper() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var a;
var init_a = y(() => { a = 1; });
var init_b = y(() => { init_a(); });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
init_b();
console.log(a);
"#;
    let pairs = expect_unpack(bundle, "bundle.js");

    let init_a_code = &pairs
        .iter()
        .find(|(n, _)| n == "init_a.js")
        .expect("init_a module should exist")
        .1;
    let storage_pos = init_a_code
        .find("let a;")
        .or_else(|| init_a_code.find("var a;"))
        .expect("init_a should declare its written state");
    let wrapper_pos = init_a_code
        .find("export function init_a")
        .expect("init_a should export its callable wrapper");
    assert!(
        storage_pos < wrapper_pos,
        "written state must be declared before the callable init wrapper:\n{init_a_code}"
    );
}

#[test]
fn scope_module_imports_factory_owned_binding_from_mixed_declaration() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
function memoize(fn) { return function() { return fn.apply(this, arguments); }; }
var label = "ok", memo;
var init_memo = y(() => { memo = memoize; });
var init_user = y(() => { init_memo(); cached = useMemo; });
var cached;
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns = {};
__export(ns, { useMemo: () => useMemo });
function useMemo(fn) { return memo(fn); }
var ns_b = {};
__export(ns_b, { other: () => other });
function other() { return label; }
init_user();
console.log(cached(() => label)());
export { ns, ns_b };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "ns.js")
        .expect("scope module should exist")
        .1;
    assert!(
        ns_code.contains("import { memo } from \"./init_memo.js\""),
        "scope module should import factory-owned memo binding:\n{ns_code}"
    );
    assert!(
        !ns_code.contains("memo;") && !ns_code.contains("memo,"),
        "scope module must not redeclare factory-owned memo from mixed var decl:\n{ns_code}"
    );
}

#[test]
fn scope_module_imports_callable_commonjs_factory_by_atom() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var m = (q, K) => () => (K || q((K = { exports: {} }).exports, K), K.exports);
var runtime = m((exports, module) => { module.exports = function() { return 1; }; });
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns = {};
__export(ns, { read: () => read });
function read() { return runtime()(); }
var ns_b = {};
__export(ns_b, { other: () => other });
function other() { return 2; }
console.log(ns.read());
export { ns, ns_b };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "ns.js")
        .expect("scope module should exist")
        .1;
    assert!(
        ns_code.contains("import { runtime } from \"./runtime.js\""),
        "scope module should import callable CommonJS factory wrapper:\n{ns_code}"
    );
}

#[test]
fn scope_module_imports_factory_owned_support_binding() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
function dispose(value) { return value; }
var reader;
var init_reader = y(() => {
    reader = function(value) { return dispose(value); };
});
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns = {};
__export(ns, { read: () => read });
function read(value) {
    init_reader();
    return dispose(reader(value));
}
var ns_b = {};
__export(ns_b, { other: () => other });
function other() { return 2; }
console.log(ns.read(1));
export { ns, ns_b };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "ns.js")
        .expect("scope module should exist")
        .1;
    assert!(
        ns_code.contains("import { dispose, init_reader, reader } from \"./init_reader.js\""),
        "scope module should import support binding owned by init factory:\n{ns_code}"
    );
}

#[test]
fn scope_module_owns_local_support_function_refs() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
function cache(fn) { return fn; }
function readSlot(def) { return def.slot; }
var ns_b = {};
__export(ns_b, { b: () => b, value: () => value });
var value, b;
value = cache(() => 1);
b = readSlot({ get slot() { return value(); } });
export { ns_b };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_b_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "ns_b.js")
        .expect("scope module should exist")
        .1;
    assert!(
        ns_b_code.contains("function cache") && ns_b_code.contains("function readSlot"),
        "scope module should own local support functions it calls:\n{ns_b_code}"
    );
    let entry_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        !entry_code.contains("function cache") && !entry_code.contains("function readSlot"),
        "owned support functions should not remain in entry.js:\n{entry_code}"
    );
}

#[test]
fn scope_module_owns_sibling_helper_from_mixed_lazy_declaration() {
    let bundle = r#"
var wrap = (value) => ({ default: value }), y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var wrapped_exports = {};
__export(wrapped_exports, { wrapped: () => wrapped });
var wrapped = wrap("value");
export { wrapped_exports };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let wrapped_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "wrapped_exports.js")
        .expect("scope module should exist")
        .1;
    assert!(
        wrapped_code.contains("wrap =")
            && wrapped_code.contains("wrapped = wrap")
            && !wrapped_code.contains("y ="),
        "scope module should keep the sibling helper without re-emitting the lazy helper:\n{wrapped_code}"
    );
}

#[test]
fn unowned_mixed_helper_siblings_do_not_leak_to_entry() {
    let bundle = r#"
var wrap = (value) => ({ default: value }), unused = (value) => value, y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var wrapped_exports = {};
__export(wrapped_exports, { wrapped: () => wrapped });
var wrapped = wrap("value");
console.log(wrapped);
export { wrapped_exports };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let wrapped_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "wrapped_exports.js")
        .expect("scope module should exist")
        .1;
    assert!(
        wrapped_code.contains("wrap =") && wrapped_code.contains("wrapped = wrap"),
        "owned mixed-declaration sibling should still move with the scope module:\n{wrapped_code}"
    );

    let entry_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        !entry_code.contains("unused ="),
        "unowned helper siblings from mixed helper declarations should not leak into entry.js:\n{entry_code}"
    );
}

#[test]
fn exported_noop_support_binding_stays_with_scope_module() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var noop = () => {};
var ns_a = {};
__export(ns_a, { run: () => run, noop: () => noop });
function run() { return "a"; }
var ns_b = {};
__export(ns_b, { value: () => value });
noop();
var value = run();
export { ns_a, ns_b };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_a_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "ns_a.js")
        .expect("ns_a module should exist")
        .1;
    assert!(
        ns_a_code.contains("function noop") || ns_a_code.contains("noop ="),
        "exported no-op support binding should be available in ns_a.js:\n{ns_a_code}"
    );

    let ns_b_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "ns_b.js")
        .expect("ns_b module should exist")
        .1;
    assert!(
        !ns_b_code.contains("noop();") || ns_b_code.contains("import { noop"),
        "a module that still calls noop should import it instead of referencing an invisible entry binding:\n{ns_b_code}"
    );
}

#[test]
fn scope_module_imports_top_level_computed_property_refs() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var keys = {};
__export(keys, { keyFor: () => keyFor });
function keyFor(name) { return "prefix:" + name; }
var prices = {};
__export(prices, { table: () => table });
var table = { [keyFor("sonnet")]: 1 };
export { keys, prices };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let prices_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "prices.js")
        .expect("prices module should exist")
        .1;
    assert!(
        prices_code.contains("import { keyFor } from \"./keys.js\"")
            && prices_code.contains("[keyFor(\"sonnet\")]"),
        "top-level computed property references should import their owner:\n{prices_code}"
    );
}

#[test]
fn scope_module_imports_one_param_commonjs_factory() {
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var __commonJS = (cb, mod) => function __require() {
    return mod || (0, cb[Object.keys(cb)[0]])((mod = { exports: {} }).exports), mod.exports;
};
var require_value = __commonJS({
    "value.js"(exports) { exports.value = "ok"; }
});
var ns_a = {};
__export(ns_a, { value: () => value });
var value = require_value().value;
export { ns_a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let ns_a_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "ns_a.js")
        .expect("scope module should exist")
        .1;
    assert!(
        ns_a_code.contains("import { require_value } from \"./value.js\""),
        "scope module should import one-param CommonJS factory wrapper:\n{ns_a_code}"
    );

    let value_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "value.js")
        .expect("CommonJS module should exist")
        .1;
    assert!(
        value_code.contains("export function require_value()")
            && value_code.contains("var exports = {}")
            && value_code.contains("return exports"),
        "one-param CommonJS factory should remain callable:\n{value_code}"
    );
}

#[test]
fn standalone_factory_exports_destructuring_assignment_writes() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var source = { value: 1 };
var value;
var init_value = y(() => { ({ value } = source); });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
init_value();
console.log(value);
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let init_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_value.js")
        .expect("init_value module should exist")
        .1;
    assert!(
        init_code.contains("export var value") || init_code.contains("value }"),
        "init_value should export destructuring assignment writes:\n{init_code}"
    );
}

/// Copied support declarations can have their own top-level dependencies. The
/// ownership pass must close over those references so copied functions don't
/// read undeclared constants at runtime.
#[test]
fn standalone_factory_closes_over_support_declaration_refs() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var FLAG = "ok";
function helper() { return FLAG; }
var value;
var init_value = y(() => { value = helper; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
init_value();
console.log(value());
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let init_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_value.js")
        .expect("init_value module should exist")
        .1;
    assert!(
        init_code.contains("function helper") && init_code.contains("FLAG = \"ok\""),
        "init_value should include helper and its referenced constant:\n{init_code}"
    );
}

#[test]
fn standalone_factory_adopts_inline_exported_support_declarations() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var other_dep = { count: 0 };
export var seed = 1, unrelated = other_dep.count;
export function helper() { return seed; }
export class Box { value() { return helper(); } }
var result;
var init_result = y(() => { result = new Box().value(); });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
init_result();
console.log(result, unrelated);
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let init_code = &raw_pairs
        .iter()
        .find(|(name, _)| name == "init_result.js")
        .expect("init_result module should exist")
        .1;
    assert!(
        init_code.contains("var seed = 1")
            && init_code.contains("function helper")
            && init_code.contains("class Box")
            && !init_code.contains("unrelated")
            && !init_code.contains("other_dep"),
        "standalone factory should adopt the inline exported dependency closure:\n{init_code}"
    );
    assert!(
        !init_code.contains("export var seed"),
        "adopted declaration should use the factory module's generated export list:\n{init_code}"
    );

    let entry_code = &raw_pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry module should exist")
        .1;
    assert!(
        entry_code.contains("unrelated = other_dep.count"),
        "original exported declaration should remain available to entry:\n{entry_code}"
    );
}

#[test]
fn standalone_factory_keeps_support_declaration_siblings() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var cache_a, cache_b, helper = (value) => {
    var cache = value ? cache_a ??= new WeakMap : cache_b ??= new WeakMap;
    return cache.get(value);
};
var value;
var init_value = y(() => { value = helper({}); });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
init_value();
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let init_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_value.js")
        .expect("init_value module should exist")
        .1;
    assert!(
        init_code.contains("cache_a") && init_code.contains("cache_b"),
        "init_value should keep sibling cache declarators closed over by helper:\n{init_code}"
    );
}

#[test]
fn standalone_factory_keeps_owned_destructuring_declarations() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var { defineProperty: defProp, getOwnPropertyNames: names } = Object;
function helper(target) { return names(target).map((name) => defProp({}, name, { value: true })); }
var value;
var init_value = y(() => { value = helper; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
init_value();
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let init_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_value.js")
        .expect("init_value module should exist")
        .1;
    assert!(
        init_code.contains("defineProperty") && init_code.contains("getOwnPropertyNames"),
        "init_value should keep the destructuring declaration used by helper:\n{init_code}"
    );
    assert!(
        !init_code.contains("Export '"),
        "output should not contain a dangling export diagnostic:\n{init_code}"
    );
}

#[test]
fn arrow_returning_function_without_factories_is_not_helper() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
function encode(q) { return q; }
var cache, template = (q = encode) => function(strings, ...values) { return strings[0]; }, tag;
var init_tag = y(() => { cache = Object.create(null); tag = template(encode); });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y(() => { v5 = 5; });
init_tag();
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    let init_code = &raw_pairs
        .iter()
        .find(|(n, _)| n == "init_tag.js")
        .expect("init_tag module should exist")
        .1;
    assert!(
        init_code.contains("template") && init_code.contains("strings"),
        "template helper should stay with the init module instead of being filtered as a lazy helper:\n{init_code}"
    );
}

/// Factory files in subdirectories should get correct relative import paths.
#[test]
fn factory_in_subdirectory_gets_correct_import_path() {
    let bundle = r#"
var y = (q,K) => () => (q && (K = q(q = 0)), K);
var f1 = y(() => { v1 = 1; });
var f2 = y(() => { v2 = 2; });
var f3 = y(() => { v3 = 3; });
var f4 = y(() => { v4 = 4; });
var f5 = y({"src/consumer.js"(exports, module) { var x = helperFn(1); }});
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { greet: () => greet });
function greet() { return "hello"; }
function helperFn(x) { return x + 1; }
export { ns_a };
"#;
    let raw_pairs = expect_unpack_raw(bundle);

    // The factory at src/consumer.js should import with ../ns_a.js, not ./ns_a.js.
    let consumer_code = &raw_pairs
        .iter()
        .find(|(n, _)| n.contains("consumer"))
        .unwrap()
        .1;
    assert!(
        consumer_code.contains("../"),
        "src/consumer.js should use ../ to reach the root-level scope module:\n{consumer_code}"
    );
    assert!(
        !consumer_code.contains("./../"),
        "should not have double-prefixed ./../ path:\n{consumer_code}"
    );
    assert!(
        consumer_code.contains("helperFn"),
        "src/consumer.js should import helperFn:\n{consumer_code}"
    );
}

#[test]
fn plain_code_not_detected_as_esbuild() {
    // No esbuild markers (no lazy-helper arrows, no __export helper).
    // The detector should reject this via the cheap pre-check without
    // cloning or resolving the AST.
    let code = r#"
function greet(name) { return "Hello, " + name + "!"; }
var result = greet("world");
console.log(result);
"#;
    let pairs = expect_unpack(code, "app.js");
    assert_eq!(
        pairs.len(),
        1,
        "plain code should not be detected as esbuild: {:?}",
        pairs.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn webpack_style_bundle_not_detected_as_esbuild() {
    // A webpack-shaped IIFE with __webpack_require__ — no esbuild markers.
    // The esbuild detector's pre-check should reject this immediately.
    let code = r#"
(function(modules) {
    function __webpack_require__(moduleId) {
        var module = { exports: {} };
        modules[moduleId].call(module.exports, module, module.exports, __webpack_require__);
        return module.exports;
    }
    __webpack_require__(0);
})([
    function(module, exports, __webpack_require__) {
        var dep = __webpack_require__(1);
        console.log(dep.value);
    },
    function(module, exports) {
        exports.value = 42;
    }
]);
"#;
    let pairs = expect_unpack(code, "bundle.js");
    // Should be detected as webpack4, not esbuild.
    assert!(
        pairs.len() >= 2,
        "webpack4 bundle should be split by webpack4 detector, not esbuild"
    );
}

#[test]
fn esbuild_unpacks_iife_wrapped_browser_bundle() {
    // esbuild --format=iife (the browser default) wraps the entire bundle in a
    // zero-arg arrow IIFE: (() => { ...helpers + factories + entry... })();
    let inner = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let bundle = format!("(() => {{\n{inner}\n}})();\n");
    let pairs = expect_unpack(&bundle, "bundle.js");

    assert!(
        pairs.len() >= 6,
        "expected ≥6 modules (5 factories + entry), got {}: {:?}",
        pairs.len(),
        pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    assert!(
        pairs.iter().any(|(n, _)| n == "entry.js"),
        "missing entry.js"
    );
    assert!(
        pairs.iter().any(|(n, _)| n == "mod_a.js"),
        "missing mod_a.js"
    );
}

#[test]
fn esbuild_unpacks_named_global_iife_bundle() {
    // esbuild --format=iife --global-name=app (and rollup's iife output with a
    // name) assign the IIFE result: var app = (function () { ...; return X; })();
    let inner = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let bundle = format!("var app = (function () {{\n{inner}\nreturn mod_a;\n}})();\n");
    let pairs = expect_unpack(&bundle, "bundle.js");

    assert!(
        pairs.len() >= 6,
        "expected ≥6 modules (5 factories + entry), got {}: {:?}",
        pairs.len(),
        pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    assert!(
        pairs.iter().any(|(n, _)| n == "entry.js"),
        "missing entry.js"
    );
}

#[test]
fn esbuild_named_global_iife_preserves_returned_entry_call() {
    // esbuild 0.28.2 --bundle --format=iife --global-name=App places the
    // CommonJS entry startup in the wrapper's terminal return expression.
    let bundle = r#"
var App = (() => {
  var __commonJS = (cb, mod) => function __require() {
    return mod || (0, cb[Object.getOwnPropertyNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
  };
  var require_entry = __commonJS({
    "entry.js"(exports, module) {
      globalThis.trace = ["loaded"];
      module.exports = 42;
    }
  });
  return require_entry();
})();
"#;
    let pairs = expect_unpack_raw(bundle);

    assert!(
        pairs.len() >= 2,
        "expected entry factory plus startup: {pairs:#?}"
    );
    assert!(
        pairs
            .iter()
            .any(|(_, code)| code.contains("require_entry();")),
        "the terminal return expression must remain evaluated: {pairs:#?}"
    );
}

#[test]
fn esbuild_plain_iife_preserves_terminal_return_side_effect() {
    let inner = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let bundle = format!("(() => {{\n{inner}\nreturn globalThis.after = 9;\n}})();\n");
    let pairs = expect_unpack_raw(&bundle);

    assert!(
        pairs
            .iter()
            .any(|(_, code)| code.contains("globalThis.after = 9")),
        "unwrapping must retain terminal return-expression effects: {pairs:#?}"
    );
}

#[test]
fn esbuild_unpacks_bang_iife_bundle() {
    // Some minifiers emit !function(){ ... }() instead of a parenthesized IIFE.
    let inner = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let bundle = format!("!function () {{\n{inner}\n}}();\n");
    let pairs = expect_unpack(&bundle, "bundle.js");

    assert!(
        pairs.len() >= 6,
        "expected ≥6 modules (5 factories + entry), got {}: {:?}",
        pairs.len(),
        pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
}

#[test]
fn esbuild_iife_with_sibling_statements_fails_closed() {
    let inner = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let bundle = format!(
        "console.log('before-wrapper');\n(() => {{\n{inner}\n}})();\nconsole.log('after-wrapper');\n"
    );
    let pairs = expect_unpack_raw(&bundle);

    assert_eq!(
        pairs.len(),
        1,
        "an IIFE with top-level siblings is not a whole-file wrapper: {:?}",
        pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    assert!(pairs[0].1.contains("before-wrapper"));
    assert!(pairs[0].1.contains("after-wrapper"));
}

#[test]
fn esbuild_iife_with_nested_return_fails_closed() {
    let inner = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let bundle = format!("(() => {{\nif (globalThis.skipBundle) return;\n{inner}\n}})();\n");
    let pairs = expect_unpack_raw(&bundle);

    assert_eq!(
        pairs.len(),
        1,
        "a wrapper with a function-level return must remain intact: {:?}",
        pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    assert!(pairs[0].1.contains("return"));
}

#[test]
fn esbuild_generator_iife_fails_closed() {
    let inner = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let bundle = format!("(function* () {{\n{inner}\n}})();\n");
    let pairs = expect_unpack_raw(&bundle);

    assert_eq!(
        pairs.len(),
        1,
        "calling a generator does not execute its bundle-looking body: {:?}",
        pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    assert!(pairs[0].1.contains("function*"));
}

#[test]
fn esbuild_async_iife_fails_closed() {
    let inner = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let bundle = format!("(async function () {{\nawait 0;\n{inner}\n}})();\n");
    let pairs = expect_unpack_raw(&bundle);

    assert_eq!(
        pairs.len(),
        1,
        "an async IIFE does not share the enclosing module's execution boundary: {:?}",
        pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    assert!(pairs[0].1.contains("async function"));
    assert!(pairs[0].1.contains("await 0"));
}

#[test]
fn esbuild_iife_with_parameter_fails_closed() {
    let inner = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let bundle =
        format!("(function (unused = console.log('parameter-default')) {{\n{inner}\n}})();\n");
    let pairs = expect_unpack_raw(&bundle);

    assert_eq!(
        pairs.len(),
        1,
        "unwrapping a parameterized IIFE could discard parameter initialization: {:?}",
        pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    assert!(pairs[0].1.contains("parameter-default"));
}

#[test]
fn esbuild_named_function_iife_self_binding_fails_closed() {
    let inner = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let bundle = format!(
        "(function ownWrapper() {{\n{inner}\nglobalThis.kind = typeof ownWrapper;\n}})();\n"
    );
    let pairs = expect_unpack_raw(&bundle);

    assert_eq!(
        pairs.len(),
        1,
        "a named function expression must keep its self-binding: {pairs:#?}"
    );
    assert!(pairs[0].1.contains("function ownWrapper"));
}

#[test]
fn esbuild_function_iife_arguments_binding_fails_closed() {
    let inner = make_bundle(
        "(q,K)=>()=>(K||q((K={exports:{}}).exports,K),K.exports)",
        "m",
    );
    let bundle =
        format!("(function () {{\n{inner}\nglobalThis.count = arguments.length;\n}})();\n");
    let pairs = expect_unpack_raw(&bundle);

    assert_eq!(
        pairs.len(),
        1,
        "a regular-function IIFE must keep its arguments binding: {pairs:#?}"
    );
    assert!(pairs[0].1.contains("arguments.length"));
}

/// `ns_main` also imports the lazy module statically, so esbuild runs
/// `init_lazy()` eagerly there (the shape of producer esbuild@0.28.0
/// `--bundle` for a module imported both ways). That keeps `ns_lazy` a
/// restored namespace object: a module reached only through the lowered
/// `import()` would be emitted as its own module instead.
const ENTRY_OWNED_BINDINGS_BUNDLE: &str = r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};
var __esm = (fn, res) => () => (fn && (res = fn(fn = 0)), res);
var ns_lazy = {};
__export(ns_lazy, { value: () => value });
var value;
var init_lazy = __esm(() => {
  value = 42;
});
var ns_a = {};
__export(ns_a, { greet: () => greet, load: () => load });
function greet() {
  entryHelper();
  return "hi";
}
function load() {
  return Promise.resolve().then(() => (init_lazy(), ns_lazy));
}
var ns_main = {};
__export(ns_main, { main: () => main, entryHelper: () => entryHelper });
init_lazy();
import { readFileSync } from "fs";
function entryHelper() {
  console.log("helper");
}
async function main() {
  greet();
  console.log((await load()).value);
}
main();
"#;

#[test]
fn scope_module_imports_entry_owned_declaration_and_restored_namespace() {
    // Bun keeps external `import` declarations at their module position, so
    // the last namespace header is followed by an import and its body stays
    // in the entry remainder. `greet` (in ns_a) calls that entry-owned
    // `entryHelper`, and `load` returns the restored lazy namespace object
    // `ns_lazy` through the `import()` lowering. Both need an edge from the
    // scope module to the entry.
    let raw_pairs = expect_unpack_raw(ENTRY_OWNED_BINDINGS_BUNDLE);
    let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        ns_a.contains("import { entryHelper, ns_lazy } from \"./entry.js\";"),
        "ns_a.js should import the entry-owned bindings: {ns_a}"
    );
    let entry = &raw_pairs.iter().find(|(n, _)| n == "entry.js").unwrap().1;
    assert!(
        entry.contains("export { entryHelper, ns_lazy };"),
        "entry.js should export the bindings scope modules import: {entry}"
    );
    assert!(
        entry.contains("function entryHelper()"),
        "entry.js should still own the declaration: {entry}"
    );
    assert_eq!(validate_output_modules(&raw_pairs), vec![]);

    let normal_pairs = expect_unpack(ENTRY_OWNED_BINDINGS_BUNDLE, "bundle.js");
    assert_eq!(validate_output_modules(&normal_pairs), vec![]);
}

#[test]
fn scope_module_imports_restored_lazy_namespace_without_entry_remainder() {
    // Same bundle without the inline import: the last namespace becomes a
    // regular scope module, so only the lazy namespace object stays in the
    // entry. With startup left to the importer, the consumer can safely
    // import it from there: no scope module invokes the exported functions.
    let bundle = ENTRY_OWNED_BINDINGS_BUNDLE
        .replace("import { readFileSync } from \"fs\";\n", "")
        .replace("\nmain();\n", "\n");
    let raw_pairs = expect_unpack_raw(&bundle);
    let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        ns_a.contains("import { ns_lazy } from \"./entry.js\";"),
        "ns_a.js should import the restored namespace: {ns_a}"
    );
    assert!(
        ns_a.contains("import { entryHelper } from \"./ns_main.js\";"),
        "entryHelper lives in the ns_main scope module here: {ns_a}"
    );
    let entry = &raw_pairs.iter().find(|(n, _)| n == "entry.js").unwrap().1;
    assert!(
        entry.contains("export { ns_lazy };"),
        "entry.js should export the restored namespace: {entry}"
    );
    assert_eq!(validate_output_modules(&raw_pairs), vec![]);
    assert_eq!(
        validate_output_modules(&expect_unpack(&bundle, "bundle.js")),
        vec![]
    );
}

#[test]
fn state_in_front_of_the_modules_becomes_the_first_module() {
    // `value` reads `shared` while its module evaluates. The entry evaluates
    // last, so an import from it would read `shared` in its TDZ. The code in
    // front of the first namespace is a module that runs first instead.
    let bundle = r#"
import { join } from "path";
var __defProp = Object.defineProperty;
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};
const shared = join("a", "b");
globalThis.started = true;
var ns_a = {};
__export(ns_a, { value: () => value });
const value = shared;
var ns_main = {};
__export(ns_main, { run: () => run });
import { readFileSync } from "fs";
function run() { console.log(value); }
run();
"#;
    for pairs in [
        expect_unpack_raw(bundle),
        expect_unpack(bundle, "bundle.js"),
    ] {
        assert_eq!(module_names(&pairs), ["shared.js", "ns_a.js", "entry.js"]);
        let front = module_code(&pairs, "shared.js");
        assert!(
            front.contains("from \"path\"")
                && front.contains("export const shared")
                && front.contains("globalThis.started = true"),
            "{front}"
        );
        let ns_a = module_code(&pairs, "ns_a.js");
        assert!(
            ns_a.contains("import { shared } from \"./shared.js\""),
            "{ns_a}"
        );
        let entry = entry_code(&pairs);
        let position = |name: &str| entry.find(name).unwrap_or_else(|| panic!("{entry}"));
        assert!(!entry.contains("started"), "{entry}");
        assert!(position("./shared.js") < position("./ns_a.js"), "{entry}");
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

/// The bundle of a test about code in front of the first namespace.
fn front_code_bundle(front: &str, behind: &str) -> String {
    format!(
        r#"{SCOPE_HELPERS}
{front}
var ns_a = {{}};
__export(ns_a, {{ value: () => value }});
const value = shared;
var ns_b = {{}};
__export(ns_b, {{ label: () => label }});
const label = "b";
var ns_main = {{}};
__export(ns_main, {{ run: () => run }});
import {{ readFileSync }} from "fs";
function run() {{ console.log(value, label); }}
{behind}
run();
"#
    )
}

#[test]
fn module_stays_in_the_entry_when_the_front_code_cannot_run_first() {
    for (front, behind) in [
        // The front code uses something declared behind it.
        ("const shared = later();", "function later() { return 1; }"),
        ("const shared = new Set([() => label]);", ""),
        // Code behind it writes its state, and an import is read-only.
        ("var shared = 1;", "shared = 2;"),
        // The entry's own export.
        ("const shared = 1; export { shared };", ""),
    ] {
        let bundle = front_code_bundle(front, behind);
        for pairs in [
            expect_unpack_raw(&bundle),
            expect_unpack(&bundle, "bundle.js"),
        ] {
            assert_eq!(module_names(&pairs), ["ns_b.js", "entry.js"], "{front}");
            assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
        }
    }
}

#[test]
fn entry_function_that_reads_front_code_is_callable_by_a_module() {
    let bundle = front_code_bundle("const state = 1;", "function shared() { return state; }")
        .replace("const value = shared;", "const value = shared();");
    let pairs = expect_unpack_raw(&bundle);
    assert_eq!(
        module_names(&pairs),
        ["shared.js", "ns_a.js", "ns_b.js", "entry.js"]
    );
    let ns_a = module_code(&pairs, "ns_a.js");
    assert!(
        ns_a.contains("import { shared } from \"./entry.js\""),
        "{ns_a}"
    );
    let entry = entry_code(&pairs);
    assert!(
        entry.contains("import { state } from \"./shared.js\""),
        "{entry}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn entry_function_that_writes_module_state_moves_when_it_reads_front_code() {
    let bundle = front_code_bundle(
        "const shared = 1;",
        "function warnOnce() { if (warned) return; warned = true; console.warn(shared); }\nwarnOnce();",
    )
    .replace("const label = \"b\";", "const label = \"b\"; var warned = false;");
    let pairs = expect_unpack_raw(&bundle);
    let ns_b = module_code(&pairs, "ns_b.js");
    assert!(
        ns_b.contains("function warnOnce") && ns_b.contains("from \"./shared.js\""),
        "{ns_b}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn front_module_that_declares_the_export_helper_does_not_export_it() {
    let bundle = front_code_bundle("", "").replace(
        "var __export = (target, all) => {",
        "var shared = new Map(), __export = (target, all) => {",
    );
    let pairs = expect_unpack_raw(&bundle);
    assert_eq!(
        module_names(&pairs),
        ["shared.js", "ns_a.js", "ns_b.js", "entry.js"]
    );
    let front = module_code(&pairs, "shared.js");
    assert!(front.contains("__export = "), "{front}");
    let entry = entry_code(&pairs);
    assert!(!entry.contains("__export"), "{entry}");
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn front_module_name_does_not_replace_a_namespace_module() {
    let bundle = front_code_bundle("const shared$1 = 1;", "")
        .replace("ns_b", "shared")
        .replace("const value = shared;", "const value = shared$1;");
    let pairs = expect_unpack_raw(&bundle);
    assert_eq!(pairs.len(), 4, "{:?}", module_names(&pairs));
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn curried_function_is_not_a_lazy_module_helper() {
    // A lazy module's initializer is called with no argument.
    let bundle = format!(
        r#"{SCOPE_HELPERS}
var __commonJS = (cb, mod) => () => (mod || cb((mod = {{ exports: {{}} }}).exports, mod), mod.exports);
var require_dep = __commonJS((exports) => {{ exports.answer = 42; }});
var stamp = (now) => (event) => {{ event.time = now().toISOString(); }};
var addTime = stamp(() => new Date());
var ns_a = {{}};
__export(ns_a, {{ value: () => value }});
const value = 1;
const event = {{ answer: require_dep().answer, value }};
addTime(event);
export {{ event }};
"#
    );
    let pairs = expect_unpack_raw(&bundle);
    assert!(
        pairs.iter().all(|(name, _)| name != "addTime.js"),
        "{pairs:#?}"
    );
    assert!(
        pairs
            .iter()
            .any(|(_, code)| code.contains("addTime = stamp(()=>new Date())")
                && code.contains("var stamp = (now)=>(event)=>")),
        "{pairs:#?}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn eager_call_of_entry_owned_function_keeps_the_entry_import() {
    // Hoisted function declarations are callable before the entry body runs,
    // so an eager call is safe through the cycle.
    let bundle = r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { value: () => value });
const value = compute();
var ns_main = {};
__export(ns_main, { run: () => run });
import { readFileSync } from "fs";
function compute() { return 42; }
function run() { console.log(value); }
run();
"#;
    let raw_pairs = expect_unpack_raw(bundle);
    let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        ns_a.contains("import { compute } from \"./entry.js\";"),
        "hoisted entry function should be imported: {ns_a}"
    );
    assert_eq!(validate_output_modules(&raw_pairs), vec![]);
}

#[test]
fn module_that_writes_entry_owned_state_stays_in_the_entry() {
    let bundle = r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};
var counter = 0;
var ns_a = {};
__export(ns_a, { bump: () => bump });
function bump() { counter += 1; return counter; }
var ns_main = {};
__export(ns_main, { run: () => run });
import { readFileSync } from "fs";
function run() { console.log(bump()); }
run();
"#;
    let raw_pairs = expect_unpack_raw(bundle);
    assert_eq!(
        module_names(&raw_pairs),
        ["entry.js"],
        "a written binding cannot be imported"
    );
    assert_eq!(validate_output_modules(&raw_pairs), vec![]);
}

/// Bundle where `shared` (entry state) and `compute` (entry function reading
/// it) stay in the entry and ns_a reads through `READ`.
fn entry_state_bundle(read: &str) -> String {
    format!(
        r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => {{
  for (var name in all)
    __defProp(target, name, {{ get: all[name], enumerable: true }});
}};
const shared = 42;
var ns_a = {{}};
__export(ns_a, {{ value: () => value }});
const value = {read};
var ns_main = {{}};
__export(ns_main, {{ run: () => run }});
import {{ readFileSync }} from "fs";
function compute() {{ return shared; }}
function pure() {{ return 42; }}
function run() {{ console.log(value); }}
run();
"#
    )
}

fn ns_a_entry_imports(read: &str) -> Vec<String> {
    let raw_pairs = expect_unpack_raw(&entry_state_bundle(read));
    let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    ns_a.lines()
        .filter(|line| line.contains("./entry.js"))
        .map(str::to_string)
        .collect()
}

#[test]
fn immediately_invoked_bodies_count_as_eager_entry_reads() {
    for read in [
        "(() => shared)()",
        "(function () { return shared; })()",
        "(function () { return shared; }).call(null)",
        "new (function () { this.v = shared; })().v",
    ] {
        assert_eq!(ns_a_entry_imports(read), Vec::<String>::new(), "{read}");
    }
}

#[test]
fn computed_keys_count_as_eager_entry_reads() {
    for read in [
        "class { [shared]() {} }",
        "({ get [shared]() { return 1; } })",
        "({ [shared]() {} })",
        "class { [shared] = 1; }",
    ] {
        assert_eq!(ns_a_entry_imports(read), Vec::<String>::new(), "{read}");
    }
    // The member bodies themselves are still deferred.
    assert_eq!(
        ns_a_entry_imports("class { m() { return shared; } }"),
        vec!["import { shared } from \"./entry.js\";".to_string()]
    );
}

#[test]
fn eagerly_called_entry_function_needs_self_contained_references() {
    // `compute` reads `shared`, which the front module initializes first;
    // `pure` references nothing outside itself.
    assert_eq!(
        ns_a_entry_imports("compute()"),
        vec!["import { compute } from \"./entry.js\";".to_string()]
    );
    assert_eq!(
        ns_a_entry_imports("pure()"),
        vec!["import { pure } from \"./entry.js\";".to_string()]
    );
    // Deferred calls to either are fine.
    assert_eq!(
        ns_a_entry_imports("() => compute() + pure()"),
        vec!["import { compute, pure } from \"./entry.js\";".to_string()]
    );
}

#[test]
fn deferred_reference_needs_a_guard_that_nothing_evaluates_early() {
    // A local function called while the module evaluates runs its body
    // early; a getter read on the spot does too. Neither read of `shared` is
    // provably deferred, so no entry edge is added.
    let bundle = entry_state_bundle("read()").replace(
        "const value = read();",
        "function read() { return shared; }\nconst value = read();",
    );
    let raw_pairs = expect_unpack_raw(&bundle);
    let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(!ns_a.contains("entry.js"), "{ns_a}");
    assert_eq!(
        ns_a_entry_imports("({ get v() { return shared; } }).v"),
        Vec::<String>::new()
    );
    // An unguarded deferred reference (object-literal method at top level)
    // has unknown timing and is treated the same way.
    assert_eq!(
        ns_a_entry_imports("{ m() { return shared; } }"),
        Vec::<String>::new()
    );
    // The same body behind a top-level function nobody evaluates early is
    // provably deferred.
    let bundle = entry_state_bundle("null").replace(
        "const value = null;",
        "function read() { return shared; }\nconst value = read;",
    );
    let raw_pairs = expect_unpack_raw(&bundle);
    let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        !ns_a.contains("entry.js"),
        "aliasing the guard eagerly (`const value = read`) is an eager reference: {ns_a}"
    );
    let bundle = entry_state_bundle("null").replace(
        "const value = null;",
        "export function read() { return shared; }\nconst value = 1;",
    );
    let raw_pairs = expect_unpack_raw(&bundle);
    let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        ns_a.contains("import { shared } from \"./entry.js\";"),
        "{ns_a}"
    );
}

#[test]
fn guard_evaluated_early_by_another_scope_module_blocks_the_edge() {
    // ns_a's `read` is deferred inside ns_a, but ns_b calls it while ns_b
    // evaluates, before the entry initializes `shared`.
    let bundle = r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};
const shared = 42;
var ns_a = {};
__export(ns_a, { read: () => read });
function read() { return shared; }
var ns_b = {};
__export(ns_b, { early: () => early });
const early = read();
var ns_main = {};
__export(ns_main, { run: () => run });
import { readFileSync } from "fs";
function run() { console.log(early); }
run();
"#;
    let raw_pairs = expect_unpack_raw(bundle);
    let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(!ns_a.contains("entry.js"), "{ns_a}");
}

#[test]
fn namespace_object_read_early_blocks_the_edge() {
    // ns_b reads ns_a's namespace object while evaluating; its getters could
    // hand out `read` and run it before the entry initializes `shared`.
    let bundle = r#"
var __defProp = Object.defineProperty;
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};
const shared = 42;
var ns_a = {};
__export(ns_a, { read: () => read });
function read() { return shared; }
var ns_b = {};
__export(ns_b, { early: () => early });
const early = ns_a.read();
var ns_main = {};
__export(ns_main, { run: () => run });
import { readFileSync } from "fs";
function run() { console.log(early); }
run();
"#;
    let raw_pairs = expect_unpack_raw(bundle);
    let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(!ns_a.contains("entry.js"), "{ns_a}");
}

#[test]
fn entry_state_stays_unlinked_through_transitive_guard_calls() {
    for body in [
        "function read() { return shared; }\nfunction start() { return read(); }\nconst value = start();",
        "function read() { return shared; }\nfunction middle() { return read(); }\nfunction start() { return middle(); }\nconst value = start();",
        "function read() { return shared; }\nfunction start() { return read(); }\nconst value = ({ get v() { return start(); } }).v;",
    ] {
        let bundle = entry_state_bundle("null").replace("const value = null;", body);
        let raw_pairs = expect_unpack_raw(&bundle);
        let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
        assert!(!ns_a.contains("entry.js"), "{body}\n{ns_a}");
    }
}

#[test]
fn recursive_guards_need_an_early_root_to_block_entry_linkage() {
    for (initializer, expected_import) in [("first(1)", false), ("0", true)] {
        let body = format!(
            "function first(n) {{ return n ? second(n - 1) : 0; }}\n\
             function second(n) {{ return n ? first(n - 1) : shared; }}\nconst value = {initializer};"
        );
        let bundle = entry_state_bundle("null").replace("const value = null;", &body);
        let raw_pairs = expect_unpack_raw(&bundle);
        let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
        assert_eq!(
            ns_a.contains("import { shared } from \"./entry.js\";"),
            expected_import,
            "{body}\n{ns_a}"
        );
    }
}

/// A reference to itself does not make a declaration run while its module
/// evaluates.
#[test]
fn self_reference_is_not_an_early_root() {
    for (declaration, call) in [
        (
            "function read(n) { return n ? read(n - 1) : shared; }",
            "read(1)",
        ),
        ("const read = (n) => n ? read(n - 1) : shared;", "read(1)"),
        (
            "class Read { next() { return new Read(); } get() { return shared; } }",
            "new Read().get()",
        ),
    ] {
        for (initializer, expected_import) in [("0", true), (call, false)] {
            let body = format!("{declaration}\nconst value = {initializer};");
            let bundle = entry_state_bundle("null").replace("const value = null;", &body);
            let raw_pairs = expect_unpack_raw(&bundle);
            let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
            assert_eq!(
                ns_a.contains("import { shared } from \"./entry.js\";"),
                expected_import,
                "{body}\n{ns_a}"
            );
        }
    }
}

#[test]
fn namespace_exposure_propagates_through_guard_calls() {
    let bundle = entry_state_bundle("null")
        .replace(
            "__export(ns_a, { value: () => value });",
            "__export(ns_a, { value: () => value, read: () => read });",
        )
        .replace(
            "const value = null;",
            "function read() { return shared; }\nfunction start() { return ns_a.read(); }\nconst value = start();",
        );
    let raw_pairs = expect_unpack_raw(&bundle);
    let ns_a = &raw_pairs.iter().find(|(n, _)| n == "ns_a.js").unwrap().1;
    assert!(
        !ns_a.contains("./entry.js"),
        "a transitively exposed namespace must expose its guards too: {ns_a}"
    );
}

#[test]
fn early_guard_with_nested_callback_keeps_its_module_in_the_entry() {
    // main now executes in a scope module, reaching load before entry runs.
    // The Promise callback happens later at runtime, but guard reachability
    // deliberately does not infer callback scheduling, so ns_a cannot import
    // ns_lazy from the entry. ns_a stays there, and so does ns_main, whose
    // evaluation then calls into ns_a.
    let bundle = ENTRY_OWNED_BINDINGS_BUNDLE.replace("import { readFileSync } from \"fs\";\n", "");
    let raw_pairs = expect_unpack_raw(&bundle);
    assert_eq!(module_names(&raw_pairs), ["init_lazy.js", "entry.js"]);
    assert_eq!(validate_output_modules(&raw_pairs), vec![]);
}

/// esbuild bundles a template-literal `import()` / `require()` as a virtual
/// module keyed by a label (`import("../messages/**/*.json") in
/// src/i18n.js`), not a path. The label must not become the filename: it
/// holds `"` and `*`, which Windows rejects. producer esbuild@0.25.0
/// `--bundle --format=esm --platform=node`; source:
/// `src/i18n.js`: ``export function load(l){ return import(`../messages/${l}.json`) }``
/// `src/sync.js`: ``export function loadSync(l){ return require(`../messages/${l}.json`) }``
/// `src/main2.js`: `require("./i18n.js"); require("./sync.js")`
#[test]
fn esbuild_glob_module_is_named_beside_its_importer() {
    let source = r#"var __create = Object.create;
var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getProtoOf = Object.getPrototypeOf;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __glob = (map) => (path) => {
  var fn = map[path];
  if (fn) return fn();
  throw new Error("Module not found in bundle: " + path);
};
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __commonJS = (cb, mod) => function __require() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};
var __copyProps = (to, from, except, desc) => {
  if (from && typeof from === "object" || typeof from === "function") {
    for (let key of __getOwnPropNames(from))
      if (!__hasOwnProp.call(to, key) && key !== except)
        __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
  }
  return to;
};
var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {}, __copyProps(
  // If the importer is in node compatibility mode or this is not an ESM
  // file that has been converted to a CommonJS file using a Babel-
  // compatible transform (i.e. "__esModule" has not been set), then set
  // "default" to the CommonJS "module.exports" for node compatibility.
  isNodeMode || !mod || !mod.__esModule ? __defProp(target, "default", { value: mod, enumerable: true }) : target,
  mod
));
var __toCommonJS = (mod) => __copyProps(__defProp({}, "__esModule", { value: true }), mod);

// messages/en.json
var require_en = __commonJS({
  "messages/en.json"(exports, module) {
    module.exports = { a: 1 };
  }
});

// messages/fr.json
var require_fr = __commonJS({
  "messages/fr.json"(exports, module) {
    module.exports = { a: 2 };
  }
});

// import("../messages/**/*.json") in src/i18n.js
var globImport_messages_json;
var init_ = __esm({
  'import("../messages/**/*.json") in src/i18n.js'() {
    globImport_messages_json = __glob({
      "../messages/en.json": () => Promise.resolve().then(() => __toESM(require_en())),
      "../messages/fr.json": () => Promise.resolve().then(() => __toESM(require_fr()))
    });
  }
});

// src/i18n.js
var i18n_exports = {};
__export(i18n_exports, {
  load: () => load
});
function load(l) {
  return globImport_messages_json(`../messages/${l}.json`);
}
var init_i18n = __esm({
  "src/i18n.js"() {
    init_();
  }
});

// require("../messages/**/*.json") in src/sync.js
var globRequire_messages_json;
var init_2 = __esm({
  'require("../messages/**/*.json") in src/sync.js'() {
    globRequire_messages_json = __glob({
      "../messages/en.json": () => require_en(),
      "../messages/fr.json": () => require_fr()
    });
  }
});

// src/sync.js
var sync_exports = {};
__export(sync_exports, {
  loadSync: () => loadSync
});
function loadSync(l) {
  return globRequire_messages_json(`../messages/${l}.json`);
}
var init_sync = __esm({
  "src/sync.js"() {
    init_2();
  }
});

// src/main2.js
init_i18n();
init_sync();
"#;
    let modules = expect_unpack(source, "bundle.js");
    let names: Vec<&str> = modules.iter().map(|(name, _)| name.as_str()).collect();
    assert!(
        names.contains(&"src/globImport_messages_json.js")
            && names.contains(&"src/globRequire_messages_json.js"),
        "glob modules should take their map binding's name: {names:?}"
    );
    assert!(
        names.iter().all(|name| !name.contains(['"', '*'])),
        "a glob label must not become a path: {names:?}"
    );
    let importer = modules
        .iter()
        .find(|(name, _)| name == "src/i18n.js")
        .map(|(_, code)| code.as_str())
        .expect("importer module");
    assert!(
        importer.contains("./globImport_messages_json.js"),
        "importer should import the renamed glob module:\n{importer}"
    );
}

// esbuild without code splitting bundles an ES module loaded only through
// `import()` as a lazy initializer plus a namespace object, and lowers the
// `import()` to `Promise.resolve().then(() => (init_x(), x_exports))`.
// producer esbuild@0.28.0 `--bundle --platform=node --format=cjs`, the
// minified build adding `--minify`. Sources:
// `entry.js`: `export async function load() { const mod = await import("./lazy.js"); ... }`
// `lazy.js`: `export default "lazy-esm-provider"; export function named(x) { return "named " + x; }`
const ESBUILD_LOWERED_IMPORT_BUNDLE: &str = r#"var __defProp = Object.defineProperty;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};

// lazy.js
var lazy_exports = {};
__export(lazy_exports, {
  default: () => lazy_default,
  named: () => named
});
function named(x) {
  return "named " + x;
}
var lazy_default;
var init_lazy = __esm({
  "lazy.js"() {
    lazy_default = "lazy-esm-provider";
  }
});

// entry.js
async function load() {
  const mod = await Promise.resolve().then(() => (init_lazy(), lazy_exports));
  return [mod.default, mod.named("x"), Object.keys(mod).sort(), "lowered-esm-consumer"];
}

// __entry.js
globalThis.__artificialSink = Object.freeze({
  get load() {
    return load;
  }
});
"#;
const ESBUILD_LOWERED_IMPORT_MINIFIED_BUNDLE: &str = r#"var d=Object.defineProperty;var i=(e,r)=>()=>(e&&(r=e(e=0)),r);var l=(e,r)=>{for(var t in r)d(e,t,{get:r[t],enumerable:!0})};var o={};l(o,{default:()=>m,named:()=>s});function s(e){return"named "+e}var m,a=i(()=>{m="lazy-esm-provider"});async function n(){let e=await Promise.resolve().then(()=>(a(),o));return[e.default,e.named("x"),Object.keys(e).sort(),"lowered-esm-consumer"]}globalThis.__artificialSink=Object.freeze({get load(){return n}});
"#;

// The same producer over `import(`./page-${which}.js`)` with two matching ES
// modules: a `__glob` map of lowered loaders.
const ESBUILD_GLOB_IMPORT_BUNDLE: &str = r#"var __defProp = Object.defineProperty;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __glob = (map) => (path) => {
  var fn = map[path];
  if (fn) return fn();
  throw new Error("Module not found in bundle: " + path);
};
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};

// page-about.js
var page_about_exports = {};
__export(page_about_exports, {
  title: () => title
});
var title;
var init_page_about = __esm({
  "page-about.js"() {
    title = "page-about-title";
  }
});

// page-home.js
var page_home_exports = {};
__export(page_home_exports, {
  title: () => title2
});
var title2;
var init_page_home = __esm({
  "page-home.js"() {
    title2 = "page-home-title";
  }
});

// import("./page-*.js") in entry.js
var globImport_page_js = __glob({
  "./page-about.js": () => Promise.resolve().then(() => (init_page_about(), page_about_exports)),
  "./page-home.js": () => Promise.resolve().then(() => (init_page_home(), page_home_exports))
});

// entry.js
async function load(which) {
  const page = await globImport_page_js(`./page-${which}.js`);
  return [page.title, Object.keys(page), "glob-esm-consumer"];
}

// __entry.js
globalThis.__artificialSink = Object.freeze({
  get load() {
    return load;
  }
});
"#;

// `entry.js` imports `shared.js` statically and with `import()`: the entry
// runs `init_shared()` eagerly as well.
const ESBUILD_STATIC_AND_LOWERED_IMPORT_BUNDLE: &str = r#"var __defProp = Object.defineProperty;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};

// shared.js
var shared_exports = {};
__export(shared_exports, {
  default: () => shared_default,
  named: () => named
});
function named(x) {
  return "named " + x;
}
var shared_default;
var init_shared = __esm({
  "shared.js"() {
    shared_default = "shared-esm-provider";
  }
});

// entry.js
init_shared();
async function load() {
  const mod = await Promise.resolve().then(() => (init_shared(), shared_exports));
  return [named("static"), mod.default, mod.named === named, "static-and-lazy-consumer"];
}

// __entry.js
globalThis.__artificialSink = Object.freeze({
  get load() {
    return load;
  }
});
"#;

// `lazy.js`, loaded only through `import()`, imports `dep.js` statically:
// `init_lazy` calls `init_dep()` first.
const ESBUILD_LOWERED_IMPORT_CHAIN_BUNDLE: &str = r#"var __defProp = Object.defineProperty;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};

// dep.js
var dep;
var init_dep = __esm({
  "dep.js"() {
    dep = "dep-chain-provider";
  }
});

// lazy.js
var lazy_exports = {};
__export(lazy_exports, {
  value: () => value
});
var value;
var init_lazy = __esm({
  "lazy.js"() {
    init_dep();
    value = dep + "-lazy-chain";
  }
});

// entry.js
async function load() {
  const mod = await Promise.resolve().then(() => (init_lazy(), lazy_exports));
  return [mod.value, "chain-consumer"];
}

// __entry.js
globalThis.__artificialSink = Object.freeze({
  get load() {
    return load;
  }
});
"#;

fn module_code<'a>(pairs: &'a [(String, String)], name: &str) -> &'a str {
    pairs
        .iter()
        .find(|(filename, _)| filename == name)
        .map(|(_, code)| code.as_str())
        .unwrap_or_else(|| {
            panic!(
                "no {name} in {:?}",
                pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
            )
        })
}

#[test]
fn esbuild_lowered_import_of_lazy_only_module_becomes_import() {
    for pairs in [
        expect_unpack(ESBUILD_LOWERED_IMPORT_BUNDLE, "bundle.js"),
        expect_unpack_raw(ESBUILD_LOWERED_IMPORT_BUNDLE),
    ] {
        let entry = module_code(&pairs, "entry.js");
        assert!(entry.contains("import(\"./lazy.js\")"), "{entry}");
        assert!(!entry.contains("Promise.resolve"), "{entry}");
        assert!(!entry.contains("lazy_exports"), "{entry}");
        let lazy = module_code(&pairs, "lazy.js");
        assert!(lazy.contains("lazy_default as default"), "{lazy}");
        assert!(lazy.contains("named"), "{lazy}");
        assert!(!lazy.contains("init_lazy"), "{lazy}");
        assert_eq!(pairs.len(), 2, "{pairs:#?}");
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

#[test]
fn esbuild_lowered_import_of_minified_lazy_only_module_becomes_import() {
    let pairs = expect_unpack(ESBUILD_LOWERED_IMPORT_MINIFIED_BUNDLE, "bundle.js");
    let entry = module_code(&pairs, "entry.js");
    assert!(entry.contains("import(\"./a.js\")"), "{entry}");
    let provider = module_code(&pairs, "a.js");
    assert!(provider.contains("as default"), "{provider}");
    assert!(provider.contains("\"lazy-esm-provider\""), "{provider}");
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn esbuild_glob_import_of_lazy_only_modules_collapses_to_import() {
    for pairs in [
        expect_unpack(ESBUILD_GLOB_IMPORT_BUNDLE, "bundle.js"),
        expect_unpack_raw(ESBUILD_GLOB_IMPORT_BUNDLE),
    ] {
        let entry = module_code(&pairs, "entry.js");
        assert!(entry.contains("import(`./page-${which}.js`)"), "{entry}");
        assert!(!entry.contains("globImport_page_js"), "{entry}");
        assert!(!entry.contains("Module not found in bundle"), "{entry}");
        assert!(!entry.contains("_exports"), "{entry}");
        let home = module_code(&pairs, "page-home.js");
        assert!(home.contains("as title"), "{home}");
        assert!(!home.contains("init_page_home"), "{home}");
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

// A glob import's keys are relative to the importer (`src/i18n.js`), while
// the call can land in another output file. producer esbuild@0.28.0
// `--bundle --platform=node --format=cjs`. Sources:
// `src/i18n.js`: ``export async function load(p) { const page = await import(`../pages/${p}.js`); return page.title; }``
// `src/main.js`: `import { load } from "./i18n.js"; globalThis.out = load;`
// `pages/home.js`, `pages/about.js`: `export const title = "page-…-title";`
const ESBUILD_GLOB_IMPORT_FROM_SUBDIRECTORY_BUNDLE: &str = r#"var __defProp = Object.defineProperty;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __glob = (map) => (path) => {
  var fn = map[path];
  if (fn) return fn();
  throw new Error("Module not found in bundle: " + path);
};
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};

// pages/about.js
var about_exports = {};
__export(about_exports, {
  title: () => title
});
var title;
var init_about = __esm({
  "pages/about.js"() {
    title = "page-about-title";
  }
});

// pages/home.js
var home_exports = {};
__export(home_exports, {
  title: () => title2
});
var title2;
var init_home = __esm({
  "pages/home.js"() {
    title2 = "page-home-title";
  }
});

// import("../pages/**/*.js") in src/i18n.js
var globImport_pages_js = __glob({
  "../pages/about.js": () => Promise.resolve().then(() => (init_about(), about_exports)),
  "../pages/home.js": () => Promise.resolve().then(() => (init_home(), home_exports))
});

// src/i18n.js
async function load(p) {
  const page = await globImport_pages_js(`../pages/${p}.js`);
  return page.title;
}

// src/main.js
globalThis.out = load;
"#;

#[test]
fn esbuild_glob_import_specifier_is_rewritten_from_the_calling_module() {
    let pairs = expect_unpack(ESBUILD_GLOB_IMPORT_FROM_SUBDIRECTORY_BUNDLE, "bundle.js");
    let entry = module_code(&pairs, "entry.js");
    assert!(entry.contains("import(`./pages/${p}.js`)"), "{entry}");
    assert!(!entry.contains("../pages/"), "{entry}");
    module_code(&pairs, "pages/home.js");
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn esbuild_concatenated_glob_import_specifier_collapses_to_import() {
    // The same producer over `import("../pages/" + p + ".js")` differs from
    // the template build only in the call.
    let bundle = ESBUILD_GLOB_IMPORT_FROM_SUBDIRECTORY_BUNDLE.replace(
        "globImport_pages_js(`../pages/${p}.js`)",
        "globImport_pages_js(\"../pages/\" + p + \".js\")",
    );
    let pairs = expect_unpack_raw(&bundle);
    let entry = module_code(&pairs, "entry.js");
    assert!(
        entry.contains("import(\"./pages/\" + p + \".js\")"),
        "{entry}"
    );
    assert!(!entry.contains("globImport_pages_js"), "{entry}");
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn esbuild_glob_map_passed_as_a_value_is_kept() {
    // hypothetical: a map read other than as a callee could be called with
    // any path, so the map stays.
    let bundle = ESBUILD_GLOB_IMPORT_FROM_SUBDIRECTORY_BUNDLE.replace(
        "globalThis.out = load;",
        "globalThis.out = load;\nglobalThis.lookup = globImport_pages_js;",
    );
    let pairs = expect_unpack(&bundle, "bundle.js");
    let entry = module_code(&pairs, "entry.js");
    assert!(
        entry.contains("globImport_pages_js(`../pages/${p}.js`)"),
        "{entry}"
    );
    assert!(entry.contains("import(\"./pages/home.js\")"), "{entry}");
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

// When the importer is itself a lazy module, the map is the state of a
// virtual lazy module between the last matched module and the importer.
// producer esbuild@0.28.0 `--bundle --platform=node --format=cjs`, the
// minified build adding `--minify`. Sources as above, except
// `src/main.js`: `globalThis.run = async (p) => (await import("./i18n.js")).load(p);`
const ESBUILD_GLOB_IMPORT_FROM_LAZY_MODULE_BUNDLE: &str = r#"var __defProp = Object.defineProperty;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __glob = (map) => (path) => {
  var fn = map[path];
  if (fn) return fn();
  throw new Error("Module not found in bundle: " + path);
};
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};

// pages/about.js
var about_exports = {};
__export(about_exports, {
  title: () => title
});
var title;
var init_about = __esm({
  "pages/about.js"() {
    title = "page-about-title";
  }
});

// pages/home.js
var home_exports = {};
__export(home_exports, {
  title: () => title2
});
var title2;
var init_home = __esm({
  "pages/home.js"() {
    title2 = "page-home-title";
  }
});

// import("../pages/**/*.js") in src/i18n.js
var globImport_pages_js;
var init_ = __esm({
  'import("../pages/**/*.js") in src/i18n.js'() {
    globImport_pages_js = __glob({
      "../pages/about.js": () => Promise.resolve().then(() => (init_about(), about_exports)),
      "../pages/home.js": () => Promise.resolve().then(() => (init_home(), home_exports))
    });
  }
});

// src/i18n.js
var i18n_exports = {};
__export(i18n_exports, {
  load: () => load
});
async function load(p) {
  const page = await globImport_pages_js(`../pages/${p}.js`);
  return page.title;
}
var init_i18n = __esm({
  "src/i18n.js"() {
    init_();
  }
});

// src/main.js
globalThis.run = async (p) => (await Promise.resolve().then(() => (init_i18n(), i18n_exports))).load(p);
"#;
const ESBUILD_GLOB_IMPORT_FROM_LAZY_MODULE_MINIFIED_BUNDLE: &str = r#"var m=Object.defineProperty;var n=t=>a=>{var e=t[a];if(e)return e();throw new Error("Module not found in bundle: "+a)};var o=(t,a)=>()=>(t&&(a=t(t=0)),a);var i=(t,a)=>{for(var e in a)m(t,e,{get:a[e],enumerable:!0})};var p={};i(p,{title:()=>x});var x,r=o(()=>{x="page-about-title"});var c={};i(c,{title:()=>b});var b,s=o(()=>{b="page-home-title"});var d,l=o(()=>{d=n({"../pages/about.js":()=>Promise.resolve().then(()=>(r(),p)),"../pages/home.js":()=>Promise.resolve().then(()=>(s(),c))})});var g={};i(g,{load:()=>h});async function h(t){return(await d(`../pages/${t}.js`)).title}var u=o(()=>{l()});globalThis.run=async t=>(await Promise.resolve().then(()=>(u(),g))).load(t);
"#;

#[test]
fn esbuild_glob_import_in_a_lazy_module_drops_its_virtual_module() {
    for pairs in [
        expect_unpack(ESBUILD_GLOB_IMPORT_FROM_LAZY_MODULE_BUNDLE, "bundle.js"),
        expect_unpack_raw(ESBUILD_GLOB_IMPORT_FROM_LAZY_MODULE_BUNDLE),
    ] {
        let names: Vec<&str> = pairs.iter().map(|(name, _)| name.as_str()).collect();
        assert!(
            !names.iter().any(|name| name.contains("globImport")),
            "{names:?}"
        );
        let i18n = module_code(&pairs, "src/i18n.js");
        assert!(i18n.contains("import(`../pages/${p}.js`)"), "{i18n}");
        assert!(!i18n.contains("init_"), "{i18n}");
        let home = module_code(&pairs, "pages/home.js");
        assert!(!home.contains("init_home"), "{home}");
        let entry = module_code(&pairs, "entry.js");
        assert!(entry.contains("import(\"./src/i18n.js\")"), "{entry}");
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

#[test]
fn esbuild_minified_glob_import_names_its_matches_after_their_keys() {
    // Minified initializers have no path key, so the matched modules would be
    // named after their bindings; they take their glob key instead, below the
    // output root, and the map collapses. The virtual module sits between the
    // last matched module and the importer.
    let pairs = expect_unpack(
        ESBUILD_GLOB_IMPORT_FROM_LAZY_MODULE_MINIFIED_BUNDLE,
        "bundle.js",
    );
    let home = module_code(&pairs, "pages/home.js");
    assert!(
        home.contains("export const title = \"page-home-title\""),
        "{home}"
    );
    module_code(&pairs, "pages/about.js");
    let code: String = pairs.iter().map(|(_, code)| code.as_str()).collect();
    assert!(code.contains("import(`./pages/${t}.js`)"), "{code}");
    assert!(!code.contains("Module not found in bundle"), "{code}");
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn esbuild_glob_keys_that_do_not_name_output_files_keep_the_map() {
    // hypothetical: a matched module whose path key is not what the glob key
    // names keeps its name, so the map stays; its entries still import the
    // plain modules.
    let bundle = ESBUILD_GLOB_IMPORT_FROM_SUBDIRECTORY_BUNDLE
        .replace("\"pages/about.js\"() {", "\"views/about.js\"() {");
    let pairs = expect_unpack(&bundle, "bundle.js");
    let entry = module_code(&pairs, "entry.js");
    assert!(
        entry.contains("globImport_pages_js(`../pages/${p}.js`)"),
        "{entry}"
    );
    assert!(entry.contains("import(\"./views/about.js\")"), "{entry}");
    module_code(&pairs, "views/about.js");
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn esbuild_minified_glob_keys_that_are_not_javascript_names_keep_the_map() {
    // hypothetical: a match named `pages/home.json` would hold JavaScript, so
    // the matches keep their binding names and the map stays.
    let bundle = ESBUILD_GLOB_IMPORT_FROM_LAZY_MODULE_MINIFIED_BUNDLE
        .replace("home.js\"", "home.json\"")
        .replace("about.js\"", "about.json\"")
        .replace("}.js`", "}.json`");
    let pairs = expect_unpack(&bundle, "bundle.js");
    let names: Vec<&str> = pairs.iter().map(|(name, _)| name.as_str()).collect();
    assert!(
        names.iter().all(|name| !name.contains(".json")),
        "{names:?}"
    );
    let code: String = pairs.iter().map(|(_, code)| code.as_str()).collect();
    assert!(code.contains("Module not found in bundle"), "{code}");
    assert!(code.contains("}.json`"), "{code}");
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn esbuild_module_also_imported_statically_keeps_its_initializer() {
    // The bundle has too little evidence to split once nothing is inlined,
    // so it stays one module; either way the lazy loader stays.
    let pairs = expect_unpack(ESBUILD_STATIC_AND_LOWERED_IMPORT_BUNDLE, "bundle.js");
    let code: String = pairs.iter().map(|(_, code)| code.as_str()).collect();
    assert!(!code.contains("import(\""), "{code}");
    assert!(code.contains("init_shared()"), "{code}");
    assert!(code.contains("Promise.resolve()"), "{code}");
}

#[test]
fn esbuild_lazy_only_module_keeps_its_dependency_initializer_call() {
    // `lazy.js` is the last namespace of the bundle; its inlined body starts
    // with `init_dep()`, which references none of its own bindings and must
    // still stay in the module rather than run eagerly in the entry.
    let pairs = expect_unpack(ESBUILD_LOWERED_IMPORT_CHAIN_BUNDLE, "bundle.js");
    let entry = module_code(&pairs, "entry.js");
    assert!(entry.contains("import(\"./lazy.js\")"), "{entry}");
    assert!(!entry.contains("init_dep"), "{entry}");
    let lazy = module_code(&pairs, "lazy.js");
    assert!(lazy.contains("init_dep();"), "{lazy}");
    let dep = module_code(&pairs, "dep.js");
    assert!(dep.contains("export function init_dep()"), "{dep}");
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn esbuild_namespace_read_outside_its_loaders_keeps_the_loader() {
    // hypothetical: entry code that reads the namespace object directly could
    // run before any loader, so the module keeps its lazy initializer.
    let bundle = ESBUILD_LOWERED_IMPORT_BUNDLE.replace(
        "// __entry.js\n",
        "// __entry.js\nglobalThis.__peek = lazy_exports;\n",
    );
    let pairs = expect_unpack(&bundle, "bundle.js");
    let code: String = pairs.iter().map(|(_, code)| code.as_str()).collect();
    assert!(!code.contains("import(\""), "{code}");
    assert!(code.contains("init_lazy"), "{code}");
}

// Three modules loaded only through `import()`, where `a.js`'s initializer
// is followed by `helper.js`, a module without a namespace object (imported
// statically by `mid.js`). producer esbuild@0.28.0 `--bundle --platform=node
// --format=cjs`.
const ESBUILD_LOWERED_IMPORT_FOLLOWED_BY_PLAIN_MODULE_BUNDLE: &str = r#"var __defProp = Object.defineProperty;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};

// a.js
var a_exports = {};
__export(a_exports, {
  va: () => va
});
var va;
var init_a = __esm({
  "a.js"() {
    va = "lazy-a-provider";
  }
});

// helper.js
function helper(x) {
  return "helped " + x;
}
var init_helper = __esm({
  "helper.js"() {
  }
});

// mid.js
var mid_exports = {};
__export(mid_exports, {
  mid: () => mid
});
var mid;
var init_mid = __esm({
  "mid.js"() {
    init_helper();
    mid = (x) => helper(x);
  }
});

// z.js
var z_exports = {};
__export(z_exports, {
  vz: () => vz
});
var vz;
var init_z = __esm({
  "z.js"() {
    vz = "lazy-z-provider";
  }
});

// entry.js
async function load() {
  const a = await Promise.resolve().then(() => (init_a(), a_exports));
  const { mid: mid2 } = await Promise.resolve().then(() => (init_mid(), mid_exports));
  const z = await Promise.resolve().then(() => (init_z(), z_exports));
  return [a.va, mid2("x"), z.vz, "trailing-consumer"];
}

// __entry.js
globalThis.__artificialSink = Object.freeze({
  get load() {
    return load;
  }
});
"#;

#[test]
fn esbuild_lazy_module_followed_by_other_module_code_keeps_its_loader() {
    // Scope extraction gives `a_exports` every item up to the next namespace,
    // `helper.js` included, and other modules import `helper` from there. A
    // module that holds another module's code is not what `import("./a.js")`
    // loads, so `a.js` keeps its loader while `mid.js` and `z.js`, whose
    // initializers end their regions, become `import()`.
    let pairs = expect_unpack(
        ESBUILD_LOWERED_IMPORT_FOLLOWED_BY_PLAIN_MODULE_BUNDLE,
        "bundle.js",
    );
    let entry = module_code(&pairs, "entry.js");
    assert!(entry.contains("init_a()"), "{entry}");
    assert!(entry.contains("import(\"./mid.js\")"), "{entry}");
    assert!(entry.contains("import(\"./z.js\")"), "{entry}");
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

// `impl.js`, loaded only through `import()`, is followed by `descriptor.js`,
// a lazy module without a namespace object whose top-level code is only its
// state and its initializer. producer esbuild@0.28.0 `--bundle
// --platform=node --format=cjs`. Sources:
// `impl.js`: `export const call = () => "impl-called";`
// `descriptor.js`: `export const descriptor = { name: "descriptor-name", load: () => import("./impl.js") };`
// `registry.js`: `import { descriptor } from "./descriptor.js"; export const all = [descriptor];`
// `main.js`: `const { all } = require("./registry.js"); globalThis.all = all;`
const ESBUILD_LOWERED_IMPORT_FOLLOWED_BY_STATE_MODULE_BUNDLE: &str = r#"var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __export = (target, all3) => {
  for (var name in all3)
    __defProp(target, name, { get: all3[name], enumerable: true });
};
var __copyProps = (to, from, except, desc) => {
  if (from && typeof from === "object" || typeof from === "function") {
    for (let key of __getOwnPropNames(from))
      if (!__hasOwnProp.call(to, key) && key !== except)
        __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
  }
  return to;
};
var __toCommonJS = (mod) => __copyProps(__defProp({}, "__esModule", { value: true }), mod);

// impl.js
var impl_exports = {};
__export(impl_exports, {
  call: () => call
});
var call;
var init_impl = __esm({
  "impl.js"() {
    call = () => "impl-called";
  }
});

// descriptor.js
var descriptor;
var init_descriptor = __esm({
  "descriptor.js"() {
    descriptor = { name: "descriptor-name", load: () => Promise.resolve().then(() => (init_impl(), impl_exports)) };
  }
});

// registry.js
var registry_exports = {};
__export(registry_exports, {
  all: () => all
});
var all;
var init_registry = __esm({
  "registry.js"() {
    init_descriptor();
    all = [descriptor];
  }
});

// main.js
var { all: all2 } = (init_registry(), __toCommonJS(registry_exports));
globalThis.all = all2;
"#;

#[test]
fn esbuild_lazy_module_followed_by_a_state_only_module_becomes_import() {
    // The state and initializer of `descriptor.js` leave the entry with its
    // factory, so they add no code to `impl.js`'s region.
    let pairs = expect_unpack(
        ESBUILD_LOWERED_IMPORT_FOLLOWED_BY_STATE_MODULE_BUNDLE,
        "bundle.js",
    );
    let descriptor = module_code(&pairs, "descriptor.js");
    assert!(descriptor.contains("import(\"./impl.js\")"), "{descriptor}");
    let implementation = module_code(&pairs, "impl.js");
    assert!(!implementation.contains("init_impl"), "{implementation}");
    let entry = module_code(&pairs, "entry.js");
    assert!(!entry.contains("impl_exports"), "{entry}");
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

/// `esbuild --bundle --format=cjs` output of an entry with exports: the
/// entry's own namespace becomes `module.exports` through `__toCommonJS`.
const CJS_FORMAT_ENTRY_WITH_EXPORTS: &str = r#"
var __create = Object.create;
var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getProtoOf = Object.getPrototypeOf;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __commonJS = (cb, mod) => function __require() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};
var __copyProps = (to, from, except, desc) => {
  if (from && typeof from === "object" || typeof from === "function") {
    for (let key of __getOwnPropNames(from))
      if (!__hasOwnProp.call(to, key) && key !== except)
        __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
  }
  return to;
};
var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {}, __copyProps(
  isNodeMode || !mod || !mod.__esModule ? __defProp(target, "default", { value: mod, enumerable: true }) : target,
  mod
));
var __toCommonJS = (mod) => __copyProps(__defProp({}, "__esModule", { value: true }), mod);

// c.js
var require_c = __commonJS({
  "c.js"(exports2, module2) {
    module2.exports = { q: 1 };
  }
});

// entry.js
var entry_exports = {};
__export(entry_exports, {
  get: () => get
});
module.exports = __toCommonJS(entry_exports);
var import_c = __toESM(require_c());
function get() {
  return import_c.default.q;
}
// Annotate the CommonJS export names for ESM import in node:
0 && (module.exports = {
  get
});
"#;

/// The same build minified: `__commonJS`, `__export`, and `__copyProps`
/// share one declaration.
const MINIFIED_CJS_FORMAT_ENTRY_WITH_EXPORTS: &str = r#"var q=Object.create;var n=Object.defineProperty;var u=Object.getOwnPropertyDescriptor;var x=Object.getOwnPropertyNames;var g=Object.getPrototypeOf,s=Object.prototype.hasOwnProperty;var a=(t,r)=>()=>{try{return r||t((r={exports:{}}).exports,r),r.exports}catch(o){throw r=0,o}},b=(t,r)=>{for(var o in r)n(t,o,{get:r[o],enumerable:!0})},c=(t,r,o,p)=>{if(r&&typeof r=="object"||typeof r=="function")for(let e of x(r))!s.call(t,e)&&e!==o&&n(t,e,{get:()=>r[e],enumerable:!(p=u(r,e))||p.enumerable});return t};var d=(t,r,o)=>(o=t!=null?q(g(t)):{},c(r||!t||!t.__esModule?n(o,"default",{value:t,enumerable:!0}):o,t)),h=t=>c(n({},"__esModule",{value:!0}),t);var i=a((v,f)=>{f.exports={q:1}});var k={};b(k,{get:()=>j});module.exports=h(k);var m=d(i());function j(){return m.default.q}0&&(module.exports={get});"#;

#[test]
fn cjs_format_entry_namespace_stays_in_the_entry() {
    for bundle in [
        CJS_FORMAT_ENTRY_WITH_EXPORTS,
        MINIFIED_CJS_FORMAT_ENTRY_WITH_EXPORTS,
    ] {
        let raw_pairs = expect_unpack_raw(bundle);
        let names: Vec<&str> = raw_pairs.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names.len(), 2, "the namespace is no module: {raw_pairs:#?}");
        let raw_entry = entry_code(&raw_pairs);
        assert!(
            raw_entry.contains("module.exports = "),
            "the entry keeps its namespace:\n{raw_entry}"
        );

        let pairs = expect_unpack(bundle, "bundle.js");
        let entry = entry_code(&pairs);
        assert!(
            !entry.contains("module") && !entry.contains("if (0)"),
            "the entry becomes ESM:\n{entry}"
        );
        assert!(
            entry.contains("export { get }") || entry.contains("export function get"),
            "{entry}"
        );
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

#[test]
fn scope_module_adopts_the_builtin_aliases_of_its_helpers() {
    // The entry namespace escapes, and the entry module default-imports a
    // CommonJS module in Node mode (`__toESM`'s second argument), which
    // keeps the call: `__toESM` and `__copyProps` move into the namespace's
    // module, which the entry imports before its own declarations run, so
    // `__defProp` and the other aliases they read move with them.
    let bundle = r#"
(() => {
  var __create = Object.create;
  var __defProp = Object.defineProperty;
  var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
  var __getOwnPropNames = Object.getOwnPropertyNames;
  var __getProtoOf = Object.getPrototypeOf;
  var __hasOwnProp = Object.prototype.hasOwnProperty;
  var __commonJS = (cb, mod) => function __require() {
    return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
  };
  var __export = (target, all) => {
    for (var name in all)
      __defProp(target, name, { get: all[name], enumerable: true });
  };
  var __copyProps = (to, from, except, desc) => {
    if (from && typeof from === "object" || typeof from === "function") {
      for (let key of __getOwnPropNames(from))
        if (!__hasOwnProp.call(to, key) && key !== except)
          __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
    }
    return to;
  };
  var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {}, __copyProps(
    isNodeMode || !mod || !mod.__esModule ? __defProp(target, "default", { value: mod, enumerable: true }) : target,
    mod
  ));

  // config.js
  var require_config = __commonJS({
    "config.js"(exports, module) {
      module.exports = { q: "value" };
    }
  });

  // entry.js
  var entry_exports = {};
  __export(entry_exports, {
    get: () => get,
    label: () => label
  });
  var import_config = __toESM(require_config(), 1);
  function get() {
    return import_config.default.q;
  }
  var label = "label";
  globalThis.sink = entry_exports;
})();
"#;

    for pairs in [
        expect_unpack_raw(bundle),
        expect_unpack(bundle, "bundle.js"),
    ] {
        assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
        let (_, module) = pairs
            .iter()
            .find(|(name, _)| name == "entry_exports.js")
            .unwrap_or_else(|| panic!("missing the namespace module: {pairs:#?}"));
        assert!(
            module.contains("__toESM") && module.contains("Object.create"),
            "{module}"
        );
    }
}

#[test]
fn scope_module_defines_the_namespace_its_code_re_exports_into() {
    // `export * from` a CommonJS module copies the module's names into the
    // escaping entry namespace with `__reExport`. The namespace's module runs
    // that copy, so it defines the object before its body and the entry
    // imports that object instead of building one without the copied names.
    let bundle = r#"
(() => {
  var __create = Object.create;
  var __defProp = Object.defineProperty;
  var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
  var __getOwnPropNames = Object.getOwnPropertyNames;
  var __getProtoOf = Object.getPrototypeOf;
  var __hasOwnProp = Object.prototype.hasOwnProperty;
  var __commonJS = (cb, mod) => function __require() {
    return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
  };
  var __export = (target, all) => {
    for (var name in all)
      __defProp(target, name, { get: all[name], enumerable: true });
  };
  var __copyProps = (to, from, except, desc) => {
    if (from && typeof from === "object" || typeof from === "function") {
      for (let key of __getOwnPropNames(from))
        if (!__hasOwnProp.call(to, key) && key !== except)
          __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
    }
    return to;
  };
  var __reExport = (target, mod, secondTarget) => (__copyProps(target, mod, "default"), secondTarget && __copyProps(secondTarget, mod, "default"));
  var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {}, __copyProps(
    isNodeMode || !mod || !mod.__esModule ? __defProp(target, "default", { value: mod, enumerable: true }) : target,
    mod
  ));

  // provider.js
  var require_provider = __commonJS({
    "provider.js"(exports) {
      exports.alpha = "alpha";
    }
  });

  // entry.js
  var entry_exports = {};
  __export(entry_exports, {
    own: () => own
  });
  __reExport(entry_exports, __toESM(require_provider()));
  var own = "own";
  globalThis.sink = entry_exports;
})();
"#;

    for pairs in [
        expect_unpack_raw(bundle),
        expect_unpack(bundle, "bundle.js"),
    ] {
        assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
        let (_, module) = pairs
            .iter()
            .find(|(name, _)| name == "entry_exports.js")
            .unwrap_or_else(|| panic!("missing the namespace module: {pairs:#?}"));
        let defined = module
            .find("entry_exports = {}")
            .unwrap_or_else(|| panic!("the module defines no namespace: {module}"));
        let copied = module
            .find("__reExport(entry_exports")
            .unwrap_or_else(|| panic!("the module lost the copy: {module}"));
        assert!(defined < copied, "{module}");
        assert_eq!(module.matches("entry_exports = {}").count(), 1, "{module}");
        let (_, entry) = pairs
            .iter()
            .find(|(name, _)| name == "entry.js")
            .unwrap_or_else(|| panic!("missing entry.js: {pairs:#?}"));
        assert!(!entry.contains("entry_exports = {}"), "{entry}");
        assert!(entry.contains("import { entry_exports } from"), "{entry}");
    }
}

/// esbuild@0.25 `--bundle --format=esm` of `main.js` (`import alpha from
/// "./alpha.cjs"; import { helper } from "./beta.js"; export function
/// run(n) { return helper(n) + String(alpha) }`) and the CommonJS
/// `alpha.cjs` (`module.exports = value`).
const ESM_IMPORT_OF_COMMONJS: &str = r#"var __create = Object.create;
var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getProtoOf = Object.getPrototypeOf;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __commonJS = (cb, mod) => function __require() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};
var __copyProps = (to, from, except, desc) => {
  if (from && typeof from === "object" || typeof from === "function") {
    for (let key of __getOwnPropNames(from))
      if (!__hasOwnProp.call(to, key) && key !== except)
        __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
  }
  return to;
};
var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {}, __copyProps(
  isNodeMode || !mod || !mod.__esModule ? __defProp(target, "default", { value: mod, enumerable: true }) : target,
  mod
));

// alpha.cjs
var require_alpha = __commonJS({
  "alpha.cjs"(exports, module) {
    var value;
    if (typeof window !== "undefined") value = window;
    else value = {};
    module.exports = value;
  }
});

// main.js
var import_alpha = __toESM(require_alpha());

// beta.js
function helper(x) {
  return x * 2;
}

// main.js
function run(n) {
  return helper(n) + String(import_alpha.default);
}
export {
  run
};
"#;

/// [`ESM_IMPORT_OF_COMMONJS`] with `--minify`.
const MINIFIED_ESM_IMPORT_OF_COMMONJS: &str = r#"var d=Object.create;var p=Object.defineProperty;var m=Object.getOwnPropertyDescriptor;var w=Object.getOwnPropertyNames;var h=Object.getPrototypeOf,x=Object.prototype.hasOwnProperty;var c=(r,e)=>()=>(e||r((e={exports:{}}).exports,e),e.exports);var s=(r,e,n,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let o of w(e))!x.call(r,o)&&o!==n&&p(r,o,{get:()=>e[o],enumerable:!(i=m(e,o))||i.enumerable});return r};var v=(r,e,n)=>(n=r!=null?d(h(r)):{},s(e||!r||!r.__esModule?p(n,"default",{value:r,enumerable:!0}):n,r));var u=c((y,f)=>{var t;typeof window<"u"?t=window:t={};f.exports=t});var a=v(u());function l(r){return r*2}function j(r){return l(r)+String(a.default)}export{j as run};"#;

/// [`ESM_IMPORT_OF_COMMONJS`] with `--format=iife --minify`.
const MINIFIED_IIFE_IMPORT_OF_COMMONJS: &str = r#"(()=>{var d=Object.create;var p=Object.defineProperty;var m=Object.getOwnPropertyDescriptor;var w=Object.getOwnPropertyNames;var h=Object.getPrototypeOf,x=Object.prototype.hasOwnProperty;var c=(r,e)=>()=>(e||r((e={exports:{}}).exports,e),e.exports);var s=(r,e,n,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let o of w(e))!x.call(r,o)&&o!==n&&p(r,o,{get:()=>e[o],enumerable:!(i=m(e,o))||i.enumerable});return r};var v=(r,e,n)=>(n=r!=null?d(h(r)):{},s(e||!r||!r.__esModule?p(n,"default",{value:r,enumerable:!0}):n,r));var u=c((y,f)=>{var t;typeof window<"u"?t=window:t={};f.exports=t});var a=v(u());function l(r){return r*2}function j(r){return l(r)+String(a.default)}})();"#;

/// The CommonJS module's name and output and the entry, after checking that
/// every output is valid: a provider that keeps the factory's `.cjs` key as
/// its name parses as a script.
fn commonjs_import_outputs(bundle: &str) -> (String, String, String) {
    let pairs = expect_unpack(bundle, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert_eq!(pairs.len(), 2, "{pairs:#?}");
    let (name, provider) = pairs
        .iter()
        .find(|(name, _)| name != "entry.js")
        .expect("the CommonJS module");
    (
        name.clone(),
        provider.clone(),
        entry_code(&pairs).to_string(),
    )
}

/// A provider that keeps the factory's `.cjs` key as its name (a
/// non-minified bundle) stays CommonJS and holds `commonjs`; under any other
/// name it becomes ESM and holds `esm`.
fn assert_provider_form(name: &str, provider: &str, commonjs: &str, esm: &str) {
    if name.ends_with(".cjs") {
        assert!(
            !provider.contains("export ") && !provider.contains("import "),
            "{name}: {provider}"
        );
        assert!(provider.contains(commonjs), "{name}: {provider}");
    } else {
        assert!(provider.contains(esm), "{name}: {provider}");
    }
}

#[test]
fn esm_import_of_a_commonjs_module_becomes_an_import() {
    for bundle in [
        ESM_IMPORT_OF_COMMONJS,
        MINIFIED_ESM_IMPORT_OF_COMMONJS,
        MINIFIED_IIFE_IMPORT_OF_COMMONJS,
    ] {
        let (name, provider, entry) = commonjs_import_outputs(bundle);
        // The factory body runs as module code: no cached callable.
        assert!(!provider.contains("__wakaru_"), "{provider}");
        assert!(!provider.contains("function"), "{provider}");
        assert_provider_form(&name, &provider, "module.exports = value", "export default");
        // `__toESM` and `__copyProps` leave with the call, and `.default`
        // reads the import.
        for leftover in ["__esModule", "getOwnPropertyNames", "require", ".default"] {
            assert!(!entry.contains(leftover), "{leftover}:\n{entry}");
        }
        assert!(entry.starts_with("import "), "{entry}");
    }
}

#[test]
fn esm_import_of_a_commonjs_module_raw_imports_the_module() {
    let pairs = expect_unpack_raw(ESM_IMPORT_OF_COMMONJS);
    let provider = module_code(&pairs, "alpha.cjs");
    assert!(provider.contains("module.exports = value"), "{provider}");
    assert!(!provider.contains("require_alpha"), "{provider}");
    let entry = entry_code(&pairs);
    assert!(
        entry.contains(r#"import * as import_alpha from "./alpha.cjs";"#),
        "{entry}"
    );
    assert!(!entry.contains("__toESM"), "{entry}");
}

#[test]
fn esm_import_of_a_commonjs_module_marked_es_module_reads_its_default() {
    // esbuild@0.25 `--bundle --format=esm --minify` of `import beta from
    // "./marked.cjs"`, where `marked.cjs` sets `exports.__esModule = true`
    // and `exports.default = "beta"`: `__toESM` reads `default` from the
    // module, as a default import of the recovered ES module does.
    let bundle = r#"var b=Object.create;var a=Object.defineProperty;var d=Object.getOwnPropertyDescriptor;var l=Object.getOwnPropertyNames;var m=Object.getPrototypeOf,p=Object.prototype.hasOwnProperty;var _=(e,t)=>()=>(t||e((t={exports:{}}).exports,t),t.exports);var c=(e,t,r,o)=>{if(t&&typeof t=="object"||typeof t=="function")for(let u of l(t))!p.call(e,u)&&u!==r&&a(e,u,{get:()=>t[u],enumerable:!(o=d(t,u))||o.enumerable});return e};var g=(e,t,r)=>(r=e!=null?b(m(e)):{},c(t||!e||!e.__esModule?a(r,"default",{value:e,enumerable:!0}):r,e));var f=_(n=>{n.__esModule=!0;n.default="beta"});var i=g(f());function M(){return String(i.default)}export{M as run};"#;
    let (name, provider, entry) = commonjs_import_outputs(bundle);
    assert_provider_form(
        &name,
        &provider,
        r#"exports.default = "beta""#,
        r#"export default "beta""#,
    );
    assert!(!entry.contains("__esModule"), "{entry}");
    assert!(entry.starts_with("import "), "{entry}");
}

/// The importer of a planned factory after the provider took its final
/// form: `(provider code, entry code, the import's line)`. Every output is
/// valid.
fn commonjs_importer_outputs(bundle: &str) -> (String, String, String) {
    let pairs = expect_unpack(bundle, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert_eq!(pairs.len(), 2, "{pairs:#?}");
    let (name, provider) = pairs
        .iter()
        .find(|(name, _)| name != "entry.js")
        .expect("the CommonJS module");
    let entry = entry_code(&pairs).to_string();
    let import = entry
        .lines()
        .find(|line| line.ends_with(&format!(" from \"./{name}\";")))
        .unwrap_or_else(|| panic!("no import of {name}: {entry}"))
        .to_string();
    (provider.clone(), entry, import)
}

/// The binding of `import * as ns from …`.
fn namespace_of(import: &str) -> &str {
    import
        .strip_prefix("import * as ")
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or_else(|| panic!("not a namespace import: {import}"))
}

/// The minified `__toESM` runtime esbuild@0.25 writes before a bundled
/// CommonJS module: `d` is `__commonJS`, `b` is `__toESM`.
const MINIFIED_TO_ESM_RUNTIME: &str = r#"var i=Object.create;var t=Object.defineProperty;var l=Object.getOwnPropertyDescriptor;var m=Object.getOwnPropertyNames;var v=Object.getPrototypeOf,c=Object.prototype.hasOwnProperty;var d=(e,r)=>()=>(r||e((r={exports:{}}).exports,r),r.exports);var x=(e,r,u,o)=>{if(r&&typeof r=="object"||typeof r=="function")for(let n of m(r))!c.call(e,n)&&n!==u&&t(e,n,{get:()=>r[n],enumerable:!(o=l(r,n))||o.enumerable});return e};var b=(e,r,u)=>(u=e!=null?i(v(e)):{},x(r||!e||!e.__esModule?t(u,"default",{value:e,enumerable:!0}):u,e));"#;

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import dep
/// from "./dep.cjs"` and `body`) with the CommonJS `dep.cjs` given as
/// `factory`, the body of `__commonJS`'s callback.
fn minified_commonjs_import(factory: &str, body: &str) -> String {
    format!("{MINIFIED_TO_ESM_RUNTIME}var a=d({factory});var f=b(a());{body}")
}

#[test]
fn esm_import_of_a_commonjs_module_with_named_exports_reads_its_namespace() {
    // `dep.cjs`: `exports.value = 41`; `main.js`: `export function run() {
    // return dep.value + 1 }`. `__toESM` set `default` to the `exports`
    // object, which became the module's named exports: `dep.value` reads
    // `value` of the namespace, not of an absent default export.
    for bundle in [
        minified_commonjs_import(
            "p=>{p.value=41}",
            "function j(){return f.default.value+1}export{j as run};",
        ),
        // The same with `--format=iife`.
        format!(
            "(()=>{{{}}})();",
            minified_commonjs_import("p=>{p.value=41}", "function j(){return f.default.value+1}")
        ),
    ] {
        let (provider, entry, import) = commonjs_importer_outputs(&bundle);
        assert!(provider.contains("export const value = 41"), "{provider}");
        assert!(!entry.contains(".default"), "{entry}");
        assert!(import.starts_with("import { value } from"), "{entry}");
        assert!(entry.contains("return value + 1"), "{entry}");
    }
}

#[test]
fn esm_import_of_a_commonjs_module_with_named_exports_passed_on_reads_its_namespace() {
    // `dep.cjs`: `exports.value = 41; exports.label = "beta"`; `main.js`
    // passes `dep` to a function and reads `dep.value`. The namespace
    // stands for the `exports` object, as it does for a whole `require` of
    // such a module.
    let bundle = minified_commonjs_import(
        r#"l=>{l.value=41;l.label="beta"}"#,
        r#"function k(e){return Object.keys(e).join(",")+":"+e.label}function y(){return k(f.default)+":"+(f.default.value+1)}export{y as run};"#,
    );
    let (provider, entry, import) = commonjs_importer_outputs(&bundle);
    assert!(
        provider.contains("export const label = \"beta\""),
        "{provider}"
    );
    assert!(!entry.contains(".default"), "{entry}");
    let ns = namespace_of(&import);
    assert!(entry.contains(&format!("k({ns})")), "{entry}");
    assert!(entry.contains(&format!("{ns}.value + 1")), "{entry}");
}

#[test]
fn esm_import_of_a_commonjs_module_that_stays_commonjs_reads_its_default() {
    // `dep.cjs` replaces `module.exports` in a branch, so it stays
    // CommonJS. `__toESM` set the copy's `default` to `module.exports`,
    // which the default import is.
    let bundle = minified_commonjs_import(
        r#"(p,u)=>{p.value=41;typeof globalThis.alphaFlag=="string"&&(u.exports={value:0})}"#,
        "function j(){return f.default.value+1}export{j as run};",
    );
    let (provider, entry, import) = commonjs_importer_outputs(&bundle);
    assert!(provider.contains("exports.value = 41"), "{provider}");
    assert!(!provider.contains("export "), "{provider}");
    let local = import
        .strip_prefix("import ")
        .and_then(|rest| rest.split(" from").next())
        .expect("a default import");
    assert!(!local.contains(['{', '*', ',']), "{entry}");
    assert!(entry.contains(&format!("{local}.value + 1")), "{entry}");
}

#[test]
fn esm_import_of_a_commonjs_module_with_a_whole_value_reads_its_default_import() {
    // `dep.cjs`: `module.exports = { value: 41 }`.
    let bundle = minified_commonjs_import(
        "(g,p)=>{p.exports={value:41}}",
        "function h(){return f.default.value+1}export{h as run};",
    );
    let (provider, entry, import) = commonjs_importer_outputs(&bundle);
    assert!(provider.contains("export default {"), "{provider}");
    let local = import
        .strip_prefix("import ")
        .and_then(|rest| rest.split(" from").next())
        .expect("a default import");
    assert!(!local.contains(['{', '*', ',']), "{entry}");
    assert!(
        entry.contains(&format!("return {local}.value + 1")),
        "{entry}"
    );
}

#[test]
fn esm_import_of_a_commonjs_module_marked_es_module_keeps_its_default_and_names() {
    // `dep.cjs` marks itself `__esModule` with `exports.default = { value:
    // 41 }` and `exports.extra = 1`; `main.js` imports both. `__toESM`
    // copied the marked module as is, so `dep` is its `default`.
    let bundle = minified_commonjs_import(
        "a=>{a.__esModule=!0;a.default={value:41};a.extra=1}",
        "function j(){return f.default.value+f.extra}export{j as run};",
    );
    let (provider, entry, import) = commonjs_importer_outputs(&bundle);
    assert!(provider.contains("export const extra = 1"), "{provider}");
    let local = import
        .strip_prefix("import ")
        .and_then(|rest| rest.split(", { extra } from").next())
        .expect("a default and a named import");
    assert!(!local.contains(['{', '*', ' ']), "{entry}");
    assert!(entry.contains(&format!("{local}.value + extra")), "{entry}");
}

#[test]
fn esm_import_of_a_commonjs_module_written_through_stays_commonjs() {
    // `main.js` writes `dep.extra = 1` before reading `dep.value`. The
    // write lands on the `exports` object, which no ES module has, so the
    // module stays CommonJS, and the default import is its
    // `module.exports`.
    let bundle = minified_commonjs_import(
        "p=>{p.value=41}",
        "function j(){return f.default.extra=1,f.default.value+1}export{j as run};",
    );
    let pairs = expect_unpack(&bundle, "bundle.js");
    let (_, provider) = pairs
        .iter()
        .find(|(name, _)| name != "entry.js")
        .expect("the CommonJS module");
    assert!(provider.contains("exports.value = 41"), "{provider}");
    assert!(!provider.contains("export "), "{provider}");
    let entry = entry_code(&pairs);
    assert!(
        !entry.contains("* as") && !entry.contains(".default"),
        "{entry}"
    );
    assert!(entry.contains(".extra = 1"), "{entry}");
    assert!(entry.contains(".value + 1"), "{entry}");
}

/// A factory named `.cjs` that keeps its cached callable is a CommonJS file
/// in a strict bundle: `"use strict"`, the callable published on `exports`
/// before anything runs, then the callable itself.
fn assert_commonjs_callable(provider: &str, name: &str) {
    assert!(
        !provider.contains("export ") && !provider.contains("import "),
        "{provider}"
    );
    assert!(provider.starts_with("\"use strict\";\n"), "{provider}");
    let published = provider
        .find(&format!("exports.{name} = {name};"))
        .unwrap_or_else(|| panic!("{name} is not published: {provider}"));
    let declared = provider
        .find(&format!("function {name}()"))
        .unwrap_or_else(|| panic!("{name} is not declared: {provider}"));
    assert!(published < declared, "{provider}");
}

#[test]
fn commonjs_factory_required_inside_a_function_stays_lazy() {
    // esbuild@0.25 `--bundle --format=esm` of `export function run(n) {
    // return helper(n) + String(require("./alpha.cjs")) }`: the factory runs
    // at the first call of `run`, so it keeps its cached callable.
    let bundle = r#"var __getOwnPropNames = Object.getOwnPropertyNames;
var __commonJS = (cb, mod) => function __require() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};

// alpha.cjs
var require_alpha = __commonJS({
  "alpha.cjs"(exports, module) {
    var value;
    if (typeof window !== "undefined") value = window;
    else value = {};
    module.exports = value;
  }
});

// beta.js
function helper(x) {
  return x * 2;
}

// lazy.js
function run(n) {
  return helper(n) + String(require_alpha());
}
export {
  run
};
"#;
    let pairs = expect_unpack(bundle, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert_commonjs_callable(module_code(&pairs, "alpha.cjs"), "require_alpha");
    let entry = entry_code(&pairs);
    assert!(
        entry.contains(r#"import { require_alpha } from "./alpha.cjs";"#),
        "{entry}"
    );
    assert!(entry.contains("require_alpha()"), "{entry}");
}

#[test]
fn node_mode_to_esm_call_keeps_the_lazy_factory() {
    // esbuild@0.25 `--bundle --format=esm --platform=node` of `node.mjs`
    // importing `alpha.cjs` writes `__toESM(require_alpha(), 1)`. It sets
    // `default` to the whole module even when the module is marked
    // `__esModule`, which a namespace import does not, so UnEsm keeps the
    // call and the factory keeps its callable.
    let bundle = ESM_IMPORT_OF_COMMONJS
        .replace(
            "var import_alpha = __toESM(require_alpha());",
            "var import_alpha = __toESM(require_alpha(), 1);",
        )
        .replace("// main.js", "// node.mjs");
    let pairs = expect_unpack(&bundle, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert_commonjs_callable(module_code(&pairs, "alpha.cjs"), "require_alpha");
    let entry = entry_code(&pairs);
    assert!(entry.contains("require_alpha(), 1)"), "{entry}");
    assert!(!entry.contains("require(\""), "{entry}");
}

#[test]
fn commonjs_import_after_a_top_level_effect_stays_lazy() {
    // esbuild@0.25 `--bundle --format=esm --minify` of `import "./gamma.js";
    // import alpha from "./alpha.cjs"`, where `gamma.js` is
    // `globalThis.flag = 1;`. An import would run `alpha.cjs` before that
    // write, so the call stays where it is.
    let bundle = r#"var u=Object.create;var a=Object.defineProperty;var d=Object.getOwnPropertyDescriptor;var w=Object.getOwnPropertyNames;var g=Object.getPrototypeOf,m=Object.prototype.hasOwnProperty;var s=(r,o)=>()=>(o||r((o={exports:{}}).exports,o),o.exports);var h=(r,o,e,t)=>{if(o&&typeof o=="object"||typeof o=="function")for(let i of w(o))!m.call(r,i)&&i!==e&&a(r,i,{get:()=>o[i],enumerable:!(t=d(o,i))||t.enumerable});return r};var v=(r,o,e)=>(e=r!=null?u(g(r)):{},h(o||!r||!r.__esModule?a(e,"default",{value:r,enumerable:!0}):e,r));var l=s((b,f)=>{var n;typeof window<"u"?n=window:n={};f.exports=n});globalThis.flag=1;var p=v(l());function y(){return String(p.default)}export{y as run};"#;
    let pairs = expect_unpack(bundle, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    let provider = module_code(&pairs, "l.js");
    assert!(provider.contains("export function l()"), "{provider}");
    let entry = entry_code(&pairs);
    let write = entry.find("globalThis.flag = 1").expect(entry);
    let call = entry.find("l()").expect(entry);
    assert!(write < call, "{entry}");
}

#[test]
fn commonjs_import_after_harmless_statements_becomes_an_import() {
    // esbuild@0.25 `--bundle --minify`, formats esm and iife, of `import {
    // state } from "./delta.js"; import alpha from "./alpha.cjs"`, where
    // `delta.js` is `export const state = []; (function () {
    // state.push("ready"); })();`: an IIFE runs before the import.
    const IIFE_ESM: &str = r#"var d=Object.create;var a=Object.defineProperty;var l=Object.getOwnPropertyDescriptor;var m=Object.getOwnPropertyNames;var w=Object.getPrototypeOf,c=Object.prototype.hasOwnProperty;var h=(e,t)=>()=>(t||e((t={exports:{}}).exports,t),t.exports);var x=(e,t,n,p)=>{if(t&&typeof t=="object"||typeof t=="function")for(let o of m(t))!c.call(e,o)&&o!==n&&a(e,o,{get:()=>t[o],enumerable:!(p=l(t,o))||p.enumerable});return e};var g=(e,t,n)=>(n=e!=null?d(w(e)):{},x(t||!e||!e.__esModule?a(n,"default",{value:e,enumerable:!0}):n,e));var u=h((S,f)=>{var i;typeof window<"u"?i=window:i={};f.exports=i});var r=[];(function(){r.push("ready")})();var s=g(u());function j(){return String(s.default)+r.length}export{j as run};"#;
    const IIFE_IIFE: &str = r#"(()=>{var d=Object.create;var a=Object.defineProperty;var l=Object.getOwnPropertyDescriptor;var m=Object.getOwnPropertyNames;var w=Object.getPrototypeOf,c=Object.prototype.hasOwnProperty;var h=(e,t)=>()=>(t||e((t={exports:{}}).exports,t),t.exports);var x=(e,t,n,p)=>{if(t&&typeof t=="object"||typeof t=="function")for(let o of m(t))!c.call(e,o)&&o!==n&&a(e,o,{get:()=>t[o],enumerable:!(p=l(t,o))||p.enumerable});return e};var g=(e,t,n)=>(n=e!=null?d(w(e)):{},x(t||!e||!e.__esModule?a(n,"default",{value:e,enumerable:!0}):n,e));var u=h((S,f)=>{var i;typeof window<"u"?i=window:i={};f.exports=i});var r=[];(function(){r.push("ready")})();var s=g(u());function j(){return String(s.default)+r.length}})();"#;
    // The same of `import { helper } from "./beta.js"`, where `beta.js` is
    // `const table = { mode: "run" }; Object.freeze(table); export function
    // helper() { return table.mode }`.
    const FREEZE_ESM: &str = r#"var a=Object.create;var p=Object.defineProperty;var c=Object.getOwnPropertyDescriptor;var w=Object.getOwnPropertyNames;var h=Object.getPrototypeOf,s=Object.prototype.hasOwnProperty;var x=(r,e)=>()=>(e||r((e={exports:{}}).exports,e),e.exports);var b=(r,e,o,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let n of w(e))!s.call(r,n)&&n!==o&&p(r,n,{get:()=>e[n],enumerable:!(i=c(e,n))||i.enumerable});return r};var v=(r,e,o)=>(o=r!=null?a(h(r)):{},b(e||!r||!r.__esModule?p(o,"default",{value:r,enumerable:!0}):o,r));var l=x((y,d)=>{var t;typeof window<"u"?t=window:t={};d.exports=t});var f={mode:"run"};Object.freeze(f);function u(){return f.mode}var m=v(l());function O(){return String(m.default)+u()}export{O as run};"#;
    const FREEZE_IIFE: &str = r#"(()=>{var a=Object.create;var p=Object.defineProperty;var c=Object.getOwnPropertyDescriptor;var w=Object.getOwnPropertyNames;var h=Object.getPrototypeOf,s=Object.prototype.hasOwnProperty;var x=(r,e)=>()=>(e||r((e={exports:{}}).exports,e),e.exports);var b=(r,e,o,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let n of w(e))!s.call(r,n)&&n!==o&&p(r,n,{get:()=>e[n],enumerable:!(i=c(e,n))||i.enumerable});return r};var v=(r,e,o)=>(o=r!=null?a(h(r)):{},b(e||!r||!r.__esModule?p(o,"default",{value:r,enumerable:!0}):o,r));var l=x((y,d)=>{var t;typeof window<"u"?t=window:t={};d.exports=t});var f={mode:"run"};Object.freeze(f);function u(){return f.mode}var m=v(l());function O(){return String(m.default)+u()}})();"#;
    for (bundle, provider_name, statement) in [
        (IIFE_ESM, "u", "r.push(\"ready\")"),
        (IIFE_IIFE, "u", "r.push(\"ready\")"),
        (FREEZE_ESM, "l", "Object.freeze(f)"),
        (FREEZE_IIFE, "l", "Object.freeze(f)"),
    ] {
        let pairs = expect_unpack(bundle, "bundle.js");
        assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
        assert_eq!(pairs.len(), 2, "{pairs:#?}");
        let provider = module_code(&pairs, &format!("{provider_name}.js"));
        assert!(provider.contains("export default"), "{provider}");
        assert!(!provider.contains("export function"), "{provider}");
        let entry = entry_code(&pairs);
        assert!(
            entry.contains(&format!(
                "import {provider_name} from \"./{provider_name}.js\""
            )),
            "{entry}"
        );
        assert!(entry.contains(statement), "{entry}");
        assert!(!entry.contains("require("), "{entry}");
    }
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `import alpha from
/// "./alpha.cjs"; const helper = function (n) { return String(alpha) + n };
/// export function run(n) { return helper(n) }`: the minifier merges the
/// `__toESM` declaration with `helper`, which reads it.
const MERGED_ESM_IMPORT_OF_COMMONJS: &str = r#"var d=Object.create;var u=Object.defineProperty;var l=Object.getOwnPropertyDescriptor;var w=Object.getOwnPropertyNames;var c=Object.getPrototypeOf,s=Object.prototype.hasOwnProperty;var h=(n,e)=>()=>(e||n((e={exports:{}}).exports,e),e.exports);var m=(n,e,r,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let o of w(e))!s.call(n,o)&&o!==r&&u(n,o,{get:()=>e[o],enumerable:!(i=l(e,o))||i.enumerable});return n};var v=(n,e,r)=>(r=n!=null?d(c(n)):{},m(e||!n||!n.__esModule?u(r,"default",{value:n,enumerable:!0}):r,n));var p=h((y,f)=>{var t;typeof window<"u"?t=window:t={};f.exports=t});var a=v(p()),x=function(n){return String(a.default)+n};function S(n){return x(n)}export{S as run};"#;

/// [`MERGED_ESM_IMPORT_OF_COMMONJS`] with `--format=iife`.
const MERGED_IIFE_IMPORT_OF_COMMONJS: &str = r#"(()=>{var d=Object.create;var u=Object.defineProperty;var l=Object.getOwnPropertyDescriptor;var w=Object.getOwnPropertyNames;var c=Object.getPrototypeOf,s=Object.prototype.hasOwnProperty;var h=(n,e)=>()=>(e||n((e={exports:{}}).exports,e),e.exports);var m=(n,e,r,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let o of w(e))!s.call(n,o)&&o!==r&&u(n,o,{get:()=>e[o],enumerable:!(i=l(e,o))||i.enumerable});return n};var v=(n,e,r)=>(r=n!=null?d(c(n)):{},m(e||!n||!n.__esModule?u(r,"default",{value:n,enumerable:!0}):r,n));var p=h((y,f)=>{var t;typeof window<"u"?t=window:t={};f.exports=t});var a=v(p()),x=function(n){return String(a.default)+n};function S(n){return x(n)}})();"#;

#[test]
fn commonjs_import_merged_with_a_later_declaration_becomes_an_import() {
    for bundle in [
        MERGED_ESM_IMPORT_OF_COMMONJS,
        MERGED_IIFE_IMPORT_OF_COMMONJS,
    ] {
        let (_, provider, entry) = commonjs_import_outputs(bundle);
        assert!(provider.contains("export default"), "{provider}");
        assert!(!provider.contains("export function"), "{provider}");
        for leftover in ["__esModule", "getOwnPropertyNames", "require", ".default"] {
            assert!(!entry.contains(leftover), "{leftover}:\n{entry}");
        }
        assert!(entry.contains(r#"import p from "./p.js""#), "{entry}");
        assert!(entry.contains("String(p)"), "{entry}");
    }
}

#[test]
fn commonjs_imports_merged_into_one_declaration_become_imports() {
    // esbuild@0.25 `--bundle --format=esm --minify` of `import alpha from
    // "./alpha.cjs"; import beta from "./beta.cjs"; const helper = function
    // (n) { return String(alpha) + beta.value + n }`: both `__toESM` calls
    // share one declaration with `helper`.
    let bundle = r#"var w=Object.create;var u=Object.defineProperty;var c=Object.getOwnPropertyDescriptor;var x=Object.getOwnPropertyNames;var h=Object.getPrototypeOf,b=Object.prototype.hasOwnProperty;var p=(e,r)=>()=>(r||e((r={exports:{}}).exports,r),r.exports);var g=(e,r,n,i)=>{if(r&&typeof r=="object"||typeof r=="function")for(let o of x(r))!b.call(e,o)&&o!==n&&u(e,o,{get:()=>r[o],enumerable:!(i=c(r,o))||i.enumerable});return e};var a=(e,r,n)=>(n=e!=null?w(h(e)):{},g(r||!e||!e.__esModule?u(n,"default",{value:e,enumerable:!0}):n,e));var l=p((j,f)=>{var t;typeof window<"u"?t=window:t={};f.exports=t});var m=p((k,d)=>{d.exports={value:2}});var s=a(l()),v=a(m()),y=function(e){return String(s.default)+v.default.value+e};function q(e){return y(e)}export{q as run};"#;
    let pairs = expect_unpack(bundle, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert_eq!(pairs.len(), 3, "{pairs:#?}");
    for name in ["l.js", "m.js"] {
        let provider = module_code(&pairs, name);
        assert!(provider.contains("export default"), "{provider}");
        assert!(!provider.contains("export function"), "{provider}");
    }
    let entry = entry_code(&pairs);
    assert!(entry.contains(r#"import l from "./l.js""#), "{entry}");
    assert!(entry.contains(r#"import m from "./m.js""#), "{entry}");
    for leftover in ["__esModule", "getOwnPropertyNames", "require", ".default"] {
        assert!(!entry.contains(leftover), "{leftover}:\n{entry}");
    }
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `import { state } from
/// "./delta.js"; import alpha from "./alpha.cjs"; const helper = function (n)
/// { return String(alpha) + n + state.length }`, where `delta.js` is `export
/// const state = (globalThis.flag = 1, [])`, then terser@5 `--module -c
/// defaults=false,join_vars=true`, which joins every top-level declaration
/// up to the first function, runtime helpers and the factory included.
const JOINED_IMPORT_AFTER_A_GLOBAL_WRITE: &str = r#"var u=Object.create,a=Object.defineProperty,c=Object.getOwnPropertyDescriptor,d=Object.getOwnPropertyNames,g=Object.getPrototypeOf,h=Object.prototype.hasOwnProperty,m=(t,e)=>()=>(e||t((e={exports:{}}).exports,e),e.exports),w=(t,e,n,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let o of d(e))!h.call(t,o)&&o!==n&&a(t,o,{get:()=>e[o],enumerable:!(i=c(e,o))||i.enumerable});return t},x=(t,e,n)=>(n=t!=null?u(g(t)):{},w(e||!t||!t.__esModule?a(n,"default",{value:t,enumerable:!0}):n,t)),p=m((S,l)=>{var r;typeof window<"u"?r=window:r={};l.exports=r}),f=(globalThis.flag=1,[]),s=x(p()),v=function(t){return String(s.default)+t+f.length};function j(t){return v(t)}export{j as run};"#;

#[test]
fn commonjs_import_joined_with_harmless_declarations_becomes_an_import() {
    // [`JOINED_IMPORT_AFTER_A_GLOBAL_WRITE`] where `delta.js` is `export
    // const state = []`: the declarators before the call are the runtime
    // helpers, the factory, and `[]`.
    let bundle = r#"var l=Object.create,p=Object.defineProperty,c=Object.getOwnPropertyDescriptor,d=Object.getOwnPropertyNames,m=Object.getPrototypeOf,w=Object.prototype.hasOwnProperty,h=(t,e)=>()=>(e||t((e={exports:{}}).exports,e),e.exports),x=(t,e,n,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let r of d(e))!w.call(t,r)&&r!==n&&p(t,r,{get:()=>e[r],enumerable:!(i=c(e,r))||i.enumerable});return t},g=(t,e,n)=>(n=t!=null?l(m(t)):{},x(e||!t||!t.__esModule?p(n,"default",{value:t,enumerable:!0}):n,t)),a=h((b,u)=>{var o;typeof window<"u"?o=window:o={};u.exports=o}),f=[],s=g(a()),v=function(t){return String(s.default)+t+f.length};function k(t){return v(t)}export{k as run};"#;
    let pairs = expect_unpack(bundle, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert_eq!(pairs.len(), 2, "{pairs:#?}");
    let provider = module_code(&pairs, "a.js");
    assert!(provider.contains("export default"), "{provider}");
    assert!(!provider.contains("export function"), "{provider}");
    let entry = entry_code(&pairs);
    assert!(entry.contains(r#"import a from "./a.js""#), "{entry}");
    for leftover in ["__esModule", "getOwnPropertyNames", "require", ".default"] {
        assert!(!entry.contains(leftover), "{leftover}:\n{entry}");
    }
}

#[test]
fn commonjs_import_joined_after_a_barrier_declarator_stays_lazy() {
    // The declarator before the call writes a global: an import would run
    // `alpha.cjs` before that write.
    let pairs = expect_unpack(JOINED_IMPORT_AFTER_A_GLOBAL_WRITE, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    let provider = module_code(&pairs, "p.js");
    assert!(provider.contains("export function p()"), "{provider}");
    let entry = entry_code(&pairs);
    let write = entry.find("globalThis.flag = 1").expect(entry);
    let call = entry.find("p()").expect(entry);
    assert!(write < call, "{entry}");
    assert!(!entry.contains("require("), "{entry}");
}

#[test]
fn commonjs_import_joined_after_a_bundle_function_call_in_a_sequence_prefix_becomes_an_import() {
    // esbuild@0.25 `--bundle --format=esm --minify` of `import { state } from
    // "./delta.js"; import alpha from "./alpha.cjs"`, where `delta.js` is
    // `import { helper } from "./gamma.js"; export const state = (helper(1),
    // [])`, then terser@5 `--module -c defaults=false,join_vars=true`. The
    // declarator before the call becomes `helper(1);` and a declaration;
    // `helper` is a function the bundle declares, so its call hoists past as
    // a local helper's call does (`import_hoisting_eagerness`).
    let bundle = r#"var s=Object.create,p=Object.defineProperty,c=Object.getOwnPropertyDescriptor,d=Object.getOwnPropertyNames,h=Object.getPrototypeOf,w=Object.prototype.hasOwnProperty,x=(t,e)=>()=>(e||t((e={exports:{}}).exports,e),e.exports),v=(t,e,r,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let n of d(e))!w.call(t,n)&&n!==r&&p(t,n,{get:()=>e[n],enumerable:!(i=c(e,n))||i.enumerable});return t},g=(t,e,r)=>(r=t!=null?s(h(t)):{},v(e||!t||!t.__esModule?p(r,"default",{value:t,enumerable:!0}):r,t)),l=x((q,a)=>{var o;typeof window<"u"?o=window:o={};a.exports=o});function u(t){return t*2}var f=(u(1),[]),m=g(l()),y=function(t){return String(m.default)+t+f.length};function A(t){return y(t)}export{A as run};"#;
    let pairs = expect_unpack(bundle, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert!(!keeps_a_cached_callable(&pairs), "{pairs:#?}");
    let entry = entry_code(&pairs);
    assert!(entry.contains("from \"./l.js\""), "{entry}");
    assert!(entry.contains("u(1)"), "{entry}");
    assert!(!entry.contains("require"), "{entry}");
}

#[test]
fn commonjs_import_after_a_call_into_a_split_module_becomes_an_import() {
    // esbuild@0.25 `--bundle --format=esm --minify` of `import { gamma } from
    // "./epsilon.js"; import alpha from "./alpha.cjs"`, where `epsilon.js` is
    // `import { helper } from "./gamma.js"; import * as gamma from
    // "./gamma.js"; helper(1); export { gamma };`. In the bundle `i(1)` calls
    // a function the bundle declares; unpack moves `i` into `m.js` and keeps
    // the call in the entry, where it calls an import. The call hoists past
    // as a local helper's call does (`import_hoisting_eagerness`), so the
    // factory becomes a module and its declaration an import.
    let bundle = r#"var g=Object.create;var p=Object.defineProperty;var s=Object.getOwnPropertyDescriptor;var d=Object.getOwnPropertyNames;var h=Object.getPrototypeOf,w=Object.prototype.hasOwnProperty;var x=(r,o)=>()=>(o||r((o={exports:{}}).exports,o),o.exports),c=(r,o)=>{for(var e in o)p(r,e,{get:o[e],enumerable:!0})},v=(r,o,e,a)=>{if(o&&typeof o=="object"||typeof o=="function")for(let t of d(o))!w.call(r,t)&&t!==e&&p(r,t,{get:()=>o[t],enumerable:!(a=s(o,t))||a.enumerable});return r};var y=(r,o,e)=>(e=r!=null?g(h(r)):{},v(o||!r||!r.__esModule?p(e,"default",{value:r,enumerable:!0}):e,r));var l=x((q,f)=>{var n;typeof window<"u"?n=window:n={};f.exports=n});var m={};c(m,{helper:()=>i});function i(r){return r*2}console.log(m);i(1);var u=y(l());function A(){return String(u.default)+m.helper(2)}export{A as run};"#;
    let pairs = expect_unpack(bundle, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert!(!keeps_a_cached_callable(&pairs), "{pairs:#?}");
    let split = module_code(&pairs, "m.js");
    assert!(split.contains("export function i("), "{split}");
    let entry = entry_code(&pairs);
    assert!(entry.contains("import { i } from \"./m.js\""), "{entry}");
    assert!(entry.contains("from \"./l.js\""), "{entry}");
    assert!(entry.contains("i(1)"), "{entry}");
    assert!(!entry.contains("require"), "{entry}");
}

#[test]
fn commonjs_factory_imported_by_two_modules_becomes_one_module() {
    // Only the first of two calls runs the factory, and Node's module cache
    // returns the same `module.exports` to the second `require`, as the
    // factory's cache does: both declarations import the one module, and
    // UnEsm merges the two imports of it.
    let bundle = ESM_IMPORT_OF_COMMONJS
        .replace(
            "// beta.js\n",
            "// other.js\nvar import_alpha2 = __toESM(require_alpha());\n\n// beta.js\n",
        )
        .replace(
            "String(import_alpha.default)",
            "String(import_alpha.default) + String(import_alpha2.default)",
        );
    let pairs = expect_unpack(&bundle, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    let provider = module_code(&pairs, "alpha.cjs");
    assert!(!provider.contains("require_alpha"), "{provider}");
    assert!(provider.contains("module.exports = value"), "{provider}");
    let entry = entry_code(&pairs);
    assert!(!entry.contains("require"), "{entry}");
    assert_eq!(entry.matches("from \"./alpha.cjs\"").count(), 1, "{entry}");
    assert!(
        entry.contains("String(import_alpha) + String(import_alpha)"),
        "{entry}"
    );
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import head
/// from "./head.cjs"; import leaf from "./leaf.cjs"; export function run()
/// { return head.label + "|" + leaf.label }`), where `head.cjs` requires
/// `tail.cjs` and `tail.cjs` requires `leaf.cjs` at their top level.
const COMMONJS_REQUIRE_CHAIN: &str = r#"var q=Object.create;var i=Object.defineProperty;var s=Object.getOwnPropertyDescriptor;var x=Object.getOwnPropertyNames;var g=Object.getPrototypeOf,j=Object.prototype.hasOwnProperty;var t=(e,l)=>()=>(l||e((l={exports:{}}).exports,l),l.exports);var k=(e,l,a,b)=>{if(l&&typeof l=="object"||typeof l=="function")for(let r of x(l))!j.call(e,r)&&r!==a&&i(e,r,{get:()=>l[r],enumerable:!(b=s(l,r))||b.enumerable});return e};var f=(e,l,a)=>(a=e!=null?q(g(e)):{},k(l||!e||!e.__esModule?i(a,"default",{value:e,enumerable:!0}):a,e));var o=t(n=>{n.label="leaf"});var m=t(u=>{var v=o();u.label="tail:"+v.label});var p=t(c=>{var w=m();c.label="head:"+w.label});var d=f(p()),h=f(o());function C(){return d.default.label+"|"+h.default.label}export{C as run};"#;

/// Whether some output keeps a factory's cached callable.
fn keeps_a_cached_callable(pairs: &[(String, String)]) -> bool {
    pairs.iter().any(|(_, code)| code.contains("__wakaru_"))
}

#[test]
fn commonjs_factories_that_require_each_other_become_modules() {
    // Every call of the three factories sits in another one's body or is
    // a declaration that becomes an import: each becomes a module, each
    // declaration an import, and each call a `require` the modules convert
    // to imports.
    let pairs = expect_unpack(COMMONJS_REQUIRE_CHAIN, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert!(!keeps_a_cached_callable(&pairs), "{pairs:#?}");
    assert!(
        pairs.iter().all(|(_, code)| !code.contains("require")),
        "{pairs:#?}"
    );
    let entry = entry_code(&pairs);
    assert!(entry.contains("return `${label}|${label_1}`"), "{entry}");
}

#[test]
fn commonjs_import_declarations_become_namespace_imports_in_unpack() {
    // Unpack writes each import itself, so the entry it emits imports both
    // modules and keeps neither `__toESM` nor the helpers only it used.
    let pairs = expect_unpack_raw(COMMONJS_REQUIRE_CHAIN);
    let entry = entry_code(&pairs);
    assert_eq!(entry.matches("import * as ").count(), 2, "{entry}");
    for gone in [
        "__esModule",
        "Object.create",
        "getOwnPropertyNames",
        "require",
    ] {
        assert!(!entry.contains(gone), "{gone}: {entry}");
    }
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.mjs` (`import
/// alpha from "./alpha.cjs"; import { fromBeta } from "./other.js"; export
/// function run() { return alpha.tag + ":" + fromBeta() }`), where
/// `other.js` imports `beta.cjs` and exports `fromBeta = () => beta.tag`.
/// An `.mjs` importer calls `__toESM` in its `isNodeMode` form.
const NODE_MODE_AND_PLAIN_COMMONJS_IMPORTS: &str = r#"var l=Object.create;var e=Object.defineProperty;var x=Object.getOwnPropertyDescriptor;var B=Object.getOwnPropertyNames;var s=Object.getPrototypeOf,d=Object.prototype.hasOwnProperty;var p=(r,t)=>()=>(t||r((t={exports:{}}).exports,t),t.exports);var j=(r,t,a,m)=>{if(t&&typeof t=="object"||typeof t=="function")for(let o of B(t))!d.call(r,o)&&o!==a&&e(r,o,{get:()=>t[o],enumerable:!(m=x(t,o))||m.enumerable});return r};var f=(r,t,a)=>(a=r!=null?l(s(r)):{},j(t||!r||!r.__esModule?e(a,"default",{value:r,enumerable:!0}):a,r));var g=p(n=>{n.tag="alpha"});var u=p(i=>{i.tag="beta"});var h=f(g(),1);var b=f(u()),c=()=>b.default.tag;function z(){return h.default.tag+":"+c()}export{z as run};"#;

#[test]
fn to_esm_helper_still_called_stays_when_a_declaration_becomes_an_import() {
    // The `isNodeMode` declaration keeps `alpha`'s cached callable and its
    // `__toESM` call; `beta`'s becomes an import.
    let pairs = expect_unpack_raw(NODE_MODE_AND_PLAIN_COMMONJS_IMPORTS);
    let entry = entry_code(&pairs);
    assert_eq!(entry.matches("import * as ").count(), 1, "{entry}");
    assert!(entry.contains("__esModule"), "{entry}");
    let pairs = expect_unpack(NODE_MODE_AND_PLAIN_COMMONJS_IMPORTS, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert!(keeps_a_cached_callable(&pairs), "{pairs:#?}");
    let entry = entry_code(&pairs);
    assert!(!entry.contains("require"), "{entry}");
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js`, which calls
/// `first` of `alpha.js`, `second` of `beta.js`, and `bump` of the
/// CommonJS `bumper.cjs`. `alpha.js` and `beta.js` each import the
/// CommonJS `counter.cjs` (`let count = 0; exports.next = function () {
/// count += 1; return count; }`), which `bumper.cjs` requires too.
const COMMONJS_SHARED_BY_THREE_IMPORTERS: &str = r#"var a=Object.create;var m=Object.defineProperty;var g=Object.getOwnPropertyDescriptor;var h=Object.getOwnPropertyNames;var k=Object.getPrototypeOf,v=Object.prototype.hasOwnProperty;var c=(t,r)=>()=>(r||t((r={exports:{}}).exports,r),r.exports);var w=(t,r,n,i)=>{if(r&&typeof r=="object"||typeof r=="function")for(let o of h(r))!v.call(t,o)&&o!==n&&m(t,o,{get:()=>r[o],enumerable:!(i=g(r,o))||i.enumerable});return t};var u=(t,r,n)=>(n=t!=null?a(k(t)):{},w(r||!t||!t.__esModule?m(n,"default",{value:t,enumerable:!0}):n,t));var e=c(p=>{var f=0;p.next=function(){return f+=1,f}});var l=c(j=>{var y=e();j.bump=function(){return y.next()}});var x=u(e());function s(){return x.default.next()}var b=u(e());function d(){return b.default.next()}var q=u(l());function G(){return[s(),d(),q.default.bump()].join(",")}export{G as run};"#;

#[test]
fn commonjs_factory_imported_by_es_modules_and_required_by_commonjs_becomes_one_module() {
    // Node's module cache gives each importer the one `module.exports`, as
    // the factory's cache did, so the counter keeps one count.
    let pairs = expect_unpack(COMMONJS_SHARED_BY_THREE_IMPORTERS, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert!(!keeps_a_cached_callable(&pairs), "{pairs:#?}");
    let counter = module_code(&pairs, "e.js");
    assert!(counter.contains("export const next"), "{counter}");
    let bumper = module_code(&pairs, "l.js");
    assert!(
        bumper.contains("import { next } from \"./e.js\""),
        "{bumper}"
    );
    let entry = entry_code(&pairs);
    assert_eq!(entry.matches("from \"./e.js\"").count(), 1, "{entry}");
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import
/// left from "./left.cjs"; export function run() { return left.seen + ":" +
/// left.after }`), where `left.cjs` sets `exports.before`, requires
/// `right.cjs`, then sets `exports.after`, and `right.cjs` requires
/// `left.cjs` back and reads its partial exports
/// (`JSON.stringify(left)`).
const COMMONJS_REQUIRE_CYCLE: &str = r#"var l=Object.create;var u=Object.defineProperty;var m=Object.getOwnPropertyDescriptor;var p=Object.getOwnPropertyNames;var q=Object.getPrototypeOf,b=Object.prototype.hasOwnProperty;var c=(r,e)=>()=>(e||r((e={exports:{}}).exports,e),e.exports);var h=(r,e,t,s)=>{if(e&&typeof e=="object"||typeof e=="function")for(let n of p(e))!b.call(r,n)&&n!==t&&u(r,n,{get:()=>e[n],enumerable:!(s=m(e,n))||s.enumerable});return r};var x=(r,e,t)=>(t=r!=null?l(q(r)):{},h(e||!r||!r.__esModule?u(t,"default",{value:r,enumerable:!0}):t,r));var g=c(a=>{var y=i();a.seen=JSON.stringify(y)});var i=c(f=>{f.before=1;var J=g();f.after=2;f.seen=J.seen});var o=x(i());function d(){return o.default.seen+":"+o.default.after}export{d as run};"#;

#[test]
fn commonjs_factories_on_a_require_cycle_keep_their_callables() {
    // As ES modules, `right` would read `left`'s bindings before they are
    // initialized; the cached callables keep the partial exports.
    let pairs = expect_unpack(COMMONJS_REQUIRE_CYCLE, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    for name in ["g.js", "i.js"] {
        let code = module_code(&pairs, name);
        assert!(code.contains("let __wakaru_"), "{code}");
    }
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import
/// outer from "./outer.cjs"`, calling `outer.load()` in `run`), where
/// `outer.cjs` is `exports.load = function () { return
/// require("./lazy.cjs").value; }` and `lazy.cjs` counts its loads in a
/// global.
const COMMONJS_REQUIRE_IN_A_FUNCTION: &str = r#"var f=Object.create;var s=Object.defineProperty;var g=Object.getOwnPropertyDescriptor;var h=Object.getOwnPropertyNames;var y=Object.getPrototypeOf,z=Object.prototype.hasOwnProperty;var u=(o,a)=>()=>(a||o((a={exports:{}}).exports,a),a.exports);var L=(o,a,l,e)=>{if(a&&typeof a=="object"||typeof a=="function")for(let r of h(a))!z.call(o,r)&&r!==l&&s(o,r,{get:()=>a[r],enumerable:!(e=g(a,r))||e.enumerable});return o};var T=(o,a,l)=>(l=o!=null?f(y(o)):{},L(a||!o||!o.__esModule?s(l,"default",{value:o,enumerable:!0}):l,o));var n=u(i=>{globalThis.lazyLoads=(globalThis.lazyLoads||0)+1;i.value=7});var b=u(t=>{t.load=function(){return n().value}});var d=T(b());function v(){return(globalThis.lazyLoads||0)+":"+d.default.load()+":"+globalThis.lazyLoads}export{v as run};"#;

#[test]
fn commonjs_factory_required_in_a_commonjs_function_stays_a_lazy_require() {
    // A `require` in a function of a CommonJS module still runs at the call.
    let pairs = expect_unpack(COMMONJS_REQUIRE_IN_A_FUNCTION, "bundle.js");
    assert!(!keeps_a_cached_callable(&pairs), "{pairs:#?}");
    let outer = module_code(&pairs, "b.js");
    assert!(
        outer.contains("return require(\"./n.js\").value;"),
        "{outer}"
    );
    let lazy = module_code(&pairs, "n.js");
    assert!(lazy.contains("export const value = 7"), "{lazy}");
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import mid
/// from "./mid.cjs"; export function run() { const late =
/// require("./leaf.cjs"); return mid.label + "|" + late.label; }`), where
/// `mid.cjs` requires `leaf.cjs` at its top level.
const COMMONJS_REQUIRED_IN_AN_ES_FUNCTION: &str = r#"var c=Object.create;var n=Object.defineProperty;var d=Object.getOwnPropertyDescriptor;var p=Object.getOwnPropertyNames;var q=Object.getPrototypeOf,s=Object.prototype.hasOwnProperty;var o=(e,l)=>()=>(l||e((l={exports:{}}).exports,l),l.exports);var x=(e,l,r,i)=>{if(l&&typeof l=="object"||typeof l=="function")for(let a of p(l))!s.call(e,a)&&a!==r&&n(e,a,{get:()=>l[a],enumerable:!(i=d(l,a))||i.enumerable});return e};var g=(e,l,r)=>(r=e!=null?c(q(e)):{},x(l||!e||!e.__esModule?n(r,"default",{value:e,enumerable:!0}):r,e));var t=o(b=>{b.label="leaf"});var f=o(u=>{var h=t();u.label="mid:"+h.label});var m=g(f());function w(){let e=t();return m.default.label+"|"+e.label}export{w as run};"#;

#[test]
fn commonjs_factory_called_in_an_es_function_keeps_its_requirers_callable() {
    // The call in `run` cannot become a `require` in an ES module, so
    // `leaf.cjs` keeps its callable, and `mid.cjs`, which calls it, too.
    let pairs = expect_unpack(COMMONJS_REQUIRED_IN_AN_ES_FUNCTION, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    for name in ["f.js", "t.js"] {
        let code = module_code(&pairs, name);
        assert!(code.contains("let __wakaru_"), "{code}");
    }
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import dep
/// from "./dep.cjs"`, and `await import("./late.js")` in `run`), where
/// `late.js` imports `dep.cjs` too, so its `__toESM(require_dep())` runs
/// in the `__esm` initializer of `late.js`.
const COMMONJS_IMPORTED_BY_A_LAZY_ES_MODULE: &str = r#"var b=Object.create;var n=Object.defineProperty;var d=Object.getOwnPropertyDescriptor;var g=Object.getOwnPropertyNames;var s=Object.getPrototypeOf,x=Object.prototype.hasOwnProperty;var w=(t,e)=>()=>(t&&(e=t(t=0)),e);var y=(t,e)=>()=>(e||t((e={exports:{}}).exports,e),e.exports),h=(t,e)=>{for(var r in e)n(t,r,{get:e[r],enumerable:!0})},j=(t,e,r,a)=>{if(e&&typeof e=="object"||typeof e=="function")for(let o of g(e))!x.call(t,o)&&o!==r&&n(t,o,{get:()=>e[o],enumerable:!(a=d(e,o))||a.enumerable});return t};var l=(t,e,r)=>(r=t!=null?b(s(t)):{},j(e||!t||!t.__esModule?n(r,"default",{value:t,enumerable:!0}):r,t));var p=y(i=>{i.label="dep"});var u={};h(u,{get:()=>k});function k(){return m.default.label}var m,c=w(()=>{m=l(p())});var f=l(p());async function z(){let t=await Promise.resolve().then(()=>(c(),u));return f.default.label+"|"+t.get()}export{z as run};"#;

#[test]
fn commonjs_factory_called_in_an_esm_initializer_keeps_its_callable() {
    // The initializer is a function of an ES module: its call cannot become
    // a `require`.
    let pairs = expect_unpack(COMMONJS_IMPORTED_BY_A_LAZY_ES_MODULE, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    let dep = module_code(&pairs, "p.js");
    assert!(dep.contains("let __wakaru_p_cache"), "{dep}");
}

#[test]
fn helper_a_lazy_module_shares_with_the_entry_stays_in_the_entry() {
    // `late.js` exports only `get`, the namespace its `import()` returns,
    // so it cannot export `__toESM` to the entry. The helper stays in the
    // entry, and `late.js` imports it from there: `import()` runs it after
    // the entry finished evaluating.
    let pairs = expect_unpack(COMMONJS_IMPORTED_BY_A_LAZY_ES_MODULE, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    let late = module_code(&pairs, "c.js");
    assert!(late.contains("import { l } from \"./entry.js\""), "{late}");
    assert!(!late.contains("const l ="), "{late}");
    let entry = entry_code(&pairs);
    assert!(entry.contains("const l = "), "{entry}");
    assert!(!entry.contains("from \"./c.js\""), "{entry}");
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import dep
/// from "./dep_c.js"`, and `await import()` of `late.js` and `other.js` in
/// `run`), where `late.js` and `other.js` each import the CommonJS
/// `dep_c.js` (`exports.label = "dep"`) too.
const COMMONJS_IMPORTED_BY_TWO_LAZY_ES_MODULES: &str = r#"var g=Object.create;var p=Object.defineProperty;var w=Object.getOwnPropertyDescriptor;var y=Object.getOwnPropertyNames;var j=Object.getPrototypeOf,k=Object.prototype.hasOwnProperty;var l=(r,t)=>()=>(r&&(t=r(r=0)),t);var q=(r,t)=>()=>(t||r((t={exports:{}}).exports,t),t.exports),m=(r,t)=>{for(var e in t)p(r,e,{get:t[e],enumerable:!0})},v=(r,t,e,i)=>{if(t&&typeof t=="object"||typeof t=="function")for(let o of y(t))!k.call(r,o)&&o!==e&&p(r,o,{get:()=>t[o],enumerable:!(i=w(t,o))||i.enumerable});return r};var a=(r,t,e)=>(e=r!=null?g(j(r)):{},v(t||!r||!r.__esModule?p(e,"default",{value:r,enumerable:!0}):e,r));var n=q(u=>{u.label="dep"});var f={};m(f,{get:()=>z});function z(){return c.default.label}var c,b=l(()=>{c=a(n())});var h={};m(h,{other:()=>A});function A(){return"other:"+d.default.label}var d,s=l(()=>{d=a(n())});var x=a(n());async function D(){let r=await Promise.resolve().then(()=>(b(),f)),t=await Promise.resolve().then(()=>(s(),h));return x.default.label+"|"+r.get()+"|"+t.other()}export{D as run};"#;

#[test]
fn helper_two_lazy_modules_share_with_the_entry_stays_in_the_entry() {
    // Neither lazy module can export `__toESM`; both import the entry's.
    let pairs = expect_unpack(COMMONJS_IMPORTED_BY_TWO_LAZY_ES_MODULES, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    for name in ["b.js", "s.js"] {
        let code = module_code(&pairs, name);
        assert!(code.contains("import { a } from \"./entry.js\""), "{code}");
        assert!(!code.contains("export {"), "{code}");
    }
    let entry = entry_code(&pairs);
    assert!(entry.contains("const a = "), "{entry}");
}

/// esbuild@0.25 `--bundle --format=iife --minify` of an entry that prints
/// `run()` of `main.js`. `main.js` imports the CommonJS `dep2_c.js`
/// (`module.exports = function (x) { … }`) and loads `late.js` and
/// `other.js` with `await import()`; `late.js` imports `dep_c.js` and
/// `dep2_c.js`, and `other.js` imports them too, one by a named import.
const COMMONJS_HELPERS_SHARED_BY_LAZY_MODULES_IIFE: &str = r#"(()=>{var q=Object.create;var a=Object.defineProperty;var v=Object.getOwnPropertyDescriptor;var z=Object.getOwnPropertyNames;var A=Object.getPrototypeOf,B=Object.prototype.hasOwnProperty;var f=(t,o)=>()=>(t&&(o=t(t=0)),o);var l=(t,o)=>()=>(o||t((o={exports:{}}).exports,o),o.exports),g=(t,o)=>{for(var r in o)a(t,r,{get:o[r],enumerable:!0})},C=(t,o,r,c)=>{if(o&&typeof o=="object"||typeof o=="function")for(let n of z(o))!B.call(t,n)&&n!==r&&a(t,n,{get:()=>o[n],enumerable:!(c=v(o,n))||c.enumerable});return t};var e=(t,o,r)=>(r=t!=null?q(A(t)):{},C(o||!t||!t.__esModule?a(r,"default",{value:t,enumerable:!0}):r,t));var m=l((G,s)=>{s.exports=function(o){return"<"+o+">"}});var p=l(i=>{i.label="dep";i.count=2});var x={};g(x,{get:()=>D});function D(){return(0,b.default)(u.default.label+u.default.count)}var u,b,h=f(()=>{u=e(p()),b=e(m())});var k={};g(k,{other:()=>E});function E(){return(0,d.default)("o"+w.label)}var d,w,y=f(()=>{d=e(m()),w=e(p())});var T=e(m());async function j(){let t=await Promise.resolve().then(()=>(h(),x)),o=await Promise.resolve().then(()=>(y(),k));return(0,T.default)("m")+"|"+t.get()+"|"+o.other()}j().then(t=>console.log(t));})();"#;

#[test]
fn helpers_lazy_modules_share_with_an_iife_entry_stay_in_the_entry() {
    // `__toESM` and the `__copyProps` and `Object` aliases it reads stay in
    // the entry beside `__commonJS` and `__export`; each lazy module imports
    // `__toESM` alone.
    let pairs = expect_unpack(COMMONJS_HELPERS_SHARED_BY_LAZY_MODULES_IIFE, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    for name in ["h.js", "y.js"] {
        let code = module_code(&pairs, name);
        assert!(code.contains("import { e } from \"./entry.js\""), "{code}");
        assert!(!code.contains("const C ="), "{code}");
    }
    let entry = entry_code(&pairs);
    assert!(entry.contains("const C = "), "{entry}");
    assert!(entry.contains("const e = "), "{entry}");
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js`, which loads
/// `late.js` with `await import()` in `run` and imports nothing else;
/// `late.js` imports the CommonJS `dep_c.js` (`exports.label = "dep"`).
const COMMONJS_IMPORTED_ONLY_BY_A_LAZY_ES_MODULE: &str = r#"var m=Object.create;var a=Object.defineProperty;var f=Object.getOwnPropertyDescriptor;var b=Object.getOwnPropertyNames;var d=Object.getPrototypeOf,g=Object.prototype.hasOwnProperty;var s=(t,e)=>()=>(t&&(e=t(t=0)),e);var x=(t,e)=>()=>(e||t((e={exports:{}}).exports,e),e.exports),w=(t,e)=>{for(var n in e)a(t,n,{get:e[n],enumerable:!0})},y=(t,e,n,o)=>{if(e&&typeof e=="object"||typeof e=="function")for(let r of b(e))!g.call(t,r)&&r!==n&&a(t,r,{get:()=>e[r],enumerable:!(o=f(e,r))||o.enumerable});return t};var h=(t,e,n)=>(n=t!=null?m(d(t)):{},y(e||!t||!t.__esModule?a(n,"default",{value:t,enumerable:!0}):n,t));var l=x(i=>{i.label="dep"});var u={};w(u,{get:()=>j});function j(){return p.default.label}var p,c=s(()=>{p=h(l())});async function v(){return"main|"+(await Promise.resolve().then(()=>(c(),u))).get()}export{v as run};"#;

#[test]
fn helper_only_a_lazy_module_reads_moves_into_it() {
    // Nothing outside `late.js` reads `__toESM`: `__export` beside
    // `__copyProps` reads the `Object` aliases, but it is dropped.
    let pairs = expect_unpack(COMMONJS_IMPORTED_ONLY_BY_A_LAZY_ES_MODULE, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    let late = module_code(&pairs, "c.js");
    assert!(late.contains("const h = "), "{late}");
    assert!(late.contains("const y = "), "{late}");
    assert!(!late.contains("./entry.js"), "{late}");
    let entry = entry_code(&pairs);
    assert!(!entry.contains("export {"), "{entry}");
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import {
/// shared } from "./shared.js"`, and `await import("./late.js")` in `run`).
/// `late.js` imports `shared.js` too, so `shared.js` is an `__esm`
/// initializer; `shared.js` and `late.js` each import the CommonJS
/// `dep_c.js`.
const COMMONJS_IMPORTED_BY_A_LAZY_AND_AN_EAGER_ES_MODULE: &str = r#"var h=Object.create;var p=Object.defineProperty;var x=Object.getOwnPropertyDescriptor;var g=Object.getOwnPropertyNames;var w=Object.getPrototypeOf,y=Object.prototype.hasOwnProperty;var f=(r,t)=>()=>(r&&(t=r(r=0)),t);var j=(r,t)=>()=>(t||r((t={exports:{}}).exports,t),t.exports),k=(r,t)=>{for(var e in t)p(r,e,{get:t[e],enumerable:!0})},q=(r,t,e,m)=>{if(t&&typeof t=="object"||typeof t=="function")for(let o of g(t))!y.call(r,o)&&o!==e&&p(r,o,{get:()=>t[o],enumerable:!(m=x(t,o))||m.enumerable});return r};var l=(r,t,e)=>(e=r!=null?h(w(r)):{},q(t||!r||!r.__esModule?p(e,"default",{value:r,enumerable:!0}):e,r));var a=j(u=>{u.label="dep"});function n(){return"s:"+d.default.label}var d,i=f(()=>{d=l(a())});var c={};k(c,{get:()=>v});function v(){return n()+s.default.label}var s,b=f(()=>{i();s=l(a())});i();async function E(){let r=await Promise.resolve().then(()=>(b(),c));return n()+"|"+r.get()}export{E as run};"#;

#[test]
fn helper_a_lazy_module_shares_with_an_initializer_comes_from_the_initializer() {
    // The initializer module of `shared.js` adopts `__toESM` first and
    // exports it; the lazy module imports it from there. `shared` itself,
    // which the entry calls, stays in the entry.
    let pairs = expect_unpack(
        COMMONJS_IMPORTED_BY_A_LAZY_AND_AN_EAGER_ES_MODULE,
        "bundle.js",
    );
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    let late = module_code(&pairs, "b.js");
    assert!(late.contains("import { i, l } from \"./i.js\""), "{late}");
    assert!(late.contains("import { n } from \"./entry.js\""), "{late}");
    assert!(!late.contains("export {"), "{late}");
    let entry = entry_code(&pairs);
    assert!(entry.contains("function n()"), "{entry}");
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import dep
/// from "./dep_c.js"` and, at its top level, `const late = await
/// import("./late.js")`), where `late.js` imports `dep_c.js` too.
const COMMONJS_IMPORTED_BY_A_LAZY_MODULE_UNDER_TOP_LEVEL_AWAIT: &str = r#"var c=Object.create;var l=Object.defineProperty;var d=Object.getOwnPropertyDescriptor;var s=Object.getOwnPropertyNames;var g=Object.getPrototypeOf,x=Object.prototype.hasOwnProperty;var v=(r,e)=>()=>(r&&(e=r(r=0)),e);var w=(r,e)=>()=>(e||r((e={exports:{}}).exports,e),e.exports),P=(r,e)=>{for(var t in e)l(r,t,{get:e[t],enumerable:!0})},h=(r,e,t,p)=>{if(e&&typeof e=="object"||typeof e=="function")for(let o of s(e))!x.call(r,o)&&o!==t&&l(r,o,{get:()=>e[o],enumerable:!(p=d(e,o))||p.enumerable});return r};var i=(r,e,t)=>(t=r!=null?c(g(r)):{},h(e||!r||!r.__esModule?l(t,"default",{value:r,enumerable:!0}):t,r));var n=w(a=>{a.label="dep"});var u={};P(u,{get:()=>j});function j(){return m.default.label}var m,f=v(()=>{m=i(n())});var b=i(n()),k=await Promise.resolve().then(()=>(f(),u));function z(){return Promise.resolve(b.default.label+"|"+k.get())}export{z as run};"#;

#[test]
fn helper_a_lazy_module_shares_under_top_level_await_is_not_linked_to_the_entry() {
    // The entry awaits the `import()`: a lazy module that imports the entry
    // would wait for the entry to finish, and neither would. The lazy module
    // keeps the helper it cannot export, which the validator reports.
    let pairs = expect_unpack(
        COMMONJS_IMPORTED_BY_A_LAZY_MODULE_UNDER_TOP_LEVEL_AWAIT,
        "bundle.js",
    );
    let late = module_code(&pairs, "f.js");
    assert!(!late.contains("./entry.js"), "{late}");
    let findings = validate_output_modules(&pairs);
    assert!(
        !findings.is_empty()
            && findings
                .iter()
                .all(|finding| finding.kind == OutputFindingKind::MissingImportedName),
        "{findings:#?}"
    );
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js`, which
/// imports the CommonJS `dep2_c.js` (`module.exports = function (x) { … }`)
/// and loads `late.js` and `other.js` with `await import()` in `run`.
/// `late.js` reads `ns.label`, `ns.count`, and `ns.extra` of `import * as
/// ns from "./reexp.js"`; `reexp.js` is `export * from "./dep_c.js"; export
/// const extra = "extra"`, where the CommonJS `dep_c.js` sets
/// `exports.label` and `exports.count`. `other.js` imports `dep_c.js` too.
const COMMONJS_REEXPORTED_BY_AN_INITIALIZER: &str = r#"var A=Object.create;var u=Object.defineProperty;var B=Object.getOwnPropertyDescriptor;var C=Object.getOwnPropertyNames;var D=Object.getPrototypeOf,E=Object.prototype.hasOwnProperty;var c=(r,t)=>()=>(r&&(t=r(r=0)),t);var b=(r,t)=>()=>(t||r((t={exports:{}}).exports,t),t.exports),f=(r,t)=>{for(var o in t)u(r,o,{get:t[o],enumerable:!0})},i=(r,t,o,l)=>{if(t&&typeof t=="object"||typeof t=="function")for(let e of C(t))!E.call(r,e)&&e!==o&&u(r,e,{get:()=>t[e],enumerable:!(l=B(t,e))||l.enumerable});return r},m=(r,t,o)=>(i(r,t,"default"),o&&i(o,t,"default")),a=(r,t,o)=>(o=r!=null?A(D(r)):{},i(t||!r||!r.__esModule?u(o,"default",{value:r,enumerable:!0}):o,r));var p=b((I,h)=>{h.exports=function(t){return"<"+t+">"}});var x=b(s=>{s.label="dep";s.count=2});var n={};f(n,{extra:()=>g});var g,w=c(()=>{m(n,a(x()));g="extra"});var k={};f(k,{get:()=>F});function F(){return(0,d.default)(n.label+n.count+g)}var d,y=c(()=>{w();d=a(p())});var q={};f(q,{other:()=>G});function G(){return(0,T.default)("o"+j.label)}var T,j,v=c(()=>{T=a(p()),j=a(x())});var z=a(p());async function L(){let r=await Promise.resolve().then(()=>(y(),k)),t=await Promise.resolve().then(()=>(v(),q));return(0,z.default)("m")+"|"+r.get()+"|"+t.other()}export{L as run};"#;

#[test]
fn namespace_an_initializer_re_exports_into_lives_in_the_initializer_file() {
    // `reexp.js` is only its `__esm` initializer (`w`), whose
    // `__reExport(n, …)` copies `dep_c.js`'s names onto its namespace `n`.
    // The initializer's file declares `n` with its getters and exports it;
    // `late.js` imports it from there, not from the entry.
    let pairs = expect_unpack(COMMONJS_REEXPORTED_BY_AN_INITIALIZER, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    let initializer = module_code(&pairs, "w.js");
    assert!(initializer.contains("const n = {};"), "{initializer}");
    assert!(
        initializer.contains("Object.defineProperty(n, \"extra\""),
        "{initializer}"
    );
    assert!(initializer.contains(" n, "), "{initializer}");
    assert!(!initializer.contains("./entry.js"), "{initializer}");
    let late = module_code(&pairs, "y.js");
    assert!(
        late.contains("import { a, g, n, w } from \"./w.js\""),
        "{late}"
    );
    let entry = entry_code(&pairs);
    assert!(!entry.contains("const n ="), "{entry}");
}

/// [`COMMONJS_REEXPORTED_BY_AN_INITIALIZER`] where `reexp.js` also has
/// `export { base } from "./esm_dep.js"` (`export const base = "b"`), and
/// `other.js` lists the keys of `import * as ns from "./reexp.js"`.
const COMMONJS_AND_ES_REEXPORTED_BY_AN_INITIALIZER: &str = r#"var A=Object.create;var f=Object.defineProperty;var B=Object.getOwnPropertyDescriptor;var C=Object.getOwnPropertyNames;var D=Object.getPrototypeOf,E=Object.prototype.hasOwnProperty;var s=(o,t)=>()=>(o&&(t=o(o=0)),t);var h=(o,t)=>()=>(t||o((t={exports:{}}).exports,t),t.exports),u=(o,t)=>{for(var e in t)f(o,e,{get:t[e],enumerable:!0})},c=(o,t,e,l)=>{if(t&&typeof t=="object"||typeof t=="function")for(let n of C(t))!E.call(o,n)&&n!==e&&f(o,n,{get:()=>t[n],enumerable:!(l=B(t,n))||l.enumerable});return o},a=(o,t,e)=>(c(o,t,"default"),e&&c(e,t,"default")),m=(o,t,e)=>(e=o!=null?A(D(o)):{},c(t||!o||!o.__esModule?f(e,"default",{value:o,enumerable:!0}):e,o));var p=h((I,j)=>{j.exports=function(t){return"<"+t+">"}});var k=h(x=>{x.label="dep";x.count=2});var i,w=s(()=>{i="b"});var r={};u(r,{base:()=>i,extra:()=>b});var b,g=s(()=>{a(r,m(k()));w();b="extra"});var d={};u(d,{get:()=>F});function F(){return(0,y.default)(r.label+r.count+b+"b")}var y,O=s(()=>{g();y=m(p())});var q={};u(q,{other:()=>G});function G(){return(0,T.default)("o"+r.label+Object.keys(r).sort().join())}var T,v=s(()=>{T=m(p());g()});var z=m(p());async function N(){let o=await Promise.resolve().then(()=>(O(),d)),t=await Promise.resolve().then(()=>(v(),q));return(0,z.default)("m")+"|"+o.get()+"|"+t.other()}export{N as run};"#;

#[test]
fn initializer_namespace_getter_imports_a_re_exported_binding() {
    // The `base` getter of `r` reads `esm_dep.js`'s state, which the
    // initializer's file imports from that module's own initializer file.
    let pairs = expect_unpack(COMMONJS_AND_ES_REEXPORTED_BY_AN_INITIALIZER, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    let initializer = module_code(&pairs, "g.js");
    assert!(initializer.contains("const r = {"), "{initializer}");
    assert!(initializer.contains("from \"./w.js\""), "{initializer}");
    for name in ["O.js", "v.js"] {
        let code = module_code(&pairs, name);
        assert!(code.contains(" r } from \"./g.js\""), "{code}");
    }
    let entry = entry_code(&pairs);
    assert!(!entry.contains("const r ="), "{entry}");
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js`, which lists
/// the keys of `import * as ns from "./reexp.js"` and loads `late.js` with
/// `await import()` in `run`. `reexp.js` re-exports the CommonJS `dep_c.js`
/// as in [`COMMONJS_REEXPORTED_BY_AN_INITIALIZER`]; `late.js` imports it too.
const ENTRY_READS_A_NAMESPACE_AN_INITIALIZER_RE_EXPORTS_INTO: &str = r#"var j=Object.create;var c=Object.defineProperty;var y=Object.getOwnPropertyDescriptor;var d=Object.getOwnPropertyNames;var k=Object.getPrototypeOf,w=Object.prototype.hasOwnProperty;var x=(t,r)=>()=>(t&&(r=t(t=0)),r);var O=(t,r)=>()=>(r||t((r={exports:{}}).exports,r),r.exports),f=(t,r)=>{for(var o in r)c(t,o,{get:r[o],enumerable:!0})},a=(t,r,o,u)=>{if(r&&typeof r=="object"||typeof r=="function")for(let e of d(r))!w.call(t,e)&&e!==o&&c(t,e,{get:()=>r[e],enumerable:!(u=y(r,e))||u.enumerable});return t},s=(t,r,o)=>(a(t,r,"default"),o&&a(o,r,"default")),h=(t,r,o)=>(o=t!=null?j(k(t)):{},a(r||!t||!t.__esModule?c(o,"default",{value:t,enumerable:!0}):o,t));var l=O(p=>{p.label="dep";p.count=2});var n={};f(n,{extra:()=>i});var i,m=x(()=>{s(n,h(l()));i="extra"});var b={};f(b,{get:()=>q});function q(){return n.label+n.count+i}var g=x(()=>{m()});m();async function B(){let t=await Promise.resolve().then(()=>(g(),b));return"m"+Object.keys(n).sort().join()+"|"+t.get()}export{B as run};"#;

#[test]
fn entry_imports_a_namespace_its_initializer_file_owns() {
    let pairs = expect_unpack(
        ENTRY_READS_A_NAMESPACE_AN_INITIALIZER_RE_EXPORTS_INTO,
        "bundle.js",
    );
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    let initializer = module_code(&pairs, "m.js");
    assert!(initializer.contains("const n = {};"), "{initializer}");
    let entry = entry_code(&pairs);
    assert!(entry.contains("import { m, n } from \"./m.js\""), "{entry}");
    assert!(!entry.contains("const n ="), "{entry}");
}

/// esbuild@0.25 `--bundle --format=esm` of `main.js`, which loads `late.js`
/// with `await import()` in `run`. `late.js` lists the keys of `import * as
/// ns from "./reexp.js"` and calls `ns.more()`; `reexp.js` exports the
/// function `more` and `const extra = "extra"`.
const LAZY_MODULE_UNDER_A_SOURCE_PATH_READS_A_SCOPE_NAMESPACE: &str = r#"var __defProp = Object.defineProperty;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};

// src/v13/reexp.js
var reexp_exports = {};
__export(reexp_exports, {
  extra: () => extra,
  more: () => more
});
function more() {
  return "+";
}
var extra;
var init_reexp = __esm({
  "src/v13/reexp.js"() {
    extra = "extra";
  }
});

// src/v13/late.js
var late_exports = {};
__export(late_exports, {
  get: () => get
});
function get() {
  return Object.keys(reexp_exports).join() + more();
}
var init_late = __esm({
  "src/v13/late.js"() {
    init_reexp();
  }
});

// src/v13/main.js
async function run() {
  const a = await Promise.resolve().then(() => (init_late(), late_exports));
  return "m|" + a.get();
}
export {
  run
};"#;

#[test]
fn lazy_module_under_a_source_path_imports_a_scope_module_relatively() {
    // `late.js` is emitted at its source path and `reexp_exports.js` at the
    // output root, so the import climbs out of `src/v13/`.
    let pairs = expect_unpack(
        LAZY_MODULE_UNDER_A_SOURCE_PATH_READS_A_SCOPE_NAMESPACE,
        "bundle.js",
    );
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    let late = module_code(&pairs, "src/v13/late.js");
    assert!(late.contains("from \"../../reexp_exports.js\""), "{late}");
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import dep
/// from "./dep.cjs"; export function run() { return String(dep.sloppy) }`),
/// where `dep.cjs` reads its own strictness (`(function () { return this
/// === undefined })()`) and replaces `module.exports` in a branch, so it
/// stays CommonJS.
const STRICT_COMMONJS_IMPORT: &str = r#"var f=Object.create;var i=Object.defineProperty;var a=Object.getOwnPropertyDescriptor;var g=Object.getOwnPropertyNames;var y=Object.getPrototypeOf,d=Object.prototype.hasOwnProperty;var h=(p,n)=>()=>(n||p((n={exports:{}}).exports,n),n.exports);var c=(p,n,o,t)=>{if(n&&typeof n=="object"||typeof n=="function")for(let r of g(n))!d.call(p,r)&&r!==o&&i(p,r,{get:()=>n[r],enumerable:!(t=a(n,r))||t.enumerable});return p};var m=(p,n,o)=>(o=p!=null?f(y(p)):{},c(n||!p||!p.__esModule?i(o,"default",{value:p,enumerable:!0}):o,p));var s=h((l,e)=>{l.sloppy=(function(){return this===void 0})();typeof globalThis.alphaFlag=="string"&&(e.exports={sloppy:null})});var u=m(s());function b(){return String(u.default.sloppy)}export{b as run};"#;

/// [`STRICT_COMMONJS_IMPORT`] with `--format=iife`, and `print.js`
/// (`console.log(run())`) as the entry.
const SLOPPY_COMMONJS_IMPORT: &str = r#"(()=>{var g=Object.create;var l=Object.defineProperty;var a=Object.getOwnPropertyDescriptor;var m=Object.getOwnPropertyNames;var y=Object.getPrototypeOf,c=Object.prototype.hasOwnProperty;var d=(n,o)=>()=>(o||n((o={exports:{}}).exports,o),o.exports);var h=(n,o,r,t)=>{if(o&&typeof o=="object"||typeof o=="function")for(let p of m(o))!c.call(n,p)&&p!==r&&l(n,p,{get:()=>o[p],enumerable:!(t=a(o,p))||t.enumerable});return n};var x=(n,o,r)=>(r=n!=null?g(y(n)):{},h(o||!n||!n.__esModule?l(r,"default",{value:n,enumerable:!0}):r,n));var s=d((i,e)=>{i.sloppy=(function(){return this===void 0})();typeof globalThis.alphaFlag=="string"&&(e.exports={sloppy:null})});var u=x(s());function f(){return String(u.default.sloppy)}console.log(f());})();"#;

#[test]
fn commonjs_module_of_an_esm_bundle_is_strict() {
    // The factory ran in the strict ES module bundle.
    let pairs = expect_unpack(STRICT_COMMONJS_IMPORT, "bundle.js");
    let dep = module_code(&pairs, "s.js");
    assert!(dep.starts_with("\"use strict\";\nexports.sloppy"), "{dep}");
    // An iife bundle is a script, sloppy as the module.
    let pairs = expect_unpack(SLOPPY_COMMONJS_IMPORT, "bundle.js");
    let dep = module_code(&pairs, "s.js");
    assert!(dep.starts_with("exports.sloppy"), "{dep}");
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js`, which
/// imports `alpha.js` and `beta.js` as namespaces, so each is a
/// scope-hoisted module with an `__export` call; each imports the
/// CommonJS `counter.cjs` (`module.exports = { next: () => ++count }`).
const COMMONJS_IMPORTED_BY_TWO_SPLIT_MODULES: &str = r#"var l=Object.create;var n=Object.defineProperty;var b=Object.getOwnPropertyDescriptor;var h=Object.getOwnPropertyNames;var j=Object.getPrototypeOf,v=Object.prototype.hasOwnProperty;var A=(t,o)=>()=>(o||t((o={exports:{}}).exports,o),o.exports),s=(t,o)=>{for(var r in o)n(t,r,{get:o[r],enumerable:!0})},B=(t,o,r,c)=>{if(o&&typeof o=="object"||typeof o=="function")for(let e of h(o))!v.call(t,e)&&e!==r&&n(t,e,{get:()=>o[e],enumerable:!(c=b(o,e))||c.enumerable});return t};var f=(t,o,r)=>(r=t!=null?l(j(t)):{},B(o||!t||!t.__esModule?n(r,"default",{value:t,enumerable:!0}):r,t));var p=A((w,u)=>{var O=0;u.exports={next:()=>++O}});var m={};s(m,{fromAlpha:()=>d});var x=f(p()),d=()=>x.default.next();var a={};s(a,{fromBeta:()=>g});var i=f(p()),g=()=>i.default.next();var k=[m,a];function y(){return k.map(t=>Object.values(t)[0]()).join(",")}export{y as run};"#;

#[test]
fn commonjs_factory_imported_by_two_split_modules_becomes_one_module() {
    // The `__export` call before each import declaration defines getters
    // and calls nothing: both declarations become imports of one module.
    let pairs = expect_unpack(COMMONJS_IMPORTED_BY_TWO_SPLIT_MODULES, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    assert!(!keeps_a_cached_callable(&pairs), "{pairs:#?}");
    for split in ["m.js", "a.js"] {
        let code = module_code(&pairs, split);
        assert!(code.contains("from \"./p.js\""), "{code}");
        assert!(!code.contains("require"), "{code}");
    }
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import {
/// mid } from "./mid.js"; import dep from "./dep.cjs"; export function run()
/// { return [mid, dep.value, globalThis.__inited].join(":") }`), where
/// `mid.js` imports `init` from `setup.js` and calls it before
/// `export const mid = "mid"`, `setup.js` exports `function init() {
/// globalThis.__inited = "yes" }`, and `dep.cjs` sets `exports.value`.
const COMMONJS_IMPORTED_AFTER_A_BUNDLE_FUNCTION_CALL: &str = r#"var f=Object.create;var e=Object.defineProperty;var a=Object.getOwnPropertyDescriptor;var s=Object.getOwnPropertyNames;var _=Object.getPrototypeOf,c=Object.prototype.hasOwnProperty;var x=(o,i)=>()=>(i||o((i={exports:{}}).exports,i),i.exports);var b=(o,i,t,r)=>{if(i&&typeof i=="object"||typeof i=="function")for(let n of s(i))!c.call(o,n)&&n!==t&&e(o,n,{get:()=>i[n],enumerable:!(r=a(i,n))||r.enumerable});return o};var g=(o,i,t)=>(t=o!=null?f(_(o)):{},b(i||!o||!o.__esModule?e(t,"default",{value:o,enumerable:!0}):t,o));var l=x(d=>{d.value="dep"});function m(){globalThis.__inited="yes"}m();var p="mid";var u=g(l());function q(){return[p,u.default.value,globalThis.__inited].join(":")}export{q as run};"#;

/// [`COMMONJS_IMPORTED_AFTER_A_BUNDLE_FUNCTION_CALL`] where `main.js` also
/// imports `setup.js` as a namespace (`import * as setup`, read by
/// `Object.keys(setup)` in `run`), so unpack splits `setup.js` into its own
/// module.
const COMMONJS_IMPORTED_AFTER_A_SPLIT_FUNCTION_CALL: &str = r#"var l=Object.create;var r=Object.defineProperty;var a=Object.getOwnPropertyDescriptor;var c=Object.getOwnPropertyNames;var _=Object.getPrototypeOf,b=Object.prototype.hasOwnProperty;var j=(o,i)=>()=>(i||o((i={exports:{}}).exports,i),i.exports),x=(o,i)=>{for(var t in i)r(o,t,{get:i[t],enumerable:!0})},g=(o,i,t,p)=>{if(i&&typeof i=="object"||typeof i=="function")for(let e of c(i))!b.call(o,e)&&e!==t&&r(o,e,{get:()=>i[e],enumerable:!(p=a(i,e))||p.enumerable});return o};var h=(o,i,t)=>(t=o!=null?l(_(o)):{},g(i||!o||!o.__esModule?r(t,"default",{value:o,enumerable:!0}):t,o));var u=j(s=>{s.value="dep"});var m={};x(m,{init:()=>n});function n(){globalThis.__inited="yes"}n();var d="mid";var f=h(u());function q(){return[Object.keys(m).join(),d,f.default.value,globalThis.__inited].join(":")}export{q as run};"#;

#[test]
fn commonjs_factory_imported_after_a_call_of_a_bundle_function_becomes_a_module() {
    // `init()` hoists past as a local helper's call does
    // (`import_hoisting_eagerness`), wherever unpack puts `init`.
    for bundle in [
        COMMONJS_IMPORTED_AFTER_A_BUNDLE_FUNCTION_CALL,
        COMMONJS_IMPORTED_AFTER_A_SPLIT_FUNCTION_CALL,
    ] {
        let pairs = expect_unpack(bundle, "bundle.js");
        assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
        assert!(!keeps_a_cached_callable(&pairs), "{pairs:#?}");
        let entry = entry_code(&pairs);
        assert!(!entry.contains("require"), "{entry}");
        assert!(entry.contains("globalThis.__inited"), "{entry}");
    }
}

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (`import {
/// fromA } from "./a.js"; import dep from "./dep.cjs"; export function run()
/// { return fromA() + ":" + dep.value }`), where `a.js` imports the
/// CommonJS `lib.cjs` and calls `lib.extend("plugin")` at its top level.
const COMMONJS_IMPORTED_AFTER_A_CALL_THROUGH_AN_IMPORT: &str = r#"var c=Object.create;var p=Object.defineProperty;var v=Object.getOwnPropertyDescriptor;var A=Object.getOwnPropertyNames;var b=Object.getPrototypeOf,g=Object.prototype.hasOwnProperty;var u=(e,o)=>()=>(o||e((o={exports:{}}).exports,o),o.exports);var h=(e,o,r,n)=>{if(o&&typeof o=="object"||typeof o=="function")for(let t of A(o))!g.call(e,t)&&t!==r&&p(e,t,{get:()=>o[t],enumerable:!(n=v(o,t))||n.enumerable});return e};var f=(e,o,r)=>(r=e!=null?c(b(e)):{},h(o||!e||!e.__esModule?p(r,"default",{value:e,enumerable:!0}):r,e));var s=u(m=>{m.items=[];m.extend=e=>{m.items.push(e)}});var x=u(l=>{l.value="dep"});var i=f(s());i.default.extend("plugin");var d=()=>i.default.items.join();var a=f(x());function z(){return d()+":"+a.default.value}export{z as run};"#;

/// The shape of [`COMMONJS_IMPORTED_AFTER_A_CALL_THROUGH_AN_IMPORT`] where
/// `a.js` runs `globalThis.__flag = "set"` and `dep.cjs` reads the flag.
const COMMONJS_IMPORTED_AFTER_A_GLOBAL_WRITE: &str = r#"var n=Object.create;var a=Object.defineProperty;var u=Object.getOwnPropertyDescriptor;var g=Object.getOwnPropertyNames;var s=Object.getPrototypeOf,_=Object.prototype.hasOwnProperty;var b=(r,o)=>()=>(o||r((o={exports:{}}).exports,o),o.exports);var c=(r,o,e,t)=>{if(o&&typeof o=="object"||typeof o=="function")for(let l of g(o))!_.call(r,l)&&l!==e&&a(r,l,{get:()=>o[l],enumerable:!(t=u(o,l))||t.enumerable});return r};var d=(r,o,e)=>(e=r!=null?n(s(r)):{},c(o||!r||!r.__esModule?a(e,"default",{value:r,enumerable:!0}):e,r));var p=b(m=>{m.value="dep:"+globalThis.__flag});globalThis.__flag="set";var f=()=>"a";var i=d(p());function T(){return f()+":"+i.default.value}export{T as run};"#;

/// The shape of [`COMMONJS_IMPORTED_AFTER_A_CALL_THROUGH_AN_IMPORT`] where
/// `a.js` declares `const registry = { items: [], add(x) { … } }` and calls
/// `registry.add("one")`, which sets a global `dep.cjs` reads.
const COMMONJS_IMPORTED_AFTER_A_METHOD_CALL: &str = r#"var l=Object.create;var s=Object.defineProperty;var u=Object.getOwnPropertyDescriptor;var f=Object.getOwnPropertyNames;var g=Object.getPrototypeOf,h=Object.prototype.hasOwnProperty;var _=(e,r)=>()=>(r||e((r={exports:{}}).exports,r),r.exports);var c=(e,r,o,i)=>{if(r&&typeof r=="object"||typeof r=="function")for(let t of f(r))!h.call(e,t)&&t!==o&&s(e,t,{get:()=>r[t],enumerable:!(i=u(r,t))||i.enumerable});return e};var b=(e,r,o)=>(o=e!=null?l(g(e)):{},c(r||!e||!e.__esModule?s(o,"default",{value:e,enumerable:!0}):o,e));var p=_(n=>{n.value="dep:"+globalThis.__registered});var m={items:[],add(e){this.items.push(e),globalThis.__registered=e}};m.add("one");var d=()=>m.items.join();var a=b(p());function x(){return d()+":"+a.default.value}export{x as run};"#;

#[test]
fn commonjs_factory_imported_after_other_top_level_effects_stays_lazy() {
    // A call through a `__toESM` binding, a global write, and a method of
    // a top-level object may each set up what the provider reads.
    for (bundle, provider) in [
        (COMMONJS_IMPORTED_AFTER_A_CALL_THROUGH_AN_IMPORT, "x.js"),
        (COMMONJS_IMPORTED_AFTER_A_GLOBAL_WRITE, "p.js"),
        (COMMONJS_IMPORTED_AFTER_A_METHOD_CALL, "p.js"),
    ] {
        let pairs = expect_unpack(bundle, "bundle.js");
        assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
        let code = module_code(&pairs, provider);
        assert!(code.contains("__wakaru_"), "{code}");
    }
}

/// esbuild@0.25 `--bundle --format=esm --minify --external:alpha-ext
/// --external:beta-ext` of `dynmain.js` (`import delta from "./delta.cjs";
/// import * as gamma from "./gamma.js"; const beta = require("beta-ext");
/// export function run() { ... } export { gamma }`), where `delta.cjs` is
/// `module.exports = require("alpha-ext").value` and `gamma.js` exports
/// `function load(name) { return require(name) }`. Every `require` goes
/// through the dynamic-require helper `o`: in the entry, in the
/// scope-hoisted `gamma.js`, and in the `delta.cjs` factory.
const MINIFIED_ESM_DYNAMIC_REQUIRES: &str = r#"var c=Object.create;var m=Object.defineProperty;var f=Object.getOwnPropertyDescriptor;var l=Object.getOwnPropertyNames;var s=Object.getPrototypeOf,q=Object.prototype.hasOwnProperty;var o=(r=>typeof require<"u"?require:typeof Proxy<"u"?new Proxy(r,{get:(t,e)=>(typeof require<"u"?require:t)[e]}):r)(function(r){if(typeof require<"u")return require.apply(this,arguments);throw Error('Dynamic require of "'+r+'" is not supported')});var d=(r,t)=>()=>(t||r((t={exports:{}}).exports,t),t.exports),v=(r,t)=>{for(var e in t)m(r,e,{get:t[e],enumerable:!0})},b=(r,t,e,u)=>{if(t&&typeof t=="object"||typeof t=="function")for(let a of l(t))!q.call(r,a)&&a!==e&&m(r,a,{get:()=>t[a],enumerable:!(u=f(t,a))||u.enumerable});return r};var S=(r,t,e)=>(e=r!=null?c(s(r)):{},b(t||!r||!r.__esModule?m(e,"default",{value:r,enumerable:!0}):e,r));var p=d((w,i)=>{i.exports=o("alpha-ext").value});var x=S(p());var g={};v(g,{load:()=>h,tag:()=>n});function h(r){return o(r)}var n="gamma";var j=o("beta-ext");function z(){return String(x.default)+n+j.value}export{g as gamma,z as run};"#;

/// [`MINIFIED_ESM_DYNAMIC_REQUIRES`] with `--format=iife`.
const MINIFIED_IIFE_DYNAMIC_REQUIRES: &str = r#"(()=>{var c=Object.create;var m=Object.defineProperty;var f=Object.getOwnPropertyDescriptor;var l=Object.getOwnPropertyNames;var s=Object.getPrototypeOf,q=Object.prototype.hasOwnProperty;var o=(r=>typeof require<"u"?require:typeof Proxy<"u"?new Proxy(r,{get:(t,e)=>(typeof require<"u"?require:t)[e]}):r)(function(r){if(typeof require<"u")return require.apply(this,arguments);throw Error('Dynamic require of "'+r+'" is not supported')});var d=(r,t)=>()=>(t||r((t={exports:{}}).exports,t),t.exports),v=(r,t)=>{for(var e in t)m(r,e,{get:t[e],enumerable:!0})},b=(r,t,e,u)=>{if(t&&typeof t=="object"||typeof t=="function")for(let a of l(t))!q.call(r,a)&&a!==e&&m(r,a,{get:()=>t[a],enumerable:!(u=f(t,a))||u.enumerable});return r};var S=(r,t,e)=>(e=r!=null?c(s(r)):{},b(t||!r||!r.__esModule?m(e,"default",{value:r,enumerable:!0}):e,r));var p=d((w,i)=>{i.exports=o("alpha-ext").value});var x=S(p());var g={};v(g,{load:()=>h,tag:()=>n});function h(r){return o(r)}var n="gamma";var j=o("beta-ext");function z(){return String(x.default)+n+j.value}})();"#;

fn joined_code(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(name, code)| format!("// {name}\n{code}"))
        .collect()
}

#[test]
fn esbuild_dynamic_require_helper_becomes_require() {
    for bundle in [
        MINIFIED_ESM_DYNAMIC_REQUIRES,
        MINIFIED_IIFE_DYNAMIC_REQUIRES,
    ] {
        for pairs in [
            expect_unpack_raw(bundle),
            expect_unpack(bundle, "bundle.js"),
        ] {
            let all = joined_code(&pairs);
            assert!(!all.contains("Dynamic require of"), "{all}");
            assert!(!all.contains("Proxy"), "{all}");
        }
        let pairs = expect_unpack(bundle, "bundle.js");
        // A string specifier in the entry becomes an import.
        let entry = entry_code(&pairs);
        assert!(entry.contains(r#"from "beta-ext";"#), "{entry}");
        assert!(!entry.contains("require("), "{entry}");
        // A variable specifier in the split module stays a call.
        let split = module_code(&pairs, "g.js");
        assert!(split.contains("return require(r);"), "{split}");
        // The factory body calls `require` directly, and runs as a plain
        // CommonJS module that the entry imports.
        let factory = module_code(&pairs, "p.js");
        assert!(
            factory.contains(r#"module.exports = require("alpha-ext").value;"#),
            "{factory}"
        );
        assert!(!factory.contains("function"), "{factory}");
        assert!(entry.contains(r#"from "./p.js";"#), "{entry}");
        assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    }
}

#[test]
fn esbuild_dynamic_require_helper_stays_beside_a_local_require() {
    // esbuild@0.25 `--bundle --format=esm` output, edited: esbuild renames a
    // local `require` (`require2`), so the callback's parameter is renamed
    // back and a helper call moved under it to build a call that a local
    // `require` would capture. Every helper call keeps the helper.
    let bundle = r#"var __create = Object.create;
var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getProtoOf = Object.getPrototypeOf;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __require = /* @__PURE__ */ ((x) => typeof require !== "undefined" ? require : typeof Proxy !== "undefined" ? new Proxy(x, {
  get: (a, b) => (typeof require !== "undefined" ? require : a)[b]
}) : x)(function(x) {
  if (typeof require !== "undefined") return require.apply(this, arguments);
  throw Error('Dynamic require of "' + x + '" is not supported');
});
var __commonJS = (cb, mod) => function __require2() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};
var __copyProps = (to, from, except, desc) => {
  if (from && typeof from === "object" || typeof from === "function") {
    for (let key of __getOwnPropNames(from))
      if (!__hasOwnProp.call(to, key) && key !== except)
        __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
  }
  return to;
};
var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {}, __copyProps(
  isNodeMode || !mod || !mod.__esModule ? __defProp(target, "default", { value: mod, enumerable: true }) : target,
  mod
));

// delta.cjs
var require_delta = __commonJS({
  "delta.cjs"(exports, module) {
    module.exports = __require("alpha-ext").value;
  }
});

// shadow.js
var import_delta = __toESM(require_delta());
function load(name, run) {
  return [__require(name), run((require) => [require("inner"), __require(name)])];
}
var value = String(import_delta.default);
export {
  load,
  value
};
"#;
    for pairs in [
        expect_unpack_raw(bundle),
        expect_unpack(bundle, "bundle.js"),
    ] {
        let all = joined_code(&pairs);
        assert!(all.contains("Dynamic require of"), "{all}");
        assert!(all.contains(r#"__require("alpha-ext")"#), "{all}");
        assert!(all.contains("__require(name)"), "{all}");
        assert!(all.contains(r#"require("inner")"#), "{all}");
    }
}

#[test]
fn esbuild_dynamic_require_helper_read_as_a_value_stays() {
    // esbuild@0.25 `--bundle --format=esm --minify --external:alpha-ext
    // --external:beta-ext` of `export const loader = require;` beside a
    // `require("beta-ext")` and an import of `delta.cjs`: the helper `a` is
    // also a value (`var S=a`), so it and every call of it stay.
    let bundle = r#"var s=Object.create;var p=Object.defineProperty;var x=Object.getOwnPropertyDescriptor;var c=Object.getOwnPropertyNames;var q=Object.getPrototypeOf,d=Object.prototype.hasOwnProperty;var a=(e=>typeof require<"u"?require:typeof Proxy<"u"?new Proxy(e,{get:(r,t)=>(typeof require<"u"?require:r)[t]}):e)(function(e){if(typeof require<"u")return require.apply(this,arguments);throw Error('Dynamic require of "'+e+'" is not supported')});var m=(e,r)=>()=>(r||e((r={exports:{}}).exports,r),r.exports);var v=(e,r,t,i)=>{if(r&&typeof r=="object"||typeof r=="function")for(let o of c(r))!d.call(e,o)&&o!==t&&p(e,o,{get:()=>r[o],enumerable:!(i=x(r,o))||i.enumerable});return e};var b=(e,r,t)=>(t=e!=null?s(q(e)):{},v(r||!e||!e.__esModule?p(t,"default",{value:e,enumerable:!0}):t,e));var l=m((g,u)=>{u.exports=a("alpha-ext").value});var n=b(l());var S=a,h=a("beta-ext"),j=String(n.default);export{h as beta,S as loader,j as value};"#;
    for pairs in [
        expect_unpack_raw(bundle),
        expect_unpack(bundle, "bundle.js"),
    ] {
        let all = joined_code(&pairs);
        assert!(all.contains("Dynamic require of"), "{all}");
        assert!(!all.contains(r#"require("beta-ext")"#), "{all}");
        assert!(!all.contains(r#"require("alpha-ext")"#), "{all}");
    }
}

/// esbuild@0.25 `--bundle --format=esm --external:alpha-ext` of `main.js`
/// (`import alpha from "./alpha.cjs"; export function run() { return
/// alpha.value; }`), where `alpha.cjs` is `const ext = require("alpha-ext");
/// module.exports = { value: ext.make("helper") };`. The factory body calls
/// the external through the dynamic-require helper.
const ESM_COMMONJS_REQUIRING_A_PACKAGE: &str = r#"var __create = Object.create;
var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getProtoOf = Object.getPrototypeOf;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __require = /* @__PURE__ */ ((x) => typeof require !== "undefined" ? require : typeof Proxy !== "undefined" ? new Proxy(x, {
  get: (a, b) => (typeof require !== "undefined" ? require : a)[b]
}) : x)(function(x) {
  if (typeof require !== "undefined") return require.apply(this, arguments);
  throw Error('Dynamic require of "' + x + '" is not supported');
});
var __commonJS = (cb, mod) => function __require2() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};
var __copyProps = (to, from, except, desc) => {
  if (from && typeof from === "object" || typeof from === "function") {
    for (let key of __getOwnPropNames(from))
      if (!__hasOwnProp.call(to, key) && key !== except)
        __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
  }
  return to;
};
var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {}, __copyProps(
  // If the importer is in node compatibility mode or this is not an ESM
  // file that has been converted to a CommonJS file using a Babel-
  // compatible transform (i.e. "__esModule" has not been set), then set
  // "default" to the CommonJS "module.exports" for node compatibility.
  isNodeMode || !mod || !mod.__esModule ? __defProp(target, "default", { value: mod, enumerable: true }) : target,
  mod
));

// alpha.cjs
var require_alpha = __commonJS({
  "alpha.cjs"(exports, module) {
    var ext = __require("alpha-ext");
    module.exports = { value: ext.make("helper") };
  }
});

// main.js
var import_alpha = __toESM(require_alpha());
function run() {
  return import_alpha.default.value;
}
export {
  run
};
"#;

/// [`ESM_COMMONJS_REQUIRING_A_PACKAGE`] with `--minify`.
const MINIFIED_ESM_COMMONJS_REQUIRING_A_PACKAGE: &str = r#"var i=Object.create;var a=Object.defineProperty;var m=Object.getOwnPropertyDescriptor;var x=Object.getOwnPropertyNames;var c=Object.getPrototypeOf,f=Object.prototype.hasOwnProperty;var h=(e=>typeof require<"u"?require:typeof Proxy<"u"?new Proxy(e,{get:(r,t)=>(typeof require<"u"?require:r)[t]}):e)(function(e){if(typeof require<"u")return require.apply(this,arguments);throw Error('Dynamic require of "'+e+'" is not supported')});var s=(e,r)=>()=>(r||e((r={exports:{}}).exports,r),r.exports);var v=(e,r,t,u)=>{if(r&&typeof r=="object"||typeof r=="function")for(let o of x(r))!f.call(e,o)&&o!==t&&a(e,o,{get:()=>r[o],enumerable:!(u=m(r,o))||u.enumerable});return e};var k=(e,r,t)=>(t=e!=null?i(c(e)):{},v(r||!e||!e.__esModule?a(t,"default",{value:e,enumerable:!0}):t,e));var p=s((d,n)=>{var q=h("alpha-ext");n.exports={value:q.make("helper")}});var l=k(p());function g(){return l.default.value}export{g as run};"#;

/// [`ESM_COMMONJS_REQUIRING_A_PACKAGE`] with `--format=iife --minify`.
const MINIFIED_IIFE_COMMONJS_REQUIRING_A_PACKAGE: &str = r#"(()=>{var i=Object.create;var a=Object.defineProperty;var m=Object.getOwnPropertyDescriptor;var x=Object.getOwnPropertyNames;var c=Object.getPrototypeOf,f=Object.prototype.hasOwnProperty;var h=(e=>typeof require<"u"?require:typeof Proxy<"u"?new Proxy(e,{get:(r,t)=>(typeof require<"u"?require:r)[t]}):e)(function(e){if(typeof require<"u")return require.apply(this,arguments);throw Error('Dynamic require of "'+e+'" is not supported')});var s=(e,r)=>()=>(r||e((r={exports:{}}).exports,r),r.exports);var v=(e,r,t,u)=>{if(r&&typeof r=="object"||typeof r=="function")for(let o of x(r))!f.call(e,o)&&o!==t&&a(e,o,{get:()=>r[o],enumerable:!(u=m(r,o))||u.enumerable});return e};var k=(e,r,t)=>(t=e!=null?i(c(e)):{},v(r||!e||!e.__esModule?a(t,"default",{value:e,enumerable:!0}):t,e));var p=s((d,n)=>{var q=h("alpha-ext");n.exports={value:q.make("helper")}});var l=k(p());function g(){return l.default.value}})();"#;

#[test]
fn commonjs_module_requiring_a_package_becomes_an_import() {
    for bundle in [
        ESM_COMMONJS_REQUIRING_A_PACKAGE,
        MINIFIED_ESM_COMMONJS_REQUIRING_A_PACKAGE,
        MINIFIED_IIFE_COMMONJS_REQUIRING_A_PACKAGE,
    ] {
        let (name, provider, entry) = commonjs_import_outputs(bundle);
        // The factory body runs as module code, and its `require` of the
        // package becomes a plain `require`, which an ES module turns into
        // an import.
        assert!(!provider.contains("__wakaru_"), "{provider}");
        assert!(!provider.contains("function"), "{provider}");
        assert!(!provider.contains("Dynamic require of"), "{provider}");
        assert_provider_form(
            &name,
            &provider,
            r#"require("alpha-ext")"#,
            r#"from "alpha-ext""#,
        );
        if !name.ends_with(".cjs") {
            assert!(provider.contains("export default"), "{provider}");
            assert!(!provider.contains("require"), "{provider}");
        }
        for leftover in [
            "__esModule",
            "getOwnPropertyNames",
            "require",
            "Dynamic require of",
            ".default",
        ] {
            assert!(!entry.contains(leftover), "{leftover}:\n{entry}");
        }
        assert!(entry.starts_with("import "), "{entry}");
    }
}

#[test]
fn commonjs_factory_with_another_require_use_stays_lazy() {
    // The global `require` in the factory body after the helper is restored,
    // used other than as a call of a package name: a variable specifier
    // (esbuild@0.25 `--bundle --format=esm --minify` of `alpha.cjs` as `const
    // name = globalThis.alphaName; module.exports = { value: require(name)
    // };`), and edits of [`MINIFIED_ESM_COMMONJS_REQUIRING_A_PACKAGE`] (esbuild
    // bundles a relative specifier and routes other uses through the helper,
    // so they are written by hand). The module's own `require` would resolve
    // a relative path from another file, and any other use reads a different
    // function, so each factory keeps its cached callable.
    let variable = r#"var m=Object.create;var n=Object.defineProperty;var h=Object.getOwnPropertyDescriptor;var s=Object.getOwnPropertyNames;var c=Object.getPrototypeOf,f=Object.prototype.hasOwnProperty;var t=(a=>typeof require<"u"?require:typeof Proxy<"u"?new Proxy(a,{get:(e,r)=>(typeof require<"u"?require:e)[r]}):a)(function(a){if(typeof require<"u")return require.apply(this,arguments);throw Error('Dynamic require of "'+a+'" is not supported')});var v=(a,e)=>()=>(e||a((e={exports:{}}).exports,e),e.exports);var x=(a,e,r,l)=>{if(e&&typeof e=="object"||typeof e=="function")for(let o of s(e))!f.call(a,o)&&o!==r&&n(a,o,{get:()=>e[o],enumerable:!(l=h(e,o))||l.enumerable});return a};var b=(a,e,r)=>(r=a!=null?m(c(a)):{},x(e||!a||!a.__esModule?n(r,"default",{value:a,enumerable:!0}):r,a));var p=v((N,u)=>{var g=globalThis.alphaName;u.exports={value:t(g)}});var i=b(p());function d(){return i.default.value}export{d as run};"#
        .to_string();
    let edited = |replacement: &str| {
        let bundle = MINIFIED_ESM_COMMONJS_REQUIRING_A_PACKAGE
            .replace(r#"var q=h("alpha-ext");"#, replacement);
        assert_ne!(bundle, MINIFIED_ESM_COMMONJS_REQUIRING_A_PACKAGE);
        bundle
    };
    for (bundle, kept) in [
        (variable, "value: require("),
        (
            edited(r#"var q=h("./alpha-ext.js");"#),
            r#"require("./alpha-ext.js")"#,
        ),
        (
            edited(r#"var q=h("../alpha-ext.js");"#),
            r#"require("../alpha-ext.js")"#,
        ),
        (
            edited(r#"var q=h("/alpha-ext.js");"#),
            r#"require("/alpha-ext.js")"#,
        ),
        (
            edited(r#"var q=h("alpha-ext"),y=require.resolve("alpha-ext");"#),
            "require.resolve",
        ),
        (
            edited(r#"var q=typeof require=="function"?h("alpha-ext"):null;"#),
            "typeof require",
        ),
        (
            edited(r#"var q=h("alpha-ext"),y=[require];"#),
            "y = [\n        require\n    ];",
        ),
        (
            edited(r#"var q=h("alpha-ext"),y=require("alpha-ext",1);"#),
            r#"require("alpha-ext", 1)"#,
        ),
        (
            edited(r#"var q=h("alpha-ext"),y=function(require){return require("helper")};"#),
            r#"require("helper")"#,
        ),
    ] {
        let pairs = expect_unpack(&bundle, "bundle.js");
        // A relative specifier names a file the bundle does not hold.
        assert!(
            validate_output_modules(&pairs)
                .iter()
                .all(|finding| finding.kind == OutputFindingKind::DanglingRelativeRef),
            "{pairs:#?}"
        );
        let provider = module_code(&pairs, "p.js");
        assert!(provider.contains("export function p()"), "{provider}");
        assert!(provider.contains(kept), "{kept}:\n{provider}");
        let entry = entry_code(&pairs);
        assert!(entry.contains("p()"), "{entry}");
        assert!(!entry.contains("require("), "{entry}");
    }
}

/// esbuild@0.25 `--bundle --format=esm` of `main.js` (`import alpha from
/// "./alpha.cjs"; export function run() { return alpha.value; }`), where
/// `alpha.cjs` is a UMD wrapper that tests the module object:
/// `(function (root, factory) { if (typeof module === "object" && typeof
/// module.exports === "object") { module.exports = factory(); } else if
/// (typeof define === "function" && define.amd) { define([], factory); }
/// else { root.alpha = factory(); } })(globalThis, function () { return {
/// value: "alpha" }; });`.
const ESM_IMPORT_OF_UMD: &str = r#"var __create = Object.create;
var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getProtoOf = Object.getPrototypeOf;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __commonJS = (cb, mod) => function __require() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};
var __copyProps = (to, from, except, desc) => {
  if (from && typeof from === "object" || typeof from === "function") {
    for (let key of __getOwnPropNames(from))
      if (!__hasOwnProp.call(to, key) && key !== except)
        __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
  }
  return to;
};
var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {}, __copyProps(
  // If the importer is in node compatibility mode or this is not an ESM
  // file that has been converted to a CommonJS file using a Babel-
  // compatible transform (i.e. "__esModule" has not been set), then set
  // "default" to the CommonJS "module.exports" for node compatibility.
  isNodeMode || !mod || !mod.__esModule ? __defProp(target, "default", { value: mod, enumerable: true }) : target,
  mod
));

// alpha.cjs
var require_alpha = __commonJS({
  "alpha.cjs"(exports, module) {
    (function(root, factory) {
      if (typeof module === "object" && typeof module.exports === "object") {
        module.exports = factory();
      } else if (typeof define === "function" && define.amd) {
        define([], factory);
      } else {
        root.alpha = factory();
      }
    })(globalThis, function() {
      return { value: "alpha" };
    });
  }
});

// main.js
var import_alpha = __toESM(require_alpha());
function run() {
  return import_alpha.default.value;
}
export {
  run
};
"#;

/// [`ESM_IMPORT_OF_UMD`] with `--minify`.
const MINIFIED_ESM_IMPORT_OF_UMD: &str = r#"var a=Object.create;var p=Object.defineProperty;var r=Object.getOwnPropertyDescriptor;var s=Object.getOwnPropertyNames;var c=Object.getPrototypeOf,d=Object.prototype.hasOwnProperty;var h=(n,e)=>()=>(e||n((e={exports:{}}).exports,e),e.exports);var b=(n,e,o,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let t of s(e))!d.call(n,t)&&t!==o&&p(n,t,{get:()=>e[t],enumerable:!(i=r(e,t))||i.enumerable});return n};var m=(n,e,o)=>(o=n!=null?a(c(n)):{},b(e||!n||!n.__esModule?p(o,"default",{value:n,enumerable:!0}):o,n));var l=h((j,f)=>{(function(n,e){typeof f=="object"&&typeof f.exports=="object"?f.exports=e():typeof define=="function"&&define.amd?define([],e):n.alpha=e()})(globalThis,function(){return{value:"alpha"}})});var u=m(l());function v(){return u.default.value}export{v as run};"#;

/// [`ESM_IMPORT_OF_UMD`] with `--format=iife --minify`.
const MINIFIED_IIFE_IMPORT_OF_UMD: &str = r#"(()=>{var a=Object.create;var p=Object.defineProperty;var r=Object.getOwnPropertyDescriptor;var s=Object.getOwnPropertyNames;var c=Object.getPrototypeOf,d=Object.prototype.hasOwnProperty;var h=(n,e)=>()=>(e||n((e={exports:{}}).exports,e),e.exports);var b=(n,e,o,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let t of s(e))!d.call(n,t)&&t!==o&&p(n,t,{get:()=>e[t],enumerable:!(i=r(e,t))||i.enumerable});return n};var m=(n,e,o)=>(o=n!=null?a(c(n)):{},b(e||!n||!n.__esModule?p(o,"default",{value:n,enumerable:!0}):o,n));var l=h((j,f)=>{(function(n,e){typeof f=="object"&&typeof f.exports=="object"?f.exports=e():typeof define=="function"&&define.amd?define([],e):n.alpha=e()})(globalThis,function(){return{value:"alpha"}})});var u=m(l());function v(){return u.default.value}})();"#;

/// esbuild@0.25 `--bundle --format=esm --minify` of `main.js` (as for
/// [`ESM_IMPORT_OF_UMD`]), where `alpha.cjs` detects its module object
/// through locals: `var hostExports = typeof exports == "object" && exports
/// && !exports.nodeType && exports; var hostModule = hostExports && typeof
/// module == "object" && module && !module.nodeType && module; var
/// sharedExports = hostModule && hostModule.exports === hostExports;
/// function beta() { return "beta"; } beta.value = sharedExports; if
/// (hostModule) { (hostModule.exports = beta).beta = beta; hostExports.beta
/// = beta; } else { globalThis.beta = beta; }`.
const MINIFIED_ESM_IMPORT_OF_ALIASED_MODULE: &str = r#"var v=Object.create;var l=Object.defineProperty;var x=Object.getOwnPropertyDescriptor;var c=Object.getOwnPropertyNames;var d=Object.getPrototypeOf,y=Object.prototype.hasOwnProperty;var m=(t,e)=>()=>(e||t((e={exports:{}}).exports,e),e.exports);var T=(t,e,o,f)=>{if(e&&typeof e=="object"||typeof e=="function")for(let r of c(e))!y.call(t,r)&&r!==o&&l(t,r,{get:()=>e[r],enumerable:!(f=x(e,r))||f.enumerable});return t};var h=(t,e,o)=>(o=t!=null?v(d(t)):{},T(e||!t||!t.__esModule?l(o,"default",{value:t,enumerable:!0}):o,t));var s=m((p,n)=>{var b=typeof p=="object"&&p&&!p.nodeType&&p,u=b&&typeof n=="object"&&n&&!n.nodeType&&n,j=u&&u.exports===b;function a(){return"beta"}a.value=j;u?((u.exports=a).beta=a,b.beta=a):globalThis.beta=a});var i=h(s());function g(){return i.default.value}export{g as run};"#;

/// [`MINIFIED_ESM_IMPORT_OF_ALIASED_MODULE`] with `--format=iife`.
const MINIFIED_IIFE_IMPORT_OF_ALIASED_MODULE: &str = r#"(()=>{var v=Object.create;var l=Object.defineProperty;var x=Object.getOwnPropertyDescriptor;var c=Object.getOwnPropertyNames;var d=Object.getPrototypeOf,y=Object.prototype.hasOwnProperty;var m=(t,e)=>()=>(e||t((e={exports:{}}).exports,e),e.exports);var T=(t,e,o,f)=>{if(e&&typeof e=="object"||typeof e=="function")for(let r of c(e))!y.call(t,r)&&r!==o&&l(t,r,{get:()=>e[r],enumerable:!(f=x(e,r))||f.enumerable});return t};var h=(t,e,o)=>(o=t!=null?v(d(t)):{},T(e||!t||!t.__esModule?l(o,"default",{value:t,enumerable:!0}):o,t));var s=m((p,n)=>{var b=typeof p=="object"&&p&&!p.nodeType&&p,u=b&&typeof n=="object"&&n&&!n.nodeType&&n,j=u&&u.exports===b;function a(){return"beta"}a.value=j;u?((u.exports=a).beta=a,b.beta=a):globalThis.beta=a});var i=h(s());function g(){return i.default.value}})();"#;

#[test]
fn esm_import_of_a_umd_module_becomes_an_import() {
    for bundle in [
        ESM_IMPORT_OF_UMD,
        MINIFIED_ESM_IMPORT_OF_UMD,
        MINIFIED_IIFE_IMPORT_OF_UMD,
        MINIFIED_ESM_IMPORT_OF_ALIASED_MODULE,
        MINIFIED_IIFE_IMPORT_OF_ALIASED_MODULE,
    ] {
        let (_, provider, entry) = commonjs_import_outputs(bundle);
        // The factory body runs as module code, and its tests read the
        // module's own `module`.
        assert!(!provider.contains("__wakaru_"), "{provider}");
        assert!(!provider.contains("export function"), "{provider}");
        assert!(
            provider.contains(r#"typeof module === "object""#),
            "{provider}"
        );
        assert!(
            provider
                .contains(r#"typeof module === "object" && typeof module.exports === "object""#)
                || provider.contains("module && !module.nodeType && module;"),
            "{provider}"
        );
        // The entry reads it through its default import, the
        // `module.exports` the factory set.
        assert!(entry.starts_with("import "), "{entry}");
        assert!(
            !entry.contains("* as") && !entry.contains(".default"),
            "{entry}"
        );
        for leftover in ["__esModule", "getOwnPropertyNames", "require"] {
            assert!(!entry.contains(leftover), "{leftover}:\n{entry}");
        }
    }
}

#[test]
fn commonjs_factory_with_another_module_use_stays_lazy() {
    // Edits of [`MINIFIED_ESM_IMPORT_OF_UMD`] and
    // [`MINIFIED_ESM_IMPORT_OF_ALIASED_MODULE`] (`f` and `n` are the module
    // parameters, `u` the local that holds the module object): a property a
    // CommonJS module object has and the factory's lacks, the module object
    // passed to a function, and the local read for such a property, or
    // assigned the module object through `||`, whose result is the object,
    // or written.
    let umd = |replacement: &str| {
        let original = r#"typeof f=="object"&&typeof f.exports=="object"?f.exports=e()"#;
        let bundle = MINIFIED_ESM_IMPORT_OF_UMD.replace(original, replacement);
        assert_ne!(bundle, MINIFIED_ESM_IMPORT_OF_UMD);
        (bundle, "l")
    };
    let free = |replacement: &str| {
        let original = "j=u&&u.exports===b;";
        let bundle = MINIFIED_ESM_IMPORT_OF_ALIASED_MODULE.replace(original, replacement);
        assert_ne!(bundle, MINIFIED_ESM_IMPORT_OF_ALIASED_MODULE);
        (bundle, "s")
    };
    for ((bundle, factory), kept) in [
        (
            umd(r#"typeof f=="object"&&typeof f.id=="string"?f.exports=e()"#),
            ".id",
        ),
        (umd(r#"typeof f=="object"&&f.hot?f.exports=e()"#), ".hot"),
        (
            umd(r#"typeof f=="object"&&typeof f.exports=="object"?f.exports=e(f)"#),
            "e(f)",
        ),
        (
            free("j=u&&u.exports===b,k=u&&u.require&&u.require(\"util\");"),
            ".require",
        ),
        (free("j=u&&u.exports===b,k=n||{};"), "|| {}"),
        (free("j=u&&u.exports===b;u=null;"), "u = null"),
    ] {
        let pairs = expect_unpack(&bundle, "bundle.js");
        assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
        let provider = module_code(&pairs, &format!("{factory}.js"));
        assert!(
            provider.contains(&format!("export function {factory}()")),
            "{provider}"
        );
        assert!(provider.contains(kept), "{kept}:\n{provider}");
        let entry = entry_code(&pairs);
        assert!(entry.contains(&format!("{factory}()")), "{entry}");
    }
}
#[test]
fn es_importer_of_a_marked_provider_that_stays_commonjs_reads_it_live() {
    // producer esbuild@0.25.12 --bundle --format=iife --minify: an ES module
    // imports a tsc-style CommonJS provider marked `__esModule`, whose
    // computed export write keeps it CommonJS. `bump()` reassigns
    // `exports.total`, and `__toESM`'s getter copy reads the new value:
    // Node prints `0,1,label:1` for the bundle and the output. A namespace
    // import would hold the value from when the provider loaded.
    let source = r#"(()=>{var b=Object.create;var i=Object.defineProperty;var c=Object.getOwnPropertyDescriptor;var p=Object.getOwnPropertyNames;var s=Object.getPrototypeOf,d=Object.prototype.hasOwnProperty;var f=(t,e)=>()=>(e||t((e={exports:{}}).exports,e),e.exports);var m=(t,e,r,u)=>{if(e&&typeof e=="object"||typeof e=="function")for(let a of p(e))!d.call(t,a)&&a!==r&&i(t,a,{get:()=>e[a],enumerable:!(u=c(e,a))||u.enumerable});return t};var j=(t,e,r)=>(r=t!=null?b(s(t)):{},m(e||!t||!t.__esModule?i(r,"default",{value:t,enumerable:!0}):r,t));var n=f(o=>{"use strict";Object.defineProperty(o,"__esModule",{value:!0});o.total=o.loadedAsScript=void 0;o.bump=x;o.default=y;o.loadedAsScript=typeof o=="object";o.total=0;o[globalThis.extraKey||"extra"]=!0;function x(){o.total=o.total+1}function y(){return"label:"+o.total}});var l=j(n());function g(){let t=l.total;return(0,l.bump)(),[t,l.total,(0,l.default)()].join()}globalThis.result=g();})();"#;
    let pairs = expect_unpack(source, "bundle.js");
    let provider = module_code(&pairs, "n.js");
    assert!(
        provider.contains("exports.total = exports.total + 1"),
        "the provider stays CommonJS:\n{provider}"
    );
    let entry = module_code(&pairs, "entry.js");
    for present in [
        r#"import n from "./n.js";"#,
        "n.total",
        "n.bump()",
        // The copy kept the marked provider's own `default`.
        "n.default()",
    ] {
        assert!(entry.contains(present), "missing `{present}`:\n{entry}");
    }
    assert!(!entry.contains("* as"), "{entry}");
    assert!(validate_output_modules(&pairs).is_empty());
}

#[test]
fn es_importer_of_an_unmarked_provider_that_stays_commonjs_reads_it_live() {
    // producer esbuild@0.25.12 --bundle --format=iife --minify: the provider
    // above without the `__esModule` marker, and the importer also reads
    // its default import, which `__toESM` set to `module.exports`. Node
    // prints `0,1,1` for the bundle and the output.
    let source = r#"(()=>{var p=Object.create;var i=Object.defineProperty;var b=Object.getOwnPropertyDescriptor;var c=Object.getOwnPropertyNames;var f=Object.getPrototypeOf,s=Object.prototype.hasOwnProperty;var m=(t,o)=>()=>(o||t((o={exports:{}}).exports,o),o.exports);var x=(t,o,r,n)=>{if(o&&typeof o=="object"||typeof o=="function")for(let a of c(o))!s.call(t,a)&&a!==r&&i(t,a,{get:()=>o[a],enumerable:!(n=b(o,a))||n.enumerable});return t};var d=(t,o,r)=>(r=t!=null?p(f(t)):{},x(o||!t||!t.__esModule?i(r,"default",{value:t,enumerable:!0}):r,t));var u=m(e=>{e.loadedAsScript=typeof e=="object";e.total=0;e[globalThis.extraKey||"extra"]=!0;e.bump=function(){e.total=e.total+1}});var l=d(u());function g(){let t=l.total;return(0,l.bump)(),[t,l.total,l.default.total].join()}globalThis.result=g();})();"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = module_code(&pairs, "entry.js");
    for present in [r#"import u from "./u.js";"#, "u.bump()", "u.total"] {
        assert!(entry.contains(present), "missing `{present}`:\n{entry}");
    }
    // `.default` of the copy was `module.exports`: the binding itself.
    assert!(
        !entry.contains("* as") && !entry.contains(".default"),
        "{entry}"
    );
}

#[test]
fn es_importer_of_a_provider_that_becomes_es_keeps_its_named_imports() {
    // producer esbuild@0.25.12 --bundle --format=iife --minify: the marked
    // provider without the computed write becomes an ES module, and the
    // importer reads its names as named imports.
    let source = r#"(()=>{var p=Object.create;var a=Object.defineProperty;var c=Object.getOwnPropertyDescriptor;var s=Object.getOwnPropertyNames;var b=Object.getPrototypeOf,d=Object.prototype.hasOwnProperty;var f=(t,o)=>()=>(o||t((o={exports:{}}).exports,o),o.exports);var m=(t,o,r,i)=>{if(o&&typeof o=="object"||typeof o=="function")for(let l of s(o))!d.call(t,l)&&l!==r&&a(t,l,{get:()=>o[l],enumerable:!(i=c(o,l))||i.enumerable});return t};var j=(t,o,r)=>(r=t!=null?p(b(t)):{},m(o||!t||!t.__esModule?a(r,"default",{value:t,enumerable:!0}):r,t));var n=f(e=>{"use strict";Object.defineProperty(e,"__esModule",{value:!0});e.total=e.loadedAsScript=void 0;e.bump=v;e.loadedAsScript=typeof e=="object";e.total=0;function v(){e.total=e.total+1}});var u=j(n());function y(){let t=u.total;return(0,u.bump)(),[t,u.total].join()}globalThis.result=y();})();"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = module_code(&pairs, "entry.js");
    assert!(
        entry.contains(r#"import { bump, total } from "./n.js";"#),
        "{entry}"
    );
}

/// esbuild@0.25 `--bundle --format=esm` of an entry that imports `b.js`
/// and `a.js`, where `a.js` calls `require("./dep.cjs")` in a function and
/// `dep.cjs` calls `require("./dep2.cjs")` in one: both factories keep
/// their cached callables, under their `.cjs` keys.
const LAZY_COMMONJS_CHAIN: &str = r#"var __getOwnPropNames = Object.getOwnPropertyNames;
var __commonJS = (cb, mod) => function __require() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};

// dep2.cjs
var require_dep2 = __commonJS({
  "dep2.cjs"(exports) {
    exports.twice = function(n) {
      return n * 2;
    };
  }
});

// dep.cjs
var require_dep = __commonJS({
  "dep.cjs"(exports) {
    var seen = 0;
    exports.use = function(n) {
      seen++;
      return require_dep2().twice(n) + seen;
    };
  }
});

// a.js
function useA(n) {
  return require_dep().use(n);
}
var nameA = "a";

// b.js
function runB() {
  return nameA + useA(5) + useA(6);
}

// entry.js
globalThis.sink = function() {
  return runB() + nameA;
};
"#;

/// esbuild@0.25 `--bundle --format=esm` of `export function run()` that
/// requires `left.cjs` and `right.cjs` in its body, where `right.cjs`
/// requires `left.cjs` at its top level and `left.cjs` requires
/// `right.cjs` in a function.
const LAZY_COMMONJS_CYCLE: &str = r#"var __getOwnPropNames = Object.getOwnPropertyNames;
var __commonJS = (cb, mod) => function __require() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};

// right.cjs
var require_right = __commonJS({
  "right.cjs"(exports) {
    var left = require_left();
    exports.name = "right";
    exports.peer = function() {
      return left.name;
    };
  }
});

// left.cjs
var require_left = __commonJS({
  "left.cjs"(exports) {
    exports.name = "left";
    exports.peer = function() {
      return require_right().name;
    };
  }
});

// entry.js
function run() {
  var l = require_left();
  return l.peer() + "/" + require_right().peer();
}
globalThis.sink = run;
export {
  run
};
"#;

/// esbuild@0.25 `--bundle --format=esm` of an entry that imports `a.js`
/// and `esmmod.js`, where `a.js` calls `require("./dep.cjs")` in a
/// function and `dep.cjs` requires the ES module `esmmod.js` at its top
/// level (`init_esmmod(), __toCommonJS(esmmod_exports)`).
const LAZY_COMMONJS_READS_ESM: &str = r#"var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __commonJS = (cb, mod) => function __require() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, { get: all[name], enumerable: true });
};
var __copyProps = (to, from, except, desc) => {
  if (from && typeof from === "object" || typeof from === "function") {
    for (let key of __getOwnPropNames(from))
      if (!__hasOwnProp.call(to, key) && key !== except)
        __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
  }
  return to;
};
var __toCommonJS = (mod) => __copyProps(__defProp({}, "__esModule", { value: true }), mod);

// esmmod.js
var esmmod_exports = {};
__export(esmmod_exports, {
  add: () => add,
  base: () => base
});
function add(n) {
  return base + n;
}
var base;
var init_esmmod = __esm({
  "esmmod.js"() {
    base = 40;
  }
});

// dep.cjs
var require_dep = __commonJS({
  "dep.cjs"(exports) {
    var m = (init_esmmod(), __toCommonJS(esmmod_exports));
    exports.use = function(n) {
      return m.add(n);
    };
  }
});

// a.js
function useA(n) {
  return require_dep().use(n);
}

// entry.js
init_esmmod();
globalThis.sink = function() {
  return useA(2) + ":" + base;
};
"#;

/// Unpacks `bundle` at every level, checks that every output is valid,
/// and returns the standard-level modules.
fn unpack_valid_at_every_level(bundle: &str) -> Vec<(String, String)> {
    let mut standard = Vec::new();
    for level in [
        wakaru_core::RewriteLevel::Minimal,
        wakaru_core::RewriteLevel::Standard,
        wakaru_core::RewriteLevel::Aggressive,
    ] {
        let output = unpack(
            bundle,
            DecompileOptions {
                level,
                ..Default::default()
            },
        )
        .expect("unpack should succeed");
        assert_eq!(
            validate_output_modules(&output.modules),
            vec![],
            "{level:?}: {:#?}",
            output.modules
        );
        if level == wakaru_core::RewriteLevel::Standard {
            standard = output.modules;
        }
    }
    standard
}

/// A cached callable named `.cjs` in a sloppy bundle: no ESM syntax, the
/// callable published on `exports` before anything runs.
fn assert_sloppy_commonjs_callable(provider: &str, name: &str) {
    assert!(
        !provider.contains("export ") && !provider.contains("import "),
        "{provider}"
    );
    assert!(
        provider.starts_with(&format!("exports.{name} = {name};\n")),
        "{provider}"
    );
    assert!(
        provider.contains(&format!("function {name}()")),
        "{provider}"
    );
}

#[test]
fn lazy_commonjs_factories_named_cjs_keep_callables_in_commonjs_files() {
    let pairs = unpack_valid_at_every_level(LAZY_COMMONJS_CHAIN);
    let dep = module_code(&pairs, "dep.cjs");
    assert_sloppy_commonjs_callable(dep, "require_dep");
    // The callable it calls comes from the other file's `require`.
    assert!(
        dep.contains("const { require_dep2 } = require(\"./dep2.cjs\");"),
        "{dep}"
    );
    assert_sloppy_commonjs_callable(module_code(&pairs, "dep2.cjs"), "require_dep2");
    let entry = entry_code(&pairs);
    assert!(entry.contains("from \"./dep.cjs\""), "{entry}");
}

#[test]
fn lazy_commonjs_factories_named_cjs_on_a_cycle_publish_their_callables_first() {
    let pairs = unpack_valid_at_every_level(LAZY_COMMONJS_CYCLE);
    for (file, name, other) in [
        ("left.cjs", "require_left", "require_right"),
        ("right.cjs", "require_right", "require_left"),
    ] {
        let code = module_code(&pairs, file);
        // The bundle has ES module syntax at its top level, so it ran strict.
        let code = code
            .strip_prefix("\"use strict\";\n")
            .unwrap_or_else(|| panic!("{file} is not strict: {code}"));
        assert_sloppy_commonjs_callable(code, name);
        let published = code.find(&format!("exports.{name} =")).unwrap();
        let required = code
            .find(&format!("const {{ {other} }} = require("))
            .unwrap_or_else(|| panic!("{file} does not require {other}: {code}"));
        assert!(published < required, "{code}");
    }
}

#[test]
fn lazy_commonjs_factory_named_cjs_that_reads_an_es_module_stays_in_the_entry() {
    // Its callable reads the bundle's `__toCommonJS` and the ES module's
    // initializer, which a CommonJS file cannot import: the factory keeps its
    // cached callable in the entry, and no `dep.cjs` is written.
    let pairs = unpack_valid_at_every_level(LAZY_COMMONJS_READS_ESM);
    assert!(
        pairs.iter().all(|(name, _)| !name.ends_with(".cjs")),
        "{pairs:#?}"
    );
    let entry = entry_code(&pairs);
    assert!(entry.contains("function require_dep()"), "{entry}");
}

#[test]
fn esbuild_leading_iife_locals_do_not_import_same_named_helpers() {
    // A leading shim IIFE declares nested functions whose minified names
    // match the bundle's top-level runtime helpers (`R` = defineProperty,
    // `v` = copyProps, `b` = the `__toESM` result). Inside the IIFE those
    // names resolve to the nested declarations, including a read that comes
    // before its hoisted declaration, so entry.js must not import them.
    let bundle = r#"(()=>{var a=globalThis;a.later=function(){return v(1)};function b(n){return n+1}function v(n){return b(n)}function R(){return v(2)}a.shim=R;})();
var R=Object.defineProperty;var G=Object.getOwnPropertyDescriptor;var K=Object.getOwnPropertyNames;var W=Object.getPrototypeOf,B=Object.prototype.hasOwnProperty;var z=Object.create;
var g=(e,t)=>()=>(t||e((t={exports:{}}).exports,t),t.exports),Q=(e,t)=>{for(var n in t)R(e,n,{get:t[n],enumerable:!0})},v=(e,t,n,r)=>{if(t&&typeof t=="object"||typeof t=="function")for(let o of K(t))!B.call(e,o)&&o!==n&&R(e,o,{get:()=>t[o],enumerable:!(r=G(t,o))||r.enumerable});return e},l=(e,t,n)=>(v(e,t,"default"),n&&v(n,t,"default")),w=(e,t,n)=>(n=e!=null?z(W(e)):{},v(t||!e||!e.__esModule?R(n,"default",{value:e,enumerable:!0}):n,e));
var U=g(u=>{"use strict";u.make=function(){return 2};u.label="x"});
var O=g((m,x)=>{"use strict";x.exports=U()});
var _={};Q(_,{default:()=>et,make:()=>Oe});
var b=w(O());l(_,w(O()));
var Oe=b.make,et=b.default;
export{Oe as make,et as default};
"#;
    for pairs in [
        expect_unpack_raw(bundle),
        expect_unpack(bundle, "bundle.js"),
    ] {
        let entry = &pairs
            .iter()
            .find(|(name, _)| name == "entry.js")
            .unwrap_or_else(|| panic!("entry not emitted: {pairs:#?}"))
            .1;
        for line in entry.lines().filter(|line| line.starts_with("import ")) {
            for name in ["R", "b", "v"] {
                assert!(
                    !line.contains(&format!("{{ {name},"))
                        && !line.contains(&format!(" {name},"))
                        && !line.contains(&format!(" {name} }}")),
                    "the IIFE's own `{name}` must not become an import: {entry}"
                );
            }
        }
        assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    }
}

#[test]
fn esbuild_scope_module_local_does_not_import_same_named_sibling_helper() {
    // `add` declares a nested `inner` that shares its name with a private
    // helper of the module `add` already imports from. The nested function
    // shadows it, so the import must not name the private helper.
    let bundle = r#"
var defProp = Object.defineProperty;
var __export = (target, all) => {
    for (var name in all)
        defProp(target, name, { get: all[name], enumerable: true });
};
var ns_a = {};
__export(ns_a, { greet: () => greet });
function inner() { return "hi"; }
function greet() { return inner(); }
var ns_b = {};
__export(ns_b, { add: () => add });
function add(a, b) { function inner() { return a; } return greet() + inner() + b; }
console.log(greet(), add(1, 2));
export { ns_a, ns_b };
"#;
    for pairs in [
        expect_unpack_raw(bundle),
        expect_unpack(bundle, "bundle.js"),
    ] {
        let ns_b = &pairs
            .iter()
            .find(|(name, _)| name == "ns_b.js")
            .unwrap_or_else(|| panic!("ns_b not split: {pairs:#?}"))
            .1;
        assert!(
            !ns_b
                .lines()
                .any(|line| line.starts_with("import ") && line.contains("inner")),
            "the nested `inner` must not become an import: {ns_b}"
        );
        assert_eq!(validate_output_modules(&pairs), vec![], "{pairs:#?}");
    }
}

/// The runtime helpers of rolldown@1.0.0-beta.9.
const ROLLDOWN_HELPERS: &str = r#"
var __create = Object.create;
var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getProtoOf = Object.getPrototypeOf;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __export = (target, all$1) => {
	for (var name in all$1) __defProp(target, name, {
		get: all$1[name],
		enumerable: true
	});
};
var __copyProps = (to, from, except, desc) => {
	if (from && typeof from === "object" || typeof from === "function") for (var keys = __getOwnPropNames(from), i = 0, n = keys.length, key; i < n; i++) {
		key = keys[i];
		if (!__hasOwnProp.call(to, key) && key !== except) __defProp(to, key, {
			get: ((k) => from[k]).bind(null, key),
			enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable
		});
	}
	return to;
};
var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {}, __copyProps(isNodeMode || !mod || !mod.__esModule ? __defProp(target, "default", {
	value: mod,
	enumerable: true
}) : target, mod));
"#;

/// Two modules re-exported as namespaces, as rolldown@1.0.0-beta.9 writes
/// them: `Box` reads both of its packages while the module loads or later,
/// and `label` reads its package only when called.
const ROLLDOWN_NAMESPACE_MODULES: &str = r#"
var shapes_exports = {};
__export(shapes_exports, {
	Box: () => Box,
	Dot: () => Dot
});
const Box = (0, dep_memo.memo)((p) => dep_view.default.createElement("div", p));
const Dot = () => dep_view.default.createElement("i");

var text_exports = {};
__export(text_exports, {
	label: () => label,
	title: () => title
});
function label(a) {
	return (0, dep_alpha.join)(a, "-");
}
function title(a) {
	return label(a).toUpperCase();
}

const all = (s) => s.split(";").map((k) => shapes_exports[k] || text_exports[k]);
exports.all = all;
Object.defineProperty(exports, 'shapes', {
  enumerable: true,
  get: function () {
    return shapes_exports;
  }
});
Object.defineProperty(exports, 'text', {
  enumerable: true,
  get: function () {
    return text_exports;
  }
});
"#;

fn assert_namespace_modules_import_their_packages(bundle: &str) {
    let raw_pairs = expect_unpack_raw(bundle);
    let raw_shapes = module_code(&raw_pairs, "shapes_exports.js");
    assert!(
        !raw_shapes.contains("dep-alpha"),
        "a module requires only what it reads:\n{raw_shapes}"
    );
    let raw_entry = entry_code(&raw_pairs);
    for leftover in ["require(", "__toESM"] {
        assert!(
            !raw_entry.contains(leftover),
            "nothing in the entry reads {leftover}:\n{raw_entry}"
        );
    }

    let pairs = expect_unpack(bundle, "bundle.js");
    assert_eq!(validate_output_modules(&pairs), vec![]);
    let shapes = module_code(&pairs, "shapes_exports.js");
    assert!(
        shapes.starts_with(
            "import * as dep_view from \"dep-view\";\nimport * as dep_memo from \"dep-memo\";\n"
        ),
        "{shapes}"
    );
    let text = module_code(&pairs, "text_exports.js");
    assert!(
        text.starts_with("import * as dep_alpha from \"dep-alpha\";\n"),
        "{text}"
    );
}

#[test]
fn cjs_namespace_modules_import_their_external_packages() {
    // producer rolldown@1.0.0-beta.9 `format: "cjs"`
    assert_namespace_modules_import_their_packages(&format!(
        r#"{ROLLDOWN_HELPERS}
const dep_view = __toESM(require("dep-view"));
const dep_memo = __toESM(require("dep-memo"));
const dep_alpha = __toESM(require("dep-alpha"));
{ROLLDOWN_NAMESPACE_MODULES}"#
    ));
}

#[test]
fn umd_namespace_modules_import_their_external_packages() {
    // producer rolldown@1.0.0-beta.9 `format: "umd"`
    assert_namespace_modules_import_their_packages(&format!(
        r#"(function(global, factory) {{
  typeof exports === 'object' && typeof module !== 'undefined' ?  factory(exports, require('dep-view'), require('dep-memo'), require('dep-alpha')) :
  typeof define === 'function' && define.amd ? define(['exports', 'dep-view', 'dep-memo', 'dep-alpha'], factory) :
  (global = typeof globalThis !== 'undefined' ? globalThis : global || self, factory((global.lib = {{}}), global.V,global.M,global.A));
}})(this, function(exports, dep_view, dep_memo, dep_alpha) {{
{ROLLDOWN_HELPERS}
dep_view = __toESM(dep_view);
dep_memo = __toESM(dep_memo);
dep_alpha = __toESM(dep_alpha);
{ROLLDOWN_NAMESPACE_MODULES}
}});"#
    ));
}

#[test]
fn external_package_the_entry_reads_stays_there_too() {
    let pairs = expect_unpack_raw(&format!(
        r#"{ROLLDOWN_HELPERS}
const dep_view = __toESM(require("dep-view"));
const dep_memo = __toESM(require("dep-memo"));
const dep_alpha = __toESM(require("dep-alpha"));
{ROLLDOWN_NAMESPACE_MODULES}
exports.joined = dep_alpha.join("a", "b");"#
    ));
    let entry = entry_code(&pairs);
    assert!(
        entry.contains(r#"dep_alpha = __toESM(require("dep-alpha"))"#),
        "{entry}"
    );
    assert!(!entry.contains("dep-view"), "{entry}");
    assert!(
        module_code(&pairs, "text_exports.js").contains(r#"require("dep-alpha")"#),
        "{pairs:#?}"
    );
}

#[test]
fn external_binding_with_another_write_or_a_path_is_not_copied() {
    // A second write means that the modules share the binding's state. A
    // relative path is relative to the bundle, not to the emitted module.
    // The modules import the one binding from the front module, or stay in the
    // entry when the front code assigns the bundle's own exports.
    for (external, owner) in [
        (
            r#"let dep_memo = require("dep-memo"); dep_memo = wrap(dep_memo);"#,
            "shared.js",
        ),
        (
            r#"let dep_memo = require("dep-memo"); exports.reset = () => { dep_memo = null; };"#,
            "entry.js",
        ),
        (
            r#"Object.defineProperty(exports, "memo", { get: () => 1 }); const dep_memo = require("./dep-memo.js");"#,
            "shared.js",
        ),
    ] {
        let pairs = expect_unpack_raw(&format!(
            r#"{ROLLDOWN_HELPERS}
const dep_view = __toESM(require("dep-view"));
{external}
const dep_alpha = __toESM(require("dep-alpha"));
{ROLLDOWN_NAMESPACE_MODULES}"#
        ));
        let declaring: Vec<&str> = pairs
            .iter()
            .filter(|(_, code)| code.contains("dep_memo = require("))
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(declaring, [owner], "{external}");
        assert!(
            !module_code(&pairs, "text_exports.js").contains("dep_memo"),
            "{external}"
        );
        let entry = entry_code(&pairs);
        assert!(entry.contains("exports.all = all"), "{entry}");
        assert_eq!(
            entry.contains(r#"defineProperty(exports, "memo""#),
            external.contains("\"memo\""),
            "{entry}"
        );
        if owner == "shared.js" {
            let shapes = module_code(&pairs, "shapes_exports.js");
            assert!(
                shapes.contains(r#"import { dep_memo, dep_view } from "./shared.js""#),
                "{shapes}"
            );
        } else {
            assert!(
                pairs.iter().all(|(name, _)| name != "shapes_exports.js"),
                "{pairs:#?}"
            );
        }
        assert!(
            validate_output_modules(&pairs)
                .iter()
                .all(|finding| finding.kind != OutputFindingKind::UnresolvedReference),
            "{external}"
        );
    }
}

#[test]
fn factory_with_a_sibling_the_entry_writes_keeps_its_module() {
    // producer esbuild@0.28.0 `--bundle --format=esm --minify`: `p` writes
    // `g`, and only an entry function writes `c`. The entry keeps `var c`
    // and writes nothing that `p`'s module owns.
    let bundle = r#"
var s=Object.defineProperty;var S=Object.getOwnPropertyDescriptor;var h=Object.getOwnPropertyNames;var q=Object.prototype.hasOwnProperty;var n=(o,t)=>()=>(o&&(t=o(o=0)),t);var f=(o,t)=>{for(var r in t)s(o,r,{get:t[r],enumerable:!0})},v=(o,t,r,u)=>{if(t&&typeof t=="object"||typeof t=="function")for(let e of h(t))!q.call(o,e)&&e!==r&&s(o,e,{get:()=>t[e],enumerable:!(u=S(t,e))||u.enumerable});return o};var z=o=>v(s({},"__esModule",{value:!0}),o);function i(o,t){l[o]=t}var l,d=n(()=>{l={};window.table=l});function E(){return window.localStorage.getItem(g)==="true"}function x(){return c===void 0&&(c=E()),c}var g,c,p=n(()=>{d();g="dev_tool";i("toggle",()=>window.localStorage.setItem(g,"true"))});var k,y,m,b=n(()=>{d();({a:k,b:y}=window.settings),m=class{get[y](){return k}};i("feature",m)});var A={};var I=n(()=>{p();b();window.booted=!0});p();var w={};f(w,{one:()=>K,uno:()=>Y});var K=1,Y=()=>1;var a={};f(a,{deux:()=>_,zwei:()=>j});var _=2,j=()=>2;x()&&(window.ns=[w,a]);window.boot=()=>{I()};
"#;
    let pairs = expect_unpack_raw(bundle);
    let mut names = module_names(&pairs);
    names.sort_unstable();
    assert_eq!(
        names,
        ["I.js", "a.js", "b.js", "d.js", "entry.js", "p.js", "w.js"]
    );
    let entry = entry_code(&pairs);
    assert!(entry.contains("var c;"), "{entry}");
    assert!(
        entry.contains(r#"import { g, p } from "./p.js";"#),
        "{entry}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
    assert_eq!(
        validate_output_modules(&expect_unpack(bundle, "bundle.js")),
        vec![]
    );
}

#[test]
fn demoted_factory_keeps_the_state_declared_beside_it() {
    // The entry writes `x` together with its own `seen`, so `a` and the
    // factories that call it return to the entry. `y`, `A` and `r` are
    // declared beside `b`, and no entry code reads them.
    let bundle = r#"
var i=(o,t)=>()=>(o&&(t=o(o=0)),t);var d=(o,t)=>{for(var n in t)Object.defineProperty(o,n,{get:t[n],enumerable:!0})};
var x,a=i(()=>{x="dev"});var y,A,r,b=i(()=>{a();({a:y,b:A}=window.settings),r=class{get[A](){return y+x}}});var S=i(()=>{a();b();window.booted=!0});
var f={};d(f,{one:()=>Y,uno:()=>_});var Y=1,_=()=>1;var m={};d(m,{deux:()=>j,zwei:()=>k});var j=2,k=()=>2;
var seen=0;a();if(window.reset){x=null;seen++}window.ns=[f,m,seen];window.boot=()=>{S()};
"#;
    let pairs = expect_unpack_raw(bundle);
    let entry = entry_code(&pairs);
    assert!(entry.contains("function b()"), "{entry}");
    assert_eq!(entry.matches("var y, A, r;").count(), 1, "{entry}");
    assert_eq!(entry.matches("var x;").count(), 1, "{entry}");
    assert_eq!(validate_output_modules(&pairs), vec![]);
    assert_eq!(
        validate_output_modules(&expect_unpack(bundle, "bundle.js")),
        vec![]
    );
}

#[test]
fn lazy_module_imports_an_initializer_merged_into_a_scope_module() {
    // producer esbuild@0.28.0 `--bundle --format=esm --minify`: `n`, the
    // initializer of a module whose state `t` another module's function
    // writes, moves into that module. The module that `import()` loads calls
    // `n` and reads only `t`.
    let bundle = r#"
var w=Object.defineProperty;var u=(r,o)=>()=>(r&&(o=r(r=0)),o);var p=(r,o)=>{for(var m in o)w(r,m,{get:o[m],enumerable:!0})};function e(r){return t.wrap?t.wrap(r):r}function a(r){t=r}var t,n=u(()=>{t={};t.version=1});var c={};p(c,{describe:()=>h});function h(r){return"debug "+r}var d=u(()=>{n();t.debug=!0});var i={};p(i,{name:()=>x,start:()=>f});n();function f(){return a({wrap:r=>[r]}),e(1)}var x="ns";f();var s={};p(s,{three:()=>g,two:()=>b});n();var b=()=>e(2),g=3;window.ns=[i,s];globalThis.DEBUG&&await Promise.resolve().then(()=>(d(),c));
"#;
    let pairs = expect_unpack_raw(bundle);
    let lazy = module_code(&pairs, "d.js");
    assert!(
        lazy.starts_with(r#"import { n, t } from "./i.js";"#),
        "{lazy}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
    assert_eq!(
        validate_output_modules(&expect_unpack(bundle, "bundle.js")),
        vec![]
    );
}

#[test]
fn scope_module_imports_an_initializer_of_another_scope_module_once() {
    // producer esbuild@0.28.0 `--bundle --format=esm --minify`: `f` uses both
    // `p`, a function of the scope module `a`, and `i`, an initializer that
    // moves into `a`.
    let bundle = r#"
var x=Object.defineProperty;var s=(r,e)=>()=>(r&&(e=r(r=0)),e);var m=(r,e)=>{for(var u in e)x(r,u,{get:e[u],enumerable:!0})};var o,n=s(()=>{o=window.base||{};o.ready=!0});function p(r){return t.wrap?t.wrap(r):r}function c(r){t=r}var t,i=s(()=>{n();t={};t.version=o.version});var b={};m(b,{describe:()=>v});function v(r){return o.name+r}var d=s(()=>{n();i();t.debug=!0});var a={};m(a,{name:()=>h,start:()=>w});n();i();function w(){return c({wrap:r=>[r,o]}),p(1)}var h="ns";w();var f={};m(f,{three:()=>g,two:()=>l});i();var l=()=>p(2),g=3;window.ns=[a,f];globalThis.DEBUG&&await Promise.resolve().then(()=>(d(),b));
"#;
    let pairs = expect_unpack_raw(bundle);
    let imports: Vec<&str> = module_code(&pairs, "f.js")
        .lines()
        .filter(|line| line.starts_with("import "))
        .collect();
    assert_eq!(imports, vec![r#"import { i, p } from "./a.js";"#]);
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

/// producer esbuild@0.24.0 `--bundle --format=esm`: a JSON file that is only
/// required is a CommonJS module, and one a lazy ES module imports is an
/// `__esm` module.
#[test]
fn esbuild_json_modules_are_named_as_javascript_files() {
    let source = r#"
var __getOwnPropNames = Object.getOwnPropertyNames;
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __commonJS = (cb, mod) => function __require() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};
var require_messages = __commonJS({
  "src/messages.json"(exports, module) {
    module.exports = { hello: "hi" };
  }
});
var info_default;
var init_info = __esm({
  "src/info.json"() {
    info_default = { version: "1.2.3" };
  }
});
var label;
var init_label = __esm({
  "src/label.ts"() {
    init_info();
    label = info_default.version + "!";
  }
});
init_label();
console.log(label, require_messages().hello);
"#;
    for modules in [
        expect_unpack(source, "bundle.js"),
        expect_unpack_raw(source),
    ] {
        let names: Vec<&str> = modules.iter().map(|(name, _)| name.as_str()).collect();
        for expected in ["src/messages.json.js", "src/info.json.js", "src/label.ts"] {
            assert!(names.contains(&expected), "missing {expected}: {names:?}");
        }
        assert!(
            validate_output_modules(&modules).is_empty(),
            "imports should follow the names: {modules:#?}"
        );
    }
}
