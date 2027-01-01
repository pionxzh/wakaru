//! webpack 5 reads the default import of a module it could not prove ESM
//! through `require.n(x)` and each named import as a member of `x`. For a
//! provider marked `__esModule`, `.n` returns `exports.default`, so the
//! getter reads must not become the binding itself.

use wakaru_core::driver::test_support::unpack;
use wakaru_core::{validate_output_modules, DecompileOptions};

fn expect_unpack(source: &str) -> Vec<(String, String)> {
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
    output.modules
}

fn module<'a>(modules: &'a [(String, String)], name: &str) -> &'a str {
    &modules
        .iter()
        .find(|(file, _)| file == name)
        .unwrap_or_else(|| {
            panic!(
                "{name} should exist, got {:?}",
                modules.iter().map(|(file, _)| file).collect::<Vec<_>>()
            )
        })
        .1
}

fn bundle(modules: &str) -> String {
    format!(
        r#"(() => {{
    "use strict";
    var __webpack_modules__ = ({{
{modules}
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
    __webpack_require__.n = (module) => {{
        const getter = module && module.__esModule ?
            () => (module['default']) :
            () => (module);
        __webpack_require__.d(getter, {{ a: getter }});
        return getter;
    }};
    __webpack_require__.d = (exports, definition) => {{
        for(var key in definition) {{
            if(__webpack_require__.o(definition, key) && !__webpack_require__.o(exports, key)) {{
                Object.defineProperty(exports, key, {{ enumerable: true, get: definition[key] }});
            }}
        }}
    }};
    __webpack_require__.o = (obj, prop) => (Object.prototype.hasOwnProperty.call(obj, prop));
    let __webpack_exports__ = {{}};
    var _main__WEBPACK_IMPORTED_MODULE_0__ = __webpack_require__(10);
    globalThis.sink = Object.freeze({{
        get run() {{ return _main__WEBPACK_IMPORTED_MODULE_0__.e; }},
    }});
}})();
"#
    )
}

/// A provider built from ESM by swc: marked, with a default and named
/// exports written through `_export` getters.
const MARKED_PROVIDER: &str = r#"
        20(__unused_webpack_module, exports) {
            Object.defineProperty(exports, "__esModule", {
                value: true
            });
            function _export(target, all) {
                for(var name in all)Object.defineProperty(target, name, {
                    enumerable: true,
                    get: Object.getOwnPropertyDescriptor(all, name).get
                });
            }
            _export(exports, {
                get tick () {
                    return tick;
                },
                get total () {
                    return total;
                },
                get default () {
                    return Gadget;
                }
            });
            let total = 0;
            function tick() {
                total += 1;
            }
            class Gadget {
                constructor(name){
                    this.name = name;
                }
            }
        }
"#;

fn consumer(getter_reads: &str) -> String {
    format!(
        r#"
        10(__unused_webpack_module, __webpack_exports__, __webpack_require__) {{
            __webpack_require__.d(__webpack_exports__, {{
                e: () => (run)
            }});
            var _gadget__WEBPACK_IMPORTED_MODULE_0__ = __webpack_require__(20);
            var _gadget__WEBPACK_IMPORTED_MODULE_0___default = __webpack_require__.n(_gadget__WEBPACK_IMPORTED_MODULE_0__);
            function run() {{
                const before = _gadget__WEBPACK_IMPORTED_MODULE_0__.total;
                (0, _gadget__WEBPACK_IMPORTED_MODULE_0__.tick)();
                return [{getter_reads}, before, _gadget__WEBPACK_IMPORTED_MODULE_0__.total];
            }}
        }},
"#
    )
}

