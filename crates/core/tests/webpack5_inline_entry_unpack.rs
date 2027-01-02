//! Webpack 5 inlines the entry module into the bootstrap tail when it doesn't
//! need an IIFE wrapper: `var __webpack_exports__ = {};` followed by the entry
//! statements. These bundles previously produced no entry.js.

use crate::common::assert_eq_normalized;
use wakaru_core::driver::test_support::{unpack, unpack_files, UnpackInput};
use wakaru_core::unpacker::webpack5;
use wakaru_core::{validate_output_modules, DecompileOptions};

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

fn entry_of(pairs: &[(String, String)]) -> &str {
    &pairs
        .iter()
        .find(|(name, _)| name == "entry.js")
        .unwrap_or_else(|| {
            panic!(
                "entry.js should exist, got {:?}",
                pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
            )
        })
        .1
}

#[test]
fn webpack5_inline_startup_becomes_entry_module() {
    let source = r#"
(() => {
    var __webpack_modules__ = ({
        1: ((__unused_webpack_module, exports) => {
            exports.greet = function (name) { return "hi " + name; };
        }),
        2: ((__unused_webpack_module, exports, __webpack_require__) => {
            var dep = __webpack_require__(1);
            exports.shout = function () { return dep.greet("x"); };
        })
    });
    var __webpack_module_cache__ = {};
    function __webpack_require__(moduleId) {
        var cachedModule = __webpack_module_cache__[moduleId];
        if (cachedModule !== undefined) {
            return cachedModule.exports;
        }
        var module = __webpack_module_cache__[moduleId] = { exports: {} };
        __webpack_modules__[moduleId](module, module.exports, __webpack_require__);
        return module.exports;
    }
    var __webpack_exports__ = {};
    var lib = __webpack_require__(2);
    console.log(lib.shout());
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);

    assert!(
        entry.contains("./module-2.js"),
        "entry should require ./module-2.js, got:\n{entry}"
    );
    assert!(
        !entry.contains("__webpack_module_cache__") && !entry.contains("cachedModule"),
        "entry must not contain runtime code, got:\n{entry}"
    );
}

#[test]
fn webpack5_startup_iife_with_early_return_restores_the_entry_boundary() {
    let source = r#"
(() => {
    var __webpack_modules__ = ({
        1: ((__unused_webpack_module, exports) => {
            exports.value = 42;
        })
    });
    var __webpack_module_cache__ = {};
    function __webpack_require__(moduleId) {
        var cachedModule = __webpack_module_cache__[moduleId];
        if (cachedModule !== undefined) {
            return cachedModule.exports;
        }
        var module = __webpack_module_cache__[moduleId] = { exports: {} };
        __webpack_modules__[moduleId](module, module.exports, __webpack_require__);
        return module.exports;
    }
    (() => {
        if (window.FAST_CMP_SCRIPT_LOADED) return;
        window.FAST_CMP_SCRIPT_LOADED = true;
        var dep = __webpack_require__(1);
        console.log(dep.value);
    })();
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    assert_eq!(
        pairs.len(),
        2,
        "the bundle should remain unpacked: {pairs:#?}"
    );
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js")
            && entry.contains("FAST_CMP_SCRIPT_LOADED")
            && entry.contains("return;")
            && (entry.contains("(()=>{") || entry.contains("(() =>")),
        "imports should stay top-level while startup control flow regains a boundary:\n{entry}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

/// When the startup body keeps a guarding `return` *and* ESM recovery finds an
/// export, the boundary cannot be restored (the export would move outside the
/// guarded flow). The module must degrade to its extracted body plus a failed
/// diagnostic instead of emitting ESM that cannot parse.
#[test]
fn webpack5_startup_with_unrestorable_boundary_falls_back_to_extracted_source() {
    let source = r#"
(() => {
    var __webpack_modules__ = ({
        1: ((__unused_webpack_module, exports) => {
            exports.value = 42;
        })
    });
    var __webpack_module_cache__ = {};
    function __webpack_require__(moduleId) {
        var cachedModule = __webpack_module_cache__[moduleId];
        if (cachedModule !== undefined) {
            return cachedModule.exports;
        }
        var module = __webpack_module_cache__[moduleId] = { exports: {} };
        __webpack_modules__[moduleId](module, module.exports, __webpack_require__);
        return module.exports;
    }
    (() => {
        // No statement before the require is a hoisting barrier, so the
        // require becomes an import and the module needs ESM.
        if (window.FLAG_LOADED) return;
        var dep = __webpack_require__(1);
        module.exports = dep;
    })();
})();
"#;

    let output = unpack(
        source,
        DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    let entry = &output
        .modules
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry.js should exist")
        .1;
    assert!(
        entry.contains("return;")
            && entry.contains("module.exports")
            && !entry.contains("export default"),
        "the extracted startup body must be preserved instead of invalid ESM:\n{entry}"
    );
    assert!(
        output.warnings.iter().any(|warning| {
            warning.filename == "entry.js"
                && warning.kind == wakaru_core::UnpackWarningKind::DecompileFailed
        }),
        "the unrestorable boundary must be reported as a failed module: {:?}",
        output.warnings
    );
    let dependency = &output
        .modules
        .iter()
        .find(|(name, _)| name == "module-1.js")
        .expect("module-1.js should exist")
        .1;
    assert!(
        dependency.contains("export const value = 42;"),
        "sibling modules stay fully recovered:\n{dependency}"
    );
}

/// The same guarded startup with a global write before the require: the
/// write is a hoisting barrier, so the require stays a call and the entry
/// stays CommonJS, with the guard and the write still ahead of the load.
#[test]
fn webpack5_guarded_startup_with_a_barrier_stays_commonjs() {
    let source = r#"
(() => {
    var __webpack_modules__ = ({
        1: ((__unused_webpack_module, exports) => {
            exports.value = 42;
        })
    });
    var __webpack_module_cache__ = {};
    function __webpack_require__(moduleId) {
        var cachedModule = __webpack_module_cache__[moduleId];
        if (cachedModule !== undefined) {
            return cachedModule.exports;
        }
        var module = __webpack_module_cache__[moduleId] = { exports: {} };
        __webpack_modules__[moduleId](module, module.exports, __webpack_require__);
        return module.exports;
    }
    (() => {
        if (window.FLAG_LOADED) return;
        window.FLAG_LOADED = true;
        var dep = __webpack_require__(1);
        module.exports = dep;
    })();
})();
"#;

    let output = unpack(
        source,
        DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    let entry = &output
        .modules
        .iter()
        .find(|(name, _)| name == "entry.js")
        .expect("entry.js should exist")
        .1;
    assert!(
        !entry.contains("import ") && !entry.contains("export "),
        "{entry}"
    );
    let guard = entry.find("window.FLAG_LOADED)").expect("guard kept");
    let write = entry.find("window.FLAG_LOADED = true").expect("write kept");
    let load = entry
        .find(r#"require("./module-1.js")"#)
        .expect("require kept");
    assert!(guard < write && write < load, "{entry}");
    assert!(entry.contains("module.exports = dep"), "{entry}");
    assert!(
        !output
            .warnings
            .iter()
            .any(|warning| warning.kind == wakaru_core::UnpackWarningKind::DecompileFailed),
        "{:?}",
        output.warnings
    );
}

#[test]
fn webpack5_inline_startup_works_with_array_modules() {
    let source = r#"
(() => {
    var __webpack_modules__ = ([
        ,
        ((__unused_webpack_module, exports) => {
            exports.first = function () { return 1; };
        }),
        ((__unused_webpack_module, exports, __webpack_require__) => {
            var dep = __webpack_require__(1);
            exports.second = function () { return dep.first() + 1; };
        })
    ]);
    var __webpack_module_cache__ = {};
    function __webpack_require__(moduleId) {
        var cachedModule = __webpack_module_cache__[moduleId];
        if (cachedModule !== undefined) {
            return cachedModule.exports;
        }
        var module = __webpack_module_cache__[moduleId] = { exports: {} };
        __webpack_modules__[moduleId](module, module.exports, __webpack_require__);
        return module.exports;
    }
    var __webpack_exports__ = {};
    var lib = __webpack_require__(2);
    console.log(lib.second());
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);

    assert!(
        entry.contains("./module-2.js"),
        "entry should require ./module-2.js, got:\n{entry}"
    );
}

#[test]
fn webpack5_inline_startup_with_mangled_names_and_merged_decls() {
    // Minified shape: mangled require binding, exports declarator merged with
    // the first entry declarator (`var o = {}, e = r(7);`).
    let source = r#"
(() => {
    var t = {
        7: (t, e) => {
            e.mix = function (a, b) { return a + b; }
        },
        9: (t, e, r) => {
            var n = r(7);
            e.run = function () { return n.mix(2, 3); }
        }
    };
    var n = {};
    function r(e) {
        var o = n[e];
        if (o !== undefined) return o.exports;
        var i = n[e] = { exports: {} };
        return t[e](i, i.exports, r), i.exports;
    }
    var o = {}, e = r(9);
    console.log(e.run());
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);

    assert!(
        entry.contains("./module-9.js"),
        "mangled require calls should be rewritten, got:\n{entry}"
    );
    assert!(
        !entry.contains("exports:"),
        "entry must not contain the runtime module cache, got:\n{entry}"
    );
}

#[test]
fn webpack5_inline_startup_rewrites_exports_binding() {
    // A real exports anchor is populated through webpack's export helpers
    // (`require.r` / `require.d`), which is what marks it as the exports object.
    let source = r#"
(() => {
    var __webpack_modules__ = ({
        3: ((__unused_webpack_module, exports) => {
            exports.value = 5;
        })
    });
    var __webpack_module_cache__ = {};
    function __webpack_require__(moduleId) {
        var cachedModule = __webpack_module_cache__[moduleId];
        if (cachedModule !== undefined) {
            return cachedModule.exports;
        }
        var module = __webpack_module_cache__[moduleId] = { exports: {} };
        __webpack_modules__[moduleId](module, module.exports, __webpack_require__);
        return module.exports;
    }
    var __webpack_exports__ = {};
    __webpack_require__.r(__webpack_exports__);
    __webpack_require__.d(__webpack_exports__, { doubled: () => doubled });
    var dep = __webpack_require__(3);
    var doubled = dep.value * 2;
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);

    assert!(
        !entry.contains("__webpack_exports__"),
        "the exports binding should be normalized, got:\n{entry}"
    );
    assert!(
        entry.contains("./module-3.js"),
        "the import should be recovered, got:\n{entry}"
    );
}

#[test]
fn webpack5_inline_startup_without_exports_anchor() {
    // Minifiers drop the unused `var __webpack_exports__ = {}` anchor, and pack
    // the runtime member assignments into a single comma sequence. The entry is
    // whatever follows the last runtime definition and calls the require binding.
    let source = r#"
(() => {
    var e = [
        ,
        (e, t) => { t.mix = function (a, b) { return a + b; }; },
        (e, t, r) => { var n = r(1); t.run = function () { return n.mix(2, 3); }; }
    ];
    var t = {};
    function r(o) {
        var n = t[o];
        if (n !== undefined) return n.exports;
        var c = t[o] = { exports: {} };
        return e[o](c, c.exports, r), c.exports;
    }
    r.m = e, r.d = (e, t) => {}, (() => {})();
    var o = r(2);
    console.log(o.run());
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);

    assert!(
        entry.contains("./module-2.js"),
        "no-anchor entry should require ./module-2.js, got:\n{entry}"
    );
    assert!(
        !entry.contains("exports:") && !entry.contains("r.m ="),
        "entry must not include runtime code, got:\n{entry}"
    );
}

/// The shape webpack 5.101.3 emits in production for an ESM app with no npm
/// dependencies and one `import()` chunk: the app code is concatenated into
/// the runtime, so the bootstrap's own module table is empty (`r={}`).
const EMPTY_TABLE_ENTRY: &str = r##"(()=>{"use strict";var e,t,r={},o={};function n(e){var t=o[e];if(void 0!==t)return t.exports;var a=o[e]={exports:{}};return r[e](a,a.exports,n),a.exports}n.m=r,n.d=(e,t)=>{for(var r in t)n.o(t,r)&&!n.o(e,r)&&Object.defineProperty(e,r,{enumerable:!0,get:t[r]})},n.f={},n.e=e=>Promise.all(Object.keys(n.f).reduce((t,r)=>(n.f[r](e,t),t),[])),n.u=e=>e+".lazy-beta.js",n.o=(e,t)=>Object.prototype.hasOwnProperty.call(e,t),e={},t="app:",n.l=(r,o)=>{var c=document.createElement("script");c.src=r,c.onload=c.onerror=o,e[r]=[o],document.head.appendChild(c)},n.p="/",(()=>{var e={1:0};n.f.j=(t,r)=>{var o=n.o(e,t)?e[t]:void 0;if(0!==o)if(o)r.push(o[2]);else{var a=new Promise((r,n)=>o=e[t]=[r,n]);r.push(o[2]=a);var i=n.p+n.u(t),c=new Error;n.l(i,r=>{n.o(e,t)&&(o=e[t],0!==o&&(e[t]=void 0),o&&(c.name="ChunkLoadError",o[1](c)))})}};var t=(t,r)=>{var o,a,[i,c,s]=r,u=0;if(i.some(t=>0!==e[t])){for(o in c)n.o(c,o)&&(n.m[o]=c[o]);s&&s(n)}for(t&&t(r);u<i.length;u++)a=i[u],n.o(e,a)&&e[a]&&e[a][0](),e[a]=0},r=self.webpackChunkapp=self.webpackChunkapp||[];r.forEach(t.bind(null,0)),r.push=t.bind(null,r.push.bind(r))})();const a=new class{items=[];add(e){this.items.push(e)}total(){return this.items.length}};document.querySelector("#first").addEventListener("click",()=>{a.add("first-item")}),document.querySelector("#second").addEventListener("click",async()=>{const{second:e}=await n.e(300).then(n.bind(n,300));e(a)})})();"##;

const EMPTY_TABLE_CHUNK: &str = r##"(self.webpackChunkapp=self.webpackChunkapp||[]).push([[300],{300:(e,o,t)=>{function c(e){return e.total()+"-second-result"}t.d(o,{second:()=>c})}}]);"##;

#[test]
fn webpack5_entry_with_empty_module_table_extracts_concatenated_app_code() {
    let pairs = expect_unpack(EMPTY_TABLE_ENTRY, "main.js");
    let entry = entry_of(&pairs);

    assert!(
        entry.contains("class") && entry.contains("first-item"),
        "entry should hold the concatenated app code, got:\n{entry}"
    );
    assert!(
        !entry.contains("exports:") && !entry.contains("ChunkLoadError"),
        "entry must not include runtime code, got:\n{entry}"
    );
}

#[test]
fn webpack5_entry_with_empty_module_table_unpacks_beside_its_chunk() {
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "main.js".into(),
                source: EMPTY_TABLE_ENTRY.into(),
            },
            UnpackInput {
                filename: "chunk.js".into(),
                source: EMPTY_TABLE_CHUNK.into(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("unpack should succeed");
    let names: Vec<&str> = output
        .modules
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert!(names.contains(&"entry.js"), "got {names:?}");
    assert!(
        output
            .modules
            .iter()
            .any(|(_, code)| code.contains("-second-result")),
        "the chunk module should be emitted, got {names:?}"
    );
}

#[test]
fn webpack5_empty_module_table_without_startup_is_not_a_bundle() {
    // Runtime only: nothing after the runtime to extract as the entry.
    let source = r#"
(() => {
    var r = {}, o = {};
    function n(e) {
        var t = o[e];
        if (t !== undefined) return t.exports;
        var a = o[e] = { exports: {} };
        return r[e](a, a.exports, n), a.exports;
    }
    n.m = r, n.u = (e) => e + ".js";
})();
"#;
    assert!(webpack5::detect_and_extract(source).is_none());
}

#[test]
fn empty_table_with_a_plain_dispatcher_is_not_a_bundle() {
    // An empty object indexed by a function is not webpack's require
    // lifecycle: no module-cache write and no returned `.exports`.
    let source = r#"
(() => {
    var handlers = {};
    function dispatch(name) {
        return handlers[name]();
    }
    handlers.ready = () => 1;
    console.log(dispatch("ready"));
})();
"#;
    assert!(webpack5::detect_and_extract(source).is_none());
}

#[test]
fn webpack5_inline_entry_local_is_not_mistaken_for_exports_anchor() {
    // Minifiers drop the real `__webpack_exports__` anchor. The entry here
    // opens with a real import followed by an ordinary empty-object local
    // (`const collector = {}`). The extractor must NOT treat that local as the
    // anchor — doing so discards the import and rewrites the local to `exports`.
    let source = r#"
(() => {
    var e = { 1: (m, x) => { x.A = 5; } };
    var t = {};
    function r(o) {
        var n = t[o];
        if (n !== undefined) return n.exports;
        var c = t[o] = { exports: {} };
        return e[o](c, c.exports, r), c.exports;
    }
    r.m = e;
    const dep = r(1);
    const collector = {};
    collector.value = dep.A;
    console.log(collector);
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);

    assert!(
        entry.contains("./module-1.js"),
        "the leading import must be preserved, got:\n{entry}"
    );
    assert!(
        !entry.contains("export const value") && !entry.contains("console.log(exports)"),
        "the entry local must not be rewritten to exports, got:\n{entry}"
    );
}

#[test]
fn webpack5_nested_export_helper_does_not_prove_outer_local_is_anchor() {
    // A nested `function helper(a) { r.d(a, ...) }` uses a *parameter* named
    // `a`, which must not be taken as evidence that an unrelated outer
    // `const a = {}` is webpack's exports object.
    let source = r#"
(() => {
    var e = { 1: (m, x) => { x.A = 5; } };
    var t = {};
    function r(o) {
        var n = t[o];
        if (n !== undefined) return n.exports;
        var c = t[o] = { exports: {} };
        return e[o](c, c.exports, r), c.exports;
    }
    r.m = e;
    const a = {};
    const dep = r(1);
    a.value = dep.A;
    function helper(a) { r.d(a, { x: () => 1 }); }
    console.log(a, helper);
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);

    assert!(
        entry.contains("./module-1.js"),
        "the import must be preserved, got:\n{entry}"
    );
    assert!(
        !entry.contains("export const value") && !entry.contains("console.log(exports"),
        "the outer local must not be rewritten to exports, got:\n{entry}"
    );
}

#[test]
fn webpack5_block_scoped_shadow_does_not_prove_outer_local_is_anchor() {
    // A nested block redeclares `a` with `const` and passes *that* binding to
    // `r.d`. Lexical shadowing means this is evidence about a different
    // variable — the unrelated outer `const a = {}` must not be rewritten to
    // exports.
    let source = r#"
(() => {
    var e = { 1: (m, x) => { x.A = 5; } };
    var t = {};
    function r(o) {
        var n = t[o];
        if (n !== undefined) return n.exports;
        var c = t[o] = { exports: {} };
        return e[o](c, c.exports, r), c.exports;
    }
    r.m = e;
    const a = {};
    const dep = r(1);
    a.value = dep.A;
    {
        const a = { local: true };
        r.d(a, { x: () => 1 });
    }
    console.log(a);
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);

    assert!(
        entry.contains("./module-1.js"),
        "the import must be preserved, got:\n{entry}"
    );
    assert!(
        !entry.contains("export const value") && !entry.contains("console.log(exports"),
        "the outer local must not be rewritten to exports, got:\n{entry}"
    );
}

#[test]
fn webpack5_catch_param_shadow_does_not_prove_outer_local_is_anchor() {
    // A catch clause parameter named `a` passed to `r.d` shadows the outer
    // binding just like a block-scoped `const` — it must not count as anchor
    // evidence for the outer `const a = {}`.
    let source = r#"
(() => {
    var e = { 1: (m, x) => { x.A = 5; } };
    var t = {};
    function r(o) {
        var n = t[o];
        if (n !== undefined) return n.exports;
        var c = t[o] = { exports: {} };
        return e[o](c, c.exports, r), c.exports;
    }
    r.m = e;
    const a = {};
    const dep = r(1);
    a.value = dep.A;
    try {
        throw { shadow: true };
    } catch (a) {
        r.d(a, { x: () => 1 });
    }
    console.log(a);
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);

    assert!(
        entry.contains("./module-1.js"),
        "the import must be preserved, got:\n{entry}"
    );
    assert!(
        !entry.contains("export const value") && !entry.contains("console.log(exports"),
        "the outer local must not be rewritten to exports, got:\n{entry}"
    );
}

#[test]
fn webpack5_named_class_expression_shadow_does_not_prove_anchor() {
    // A named class expression introduces its own binding, visible inside the
    // class body and static blocks. `class a { static { r.d(a, ...) } }` is
    // evidence about the class binding, not the unrelated outer
    // `const a = {}`.
    let source = r#"
(() => {
    var e = { 1: (m, x) => { x.A = 5; } };
    var t = {};
    function r(o) {
        var n = t[o];
        if (n !== undefined) return n.exports;
        var c = t[o] = { exports: {} };
        return e[o](c, c.exports, r), c.exports;
    }
    r.m = e;
    const a = {};
    const dep = r(1);
    a.value = dep.A;
    const C = class a {
        static { r.d(a, { x: () => 1 }); }
    };
    console.log(a, C);
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);

    assert!(
        entry.contains("./module-1.js"),
        "the import must be preserved, got:\n{entry}"
    );
    assert!(
        !entry.contains("export const value") && !entry.contains("console.log(exports"),
        "the outer local must not be rewritten to exports, got:\n{entry}"
    );
}

#[test]
fn webpack5_closure_helper_call_does_not_prove_anchor() {
    // A nested function capturing the outer `const a = {}` calls `r.d(a, ...)`
    // but may never run. Webpack emits export helpers in the startup scope
    // itself, so closure evidence must not prove the anchor — even though the
    // captured binding really is the outer one.
    let source = r#"
(() => {
    var e = { 1: (m, x) => { x.A = 5; } };
    var t = {};
    function r(o) {
        var n = t[o];
        if (n !== undefined) return n.exports;
        var c = t[o] = { exports: {} };
        return e[o](c, c.exports, r), c.exports;
    }
    r.m = e;
    const a = {};
    function helper() {
        r.d(a, { x: () => 1 });
    }
    const dep = r(1);
    a.value = dep.A;
    console.log(a, helper);
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);

    assert!(
        entry.contains("./module-1.js"),
        "the import must be preserved, got:\n{entry}"
    );
    assert!(
        !entry.contains("export const value") && !entry.contains("console.log(exports"),
        "the captured local must not be rewritten to exports, got:\n{entry}"
    );
}

#[test]
fn webpack5_no_startup_after_runtime_is_not_an_entry() {
    // If nothing after the runtime calls the require binding, no entry module
    // should be synthesized (modules still extract).
    let source = r#"
(() => {
    var e = [
        ,
        (e, t) => { t.value = 1; }
    ];
    var t = {};
    function r(o) {
        var n = t[o];
        if (n !== undefined) return n.exports;
        var c = t[o] = { exports: {} };
        return e[o](c, c.exports, r), c.exports;
    }
    r.m = e;
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    assert!(
        pairs.iter().any(|(name, _)| name == "module-1.js"),
        "modules should still extract, got {:?}",
        pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    assert!(
        !pairs.iter().any(|(name, _)| name == "entry.js"),
        "no entry.js should be synthesized without a startup call, got {:?}",
        pairs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
}

#[test]
fn arrow_require_with_array_table_recovers_entry() {
    // Arrow-bound require: detection plans the require function once and
    // entry extraction reuses the plan, so any accepted shape also recovers
    // its inline startup.
    let source = r#"
(() => {
    var __webpack_modules__ = [, (module, exports) => { exports.value = 7; }];
    var __webpack_module_cache__ = {};
    var __webpack_require__ = (moduleId) => {
        var cached = __webpack_module_cache__[moduleId];
        if (cached !== undefined) return cached.exports;
        var module = __webpack_module_cache__[moduleId] = { exports: {} };
        __webpack_modules__[moduleId](module, module.exports, __webpack_require__);
        return module.exports;
    };
    var __webpack_exports__ = {};
    var lib = __webpack_require__(1);
    console.log(lib.value);
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js"),
        "arrow-require startup must be recovered, got:\n{entry}"
    );
}

#[test]
fn fn_expr_require_with_object_table_recovers_entry() {
    // Object containers use the same lifecycle proof as arrays, and the
    // require-function planner must understand a var-bound function
    // expression.
    let source = r#"
(() => {
    var __webpack_modules__ = ({
        1: (module, exports) => { exports.value = 9; }
    });
    var __webpack_module_cache__ = {};
    var __webpack_require__ = function (moduleId) {
        var cached = __webpack_module_cache__[moduleId];
        if (cached !== undefined) return cached.exports;
        var module = __webpack_module_cache__[moduleId] = { exports: {} };
        __webpack_modules__[moduleId](module, module.exports, __webpack_require__);
        return module.exports;
    };
    var __webpack_exports__ = {};
    var lib = __webpack_require__(1);
    console.log(lib.value);
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js"),
        "fn-expr require startup must be recovered via the loose locate, got:\n{entry}"
    );
}

#[test]
fn ordinary_function_map_object_is_not_webpack5() {
    // Analytics-style scripts carry small object-literal method tables inside
    // a large IIFE. A function-valued object alone is not a webpack module
    // table without webpack's cache/invoke/return require lifecycle.
    let source = r#"
(function () {
    var handlers = {
        track: function (a, b, c) {
            return dispatcher.track(a, b, c);
        }
    };
    function Registry() {
        this.entries = {};
    }
    var dispatcher = new Registry();
    window.api = handlers;
})();
"#;

    let pairs = expect_unpack(source, "app.js");
    assert!(
        !pairs
            .iter()
            .any(|(name, _)| name.starts_with("module-") || name == "entry.js"),
        "ordinary function map must not unpack as webpack5, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
}

#[test]
fn directly_invoked_require_marks_called_module_as_entry() {
    // Some webpack/minifier combinations inline the entire require runtime as
    // the final IIFE and invoke it with the entry id. That function body is
    // runtime machinery, not a synthetic entry module.
    let source = r#"
(() => {
    var modules = {
        1: (module, exports) => {
            exports.value = 42;
        }
    };
    var cache = {};
    !function require(id) {
        var cached = cache[id];
        if (cached !== undefined) return cached.exports;
        var module = cache[id] = { exports: {} };
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }(1);
})();
"#;

    let output = unpack(
        source,
        DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    assert!(!output.has_errors(), "{:?}", output.warnings);
    let pairs = &output.modules;
    assert!(
        pairs.iter().any(|(name, _)| name == "module-1.js"),
        "the genuine webpack module must be extracted, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    assert!(
        !pairs.iter().any(|(name, _)| name == "entry.js"),
        "the require runtime body must not become entry.js, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    assert!(
        output
            .provenance
            .iter()
            .any(|module| module.filename == "module-1.js" && module.is_entry),
        "the directly supplied module id must be marked as entry: {:?}",
        output.provenance
    );
}

#[test]
fn assigned_directly_invoked_require_keeps_the_assignment_as_entry() {
    // `output.library` builds consume the entry's exports: the directly
    // invoked require runtime appears as an assignment right-hand side. The
    // runtime body is not entry code, but the assignment is.
    // shape: producer webpack@5.111.1 mode=production (Terser), entry assigned
    // to a global.
    let source = r#"
(() => {
    var modules = {
        1: (module, exports) => {
            exports.value = 42;
        }
    };
    var cache = {};
    window.lib = function require(id) {
        var cached = cache[id];
        if (cached !== undefined) return cached.exports;
        var module = cache[id] = { exports: {} };
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }(1);
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    assert!(
        pairs.iter().any(|(name, _)| name == "module-1.js"),
        "the genuine webpack module must be extracted, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    let entry = entry_of(&pairs);
    assert!(
        entry.contains(r#"import * as lib from "./module-1.js";"#)
            && entry.contains("window.lib = lib;"),
        "the library assignment must survive as an import of the entry module, got:\n{entry}"
    );
    assert!(
        !entry.contains("cache") && !entry.contains("exports: {}"),
        "the require runtime body must not become entry code, got:\n{entry}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn directly_invoked_require_assigned_to_a_bootstrap_local_stays_unsplit() {
    // The target reads a bootstrap binding; moved to entry.js it would be a
    // free reference, and dropping it would lose the assignment, so the
    // bundle is not split.
    let source = r#"
(() => {
    var modules = {
        1: (module, exports) => {
            exports.value = 42;
        }
    };
    var cache = {}, holder = {};
    holder.lib = function require(id) {
        var cached = cache[id];
        if (cached !== undefined) return cached.exports;
        var module = cache[id] = { exports: {} };
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }(1);
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    assert!(
        !pairs.iter().any(|(name, _)| name == "module-1.js"),
        "an assignment to a bootstrap local must keep the bundle whole, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
}

#[test]
fn sequenced_directly_invoked_require_keeps_the_sequence_as_entry() {
    // `output.library` commonjs2 adds `module.exports = {}` after the startup,
    // and Terser merges both into one comma sequence. The other element is
    // entry code and must survive next to the unrolled require.
    // shape: producer webpack@5.111.1 mode=production target=node
    // output.library.type=commonjs2 (Terser); sink renamed to `globalThis.lib`.
    let source = r#"(()=>{var r={574(r,e,i){var n=i(240);e.describe=n.describe,e.flag="inlined-require-entry"},240(r,e){e.describe=function(r){return"inlined-require-provider:"+r}}};const e={};globalThis.lib=function i(n){const t=e[n];if(void 0!==t)return t.exports;const o=e[n]={exports:{}};return r[n](o,o.exports,i),o.exports}(574),module.exports={}})();"#;

    let pairs = expect_unpack(source, "bundle.js");
    for name in ["module-240.js", "module-574.js"] {
        assert!(
            pairs.iter().any(|(file, _)| file == name),
            "{name} must be extracted, got {:?}",
            pairs.iter().map(|(file, _)| file).collect::<Vec<_>>()
        );
    }
    let entry = entry_of(&pairs);
    assert!(
        entry.contains(r#"from "./module-574.js""#) && entry.contains("globalThis.lib = lib;"),
        "the library assignment must survive as an import of the entry module, got:\n{entry}"
    );
    assert!(
        entry.contains("export default {};"),
        "the other sequence element must stay in entry.js, got:\n{entry}"
    );
    assert!(
        !entry.contains("exports: {}"),
        "the require runtime body must not become entry code, got:\n{entry}"
    );
}

#[test]
fn sequenced_bare_directly_invoked_require_keeps_the_other_elements() {
    // shape: hypothetical (a bare call as one element of the sequence).
    let source = r#"
(() => {
    var modules = {
        1: (module, exports) => {
            exports.value = 42;
        }
    };
    var cache = {};
    !function require(id) {
        var cached = cache[id];
        if (cached !== undefined) return cached.exports;
        var module = cache[id] = { exports: {} };
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }(1), globalThis.ready = true;
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    assert!(
        pairs.iter().any(|(name, _)| name == "module-1.js"),
        "the genuine webpack module must be extracted, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    let entry = entry_of(&pairs);
    assert!(
        entry.contains(r#""./module-1.js""#) && entry.contains("globalThis.ready = true"),
        "entry.js must load the entry module and keep the other element, got:\n{entry}"
    );
}

#[test]
fn directly_invoked_require_in_a_umd_factory_return_splits() {
    // Terser inlines the one-call startup into the UMD factory's return;
    // the returned `{}` is wrapper plumbing.
    // shape: producer webpack@5.111.1 mode=production target=node
    // output.library umd concatenateModules=false (Terser); sink renamed to
    // `globalThis.lib`.
    let source = r#"!function(e,t){"object"==typeof exports&&"object"==typeof module?module.exports=t():"function"==typeof define&&define.amd?define([],t):"object"==typeof exports?exports.Lib=t():e.Lib=t()}(global,()=>(()=>{var e={574(e,t,r){var o=r(240);t.describe=o.describe,t.name="umd-entry"},240(e,t){t.describe=function(e){return"umd-provider:"+e}}};const t={};return globalThis.lib=function r(o){const n=t[o];if(void 0!==n)return n.exports;const i=t[o]={exports:{}};return e[o](i,i.exports,r),i.exports}(574),{}})());"#;

    let pairs = expect_unpack(source, "bundle.js");
    for name in ["module-240.js", "module-574.js"] {
        assert!(
            pairs.iter().any(|(file, _)| file == name),
            "{name} must be extracted, got {:?}",
            pairs.iter().map(|(file, _)| file).collect::<Vec<_>>()
        );
    }
    let entry = entry_of(&pairs);
    assert!(
        entry.contains(r#"from "./module-574.js""#) && entry.contains("globalThis.lib = lib;"),
        "the library assignment must survive as an import of the entry module, got:\n{entry}"
    );
    assert!(
        !entry.contains("return") && !entry.contains("export default"),
        "the returned value is wrapper plumbing and must not become entry code, got:\n{entry}"
    );
}

/// webpack 5's minified runtime for an ES module library entry: the table,
/// the require function `t`, and the `.d`/`.o`/`.r` helpers, followed by
/// `startup`.
fn esm_library_bootstrap(startup: &str) -> String {
    format!(
        "var e={{574(e,r,t){{t.d(r,[\"U\",0,\"library-entry\"])}},240(e,r,t){{function o(e){{return\"library-provider:\"+e}}t.d(r,{{q:()=>o}})}}}};\
const r={{}};function t(o){{const n=r[o];if(void 0!==n)return n.exports;const i=r[o]={{exports:{{}}}};return e[o](i,i.exports,t),i.exports}}\
t.d=(e,r)=>{{for(var n in r)t.o(r,n)&&!t.o(e,n)&&Object.defineProperty(e,n,{{enumerable:!0,get:r[n]}})}},\
t.o=(e,r)=>Object.prototype.hasOwnProperty.call(e,r),\
t.r=e=>{{Object.defineProperty(e,Symbol.toStringTag,{{value:\"Module\"}}),Object.defineProperty(e,\"__esModule\",{{value:!0}})}};\
{startup}"
    )
}

#[test]
fn runtime_merged_into_a_umd_factory_return_is_not_entry_code() {
    // shape: producer webpack@5.111.1 mode=production target=web
    // output.library umd concatenateModules=false (Terser), CommonJS entry
    // that reads `module` beside an ES module.
    let wrap = |bootstrap: &str| {
        format!(
            r#"!function(e,t){{"object"==typeof exports&&"object"==typeof module?module.exports=t():"function"==typeof define&&define.amd?define([],t):"object"==typeof exports?exports.Lib=t():e.Lib=t()}}(self,()=>(()=>{{var e={{97(e,t,r){{var o=r(312);e.exports={{greet:o.greet}}}},312(e,t,r){{"use strict";function o(e){{return"hello "+e}}r.r(t),r.d(t,{{greet:()=>o}})}}}};const t={{}};function o(r){{const i=t[r];if(void 0!==i)return i.exports;const n=t[r]={{exports:{{}}}};return e[r](n,n.exports,o),n.exports}}{bootstrap}}})());"#
        )
    };
    let runtime = r#"o.d=(e,t)=>{for(var r in t)o.o(t,r)&&!o.o(e,r)&&Object.defineProperty(e,r,{enumerable:!0,get:t[r]})},o.o=(e,t)=>Object.prototype.hasOwnProperty.call(e,t),o.r=e=>{Object.defineProperty(e,"__esModule",{value:!0})}"#;
    for (startup, imports) in [
        ("o(97)", vec!["./module-97.js"]),
        ("o(312),o(97)", vec!["./module-312.js", "./module-97.js"]),
    ] {
        let pairs = expect_unpack(&wrap(&format!("return {runtime},{startup}")), "bundle.js");
        let entry = entry_of(&pairs);
        let expected: String = imports
            .iter()
            .map(|source| format!("import \"{source}\";\n"))
            .collect();
        assert_eq_normalized(entry, &expected);
    }
}

#[test]
fn umd_library_handing_its_exports_object_to_the_wrapper_drops_the_hand_off() {
    // An ES module entry marks its exports object and the factory returns
    // it; the return is UMD plumbing, so the object is the entry's exports.
    // shape: producer webpack@5.111.1 mode=production target=node
    // output.library umd concatenateModules=false (Terser), ES module entry;
    // sink renamed to `globalThis.lib`.
    let source = format!(
        "!function(e,r){{\"object\"==typeof exports&&\"object\"==typeof module?module.exports=r():\"function\"==typeof define&&define.amd?define([],r):\"object\"==typeof exports?exports.Lib=r():e.Lib=r()}}(global,()=>(()=>{{\"use strict\";{}}})());",
        esm_library_bootstrap(
            "let o={};t.r(o);var n=t(574),i=t(240);return globalThis.lib=Object.freeze({get describe(){return i.q},get name(){return n.U}}),o"
        )
    );

    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        !entry.contains("require.r") && !entry.contains("o;") && entry.contains("globalThis.lib"),
        "the exports object is the entry's own and its hand-off is gone, got:\n{entry}"
    );
}

#[test]
fn commonjs2_library_assigning_its_exports_object_drops_the_hand_off() {
    // shape: producer webpack@5.111.1 mode=production target=node
    // output.library commonjs2 concatenateModules=false (Terser), ES module
    // entry; sink renamed to `globalThis.lib`.
    let source = format!(
        "(()=>{{\"use strict\";{}}})();",
        esm_library_bootstrap(
            "let o={};t.r(o);var n=t(574);globalThis.lib=Object.freeze({get name(){return n.U}}),module.exports=o"
        )
    );

    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        !entry.contains("require.r")
            && !entry.contains("module.exports")
            && entry.contains("globalThis.lib"),
        "the exports object is the entry's own and its hand-off is gone, got:\n{entry}"
    );
}

#[test]
fn library_exports_object_read_before_the_hand_off_stays_a_local() {
    // shape: hypothetical (the entry also stores its exports object).
    let source = format!(
        "(()=>{{\"use strict\";{}}})();",
        esm_library_bootstrap(
            "let o={};t.r(o);var n=t(574);globalThis.keep=o,globalThis.lib=n.U,module.exports=o"
        )
    );

    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("let o = {}") && entry.contains("globalThis.keep = o"),
        "an anchor read elsewhere stays an entry local, got:\n{entry}"
    );
}

/// A library whose ES module entry needs strict mode: webpack runs the entry
/// in `(() => { "use strict"; … })()` between the exports object and the
/// hand-off. `startup` follows the runtime of [`esm_library_bootstrap`].
fn strict_entry_library(startup: &str) -> String {
    format!("(()=>{{{}}})();", esm_library_bootstrap(startup))
}

/// Asserts that `pairs` has an ES module entry exporting `names`, with no
/// export helper, hand-off, or entry wrapper left.
fn assert_library_entry_exports(pairs: &[(String, String)], names: &[&str]) {
    let entry = entry_of(pairs);
    for name in names {
        assert!(
            entry.contains(&format!("export const {name}"))
                || entry.contains(&format!("export function {name}"))
                || entry.contains(&format!("export {{ {name} }}")),
            "`{name}` should be an export of entry.js, got:\n{entry}"
        );
    }
    assert!(
        !entry.contains("require.")
            && !entry.contains("module.exports")
            && !entry.contains("exports.")
            && !entry.contains("__esModule")
            && !entry.contains("use strict"),
        "the hand-off and the wrapper should be gone, got:\n{entry}"
    );
    assert_eq!(validate_output_modules(pairs), vec![]);
}

#[test]
fn library_entry_wrapper_with_a_commonjs2_hand_off_becomes_the_entry() {
    // shape: producer webpack@5.113.0 mode=production target=node
    // output.library commonjs2 (Terser), ES module entry.
    let source = strict_entry_library(
        r#"let o={};(()=>{"use strict";t.r(o),t.d(o,{kind:()=>s,run:()=>n});var e=t(240);function n(){return e.q("run")}const s="shapes";globalThis.result=[n(),s].join()})(),module.exports=o"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    assert_library_entry_exports(&pairs, &["run", "kind"]);
}

#[test]
fn library_entry_wrapper_with_a_commonjs_hand_off_becomes_the_entry() {
    // The copy loop's `s` is not the wrapper's `const s`.
    // shape: producer webpack@5.113.0 mode=production target=node
    // output.library commonjs (Terser), ES module entry.
    let source = strict_entry_library(
        r#"let o={};(()=>{"use strict";t.r(o),t.d(o,{kind:()=>s,run:()=>n});var e=t(240);function n(){return e.q("run")}const s="shapes";globalThis.result=[n(),s].join()})();const n=exports;for(var s in o)n[s]=o[s];o.__esModule&&Object.defineProperty(n,"__esModule",{value:!0})"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    assert_library_entry_exports(&pairs, &["run", "kind"]);
}

#[test]
fn library_entry_wrapper_with_a_commonjs_static_hand_off_becomes_the_entry() {
    // Terser moves the wrapper and the named copies into the loop's head.
    // shape: producer webpack@5.113.0 mode=production target=node
    // output.library commonjs-static (Terser), ES module entry.
    let source = strict_entry_library(
        r#"let o={};for(var n in(()=>{"use strict";t.r(o),t.d(o,{kind:()=>s,run:()=>n});var e=t(240);function n(){return e.q("run")}const s="shapes";globalThis.result=[n(),s].join()})(),exports.kind=o.kind,exports.run=o.run,o)-1===["kind","run"].indexOf(n)&&(exports[n]=o[n]);Object.defineProperty(exports,"__esModule",{value:!0})"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    assert_library_entry_exports(&pairs, &["run", "kind"]);
}

#[test]
fn unminified_library_entry_wrapper_hand_offs_become_the_entry() {
    // A nested `module` parameter is not the `module` the hand-off writes.
    // shape: producer webpack@5.113.0 mode=production target=node
    // optimization.minimize=false, output.library commonjs2 / commonjs /
    // commonjs-static, ES module entry.
    let hand_offs = [
        "module.exports = __webpack_exports__;",
        r#"const __webpack_export_target__ = exports;
for(var __webpack_i__ in __webpack_exports__) __webpack_export_target__[__webpack_i__] = __webpack_exports__[__webpack_i__];
if(__webpack_exports__.__esModule) Object.defineProperty(__webpack_export_target__, "__esModule", { value: true });"#,
        r#"exports.kind = __webpack_exports__.kind;
exports.run = __webpack_exports__.run;
for(var __webpack_i__ in __webpack_exports__) {
  if (["kind","run"].indexOf(__webpack_i__) === -1) {
    exports[__webpack_i__] = __webpack_exports__[__webpack_i__];
  }
}
Object.defineProperty(exports, "__esModule", { value: true });"#,
    ];
    for hand_off in hand_offs {
        let source = strict_entry_library(&format!(
            r#"let __webpack_exports__ = {{}};
(() => {{
"use strict";
t.r(__webpack_exports__);
t.d(__webpack_exports__, {{ kind: () => kind, run: () => run }});
var shapes = t(240);
function counter(module) {{ return module.id; }}
function run() {{ return shapes.q(counter({{ id: "run" }})); }}
const kind = "shapes";
globalThis.result = [run(), kind].join();
}})();
{hand_off}"#
        ));
        let pairs = expect_unpack(&source, "bundle.js");
        assert_library_entry_exports(&pairs, &["run", "kind"]);
    }
}

#[test]
fn inline_library_entry_with_a_commonjs_or_commonjs_static_hand_off_becomes_the_entry() {
    // shape: producer webpack@5.113.0 mode=production target=node
    // concatenateModules=false, output.library commonjs / commonjs-static
    // (Terser), ES module entry over ES module providers only.
    for startup in [
        r#"let o={};t.r(o),t.d(o,{kind:()=>s,run:()=>l});var n=t(240);function l(){return n.q("run")}const s="shapes";globalThis.result=[l(),s].join();const i=exports;for(var a in o)i[a]=o[a];o.__esModule&&Object.defineProperty(i,"__esModule",{value:!0})"#,
        r#"let o={};t.r(o),t.d(o,{kind:()=>s,run:()=>i});var n=t(240);function i(){return n.q("run")}const s="shapes";for(var u in globalThis.result=[i(),s].join(),exports.kind=o.kind,exports.run=o.run,o)-1===["kind","run"].indexOf(u)&&(exports[u]=o[u]);Object.defineProperty(exports,"__esModule",{value:!0})"#,
    ] {
        let source = format!(
            "(()=>{{\"use strict\";{}}})();",
            esm_library_bootstrap(startup)
        );
        let pairs = expect_unpack(&source, "bundle.js");
        assert_library_entry_exports(&pairs, &["run", "kind"]);
    }
}

/// Asserts that `entry` keeps no webpack runtime call and no entry wrapper.
fn assert_opened_entry(pairs: &[(String, String)]) -> String {
    let entry = entry_of(pairs);
    assert!(
        !entry.contains("require.") && !entry.contains("use strict") && !entry.contains("(()=>{"),
        "the wrapper and the runtime calls should be gone, got:\n{entry}"
    );
    assert_eq!(validate_output_modules(pairs), vec![]);
    entry.to_string()
}

#[test]
fn library_entry_wrapper_with_a_global_hand_off_is_opened() {
    // shape: producer webpack@5.111.1 mode=production target=node
    // output.library type window, with a one-part and a two-part name
    // (Terser), ES module entry; runtime from `esm_library_bootstrap`.
    for hand_off in ["window.acme=o", "(window.acme=window.acme||{}).tools=o"] {
        let source = strict_entry_library(&format!(
            r#"let o={{}};(()=>{{"use strict";t.r(o),t.d(o,{{count:()=>s,run:()=>n}});var e=t(240);let s=0;function n(){{return s+=1,e.q("run")}}t.d(o,["kind",0,"shapes"])}})(),{hand_off}"#
        ));
        let pairs = expect_unpack(&source, "bundle.js");
        let entry = assert_opened_entry(&pairs);
        for getter in ["get count ()", "get run ()", "get kind ()", "import "] {
            assert!(entry.contains(getter), "{getter} missing, got:\n{entry}");
        }
        assert!(entry.contains("= o;"), "the hand-off stays, got:\n{entry}");
    }
}

#[test]
fn library_entry_copying_unlisted_names_into_a_global_object_defines_them() {
    // shape: producer webpack@5.111.1 mode=production target=node
    // output.library type window (Terser), ES module entry with
    // `export * from` a CommonJS module that defines its names in a loop.
    let source = strict_entry_library(
        r#"let o={};(()=>{"use strict";t.r(o);var e=t(240),r={};for(const n in e)["own","default"].indexOf(n)<0&&(r[n]=()=>e[n]);t.d(o,r),t.d(o,["own",0,"own-value"])})(),window.acme=o"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = assert_opened_entry(&pairs);
    assert!(
        entry.contains("get own ()") && entry.contains("Object.defineProperty(o, "),
        "got:\n{entry}"
    );
}

#[test]
fn strict_entry_wrapper_after_a_minified_exports_object_is_opened() {
    // shape: producer webpack@5.111.1 mode=production target=node
    // usedExports=false (Terser), ES module entry; runtime from
    // `esm_library_bootstrap`. Nothing after the wrapper reads the object.
    let source = strict_entry_library(
        r#"let n={};(()=>{"use strict";t.r(n);var e=t(240);const o=e.q("run");window.started=o,t.d(n,["started",0,o])})()"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = assert_opened_entry(&pairs);
    assert!(
        entry.contains("import { q } from") && entry.contains("export const started"),
        "the object is the entry's own exports, got:\n{entry}"
    );
}

#[test]
fn a_bundle_inside_an_es_module_does_not_export_its_entry() {
    // shape: wild: an ES module bundler placed a webpack 5 bundle (the
    // producer above) among its own code, whose exports are the file's.
    let bundle = strict_entry_library(
        r#"let n={};(()=>{"use strict";t.r(n);var e=t(240);const o=e.q("run");window.started=o,t.d(n,["default",0,o])})()"#,
    );
    let canonical = bundle
        .replace("let n={}", "let __webpack_exports__={}")
        .replace("t.r(n)", "t.r(__webpack_exports__)")
        .replace("t.d(n,", "t.d(__webpack_exports__,");
    for bundle in [bundle, canonical] {
        let source = format!("{bundle}\nconst player = 1;\nexport default player;\n");
        let pairs = expect_unpack(&source, "bundle.js");
        let entry = assert_opened_entry(&pairs);
        assert_eq!(
            entry.matches("export ").count(),
            1,
            "only the code around the bundle exports, got:\n{entry}"
        );
    }
}

#[test]
fn library_entry_binding_that_the_hand_off_also_names_is_renamed() {
    // shape: hypothetical (the entry declares a local named like the global
    // the hand-off writes, and reads it in a shorthand property).
    let source = strict_entry_library(
        r#"let o={};(()=>{"use strict";t.r(o),t.d(o,{run:()=>acme});var e=t(240);function acme(){return e.q({acme})}})(),acme=o"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = assert_opened_entry(&pairs);
    for part in [
        "function acme_1()",
        "return acme_1;",
        "acme: acme_1",
        "acme = o",
    ] {
        assert!(entry.contains(part), "{part} missing, got:\n{entry}");
    }
}

#[test]
fn library_entry_binding_that_an_eval_may_read_is_not_renamed() {
    // shape: hypothetical (as above, with a direct eval in the entry).
    let source = strict_entry_library(
        r#"let o={};(()=>{"use strict";t.r(o),t.d(o,{run:()=>acme});function acme(e){return t(240).q(eval(e))}})(),acme=o"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("function acme(") && entry.contains("(()=>{"),
        "the wrapper keeps the two names apart, got:\n{entry}"
    );
}

#[test]
fn library_entry_copied_onto_a_global_object_keeps_its_marker() {
    // shape: producer webpack@5.111.1 mode=production target=node
    // output.library type assign-properties (Terser), ES module entry. The
    // minified names of the copy repeat names of the entry.
    let source = strict_entry_library(
        r#"let n={};(()=>{"use strict";t.r(n),t.d(n,{describe:()=>o,twice:()=>i});var e=t(240);function o(t){return e.q(t)}function i(e){return o(o(e))}})();const o=acme="undefined"==typeof acme?{}:acme;for(var i in n)o[i]=n[i];n.__esModule&&Object.defineProperty(o,"__esModule",{value:!0})"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = assert_opened_entry(&pairs);
    for part in [
        "function o_1(",
        "function i_1(",
        "get describe ()",
        "Object.defineProperty(n, \"__esModule\"",
        "if (n.__esModule)",
    ] {
        assert!(entry.contains(part), "{part} missing, got:\n{entry}");
    }
}

#[test]
fn library_entry_wrapper_reading_its_exports_object_keeps_it_a_local() {
    // shape: hypothetical (the entry also stores its exports object; the
    // commonjs alias is read after the hand-off).
    for startup in [
        r#"let o={};(()=>{"use strict";t.r(o),t.d(o,{kind:()=>s});const s="shapes";globalThis.keep=o,t(240)})(),module.exports=o"#,
        r#"let o={};(()=>{"use strict";t.r(o),t.d(o,{kind:()=>s});const s="shapes";t(240)})();const n=exports;for(var s in o)n[s]=o[s];o.__esModule&&Object.defineProperty(n,"__esModule",{value:!0});globalThis.keep=n"#,
    ] {
        let pairs = expect_unpack(&strict_entry_library(startup), "bundle.js");
        let entry = entry_of(&pairs);
        assert!(
            entry.contains("let o = {") && entry.contains("globalThis.keep"),
            "an exports object or alias read elsewhere stays an entry local, got:\n{entry}"
        );
    }
}

#[test]
fn directly_invoked_require_as_an_interop_argument_becomes_the_entry_require() {
    // Terser inlines the require into its only call, the argument of
    // Babel's wildcard interop around a CommonJS entry.
    // shape: producer babel@7.28 (CommonJS) then webpack@5.111.1
    // mode=production target=node (Terser); interop body shortened, sink
    // renamed to `globalThis.lib`.
    let source = r#"(()=>{"use strict";var e={574(e,t,r){t.flag="interop-arg-entry"}};const t={};var r=function(e){return e&&e.__esModule?e:{default:e}}(function r(n){const o=t[n];if(void 0!==o)return o.exports;const a=t[n]={exports:{}};return e[n](a,a.exports,r),a.exports}(574));globalThis.lib=r})();"#;

    let pairs = expect_unpack(source, "bundle.js");
    assert!(
        pairs.iter().any(|(name, _)| name == "module-574.js"),
        "the entry module must be extracted, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-574.js")
            && entry.contains("globalThis.lib")
            && !entry.contains("exports: {}"),
        "entry.js keeps the interop call around the entry module's require, got:\n{entry}"
    );
}

#[test]
fn directly_invoked_require_as_an_argument_of_a_bootstrap_function_stays_unsplit() {
    // The outer callee is a bootstrap binding; it cannot leave the
    // bootstrap with the entry code.
    // shape: hypothetical
    let source = r#"(()=>{"use strict";var e={574(e,t,r){t.flag=1}};const t={};function w(e){return t.hit=1,e}var r=w(function r(n){const o=t[n];if(void 0!==o)return o.exports;const a=t[n]={exports:{}};return e[n](a,a.exports,r),a.exports}(574));globalThis.lib=r})();"#;

    let output = unpack(
        source,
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
            .any(|(name, _)| name == "module-574.js"),
        "got {:?}",
        output
            .modules
            .iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    );
}

#[test]
fn umd_factory_with_its_declarations_hoisted_into_the_return_splits() {
    // Terser turns the factory's declarations into assignments at the head
    // of the returned sequence and leaves the `var` after the return.
    // shape: hypothetical (Terser sequences over a webpack 5 UMD factory
    // whose bootstrap declares its table and cache with `var`:
    // `return t={…},n={},function e(r){…}(9);var t,n`).
    let source = r#"!function(t,n){"object"==typeof exports&&"object"==typeof module?module.exports=n():"function"==typeof define&&define.amd?define([],n):"object"==typeof exports?exports.Lib=n():t.Lib=n()}(this,function(){return t={7:function(t,n){n.value=1},9:function(t,n,e){var r=e(7);t.exports={value:r.value}}},n={},function e(r){var i=n[r];if(void 0!==i)return i.exports;var s=n[r]={exports:{}};return t[r].call(s.exports,s,s.exports,e),s.exports}(9);var t,n});"#;

    let pairs = expect_unpack(source, "bundle.js");
    for name in ["module-7.js", "module-9.js"] {
        assert!(
            pairs.iter().any(|(file, _)| file == name),
            "{name} must be extracted, got {:?}",
            pairs.iter().map(|(file, _)| file).collect::<Vec<_>>()
        );
    }
}

#[test]
fn directly_invoked_require_in_a_final_return_keeps_an_effectful_returned_value() {
    // shape: hypothetical (the factory returns a call after the startup).
    let source = r#"
(function (root, factory) {
    if (typeof exports === "object") module.exports = factory();
    else root.Lib = factory();
})(this, function () {
    return (function () {
        var modules = {
            1: function (module, exports) {
                exports.value = 42;
            }
        };
        var cache = {};
        return function require(id) {
            var cached = cache[id];
            if (cached !== undefined) return cached.exports;
            var module = cache[id] = { exports: {} };
            modules[id].call(module.exports, module, module.exports, require);
            return module.exports;
        }(1), globalThis.ready();
    })();
});
"#;

    let pairs = expect_unpack(source, "bundle.js");
    assert!(
        pairs.iter().any(|(name, _)| name == "module-1.js"),
        "the webpack module must be extracted, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    let entry = entry_of(&pairs);
    assert!(
        entry.contains(r#""./module-1.js""#) && entry.contains("globalThis.ready()"),
        "entry.js must load the entry module and keep the returned call, got:\n{entry}"
    );
}

#[test]
fn code_beside_a_umd_wrapper_stays_with_the_entry() {
    // A raw banner and footer around the UMD wrapper run with the bundle.
    // shape: producer webpack@5.111.1 mode=production target=node
    // output.library umd concatenateModules=false (Terser), BannerPlugin
    // raw banner and footer at the report stage; names neutralized.
    let source = r#"globalThis.banner={v:1};
!function(e,t){"object"==typeof exports&&"object"==typeof module?module.exports=t():"function"==typeof define&&define.amd?define([],t):"object"==typeof exports?exports.Lib=t():e.Lib=t()}(global,()=>(()=>{var e={574(e,t,r){var o=r(240);t.describe=o.describe},240(e,t){t.describe=function(e){return"umd-provider:"+e}}};const t={};return globalThis.lib=function r(o){const n=t[o];if(void 0!==n)return n.exports;const i=t[o]={exports:{}};return e[o](i,i.exports,r),i.exports}(574),{}})());
globalThis.footer=2;"#;

    let pairs = expect_unpack(source, "bundle.js");
    assert!(
        pairs.iter().any(|(name, _)| name == "module-574.js"),
        "the bundle must split, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    let entry = entry_of(&pairs);
    let banner = entry.find("globalThis.banner").expect("banner kept");
    let lib = entry.find("globalThis.lib = lib").expect("startup kept");
    let footer = entry.find("globalThis.footer").expect("footer kept");
    assert!(
        banner < lib && lib < footer,
        "the banner and footer must keep their places around the startup, got:\n{entry}"
    );
}

#[test]
fn a_bundle_in_a_later_umd_wrapper_keeps_the_wrappers_beside_it() {
    // Scripts concatenated with a UMD library: wrappers whose body is no
    // bundle stand before and after the one that is.
    // shape: the library of `code_beside_a_umd_wrapper_stays_with_the_entry`
    // between two hand-written UMD modules.
    let plain = |name: &str| {
        format!(
            r#"!function(e,t){{"object"==typeof exports&&"object"==typeof module?module.exports=t():e.{name}=t()}}(globalThis,function(){{var n="{name}-body";return{{n:n}}}});"#
        )
    };
    let library = r#"!function(e,t){"object"==typeof exports&&"object"==typeof module?module.exports=t():"function"==typeof define&&define.amd?define([],t):"object"==typeof exports?exports.Lib=t():e.Lib=t()}(global,()=>(()=>{var e={574(e,t,r){var o=r(240);t.describe=o.describe},240(e,t){t.describe=function(e){return"umd-provider:"+e}}};const t={};return globalThis.lib=function r(o){const n=t[o];if(void 0!==n)return n.exports;const i=t[o]={exports:{}};return e[o](i,i.exports,r),i.exports}(574),{}})());"#;
    let source = format!("{}\n{library}\n{}", plain("First"), plain("Last"));

    let pairs = expect_unpack(&source, "bundle.js");
    for name in ["module-240.js", "module-574.js"] {
        assert!(
            pairs.iter().any(|(file, _)| file == name),
            "{name} must be extracted, got {:?}",
            pairs.iter().map(|(file, _)| file).collect::<Vec<_>>()
        );
    }
    let entry = entry_of(&pairs);
    let first = entry.find("First-body").expect("first script kept");
    let lib = entry.find("globalThis.lib = lib").expect("startup kept");
    let last = entry.find("Last-body").expect("last script kept");
    assert!(
        first < lib && lib < last,
        "the scripts must keep their places around the startup, got:\n{entry}"
    );
}

#[test]
fn sequenced_directly_invoked_require_reading_a_bootstrap_local_stays_unsplit() {
    // The sequence's other elements read bootstrap bindings (`r`, `i`).
    // Moved to entry.js they would be free references, and dropping them
    // would lose the library export, so the bundle is not split.
    // shape: producer webpack@5.95.0 mode=production target=node
    // output.library.type=commonjs2 (Terser), a CommonJS entry with one
    // require: `exports.lib = require(...); exports.flag = true;`.
    let source = r#"(()=>{var t={7(t){t.exports=function(t){return t+1}}},e={};var r,i={};(r=i).lib=function r(i){var n=e[i];if(void 0!==n)return n.exports;var o=e[i]={exports:{}};return t[i].call(o.exports,o,o.exports,r),o.exports}(7),r.flag=!0,module.exports=i})();"#;

    let output = unpack(
        source,
        DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    assert!(
        !output.modules.iter().any(|(name, _)| name == "module-7.js"),
        "a sequence that reads bootstrap bindings must not split, got {:?}",
        output
            .modules
            .iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    );
}

#[test]
fn var_bound_directly_invoked_require_becomes_an_entry_declaration() {
    // The same library form can bind the entry's exports to a local. The
    // declaration is entry code; the require runtime body is not.
    let source = r#"
(() => {
    var modules = {
        1: (module, exports) => {
            exports.value = 42;
        }
    };
    var cache = {};
    var lib = function require(id) {
        var cached = cache[id];
        if (cached !== undefined) return cached.exports;
        var module = cache[id] = { exports: {} };
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }(1);
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    assert!(
        pairs.iter().any(|(name, _)| name == "module-1.js"),
        "the genuine webpack module must be extracted, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    let entry = entry_of(&pairs);
    assert!(
        entry.contains(r#""./module-1.js""#),
        "entry.js must load the entry module, got:\n{entry}"
    );
    assert!(
        !entry.contains("exports: {}"),
        "the require runtime body must not become entry code, got:\n{entry}"
    );
}

#[test]
fn var_bound_directly_invoked_require_keeps_the_code_after_it() {
    // Terser inlines the single-use require into the declaration that binds
    // the entry's exports; the statement after it reads that binding.
    // shape: producer webpack@5.111.1 mode=production (Terser), a CommonJS
    // entry stub `globalThis.sink = Object.freeze({ get load() {...} })`;
    // sink renamed to `globalThis.lib`.
    let source = r#"(()=>{"use strict";var e={97(e,t,o){Object.defineProperty(t,"__esModule",{value:!0}),t.load=async function(){const e=await Promise.resolve().then(()=>o(240));return[e.makeLabel("consumer"),e.default.kind,e.count]}},240(e,t){t.default=t.count=void 0,t.makeLabel=function(e){return"label:"+e},t.count=3,t.default={kind:"default-object"}}};const t={};var o=function o(r){const n=t[r];if(void 0!==n)return n.exports;const a=t[r]={exports:{}};return e[r](a,a.exports,o),a.exports}(97);globalThis.lib=Object.freeze({get load(){return o.load}})})();"#;

    let pairs = expect_unpack(source, "bundle.js");
    for name in ["module-97.js", "module-240.js"] {
        assert!(
            pairs.iter().any(|(file, _)| file == name),
            "{name} must be extracted, got {:?}",
            pairs.iter().map(|(file, _)| file).collect::<Vec<_>>()
        );
    }
    let entry = entry_of(&pairs);
    assert!(
        entry.contains(r#""./module-97.js""#) && entry.contains("globalThis.lib = Object.freeze"),
        "the statement after the call must stay in entry.js, got:\n{entry}"
    );
    assert!(
        !entry.contains("exports: {}"),
        "the require runtime body must not become entry code, got:\n{entry}"
    );
}

#[test]
fn bare_directly_invoked_require_keeps_the_statements_after_it() {
    // shape: hypothetical (statements after a bare inlined require call).
    let source = r#"
(() => {
    var modules = {
        1: (module, exports) => {
            exports.start = () => 1;
        }
    };
    var cache = {};
    !function require(id) {
        var cached = cache[id];
        if (cached !== undefined) return cached.exports;
        var module = cache[id] = { exports: {} };
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }(1);
    globalThis.ready = true;
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    let load = entry
        .find(r#""./module-1.js""#)
        .unwrap_or_else(|| panic!("entry.js must load the entry module, got:\n{entry}"));
    let ready = entry
        .find("globalThis.ready = true")
        .unwrap_or_else(|| panic!("the statement after the call must stay, got:\n{entry}"));
    assert!(load < ready, "source order must be kept, got:\n{entry}");
}

#[test]
fn directly_invoked_require_followed_by_a_bootstrap_read_stays_unsplit() {
    // The statement after the call reads the module cache, which stays with
    // the runtime; moved to entry.js it would be a free reference.
    // shape: hypothetical.
    let source = r#"
(() => {
    var modules = {
        1: (module, exports) => {
            exports.value = 42;
        }
    };
    var cache = {};
    !function require(id) {
        var cached = cache[id];
        if (cached !== undefined) return cached.exports;
        var module = cache[id] = { exports: {} };
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }(1);
    globalThis.loaded = Object.keys(cache);
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    assert!(
        !pairs.iter().any(|(name, _)| name == "module-1.js"),
        "a statement reading a bootstrap binding must keep the bundle whole, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
}

#[test]
fn directly_invoked_require_followed_by_a_bootstrap_this_read_stays_unsplit() {
    // `this` names the bootstrap function's receiver; at the top of entry.js
    // it would mean something else. shape: hypothetical.
    let source = r#"
!function () {
    var modules = {
        1: (module, exports) => {
            exports.value = 42;
        }
    };
    var cache = {};
    var lib = function require(id) {
        var cached = cache[id];
        if (cached !== undefined) return cached.exports;
        var module = cache[id] = { exports: {} };
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }(1);
    this.lib = lib;
}();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    assert!(
        !pairs.iter().any(|(name, _)| name == "module-1.js"),
        "a statement reading the bootstrap's `this` must keep the bundle whole, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
}

/// A one-module bootstrap whose inlined require is the given startup
/// statement, with `before` and `after` around the IIFE.
fn bundle_with_code_around(before: &str, startup: &str, after: &str) -> String {
    format!(
        r#"{before}
(() => {{
    var modules = {{
        1: (module, exports) => {{
            exports.value = 42;
        }}
    }};
    var cache = {{}};
    {startup} function require(id) {{
        var cached = cache[id];
        if (cached !== undefined) return cached.exports;
        var module = cache[id] = {{ exports: {{}} }};
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }}(1);
}})();
{after}
"#
    )
}

#[test]
fn raw_banner_before_the_bootstrap_stays_in_entry() {
    // BannerPlugin `raw: true` at the report stage writes the banner as its
    // own statement before the bootstrap; Terser does not merge it.
    // shape: producer webpack@5.111.1 mode=production (Terser),
    // BannerPlugin raw=true stage=PROCESS_ASSETS_STAGE_REPORT; globals
    // renamed to `globalThis.banner` / `globalThis.lib`.
    let source = r#"!function(){try{globalThis.banner={v:1,list:[1,2,3]}}catch(e){console.error("bad banner")}}();
(()=>{var r={574(r,e,n){var t=n(240),i=n(869);e.describe=t.describe,e.twice=i.twice,e.name="entry-name"},869(r,e){e.twice=function(r){return 2*r}},240(r,e){e.describe=function(r){return"provider:"+r}}};const e={};globalThis.lib=function n(t){const i=e[t];if(void 0!==i)return i.exports;const c=e[t]={exports:{}};return r[t](c,c.exports,n),c.exports}(574)})();"#;

    let pairs = expect_unpack(source, "bundle.js");
    for name in ["module-240.js", "module-574.js", "module-869.js"] {
        assert!(
            pairs.iter().any(|(file, _)| file == name),
            "{name} must be extracted, got {:?}",
            pairs.iter().map(|(file, _)| file).collect::<Vec<_>>()
        );
    }
    let entry = entry_of(&pairs);
    let banner = entry
        .find("globalThis.banner = {")
        .unwrap_or_else(|| panic!("the banner must stay in entry.js, got:\n{entry}"));
    let sink = entry
        .find("globalThis.lib = lib")
        .unwrap_or_else(|| panic!("the library assignment must stay, got:\n{entry}"));
    assert!(banner < sink, "the banner must run first, got:\n{entry}");
}

#[test]
fn raw_footer_after_the_bootstrap_stays_in_entry() {
    // shape: producer webpack@5.111.1 mode=production (Terser),
    // BannerPlugin raw=true footer=true stage=PROCESS_ASSETS_STAGE_REPORT;
    // globals renamed to `globalThis.banner` / `globalThis.lib`.
    let source = r#"(()=>{var r={574(r,e,n){var t=n(240),i=n(869);e.describe=t.describe,e.twice=i.twice,e.name="entry-name"},869(r,e){e.twice=function(r){return 2*r}},240(r,e){e.describe=function(r){return"provider:"+r}}};const e={};globalThis.lib=function n(t){const i=e[t];if(void 0!==i)return i.exports;const c=e[t]={exports:{}};return r[t](c,c.exports,n),c.exports}(574)})();
!function(){try{globalThis.banner={v:1,list:[1,2,3]}}catch(e){console.error("bad banner")}}();"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    let sink = entry
        .find("globalThis.lib = lib")
        .unwrap_or_else(|| panic!("the library assignment must stay, got:\n{entry}"));
    let footer = entry
        .find("globalThis.banner = {")
        .unwrap_or_else(|| panic!("the footer must stay in entry.js, got:\n{entry}"));
    assert!(sink < footer, "the footer must run last, got:\n{entry}");
}

#[test]
fn code_around_a_bootstrap_without_entry_code_gets_an_entry() {
    // A bare startup call only marks the entry module; the code around the
    // bootstrap still needs a file, in order around that module's require.
    // shape: hypothetical.
    let source = bundle_with_code_around("globalThis.before = 1;", "!", "globalThis.after = 2;");

    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    let before = entry
        .find("globalThis.before = 1")
        .unwrap_or_else(|| panic!("the code before must stay, got:\n{entry}"));
    let load = entry
        .find(r#""./module-1.js""#)
        .unwrap_or_else(|| panic!("entry.js must load the entry module, got:\n{entry}"));
    let after = entry
        .find("globalThis.after = 2")
        .unwrap_or_else(|| panic!("the code after must stay, got:\n{entry}"));
    assert!(
        before < load && load < after,
        "source order must be kept, got:\n{entry}"
    );
}

#[test]
fn directives_around_a_bootstrap_write_no_entry() {
    // shape: hypothetical (a directive prologue before the bootstrap).
    let source = bundle_with_code_around(r#""use strict";"#, "!", "");

    let output = unpack(
        &source,
        DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    assert!(
        !output.modules.iter().any(|(name, _)| name == "entry.js"),
        "a directive alone must not write entry.js, got {:?}",
        output
            .modules
            .iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    );
    assert!(
        output
            .provenance
            .iter()
            .any(|module| module.filename == "module-1.js" && module.is_entry),
        "the called module must stay marked as entry: {:?}",
        output.provenance
    );
}

#[test]
fn entry_binding_named_like_code_around_the_bootstrap_is_renamed() {
    // The banner declares `lib` at the top level and the footer reads it;
    // the entry's own `lib` was a bootstrap local and must not capture
    // either. shape: hypothetical.
    let source = bundle_with_code_around(
        "var lib = \"banner\";",
        "var lib =",
        "globalThis.seen = lib;",
    );

    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains(r#"lib = "banner""#) && entry.contains("globalThis.seen = lib;"),
        "the banner's binding must keep its name, got:\n{entry}"
    );
    assert!(
        !entry.contains("lib from"),
        "the entry's binding must not take the banner's name, got:\n{entry}"
    );
}

#[test]
fn code_around_a_bootstrap_declaring_require_stays_unsplit() {
    // entry.js calls the module's `require`; a top-level `require` declared
    // around the bootstrap would capture it. shape: hypothetical.
    let source = bundle_with_code_around("var require = function () {};", "!", "");

    let pairs = expect_unpack(&source, "bundle.js");
    assert!(
        !pairs.iter().any(|(name, _)| name == "module-1.js"),
        "a declared `require` around the bootstrap must keep the bundle whole, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
}

/// A one-module bootstrap whose module calls `decode`, between `before` and
/// `after`; the startup assigns the module's exports to `globalThis.lib`.
fn bundle_calling_decode(before: &str, after: &str) -> String {
    format!(
        r#"{before}
(() => {{
    var modules = {{
        1: (module, exports) => {{
            exports.value = decode(0);
        }}
    }};
    var cache = {{}};
    globalThis.lib = function require(id) {{
        var cached = cache[id];
        if (cached !== undefined) return cached.exports;
        var module = cache[id] = {{ exports: {{}} }};
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }}(1);
}})();
{after}
"#
    )
}

#[test]
fn sloppy_only_code_before_the_bootstrap_keeps_the_bundle_whole() {
    // The prelude would export `decode` and so be an ES module, where the
    // repeated parameter name is an early error: the input stays one file.
    // shape: hypothetical (a sloppy banner ahead of a webpack 5 bootstrap).
    let source = bundle_calling_decode(
        r#"var strings = ["value", "after"];
var decode = function (i, i) { return strings[i]; };"#,
        "globalThis.after = decode(1);",
    );

    let pairs = expect_unpack(&source, "bundle.js");
    assert!(
        !pairs.iter().any(|(name, _)| name == "prelude.js"),
        "a sloppy-only prelude must not be emitted, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

#[test]
fn module_reading_a_declaration_before_the_bootstrap_imports_it_from_the_prelude() {
    // The module calls `decode`, which the code before the bootstrap
    // declares at the top level: a global in the input, module-scoped once
    // split. That code goes to prelude.js, which exports `decode`; the
    // module imports it, and entry.js loads the prelude first and binds the
    // name for the code after the bootstrap. shape: wild-observed (a banner
    // declaring a top-level `var` ahead of a webpack 5 bootstrap).
    let source = bundle_calling_decode(
        r#"var strings = ["value", "after"];
var decode = function (i) { return strings[i]; };"#,
        "globalThis.after = decode(1);",
    );

    let pairs = expect_unpack(&source, "bundle.js");
    let module = pairs
        .iter()
        .find(|(name, _)| name == "module-1.js")
        .map(|(_, code)| code.as_str())
        .expect("module-1.js must be extracted");
    assert!(
        module.starts_with(r#"import { decode } from "./prelude.js";"#),
        "the module must import the decoder, got:\n{module}"
    );
    let prelude = pairs
        .iter()
        .find(|(name, _)| name == "prelude.js")
        .map(|(_, code)| code.as_str())
        .expect("prelude.js must hold the code before the bootstrap");
    assert!(
        prelude.contains("const strings = [") && prelude.contains("export const decode ="),
        "the prelude must keep the code and export the decoder, got:\n{prelude}"
    );
    let entry = entry_of(&pairs);
    let load = entry
        .find(r#"import { decode } from "./prelude.js";"#)
        .unwrap_or_else(|| panic!("entry.js must load the prelude, got:\n{entry}"));
    let start = entry
        .find(r#""./module-1.js""#)
        .unwrap_or_else(|| panic!("entry.js must load the module, got:\n{entry}"));
    let after = entry
        .find("globalThis.after = decode(1)")
        .unwrap_or_else(|| panic!("the code after must stay in entry.js, got:\n{entry}"));
    assert!(
        load < start && start < after,
        "the prelude must run first, got:\n{entry}"
    );
    assert!(
        !entry.contains("const strings"),
        "the code before the bootstrap must leave entry.js, got:\n{entry}"
    );
    assert!(
        validate_output_modules(&pairs).is_empty(),
        "output must validate: {:?}",
        validate_output_modules(&pairs)
    );
}

#[test]
fn module_reading_a_declaration_after_the_bootstrap_stays_unsplit() {
    // A script concatenated after the bundle declares the name the module
    // reads. In the input the module read whatever the global held when it
    // ran, before that script; the code after the bundle stays in entry.js,
    // after every module, so the input stays one file.
    // shape: wild-observed (a script declaring a top-level `var` concatenated
    // after a webpack 5 bootstrap whose module reads that name).
    let source = bundle_calling_decode("", "var decode = function (i) { return i; };");

    let pairs = expect_unpack(&source, "bundle.js");
    assert!(
        !pairs.iter().any(|(name, _)| name == "module-1.js"),
        "a module reading a declaration after the bootstrap must keep the bundle whole, got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
}

#[test]
fn startup_reading_a_prelude_name_it_writes_stays_unsplit() {
    // The startup would assign an import binding. shape: hypothetical.
    let source =
        bundle_calling_decode("var decode = function (i) { return i; };", "decode = null;");

    let pairs = expect_unpack(&source, "bundle.js");
    assert!(
        !pairs.iter().any(|(name, _)| name == "module-1.js"),
        "got {:?}",
        pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
}

#[test]
fn module_reading_a_bootstrap_local_named_like_a_declaration_around_it_splits() {
    // `decode` in the module is the bootstrap's own local, not the
    // declaration before the bootstrap. shape: hypothetical.
    let source = r#"
var decode = function (i) { return "banner" + i; };
(() => {
    var decode = function (i) { return "local" + i; };
    var modules = {
        1: (module, exports) => {
            exports.value = decode(0);
        }
    };
    var cache = {};
    !function require(id) {
        var cached = cache[id];
        if (cached !== undefined) return cached.exports;
        var module = cache[id] = { exports: {} };
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }(1);
})();
"#;

    let output = unpack(
        source,
        DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    assert!(
        output.modules.iter().any(|(name, _)| name == "entry.js"),
        "the bootstrap's own `decode` must not block the split, got {:?}",
        output
            .modules
            .iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    );
    assert!(
        !output.modules.iter().any(|(name, _)| name == "prelude.js"),
        "the bootstrap's own `decode` must not be bound to the declaration before it"
    );
}

#[test]
fn intercept_module_execution_runtime_is_webpack5() {
    // HMR builds require `interceptModuleExecution`: the factory is read from
    // the table into an options object and invoked through it — the table is
    // never called directly. The lifecycle gate must join the facts through
    // that indirection.
    let source = r#"
(() => {
    var __webpack_modules__ = {
        100: (module, exports, __webpack_require__) => {
            module.exports = __webpack_require__(200);
        },
        200: (module) => {
            module.exports = 7;
        }
    };
    var __webpack_module_cache__ = {};
    function __webpack_require__(moduleId) {
        var cachedModule = __webpack_module_cache__[moduleId];
        if (cachedModule !== undefined) {
            return cachedModule.exports;
        }
        var module = __webpack_module_cache__[moduleId] = { exports: {} };
        var execOptions = {
            id: moduleId,
            module: module,
            factory: __webpack_modules__[moduleId],
            require: __webpack_require__
        };
        __webpack_require__.i.forEach(function (handler) { handler(execOptions); });
        module = execOptions.module;
        execOptions.factory.call(module.exports, module, module.exports, execOptions.require);
        return module.exports;
    }
    __webpack_require__.i = [];
    var __webpack_exports__ = __webpack_require__(100);
})();
"#;

    let pairs = expect_unpack(source, "bundle.js");
    for expected in ["module-100.js", "module-200.js"] {
        assert!(
            pairs.iter().any(|(name, _)| name == expected),
            "HMR intercept runtime must still unpack {expected}, got {:?}",
            pairs.iter().map(|(name, _)| name).collect::<Vec<_>>()
        );
    }
}

#[test]
fn eager_only_startup_recovers_entry() {
    // webpack 5's eager `import()` startup has no direct require call — only
    // `Promise.resolve().then(r.bind(r, 1))`. The startup gate must count a
    // member call on the require binding as loader use, or the entry (and all
    // its side effects) is silently dropped while the modules still unpack.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = 42; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    Promise.resolve().then(r.bind(r, 1)).then((v) => console.log(v));
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js"),
        "eager-only startup must be recovered with the bound id rewritten, got:\n{entry}"
    );
}

#[test]
fn eager_bound_require_id_is_rewritten() {
    // A mixed startup (direct require + eager import) recovered its entry via
    // the direct call, but the bound loader kept its numeric id:
    // `require.bind(require, 2)` invokes the host require with a bare module
    // id once the webpack runtime is gone. The bound argument gets the same
    // filename rewrite as direct calls.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = 41; }, (e) => { e.exports = 42; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    var d = r(1);
    console.log(d);
    Promise.resolve().then(r.bind(r, 2)).then((v) => console.log(v));
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js") && entry.contains("./module-2.js"),
        "both the direct and the bound module ids must be rewritten, got:\n{entry}"
    );
    assert!(
        !entry.contains("bind(require, 2)"),
        "bound require id must not survive as a numeric id, got:\n{entry}"
    );
}

/// A bootstrap whose first statement declares `bindings` together with the
/// module table and cache, as Terser's `join_vars` leaves it, and whose last
/// runtime sequence ends with `startup`.
fn joined_var_bootstrap(bindings: &str, runtime: &str, startup: &str) -> String {
    format!(
        r#"
(() => {{
  "use strict";
  var {bindings}r = {{
      97(e, r, t) {{ Object.defineProperty(r, "__esModule", {{ value: !0 }}), (r.load = function () {{ return "loaded"; }}); }},
    }},
    t = {{}};
  function o(e) {{
    var a = t[e];
    if (void 0 !== a) return a.exports;
    var n = (t[e] = {{ exports: {{}} }});
    return r[e](n, n.exports, o), n.exports;
  }}
  {runtime}(o.rv = () => "1.7.12"), (o.ruid = "bundler=rspack@1.7.12"), {startup};
}})();
"#
    )
}

#[test]
fn startup_binding_joined_with_the_module_table_keeps_its_declaration() {
    // producer rspack@1.7.12 minify: `var e, r = {…}, t = {}` declares the
    // entry's binding with the runtime; the startup assigns it.
    let source = joined_var_bootstrap(
        "e, ",
        "",
        "(e = o(97)), (globalThis.__sink = { get load() { return e.load; } })",
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains(r#"import { load } from "./module-97.js";"#)
            && !entry.contains("e = require"),
        "the startup binding must stay declared, got:\n{entry}"
    );
}

/// A bootstrap in the order of Terser's `hoist_funs`: every function
/// declaration of the scope stands in front of the module table.
/// producer webpack@5.114.5 + terser@5.51.4 `compress.hoist_funs`, reduced
fn hoisted_functions_bootstrap(functions: &str, runtime: &str, startup: &str) -> String {
    format!(
        r#"
(() => {{
  "use strict";
  function r(e) {{
    var t = i[e];
    if (void 0 !== t) return t.exports;
    var o = (i[e] = {{ exports: {{}} }});
    return n[e](o, o.exports, r), o.exports;
  }}
  {functions}
  var n = {{ 215(r, e, t) {{ t.d(e, {{ M: () => o }}); const o = "mode"; }} }}, i = {{}};
  (r.d = (e, t) => {{ for (var o in t) r.o(t, o) && !r.o(e, o) && Object.defineProperty(e, o, {{ enumerable: !0, get: t[o] }}); }}),
    {runtime}(r.o = (r, e) => Object.prototype.hasOwnProperty.call(r, e));
  {startup}
}})();
"#
    )
}

#[test]
fn entry_functions_hoisted_above_the_runtime_stay_in_the_entry() {
    let source = hoisted_functions_bootstrap(
        r#"function e(r) { return t(r) + a.M; }
  function t(r) { return "prefix" + r + u; }"#,
        "",
        r#"var a = r(215); const u = typeof globalThis.window; globalThis.out = [e("a"), t("b")];"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("function e(") && entry.contains("function t("),
        "the entry keeps its functions, got:\n{entry}"
    );
    assert!(
        entry.contains(r#"import { M } from "./module-215.js";"#)
            && !entry.contains("function r(")
            && !entry.contains("hasOwnProperty"),
        "the runtime is still removed, got:\n{entry}"
    );
}

#[test]
fn hoisted_entry_function_nothing_calls_stays_in_the_entry() {
    // hypothetical: an authored function without a caller is still entry code.
    let source = hoisted_functions_bootstrap(
        r#"function unused() { return "unused-tag"; }"#,
        "",
        "globalThis.out = r(215).M;",
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("unused-tag"),
        "the entry keeps the function, got:\n{entry}"
    );
}

#[test]
fn hoisted_function_the_runtime_reaches_is_not_entry_code() {
    // hypothetical: `r.g` calls `e`, which calls `t`.
    let source = hoisted_functions_bootstrap(
        r#"function e() { return t(); }
  function t() { return "runtime-tag"; }"#,
        "(r.g = e()), ",
        "globalThis.out = r(215).M;",
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        !entry.contains("runtime-tag"),
        "a runtime function is dropped with the runtime, got:\n{entry}"
    );
}

#[test]
fn hoisted_entry_function_reusing_the_exports_name_keeps_its_parameter() {
    // hypothetical: a library entry exports the hoisted `e`, whose parameter
    // has the minified name of the exports object.
    let source = hoisted_functions_bootstrap(
        r#"function e(a) { return a + "tag"; }"#,
        "",
        r#"var a = {}; r.d(a, { greet: () => e }); globalThis.out = r(215).M; module.exports = a;"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("export function greet(a)") && entry.contains("${a}tag"),
        "the export is recovered and the parameter stays, got:\n{entry}"
    );
}

#[test]
fn entry_state_read_only_by_hoisted_functions_keeps_its_declaration() {
    // hypothetical: the startup begins with `const a = {}`, which has the
    // form of webpack's exports object; the bare `let s` stands with the
    // runtime. Only the hoisted functions mention either of them.
    let source = hoisted_functions_bootstrap(
        r#"let s;
  function e(r) { a[r] = s; }
  function t(r) { s = r; }"#,
        "",
        r#"const a = {}; globalThis.out = [r(215).M, e, t];"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("const a = {}") && entry.contains("let s;"),
        "both declarations stay, got:\n{entry}"
    );
}

#[test]
fn startup_binding_hoisted_into_a_leading_let_keeps_its_declaration() {
    // Terser hoists the entry's `let`s into one `let e;` at the top of the
    // bootstrap, before the module table.
    // shape: hypothetical (Terser's leading `let r, t, o;` over a webpack 5
    // bootstrap, reduced to one binding)
    let source = r#"
(() => {
  "use strict";
  let e;
  var r = {
      97(e, r, t) { Object.defineProperty(r, "__esModule", { value: !0 }), (r.load = function () { return "loaded"; }); },
    },
    t = {};
  function o(e) {
    var a = t[e];
    if (void 0 !== a) return a.exports;
    var n = (t[e] = { exports: {} });
    return r[e](n, n.exports, o), n.exports;
  }
  (o.rv = () => "1.7.12"), (e = o(97)), (globalThis.__sink = { get load() { return e.load; } });
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains(r#"import { load } from "./module-97.js";"#)
            && !entry.contains("e = require"),
        "the startup binding must stay declared, got:\n{entry}"
    );
}

#[test]
fn startup_binding_without_an_assignment_stays_a_bare_declaration() {
    // hypothetical: the startup writes the binding only inside a branch.
    let source = joined_var_bootstrap(
        "e, ",
        "",
        "globalThis.flag && (e = o(97)), (globalThis.__sink = () => e)",
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    // The startup ran in the strict bootstrap.
    let body = entry
        .strip_prefix("\"use strict\";\n")
        .unwrap_or_else(|| panic!("the startup stays strict, got:\n{entry}"));
    assert!(
        body.starts_with("let e;") || body.starts_with("var e;"),
        "the binding must be declared before its use, got:\n{entry}"
    );
}

#[test]
fn binding_the_runtime_also_uses_is_not_moved_into_the_entry() {
    // hypothetical: a runtime helper reads the binding, so it belongs to the
    // runtime and the startup's write is left as it was.
    let source = joined_var_bootstrap(
        "e, ",
        "(o.g = () => e), ",
        "(e = o(97)), (globalThis.__sink = { get load() { return e.load; } })",
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        !entry.contains("var e") && !entry.contains("let e") && !entry.contains("const e"),
        "a runtime binding must not be redeclared in the entry, got:\n{entry}"
    );
}

#[test]
fn startup_wrapper_with_a_joined_binding_keeps_the_declaration() {
    // hypothetical: the startup is a trailing IIFE that writes a binding
    // declared outside it; unwrapping only the IIFE body would lose it.
    let source = joined_var_bootstrap(
        "e, ",
        "",
        "(() => { e = o(97); globalThis.__sink = () => e.load; })()",
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("let e;") || entry.contains("var e;"),
        "the binding the wrapper writes must stay declared, got:\n{entry}"
    );
}

#[test]
fn fake_namespace_loader_id_is_rewritten() {
    // A lazy `import()` of a CommonJS module loads it through `require.t`
    // with `mode & 1`; that id needs the same rewrite as `require(id)`. With
    // mode 2 the first argument is the module's value and stays.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = 41; }, (e) => { e.exports = { v: 42 }; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    var d = r(1);
    console.log(d);
    Promise.resolve().then(() => r.t(2, 19)).then((v) => console.log(v));
    Promise.resolve().then(r.t.bind(r, 2, 7)).then((v) => console.log(v));
    console.log(r.t(1, 2));
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        !entry.contains("t(2, 19)") && !entry.contains("2, 7)"),
        "the fake-namespace loader ids must be rewritten, got:\n{entry}"
    );
    assert!(
        entry.contains("t(1, 2)"),
        "a mode-2 value argument must stay as written, got:\n{entry}"
    );
}

#[test]
fn entry_scope_shadow_does_not_move_runtime_boundary() {
    // The runtime boundary is the last `require.<member> = ...` assignment.
    // A nested function in the entry shadowing the require binding
    // (`function decorate(r) { r.flag = true; }`) must not count as a runtime
    // definition — that would slice the startup after it and silently drop
    // the real loads before it.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = { mark: (o) => { o.flag = true; } }; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    r.o = (obj, key) => Object.prototype.hasOwnProperty.call(obj, key);
    var dep = r(1);
    function decorate(r) { r.flag = true; }
    decorate(dep);
    console.log(dep.flag);
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js") && entry.contains("decorate"),
        "the whole startup (load + shadowing helper) must be recovered, got:\n{entry}"
    );
}

#[test]
fn entry_closure_capturing_require_does_not_move_runtime_boundary() {
    // The raw require binding is available to webpack entry source. A dormant
    // entry closure can therefore capture and mutate the real binding before
    // the first module load. Its body is not executed while the bootstrap
    // boundary is established and must not be classified as runtime setup.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = { value: 7 }; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    r.o = (obj, key) => Object.prototype.hasOwnProperty.call(obj, key);
    function decorate() { r.instrumented = true; }
    var dep = r(1);
    decorate();
    console.log(dep.value);
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js")
            && entry.contains("decorate")
            && entry.contains("require.instrumented = true"),
        "the capturing closure and module load must both stay in startup, got:\n{entry}"
    );
}

#[test]
fn entry_require_mutation_before_load_stays_in_startup() {
    // `__webpack_require__` is available to entry source. A source-authored
    // property write can therefore precede the first module load and must not
    // be grouped with webpack's known runtime definitions.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = { value: 7 }; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    r.o = (obj, key) => Object.prototype.hasOwnProperty.call(obj, key);
    r.instrumented = true;
    var dep = r(1);
    console.log(dep.value);
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("require.instrumented = true") && entry.contains("./module-1.js"),
        "pre-load require mutation and module load must both stay in startup, got:\n{entry}"
    );
}

#[test]
fn named_exports_anchor_precedes_known_require_property_override() {
    // In readable webpack output the named exports object is an explicit
    // producer boundary. Entry source after it may even override a property
    // name that webpack itself uses; the anchor must win over shape guessing.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = { value: 7 }; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    r.o = (obj, key) => Object.prototype.hasOwnProperty.call(obj, key);
    var __webpack_exports__ = {};
    r.p = "/entry-owned/";
    var dep = r(1);
    console.log(dep.value);
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("require.p = \"/entry-owned/\"") && entry.contains("./module-1.js"),
        "the named anchor must keep a known-property override in startup, got:\n{entry}"
    );
}

#[test]
fn repeated_runtime_property_assignment_starts_entry_override() {
    // `__webpack_public_path__ = ...` makes webpack emit its own `require.p`
    // initialization followed by the source-authored override. The repeated
    // static path is the producer-visible transition into entry code.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = { value: 7 }; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    r.o = (obj, key) => Object.prototype.hasOwnProperty.call(obj, key);
    r.p = "";
    r.p = "/entry-owned/";
    var dep = r(1);
    console.log(dep.value);
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("require.p = \"/entry-owned/\"")
            && !entry.contains("require.p = \"\"")
            && entry.contains("./module-1.js"),
        "the source override, but not runtime initialization, must stay in startup, got:\n{entry}"
    );
}

#[test]
fn dormant_getter_require_mutation_does_not_move_runtime_boundary() {
    // Getter/setter bodies do not execute when their object literal is
    // created. A captured require mutation inside an accessor must not make
    // the containing declaration look like runtime setup.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = { value: 7 }; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    r.o = (obj, key) => Object.prototype.hasOwnProperty.call(obj, key);
    var hooks = {
        get value() {
            r.instrumented = true;
            return "hook";
        }
    };
    var dep = r(1);
    console.log(dep.value, hooks.value);
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("hooks =") && entry.contains("require.instrumented = true"),
        "the accessor-bearing declaration must remain in startup, got:\n{entry}"
    );
    assert!(
        entry.contains("./module-1.js") && entry.contains("hooks.value"),
        "the recovered entry must retain both the load and defined getter binding, got:\n{entry}"
    );
}

#[test]
fn immediately_invoked_runtime_assignment_stays_before_startup() {
    // Webpack wraps some runtime setup in IIFEs. Skipping dormant closures
    // must not hide assignments that are actually executed by such a wrapper.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = { value: 7 }; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    (() => {
        r.o = (obj, key) => Object.prototype.hasOwnProperty.call(obj, key);
    })();
    var dep = r(1);
    console.log(dep.value);
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js") && !entry.contains("hasOwnProperty"),
        "executed runtime wrapper must stay outside the recovered entry, got:\n{entry}"
    );
}

#[test]
fn startup_merged_into_runtime_sequence_is_recovered() {
    // Terser merges consecutive expression statements, so the last runtime
    // definitions and the startup can share one comma sequence:
    // `r.o = ..., r.d = ..., loadEntry()`. Statement-granular boundary
    // slicing marked the whole statement as runtime and silently dropped the
    // startup tail.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = { value: 7 }; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    r.o = (obj, key) => Object.prototype.hasOwnProperty.call(obj, key), r.d = (exp, def) => { exp[def] = 1; }, console.log(r(1).value);
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js") && !entry.contains("r.d"),
        "the sequence tail after the last runtime assignment must become the entry, got:\n{entry}"
    );
}

#[test]
fn library_anchor_handed_to_module_exports_becomes_the_entry_exports() {
    // In a minified CommonJS library the export-helper anchor is also the
    // library value: `var t = {}; r.r(t); r.d(t, ...); module.exports = t;`.
    // The final `module.exports = t` is the hand-off to the wrapper: it is
    // dropped with the declaration, and the helpers define the entry's own
    // exports. Renaming the anchor while keeping the hand-off would leave
    // `module.exports = exports` with no `exports` binding after ESM
    // recovery.
    let source = r#"
(() => {
    var e = ({
        1: (e, o) => { o.greet = () => "hi"; }
    });
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    r.d = (exp, def) => { for (var k in def) exp[k] = def[k]; };
    var t = {};
    r.d(t, { greet: () => r(1).greet });
    module.exports = t;
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    // The getter keeps a require inside a function, so the entry stays
    // CommonJS and defines the export on its own `exports`.
    assert!(
        entry.contains("Object.defineProperty(exports, \"greet\"")
            && !entry.contains("= {}")
            && !entry.contains("module.exports"),
        "the anchor is the entry's exports and the hand-off is gone, got:\n{entry}"
    );
    assert!(
        !entry.contains("export default exports") && !entry.contains("module.exports = exports"),
        "the anchor must not be renamed to a free `exports`, got:\n{entry}"
    );
}

#[test]
fn inlined_esmodule_marker_is_dropped_from_entry() {
    // When the minifier inlines the unused exports anchor into the marker
    // call (`var t = {}; r.r(t)` becomes `r.r({})`), the call is a semantic
    // no-op and must not survive in the recovered entry — it rides the same
    // sequence as the last runtime definition.
    let source = r#"
(() => {
    var e = [, (e) => { e.exports = { value: 3 }; }];
    var n = {};
    function r(o) {
        var t = n[o];
        if (t !== undefined) return t.exports;
        var c = n[o] = { exports: {} };
        e[o](c, c.exports, r);
        return c.exports;
    }
    r.o = (obj, key) => Object.prototype.hasOwnProperty.call(obj, key), r.r({});
    var v = r(1);
    console.log(v.value);
})();
"#;
    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js") && !entry.contains("require.r"),
        "the inlined esModule marker must be dropped, got:\n{entry}"
    );
}

#[test]
fn rspack_version_metadata_stays_out_of_the_entry() {
    // shape: producer @rspack/core@1.7.12 mode=production. Rspack's runtime
    // records its version on the require function before startup; left in
    // the entry it throws once `require` is gone.
    let source = bundle_with_startup(
        r#"requireModule.rv = () => "1.7.12", requireModule.ruid = "bundler=rspack@1.7.12"; var dependency = requireModule(1); consume(dependency);"#,
    );
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js") && !entry.contains(".rv") && !entry.contains("ruid"),
        "Rspack version metadata is runtime, not entry code, got:\n{entry}"
    );
    assert_eq!(validate_output_modules(&pairs), vec![]);
}

fn bundle_with_startup(startup: &str) -> String {
    format!(
        r#"
        (() => {{
            var modules = {{ 1: (module) => {{ module.exports = 42; }} }}, cache = {{}};
            function requireModule(id) {{
                var cached = cache[id];
                if (cached !== undefined) return cached.exports;
                var module = cache[id] = {{ exports: {{}} }};
                modules[id](module, module.exports, requireModule);
                return module.exports;
            }}
            {startup}
        }})();
    "#
    )
}

#[test]
fn trailing_user_iife_retains_preceding_entry_statements() {
    use wakaru_core::driver::test_support::unpack_raw;
    for prefix in [
        "const dependency = requireModule(1);",
        "recordStartup(); const dependency = requireModule(1);",
        "const app = {}; const dependency = requireModule(1); app.value = dependency;",
        "requireModule.o = (object, key) => key in object, recordStartup(); const dependency = requireModule(1);",
    ] {
        let source = bundle_with_startup(&format!("{prefix} (() => {{ consume(dependency); }})();"));
        let raw = unpack_raw(&source, &DecompileOptions::default()).expect("webpack bundle should unpack");
        let entry = entry_of(&raw.modules);
        assert!(entry.contains("dependency = require(\"./module-1.js\")"), "{entry}");
        if prefix.contains("recordStartup") { assert!(entry.contains("recordStartup()"), "{entry}"); }
        if prefix.contains("app") { assert!(entry.contains("app.value"), "{entry}"); }
        let pairs = expect_unpack(&source, "bundle.js");
        assert!(entry_of(&pairs).contains("./module-1.js"), "{}", entry_of(&pairs));
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

#[test]
fn trailing_async_iife_keeps_its_promise_boundary_without_a_prefix() {
    use wakaru_core::driver::test_support::unpack_raw;
    for call in [
        "!async function () { await consume(requireModule(1)); }();",
        "(async () => { await consume(requireModule(1)); })();",
    ] {
        let source = bundle_with_startup(call);
        let raw = unpack_raw(&source, &DecompileOptions::default())
            .expect("webpack bundle should unpack");
        let entry = entry_of(&raw.modules);
        assert!(
            entry.contains("async"),
            "async IIFE must not become TLA: {entry}"
        );
        let pairs = expect_unpack(&source, "bundle.js");
        assert!(entry_of(&pairs).contains("async"), "{}", entry_of(&pairs));
        assert_eq!(validate_output_modules(&pairs), vec![]);
    }
}

#[test]
fn trailing_generator_iife_keeps_its_dormant_body() {
    use wakaru_core::driver::test_support::unpack_raw;
    let source = bundle_with_startup("(function* () { consume(requireModule(1)); })();");
    let raw =
        unpack_raw(&source, &DecompileOptions::default()).expect("webpack bundle should unpack");
    let entry = entry_of(&raw.modules);
    assert!(
        entry.contains("function*"),
        "generator call must not execute its body: {entry}"
    );
}

#[test]
fn trailing_parameterized_iife_keeps_its_arguments() {
    use wakaru_core::driver::test_support::unpack_raw;
    let source = bundle_with_startup("((value) => { consume(value); })(requireModule(1));");
    let raw =
        unpack_raw(&source, &DecompileOptions::default()).expect("webpack bundle should unpack");
    let entry = entry_of(&raw.modules);
    assert!(
        entry.contains("require(\"./module-1.js\")"),
        "call arguments must survive: {entry}"
    );
    let pairs = expect_unpack(&source, "bundle.js");
    assert!(
        entry_of(&pairs).contains("./module-1.js"),
        "{}",
        entry_of(&pairs)
    );
}

#[test]
fn trailing_iife_keeps_default_parameters_and_function_self_binding() {
    use wakaru_core::driver::test_support::unpack_raw;
    for call in [
        "((value = requireModule(1)) => { consume(value); })();",
        "!function entry() { consume(entry, requireModule(1)); }();",
    ] {
        let source = bundle_with_startup(call);
        let raw = unpack_raw(&source, &DecompileOptions::default())
            .expect("webpack bundle should unpack");
        let entry = entry_of(&raw.modules);
        assert!(entry.contains("require(\"./module-1.js\")"), "{entry}");
        if call.contains("function entry") {
            assert!(
                entry.contains("function entry"),
                "self binding must survive: {entry}"
            );
        } else {
            assert!(
                entry.contains("value ="),
                "default initializer must survive: {entry}"
            );
        }
    }
}

#[test]
fn async_bootstrap_is_not_unwrapped_into_module_evaluation() {
    use wakaru_core::driver::test_support::unpack_raw;
    let source = bundle_with_startup("await consume(requireModule(1));").replacen(
        "(() => {",
        "(async () => {",
        1,
    );
    let raw =
        unpack_raw(&source, &DecompileOptions::default()).expect("raw fallback should succeed");
    assert_eq!(
        raw.modules.len(),
        1,
        "async bootstrap must retain the original boundary"
    );
    assert!(raw.modules[0].1.contains("async"));
}

#[test]
fn trailing_iife_unwraps_after_unused_empty_anchor_regardless_of_name() {
    use wakaru_core::driver::test_support::unpack_raw;
    for name in ["__webpack_exports__", "r"] {
        let source = bundle_with_startup(&format!(
            "var {name} = {{}}; (() => {{ consume(requireModule(1)); }})();"
        ));
        let raw = unpack_raw(&source, &DecompileOptions::default()).unwrap();
        let normal = expect_unpack(&source, "bundle.js");
        for entry in [entry_of(&raw.modules), entry_of(&normal)] {
            assert!(entry.contains("./module-1.js"), "{entry}");
            assert!(
                !entry.contains("=>"),
                "dead anchor must not prevent unwrapping: {entry}"
            );
        }
    }
}

#[test]
fn trailing_iife_preserves_anchor_used_as_an_application_object() {
    use wakaru_core::driver::test_support::unpack_raw;
    for name in ["app", "r", "__webpack_exports__"] {
        let source = bundle_with_startup(&format!(
            "var {name} = {{}}; (() => {{ {name}.value = requireModule(1); consume({name}); }})();"
        ));
        let raw = unpack_raw(&source, &DecompileOptions::default()).unwrap();
        let normal = expect_unpack(&source, "bundle.js");
        for entry in [entry_of(&raw.modules), entry_of(&normal)] {
            assert!(
                entry.contains(&format!("{name} = {{}}")),
                "live anchor must survive: {entry}"
            );
            assert!(entry.contains("./module-1.js"), "{entry}");
        }
    }
}

#[test]
fn trailing_async_iife_keeps_boundary_after_unused_mangled_anchor() {
    use wakaru_core::driver::test_support::unpack_raw;
    let source =
        bundle_with_startup("var r = {}; (async () => { await consume(requireModule(1)); })();");
    let raw = unpack_raw(&source, &DecompileOptions::default()).unwrap();
    let normal = expect_unpack(&source, "bundle.js");
    for entry in [entry_of(&raw.modules), entry_of(&normal)] {
        assert!(entry.contains("async"), "{entry}");
    }
}

#[test]
fn trailing_iife_export_anchor_requires_exclusive_helper_uses() {
    use wakaru_core::driver::test_support::unpack_raw;
    for extra in [
        "",
        "consume(__webpack_exports__);",
        "consume(() => __webpack_exports__);",
    ] {
        let source = bundle_with_startup(&format!(
            r#"
            requireModule.r = (object) => Object.defineProperty(object, "__esModule", {{ value: true }});
            requireModule.d = (object, defs) => {{ for (var key in defs) Object.defineProperty(object, key, {{ enumerable: true, get: defs[key] }}); }};
            var __webpack_exports__ = {{}};
            (() => {{
                requireModule.r(__webpack_exports__);
                requireModule.d(__webpack_exports__, {{ value: () => value }});
                var value = requireModule(1);
                {extra}
            }})();
        "#
        ));
        let raw = unpack_raw(&source, &DecompileOptions::default()).unwrap();
        let normal = expect_unpack(&source, "bundle.js");
        if extra.is_empty() {
            assert!(entry_of(&raw.modules).contains("exports"));
            assert!(entry_of(&normal).contains("export"));
            assert!(!entry_of(&normal).contains("__webpack_exports__"));
        } else {
            for entry in [entry_of(&raw.modules), entry_of(&normal)] {
                assert!(entry.contains("__webpack_exports__ = {}"), "{entry}");
                assert!(!entry.contains("consume(exports)"), "{entry}");
            }
        }
    }
}

#[test]
fn debug_id_snippet_merged_into_a_sequence_with_the_bootstrap_stays_in_entry() {
    // `@sentry/webpack-plugin` injects its release and debug-id snippet before
    // minification; Terser merges it and the bootstrap into one statement.
    // shape: producer webpack@5.111.1 + @sentry/webpack-plugin@5.4.1 + Terser;
    // release and debug ids synthetic, global renamed to `globalThis.lib`.
    let source = r#"!function(){try{var e="undefined"!=typeof window?window:"undefined"!=typeof global?global:"undefined"!=typeof globalThis?globalThis:"undefined"!=typeof self?self:{};e.SENTRY_RELEASE={id:"release-a"};var t=(new e.Error).stack;t&&(e._sentryDebugIds=e._sentryDebugIds||{},e._sentryDebugIds[t]="00000000-0000-4000-8000-000000000001",e._sentryDebugIdIdentifier="sentry-dbid-00000000-0000-4000-8000-000000000001")}catch(e){}}(),(()=>{var r={574(r,e,n){var t=n(240);e.describe=t.describe,e.name="entry-name"},240(r,e){e.describe=function(r){return"provider:"+r}}};const e={};globalThis.lib=function n(t){const i=e[t];if(void 0!==i)return i.exports;const c=e[t]={exports:{}};return r[t](c,c.exports,n),c.exports}(574)})();"#;

    let pairs = expect_unpack(source, "bundle.js");
    for name in ["module-240.js", "module-574.js"] {
        assert!(
            pairs.iter().any(|(file, _)| file == name),
            "{name} must be extracted, got {:?}",
            pairs.iter().map(|(file, _)| file).collect::<Vec<_>>()
        );
    }
    let entry = entry_of(&pairs);
    let snippet = entry
        .find(r#"id: "release-a""#)
        .unwrap_or_else(|| panic!("the snippet must stay in entry.js, got:\n{entry}"));
    let sink = entry
        .find("globalThis.lib = lib")
        .unwrap_or_else(|| panic!("the library assignment must stay, got:\n{entry}"));
    assert!(snippet < sink, "the snippet must run first, got:\n{entry}");
    assert!(
        validate_output_modules(&pairs).is_empty(),
        "output must validate: {:?}",
        validate_output_modules(&pairs)
    );
}

#[test]
fn bootstrap_merged_into_a_sequence_with_a_footer_keeps_the_footer_last() {
    // shape: producer webpack@5.111.1 mode=production (Terser), BannerPlugin
    // raw=true footer=true at its default stage; global renamed to
    // `globalThis.lib`.
    let source = r#"(()=>{var r={574(r,e){e.name="entry-name"}};const e={};globalThis.lib=function n(t){const i=e[t];if(void 0!==i)return i.exports;const c=e[t]={exports:{}};return r[t](c,c.exports,n),c.exports}(574)})(),globalThis.footer=1;"#;

    let pairs = expect_unpack(source, "bundle.js");
    let entry = entry_of(&pairs);
    let sink = entry
        .find("globalThis.lib = lib")
        .unwrap_or_else(|| panic!("the library assignment must stay, got:\n{entry}"));
    let footer = entry
        .find("globalThis.footer = 1")
        .unwrap_or_else(|| panic!("the footer must stay in entry.js, got:\n{entry}"));
    assert!(sink < footer, "the footer must run last, got:\n{entry}");
}

/// Rspack's minifier puts the JSONP chunk install in the runtime's sequence,
/// between the last `require.x = ...` and the startup (producer
/// `@rspack/core@2.3.2`, target web; see the `rspack-chunk-es2022-min`
/// fixture). `tail` continues the sequence after the install.
fn rspack_style_jsonp_install(tail: &str) -> String {
    format!(
        r#"
(() => {{
    var e = [, (e) => {{ e.exports = {{ value: 7 }}; }}];
    var n = {{}}, t, a;
    function r(o) {{
        var s = n[o];
        if (s !== undefined) return s.exports;
        var c = n[o] = {{ exports: {{}} }};
        e[o](c, c.exports, r);
        return c.exports;
    }}
    r.m = e, r.o = (obj, key) => Object.prototype.hasOwnProperty.call(obj, key), t = (p, c) => {{
        var [ids, mods] = c;
        for (var k in mods) r.o(mods, k) && (r.m[k] = mods[k]);
    }}, (a = globalThis.appChunk ||= []).forEach(t.bind(null, 0)), a.push = t.bind(null, a.push.bind(a)){tail};
}})();
"#
    )
}

#[test]
fn jsonp_install_in_the_runtime_sequence_stays_with_the_runtime() {
    let source = rspack_style_jsonp_install(", console.log(r(1).value)");
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js")
            && !entry.contains("appChunk")
            && !entry.contains("forEach"),
        "the JSONP install belongs to the runtime, got:\n{entry}"
    );
}

#[test]
fn jsonp_install_used_by_the_startup_stays_in_the_entry() {
    // Moving the install out would leave `a` unbound in the entry.
    let source = rspack_style_jsonp_install(", console.log(r(1).value, a.length)");
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("./module-1.js") && entry.contains("appChunk") && entry.contains("a.length"),
        "an install the startup reads must stay in the entry, got:\n{entry}"
    );
}

#[test]
fn runtime_only_file_keeps_its_jsonp_install_in_the_entry() {
    // Nothing follows the install (Next.js `webpack-runtime.js`), so moving
    // it to the runtime would leave no startup and the file would not unpack.
    let source = rspack_style_jsonp_install("");
    let pairs = expect_unpack(&source, "bundle.js");
    let entry = entry_of(&pairs);
    assert!(
        entry.contains("appChunk") && entry.contains("forEach"),
        "a runtime-only file keeps its install, got:\n{entry}"
    );
}

#[test]
fn webpack5_startup_of_a_strict_bootstrap_stays_strict() {
    // producer webpack@5.113.0 mode production target node: the entry only
    // loads a chunk with `import()`, so entry.js stays a script. Its startup
    // ran in the strict bootstrap, where the function it calls gets an
    // `undefined` receiver.
    let source = r#"(()=>{"use strict";var e={};const t={};function r(o){const n=t[o];if(void 0!==n)return n.exports;const u=t[o]={exports:{}};return e[o](u,u.exports,r),u.exports}r.m=e,(()=>{const e=Object.getPrototypeOf;let t;r.t=function(o,n){if(1&n&&(o=this(o)),8&n)return o;if("object"==typeof o&&o){if(4&n&&o.__esModule)return o;if(16&n&&"function"==typeof o.then)return o}const u=Object.create(null);r.r(u);const c=Object.create(null);t=t||[null,e({}),e([]),e(e)];for(var i=2&n&&o;("object"==typeof i||"function"==typeof i)&&!~t.indexOf(i);i=e(i))Object.getOwnPropertyNames(i).forEach(e=>c[e]=()=>o[e]);return c.default=()=>o,r.d(u,c),u}})(),r.d=(e,t)=>{for(var o in t)r.o(t,o)&&!r.o(e,o)&&Object.defineProperty(e,o,{enumerable:!0,get:t[o]})},r.f={},r.e=e=>{const t=[];return r.f.require(e,t),Promise.all(t)},r.u=e=>"lazy-node."+e+".chunk.js",r.o=(e,t)=>Object.prototype.hasOwnProperty.call(e,t),r.r=e=>{Object.defineProperties(e,{[Symbol.toStringTag]:{value:"Module"},__esModule:{value:!0}})},(()=>{const e={main:1};r.f.require=t=>{if(!e[t]){const o=require("./"+r.u(t));e[t]||(t=>{const o=t.modules,n=t.ids,u=t.runtime;for(var c in o)r.o(o,c)&&(r.m[c]=o[c]);u&&u(r);for(var i=0;i<n.length;i++)e[n[i]]=1})(o)}}})(),globalThis.result=r.e("src_probe_cjs").then(()=>r.t(626,19)).then(e=>{const t=e.default;return[function(){return void 0===this}(),t()].join()})})();"#;
    let modules = expect_unpack(source, "bundle.js");
    let entry = entry_of(&modules);
    assert!(
        entry.starts_with("\"use strict\";") && entry.contains("return this === undefined"),
        "{entry}"
    );
}