#[test]
fn getter_call_of_a_marked_provider_reads_its_default() {
    let source = bundle(&format!(
        "{}{}",
        consumer(r#"new (_gadget__WEBPACK_IMPORTED_MODULE_0___default())("one")"#),
        MARKED_PROVIDER
    ));
    let modules = expect_unpack(&source);
    let main = module(&modules, "module-10.js");
    assert!(
        main.contains(r#"import gadget, { tick, total } from "./module-20.js";"#)
            || main.contains(r#"{ tick, total } from "./module-20.js";"#),
        "the default and the named exports should be separate imports:\n{main}"
    );
    assert!(
        !main.contains(".tick") && !main.contains(".total"),
        "named exports should not be read as members of the default:\n{main}"
    );
    assert!(
        validate_output_modules(&modules).is_empty(),
        "unexpected graph findings: {:#?}",
        validate_output_modules(&modules)
    );
}

#[test]
fn dot_a_getter_read_of_a_marked_provider_reads_its_default() {
    let source = bundle(&format!(
        "{}{}",
        consumer(r#"new _gadget__WEBPACK_IMPORTED_MODULE_0___default.a("one")"#),
        MARKED_PROVIDER
    ));
    let modules = expect_unpack(&source);
    let main = module(&modules, "module-10.js");
    assert!(
        !main.contains(".tick") && !main.contains(".total"),
        "named exports should not be read as members of the default:\n{main}"
    );
    assert!(
        validate_output_modules(&modules).is_empty(),
        "unexpected graph findings: {:#?}",
        validate_output_modules(&modules)
    );
}

#[test]
fn getter_call_of_an_unmarked_provider_reads_the_whole_exports() {
    // Without `__esModule`, `.n` returns `module.exports` itself, so the
    // getter read is the required value and `.total` is a member of it.
    let provider = r#"
        20(module) {
            function Gadget(name) {
                this.name = name;
            }
            Gadget.total = 0;
            Gadget.tick = function() {
                Gadget.total += 1;
            };
            module.exports = Gadget;
        }
"#;
    let source = bundle(&format!(
        "{}{}",
        consumer(r#"new (_gadget__WEBPACK_IMPORTED_MODULE_0___default())("one")"#),
        provider
    ));
    let modules = expect_unpack(&source);
    let main = module(&modules, "module-10.js");
    assert!(
        !main.contains(".default"),
        "the getter read is the whole value, not its default:\n{main}"
    );
    assert!(
        main.contains(".total"),
        "`total` stays a member of the required value:\n{main}"
    );
}

#[test]
fn unused_getter_does_not_keep_a_default_import() {
    // webpack declares the getter even when the source imported only names;
    // the provider has no default export, so a default import cannot link.
    let consumer = r#"
        10(__unused_webpack_module, __webpack_exports__, __webpack_require__) {
            __webpack_require__.d(__webpack_exports__, {
                e: () => (run)
            });
            var _gadget__WEBPACK_IMPORTED_MODULE_0__ = __webpack_require__(20);
            var _gadget__WEBPACK_IMPORTED_MODULE_0___default = __webpack_require__.n(_gadget__WEBPACK_IMPORTED_MODULE_0__);
            function run() {
                return [_gadget__WEBPACK_IMPORTED_MODULE_0__.total, (0, _gadget__WEBPACK_IMPORTED_MODULE_0__.tick)()];
            }
        },
"#;
    let provider = r#"
        20(__unused_webpack_module, exports) {
            Object.defineProperty(exports, "__esModule", {
                value: true
            });
            exports.tick = exports.total = void 0;
            exports.total = 0;
            function tick() {
                exports.total += 1;
            }
            exports.tick = tick;
        }
"#;
    let source = bundle(&format!("{consumer}{provider}"));
    let modules = expect_unpack(&source);
    let main = module(&modules, "module-10.js");
    assert!(
        main.contains(r#"import { tick, total } from "./module-20.js";"#),
        "only the named imports should remain:\n{main}"
    );
    assert!(
        validate_output_modules(&modules).is_empty(),
        "unexpected graph findings: {:#?}",
        validate_output_modules(&modules)
    );
}

#[test]
fn getter_call_of_a_marked_provider_that_stays_commonjs_reads_its_default() {
    // The consumer writes to the provider's exports, so the provider stays
    // CommonJS and the default import holds its `module.exports`: the getter
    // read is that object's `default`.
    let consumer = r#"
        10(__unused_webpack_module, __webpack_exports__, __webpack_require__) {
            __webpack_require__.d(__webpack_exports__, {
                e: () => (run)
            });
            var _gadget__WEBPACK_IMPORTED_MODULE_0__ = __webpack_require__(20);
            var _gadget__WEBPACK_IMPORTED_MODULE_0___default = __webpack_require__.n(_gadget__WEBPACK_IMPORTED_MODULE_0__);
            function run() {
                _gadget__WEBPACK_IMPORTED_MODULE_0__.extra = 1;
                return [new (_gadget__WEBPACK_IMPORTED_MODULE_0___default())("one"), _gadget__WEBPACK_IMPORTED_MODULE_0__.total];
            }
        },
"#;
    let provider = r#"
        20(__unused_webpack_module, exports) {
            Object.defineProperty(exports, "__esModule", {
                value: true
            });
            exports.default = exports.total = void 0;
            exports.total = 0;
            class Gadget {
                constructor(name){
                    this.name = name;
                }
            }
            exports.default = Gadget;
        }
"#;
    let source = bundle(&format!("{consumer}{provider}"));
    let modules = expect_unpack(&source);
    let main = module(&modules, "module-10.js");
    assert!(
        main.contains(".default(\"one\")"),
        "the getter read should be the default of the required value:\n{main}"
    );
    assert!(
        main.contains(".total"),
        "`total` stays a member of the required value:\n{main}"
    );
}

#[test]
fn getter_call_of_a_provider_that_replaced_module_exports_is_left_alone() {
    // `.n` tests the value `require` returned: here `v`, which carries no
    // marker, so the getter returned `v` whole.
    let provider = r#"
        20(module, exports) {
            exports.__esModule = true;
            exports.default = void 0;
            class Gadget {
                constructor(name){
                    this.name = name;
                }
            }
            Gadget.total = 0;
            exports.default = Gadget;
            module.exports = exports.default;
        }
"#;
    let source = bundle(&format!(
        "{}{}",
        consumer(r#"new (_gadget__WEBPACK_IMPORTED_MODULE_0___default())("one")"#),
        provider
    ));
    let modules = expect_unpack(&source);
    let main = module(&modules, "module-10.js");
    assert!(
        !main.contains(".default"),
        "the getter returned the replaced value whole:\n{main}"
    );
}

#[test]
fn getter_call_through_a_kept_require_reads_the_default() {
    // The global write must run before the provider loads, so the consumer
    // keeps its `require` and stays CommonJS. The provider still becomes ESM,
    // whose namespace `require` returns: the getter read is its `default`.
    let consumer = r#"
        10(__unused_webpack_module, __webpack_exports__, __webpack_require__) {
            __webpack_require__.d(__webpack_exports__, {
                e: () => (run)
            });
            globalThis.gadgetMode = "test";
            var _gadget__WEBPACK_IMPORTED_MODULE_0__ = __webpack_require__(20);
            var _gadget__WEBPACK_IMPORTED_MODULE_0___default = __webpack_require__.n(_gadget__WEBPACK_IMPORTED_MODULE_0__);
            function run() {
                return _gadget__WEBPACK_IMPORTED_MODULE_0___default().describe();
            }
        },
"#;
    let provider = r#"
        20(__unused_webpack_module, exports) {
            Object.defineProperty(exports, "__esModule", {
                value: true
            });
            Object.defineProperty(exports, "default", {
                enumerable: true,
                get: function() {
                    return gadget;
                }
            });
            const mode = globalThis.gadgetMode;
            const gadget = {
                describe: () => "mode:" + mode
            };
        }
"#;
    let source = bundle(&format!("{consumer}{provider}"));
    let output = unpack(
        &source,
        DecompileOptions {
            filename: "bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("unpack should succeed");
    let main = module(&output.modules, "module-10.js");
    assert!(
        main.contains("require(\"./module-20.js\")"),
        "the consumer should keep its require:\n{main}"
    );
    assert!(
        main.contains(".default.describe()"),
        "the getter read should be the default of the namespace:\n{main}"
    );
    let provider = module(&output.modules, "module-20.js");
    assert!(
        provider.contains("export"),
        "the provider should be ESM:\n{provider}"
    );
    assert!(
        !output
            .warnings
            .iter()
            .any(|warning| format!("{warning:?}")
                .contains("interop that read its default was removed")),
        "no warning for a restored getter read: {:?}",
        output.warnings
    );
}

// ========================================================================
// `import * as ns` of a CommonJS provider: `require.t(x, 2)`
// ========================================================================

/// A harmony consumer that imports provider `id` as a namespace and uses
/// the namespace whole, through webpack's cached namespace object.
// shape: producer webpack@5.113.0 mode development, target node, an `.mjs`
// consumer of a CommonJS provider (`import * as ns`, the namespace kept in
// an object and enumerated)
fn namespace_consumer(id: &str) -> String {
    format!(
        r#"
        10(__unused_webpack_module, __webpack_exports__, __webpack_require__) {{
            __webpack_require__.d(__webpack_exports__, {{
                e: () => (run)
            }});
            var _shapes__WEBPACK_IMPORTED_MODULE_0__ = __webpack_require__({id});
            var _shapes__WEBPACK_IMPORTED_MODULE_0___namespace_cache;
            const keep = {{ ns: /*#__PURE__*/ (_shapes__WEBPACK_IMPORTED_MODULE_0___namespace_cache || (_shapes__WEBPACK_IMPORTED_MODULE_0___namespace_cache = __webpack_require__.t(_shapes__WEBPACK_IMPORTED_MODULE_0__, 2))) }};
            function run() {{
                return [Object.keys(keep.ns).sort().join("|"), keep.ns.default.size, keep.ns.area()];
            }}
        }},
"#
    )
}

/// Provider `key`: a CommonJS module writing two names on `exports`.
fn shapes_provider(key: &str) -> String {
    format!(
        r#"
        {key}(__unused_webpack_module, exports) {{
            exports.size = 3;
            exports.area = function () {{ return exports.size * 2; }};
        }}
"#
    )
}

/// Asserts the consumer reads the provider through a namespace import and
/// the provider stayed CommonJS, so the namespace holds `default`.
fn assert_namespace_of_commonjs_provider(modules: &[(String, String)], provider: &str) {
    let main = module(modules, "module-10.js");
    let specifier = format!("\"./{provider}\";");
    assert!(
        main.lines()
            .any(|line| line.starts_with("import * as ") && line.ends_with(&specifier))
            && !main.contains("require.t"),
        "the namespace object becomes a namespace import:\n{main}"
    );
    let shapes = module(modules, provider);
    assert!(
        shapes.contains("exports.size = 3") && !shapes.contains("export "),
        "the provider stays CommonJS, whose namespace holds `default`:\n{shapes}"
    );
    assert!(
        validate_output_modules(modules).is_empty(),
        "unexpected graph findings: {:#?}",
        validate_output_modules(modules)
    );
}

#[test]
fn namespace_object_of_a_commonjs_provider_keeps_it_commonjs() {
    let source = bundle(&format!(
        "{}{}",
        namespace_consumer("20"),
        shapes_provider("20")
    ));
    let modules = expect_unpack(&source);
    assert_namespace_of_commonjs_provider(&modules, "module-20.js");
}

#[test]
fn namespace_object_of_a_provider_named_cjs_becomes_a_namespace_import() {
    // A `.cjs` provider stays CommonJS by its name; `UnEsm` gives it a
    // default import, which the namespace object must not read.
    let source = bundle(&format!(
        "{}{}",
        namespace_consumer("\"./src/shapes.cjs\""),
        shapes_provider("\"./src/shapes.cjs\"")
    ));
    let modules = expect_unpack(&source);
    assert_namespace_of_commonjs_provider(&modules, "src/shapes.cjs");
}

#[test]
fn namespace_object_beside_a_whole_read_of_a_commonjs_provider() {
    // The binding is also read whole: it keeps the default import, and the
    // namespace object gets a namespace import of its own.
    let consumer = namespace_consumer("\"./src/shapes.cjs\"").replace(
        "keep.ns.area()];",
        "keep.ns.area(), _shapes__WEBPACK_IMPORTED_MODULE_0__];",
    );
    let source = bundle(&format!(
        "{}{}",
        consumer,
        shapes_provider("\"./src/shapes.cjs\"")
    ));
    let modules = expect_unpack(&source);
    assert_namespace_of_commonjs_provider(&modules, "src/shapes.cjs");
    let main = module(&modules, "module-10.js");
    assert!(
        main.lines().any(|line| line.starts_with("import ")
            && !line.contains("* as")
            && line.ends_with("from \"./src/shapes.cjs\";")),
        "the whole read keeps the default import:\n{main}"
    );
}

/// A webpack chunk whose module 10 is `consumer`, beside two modules that
/// only have side effects and one with named exports.
fn chunk(consumer: &str) -> String {
    format!(
        r#"
(self.webpackChunkapp = self.webpackChunkapp || []).push([[1], {{
    10: function(t, e, n) {{
        "use strict";
        {consumer}
    }},
    20: function(t, e) {{ window.first = 1; }},
    30: function(t, e) {{ window.second = 2; }},
    40: function(t, e) {{ e.run = function() {{ return 3; }}; }}
}}]);
"#
    )
}

#[test]
fn discarded_getter_of_a_side_effect_import_is_dropped() {
    // shape: wild-observed (`n.n(r)` for an import nothing reads)
    for consumer in [
        "var r = n(20); n.n(r); var o = n(30); n.n(o);",
        "var r = n(20), o = (n.n(r), n(30)); n.n(o);",
        "var r = n(20), o = n(30); n.n(r), n.n(o);",
        "n.n(n(20)); n.n(n(30));",
    ] {
        let modules = expect_unpack(&chunk(consumer));
        let code = module(&modules, "module-10.js");
        assert_eq!(
            code.trim(),
            "import \"./module-20.js\";\nimport \"./module-30.js\";",
            "{consumer}"
        );
        assert_eq!(validate_output_modules(&modules), vec![], "{consumer}");
    }
}

#[test]
fn discarded_getter_leaves_the_other_reads_of_its_import() {
    let modules = expect_unpack(&chunk("var r = n(40); n.n(r); window.x = (0, r.run)();"));
    let code = module(&modules, "module-10.js");
    assert!(!code.contains("__esModule"), "{code}");
    assert!(
        code.contains("import { run } from \"./module-40.js\";"),
        "{code}"
    );
    assert_eq!(validate_output_modules(&modules), vec![]);
}

#[test]
fn discarded_getter_in_a_callee_keeps_the_call_without_a_receiver() {
    // shape: hypothetical
    let modules = expect_unpack(&chunk(
        "var r = n(20); var o = { f: function() { return this; } }; window.x = (n.n(r), o.f)();",
    ));
    let code = module(&modules, "module-10.js");
    assert!(!code.contains("__esModule"), "{code}");
    assert!(code.contains("(0, o.f)()"), "{code}");
}

#[test]
fn discarded_getter_before_an_initializer_leaves_only_the_value() {
    // shape: wild-observed (a minifier merges `n.n(r)` into the next declarator)
    for init in ["window.innerWidth <= 768", "window.innerWidth"] {
        let modules = expect_unpack(&chunk(&format!(
            "var r = n(20), wide = (n.n(r), {init}); window.x = [wide, wide];"
        )));
        let code = module(&modules, "module-10.js");
        assert_eq!(
            code.trim(),
            format!(
                "import \"./module-20.js\";\nconst wide = {init};\nwindow.x = [\n    wide,\n    wide\n];"
            )
        );
    }
}

/// shape: producer webpack@5.111.1, `export default function () {}` and
/// `export default () => {}`. webpack 5.107 and later names an anonymous
/// default export with `__webpack_require__.dn`.
#[test]
fn default_name_runtime_call_is_removed() {
    let modules = expect_unpack(&bundle(
        r#"
        100: (module, exports, __webpack_require__) => {
            __webpack_require__.r(exports);
            __webpack_require__.d(exports, { "default": () => o });
            __webpack_require__.dn(o);
            var dep = __webpack_require__(102);
            function o() { return dep.value; }
        },
        101: (module, exports, __webpack_require__) => {
            __webpack_require__.r(exports), __webpack_require__.d(exports, { "default": () => o }), __webpack_require__.dn(o);
            var dep = __webpack_require__(102);
            const o = (x) => x + dep.value;
        },
        102: (module, exports, __webpack_require__) => {
            __webpack_require__.r(exports);
            __webpack_require__.d(exports, { value: () => value, other: () => other });
            const value = 1;
            const other = () => value;
            __webpack_require__.dn(other), globalThis.ready = true;
        }"#,
    ));
    for id in [100, 101, 102] {
        let code = module(&modules, &format!("module-{id}.js"));
        assert!(!code.contains("require"), "module-{id}:\n{code}");
    }
    let code = module(&modules, "module-100.js");
    assert!(
        code.contains("import { value } from \"./module-102.js\""),
        "the call must not hold the import back:\n{code}"
    );
    let code = module(&modules, "module-102.js");
    assert!(code.contains("\nglobalThis.ready = true;"), "{code}");
    assert!(!code.contains("0;"), "{code}");
}
