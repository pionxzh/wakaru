use crate::common;

use std::fs;

use wakaru_core::driver::test_support::{unpack, unpack_files, unpack_files_raw, UnpackInput};
use wakaru_core::driver::{
    link_imported_lazy_helpers, prepare_unpack_input, prepare_unpack_input_with_policy,
    unpack_prepared_inputs, unpack_prepared_inputs_with_policy, InputHelperExports,
    ScopeHoistPolicy,
};
use wakaru_core::rules::RewriteLevel;
use wakaru_core::{validate_output_modules, DecompileOptions};

fn fixture(path: &str) -> String {
    let full = format!("tests/bundles/webpack-gen/dist/{path}");
    fs::read_to_string(&full).unwrap_or_else(|e| panic!("failed to read {full}: {e}"))
}

fn assert_valid_module_graph(modules: &[(String, String)]) {
    let findings = validate_output_modules(modules);
    assert!(
        findings.is_empty(),
        "unexpected graph findings: {findings:#?}"
    );
}

/// The modules that no path of static imports leads to from `entry`.
fn unreachable_modules<'a>(modules: &'a [(String, String)], entry: &str) -> Vec<&'a str> {
    let mut reached = vec![entry.to_string()];
    let mut next = 0;
    while let Some(name) = reached.get(next).cloned() {
        next += 1;
        let code = module_code(modules, &name);
        for line in code.lines() {
            let specifier = line
                .strip_prefix("import ")
                .map(|import| {
                    import
                        .rsplit_once(" from ")
                        .map_or(import, |(_, from)| from)
                })
                .and_then(|specifier| specifier.strip_prefix('"')?.strip_suffix("\";"));
            let Some(specifier) = specifier else { continue };
            let mut path: Vec<&str> = name.split('/').collect();
            path.pop();
            for segment in specifier.split(['?', '#']).next().unwrap().split('/') {
                match segment {
                    "." => {}
                    ".." => {
                        path.pop();
                    }
                    segment => path.push(segment),
                }
            }
            let target = path.join("/");
            if !reached.contains(&target) {
                reached.push(target);
            }
        }
    }
    modules
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| !reached.iter().any(|reached| reached == name))
        .collect()
}

#[test]
fn webpack_exports_iife_preserves_a_shared_mutable_default() {
    // A webpack-extracted UMD factory mutates the supplied exports object.
    let provider = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    100: function(module, exports) {
        !function(out) {
            "use strict";
            out.value = 42;
            out.read = function() { return out.value; };
            globalThis.published = out;
            Object.defineProperty(out, "__esModule", { value: true });
        }(exports);
    }
}]);
"#;
    let consumer = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[2], {
    200: function(module, exports, load) {
        var provider = load(100);
        module.exports = provider;
    },
    300: function(module, exports, load) {
        var value = load(100).value;
        exports.result = value;
    }
}]);
"#;
    for emit_source_map in [false, true] {
        let inputs = vec![
            UnpackInput {
                filename: "provider.js".into(),
                source: provider.into(),
            },
            UnpackInput {
                filename: "consumer.js".into(),
                source: consumer.into(),
            },
        ];
        let output = unpack_files(
            inputs.clone(),
            DecompileOptions {
                emit_source_map,
                ..Default::default()
            },
        )
        .expect("exports-object IIFE should recover");
        assert_valid_module_graph(&output.modules);
        let provider = &output
            .modules
            .iter()
            .find(|(name, _)| name == "module-100.js")
            .unwrap()
            .1;
        assert!(provider.contains("export default"), "{provider}");
        assert!(provider.contains("globalThis.published"), "{provider}");
        assert!(!provider.contains("module.exports"), "{provider}");
        let raw = unpack_files_raw(inputs, &DecompileOptions::default())
            .expect("raw extraction should stay unchanged");
        let raw_provider = &raw
            .modules
            .iter()
            .find(|(name, _)| name == "module-100.js")
            .unwrap()
            .1;
        assert!(raw_provider.contains("}(exports)"), "{raw_provider}");
        assert!(!raw_provider.contains("_webpackExports"), "{raw_provider}");
    }
}

#[test]
fn webpack_chunks_recover_healthy_edges_beside_an_opaque_factory() {
    let application = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    100: function(module, exports, load) {
        var dependency = load(200);
        exports.result = dependency.answer;
    },
    400: function(module, exports) { exports.value = 42; }
}]);
"#;
    let library = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[2], {
    200: function(module, exports, load) {
        var dependency = load(400);
        exports.answer = dependency.value;
    },
    300: function(module, exports, load) {
        if (globalThis.useAlternate) load = globalThis.alternateLoader;
        module.exports = load(200);
    }
}]);
"#;

    for emit_source_map in [false, true] {
        let output = unpack_files(
            vec![
                UnpackInput {
                    filename: "app.js".into(),
                    source: application.into(),
                },
                UnpackInput {
                    filename: "library.js".into(),
                    source: library.into(),
                },
            ],
            DecompileOptions {
                emit_source_map,
                ..Default::default()
            },
        )
        .expect("healthy chunk edges should survive an opaque sibling");
        assert_eq!(output.warnings.len(), 1, "{:?}", output.warnings);
        assert_eq!(output.warnings[0].filename, "module-300.js");
        assert_eq!(
            output.warnings[0].kind,
            wakaru_core::UnpackWarningKind::WebpackFactoryRecoveryFailed
        );
        for (consumer, provider) in [
            ("module-100.js", "module-200.js"),
            ("module-200.js", "module-400.js"),
        ] {
            let code = &output
                .modules
                .iter()
                .find(|(name, _)| name == consumer)
                .unwrap()
                .1;
            assert!(
                code.contains(&format!("from \"./{provider}\"")),
                "{consumer}: {code}"
            );
            assert!(!code.contains("require("), "{consumer}: {code}");
        }
        assert_valid_module_graph(&output.modules);
    }
}

#[test]
fn webpack_chunks_do_not_replace_opaque_targets_with_same_numbered_modules() {
    let source = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    100: function(module, exports, load) { module.exports = load(200); },
    200: function(module, exports, load) {
        if (globalThis.useAlternate) load = globalThis.alternateLoader;
        module.exports = load;
    }
}]);
"#;
    let other = r#"
(self.webpackChunk_other = self.webpackChunk_other || []).push([[2], {
    200: function(module) { module.exports = "other"; }
}]);
"#;
    for reverse in [false, true] {
        let mut inputs = vec![
            UnpackInput {
                filename: "app.js".into(),
                source: source.into(),
            },
            UnpackInput {
                filename: "other.js".into(),
                source: other.into(),
            },
        ];
        if reverse {
            inputs.reverse();
        }
        let output = unpack_files(inputs, DecompileOptions::default()).unwrap();
        let consumer = &output
            .modules
            .iter()
            .find(|(name, _)| name == "module-100.js")
            .unwrap()
            .1;
        assert!(consumer.contains("require(200)"), "{consumer}");
        assert!(!consumer.contains("from "), "{consumer}");
        // The opaque module's own failure, and the kept call to it.
        let kinds = output
            .warnings
            .iter()
            .map(|warning| warning.kind)
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                wakaru_core::UnpackWarningKind::RuntimeResidual,
                wakaru_core::UnpackWarningKind::WebpackFactoryRecoveryFailed,
            ],
            "{:?}",
            output.warnings
        );
        assert!(
            output.warnings[0].filename == "module-100.js"
                && output.warnings[0]
                    .message
                    .contains("`200` in an opaque module"),
            "{:?}",
            output.warnings
        );
    }
}

#[test]
fn webpack5_commonjs_chunk_unpacks_modules() {
    let source = fixture("wp5-dynamic/src_greet_js.bundle.js");
    let output = unpack(
        &source,
        DecompileOptions {
            filename: "src_greet_js.bundle.js".to_string(),
            ..Default::default()
        },
    )
    .expect("webpack5 CommonJS chunk should unpack");

    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    assert!(
        output
            .modules
            .iter()
            .any(|(name, code)| name == "src/greet.js" && code.contains("function greet")),
        "expected extracted src/greet.js module, got {:?}",
        output
            .modules
            .iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    );
}

#[test]
fn webpack5_dynamic_entry_and_chunk_unpack_together() {
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "bundle.js".to_string(),
                source: fixture("wp5-dynamic/bundle.js"),
            },
            UnpackInput {
                filename: "src_greet_js.bundle.js".to_string(),
                source: fixture("wp5-dynamic/src_greet_js.bundle.js"),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("entry and chunk should unpack together");

    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );

    let mut modules = output.modules;
    modules.sort_by(|(a, _), (b, _)| a.cmp(b));

    let names = modules
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"entry.js"), "missing entry.js: {names:?}");
    assert!(
        names.contains(&"src/version.js"),
        "missing entry bundle module: {names:?}"
    );
    assert!(
        names.contains(&"src/greet.js"),
        "missing chunk module: {names:?}"
    );

    let entry = modules
        .iter()
        .find(|(name, _)| name == "entry.js")
        .map(|(_, code)| code)
        .expect("entry.js should exist");
    assert!(
        entry.contains("./src/greet.js"),
        "entry should reference the chunk module path:\n{entry}"
    );

    common::assert_each_snapshot(
        modules.iter().map(|(filename, code)| {
            let snap_name = format!(
                "multi_file_wp5_dynamic__{}",
                filename.replace(['/', '\\'], "_").trim_end_matches(".js")
            );
            (snap_name, code)
        }),
        |name, code| insta::assert_snapshot!(name, code),
    );
}

#[test]
fn webpack5_dynamic_min_runtime_entry_and_chunk_unpack_together() {
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "bundle.js".to_string(),
                source: fixture("wp5-dynamic-min/bundle.js"),
            },
            UnpackInput {
                filename: "529.bundle.js".to_string(),
                source: fixture("wp5-dynamic-min/529.bundle.js"),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("runtime-only entry and chunk should unpack together");

    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );

    let entry = output
        .modules
        .iter()
        .find(|(name, _)| name == "entry.js")
        .map(|(_, code)| code)
        .expect("runtime entry should be preserved as entry.js");
    assert!(
        entry.contains("./module-529.js"),
        "entry should reference the final numeric chunk module path:\n{entry}"
    );

    assert!(
        output
            .modules
            .iter()
            .any(|(name, _)| name == "module-529.js"),
        "chunk module should be preserved: {:?}",
        output
            .modules
            .iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    );
}

#[test]
fn rspack_es2022_entry_and_chunk_unpack_together() {
    // An ES2022 target makes Rspack push chunks through
    // `(globalThis.rspackChunk ||= []).push(...)`.
    let chunk = fixture("rspack-chunk-es2022-min/466.bundle.js");
    assert!(
        chunk.contains("(globalThis.rspackChunk||=[]).push("),
        "fixture should use the logical-assignment push:\n{chunk}"
    );

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "bundle.js".to_string(),
                source: fixture("rspack-chunk-es2022-min/bundle.js"),
            },
            UnpackInput {
                filename: "466.bundle.js".to_string(),
                source: chunk,
            },
        ],
        DecompileOptions::default(),
    )
    .expect("entry and chunk should unpack together");

    let names = output
        .modules
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    let module = |name: &str| {
        output
            .modules
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, code)| code)
            .unwrap_or_else(|| panic!("{name} should exist: {names:?}"))
    };
    assert!(
        module("module-529.js").contains("greet"),
        "the chunk module should keep its export"
    );
    let caller = module("module-128.js");
    assert!(
        caller.contains("./module-529.js"),
        "the lazy import should link to the chunk module:\n{caller}"
    );
    // The JSONP install sits in the runtime's sequence, not in its own
    // IIFE as in webpack; it is runtime and must not reach the entry.
    let entry = module("entry.js");
    assert!(
        entry.contains("./module-128.js")
            && !entry.contains("rspackChunk")
            && !entry.contains("forEach"),
        "entry.js should hold only the startup:\n{entry}"
    );
}

#[test]
fn webpack5_multi_file_rewrites_unambiguous_numeric_chunk_id() {
    let entry = r#"
(() => {
  var __webpack_modules__ = ({
    10: function(module, exports, __webpack_require__) {
      module.exports = "entry";
    }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  __webpack_require__.e = function(id) { return Promise.resolve(id); };
  __webpack_require__.t = function(value) { return value; };
  (() => {
    __webpack_require__.e(529).then(__webpack_require__.t.bind(__webpack_require__, 529, 19));
  })();
})();
"#;
    let chunk = r#"
exports.id = 529;
exports.ids = [529];
exports.modules = {
  529: function(module, exports) {
    exports.answer = 42;
  }
};
"#;

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "entry.js".to_string(),
                source: entry.to_string(),
            },
            UnpackInput {
                filename: "529.bundle.js".to_string(),
                source: chunk.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("entry and numeric chunk should unpack together");

    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    let entry = output
        .modules
        .iter()
        .find(|(name, _)| name == "entry.js")
        .map(|(_, code)| code)
        .expect("entry.js should exist");
    assert!(
        entry.contains("./module-529.js"),
        "entry should reference the final chunk module path:\n{entry}"
    );
    assert!(
        !entry.contains(", 529,"),
        "entry should not keep the raw numeric module id:\n{entry}"
    );
}

#[test]
fn webpack5_multi_file_rewrites_chunk_id_in_every_lazy_loader_form() {
    // webpack 5.111 calls the loader from an arrow, 5.107 binds the plain
    // require, and webpack 4 binds `require.t` to `null`; each needs the
    // chunk module's path, as the bound `require.t` already gets.
    for loader in [
        "() => __webpack_require__.t(529, 19)",
        "() => (__webpack_require__(529))",
        "function () { return __webpack_require__(529); }",
        "__webpack_require__.bind(__webpack_require__, 529)",
        "__webpack_require__.t.bind(null, 529, 7)",
    ] {
        let entry = WEBPACK5_LAZY_CHUNK_ENTRY.replace("LOADER", loader);
        let entry = unpack_entry_with_chunk_529(entry);
        // `require.e(529)` keeps its chunk id.
        let loader_part = entry.replace("e(529)", "");
        assert!(
            entry.contains("./module-529.js")
                && !loader_part.contains("529,")
                && !loader_part.contains("(529)"),
            "`{loader}` should load the chunk module by its path:\n{entry}"
        );
    }
}

#[test]
fn webpack5_multi_file_keeps_value_argument_of_require_t_without_load_bit() {
    // Without `mode & 1`, `require.t`'s first argument is a value, not an id.
    let entry = WEBPACK5_LAZY_CHUNK_ENTRY.replace("LOADER", "() => __webpack_require__.t(529, 2)");
    let entry = unpack_entry_with_chunk_529(entry);
    assert!(
        entry.contains("t(529, 2)") && !entry.contains("./module-529.js"),
        "a value argument must stay as written:\n{entry}"
    );
}

const WEBPACK5_LAZY_CHUNK_ENTRY: &str = r#"
(() => {
  var __webpack_modules__ = ({
    10: function(module, exports, __webpack_require__) {
      module.exports = "entry";
    }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  __webpack_require__.e = function(id) { return Promise.resolve(id); };
  __webpack_require__.t = function(value) { return value; };
  (() => {
    __webpack_require__.e(529).then(LOADER);
  })();
})();
"#;

/// The recovered `entry.js` of `entry` unpacked with chunk 529, which holds
/// module 529.
fn unpack_entry_with_chunk_529(entry: String) -> String {
    let chunk = r#"
exports.id = 529;
exports.ids = [529];
exports.modules = {
  529: function(module, exports) {
    exports.answer = 42;
  }
};
"#;
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "entry.js".to_string(),
                source: entry,
            },
            UnpackInput {
                filename: "529.bundle.js".to_string(),
                source: chunk.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("entry and numeric chunk should unpack together");
    output
        .modules
        .into_iter()
        .find(|(name, _)| name == "entry.js")
        .map(|(_, code)| code)
        .expect("entry.js should exist")
}

#[test]
fn webpack5_multi_file_raw_rewrites_unambiguous_numeric_chunk_id() {
    let entry = r#"
(() => {
  var __webpack_modules__ = ({
    10: function(module, exports, __webpack_require__) {
      module.exports = "entry";
    }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  __webpack_require__.e = function(id) { return Promise.resolve(id); };
  __webpack_require__.t = function(value) { return value; };
  (() => {
    __webpack_require__.e(529).then(__webpack_require__.t.bind(__webpack_require__, 529, 19));
  })();
})();
"#;
    let chunk = r#"
exports.id = 529;
exports.ids = [529];
exports.modules = {
  529: function(module, exports) {
    exports.answer = 42;
  }
};
"#;

    let output = unpack_files_raw(
        vec![
            UnpackInput {
                filename: "entry.js".to_string(),
                source: entry.to_string(),
            },
            UnpackInput {
                filename: "529.bundle.js".to_string(),
                source: chunk.to_string(),
            },
        ],
        &DecompileOptions::default(),
    )
    .expect("raw entry and numeric chunk should unpack together");

    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    let entry = output
        .modules
        .iter()
        .find(|(name, _)| name == "entry.js")
        .map(|(_, code)| code)
        .expect("entry.js should exist");
    assert!(
        entry.contains("./module-529.js"),
        "raw entry should reference the final chunk module path:\n{entry}"
    );
    assert!(
        !entry.contains(", 529,"),
        "raw entry should not keep the raw numeric module id:\n{entry}"
    );
    assert!(
        !entry.contains("export "),
        "raw output should not run ESM recovery:\n{entry}"
    );
}

#[test]
fn unpack_files_restores_imported_tslib_helper_from_exported_function_provider() {
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "helpers.js".to_string(),
                source: r#"
function helper(source, excluded) {
    var target = {};
    for (var key in source) {
        if (Object.prototype.hasOwnProperty.call(source, key) && excluded.indexOf(key) < 0) {
            target[key] = source[key];
        }
    }
    if (source != null && typeof Object.getOwnPropertySymbols === "function") {
        for (var i = 0, key = Object.getOwnPropertySymbols(source); i < key.length; i++) {
            if (excluded.indexOf(key[i]) < 0 && Object.prototype.propertyIsEnumerable.call(source, key[i])) {
                target[key[i]] = source[key[i]];
            }
        }
    }
    return target;
}
export { helper as __rest };
"#
                .to_string(),
            },
            UnpackInput {
                filename: "consumer.js".to_string(),
                source: r#"
import { __rest } from "./helpers.js";
var label = props.label, rest = __rest(props, ["label"]);
use(label, rest);
"#
                .to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("plain multi-file inputs should decompile through unpack barrier");

    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );

    let consumer = output
        .modules
        .iter()
        .find(|(name, _)| name == "consumer.js")
        .map(|(_, code)| code)
        .expect("consumer module should exist");
    assert!(
        consumer.contains("const { label, ...rest } = props;"),
        "consumer should restore imported __rest helper into object rest:\n{consumer}"
    );
    assert!(
        !consumer.contains("__rest(props"),
        "consumer should not keep the imported helper call:\n{consumer}"
    );
}

#[test]
fn webpack5_multi_file_rewrites_same_directory_dot_relative_chunk() {
    let entry = r#"
(() => {
  function require(id) { return {}; }
  require.m = {};
  require.f = {};
  require.e = function(id) { return Promise.resolve(id); };
  require.u = function(id) { return id + ".bundle.js"; };
  require.t = function(value) { return value; };
  require.e(999).then(require.t.bind(require, 999, 19));
})();
"#;
    let chunk = r#"
exports.ids = [999];
exports.modules = {
  999: function(module, exports) {
    module.exports = "same directory chunk";
  }
};
"#;

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "entry.js".to_string(),
                source: entry.to_string(),
            },
            UnpackInput {
                filename: "./999.bundle.js".to_string(),
                source: chunk.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("same-directory dot-relative chunk should unpack with entry");

    let entry = output
        .modules
        .iter()
        .find(|(name, _)| name == "entry.js")
        .map(|(_, code)| code)
        .expect("entry.js should exist");
    assert!(
        entry.contains("./module-999.js"),
        "dot-relative chunk input should share the entry input group:\n{entry}"
    );
}

#[test]
fn webpack5_multi_file_does_not_rewrite_async_request_without_matching_chunk_id() {
    let entry = r#"
(() => {
  function require(id) { return {}; }
  require.m = {};
  require.f = {};
  require.e = function(id) { return Promise.resolve(id); };
  require.u = function(id) { return id + ".bundle.js"; };
  require.t = function(value) { return value; };
  require.e(999).then(require.t.bind(require, 999, 19));
})();
"#;
    let unrelated_chunk = r#"
exports.ids = [123];
exports.modules = {
  999: function(module, exports) {
    module.exports = "unrelated runtime";
  }
};
"#;

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "entry.js".to_string(),
                source: entry.to_string(),
            },
            UnpackInput {
                filename: "123.bundle.js".to_string(),
                source: unrelated_chunk.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("detected unrelated webpack inputs should unpack independently");

    let entry = output
        .modules
        .iter()
        .find(|(name, _)| name == "entry.js")
        .map(|(_, code)| code)
        .expect("entry.js should exist");
    assert!(
        !entry.contains("./module-999.js"),
        "async request should not be rewritten without a matching chunk id:\n{entry}"
    );
    assert!(
        entry.contains(", 999,"),
        "async request should keep the original numeric module id:\n{entry}"
    );
}

#[test]
fn webpack5_multi_file_does_not_rewrite_matching_ids_without_chunk_filename_match() {
    let entry = r#"
(() => {
  function require(id) { return {}; }
  require.m = {};
  require.f = {};
  require.e = function(id) { return Promise.resolve(id); };
  require.u = function(id) { return id + ".bundle.js"; };
  require.t = function(value) { return value; };
  require.e(999).then(require.t.bind(require, 999, 19));
})();
"#;
    let unrelated_chunk = r#"
exports.ids = [999];
exports.modules = {
  999: function(module, exports) {
    module.exports = "unrelated runtime";
  }
};
"#;

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "entry.js".to_string(),
                source: entry.to_string(),
            },
            UnpackInput {
                filename: "unrelated.bundle.js".to_string(),
                source: unrelated_chunk.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("detected unrelated webpack inputs should unpack independently");

    let entry = output
        .modules
        .iter()
        .find(|(name, _)| name == "entry.js")
        .map(|(_, code)| code)
        .expect("entry.js should exist");
    assert!(
        !entry.contains("./module-999.js"),
        "matching numeric ids should not rewrite without a matching chunk filename:\n{entry}"
    );
    assert!(
        entry.contains(", 999,"),
        "async request should keep the original numeric module id:\n{entry}"
    );
}

#[test]
fn webpack5_multi_file_rewrites_unambiguous_bare_require_across_inputs() {
    let entry = r#"
(() => {
  var __webpack_modules__ = ({
    20: function(module, exports, require) {
      "use strict";
      var other = require(999);
      module.exports = other;
    }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  __webpack_require__(20);
})();
"#;
    let chunk = r#"
exports.modules = {
  999: function(module, exports) {
    module.exports = "shared runtime";
  }
};
"#;

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "entry.js".to_string(),
                source: entry.to_string(),
            },
            UnpackInput {
                filename: "shared.bundle.js".to_string(),
                source: chunk.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("inputs should unpack together");

    let module_20 = output
        .modules
        .iter()
        .find(|(name, _)| name == "module-20.js")
        .map(|(_, code)| code)
        .expect("module-20.js should exist");
    assert!(
        module_20.contains("./module-999.js"),
        "bare numeric require should link to the unique extracted module:\n{module_20}"
    );
    assert!(
        !module_20.contains("require(999)"),
        "bare numeric require should be rewritten before UnEsm:\n{module_20}"
    );
}

#[test]
fn webpack5_multi_file_links_array_checked_chunks_within_their_build() {
    let push = |global: &str, payload: &str| {
        format!(
            r#"(Array.isArray(self["{global}"]) ? self["{global}"] : (self["{global}"] = [])).push({payload});"#
        )
    };
    // Another build on the same page also has a module 100; only the chunk
    // pushing into the same global may satisfy `r(100)`.
    let inputs = [
        (
            "provider.js",
            push("webpackChunk_app", "[[1],{100(e,t){t.value=42}}]"),
        ),
        (
            "other.js",
            push("webpackChunk_widget", "[[1],{100(e,t){t.other=1}}]"),
        ),
        (
            "consumer.js",
            push(
                "webpackChunk_app",
                "[[2],{200(e,t,r){var n=r(100);t.result=n.value}}]",
            ),
        ),
    ];

    let output = unpack_files(
        inputs
            .into_iter()
            .map(|(filename, source)| UnpackInput {
                filename: filename.to_string(),
                source,
            })
            .collect(),
        DecompileOptions::default(),
    )
    .expect("array-checked chunks should unpack together");

    assert_valid_module_graph(&output.modules);
    let names = output
        .modules
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    let module_200 = output
        .modules
        .iter()
        .find(|(name, _)| name.ends_with("module-200.js"))
        .map(|(_, code)| code)
        .unwrap_or_else(|| panic!("module-200.js should exist: {names:?}"));
    let provider = output
        .modules
        .iter()
        .find(|(name, code)| name.ends_with("module-100.js") && code.contains("42"))
        .map(|(name, _)| name)
        .unwrap_or_else(|| panic!("provider module should exist: {names:?}"));
    let provider_file = provider.rsplit('/').next().unwrap();
    assert!(
        module_200.contains(provider_file),
        "numeric require should link to its own build's module ({provider}):\n{module_200}\n{names:?}"
    );
}

#[test]
fn webpack5_multi_file_unpacks_logical_assignment_chunks() {
    let provider = r#"(globalThis.rspackChunkapp||=[]).push([[1],{100(e,t){t.value=42}}]);"#;
    let consumer = r#"(globalThis.rspackChunkapp||=[]).push([[2],{200(e,t,r){var n=r(100);t.result=n.value}}]);"#;

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "provider.js".to_string(),
                source: provider.to_string(),
            },
            UnpackInput {
                filename: "consumer.js".to_string(),
                source: consumer.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("logical-assignment chunks should unpack together");

    assert_valid_module_graph(&output.modules);
    let module_200 = output
        .modules
        .iter()
        .find(|(name, _)| name == "module-200.js")
        .map(|(_, code)| code)
        .expect("module-200.js should exist");
    assert!(
        module_200.contains("./module-100.js"),
        "numeric require should link across chunks:\n{module_200}"
    );
    assert!(
        output
            .modules
            .iter()
            .any(|(name, _)| name == "module-100.js"),
        "provider chunk module should be emitted: {:?}",
        output
            .modules
            .iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    );
}

#[test]
fn webpack5_multi_file_raw_rewrites_unambiguous_bare_require_across_inputs() {
    let entry = r#"
(() => {
  var __webpack_modules__ = ({
    20: function(module, exports, require) {
      "use strict";
      var other = require(999);
      module.exports = other;
    }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  __webpack_require__(20);
})();
"#;
    let chunk = r#"
exports.modules = {
  999: function(module, exports) {
    module.exports = "shared runtime";
  }
};
"#;

    let output = unpack_files_raw(
        vec![
            UnpackInput {
                filename: "entry.js".to_string(),
                source: entry.to_string(),
            },
            UnpackInput {
                filename: "shared.bundle.js".to_string(),
                source: chunk.to_string(),
            },
        ],
        &DecompileOptions::default(),
    )
    .expect("raw inputs should unpack together");

    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    let module_20 = output
        .modules
        .iter()
        .find(|(name, _)| name == "module-20.js")
        .map(|(_, code)| code)
        .expect("module-20.js should exist");
    assert!(
        module_20.contains("./module-999.js"),
        "raw bare numeric require should link to the unique extracted module:\n{module_20}"
    );
    assert!(
        !module_20.contains("require(999)"),
        "raw bare numeric require should be rewritten without running rules:\n{module_20}"
    );
    assert!(
        !module_20.contains("export "),
        "raw output should not run ESM recovery:\n{module_20}"
    );
}

#[test]
fn webpack5_multi_file_rewrites_bare_require_across_nested_chunk_directories() {
    let entry = r#"
(() => {
  var __webpack_modules__ = ({
    20: function(module, exports, require) {
      "use strict";
      var other = require(999);
      module.exports = other;
    }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  __webpack_require__(20);
})();
"#;
    let chunk = r#"
exports.modules = {
  999: function(module, exports) {
    module.exports = "shared runtime";
  }
};
"#;

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "chunks/496.js".to_string(),
                source: entry.to_string(),
            },
            UnpackInput {
                filename: "chunks/pages/_app.js".to_string(),
                source: chunk.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("nested chunk inputs should unpack together");

    let module_20 = output
        .modules
        .iter()
        .find(|(name, _)| name == "module-20.js")
        .map(|(_, code)| code)
        .expect("module-20.js should exist");
    assert!(
        module_20.contains("./module-999.js"),
        "bare numeric require should link to the globally unique extracted module:\n{module_20}"
    );
}

#[test]
fn webpack5_multi_file_does_not_rewrite_plain_fallback_bind_across_inputs() {
    let plain = r#"
const api = {
  t(value) {
    return value;
  },
};
const load = api.t.bind(api, 999, 19);
export { load };
"#;
    let unrelated_chunk = r#"
exports.modules = {
  999: function(module, exports) {
    module.exports = "unrelated runtime";
  }
};
"#;

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "plain.js".to_string(),
                source: plain.to_string(),
            },
            UnpackInput {
                filename: "unrelated.bundle.js".to_string(),
                source: unrelated_chunk.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("plain fallback and unrelated chunk should unpack independently");

    let plain = output
        .modules
        .iter()
        .find(|(name, _)| name == "plain.js")
        .map(|(_, code)| code)
        .expect("plain.js should exist");
    assert!(
        !plain.contains("./module-999.js"),
        "plain fallback input should not be rewritten against an unrelated chunk:\n{plain}"
    );
    assert!(
        plain.contains("999"),
        "plain fallback input should preserve the original bind argument:\n{plain}"
    );
}

#[test]
fn webpack5_multi_file_does_not_rewrite_duplicate_numeric_ids() {
    let entry = r#"
(() => {
  var __webpack_modules__ = ({});
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  __webpack_require__.t = function(value) { return value; };
  (() => {
    const load = __webpack_require__.t.bind(__webpack_require__, 529, 19);
    load();
  })();
})();
"#;
    let chunk = r#"
exports.modules = {
  529: function(module, exports) {
    exports.answer = 42;
  }
};
"#;

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "entry.js".to_string(),
                source: entry.to_string(),
            },
            UnpackInput {
                filename: "a.bundle.js".to_string(),
                source: chunk.to_string(),
            },
            UnpackInput {
                filename: "b.bundle.js".to_string(),
                source: chunk.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("entry and duplicate chunks should unpack together");

    let filenames = output
        .modules
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    assert!(
        filenames.contains(&"module-529.js") && filenames.contains(&"module-529_2.js"),
        "duplicate filenames should be stabilized before facts/output: {filenames:?}"
    );

    let entry = output
        .modules
        .iter()
        .find(|(name, _)| name == "entry.js")
        .map(|(_, code)| code)
        .expect("entry.js should exist");
    assert!(
        entry.contains(", 529,"),
        "ambiguous duplicate module id should not be globally rewritten:\n{entry}"
    );
}

fn scope_bundle(offset: usize) -> String {
    format!(
        r#"
function helperA1() {{ return {offset}; }}
function helperA2() {{ return helperA1() + 1; }}
function helperA3() {{ return helperA2() * 2; }}
function helperA4() {{ return helperA3() + 3; }}
function publicA() {{ return helperA4(); }}

function helperB1() {{ return {offset}0; }}
function helperB2() {{ return helperB1() + 10; }}
function helperB3() {{ return helperB2() * 20; }}
function helperB4() {{ return helperB3() + 30; }}
function publicB() {{ return helperB4(); }}

const result = publicA() + publicB();
console.log(result);
"#
    )
}

#[test]
fn scope_hoist_processed_input_keeps_public_esm_path() {
    let target = include_str!("fixtures/public-path-facade/scope/index-hash.js");
    let consumer = include_str!("fixtures/public-path-facade/scope/consumer.js");

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "consumer.js".to_string(),
                source: consumer.to_string(),
            },
            UnpackInput {
                filename: "index-hash.js".to_string(),
                source: target.to_string(),
            },
            UnpackInput {
                filename: "left.js".to_string(),
                source: include_str!("fixtures/public-path-facade/scope/left.js").to_string(),
            },
            UnpackInput {
                filename: "right.js".to_string(),
                source: include_str!("fixtures/public-path-facade/scope/right.js").to_string(),
            },
        ],
        DecompileOptions {
            heuristic_split: true,
            ..Default::default()
        },
    )
    .expect("scope-hoisted target should unpack with its public path");

    let facade = output
        .modules
        .iter()
        .find(|(filename, _)| filename == "index-hash.js")
        .map(|(_, code)| code)
        .unwrap_or_else(|| {
            panic!(
                "public facade path must survive: {:?}",
                output
                    .modules
                    .iter()
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>()
            )
        });
    assert!(
        facade.contains("export { liveValue }") && facade.contains("readDefault as default"),
        "the facade must export what the input exported:\n{facade}"
    );
    let owner = output
        .modules
        .iter()
        .find(|(_, code)| code.contains("liveValue = 1"))
        .map(|(_, code)| code)
        .expect("one child declares the live export");
    assert!(
        owner.contains("liveValue += 1") || owner.contains("liveValue++"),
        "the writer of a live export must stay with its declaration:\n{owner}"
    );
    assert!(
        facade.contains("export * from \"./left.js\"")
            && facade.contains("export * from \"./right.js\""),
        "the facade must retain ambiguous star re-exports for the ESM linker:\n{facade}"
    );
    assert!(
        !facade.contains("export { helperA") && !facade.contains("export { helperB"),
        "splitter-only helper bindings must not leak through the public facade:\n{facade}"
    );
    assert!(
        output
            .modules
            .iter()
            .any(|(filename, _)| filename.starts_with("index-hash/")),
        "generated children should follow recursive split naming discipline"
    );
    assert_valid_module_graph(&output.modules);
}

#[test]
fn esbuild_processed_chunk_keeps_public_esm_path() {
    let target = include_str!("fixtures/public-path-facade/esbuild/chunk-hash.js");
    let consumer = include_str!("fixtures/public-path-facade/esbuild/consumer.js");

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "consumer.js".to_string(),
                source: consumer.to_string(),
            },
            UnpackInput {
                filename: "chunk-hash.js".to_string(),
                source: target.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("esbuild chunk should unpack with its public path");

    assert!(output
        .detected_formats
        .contains(&wakaru_core::BundleFormat::Esbuild));
    assert!(
        output
            .modules
            .iter()
            .any(|(filename, _)| filename == "chunk-hash.js"),
        "esbuild facade path must survive: {:?}",
        output
            .modules
            .iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    );
    assert!(
        output
            .modules
            .iter()
            .any(|(filename, _)| filename.starts_with("chunk-hash/")),
        "esbuild children should be namespaced beneath the facade"
    );
    assert_valid_module_graph(&output.modules);
}

#[test]
fn scope_hoist_facade_children_rebase_carried_relative_references() {
    let target = r#"
function helperA1() { return import("../shared/dynamic.js"); }
function helperA2() { return helperA1(); }
function helperA3() { return helperA2(); }
function helperA4() { return helperA3(); }
function publicA() { return helperA4(); }

function helperB1() { return require("../shared/required.js"); }
function helperB2() { return helperB1(); }
function helperB3() { return helperB2(); }
function helperB4() { return helperB3(); }
function publicB() { return helperB4(); }

console.log(publicA(), publicB());
export { publicA, publicB };
"#;
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "consumer.js".to_string(),
                source: "import { publicA } from \"./assets/index-hash.js\"; console.log(publicA);"
                    .to_string(),
            },
            UnpackInput {
                filename: "assets/index-hash.js".to_string(),
                source: target.to_string(),
            },
            UnpackInput {
                filename: "shared/dynamic.js".to_string(),
                source: "export const dynamicValue = 1;".to_string(),
            },
            UnpackInput {
                filename: "shared/required.js".to_string(),
                source: "export default 2;".to_string(),
            },
        ],
        DecompileOptions {
            heuristic_split: true,
            ..Default::default()
        },
    )
    .expect("scope-hoisted child references should follow the facade move");

    let moved_references = output
        .modules
        .iter()
        .filter(|(filename, _)| filename.starts_with("assets/index-hash/"))
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        moved_references.contains("../../shared/dynamic.js")
            && moved_references.contains("../../shared/required.js"),
        "carried references must remain relative to the physical input after child namespacing:\n{moved_references}"
    );
    assert_valid_module_graph(&output.modules);
}

#[test]
fn esbuild_facade_children_rebase_carried_relative_references() {
    let target = r#"
var lazy = (init, cache) => () => (init && (cache = init(init = 0)), cache);
var init_a = lazy(() => { value_a = import("../shared/dynamic.js"); });
var init_b = lazy(() => { value_b = require("../shared/required.js"); });
var init_c = lazy(() => { value_c = 3; });
var init_d = lazy(() => { value_d = 4; });
var init_e = lazy(() => { value_e = 5; });
var value_a, value_b, value_c, value_d, value_e;
init_a();
init_b();
init_c();
init_d();
init_e();
var total = value_a && value_b && value_c + value_d + value_e;
export { total };
"#;
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "consumer.js".to_string(),
                source: "import { total } from \"./assets/chunk-hash.js\"; console.log(total);"
                    .to_string(),
            },
            UnpackInput {
                filename: "assets/chunk-hash.js".to_string(),
                source: target.to_string(),
            },
            UnpackInput {
                filename: "shared/dynamic.js".to_string(),
                source: "export const dynamicValue = 1;".to_string(),
            },
            UnpackInput {
                filename: "shared/required.js".to_string(),
                source: "export default 2;".to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("esbuild child references should follow the facade move");

    assert!(
        output
            .detected_formats
            .contains(&wakaru_core::BundleFormat::Esbuild),
        "synthetic chunk must exercise structural esbuild handling"
    );
    let moved_references = output
        .modules
        .iter()
        .filter(|(filename, _)| filename.starts_with("assets/chunk-hash/"))
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        moved_references.contains("../../shared/dynamic.js")
            && moved_references.contains("../../shared/required.js"),
        "carried references must remain relative to the physical input after child namespacing:\n{moved_references}"
    );
    assert_valid_module_graph(&output.modules);
}

#[test]
fn reserved_public_path_wins_generated_chunk_collision() {
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "first.js".to_string(),
                source: format!("{}\nexport {{ publicA, publicB }};", scope_bundle(1)),
            },
            UnpackInput {
                filename: "first/chunk_helperA1.js".to_string(),
                source: format!("{}\nexport {{ publicA, publicB }};", scope_bundle(2)),
            },
        ],
        DecompileOptions {
            heuristic_split: true,
            ..Default::default()
        },
    )
    .expect("reserved facade should displace the colliding generated chunk");

    let names = output
        .modules
        .iter()
        .map(|(filename, _)| filename.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"first/chunk_helperA1.js"), "{names:?}");
    assert!(names.contains(&"first/chunk_helperA1_2.js"), "{names:?}");
    let facade = output
        .modules
        .iter()
        .find(|(filename, _)| filename == "first.js")
        .map(|(_, code)| code)
        .expect("first facade should keep its reserved path");
    assert!(
        facade.contains("./first/chunk_helperA1_2.js"),
        "facade imports must follow the deduplicated generated child:\n{facade}"
    );
    assert_valid_module_graph(&output.modules);
}

#[test]
fn duplicate_normalized_public_paths_fail_without_suffixing_facade() {
    let error = unpack_files(
        vec![
            UnpackInput {
                filename: "same.js".to_string(),
                source: scope_bundle(1),
            },
            UnpackInput {
                filename: "./same.js".to_string(),
                source: scope_bundle(2),
            },
        ],
        DecompileOptions {
            heuristic_split: true,
            ..Default::default()
        },
    )
    .expect_err("ambiguous public paths must not receive a numeric suffix");

    assert!(
        error.to_string().contains("ambiguous public module path"),
        "unexpected error: {error}"
    );
}

#[test]
fn scope_hoist_multi_file_rewrites_imports_to_deduplicated_filenames() {
    let inputs = || {
        vec![
            UnpackInput {
                filename: "first.js".to_string(),
                source: format!("{}\nexport {{ publicA, publicB }};", scope_bundle(1)),
            },
            UnpackInput {
                filename: "second.js".to_string(),
                source: format!("{}\nexport {{ publicA, publicB }};", scope_bundle(2)),
            },
        ]
    };
    let options = DecompileOptions {
        heuristic_split: true,
        ..Default::default()
    };
    let outputs = [
        (false, unpack_files(inputs(), options.clone())),
        (true, unpack_files_raw(inputs(), &options)),
    ];

    for (raw, output) in outputs {
        let output = output.expect("both scope-hoisted inputs should unpack together");
        let filenames = output
            .modules
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        let expected_filename = if raw { "entry_2.js" } else { "second.js" };
        let expected_import = if raw {
            "./chunk_helperA1_2.js"
        } else {
            "./second/chunk_helperA1.js"
        };
        let second_entry = output
            .modules
            .iter()
            .find(|(name, _)| name == expected_filename)
            .map(|(_, code)| code)
            .unwrap_or_else(|| {
                panic!(
                    "the second input should receive deduplicated module filenames: {filenames:?}"
                )
            });
        assert!(
            second_entry.contains(expected_import),
            "second input imports must follow its final sibling module:\n{second_entry}"
        );
        if raw {
            assert!(
                !second_entry.contains("./chunk_helperA1.js"),
                "raw second input must not link to the first input's colliding module:\n{second_entry}"
            );
        }
    }
}

#[test]
fn webpack5_multi_file_does_not_rewrite_duplicate_bare_require_ids() {
    let entry = r#"
(() => {
  var __webpack_modules__ = ({
    20: function(module, exports, require) {
      "use strict";
      var other = require(529);
      module.exports = other;
    }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  __webpack_require__(20);
})();
"#;
    let chunk = r#"
exports.modules = {
  529: function(module, exports) {
    exports.answer = 42;
  }
};
"#;

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "entry.js".to_string(),
                source: entry.to_string(),
            },
            UnpackInput {
                filename: "a.bundle.js".to_string(),
                source: chunk.to_string(),
            },
            UnpackInput {
                filename: "b.bundle.js".to_string(),
                source: chunk.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("entry and duplicate chunks should unpack together");

    let module_20 = output
        .modules
        .iter()
        .find(|(name, _)| name == "module-20.js")
        .map(|(_, code)| code)
        .expect("module-20.js should exist");
    assert!(
        !module_20.contains("./module-529.js") && !module_20.contains("./module-529_2.js"),
        "ambiguous duplicate module id should not be globally rewritten:\n{module_20}"
    );
    assert!(
        module_20.contains("require(529)"),
        "ambiguous duplicate module id should keep the numeric require:\n{module_20}"
    );
}

fn unpack_named(inputs: &[(&str, &str)]) -> Vec<(String, String)> {
    unpack_files(
        inputs
            .iter()
            .map(|(filename, source)| UnpackInput {
                filename: filename.to_string(),
                source: source.to_string(),
            })
            .collect(),
        DecompileOptions::default(),
    )
    .expect("inputs should unpack together")
    .modules
}

fn module_named<'a>(modules: &'a [(String, String)], name: &str) -> &'a str {
    modules
        .iter()
        .find(|(filename, _)| filename == name)
        .map(|(_, code)| code.as_str())
        .unwrap_or_else(|| {
            panic!(
                "{name} should exist, got {:?}",
                modules.iter().map(|(name, _)| name).collect::<Vec<_>>()
            )
        })
}

const APP_CONSUMER_CHUNK: &str = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    100: function(module, exports, require) { module.exports = require(200); }
}]);
"#;

#[test]
fn numeric_require_does_not_link_into_another_builds_chunk() {
    let widget = r#"
(self.webpackChunk_widget = self.webpackChunk_widget || []).push([[9], {
    200: function(module) { module.exports = "widget"; }
}]);
"#;
    for inputs in [
        [("app.js", APP_CONSUMER_CHUNK), ("widget.js", widget)],
        [("widget.js", widget), ("app.js", APP_CONSUMER_CHUNK)],
    ] {
        let modules = unpack_named(&inputs);
        let consumer = module_named(&modules, "module-100.js");
        assert!(consumer.contains("require(200)"), "{consumer}");
        assert!(!consumer.contains("module-200"), "{consumer}");
    }
}

#[test]
fn numeric_require_from_a_chunk_does_not_link_into_a_standalone_bundle() {
    // A self-contained bundle installs no chunk-loading global: its module
    // table is private to its own runtime.
    let widget = r#"
(() => {
  var __webpack_modules__ = ({
    200: function(module) { module.exports = "widget"; },
    300: function(module, exports, require) { module.exports = require(200); }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  __webpack_require__(300);
})();
"#;
    let modules = unpack_named(&[("app.js", APP_CONSUMER_CHUNK), ("widget.js", widget)]);
    let consumer = module_named(&modules, "module-100.js");
    assert!(consumer.contains("require(200)"), "{consumer}");
    assert!(!consumer.contains("module-200"), "{consumer}");
}

#[test]
fn numeric_require_links_to_its_own_build_when_another_build_reuses_the_id() {
    let app_provider = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[2], {
    200: function(module) { module.exports = "app"; }
}]);
"#;
    let widget = r#"
(self.webpackChunk_widget = self.webpackChunk_widget || []).push([[9], {
    200: function(module) { module.exports = "widget"; }
}]);
"#;
    for inputs in [
        [
            ("app.js", APP_CONSUMER_CHUNK),
            ("widget.js", widget),
            ("app-provider.js", app_provider),
        ],
        [
            ("app-provider.js", app_provider),
            ("widget.js", widget),
            ("app.js", APP_CONSUMER_CHUNK),
        ],
    ] {
        let modules = unpack_named(&inputs);
        let (app_name, _) = modules
            .iter()
            .find(|(name, code)| name.starts_with("module-200") && code.contains("\"app\""))
            .expect("the app's module 200 should be emitted");
        let consumer = module_named(&modules, "module-100.js");
        assert!(consumer.contains(&format!("./{app_name}")), "{consumer}");
        assert!(!consumer.contains("require(200)"), "{consumer}");
    }
}

#[test]
fn numeric_require_links_a_runtime_bundle_to_chunks_of_the_global_it_binds() {
    let entry = r#"
(() => {
  var __webpack_modules__ = ({
    20: function(module, exports, require) { module.exports = require(999); }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  var chunkLoadingGlobal = self["webpackChunk_app"] = self["webpackChunk_app"] || [];
  __webpack_require__(20);
})();
"#;
    let chunk = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[5], {
    999: function(module) { module.exports = "shared"; }
}]);
"#;
    let modules = unpack_named(&[("entry.js", entry), ("chunk.js", chunk)]);
    let consumer = module_named(&modules, "module-20.js");
    assert!(consumer.contains("./module-999.js"), "{consumer}");
    assert!(!consumer.contains("require(999)"), "{consumer}");
}

const HASHED_CONSUMER_CHUNK: &str = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    "+BL1": function(module, exports, load) {
        "use strict";
        var dep = load("NOtv");
        exports.run = function() { return dep.a(); };
    }
}]);
"#;

const HASHED_PROVIDER_CHUNK: &str = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[2], {
    "NOtv": function(module, exports) {
        "use strict";
        exports.a = function() { return 1; };
    }
}]);
"#;

#[test]
fn string_id_require_links_across_inputs_of_one_build() {
    for inputs in [
        [
            ("app.js", HASHED_CONSUMER_CHUNK),
            ("provider.js", HASHED_PROVIDER_CHUNK),
        ],
        [
            ("provider.js", HASHED_PROVIDER_CHUNK),
            ("app.js", HASHED_CONSUMER_CHUNK),
        ],
    ] {
        let modules = unpack_named(&inputs);
        let consumer = module_named(&modules, "module-+BL1.js");
        assert!(
            consumer.contains(r#"import { a } from "./module-NOtv.js""#),
            "{consumer}"
        );
        assert_valid_module_graph(&modules);
    }
}

#[test]
fn named_id_require_links_across_inputs_relative_to_the_consumer() {
    let consumer = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    "./src/app.js": function(module, exports, load) {
        "use strict";
        var dep = load("./src/util.js");
        exports.run = function() { return dep.a(); };
    }
}]);
"#;
    let provider = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[2], {
    "./src/util.js": function(module, exports) {
        "use strict";
        exports.a = function() { return 1; };
    }
}]);
"#;
    let modules = unpack_named(&[("app.js", consumer), ("provider.js", provider)]);
    let consumer = module_named(&modules, "src/app.js");
    assert!(
        consumer.contains(r#"import { a } from "./util.js""#),
        "{consumer}"
    );
    assert_valid_module_graph(&modules);
}

#[test]
fn digit_string_id_require_links_by_property_key() {
    // A hashed id can be all digits. The runtime looks the module up by
    // property key: `"2638"` is key `2638`, while `"0366"` is not key `366`.
    let consumer = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    "+BL1": function(module, exports, load) {
        module.exports = [load("2638"), load("0366")];
    }
}]);
"#;
    let provider = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[2], {
    2638: function(module) { module.exports = 1; },
    366: function(module) { module.exports = 2; }
}]);
"#;
    let modules = unpack_named(&[("app.js", consumer), ("provider.js", provider)]);
    let consumer = module_named(&modules, "module-+BL1.js");
    assert!(consumer.contains("./module-2638.js"), "{consumer}");
    assert!(!consumer.contains("./module-366.js"), "{consumer}");
}

#[test]
fn string_id_require_does_not_link_into_another_builds_chunk() {
    let widget = HASHED_PROVIDER_CHUNK.replace("webpackChunk_app", "webpackChunk_widget");
    let modules = unpack_named(&[("app.js", HASHED_CONSUMER_CHUNK), ("widget.js", &widget)]);
    let consumer = module_named(&modules, "module-+BL1.js");
    assert!(!consumer.contains("./module-NOtv"), "{consumer}");
}

#[test]
fn string_id_require_stays_unlinked_when_two_inputs_of_the_build_carry_it() {
    let modules = unpack_named(&[
        ("app.js", HASHED_CONSUMER_CHUNK),
        ("provider.js", HASHED_PROVIDER_CHUNK),
        ("copy.js", HASHED_PROVIDER_CHUNK),
    ]);
    let consumer = module_named(&modules, "module-+BL1.js");
    assert!(!consumer.contains("./module-NOtv"), "{consumer}");
}

#[test]
fn string_id_rewrite_leaves_a_free_require_of_the_same_request() {
    // `require` here is the host's, not the loader: after the loader is
    // renamed to `require` the two calls look the same, so neither links.
    let consumer = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    "+BL1": function(module, exports, load) {
        module.exports = [load("NOtv"), require("NOtv"), require("UUUU")];
    }
}]);
"#;
    let provider = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[2], {
    "NOtv": function(module) { module.exports = 1; },
    "UUUU": function(module) { module.exports = 2; }
}]);
"#;
    let modules = unpack_named(&[("app.js", consumer), ("provider.js", provider)]);
    let consumer = module_named(&modules, "module-+BL1.js");
    assert!(!consumer.contains("./module-NOtv"), "{consumer}");
    assert!(!consumer.contains("./module-UUUU"), "{consumer}");
}

#[test]
fn string_id_rewrite_leaves_a_local_reference_that_spells_another_inputs_id() {
    // The consumer's own table resolves `./src/util.js`, rewritten to
    // `./util.js` from `src/main.js`; the other input's module whose raw id
    // is `./util.js` must not capture that local reference.
    let consumer = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    "./src/main.js": function(module, exports, load) {
        "use strict";
        var dep = load("./src/util.js");
        exports.run = function() { return dep.local; };
    },
    "./src/util.js": function(module, exports) {
        "use strict";
        exports.local = 1;
    }
}]);
"#;
    let other = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[2], {
    "./util.js": function(module, exports) {
        "use strict";
        exports.other = 2;
    }
}]);
"#;
    let modules = unpack_named(&[("app.js", consumer), ("other.js", other)]);
    let consumer = module_named(&modules, "src/main.js");
    assert!(
        consumer.contains(r#"import { local } from "./util.js""#),
        "{consumer}"
    );
    assert_valid_module_graph(&modules);
}

#[test]
fn string_id_require_links_across_inputs_in_raw_mode() {
    let output = unpack_files_raw(
        vec![
            UnpackInput {
                filename: "app.js".to_string(),
                source: HASHED_CONSUMER_CHUNK.to_string(),
            },
            UnpackInput {
                filename: "provider.js".to_string(),
                source: HASHED_PROVIDER_CHUNK.to_string(),
            },
        ],
        &DecompileOptions::default(),
    )
    .expect("raw inputs should unpack together");
    let consumer = module_named(&output.modules, "module-+BL1.js");
    assert!(
        consumer.contains(r#"require("./module-NOtv.js")"#),
        "{consumer}"
    );
}

fn unpack_one(
    source: &str,
    emit_source_map: bool,
) -> wakaru_core::driver::test_support::UnpackOutput {
    unpack(
        source,
        DecompileOptions {
            filename: "chunk.js".to_string(),
            emit_source_map,
            ..Default::default()
        },
    )
    .expect("the chunk should unpack")
}

fn residual_messages(output: &wakaru_core::driver::test_support::UnpackOutput) -> Vec<&str> {
    output
        .warnings
        .iter()
        .filter(|warning| warning.kind == wakaru_core::UnpackWarningKind::RuntimeResidual)
        .map(|warning| warning.message.as_str())
        .collect()
}

#[test]
fn unresolved_string_id_stays_a_require_call_in_esm_output() {
    // As for a numeric id: the call fails in CommonJS too, so the module
    // still becomes ESM and keeps the call, which is reported.
    for emit_source_map in [false, true] {
        let output = unpack_one(HASHED_CONSUMER_CHUNK, emit_source_map);
        let consumer = module_named(&output.modules, "module-+BL1.js");
        assert!(consumer.contains(r#"require("NOtv")"#), "{consumer}");
        assert!(consumer.contains("export const run"), "{consumer}");
        assert!(!consumer.contains(r#"from "NOtv""#), "{consumer}");
        assert_eq!(
            residual_messages(&output),
            ["webpack `require` keeps module ids the split output does not link: `\"NOtv\"` in no input; these calls throw when they run"]
        );
    }
}

#[test]
fn unresolved_named_id_keeps_its_spelling() {
    let consumer = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    "./src/app.js": function(module, exports, load) {
        "use strict";
        var dep = load("./src/util.js");
        exports.run = function() { return dep.a(); };
    }
}]);
"#;
    let output = unpack_one(consumer, false);
    let consumer = module_named(&output.modules, "src/app.js");
    assert!(
        consumer.contains(r#"require("./src/util.js")"#),
        "{consumer}"
    );
    assert!(!consumer.contains("import "), "{consumer}");
    assert_eq!(residual_messages(&output).len(), 1, "{:?}", output.warnings);
}

#[test]
fn unresolved_numeric_id_is_reported() {
    let output = unpack_one(APP_CONSUMER_CHUNK, false);
    let consumer = module_named(&output.modules, "module-100.js");
    assert!(consumer.contains("require(200)"), "{consumer}");
    assert_eq!(
        residual_messages(&output),
        ["webpack `require` keeps module ids the split output does not link: `200` in no input; these calls throw when they run"]
    );
}

#[test]
fn string_id_with_two_candidates_is_reported_with_the_count() {
    let output = unpack_files(
        [
            ("app.js", HASHED_CONSUMER_CHUNK),
            ("provider.js", HASHED_PROVIDER_CHUNK),
            ("copy.js", HASHED_PROVIDER_CHUNK),
        ]
        .into_iter()
        .map(|(filename, source)| UnpackInput {
            filename: filename.to_string(),
            source: source.to_string(),
        })
        .collect(),
        DecompileOptions::default(),
    )
    .expect("inputs should unpack together");
    let consumer = module_named(&output.modules, "module-+BL1.js");
    assert!(consumer.contains(r#"require("NOtv")"#), "{consumer}");
    assert_eq!(
        residual_messages(&output),
        ["webpack `require` keeps module ids the split output does not link: `\"NOtv\"` in 2 modules of the build; these calls throw when they run"]
    );
}

#[test]
fn a_free_require_of_a_package_still_becomes_an_import_beside_a_kept_id() {
    let consumer = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    "+BL1": function(module, exports, load) {
        "use strict";
        var dep = load("NOtv"), lib = require("lodash");
        exports.run = function() { return dep.a() + lib.b(); };
    }
}]);
"#;
    let output = unpack_one(consumer, false);
    let consumer = module_named(&output.modules, "module-+BL1.js");
    assert!(consumer.contains(r#"from "lodash""#), "{consumer}");
    assert!(consumer.contains(r#"require("NOtv")"#), "{consumer}");
    assert!(!consumer.contains(r#"require("lodash")"#), "{consumer}");
}

#[test]
fn a_kept_id_behind_a_chunk_load_is_reported_once() {
    // The loader behind `require.e` is covered by the kept chunk load; the
    // one behind `Promise.resolve()` has no other report.
    let consumer = r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {
    "+BL1": function(module, exports, load) {
        "use strict";
        exports.now = function() { return Promise.resolve().then(() => load("NOtv")); };
        exports.later = function() { return load.e(5).then(() => load("UUUU")); };
    }
}]);
"#;
    let output = unpack_one(consumer, false);
    let consumer = module_named(&output.modules, "module-+BL1.js");
    assert!(consumer.contains("export const now"), "{consumer}");
    assert!(consumer.contains(r#"require("UUUU")"#), "{consumer}");
    assert_eq!(
        residual_messages(&output),
        [
            "webpack `require` keeps module ids the split output does not link: `\"NOtv\"` in no input; these calls throw when they run",
            "webpack runtime member `require.e` is kept, which the split output does not define; the lazy load throws when it runs",
        ]
    );
}

#[test]
fn parent_relative_inputs_keep_public_paths_without_failing() {
    // `wakaru --unpack ../pkg/*.js` is an ordinary invocation; the traversal
    // prefix cannot be mirrored under the output root, but that must not
    // abort the run — the in-bounds remainder keeps the directory structure.
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "../pkg/first.js".to_string(),
                source: scope_bundle(1),
            },
            UnpackInput {
                filename: "../pkg/second.js".to_string(),
                source: scope_bundle(2),
            },
        ],
        DecompileOptions {
            heuristic_split: true,
            ..Default::default()
        },
    )
    .expect("parent-relative CLI paths must not abort the unpack");

    let names = output
        .modules
        .iter()
        .map(|(filename, _)| filename.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"pkg/first.js"), "{names:?}");
    assert!(names.contains(&"pkg/second.js"), "{names:?}");
    assert_valid_module_graph(&output.modules);
}

#[test]
fn mixed_absolute_and_relative_inputs_keep_absolute_structure() {
    // One unrelated relative input must not collapse the absolute candidates
    // to bare basenames (which would then spuriously collide).
    let absolute_root = std::env::temp_dir().join("wakaru-mixed-input-root");
    let first = absolute_root.join("m1").join("widget.js");
    let second = absolute_root.join("m2").join("widget.js");
    assert!(first.is_absolute() && second.is_absolute());
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: first.to_string_lossy().into_owned(),
                source: scope_bundle(1),
            },
            UnpackInput {
                filename: second.to_string_lossy().into_owned(),
                source: scope_bundle(2),
            },
            UnpackInput {
                filename: "consumer.js".to_string(),
                source: "export const c = 1;\n".to_string(),
            },
        ],
        DecompileOptions {
            heuristic_split: true,
            ..Default::default()
        },
    )
    .expect("a relative sibling input must not collapse absolute candidate paths");

    let names = output
        .modules
        .iter()
        .map(|(filename, _)| filename.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"m1/widget.js"), "{names:?}");
    assert!(names.contains(&"m2/widget.js"), "{names:?}");
    assert!(names.contains(&"consumer.js"), "{names:?}");
    assert_valid_module_graph(&output.modules);
}

#[test]
fn plain_inputs_keep_directory_structure_and_sibling_imports() {
    // Flattening `sub/left.js` to its basename used to collide with the real
    // `left.js`; dedup then displaced one of them and consumer.js kept
    // importing "./left.js" — argument-order-dependent wrong-module linkage.
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "sub/left.js".to_string(),
                source: "export const otherLeft = 1;\n".to_string(),
            },
            UnpackInput {
                filename: "left.js".to_string(),
                source: "export const leftValue = 2;\n".to_string(),
            },
            UnpackInput {
                filename: "consumer.js".to_string(),
                source:
                    "import { leftValue } from \"./left.js\";\nexport const total = leftValue;\n"
                        .to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("same-basename plain inputs in different directories must coexist");

    let names = output
        .modules
        .iter()
        .map(|(filename, _)| filename.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"sub/left.js"), "{names:?}");
    assert!(names.contains(&"left.js"), "{names:?}");
    assert!(names.contains(&"consumer.js"), "{names:?}");

    let root_left = output
        .modules
        .iter()
        .find(|(filename, _)| filename == "left.js")
        .map(|(_, code)| code)
        .expect("left.js should exist");
    assert!(
        root_left.contains("leftValue"),
        "left.js must keep its own content, not the displaced sub/left.js:\n{root_left}"
    );
    let consumer = output
        .modules
        .iter()
        .find(|(filename, _)| filename == "consumer.js")
        .map(|(_, code)| code)
        .expect("consumer.js should exist");
    assert!(
        consumer.contains("./left.js"),
        "consumer must still resolve its sibling:\n{consumer}"
    );
    assert_valid_module_graph(&output.modules);
}

#[test]
fn cross_directory_plain_imports_keep_their_relative_layout() {
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "assets/x.js".to_string(),
                source: "import { y } from \"../lib/y.js\";\nexport const x = y + 1;\n".to_string(),
            },
            UnpackInput {
                filename: "lib/y.js".to_string(),
                source: "export const y = 1;\n".to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("cross-directory plain inputs should retain a resolvable layout");

    let names = output
        .modules
        .iter()
        .map(|(filename, _)| filename.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"assets/x.js"), "{names:?}");
    assert!(names.contains(&"lib/y.js"), "{names:?}");
    let consumer = output
        .modules
        .iter()
        .find(|(filename, _)| filename == "assets/x.js")
        .map(|(_, code)| code)
        .expect("assets/x.js should exist");
    assert!(consumer.contains("../lib/y.js"), "{consumer}");
    assert_valid_module_graph(&output.modules);
}

#[test]
fn generated_chunk_yields_to_plain_input_public_path() {
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "first.js".to_string(),
                source: format!("{}\nexport {{ publicA, publicB }};", scope_bundle(1)),
            },
            UnpackInput {
                filename: "first/chunk_helperA1.js".to_string(),
                source: "export const authored = true;\n".to_string(),
            },
        ],
        DecompileOptions {
            heuristic_split: true,
            ..Default::default()
        },
    )
    .expect("the generated chunk should yield to the plain input path");

    let names = output
        .modules
        .iter()
        .map(|(filename, _)| filename.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"first/chunk_helperA1.js"), "{names:?}");
    assert!(names.contains(&"first/chunk_helperA1_2.js"), "{names:?}");
    let plain = output
        .modules
        .iter()
        .find(|(filename, _)| filename == "first/chunk_helperA1.js")
        .map(|(_, code)| code)
        .expect("the authored plain input must keep its public path");
    assert!(plain.contains("authored"), "{plain}");
    let facade = output
        .modules
        .iter()
        .find(|(filename, _)| filename == "first.js")
        .map(|(_, code)| code)
        .expect("first.js facade should exist");
    assert!(
        facade.contains("./first/chunk_helperA1_2.js"),
        "the facade must follow its renamed generated child:\n{facade}"
    );
    assert_valid_module_graph(&output.modules);
}

#[test]
fn duplicate_normalized_plain_paths_fail_without_suffixing() {
    let error = unpack_files(
        vec![
            UnpackInput {
                filename: "same.js".to_string(),
                source: "export const first = 1;\n".to_string(),
            },
            UnpackInput {
                filename: "./same.js".to_string(),
                source: "export const second = 2;\n".to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect_err("duplicate normalized plain paths must not receive a numeric suffix");

    assert!(
        error.to_string().contains("ambiguous public module path"),
        "unexpected error: {error}"
    );
}

#[test]
fn plain_and_facade_claiming_the_same_public_path_fail_closed() {
    let error = unpack_files(
        vec![
            UnpackInput {
                filename: "same.js".to_string(),
                source: format!("{}\nexport {{ publicA, publicB }};", scope_bundle(1)),
            },
            UnpackInput {
                filename: "./same.js".to_string(),
                source: "export const authored = true;\n".to_string(),
            },
        ],
        DecompileOptions {
            heuristic_split: true,
            ..Default::default()
        },
    )
    .expect_err("facade and plain identity claims must not receive numeric suffixes");

    assert!(
        error.to_string().contains("ambiguous public module path"),
        "unexpected error: {error}"
    );
}

#[test]
fn windows_separator_aliases_share_the_plain_path_collision_policy() {
    let error = unpack_files(
        vec![
            UnpackInput {
                filename: "assets\\same.js".to_string(),
                source: "export const first = 1;\n".to_string(),
            },
            UnpackInput {
                filename: "assets/same.js".to_string(),
                source: "export const second = 2;\n".to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect_err("separator aliases must collide after public-path normalization");

    assert!(
        error.to_string().contains("ambiguous public module path"),
        "unexpected error: {error}"
    );
}

#[test]
fn single_plain_prepared_input_keeps_legacy_basename() {
    let prepared = prepare_unpack_input(
        "nested/plain.js".to_string(),
        "export const value = 1;\n".to_string(),
        false,
        true,
    )
    .expect("plain input should prepare");
    let output = unpack_prepared_inputs(vec![prepared], DecompileOptions::default(), false, false)
        .expect("single plain input should unpack");

    assert_eq!(output.modules.len(), 1);
    assert_eq!(output.modules[0].filename, "plain.js");
    let modules = output
        .modules
        .iter()
        .map(|module| (module.filename.clone(), module.code.clone()))
        .collect::<Vec<_>>();
    assert_valid_module_graph(&modules);
}

#[test]
fn raw_plain_inputs_keep_the_legacy_provisional_layout() {
    let output = unpack_files_raw(
        vec![
            UnpackInput {
                filename: "assets/x.js".to_string(),
                source: "export const x = 1;\n".to_string(),
            },
            UnpackInput {
                filename: "lib/y.js".to_string(),
                source: "export const y = 2;\n".to_string(),
            },
        ],
        &DecompileOptions::default(),
    )
    .expect("raw plain inputs should retain the legacy provisional layout");

    let names = output
        .modules
        .iter()
        .map(|(filename, _)| filename.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"x.js"), "{names:?}");
    assert!(names.contains(&"y.js"), "{names:?}");
    assert!(!names.contains(&"assets/x.js"), "{names:?}");
    assert!(!names.contains(&"lib/y.js"), "{names:?}");
}

#[test]
fn script_loaded_bundle_input_path_is_not_reserved() {
    let bundle = r#"
(() => {
  var __webpack_modules__ = ({
    1: function(module) {
      module.exports = 42;
    }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  __webpack_require__(1);
})();
"#;
    let output = unpack_files(
        vec![
            UnpackInput {
                // A script-loaded bundle has no ESM identity at its physical
                // filename; it must not reserve this generated module name.
                filename: "module-1.js".to_string(),
                source: bundle.to_string(),
            },
            UnpackInput {
                filename: "plain.js".to_string(),
                source: "export const plain = true;\n".to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("script-loaded bundle should not reserve its physical input path");

    assert!(
        output
            .detected_formats
            .contains(&wakaru_core::BundleFormat::Webpack5),
        "expected webpack5 detection: {:?}",
        output.detected_formats
    );
    let names = output
        .modules
        .iter()
        .map(|(filename, _)| filename.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"module-1.js"), "{names:?}");
    assert!(!names.contains(&"module-1_2.js"), "{names:?}");
    assert_valid_module_graph(&output.modules);
}

#[test]
fn parent_relative_plain_sibling_stays_next_to_candidate() {
    // A plain sibling passed via the same `..` prefix as a facade candidate
    // must keep the shared directory so its relative import still resolves.
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "../pkg/lib.js".to_string(),
                source: scope_bundle(1),
            },
            UnpackInput {
                filename: "../pkg/consumer.js".to_string(),
                source: "import \"./lib.js\";\nexport const ok = true;\n".to_string(),
            },
        ],
        DecompileOptions {
            heuristic_split: true,
            ..Default::default()
        },
    )
    .expect("parent-relative plain siblings must unpack alongside candidates");

    let names = output
        .modules
        .iter()
        .map(|(filename, _)| filename.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"pkg/lib.js"), "{names:?}");
    assert!(names.contains(&"pkg/consumer.js"), "{names:?}");
    assert_valid_module_graph(&output.modules);
}

#[test]
fn collapsed_parent_relative_path_collision_fails_closed() {
    // `../left.js` collapses to "left.js" after the traversal strip. There is
    // no sound suffix rewrite for author-written cross-input references, so
    // the two physical identity claims must fail instead of picking a winner.
    let error = unpack_files(
        vec![
            UnpackInput {
                filename: "../left.js".to_string(),
                source: "export const outer = 1;\n".to_string(),
            },
            UnpackInput {
                filename: "left.js".to_string(),
                source: "export const leftValue = 2;\n".to_string(),
            },
            UnpackInput {
                filename: "consumer.js".to_string(),
                source:
                    "import { leftValue } from \"./left.js\";\nexport const total = leftValue;\n"
                        .to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect_err("collapsed and faithful claims must not be silently suffixed");

    assert!(
        error.to_string().contains("ambiguous public module path"),
        "unexpected error: {error}"
    );
}

// tslib 2.8.1 `tslib.es6.mjs` interop helpers, as a bundler includes tslib
// as its own module.
const TSLIB_INTEROP_HELPERS: &str = r#"
export var __createBinding = Object.create ? (function(o, m, k, k2) {
  if (k2 === undefined) k2 = k;
  var desc = Object.getOwnPropertyDescriptor(m, k);
  if (!desc || ("get" in desc ? !m.__esModule : desc.writable || desc.configurable)) {
      desc = { enumerable: true, get: function() { return m[k]; } };
  }
  Object.defineProperty(o, k2, desc);
}) : (function(o, m, k, k2) {
  if (k2 === undefined) k2 = k;
  o[k2] = m[k];
});
var __setModuleDefault = Object.create ? (function(o, v) {
  Object.defineProperty(o, "default", { enumerable: true, value: v });
}) : function(o, v) {
  o["default"] = v;
};
var ownKeys = function(o) {
  ownKeys = Object.getOwnPropertyNames || function (o) {
    var ar = [];
    for (var k in o) if (Object.prototype.hasOwnProperty.call(o, k)) ar[ar.length] = k;
    return ar;
  };
  return ownKeys(o);
};
export function __importStar(mod) {
  if (mod && mod.__esModule) return mod;
  var result = {};
  if (mod != null) for (var k = ownKeys(mod), i = 0; i < k.length; i++) if (k[i] !== "default") __createBinding(result, mod, k[i]);
  __setModuleDefault(result, mod);
  return result;
}
export function __importDefault(mod) {
  return (mod && mod.__esModule) ? mod : { default: mod };
}
"#;

fn unpack_tslib_interop_consumer(consumer: &str, providers: &[(&str, &str)]) -> String {
    let mut inputs = vec![
        UnpackInput {
            filename: "tslib.js".to_string(),
            source: TSLIB_INTEROP_HELPERS.to_string(),
        },
        UnpackInput {
            filename: "consumer.js".to_string(),
            source: consumer.to_string(),
        },
    ];
    inputs.extend(providers.iter().map(|(filename, source)| UnpackInput {
        filename: filename.to_string(),
        source: source.to_string(),
    }));
    let output = unpack_files(inputs, DecompileOptions::default())
        .expect("plain multi-file inputs should decompile through unpack barrier");
    assert_valid_module_graph(&output.modules);
    output
        .modules
        .iter()
        .find(|(name, _)| name == "consumer.js")
        .map(|(_, code)| code.clone())
        .expect("consumer module should exist")
}

// The providers of the consumer below, as tsc 5.9 (module CommonJS,
// esModuleInterop) emits an ESM source with a default export, and an
// authored CommonJS function export.
const TSC_DEFAULT_CLASS_PROVIDER: &str = r#""use strict";
Object.defineProperty(exports, "__esModule", { value: true });
class Widget {
    constructor(name) { this.name = name; }
    label() { return "widget:" + this.name; }
}
exports.default = Widget;
"#;
const MODULE_EXPORTS_FUNCTION_PROVIDER: &str = r#"function format(value) { return "<" + String(value) + ">"; }
format.version = "format-1";
module.exports = format;
"#;
const TSC_NAMED_AND_DEFAULT_PROVIDER: &str = r#""use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.twice = twice;
function twice(n) { return n * 2; }
exports.default = "util-default";
"#;

#[test]
fn bundled_tslib_interop_helpers_become_imports() {
    // shape: producer tsc@5.9.3 module=CommonJS esModuleInterop importHelpers,
    // with tslib@2.8.1 bundled as its own module by webpack@5.111.1.
    let consumer = unpack_tslib_interop_consumer(
        r#""use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.run = run;
const tslib_1 = require("./tslib.js");
const widget_js_1 = tslib_1.__importDefault(require("./widget.js"));
const format_js_1 = tslib_1.__importDefault(require("./format.js"));
const util = tslib_1.__importStar(require("./util.js"));
function run() {
    return [new widget_js_1.default("w").label(), (0, format_js_1.default)("v"), format_js_1.default.version, util.twice(3), util.default];
}
"#,
        &[
            ("widget.js", TSC_DEFAULT_CLASS_PROVIDER),
            ("format.js", MODULE_EXPORTS_FUNCTION_PROVIDER),
            ("util.js", TSC_NAMED_AND_DEFAULT_PROVIDER),
        ],
    );

    for absent in ["require(", "__importDefault", "__importStar", ".default"] {
        assert!(
            !consumer.contains(absent),
            "consumer must not keep `{absent}`:\n{consumer}"
        );
    }
    for present in [
        r#"import widget_js_1 from "./widget.js";"#,
        r#"import format_js_1 from "./format.js";"#,
        "new widget_js_1(\"w\")",
        "format_js_1(\"v\")",
        "format_js_1.version",
    ] {
        assert!(
            consumer.contains(present),
            "consumer must contain `{present}`:\n{consumer}"
        );
    }
}

#[test]
fn bundled_tslib_import_star_of_module_exports_value_keeps_member_reads() {
    // `__importStar` of an unmarked `module.exports = value` copies the
    // value's own properties and adds `default: value`: a member read is the
    // value's property, and `.default` is the value itself.
    let consumer = unpack_tslib_interop_consumer(
        r#""use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.run = run;
const tslib_1 = require("./tslib.js");
const format = tslib_1.__importStar(require("./format.js"));
function run() {
    return [format.version, format.default("v")];
}
"#,
        &[("format.js", MODULE_EXPORTS_FUNCTION_PROVIDER)],
    );

    assert!(
        consumer.contains(r#"import format from "./format.js";"#),
        "consumer must default-import the whole value:\n{consumer}"
    );
    for present in ["format.version", "format(\"v\")"] {
        assert!(
            consumer.contains(present),
            "consumer must contain `{present}`:\n{consumer}"
        );
    }
    assert!(
        !consumer.contains("require(") && !consumer.contains("__importStar"),
        "consumer must not keep the helper call:\n{consumer}"
    );
}

#[test]
fn bundled_tslib_import_default_with_whole_value_use_stays() {
    // The helper result itself escapes: `{ default: value }` for an unmarked
    // provider, which no import binding holds.
    let consumer = unpack_tslib_interop_consumer(
        r#""use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.run = run;
const tslib_1 = require("./tslib.js");
const format_js_1 = tslib_1.__importDefault(require("./format.js"));
function run() {
    return [format_js_1, format_js_1.default("v")];
}
"#,
        &[("format.js", MODULE_EXPORTS_FUNCTION_PROVIDER)],
    );

    // The call stays; its provider is the default import of the
    // `module.exports = format` provider, the value the require returned.
    assert!(
        consumer.contains(r#"import format from "./format.js";"#),
        "{consumer}"
    );
    assert!(
        consumer.contains("__importDefault(format)"),
        "a whole-value use keeps the helper call:\n{consumer}"
    );
    assert!(!consumer.contains("require("), "{consumer}");
}

#[test]
fn lowered_import_through_an_esm_helper_input_becomes_import_call() {
    // shape: producer tsc@5.9.3 module=CommonJS esModuleInterop
    // importHelpers, next to tslib's ES module build as another input.
    // Barrier 0 reads no helper module the input wrote as ESM, so `UnEsm`
    // leaves the lowered `import()` to the Phase 2 restore, which proves
    // the helper from the provider's export facts.
    let consumer = unpack_tslib_interop_consumer(
        r#""use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.load = load;
const tslib_1 = require("./tslib.js");
const widget_js_1 = tslib_1.__importDefault(require("./widget.js"));
async function load() {
    const lazy = await Promise.resolve().then(() => tslib_1.__importStar(require("./util.js")));
    return [new widget_js_1.default("w").label(), lazy.twice(3)];
}
"#,
        &[
            ("widget.js", TSC_DEFAULT_CLASS_PROVIDER),
            ("util.js", TSC_NAMED_AND_DEFAULT_PROVIDER),
        ],
    );

    assert!(
        consumer.contains(r#"await import("./util.js")"#),
        "{consumer}"
    );
    for absent in ["require(", "__importStar", "__importDefault"] {
        assert!(
            !consumer.contains(absent),
            "consumer must not keep `{absent}`:\n{consumer}"
        );
    }
}

#[test]
fn module_recovered_only_late_keeps_commonjs_for_a_helper_require() {
    // shape: hypothetical. A require inside an IIFE keeps the consumer
    // CommonJS when `UnEsm` first runs; the late ESM recovery that ends
    // Phase 2 unwraps the IIFE and converts it. The cross-module helper
    // stages have run by then and found a CommonJS module, so no stage takes
    // the require around the bundled helper, and an ES module would throw
    // `ReferenceError` where it runs.
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "tslib.js".to_string(),
                source: TSLIB_INTEROP_HELPERS.to_string(),
            },
            UnpackInput {
                filename: "consumer.js".to_string(),
                source: r#""use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.run = run;
var beta = (function () { return require("./beta.js"); })();
var tslib_1 = require("./tslib.js");
var format_js_1 = tslib_1.__importDefault(require("./format.js"));
function run() { return [beta.value, (0, format_js_1.default)("v")]; }
"#
                .to_string(),
            },
            UnpackInput {
                filename: "beta.js".to_string(),
                source: "exports.value = 1;\n".to_string(),
            },
            UnpackInput {
                filename: "format.js".to_string(),
                source: MODULE_EXPORTS_FUNCTION_PROVIDER.to_string(),
            },
            UnpackInput {
                filename: "entry.js".to_string(),
                source: r#"var consumer = require("./consumer.js");
console.log(consumer.run());
"#
                .to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("plain multi-file inputs should decompile through unpack barrier");
    assert_valid_module_graph(&output.modules);
    let consumer = output
        .modules
        .iter()
        .find(|(name, _)| name == "consumer.js")
        .map(|(_, code)| code)
        .expect("consumer module should exist");
    assert!(
        !(consumer.contains("require(") && consumer.contains("export ")),
        "an ES module consumer must not call require:\n{consumer}"
    );
}

#[test]
fn module_recovered_only_late_with_a_lazy_load_is_predicted_as_esm() {
    // shape: hypothetical. As above, but the only require the late recovery
    // keeps is a lazy load, which the lazy-load restore takes in a CommonJS
    // module before the recovery runs. The consumer becomes ESM, and the
    // facts Phase 1 predicted for it must say so, or its importer reads it
    // as CommonJS.
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "consumer.js".to_string(),
                source: r#""use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.load = load;
var beta = (function () { return require("./beta.js"); })();
function load() { return [beta, Promise.resolve().then(() => require("./gamma.js"))]; }
"#
                .to_string(),
            },
            UnpackInput {
                filename: "beta.js".to_string(),
                source: "module.exports = 1;\n".to_string(),
            },
            UnpackInput {
                filename: "gamma.js".to_string(),
                source: "exports.value = 2;\n".to_string(),
            },
            UnpackInput {
                filename: "entry.js".to_string(),
                source: r#"var consumer = require("./consumer.js");
console.log(consumer.load());
"#
                .to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("plain multi-file inputs should decompile through unpack barrier");
    assert_valid_module_graph(&output.modules);
    let consumer = output
        .modules
        .iter()
        .find(|(name, _)| name == "consumer.js")
        .map(|(_, code)| code)
        .expect("consumer module should exist");
    assert!(
        consumer.contains("export ")
            && consumer.contains(r#"import("./gamma.js")"#)
            && !consumer.contains("require("),
        "the consumer becomes ESM with the lazy load restored:\n{consumer}"
    );
}

#[test]
fn interop_helper_without_proven_body_stays() {
    // A module that only names its export `__importDefault` proves nothing.
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "tslib.js".to_string(),
                source: "export function __importDefault(mod) { return { default: mod, wrapped: true }; }\n"
                    .to_string(),
            },
            UnpackInput {
                filename: "consumer.js".to_string(),
                source: r#""use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.run = run;
const tslib_1 = require("./tslib.js");
const widget_js_1 = tslib_1.__importDefault(require("./widget.js"));
function run() { return widget_js_1.default; }
"#
                .to_string(),
            },
            UnpackInput {
                filename: "widget.js".to_string(),
                source: TSC_DEFAULT_CLASS_PROVIDER.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("plain multi-file inputs should decompile through unpack barrier");
    let consumer = output
        .modules
        .iter()
        .find(|(name, _)| name == "consumer.js")
        .map(|(_, code)| code)
        .expect("consumer module should exist");

    // The provider marked itself `__esModule` and became an ES module, whose
    // namespace has no marker, so no import holds the value an unproven
    // function may test: the require stays (`commonjs_require_unrecovered`).
    assert!(
        consumer.contains(r#"__importDefault(require("./widget.js"))"#),
        "an unproven helper keeps its call:\n{consumer}"
    );
}

#[test]
fn a_kept_string_id_folds_its_interop_getter_like_a_numeric_one() {
    // `UnWebpackInterop` folds the `require.n` getter around a kept call, and
    // JSX written through it is recovered, for a string id as for a number.
    let chunk = |id: &str| {
        format!(
            r#"
(self.webpackChunk_app = self.webpackChunk_app || []).push([[1], {{
    "+BL1": function(module, exports, load) {{
        "use strict";
        load.r(exports); load.d(exports, {{ view: () => view }});
        var n = load({id}), o = load.n(n);
        function view() {{ return o().createElement("div", null, "hi"); }}
    }}
}}]);
"#
        )
    };
    for (id, call) in [(r#""q1tI""#, r#"require("q1tI")"#), ("11", "require(11)")] {
        let output = unpack_one(&chunk(id), false);
        let consumer = module_named(&output.modules, "module-+BL1.js");
        assert!(consumer.contains(call), "{consumer}");
        assert!(consumer.contains("<div>hi</div>"), "{consumer}");
        assert!(!consumer.contains("__esModule"), "{consumer}");
        assert!(!consumer.contains("-1"), "{consumer}");
    }
}

/// A webpack 5 bundle whose module 100 writes two named exports, a consumer
/// module 200 written by `consumer`, and module 300 that reads both.
fn written_provider_bundle(provider: &str, consumer: &str) -> String {
    format!(
        r#"(() => {{
  var __webpack_modules__ = ({{
    100: {provider},
    200: {consumer},
    300: function(module, exports, __webpack_require__) {{
      "use strict";
      var c = __webpack_require__(200);
      var p = __webpack_require__(100);
      module.exports = {{ done: c.done, f: p.f(), g: p.g() }};
    }}
  }});
  var __webpack_module_cache__ = {{}};
  function __webpack_require__(id) {{
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = {{ exports: {{}} }};
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }}
  __webpack_require__.r = (e) => {{ Object.defineProperty(e, "__esModule", {{ value: true }}); }};
  __webpack_require__.d = (e, d) => {{ for (var k in d) Object.defineProperty(e, k, {{ enumerable: true, get: d[k] }}); }};
  console.log(__webpack_require__(300));
}})();
"#
    )
}

const NAMED_PROVIDER: &str = r#"function(module, exports) {
      "use strict";
      exports.f = function original() { return "original"; };
      exports.g = function g() { return "g"; };
    }"#;

fn escape_warnings(output: &wakaru_core::driver::test_support::UnpackOutput) -> Vec<&str> {
    output
        .warnings
        .iter()
        .filter(|warning| warning.kind == wakaru_core::UnpackWarningKind::CommonJsExportsEscape)
        .map(|warning| warning.filename.as_str())
        .collect()
}

/// Unpacks `consumer` beside the named-only provider on both AST paths
/// (the retained AST and the source-map rerun), which must agree.
fn unpack_written_provider(consumer: &str) -> Vec<wakaru_core::driver::test_support::UnpackOutput> {
    let source = written_provider_bundle(NAMED_PROVIDER, consumer);
    [false, true]
        .into_iter()
        .map(|emit_source_map| unpack_one(&source, emit_source_map))
        .collect()
}

#[test]
fn a_provider_its_consumer_writes_stays_commonjs() {
    // Unminified: the consumer writes through its binding, and becomes ESM
    // with a default import of the provider's `module.exports`.
    let consumer = r#"function(module, exports, __webpack_require__) {
      "use strict";
      var p = __webpack_require__(100);
      p.f = function patched() { return "patched"; };
      exports.done = true;
    }"#;
    for output in unpack_written_provider(consumer) {
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-100.js");
        assert!(
            provider.contains("exports.f = function original"),
            "{provider}"
        );
        assert!(!provider.contains("export "), "{provider}");
        let consumer = module_named(&output.modules, "module-200.js");
        assert!(
            consumer.contains("import module100 from \"./module-100.js\""),
            "{consumer}"
        );
        assert!(
            consumer.contains("module100.f = function patched"),
            "{consumer}"
        );
        let reader = module_named(&output.modules, "module-300.js");
        assert!(
            reader.contains("import module100 from \"./module-100.js\""),
            "{reader}"
        );
        assert!(output.warnings.iter().all(|warning| {
            warning.kind != wakaru_core::UnpackWarningKind::MissingImportedName
                && warning.kind != wakaru_core::UnpackWarningKind::CommonJsRequireOfEsm
        }));
    }
}

#[test]
fn a_provider_written_through_an_inlined_require_stays_commonjs() {
    // Terser inlines a binding used once into the write.
    let consumer = r#"function(module, exports, __webpack_require__) {
      "use strict";
      __webpack_require__(100).f = function patched() { return "patched"; };
      exports.done = true;
    }"#;
    for output in unpack_written_provider(consumer) {
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-100.js");
        assert!(
            provider.contains("exports.f = function original"),
            "{provider}"
        );
        let consumer = module_named(&output.modules, "module-200.js");
        assert!(
            consumer.contains("require(\"./module-100.js\").f = function patched"),
            "{consumer}"
        );
    }
}

#[test]
fn a_provider_a_local_function_writes_stays_commonjs() {
    let consumer = r#"function(module, exports, __webpack_require__) {
      "use strict";
      function install(m) { m.f = function patched() { return "patched"; }; }
      install(__webpack_require__(100));
      exports.done = true;
    }"#;
    for output in unpack_written_provider(consumer) {
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-100.js");
        assert!(
            provider.contains("exports.f = function original"),
            "{provider}"
        );
        assert!(escape_warnings(&output).is_empty());
    }
}

#[test]
fn a_provider_its_consumers_only_read_still_becomes_esm() {
    let consumer = r#"function(module, exports, __webpack_require__) {
      "use strict";
      var p = __webpack_require__(100);
      function describe(m) { return Object.keys(m).sort().join(","); }
      exports.done = describe(p) + "|" + Object.keys(p).length;
    }"#;
    for output in unpack_written_provider(consumer) {
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("export const f"), "{provider}");
        let consumer = module_named(&output.modules, "module-200.js");
        assert!(
            consumer.contains("import * as module100 from \"./module-100.js\""),
            "{consumer}"
        );
        assert!(escape_warnings(&output).is_empty());
    }
}

#[test]
fn a_provider_passed_to_another_modules_function_becomes_esm_with_a_warning() {
    // A callee in another module is not followed: the provider becomes ESM,
    // and the consumer is reported.
    let consumer = r#"function(module, exports, __webpack_require__) {
      "use strict";
      var installer = __webpack_require__(400);
      var p = __webpack_require__(100);
      installer.install(p);
      exports.done = true;
    },
    400: function(module, exports) {
      "use strict";
      exports.install = function install(m) { m.f = function patched() {}; };
    }"#;
    for output in unpack_written_provider(consumer) {
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("export const f"), "{provider}");
        assert_eq!(escape_warnings(&output), vec!["module-200.js"]);
    }
}

#[test]
fn a_written_webpack_harmony_provider_is_left_esm() {
    // `require.d` defines getters on the harmony exports object, so a write
    // to an export does not land in the bundle either.
    let provider = r#"function(module, __webpack_exports__, __webpack_require__) {
      "use strict";
      __webpack_require__.r(__webpack_exports__);
      __webpack_require__.d(__webpack_exports__, { f: () => f, g: () => g });
      function f() { return "original"; }
      function g() { return "g"; }
    }"#;
    let consumer = r#"function(module, exports, __webpack_require__) {
      "use strict";
      var p = __webpack_require__(100);
      p.f = function patched() { return "patched"; };
      exports.done = true;
    }"#;
    let source = written_provider_bundle(provider, consumer);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("export { f }"), "{provider}");
        assert!(!provider.contains("__webpack_require__"), "{provider}");
    }
}

#[test]
fn a_provider_passed_to_a_bundled_interop_helper_is_not_reported() {
    // The Babel runtime's interop helper, bundled as its own module, only
    // reads the value.
    let consumer = r#"function(module, exports, __webpack_require__) {
      "use strict";
      var interop = __webpack_require__(400);
      var p = interop(__webpack_require__(100));
      exports.done = p.default.g() === "g";
    },
    400: function(module) {
      function _interopRequireDefault(e) { return e && e.__esModule ? e : { default: e }; }
      module.exports = _interopRequireDefault, module.exports.__esModule = true, module.exports["default"] = module.exports;
    }"#;
    for output in unpack_written_provider(consumer) {
        assert!(
            escape_warnings(&output).is_empty(),
            "{:#?}",
            output.warnings
        );
    }
}

/// Module 444 is the Babel runtime's `interopRequireDefault` helper module
/// (producer @babel/runtime@7.29.7, `helpers/interopRequireDefault.js`)
/// with `body` as the helper's body.
fn babel_interop_helper_module(body: &str) -> String {
    format!(
        r#"444: function(module) {{
      function _interopRequireDefault(e) {{ {body} }}
      module.exports = _interopRequireDefault, module.exports.__esModule = true, module.exports["default"] = module.exports;
    }}"#
    )
}

/// The consumer binds the helper's `default` member, as Babel's output
/// does with `require("@babel/runtime/helpers/interopRequireDefault").default`.
fn default_binding_consumer(helper_body: &str) -> String {
    format!(
        r#"function(module, exports, __webpack_require__) {{
      "use strict";
      var interop = __webpack_require__(444).default;
      var p = interop(__webpack_require__(100));
      exports.done = p.default.g() === "g";
    }},
    {}"#,
        babel_interop_helper_module(helper_body)
    )
}

#[test]
fn a_provider_passed_to_a_bundled_helpers_default_binding_is_not_reported() {
    let consumer = default_binding_consumer("return e && e.__esModule ? e : { default: e };");
    for output in unpack_written_provider(&consumer) {
        assert_valid_module_graph(&output.modules);
        assert!(
            escape_warnings(&output).is_empty(),
            "{:#?}",
            output.warnings
        );
    }
}

#[test]
fn a_provider_passed_to_a_writing_default_binding_is_reported_with_its_module() {
    // The binding is still the module's `default` export, but the body that
    // export holds writes the value: only barrier 0's proof exempts it.
    let consumer =
        default_binding_consumer("e.extra = 1; return e && e.__esModule ? e : { default: e };");
    for output in unpack_written_provider(&consumer) {
        assert_eq!(escape_warnings(&output), vec!["module-200.js"]);
        let warning = output
            .warnings
            .iter()
            .find(|warning| warning.kind == wakaru_core::UnpackWarningKind::CommonJsExportsEscape)
            .unwrap();
        assert!(
            warning
                .message
                .contains("to a function from \"./module-444.js\""),
            "{}",
            warning.message
        );
    }
}

#[test]
fn typescript_reexport_helpers_minified_at_top_level_are_not_reported() {
    // producer typescript@6.0.3 --module commonjs --esModuleInterop, then
    // terser@5.36.0 -c -m --toplevel on the entry: the guarded helpers
    // `this && this.__exportStar || function …` hold minified names, and the
    // entry passes each re-exported module to them.
    let provider = |name: &str| UnpackInput {
        filename: format!("{name}.js"),
        source: format!(
            r#""use strict";
Object.defineProperty(exports, "__esModule", {{ value: true }});
exports.v_{name} = void 0;
exports.default = default_1;
exports.v_{name} = 1;
function default_1() {{ return '{name}'; }}
"#
        ),
    };
    let entry = r#""use strict";var e,t=this&&this.__createBinding||(Object.create?function(e,t,r,n){void 0===n&&(n=r);var o=Object.getOwnPropertyDescriptor(t,r);o&&!("get"in o?!t.__esModule:o.writable||o.configurable)||(o={enumerable:!0,get:function(){return t[r]}}),Object.defineProperty(e,n,o)}:function(e,t,r,n){void 0===n&&(n=r),e[n]=t[r]}),r=this&&this.__setModuleDefault||(Object.create?function(e,t){Object.defineProperty(e,"default",{enumerable:!0,value:t})}:function(e,t){e.default=t}),n=this&&this.__exportStar||function(e,r){for(var n in e)"default"===n||Object.prototype.hasOwnProperty.call(r,n)||t(r,e,n)},o=this&&this.__importStar||(e=function(t){return e=Object.getOwnPropertyNames||function(e){var t=[];for(var r in e)Object.prototype.hasOwnProperty.call(e,r)&&(t[t.length]=r);return t},e(t)},function(n){if(n&&n.__esModule)return n;var o={};if(null!=n)for(var u=e(n),i=0;i<u.length;i++)"default"!==u[i]&&t(o,n,u[i]);return r(o,n),o}),u=this&&this.__importDefault||function(e){return e&&e.__esModule?e:{default:e}};Object.defineProperty(exports,"__esModule",{value:!0}),exports.run=exports.c=void 0,n(require("./a"),exports),n(require("./b"),exports);var i=require("./c");Object.defineProperty(exports,"c",{enumerable:!0,get:function(){return u(i).default}});const a=u(require("./d")),c=o(require("./e"));exports.run=()=>[a.default,c];"#;
    let mut inputs: Vec<UnpackInput> = ["a", "b", "c", "d", "e"].map(provider).into();
    inputs.push(UnpackInput {
        filename: "index.js".to_string(),
        source: entry.to_string(),
    });
    let output = unpack_files(inputs, DecompileOptions::default()).expect("unpack");
    assert!(
        escape_warnings(&output).is_empty(),
        "{:#?}",
        output.warnings
    );
    let index = module_named(&output.modules, "index.js");
    assert!(index.contains("export * from \"./a\""), "{index}");
    assert!(index.contains("export * from \"./b\""), "{index}");
}

#[test]
fn a_provider_passed_to_another_export_of_a_helper_module_is_reported() {
    // Module 400 exports an interop helper, but the callee is another of its
    // exports: only a proven helper export counts as reading the value.
    let consumer = r#"function(module, exports, __webpack_require__) {
      "use strict";
      var helpers = __webpack_require__(400);
      var p = __webpack_require__(100);
      helpers.install(p);
      exports.done = helpers.interop(p).default === p;
    },
    400: function(module, exports) {
      "use strict";
      exports.interop = function (e) { return e && e.__esModule ? e : { default: e }; };
      exports.install = function (m) { m.f = function patched() {}; };
    }"#;
    for output in unpack_written_provider(consumer) {
        assert_eq!(escape_warnings(&output), vec!["module-200.js"]);
    }
}

#[test]
fn a_provider_passed_to_a_helper_lookalike_is_reported() {
    // The callee has the helper's name but not its body.
    let consumer = r#"function(module, exports, __webpack_require__) {
      "use strict";
      var interop = __webpack_require__(400);
      var p = interop(__webpack_require__(100));
      exports.done = p.default.g() === "g";
    },
    400: function(module) {
      function _interopRequireDefault(e) { e.f = function patched() {}; return { default: e }; }
      module.exports = _interopRequireDefault, module.exports.__esModule = true, module.exports["default"] = module.exports;
    }"#;
    for output in unpack_written_provider(consumer) {
        assert_eq!(
            escape_warnings(&output),
            vec!["module-200.js"],
            "{:#?}",
            output.warnings
        );
    }
}

/// A webpack 5 bundle of `modules`; its entry runs module 400's `run`.
fn helper_provider_bundle(modules: &str) -> String {
    format!(
        r#"(() => {{
  var __webpack_modules__ = ({{
{modules}
  }});
  var __webpack_module_cache__ = {{}};
  function __webpack_require__(id) {{
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = {{ exports: {{}} }};
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }}
  __webpack_require__.r = (e) => {{ Object.defineProperty(e, "__esModule", {{ value: true }}); }};
  __webpack_require__.d = (e, d) => {{ for (var k in d) Object.defineProperty(e, k, {{ enumerable: true, get: d[k] }}); }};
  console.log(__webpack_require__(400).run());
}})();
"#
    )
}

/// Module 200: the widget a re-exporter hands on as its default.
const WIDGET_MODULE: &str = r#"200: function(module, exports) {
      "use strict";
      Object.defineProperty(exports, "__esModule", { value: true });
      class Widget { label() { return "widget"; } }
      exports.default = Widget;
    },"#;

/// producer tsc@5.9 `importHelpers`: `export { default } from "./widget"`
/// as a getter around tslib's `__importDefault`, with tslib bundled as
/// module 100 (`helper`) and a consumer that imports the default through
/// the same helper.
fn tslib_reexport_bundle(helper: &str) -> String {
    helper_provider_bundle(&format!(
        r#"    100: {helper},
    {WIDGET_MODULE}
    300: function(module, exports, __webpack_require__) {{
      "use strict";
      Object.defineProperty(exports, "__esModule", {{ value: true }});
      exports.default = void 0;
      const tslib_1 = __webpack_require__(100);
      var widget_1 = __webpack_require__(200);
      Object.defineProperty(exports, "default", {{
        enumerable: true,
        get: function () {{ return tslib_1.__importDefault(widget_1).default; }}
      }});
    }},
    400: function(module, exports, __webpack_require__) {{
      "use strict";
      Object.defineProperty(exports, "__esModule", {{ value: true }});
      exports.run = run;
      const tslib_1 = __webpack_require__(100);
      const reexport_1 = tslib_1.__importDefault(__webpack_require__(300));
      function run() {{ return new reexport_1.default().label(); }}
    }}"#
    ))
}

/// tslib's ES module build, bundled by webpack 5.
const BUNDLED_TSLIB: &str = r#"function(module, __webpack_exports__, __webpack_require__) {
      "use strict";
      __webpack_require__.d(__webpack_exports__, { __importDefault: () => __importDefault });
      function __importDefault(mod) {
        return (mod && mod.__esModule) ? mod : { "default": mod };
      }
    }"#;

#[test]
fn a_reexport_getter_through_a_bundled_tslib_recovers_esm() {
    let source = tslib_reexport_bundle(BUNDLED_TSLIB);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let reexport = module_named(&output.modules, "module-300.js");
        assert!(
            reexport.contains("export { default } from \"./module-200.js\""),
            "{reexport}"
        );
        assert!(!reexport.contains("defineProperty"), "{reexport}");
        let consumer = module_named(&output.modules, "module-400.js");
        assert!(
            consumer.contains("import reexport_1 from \"./module-300.js\""),
            "{consumer}"
        );
        assert!(consumer.contains("new reexport_1()"), "{consumer}");
        assert!(!consumer.contains("__importDefault"), "{consumer}");
    }
}

#[test]
fn a_terser_inlined_call_of_a_bundled_tslib_helper_recovers_esm() {
    // producer webpack@5 + terser@5: the helper is renamed, and a binding
    // used once is inlined into `require(…).__importDefault(…)`.
    let source = helper_provider_bundle(&format!(
        r#"    100: function(module, __webpack_exports__, __webpack_require__) {{
      "use strict";
      function n(e) {{ return e && e.__esModule ? e : {{ default: e }}; }}
      __webpack_require__.d(__webpack_exports__, {{ __importDefault: () => n }});
    }},
    {WIDGET_MODULE}
    300: function(module, exports, __webpack_require__) {{
      "use strict";
      Object.defineProperty(exports, "__esModule", {{ value: true }});
      exports.default = void 0;
      const n = __webpack_require__(100);
      var o = __webpack_require__(200);
      Object.defineProperty(exports, "default", {{
        enumerable: true,
        get: function () {{ return n.__importDefault(o).default; }}
      }});
    }},
    400: function(module, exports, __webpack_require__) {{
      "use strict";
      exports.run = function () {{ return new n.default().label(); }};
      const n = __webpack_require__(100).__importDefault(__webpack_require__(300));
    }}"#
    ));
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let reexport = module_named(&output.modules, "module-300.js");
        assert!(
            reexport.contains("export { default } from \"./module-200.js\""),
            "{reexport}"
        );
        let consumer = module_named(&output.modules, "module-400.js");
        assert!(
            consumer.contains("import module300 from \"./module-300.js\""),
            "{consumer}"
        );
        assert!(consumer.contains("new module300()"), "{consumer}");
        assert!(!consumer.contains("require("), "{consumer}");
    }
}

#[test]
fn a_bundled_babel_runtime_interop_helper_proves_a_reexport_getter() {
    // producer babel@7 with @babel/plugin-transform-runtime: the helper
    // module is `module.exports = helper` with its `default` mirror, and
    // `export { default } from "./widget"` reads the wrapped require.
    let source = helper_provider_bundle(&format!(
        r#"    100: function(module) {{
      function _interopRequireDefault(e) {{ return e && e.__esModule ? e : {{ default: e }}; }}
      module.exports = _interopRequireDefault, module.exports.__esModule = true, module.exports["default"] = module.exports;
    }},
    {WIDGET_MODULE}
    300: function(module, exports, __webpack_require__) {{
      "use strict";
      var _interopRequireDefault = __webpack_require__(100);
      Object.defineProperty(exports, "__esModule", {{ value: true }});
      Object.defineProperty(exports, "default", {{
        enumerable: true,
        get: function () {{ return _widget.default; }}
      }});
      var _widget = _interopRequireDefault(__webpack_require__(200));
    }},
    400: function(module, exports, __webpack_require__) {{
      "use strict";
      var _interopRequireDefault = __webpack_require__(100);
      Object.defineProperty(exports, "__esModule", {{ value: true }});
      exports.run = run;
      var _reexport = _interopRequireDefault(__webpack_require__(300));
      function run() {{ return new _reexport.default().label(); }}
    }}"#
    ));
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let reexport = module_named(&output.modules, "module-300.js");
        assert!(
            reexport.contains("import _widget from \"./module-200.js\""),
            "{reexport}"
        );
        assert!(
            reexport.contains("export { _widget as default }"),
            "{reexport}"
        );
        assert!(!reexport.contains("require("), "{reexport}");
        let consumer = module_named(&output.modules, "module-400.js");
        assert!(consumer.contains("new _reexport()"), "{consumer}");
    }
}

/// producer @babel/runtime@7.28.6 `helpers/interopRequireWildcard.js`
/// bundled by webpack@5.111.1 (mode production, no minimizer), with a
/// consumer from @babel/plugin-transform-runtime@7.28.5 (version ^7.28.6):
/// the helper replaces `module.exports` and its own binding on its first
/// call.
#[test]
fn a_bundled_babel_runtime_wildcard_that_replaces_itself_converts_in_un_esm() {
    let source = helper_provider_bundle(
        r#"    100: function(module) {
      function _interopRequireWildcard(e, t) {
        if ("function" == typeof WeakMap) var r = new WeakMap(), n = new WeakMap();
        return (module.exports = _interopRequireWildcard = function _interopRequireWildcard(e, t) {
          if (!t && e && e.__esModule) return e;
          var o, i, f = { __proto__: null, "default": e };
          if (null === e || "object" != typeof e && "function" != typeof e) return f;
          if (o = t ? n : r) {
            if (o.has(e)) return o.get(e);
            o.set(e, f);
          }
          for (var _t in e) "default" !== _t && {}.hasOwnProperty.call(e, _t) && ((i = (o = Object.defineProperty) && Object.getOwnPropertyDescriptor(e, _t)) && (i.get || i.set) ? o(f, _t, i) : f[_t] = e[_t]);
          return f;
        }, module.exports.__esModule = true, module.exports["default"] = module.exports)(e, t);
      }
      module.exports = _interopRequireWildcard, module.exports.__esModule = true, module.exports["default"] = module.exports;
    },
    200: function(module, exports) {
      "use strict";
      Object.defineProperty(exports, "__esModule", { value: true });
      exports.default = void 0;
      exports.twice = twice;
      function twice(n) { return n * 2; }
      var _default = exports.default = "util-default";
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var _interopRequireWildcard = __webpack_require__(100)["default"];
      Object.defineProperty(exports, "__esModule", { value: true });
      exports.run = run;
      var util = _interopRequireWildcard(__webpack_require__(200));
      function run() { return [util.twice(3), util.default, Object.keys(util).sort().join(",")]; }
    }"#,
    );

    let report = wakaru_core::driver::explain_interop(
        &source,
        DecompileOptions {
            filename: "chunk.js".to_string(),
            ..Default::default()
        },
    )
    .expect("the chunk should unpack");
    let helper = report
        .modules
        .iter()
        .find(|module| module.filename == "module-100.js")
        .expect("the helper module");
    assert_eq!(
        helper.helper_exports,
        [
            "module.exports (wildcard interop)",
            "default (wildcard interop)"
        ]
    );
    let consumer = report
        .modules
        .iter()
        .find(|module| module.filename == "module-400.js")
        .expect("the consumer module");
    let util = consumer
        .edges
        .iter()
        .find(|edge| edge.source == "./module-200.js")
        .expect("the wrapped require");
    // `UnEsm` made the namespace import in Phase 1b; no later pass did.
    assert_eq!(util.un_esm_imports, ["namespace util"]);
    assert_eq!(util.imports, ["namespace util"]);

    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = module_named(&output.modules, "module-400.js");
        assert!(
            consumer.contains("import * as util from \"./module-200.js\""),
            "{consumer}"
        );
        assert!(!consumer.contains("module-100.js"), "{consumer}");
        assert!(!consumer.contains("_interopRequireWildcard"), "{consumer}");
        assert!(!consumer.contains("require("), "{consumer}");
    }
}

#[test]
fn a_provider_that_only_looks_like_tslib_is_not_trusted() {
    // The export has the helper's name but not its body.
    let source = tslib_reexport_bundle(
        r#"function(module, __webpack_exports__, __webpack_require__) {
      "use strict";
      __webpack_require__.d(__webpack_exports__, { __importDefault: () => __importDefault });
      function __importDefault(mod) { return mod; }
    }"#,
    );
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        let reexport = module_named(&output.modules, "module-300.js");
        assert!(
            reexport.contains("return tslib_1.__importDefault(widget_1).default"),
            "{reexport}"
        );
        assert!(!reexport.contains("export "), "{reexport}");
    }
}

/// Shape `wild-observed` (Next.js output): a module compiled by SWC wraps a
/// require in `_interop_require_wildcard` from the bundled `@swc/helpers`
/// module, and Next.js appends its self-replacing default tail. `UnEsm`
/// proves the bundled helper and makes the namespace import in Phase 1b; that
/// import must not keep the tail, and with it the module, CommonJS.
#[test]
fn a_bundled_wildcard_interop_import_beside_a_self_replacing_default_converts() {
    let source = r#"(() => {
  var __webpack_modules__ = ({
    111: function(module, exports) {
      "use strict";
      function o(e) {
        if (e && e.__esModule) return e;
        if (null === e || "object" != typeof e && "function" != typeof e) return { default: e };
        var r = {};
        for (var a in e) "default" !== a && Object.prototype.hasOwnProperty.call(e, a) && (r[a] = e[a]);
        return r.default = e, r;
      }
      Object.defineProperty(exports, "__esModule", { value: true });
      Object.defineProperty(exports, "_", { enumerable: true, get: function() { return o; } });
      Object.defineProperty(exports, "_interop_require_wildcard", { enumerable: true, get: function() { return o; } });
    },
    222: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(444);
    },
    444: function(module, exports) {
      exports.read = function() { return "read"; };
    },
    333: function(module, exports, __webpack_require__) {
      "use strict";
      Object.defineProperty(exports, "__esModule", { value: true });
      Object.defineProperty(exports, "default", { enumerable: true, get: function() { return Widget; } });
      const _interop_require_wildcard = __webpack_require__(111);
      const _store = /*#__PURE__*/ _interop_require_wildcard._(__webpack_require__(222));
      function Widget() { return _store.read(); }
      if ((typeof exports.default === "function" || (typeof exports.default === "object" && exports.default !== null)) && typeof exports.default.__esModule === "undefined") {
        Object.defineProperty(exports.default, "__esModule", { value: true });
        Object.assign(exports.default, exports);
        module.exports = exports.default;
      }
    }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  console.log(__webpack_require__(333)());
})();
"#;
    for emit_source_map in [false, true] {
        let output = unpack_one(source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let widget = module_named(&output.modules, "module-333.js");
        // Module 222 passes module 444 through: the wildcard interop of its
        // `exports` object reads 444's named exports.
        assert!(
            widget.contains("import { read } from \"./module-444.js\"")
                && widget.contains("return read();"),
            "{widget}"
        );
        assert!(widget.contains("export { Widget as default }"), "{widget}");
        // The tail keeps its effect on the default value: the `__esModule`
        // mark and the copy of the only enumerable export, `default`.
        assert!(
            widget.contains("Object.defineProperty(Widget, \"__esModule\"")
                && widget.contains("Widget.default = Widget"),
            "{widget}"
        );
        assert!(!widget.contains("exports"), "{widget}");
        assert!(!widget.contains("require("), "{widget}");
        assert!(!widget.contains("_interop_require_wildcard"), "{widget}");
    }
}

fn interop_warnings(output: &wakaru_core::driver::test_support::UnpackOutput) -> Vec<String> {
    output
        .warnings
        .iter()
        .filter(|warning| {
            matches!(
                warning.kind,
                wakaru_core::UnpackWarningKind::MissingImportedName
                    | wakaru_core::UnpackWarningKind::CommonJsRequireOfEsm
                    | wakaru_core::UnpackWarningKind::CommonJsExportsEscape
            )
        })
        .map(|warning| format!("{}: {}", warning.filename, warning.message))
        .collect()
}

#[test]
fn a_whole_value_provider_its_consumers_write_becomes_a_default_export() {
    // Module 100 is a registry object. Module 200 becomes ESM and writes
    // through its default import; module 300 keeps a require in a function,
    // so it stays CommonJS and reads the value through `.default`. Both
    // writes land on the object module 400 reads.
    let modules = r#"
    100: function(module) {
      module.exports = {};
    },
    200: function(module, exports, __webpack_require__) {
      "use strict";
      var r = __webpack_require__(100);
      var key = "dynamic";
      r[key] = true;
      r.first = 1;
      exports.done = true;
    },
    300: function(module, exports, __webpack_require__) {
      function later() { return __webpack_require__(200).done; }
      var r = __webpack_require__(100);
      r.second = 2;
      module.exports = later;
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var r = __webpack_require__(100);
      var later = __webpack_require__(300);
      exports.run = function () { return [Object.keys(r).sort().join(), later()]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        assert!(
            interop_warnings(&output).is_empty(),
            "{:#?}",
            output.warnings
        );
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("export default {}"), "{provider}");
        assert!(!provider.contains("module.exports"), "{provider}");
        let esm_writer = module_named(&output.modules, "module-200.js");
        assert!(
            esm_writer.contains("import module100 from \"./module-100.js\""),
            "{esm_writer}"
        );
        assert!(esm_writer.contains("module100[key] = true"), "{esm_writer}");
        assert!(esm_writer.contains("module100.first = 1"), "{esm_writer}");
        let cjs_writer = module_named(&output.modules, "module-300.js");
        assert!(
            cjs_writer.contains("require(\"./module-100.js\").default"),
            "{cjs_writer}"
        );
        assert!(cjs_writer.contains("module100.second = 2"), "{cjs_writer}");
        let reader = module_named(&output.modules, "module-400.js");
        assert!(
            reader.contains("import module100 from \"./module-100.js\""),
            "{reader}"
        );
    }
}

#[test]
fn a_shared_store_its_consumer_extends_becomes_a_default_export() {
    // core-js 3's `internals/shared-store.js` and `internals/inspect-source.js`
    // as a minifier joins them (wild-observed, core-js@3.46.0 under webpack 5).
    let modules = r#"
    100: function(module, exports, __webpack_require__) {
      "use strict";
      var o = __webpack_require__(110), c = "__core-js_shared__", a = module.exports = o[c] || (o[c] = {});
      (a.versions || (a.versions = [])).push({ version: "3.46.0", mode: "global" });
    },
    110: function(module) {
      module.exports = typeof globalThis == "object" ? globalThis : self;
    },
    200: function(module, exports, __webpack_require__) {
      var n = __webpack_require__(100), i = Function.toString;
      typeof n.inspectSource != "function" && (n.inspectSource = function (e) { return i.call(e); });
      module.exports = n.inspectSource;
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var inspect = __webpack_require__(200);
      var store = __webpack_require__(100);
      exports.run = function () { return [inspect(function f() {}), store.inspectSource === inspect]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        assert!(
            interop_warnings(&output).is_empty(),
            "{:#?}",
            output.warnings
        );
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("export default"), "{provider}");
        assert!(!provider.contains("module.exports"), "{provider}");
        let writer = module_named(&output.modules, "module-200.js");
        assert!(writer.contains("from \"./module-100.js\""), "{writer}");
        assert!(writer.contains(".inspectSource = function"), "{writer}");
    }
}

#[test]
fn a_written_whole_value_provider_unesm_leaves_commonjs_stays_commonjs() {
    // A require in a called arrow keeps module 100 CommonJS in `UnEsm`; the
    // rules after it inline the call, and the late ESM recovery would
    // then convert the module and turn its require of module 110, which has
    // named exports only, into a default import that misses the provider
    // repairs. The write keeps it CommonJS there too.
    let modules = r#"
    100: function(module, exports, __webpack_require__) {
      var r = (() => __webpack_require__(110))(), o = {};
      for (var s = 0; s < 3; s++) o[r.name(s)] = s;
      module.exports = o;
    },
    110: function(module, exports) {
      exports.name = function (s) { return "k" + s; };
    },
    200: function(module, exports, __webpack_require__) {
      function later() { return __webpack_require__(110).name(9); }
      var i = __webpack_require__(100);
      i.flag = "set";
      module.exports = later;
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var later = __webpack_require__(200);
      var i = __webpack_require__(100);
      exports.run = function () { return [i.flag, i.k1, later()]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        assert!(
            interop_warnings(&output).is_empty(),
            "{:#?}",
            output.warnings
        );
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("module.exports = o"), "{provider}");
        assert!(!provider.contains("export "), "{provider}");
        let writer = module_named(&output.modules, "module-200.js");
        assert!(writer.contains("require(\"./module-100.js\");"), "{writer}");
        assert!(!writer.contains(".default"), "{writer}");
    }
}

/// esbuild's CommonJS output of an ES module as module 100 (producer esbuild
/// `--format=cjs`): `foo`, and a `default` that is not the module's value.
const ESBUILD_NAMESPACE_PROVIDER: &str = r#"100: function(module) {
      var __defProp = Object.defineProperty;
      var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
      var __getOwnPropNames = Object.getOwnPropertyNames;
      var __hasOwnProp = Object.prototype.hasOwnProperty;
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
      var mod_exports = {};
      __export(mod_exports, {
        foo: () => foo,
        default: () => mod_default
      });
      var mod_default = { other: 1 };
      module.exports = __toCommonJS(mod_exports);
      function foo() { return 1; }
    },"#;

#[test]
fn a_written_esbuild_namespace_provider_stays_commonjs() {
    // `UnEsm` lowers `module.exports = __toCommonJS(ns)` to the names of
    // `ns`, with its `default` getter as the default export, so the value
    // the consumer writes to is not the default export: the provider stays
    // CommonJS and the consumer reads `foo` from the value it wrote to.
    let modules = format!(
        r#"{ESBUILD_NAMESPACE_PROVIDER}
    400: function(module, exports, __webpack_require__) {{
      "use strict";
      var p = __webpack_require__(100);
      p.extra = 1;
      exports.run = function () {{ return [p.foo(), p.extra]; }};
    }}"#
    );
    let source = helper_provider_bundle(&modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        assert!(
            interop_warnings(&output).is_empty(),
            "{:#?}",
            output.warnings
        );
        let provider = module_named(&output.modules, "module-100.js");
        assert!(
            provider.contains("module.exports = __toCommonJS(mod_exports)"),
            "{provider}"
        );
        assert!(
            !provider.lines().any(|line| line.starts_with("export ")),
            "{provider}"
        );
        let consumer = module_named(&output.modules, "module-400.js");
        assert!(consumer.contains("module100.extra = 1"), "{consumer}");
        assert!(consumer.contains("module100.foo()"), "{consumer}");
        assert!(!consumer.contains("mod_default"), "{consumer}");
        assert!(!consumer.contains(".default"), "{consumer}");
    }
}

#[test]
fn a_written_provider_whose_value_is_rooted_at_a_require_stays_commonjs() {
    // Module 100 passes module 110 through an interop helper, module 120
    // passes it through, and module 130 exports one of its members. `UnEsm`
    // turns none of them into `export default v` of the value the consumer
    // writes to, so each stays CommonJS.
    let modules = r#"
    100: function(module, exports, __webpack_require__) {
      function i(e) { return e && e.__esModule ? e : { default: e }; }
      module.exports = i(__webpack_require__(110));
    },
    110: function(module, exports) {
      exports.f = function () { return 4; };
    },
    120: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(110);
    },
    130: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(110).f;
    },
    400: function(module, exports, __webpack_require__) {
      var p = __webpack_require__(100);
      p.extra = 1;
      var q = __webpack_require__(120);
      q.extra = 2;
      var s = __webpack_require__(130);
      s.extra = 3;
      exports.run = function () { return [p.default.f(), q.f(), s()]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        for name in ["module-100.js", "module-120.js", "module-130.js"] {
            let provider = module_named(&output.modules, name);
            assert!(provider.contains("module.exports = "), "{provider}");
            assert!(
                !provider.lines().any(|line| line.starts_with("export ")),
                "{provider}"
            );
        }
    }
}

/// The consumer module of a bundle as `module-400.js`.
fn consumer_of(output: &wakaru_core::driver::test_support::UnpackOutput) -> &str {
    module_named(&output.modules, "module-400.js")
}

#[test]
fn a_member_read_of_a_whole_value_provider_reads_its_default_import() {
    // Module 100 is core-js 2's `_global.js` (wild-observed, webpack-bundled);
    // 110 a class, 120 a function with an attached property, 130 a call
    // result (hypothetical). Each one's only export is `module.exports = v`,
    // so `require(p).name` reads `name` of `v`, present or absent, and the
    // consumer reads it from the default import.
    let modules = r#"
    100: function(module) {
      var global = module.exports = typeof window != "undefined" && window.Math == Math ? window : typeof self != "undefined" && self.Math == Math ? self : Function("return this")();
      if (typeof __g == "number") __g = global;
    },
    110: function(module) {
      module.exports = class Store { static create() { return 1; } };
    },
    120: function(module) {
      function api(value) { return value; }
      api.parse = function (value) { return value.length; };
      module.exports = api;
    },
    130: function(module) {
      module.exports = makeStore();
      function makeStore() { return { size: 3 }; }
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var M = __webpack_require__(100).Math;
      var noGlobal = __webpack_require__(100).noSuchGlobal;
      var create = __webpack_require__(110).create;
      var gone = __webpack_require__(110).gone;
      var parse = __webpack_require__(120).parse;
      var absent = __webpack_require__(120).absent;
      var size = __webpack_require__(130).size;
      var none = __webpack_require__(130).none;
      exports.run = function () { return [M === Math, noGlobal, create(), gone, parse("ab"), absent, size, none]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        assert!(
            interop_warnings(&output).is_empty(),
            "{:#?}",
            output.warnings
        );
        for name in [
            "module-100.js",
            "module-110.js",
            "module-120.js",
            "module-130.js",
        ] {
            let provider = module_named(&output.modules, name);
            assert!(provider.contains("export default"), "{provider}");
        }
        // A later rule joins the two reads of one binding into one
        // destructuring.
        let consumer = consumer_of(&output);
        assert!(!consumer.contains("import {"), "{consumer}");
        for (local, source, members) in [
            (
                "module100",
                "100",
                ["Math: Math_1", "noSuchGlobal: noGlobal"],
            ),
            ("_create", "110", ["create", "gone"]),
            ("_parse", "120", ["parse", "absent"]),
            ("_size", "130", ["size", "none"]),
        ] {
            assert_eq!(
                consumer
                    .matches(&format!("from \"./module-{source}.js\""))
                    .count(),
                1,
                "{consumer}"
            );
            assert!(
                consumer.contains(&format!("import {local} from \"./module-{source}.js\"")),
                "{consumer}"
            );
            assert!(
                consumer.contains(&format!(
                    "const {{ {}, {} }} = {local};",
                    members[0], members[1]
                )),
                "{consumer}"
            );
        }
    }
}

#[test]
fn a_destructured_whole_value_keeps_its_defaults_and_rest() {
    let modules = r#"
    100: function(module) {
      module.exports = makeOptions();
      function makeOptions() { return { alpha: 1, beta: 2 }; }
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var { alpha = 5, gamma = 7, ...others } = __webpack_require__(100);
      exports.run = function () { return [alpha, gamma, others]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains("import _alpha from \"./module-100.js\""),
            "{consumer}"
        );
        assert!(
            consumer.contains("const { alpha = 5, gamma = 7, ...others } = _alpha;"),
            "{consumer}"
        );
    }
}

#[test]
fn a_whole_value_member_read_keeps_its_position() {
    // The declarations read the members where the input did, between the
    // calls, and a local the module writes stays a `let`; the call argument
    // is read after the argument before it.
    let modules = r#"
    100: function(module) {
      module.exports = makeMethods();
      function makeMethods() { return { map: function (v) { return v + 1; }, filter: function (v) { return v > 0; } }; }
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      before();
      var map = __webpack_require__(100).map;
      between();
      var filter = __webpack_require__(100).filter;
      map = replacement;
      use(first(), __webpack_require__(100).size);
      exports.run = function (v) { return filter(map(v)); };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = consumer_of(&output);
        assert_eq!(consumer.matches("from \"./module-100.js\"").count(), 1);
        let order = [
            "import _map from \"./module-100.js\"",
            "before();",
            "let map = _map.map;",
            "between();",
            "const filter = _map.filter;",
            "map = replacement;",
            "use(first(), _map.size);",
        ]
        .map(|line| {
            consumer
                .find(line)
                .unwrap_or_else(|| panic!("{line}:\n{consumer}"))
        });
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{consumer}");
    }
}

#[test]
fn every_require_a_whole_value_binding_stands_for_is_tagged() {
    let source = helper_provider_bundle(
        r#"
    100: function(module) {
      module.exports = makeStore();
      function makeStore() { return { size: 3 }; }
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var first = __webpack_require__(100).size;
      var again = __webpack_require__(100).none;
      exports.run = function () { return [first, again]; };
    }"#,
    );
    let report = wakaru_core::driver::explain_interop(
        &source,
        DecompileOptions {
            filename: "chunk.js".to_string(),
            ..Default::default()
        },
    )
    .expect("the chunk should unpack");
    let consumer = report
        .modules
        .iter()
        .find(|module| module.filename == "module-400.js")
        .expect("the consumer module");
    let edges: Vec<_> = consumer
        .edges
        .iter()
        .filter(|edge| edge.source == "./module-100.js")
        .collect();
    assert_eq!(edges.len(), 2, "{edges:#?}");
    for edge in edges {
        assert_eq!(edge.un_esm_imports, ["default _first"], "{edge:#?}");
        assert_eq!(edge.imports, ["default _first"], "{edge:#?}");
    }
}

#[test]
fn a_require_of_a_provider_without_exports_reads_its_empty_namespace() {
    // Module 100 is an entry of core-js 3 for modules that only install
    // polyfills (wild-observed, webpack-bundled): it exports nothing, so
    // requiring it returns its empty `exports` object.
    let modules = r#"
    100: function(module, exports, __webpack_require__) {
      __webpack_require__(110);
      __webpack_require__(120);
    },
    110: function() { Array.prototype.first = function () { return this[0]; }; },
    120: function() { Array.prototype.last = function () { return this[this.length - 1]; }; },
    400: function(module, exports, __webpack_require__) {
      var parent = __webpack_require__(100);
      module.exports = parent;
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        assert!(!module_named(&output.modules, "module-100.js").contains("export"));
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains("import * as parent from \"./module-100.js\""),
            "{consumer}"
        );
    }
}

#[test]
fn a_provider_whose_exports_are_not_recovered_keeps_the_default_import() {
    // Mako (Umi's bundler) defines exports with `require.e(exports, getters)`,
    // which stays in the output. An empty namespace would hide the names the
    // consumer reads, so the import that does not link stays.
    let modules = r#"
    100: function(module, exports, __webpack_require__) {
      "use strict";
      __webpack_require__(110);
      __webpack_require__.e(exports, { alpha: function() { return alpha; } });
      var alpha = 1;
    },
    110: function() { Array.prototype.first = function () { return this[0]; }; },
    400: function(module, exports, __webpack_require__) {
      var parent = __webpack_require__(100);
      exports.run = function () { return parent.alpha; };
    }"#;
    let output = unpack_one(&helper_provider_bundle(modules), false);
    let provider = module_named(&output.modules, "module-100.js");
    assert!(provider.contains("require.e(exports, {"), "{provider}");
    let consumer = consumer_of(&output);
    assert!(
        consumer.contains("import parent from \"./module-100.js\""),
        "{consumer}"
    );
}

#[test]
fn a_whole_value_member_export_reads_the_default_import() {
    let modules = r#"
    100: function(module) {
      module.exports = class Store { static create() { return 1; } };
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      exports.create = __webpack_require__(100).create;
      exports.run = function () { return exports.create(); };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains("import _create from \"./module-100.js\""),
            "{consumer}"
        );
        assert!(
            consumer.contains("export const create = _create.create;"),
            "{consumer}"
        );
    }
}

#[test]
fn a_whole_value_read_the_late_recovery_converts_reads_the_default_import() {
    // A require in a called arrow keeps the consumer CommonJS in `UnEsm`; the
    // rules after it inline the call, and the late ESM recovery,
    // which reads the same plan, converts the consumer.
    let modules = r#"
    100: function(module) {
      module.exports = makeMethods();
      function makeMethods() { return { alpha: function () { return 1; } }; }
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var out = [], a = (() => __webpack_require__(100).alpha)();
      for (var i = 0; i < 2; i++) out.push(a(), i);
      exports.run = function () { return out; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains("import _alpha from \"./module-100.js\""),
            "{consumer}"
        );
        assert!(
            consumer.contains("const alpha = _alpha.alpha;"),
            "{consumer}"
        );
        assert!(!consumer.contains("require("), "{consumer}");
    }
}

#[test]
fn a_whole_value_provider_that_stays_commonjs_is_read_through_its_default() {
    // Module 100 keeps a require in its class heritage, so it stays
    // CommonJS; the consumer's default import is its `module.exports`.
    let modules = r#"
    100: function(module, exports, __webpack_require__) {
      module.exports = class extends __webpack_require__(110).Base {};
    },
    110: function(module, exports) {
      exports.Base = class {};
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var name = __webpack_require__(100).name;
      exports.run = function () { return name; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("module.exports = class"), "{provider}");
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains("import _name from \"./module-100.js\""),
            "{consumer}"
        );
        assert!(consumer.contains("const name = _name.name;"), "{consumer}");
    }
}

#[test]
fn a_provider_with_more_than_a_whole_value_keeps_its_named_imports() {
    // Module 100 is esbuild's CommonJS output of an ES module (producer
    // esbuild `--format=cjs`), 130 is marked `__esModule`, 110 writes named
    // exports, and 120 passes 110 through: none exports only one
    // `module.exports = v` value. A require of 120 reads 110.
    let modules = format!(
        r#"{ESBUILD_NAMESPACE_PROVIDER}
    110: function(module, exports) {{
      exports.f = function () {{ return 4; }};
    }},
    120: function(module, exports, __webpack_require__) {{
      module.exports = __webpack_require__(110);
    }},
    130: function(module, exports) {{
      Object.defineProperty(exports, "__esModule", {{ value: true }});
      exports.flag = 1;
    }},
    400: function(module, exports, __webpack_require__) {{
      "use strict";
      var foo = __webpack_require__(100).foo;
      var f = __webpack_require__(110).f;
      var g = __webpack_require__(120).f;
      var flag = __webpack_require__(130).flag;
      exports.run = function () {{ return [foo(), f(), g(), flag]; }};
    }}"#
    );
    let source = helper_provider_bundle(&modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        let consumer = consumer_of(&output);
        for (import, source) in [("{ foo }", "100"), ("{ f }", "110"), ("{ flag }", "130")] {
            assert!(
                consumer.contains(&format!("import {import} from \"./module-{source}.js\"")),
                "{consumer}"
            );
        }
        assert!(!consumer.contains("./module-120.js"), "{consumer}");
        assert_eq!(consumer.matches("f(),").count(), 2, "{consumer}");
    }
}

#[test]
fn a_whole_value_binding_avoids_taken_and_evaluated_names() {
    // `_size` is declared, and the direct eval reads `_none`.
    let modules = r#"
    100: function(module) {
      module.exports = makeStore();
      function makeStore() { return { size: 3 }; }
    },
    110: function(module) {
      module.exports = makeStore();
      function makeStore() { return { none: 3 }; }
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var _size = 1;
      var size = __webpack_require__(100).size;
      var none = __webpack_require__(110).none;
      exports.run = function () { return [_size, size, none, eval("_none")]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains("import _size_2 from \"./module-100.js\""),
            "{consumer}"
        );
        assert!(
            consumer.contains("const size = _size_2.size;"),
            "{consumer}"
        );
        assert!(
            consumer.contains("import _none_2 from \"./module-110.js\""),
            "{consumer}"
        );
        assert!(
            consumer.contains("const none = _none_2.none;"),
            "{consumer}"
        );
    }
}

#[test]
fn a_provider_the_rules_after_unesm_let_convert_is_read_as_esm() {
    // A require in a called arrow keeps module 100 CommonJS in `UnEsm`;
    // `UnIife` inlines the call and the late ESM recovery then converts the
    // module. Its facts predict that format, so module 200, which stays
    // CommonJS, reads `.default` from the require, and module 400 imports
    // the default export.
    let modules = r#"
    100: function(module, exports, __webpack_require__) {
      var r = (() => __webpack_require__(110))(), o = {};
      for (var s = 0; s < 3; s++) o[r.name(s)] = s;
      module.exports = o;
    },
    110: function(module) {
      module.exports = { name: function (s) { return "k" + s; } };
    },
    200: function(module, exports, __webpack_require__) {
      function later() { return __webpack_require__(110).name(9); }
      var p = __webpack_require__(100);
      module.exports = function () { return [p.k1, later()]; };
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var read = __webpack_require__(200);
      var p = __webpack_require__(100);
      exports.run = function () { return [p.k2, read()]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        assert!(
            interop_warnings(&output).is_empty(),
            "{:#?}",
            output.warnings
        );
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("export default o"), "{provider}");
        assert!(!provider.contains("module.exports"), "{provider}");
        let commonjs_reader = module_named(&output.modules, "module-200.js");
        assert!(
            commonjs_reader.contains("require(\"./module-100.js\").default"),
            "{commonjs_reader}"
        );
        let esm_reader = module_named(&output.modules, "module-400.js");
        assert!(
            esm_reader.contains("import module100 from \"./module-100.js\""),
            "{esm_reader}"
        );
    }
}

#[test]
fn a_typescript_enum_provider_unenum_converts_is_read_as_esm() {
    // TypeScript's CommonJS enum, `(Mode || (exports.Mode = Mode = {}))`
    // (producer typescript@5.9.3 module=commonjs), as a minifier joins it
    // into one sequence (wild-observed). The export inside the IIFE argument
    // keeps module 100 CommonJS in `UnEsm`; `UnEnum` expands the IIFE and the
    // late ESM recovery converts the module. Its facts predict that format,
    // so module 400 imports its named export instead of a default export it
    // does not have.
    let modules = r#"
    100: function(module, exports) {
      "use strict";
      var n;
      Object.defineProperty(exports, "__esModule", { value: !0 }), exports.Mode = void 0, function (e) {
        e[e.Dev = 0] = "Dev", e[e.Prod = 1] = "Prod";
      }(n || (exports.Mode = n = {}));
    },
    200: function(module, exports, __webpack_require__) {
      function later() { return __webpack_require__(100).Mode.Prod; }
      var p = __webpack_require__(100);
      module.exports = function () { return [p.Mode.Dev, later()]; };
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var read = __webpack_require__(200);
      var p = __webpack_require__(100);
      exports.run = function () { return [p.Mode.Prod, read()]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        assert!(
            interop_warnings(&output).is_empty(),
            "{:#?}",
            output.warnings
        );
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("export const Mode"), "{provider}");
        // A marked provider's namespace has the property a CommonJS reader
        // takes from the require.
        let commonjs_reader = module_named(&output.modules, "module-200.js");
        assert!(
            commonjs_reader.contains("const module100 = require(\"./module-100.js\");"),
            "{commonjs_reader}"
        );
        let esm_reader = module_named(&output.modules, "module-400.js");
        assert!(!esm_reader.contains("import p from"), "{esm_reader}");
        assert!(esm_reader.contains("\"./module-100.js\""), "{esm_reader}");
    }
}

#[test]
fn a_provider_with_imports_and_commonjs_exports_is_read_by_its_final_exports() {
    // An input that is ES module and CommonJS at once (hypothetical; the
    // scope-hoisted split gives a module the same mix, wild-observed): the
    // import makes it ESM before `UnEsm`, while the exports in the sequence
    // convert only in the late ESM recovery, after the rule range splits
    // it. The facts read the exports the recovery makes, so the consumer
    // does not import a default export the module lacks.
    let inputs = vec![
        UnpackInput {
            filename: "util.js".to_string(),
            source: r#"import n from "./dep.js";
function E(t) { return t instanceof Error; }
exports.debuglog = function () {
  return function () { return exports.format.apply(exports, arguments); };
}, exports.format = function (t) { return n + t; }, exports.isError = E;
"#
            .to_string(),
        },
        UnpackInput {
            filename: "dep.js".to_string(),
            source: "export default \"p:\";\n".to_string(),
        },
        UnpackInput {
            filename: "consumer.js".to_string(),
            source: r#"var u = require("./util.js");
exports.run = function () { return [u.format("a"), u.isError(u)]; };
"#
            .to_string(),
        },
    ];
    let output = unpack_files(inputs, DecompileOptions::default()).unwrap();
    assert_valid_module_graph(&output.modules);
    let provider = module_named(&output.modules, "util.js");
    assert!(provider.contains("export var format"), "{provider}");
    let consumer = module_named(&output.modules, "consumer.js");
    assert!(!consumer.contains("import u from"), "{consumer}");
    assert!(consumer.contains("\"./util.js\""), "{consumer}");
}

#[test]
fn an_es_module_with_a_numeric_require_and_a_namespace_object_is_read_as_esm() {
    // A webpack harmony module that requires a module outside the chunk by
    // its numeric id, and builds a concatenated module's namespace object
    // with `require.r` / `require.d` on a local (both wild-observed). The
    // late ESM recovery has nothing left to convert there, so its facts
    // come from that recovery alone, and module 200 imports its named
    // export.
    let modules = r#"
    100: function(module, exports, __webpack_require__) {
      "use strict";
      __webpack_require__.r(exports);
      __webpack_require__.d(exports, { run: function () { return run; } });
      var ext = __webpack_require__(999);
      var ns = {};
      __webpack_require__.r(ns);
      __webpack_require__.d(ns, { a: function () { return a; } });
      var a = 1;
      function run() { return [ext.go(), ns.a]; }
    },
    200: function(module, exports, __webpack_require__) {
      "use strict";
      var p = __webpack_require__(100);
      exports.out = function () { return p.run(); };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        assert!(
            interop_warnings(&output).is_empty(),
            "{:#?}",
            output.warnings
        );
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("export { run }"), "{provider}");
        assert!(provider.contains("require(999)"), "{provider}");
        let reader = module_named(&output.modules, "module-200.js");
        assert!(
            reader.contains("import { run } from \"./module-100.js\""),
            "{reader}"
        );
    }
}

#[test]
fn a_whole_require_of_a_provider_the_input_wrote_as_esm_reads_its_namespace() {
    // `require` of an ES module returns its namespace, where `default` is
    // one property beside the named exports (hypothetical).
    let modules = unpack_named(&[
        (
            "esm.js",
            r#"export const f = () => 1;
export default function D() { return 0; }"#,
        ),
        (
            "consumer.js",
            r#"var p = require("./esm.js");
exports.run = function () { return [p.f(), p.default()]; };"#,
        ),
    ]);
    let consumer = module_named(&modules, "consumer.js");
    assert!(
        consumer.contains(r#"import p, { f } from "./esm.js";"#)
            && consumer.contains("f(),")
            && consumer.contains("p()"),
        "{consumer}"
    );
    assert_valid_module_graph(&modules);
}

#[test]
fn a_write_through_a_passthrough_keeps_the_module_it_reaches_commonjs() {
    // Module 120 passes module 100 through; the consumer writes to it
    // through module 120, while module 410 reads module 100 directly
    // (hypothetical). The write lands on module 100's `exports` object, so
    // module 100 stays CommonJS for both.
    let modules = r#"
    100: function(module, exports) {
      exports.f = function () { return 1; };
    },
    120: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(100);
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var p = __webpack_require__(120);
      p.f = function () { return 2; };
      exports.run = function () { return [p.f(), __webpack_require__(410).go()]; };
    },
    410: function(module, exports, __webpack_require__) {
      "use strict";
      var r = __webpack_require__(100);
      exports.go = function () { return r.f(); };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("exports.f = "), "{provider}");
        assert!(!provider.contains("export "), "{provider}");
        let reader = module_named(&output.modules, "module-410.js");
        assert!(
            reader.contains(r#"import module100 from "./module-100.js";"#)
                && reader.contains("module100.f()"),
            "{reader}"
        );
    }
}

#[test]
fn a_write_through_a_passthrough_lands_on_a_whole_value_default() {
    // Module 130 passes module 110, whose only export is
    // `module.exports = {}`, through; the consumer writes to that object
    // through module 130 (hypothetical). Module 110 still becomes
    // `export default {}`: the write lands on that value.
    let modules = r#"
    110: function(module) {
      module.exports = {};
    },
    130: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(110);
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      __webpack_require__(130).k = 1;
      var s = __webpack_require__(110);
      exports.run = function () { return s.k; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-110.js");
        assert!(provider.contains("export default {}"), "{provider}");
        let pass = module_named(&output.modules, "module-130.js");
        assert!(
            pass.contains(r#"module.exports = require("./module-110.js").default;"#),
            "{pass}"
        );
    }
}

#[test]
fn a_require_of_a_passthrough_reads_the_module_behind_it() {
    // Module 120 is a package entry that passes its build through,
    // `module.exports = require("./cjs/x.production.js")`, as react-is and
    // use-sync-external-store ship it (wild-observed). The consumer reads
    // the build's named exports through it, as a binding, a member, and a
    // destructure.
    let modules = r#"
    100: function(module, exports) {
      exports.f = function () { return 1; };
      exports.g = 2;
    },
    120: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(100);
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var p = __webpack_require__(120);
      var h = __webpack_require__(120).g;
      var { f: d } = __webpack_require__(120);
      exports.run = function () { return [p.f(), p.g, h, d()]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains(r#"import { f, g } from "./module-100.js";"#),
            "{consumer}"
        );
        assert!(!consumer.contains("./module-120.js"), "{consumer}");
        // The passthrough itself stays CommonJS.
        let pass = module_named(&output.modules, "module-120.js");
        assert_eq!(
            pass.trim(),
            r#"module.exports = require("./module-100.js");"#
        );
    }
}

#[test]
fn a_require_of_a_passthrough_of_a_whole_value_reads_its_default() {
    // Module 120 passes a function with an attached property through
    // (hypothetical): the consumer's member read goes through the default
    // import of the function's module.
    let modules = r#"
    110: function(module) {
      function s(x) { return x; }
      s.version = "1";
      module.exports = s;
    },
    120: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(110);
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var p = __webpack_require__(120);
      var v = __webpack_require__(120).version;
      exports.run = function () { return [p(1), p.version, v]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains(r#"import module110 from "./module-110.js";"#)
                && consumer.contains("module110.version;")
                && consumer.contains("module110(1)"),
            "{consumer}"
        );
        assert!(!consumer.contains("./module-120.js"), "{consumer}");
    }
}

#[test]
fn a_require_of_a_passthrough_chain_reads_the_module_at_its_end() {
    // Module 120 passes 130 through, which passes 100 through
    // (hypothetical).
    let modules = r#"
    100: function(module, exports) {
      exports.f = function () { return 1; };
    },
    120: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(130);
    },
    130: function(module, exports, __webpack_require__) {
      "use strict";
      module.exports = __webpack_require__(100);
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var p = __webpack_require__(120);
      exports.run = function () { return p.f(); };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains(r#"import { f } from "./module-100.js";"#)
                && consumer.contains("return f();"),
            "{consumer}"
        );
        for pass in ["module-120.js", "module-130.js"] {
            let pass = module_named(&output.modules, pass);
            assert!(pass.contains("module.exports = require("), "{pass}");
        }
    }
}

#[test]
fn an_interop_read_through_a_passthrough_reads_the_marked_module_behind_it() {
    // Module 120 passes 100, marked `__esModule`, through; the consumer
    // reads it only through a default interop helper (hypothetical).
    let modules = r#"
    100: function(module, exports) {
      "use strict";
      Object.defineProperty(exports, "__esModule", { value: true });
      exports.default = function D() { return 0; };
      exports.f = function () { return 1; };
    },
    120: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(100);
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      function i(e) { return e && e.__esModule ? e : { default: e }; }
      var p = i(__webpack_require__(120));
      exports.run = function () { return p.default(); };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains(r#"import module100 from "./module-100.js";"#)
                && consumer.contains("return module100();"),
            "{consumer}"
        );
    }
}

#[test]
fn a_require_of_a_passthrough_of_an_es_module_input_reads_its_namespace() {
    // `pass.js` passes `esm.js`, which the input wrote as ESM, through
    // (hypothetical).
    let modules = unpack_named(&[
        (
            "esm.js",
            r#"export const f = () => 1;
export default function D() { return 0; }"#,
        ),
        ("pass.js", r#"module.exports = require("./esm.js");"#),
        (
            "consumer.js",
            r#"var p = require("./pass.js");
exports.run = function () { return [p.f(), p.default()]; };"#,
        ),
    ]);
    let consumer = module_named(&modules, "consumer.js");
    assert!(
        consumer.contains(r#"import p, { f } from "./esm.js";"#)
            && consumer.contains("f(),")
            && consumer.contains("p()"),
        "{consumer}"
    );
    assert_eq!(
        module_named(&modules, "pass.js").trim(),
        r#"module.exports = require("./esm.js");"#
    );
    assert_valid_module_graph(&modules);
}

#[test]
fn a_write_to_module_exports_holding_a_required_value_keeps_that_module_commonjs() {
    // Modules 120 and 130 pass module 100 on and add a property to it, one
    // through `module.exports`, one through an alias (hypothetical). The
    // property lands on module 100's `exports` object.
    let modules = r#"
    100: function(module, exports) {
      exports.f = function () { return 1; };
    },
    120: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(100);
      module.exports.extra = 3;
    },
    130: function(module, exports, __webpack_require__) {
      var t = module.exports = __webpack_require__(100);
      t.more = 4;
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var p = __webpack_require__(120);
      var q = __webpack_require__(130);
      var r = __webpack_require__(100);
      exports.run = function () { return [p.f(), p.extra, q.more, r.extra]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("exports.f = "), "{provider}");
        assert!(!provider.contains("export "), "{provider}");
    }
}

#[test]
fn a_write_through_a_conditional_passthrough_keeps_both_targets_commonjs() {
    // Module 120 returns module 100 or 101, chosen at run time; the
    // consumer writes through it (hypothetical). Either may take the write.
    let modules = r#"
    100: function(module, exports) {
      exports.f = function () { return 1; };
    },
    101: function(module, exports) {
      exports.f = function () { return 2; };
    },
    120: function(module, exports, __webpack_require__) {
      "use strict";
      if (globalThis.PROD) module.exports = __webpack_require__(100);
      else module.exports = __webpack_require__(101);
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var p = __webpack_require__(120);
      p.f = function () { return 3; };
      exports.run = function () { return p.f(); };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        for name in ["module-100.js", "module-101.js"] {
            let provider = module_named(&output.modules, name);
            assert!(provider.contains("exports.f = "), "{provider}");
            assert!(!provider.contains("export "), "{provider}");
        }
        // No alias: the consumer still requires module 120.
        assert!(
            consumer_of(&output).contains("./module-120.js"),
            "{}",
            consumer_of(&output)
        );
    }
}

#[test]
fn a_provider_method_reading_its_own_exports_reads_the_default_binding() {
    // The late ESM recovery once took the residual `module.exports.alpha`
    // for export storage and read an empty `var alpha` instead.
    let modules = r#"
    100: function(module) {
      module.exports = {
        alpha: function (n) { return n * 2; },
        beta: function (n) { return module.exports.alpha(n) + 1; }
      };
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var p = __webpack_require__(100);
      exports.run = function () { return p.beta(1); };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("export default _default;"), "{provider}");
        assert!(
            provider.contains("return _default.alpha(n) + 1;"),
            "{provider}"
        );
        assert!(!provider.contains("var alpha"), "{provider}");
        assert!(!provider.contains("module.exports"), "{provider}");
    }
}

#[test]
fn a_member_read_of_a_provider_that_reads_its_own_value_reads_its_default_import() {
    // Each provider's `require` returns the value of its one
    // `module.exports = v`, though it reads that value itself, calls a
    // direct eval, or marks the `exports` object the assignment orphans.
    let modules = r#"
    100: function(module) {
      module.exports = {
        alpha: function () { return module.exports.beta(); },
        beta: function () { return 2; }
      };
    },
    110: function(module) {
      module.exports = makeStore();
      function makeStore() { return { size: 3 }; }
      globalThis.syntheticStore = module.exports;
    },
    120: function(module) {
      module.exports = makeStore();
      function makeStore() { return { size: 3 }; }
      eval("var probe = 1");
    },
    130: function(module) {
      module.exports = makeStore();
      function makeStore() { return { size: 3 }; }
      eval(globalThis.syntheticCode);
    },
    140: function(module, exports) {
      "use strict";
      Object.defineProperty(exports, "__esModule", { value: true });
      module.exports = makeStore();
      function makeStore() { return { size: 3 }; }
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var alpha = __webpack_require__(100).alpha;
      var read = __webpack_require__(110).size;
      var literal = __webpack_require__(120).size;
      var unknown = __webpack_require__(130).size;
      var marked = __webpack_require__(140).size;
      exports.run = function () { return [alpha(), read, literal, unknown, marked]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        assert!(
            interop_warnings(&output).is_empty(),
            "{:#?}",
            output.warnings
        );
        let consumer = consumer_of(&output);
        assert!(!consumer.contains("import {"), "{consumer}");
        for (local, id) in [
            ("_alpha", "100"),
            ("_read", "110"),
            ("_literal", "120"),
            ("_unknown", "130"),
            ("_marked", "140"),
        ] {
            assert!(
                consumer.contains(&format!("import {local} from \"./module-{id}.js\"")),
                "{consumer}"
            );
        }
    }
}

#[test]
fn a_name_a_whole_value_provider_adds_stays_a_named_import() {
    // `UnEsm` exports `beta` by name, so its read stays a named import;
    // every other member is read through the default import, which carries
    // `beta` as well.
    let modules = r#"
    100: function(module) {
      module.exports = makeValue(), module.exports.beta = { gamma: 2 };
      function makeValue() { return { alpha: function () { return 1; } }; }
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var alpha = __webpack_require__(100).alpha, beta = __webpack_require__(100).beta;
      exports.run = function () { return [alpha(), beta]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("export default"), "{provider}");
        assert!(provider.contains("export const beta"), "{provider}");
        // The default carries `beta` too, as the required value did.
        assert!(provider.contains(".beta = {"), "{provider}");
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains("import _alpha, { beta } from \"./module-100.js\""),
            "{consumer}"
        );
        assert!(
            consumer.contains("const alpha = _alpha.alpha;"),
            "{consumer}"
        );
    }
}

#[test]
fn a_member_read_of_a_required_member_provider_reads_its_default_import() {
    // Module 200's value is a member of whole-value 100, and 300's a member
    // of 200: each ends `export default` of an import's member. 210's value
    // is a member of 110, which has named exports; it stays CommonJS. Each
    // provider's default import holds its value, so the consumer reads
    // `alpha` there rather than importing a name none of them exports.
    let modules = r#"
    100: function(module) {
      module.exports = { first: { second: { alpha: 1 } } };
    },
    110: function(module, exports) {
      exports.first = { alpha: 2 };
    },
    200: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(100).first;
    },
    210: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(110).first;
    },
    300: function(module, exports, __webpack_require__) {
      module.exports = __webpack_require__(200).second;
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var alpha = __webpack_require__(300).alpha;
      var { second } = __webpack_require__(200);
      var beta = __webpack_require__(210).alpha;
      exports.run = function () { return [alpha, second, beta]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        for name in ["module-200.js", "module-300.js"] {
            let provider = module_named(&output.modules, name);
            assert!(provider.contains("export default"), "{provider}");
        }
        let provider = module_named(&output.modules, "module-210.js");
        assert!(provider.contains("module.exports = "), "{provider}");
        let consumer = consumer_of(&output);
        assert!(!consumer.contains("import {"), "{consumer}");
        assert!(!consumer.contains("require("), "{consumer}");
        for source in ["200", "210", "300"] {
            assert!(
                consumer.contains(&format!("from \"./module-{source}.js\";")),
                "{consumer}"
            );
        }
    }
}

#[test]
fn a_default_read_of_an_unmarked_whole_value_reads_its_member() {
    // CommonJS read `v.default`: 5 from module 100, `undefined` from 110.
    // An interop helper's `.default` still reads the default import itself.
    let modules = r#"
    100: function(module) {
      module.exports = { alpha: 1, default: 5 };
    },
    110: function(module) {
      module.exports = { alpha: 2 };
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      function _interopRequireDefault(e) { return e && e.__esModule ? e : { default: e }; }
      var first = __webpack_require__(100).default;
      var second = __webpack_require__(110).default;
      var third = _interopRequireDefault(__webpack_require__(110)).default;
      exports.run = function () { return [first, typeof second, third.alpha]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = consumer_of(&output);
        for present in [
            "import _first from \"./module-100.js\";",
            "import _second from \"./module-110.js\";",
            "const first = _first.default;",
            "const second = _second.default;",
            "_second.alpha",
        ] {
            assert!(
                consumer.contains(present),
                "missing `{present}`:
{consumer}"
            );
        }
    }
}

#[test]
fn a_getter_of_a_whole_value_member_keeps_the_getter() {
    // Module 200's getter reads `alpha` of whole-value 100, which exports
    // only its default: `export { alpha } from` would not link, and a
    // member of the default import has no live ES form, so 200 stays
    // CommonJS with its getter. 210's getter reads `beta`, a name 110 adds
    // and exports by name, so it stays a re-export.
    let modules = r#"
    100: function(module) {
      module.exports = { alpha: 1 };
    },
    110: function(module) {
      module.exports = { alpha: 1 };
      module.exports.beta = 2;
    },
    200: function(module, exports, __webpack_require__) {
      "use strict";
      var a = __webpack_require__(100);
      Object.defineProperty(exports, "alpha", { enumerable: true, get: function () { return a.alpha; } });
    },
    210: function(module, exports, __webpack_require__) {
      "use strict";
      var a = __webpack_require__(110);
      Object.defineProperty(exports, "beta", { enumerable: true, get: function () { return a.beta; } });
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var alpha = __webpack_require__(200).alpha;
      var beta = __webpack_require__(210).beta;
      exports.run = function () { return [alpha, beta]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let getter = module_named(&output.modules, "module-200.js");
        assert!(
            getter.contains("Object.defineProperty(exports, \"alpha\""),
            "{getter}"
        );
        assert!(getter.contains(".alpha;"), "{getter}");
        assert!(!getter.contains("export "), "{getter}");
        let reexport = module_named(&output.modules, "module-210.js");
        assert!(
            reexport.contains("export { beta } from \"./module-110.js\";"),
            "{reexport}"
        );
    }
}

#[test]
fn a_callable_whole_value_reads_itself_through_its_binding() {
    // A function or class value that reads `module.exports` in its own
    // body reads the value: the binding of its default export, not an
    // export storage local nothing writes.
    let modules = r#"
    100: function(module) {
      module.exports = function first(a, b) { return module.exports.length; };
    },
    110: function(module) {
      module.exports = class Second { static make() { return module.exports.name; } };
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var f = __webpack_require__(100);
      var S = __webpack_require__(110);
      exports.run = function () { return [f(), S.make()]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        for (name, read) in [("module-100.js", ".length;"), ("module-110.js", ".name;")] {
            let provider = module_named(&output.modules, name);
            assert!(provider.contains("export default _default;"), "{provider}");
            assert!(
                provider.contains(&format!("return _default{read}")),
                "{provider}"
            );
            assert!(!provider.contains("let "), "{provider}");
            assert!(!provider.contains("module.exports"), "{provider}");
        }
    }
}

#[test]
fn a_default_property_of_a_whole_value_reads_through_its_default_import() {
    // Each provider assigns its value and then a `default` property on it,
    // with no `__esModule` mark: `require` returns the value, so names and
    // `.default` read members of the default import, while an interop
    // helper's `.default` and webpack's `require.n` read the value itself.
    let modules = r#"
    100: function(module) {
      module.exports = { alpha: 1 };
      module.exports.default = { alpha: 2 };
    },
    110: function(module) {
      function first() { return 1; }
      first.beta = 2;
      module.exports = first;
      module.exports.default = first;
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      function _interopRequireDefault(e) { return e && e.__esModule ? e : { default: e }; }
      var { alpha } = __webpack_require__(100);
      var second = __webpack_require__(100).default;
      var third = _interopRequireDefault(__webpack_require__(100)).default;
      var o = __webpack_require__(110), n = __webpack_require__.n(o);
      var beta = __webpack_require__(110).beta;
      var fourth = __webpack_require__(110).default;
      exports.run = function () { return [alpha, second.alpha, third.alpha, n()(), beta, fourth()]; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-100.js");
        assert!(provider.contains("export default _default;"), "{provider}");
        assert!(provider.contains("_default.default = {"), "{provider}");
        let provider = module_named(&output.modules, "module-110.js");
        assert!(provider.contains("export default first;"), "{provider}");
        assert!(provider.contains("first.default = first;"), "{provider}");
        let consumer = consumer_of(&output);
        assert!(!consumer.contains("import {"), "{consumer}");
        assert!(!consumer.contains("require("), "{consumer}");
        for present in [
            "import _alpha from \"./module-100.js\";",
            "const { alpha } = _alpha;",
            "const second = _alpha.default;",
            "_alpha.alpha",
        ] {
            assert!(
                consumer.contains(present),
                "missing `{present}`:
{consumer}"
            );
        }
    }
}

#[test]
fn a_consumer_with_a_direct_eval_reads_a_whole_value_through_its_default_import() {
    // The rest of `UnEsm` makes the consumer's requires imports under the
    // eval too, so the member read takes the default import rather than a
    // named one the provider does not export.
    let modules = r#"
    100: function(module) {
      module.exports = new function () { this.x = 1; };
    },
    400: function(module, exports, __webpack_require__) {
      "use strict";
      var { x } = __webpack_require__(100);
      eval(globalThis.syntheticCode);
      exports.run = function () { return x; };
    }"#;
    let source = helper_provider_bundle(modules);
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let consumer = consumer_of(&output);
        assert!(
            consumer.contains("import _x from \"./module-100.js\""),
            "{consumer}"
        );
        assert!(consumer.contains("{ x } = _x;"), "{consumer}");
    }
}

#[test]
fn webpack5_multi_file_links_an_esm_chunk_to_its_entry() {
    let entry = r#"
(() => {
  var __webpack_modules__ = ({
    10: function(module, exports, __webpack_require__) {
      module.exports = "entry";
    }
  });
  var __webpack_module_cache__ = {};
  function __webpack_require__(id) {
    var cached = __webpack_module_cache__[id];
    if (cached !== undefined) return cached.exports;
    var module = __webpack_module_cache__[id] = { exports: {} };
    __webpack_modules__[id](module, module.exports, __webpack_require__);
    return module.exports;
  }
  __webpack_require__.e = function(id) { return Promise.resolve(id); };
  __webpack_require__.t = function(value) { return value; };
  (() => {
    __webpack_require__.e(529).then(__webpack_require__.t.bind(__webpack_require__, 529, 19));
  })();
})();
"#;
    let chunk = "export const __webpack_esm_ids__=[529];export const __webpack_esm_modules__={529(e,t){t.answer=42}};";

    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "entry.js".to_string(),
                source: entry.to_string(),
            },
            UnpackInput {
                filename: "529.bundle.js".to_string(),
                source: chunk.to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("entry and ESM chunk should unpack together");

    assert!(
        !output.has_errors(),
        "unexpected warnings: {:?}",
        output.warnings
    );
    let entry = output
        .modules
        .iter()
        .find(|(name, _)| name == "entry.js")
        .map(|(_, code)| code)
        .expect("entry.js should exist");
    assert!(
        entry.contains("./module-529.js"),
        "entry should reference the ESM chunk's module:\n{entry}"
    );
}

/// producer @babel/core@7.28.5 with @babel/plugin-transform-modules-commonjs
/// @7.28.6, bundled by webpack@5.111 (mode production, no minimizer): an ES
/// module consumer reads a CommonJS provider through a namespace import,
/// and the provider's whole value is one object.
const BABEL_WILDCARD_HELPER: &str = r#"function _interopRequireWildcard(e, t) { if ("function" == typeof WeakMap) var r = new WeakMap(), n = new WeakMap(); return (_interopRequireWildcard = function (e, t) { if (!t && e && e.__esModule) return e; var o, i, f = { __proto__: null, default: e }; if (null === e || "object" != typeof e && "function" != typeof e) return f; if (o = t ? n : r) { if (o.has(e)) return o.get(e); o.set(e, f); } for (const t in e) "default" !== t && {}.hasOwnProperty.call(e, t) && ((i = (o = Object.defineProperty) && Object.getOwnPropertyDescriptor(e, t)) && (i.get || i.set) ? o(f, t, i) : f[t] = e[t]); return f; })(e, t); }"#;

fn wildcard_consumer_bundle(provider: &str, run_body: &str) -> String {
    helper_provider_bundle(&format!(
        r#"    200: function(module, exports) {{
{provider}
    }},
    400: function(module, exports, __webpack_require__) {{
      "use strict";
      Object.defineProperty(exports, "__esModule", {{ value: true }});
      exports.run = run;
      var lib = _interopRequireWildcard(__webpack_require__(200));
      {BABEL_WILDCARD_HELPER}
      function run() {{ {run_body} }}
    }}"#
    ))
}

const WHOLE_OBJECT_PROVIDER: &str = r#"      const tag = "provider";
      module.exports = { tag, describe(x) { return x + " via " + tag; } };"#;

#[test]
fn a_wildcard_of_a_whole_value_provider_reads_its_default_import() {
    let source = wildcard_consumer_bundle(
        WHOLE_OBJECT_PROVIDER,
        r#"return lib.describe("x") + " " + typeof lib.default + " " + lib.default.tag;"#,
    );
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-200.js");
        assert!(provider.contains("export default {"), "{provider}");
        let consumer = module_named(&output.modules, "module-400.js");
        assert!(
            consumer.contains("import lib from \"./module-200.js\""),
            "{consumer}"
        );
        assert!(consumer.contains("lib.describe(\"x\")"), "{consumer}");
        assert!(consumer.contains("typeof lib}"), "{consumer}");
        assert!(consumer.contains("lib.tag"), "{consumer}");
        assert!(!consumer.contains(".default"), "{consumer}");
    }
}

#[test]
fn a_wildcard_copy_that_escapes_keeps_its_namespace_import() {
    // `Object.keys` sees the copy's `default` key, which the provider's
    // value does not have.
    let source = wildcard_consumer_bundle(
        WHOLE_OBJECT_PROVIDER,
        r#"return Object.keys(lib).join(",") + " " + lib.default.tag;"#,
    );
    let output = unpack_one(&source, false);
    let consumer = module_named(&output.modules, "module-400.js");
    assert!(
        consumer.contains("import * as lib from \"./module-200.js\""),
        "{consumer}"
    );
}

#[test]
fn a_written_wildcard_copy_keeps_its_namespace_import() {
    // The write keeps the provider CommonJS, so it never becomes a
    // default-only module.
    let source = wildcard_consumer_bundle(
        WHOLE_OBJECT_PROVIDER,
        r#"lib.tag = "changed"; return lib.default.tag;"#,
    );
    let output = unpack_one(&source, false);
    let consumer = module_named(&output.modules, "module-400.js");
    assert!(!consumer.contains("import lib from"), "{consumer}");
}

#[test]
fn a_wildcard_of_a_provider_with_named_exports_keeps_its_namespace_import() {
    let source = wildcard_consumer_bundle(
        r#"      exports.tag = "provider";
      exports.describe = function(x) { return x + " via " + exports.tag; };"#,
        r#"return lib.describe("x") + " " + lib.tag;"#,
    );
    let output = unpack_one(&source, false);
    assert_valid_module_graph(&output.modules);
    let consumer = module_named(&output.modules, "module-400.js");
    assert!(!consumer.contains("import lib from"), "{consumer}");
}

#[test]
fn a_wildcard_of_a_marked_whole_value_provider_keeps_its_namespace_import() {
    // The wildcard helper returns a marked value as is, so `lib.default`
    // reads the value's own `default`, not the value.
    let source = wildcard_consumer_bundle(
        r#"      module.exports = { __esModule: true, tag: "provider", default: "own default" };"#,
        r#"return lib.default + " " + lib.tag;"#,
    );
    let output = unpack_one(&source, false);
    let consumer = module_named(&output.modules, "module-400.js");
    assert!(!consumer.contains("import lib from"), "{consumer}");
}

const NAMED_EXPORTS_PROVIDER: &str = r#"      exports.tag = "provider";
      exports.describe = function(x) { return x + " via " + exports.tag; };"#;

#[test]
fn a_wildcard_default_of_a_named_exports_provider_reads_its_namespace() {
    // The helper's copy had `default` set to the `exports` object, which
    // became the provider's named exports: `lib.default` is the namespace.
    let source = wildcard_consumer_bundle(
        NAMED_EXPORTS_PROVIDER,
        r#"return lib.default.describe("x") + " " + lib.default.tag + " " + lib.tag;"#,
    );
    for emit_source_map in [false, true] {
        let output = unpack_one(&source, emit_source_map);
        assert_valid_module_graph(&output.modules);
        let provider = module_named(&output.modules, "module-200.js");
        assert!(provider.contains("export const tag"), "{provider}");
        let consumer = module_named(&output.modules, "module-400.js");
        assert!(!consumer.contains(".default"), "{consumer}");
        assert!(!consumer.contains("import lib from"), "{consumer}");
        assert!(consumer.contains("describe(\"x\")"), "{consumer}");
    }
}

#[test]
fn a_wildcard_default_of_a_named_exports_provider_passed_on_reads_its_namespace() {
    let source = wildcard_consumer_bundle(
        NAMED_EXPORTS_PROVIDER,
        r#"return Object.keys(lib.default).join(",");"#,
    );
    let output = unpack_one(&source, false);
    assert_valid_module_graph(&output.modules);
    let consumer = module_named(&output.modules, "module-400.js");
    assert!(
        consumer.contains("import * as lib from \"./module-200.js\""),
        "{consumer}"
    );
    assert!(consumer.contains("Object.keys(lib)"), "{consumer}");
    assert!(!consumer.contains(".default"), "{consumer}");
}

#[test]
fn a_wildcard_default_written_through_keeps_its_provider_commonjs() {
    // A write through the copy's `default` lands on the `exports` object,
    // which no ES module has: the provider stays CommonJS, and the
    // consumer's reads stay as they were.
    let source = wildcard_consumer_bundle(
        NAMED_EXPORTS_PROVIDER,
        r#"lib.default.extra = 1; return lib.tag;"#,
    );
    let output = unpack_one(&source, false);
    assert_valid_module_graph(&output.modules);
    let provider = module_named(&output.modules, "module-200.js");
    assert!(provider.contains("exports.tag ="), "{provider}");
    assert!(!provider.contains("export const"), "{provider}");
    let consumer = module_named(&output.modules, "module-400.js");
    assert!(consumer.contains("lib.default.extra"), "{consumer}");
}

#[test]
fn a_wildcard_default_written_through_on_a_marked_provider_converts_it() {
    // A marked provider's `default` is its own export, an object the
    // write may change from outside an ES module too.
    let source = wildcard_consumer_bundle(
        r#"      Object.defineProperty(exports, "__esModule", { value: true });
      exports.default = { tag: "provider" };
      exports.extra = 1;"#,
        r#"lib.default.flag = 1; return lib.default.tag + lib.extra;"#,
    );
    let output = unpack_one(&source, false);
    assert_valid_module_graph(&output.modules);
    let provider = module_named(&output.modules, "module-200.js");
    assert!(provider.contains("export default"), "{provider}");
}

#[test]
fn a_wildcard_copy_of_a_named_exports_provider_used_whole_reads_its_namespace() {
    // `Object.keys(lib)` sees the namespace in place of the copy, as for
    // any namespace import; `lib.default` still becomes the namespace.
    let source = wildcard_consumer_bundle(
        NAMED_EXPORTS_PROVIDER,
        r#"return Object.keys(lib).join(",") + " " + lib.default.tag;"#,
    );
    let output = unpack_one(&source, false);
    assert_valid_module_graph(&output.modules);
    let consumer = module_named(&output.modules, "module-400.js");
    assert!(consumer.contains("Object.keys(lib)"), "{consumer}");
    assert!(consumer.contains("lib.tag"), "{consumer}");
    assert!(!consumer.contains(".default"), "{consumer}");
}

const ESBUILD_ASYNC_HELPER: &str = r#"var __async = (__this, __arguments, generator) => {
  return new Promise((resolve, reject) => {
    var fulfilled = (value) => {
      try {
        step(generator.next(value));
      } catch (e) {
        reject(e);
      }
    };
    var rejected = (value) => {
      try {
        step(generator.throw(value));
      } catch (e) {
        reject(e);
      }
    };
    var step = (x) => x.done ? resolve(x.value) : Promise.resolve(x.value).then(fulfilled, rejected);
    step((generator = generator.apply(__this, __arguments)).next());
  });
};
"#;

fn unpack_esbuild_async_split(shared: String, consumer: &str) -> Vec<(String, String)> {
    unpack_files(
        vec![
            UnpackInput {
                filename: "entry-alpha.js".to_string(),
                source: consumer.to_string(),
            },
            UnpackInput {
                filename: "chunk-shared.js".to_string(),
                source: shared,
            },
        ],
        DecompileOptions::default(),
    )
    .expect("esbuild split output should unpack")
    .modules
}

fn module_code<'a>(modules: &'a [(String, String)], name: &str) -> &'a str {
    modules
        .iter()
        .find(|(filename, _)| filename == name)
        .map(|(_, code)| code.as_str())
        .unwrap_or_else(|| panic!("missing {name}: {modules:?}"))
}

#[test]
fn esbuild_async_helper_imported_from_a_shared_chunk_recovers_async() {
    // esbuild's code splitting puts `__async` in a shared chunk that each entry
    // imports by name, so the helper is never in the caller's module.
    let shared = format!("{ESBUILD_ASYNC_HELPER}export {{ __async }};\n");
    let consumer = r#"import { __async } from "./chunk-shared.js";
function loadStatus(url) {
  return __async(this, null, function* () {
    const response = yield fetch(url);
    return response.status;
  });
}
export { loadStatus };
"#;
    let modules = unpack_esbuild_async_split(shared, consumer);
    let entry = module_code(&modules, "entry-alpha.js");
    assert!(
        entry.contains("async function loadStatus(url)")
            && entry.contains("await fetch(url)")
            && !entry.contains("__async"),
        "{entry}"
    );
    assert_valid_module_graph(&modules);
}

#[test]
fn esbuild_async_helper_under_a_minified_export_name_recovers_async() {
    let shared = format!(
        "{}export {{ o as a }};\n",
        ESBUILD_ASYNC_HELPER.replace("var __async =", "var o =")
    );
    let consumer = r#"import { a as t } from "./chunk-shared.js";
import { other } from "./chunk-shared.js";
function loadStatus(url) {
  return t(this, null, function* () {
    return (yield fetch(url)).status;
  });
}
export { loadStatus };
"#;
    let shared = format!("{shared}export const other = 1;\n");
    let modules = unpack_esbuild_async_split(shared, consumer);
    let entry = module_code(&modules, "entry-alpha.js");
    assert!(
        entry.contains("async function loadStatus(url)") && !entry.contains("t(this"),
        "{entry}"
    );
    // the provider is still imported where it was
    assert!(entry.contains("./chunk-shared.js"), "{entry}");
    assert_valid_module_graph(&modules);
}

#[test]
fn reassigned_esbuild_async_export_is_not_a_helper() {
    // The exported binding is replaced after its declaration, so its shape
    // proves nothing about the value callers receive.
    let shared = format!(
        "{ESBUILD_ASYNC_HELPER}globalThis.swap = () => {{ __async = (a, b, g) => g; }};\nexport {{ __async }};\n"
    );
    let consumer = r#"import { __async } from "./chunk-shared.js";
function loadStatus(url) {
  return __async(this, null, function* () {
    return (yield fetch(url)).status;
  });
}
export { loadStatus };
"#;
    let modules = unpack_esbuild_async_split(shared, consumer);
    let entry = module_code(&modules, "entry-alpha.js");
    assert!(entry.contains("__async(this, null, function*"), "{entry}");
}

const ESBUILD_OBJECT_HELPERS: &str = r#"var __defProp = Object.defineProperty;
var __defProps = Object.defineProperties;
var __getOwnPropDescs = Object.getOwnPropertyDescriptors;
var __getOwnPropSymbols = Object.getOwnPropertySymbols;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __propIsEnum = Object.prototype.propertyIsEnumerable;
var __defNormalProp = (obj, key, value) => key in obj ? __defProp(obj, key, { enumerable: true, configurable: true, writable: true, value }) : obj[key] = value;
var __spreadValues = (a, b) => {
  for (var prop in b || (b = {}))
    if (__hasOwnProp.call(b, prop))
      __defNormalProp(a, prop, b[prop]);
  if (__getOwnPropSymbols)
    for (var prop of __getOwnPropSymbols(b)) {
      if (__propIsEnum.call(b, prop))
        __defNormalProp(a, prop, b[prop]);
    }
  return a;
};
var __spreadProps = (a, b) => __defProps(a, __getOwnPropDescs(b));
var __objRest = (source, exclude) => {
  var target = {};
  for (var prop in source)
    if (__hasOwnProp.call(source, prop) && exclude.indexOf(prop) < 0)
      target[prop] = source[prop];
  if (source != null && __getOwnPropSymbols)
    for (var prop of __getOwnPropSymbols(source)) {
      if (exclude.indexOf(prop) < 0 && __propIsEnum.call(source, prop))
        target[prop] = source[prop];
    }
  return target;
};
"#;

// The same helpers as esbuild's minifier emits them: every helper and every
// `Object` builtin alias renamed.
const ESBUILD_MINIFIED_OBJECT_HELPERS: &str = r#"var u=Object.defineProperty,v=Object.defineProperties;var w=Object.getOwnPropertyDescriptors;var m=Object.getOwnPropertySymbols;var q=Object.prototype.hasOwnProperty,r=Object.prototype.propertyIsEnumerable;var p=(a,b,c)=>b in a?u(a,b,{enumerable:!0,configurable:!0,writable:!0,value:c}):a[b]=c,y=(a,b)=>{for(var c in b||(b={}))q.call(b,c)&&p(a,c,b[c]);if(m)for(var c of m(b))r.call(b,c)&&p(a,c,b[c]);return a},z=(a,b)=>v(a,w(b));var A=(a,b)=>{var c={};for(var d in a)q.call(a,d)&&b.indexOf(d)<0&&(c[d]=a[d]);if(a!=null&&m)for(var d of m(a))b.indexOf(d)<0&&r.call(a,d)&&(c[d]=a[d]);return c};
"#;

fn unpack_esm_files(files: &[(&str, &str)]) -> Vec<(String, String)> {
    unpack_files(
        files
            .iter()
            .map(|(filename, source)| UnpackInput {
                filename: filename.to_string(),
                source: source.to_string(),
            })
            .collect(),
        DecompileOptions::default(),
    )
    .expect("esbuild split output should unpack")
    .modules
}

const ESBUILD_OBJECT_HELPER_CONSUMER: &str = r#"import { __objRest, __spreadProps, __spreadValues } from "./chunk-shared.js";
function withoutId(record) {
  const _a = record, { id } = _a, rest = __objRest(_a, ["id"]);
  return __spreadProps(__spreadValues({}, rest), { kept: id });
}
export { withoutId };
"#;

#[test]
fn esbuild_object_helpers_imported_from_a_shared_chunk_recover_spread_and_rest() {
    let shared =
        format!("{ESBUILD_OBJECT_HELPERS}export {{ __spreadValues, __spreadProps, __objRest }};\n");
    let modules = unpack_esm_files(&[
        ("entry-alpha.js", ESBUILD_OBJECT_HELPER_CONSUMER),
        ("chunk-shared.js", &shared),
    ]);
    let entry = module_code(&modules, "entry-alpha.js");
    assert!(
        entry.contains("...rest") && entry.contains("kept"),
        "{entry}"
    );
    assert!(
        !entry.contains("__objRest")
            && !entry.contains("__spreadProps")
            && !entry.contains("__spreadValues"),
        "the consumed helper imports are dropped: {entry}"
    );
    assert!(entry.contains("./chunk-shared.js"), "{entry}");
    assert_valid_module_graph(&modules);
}

#[test]
fn esbuild_object_helpers_imported_with_a_url_query_recover_spread_and_rest() {
    let shared =
        format!("{ESBUILD_OBJECT_HELPERS}export {{ __spreadValues, __spreadProps, __objRest }};\n");
    let consumer =
        ESBUILD_OBJECT_HELPER_CONSUMER.replace("./chunk-shared.js", "./chunk-shared.js?v=1");
    let modules = unpack_esm_files(&[("entry-alpha.js", &consumer), ("chunk-shared.js", &shared)]);
    let entry = module_code(&modules, "entry-alpha.js");
    assert!(
        entry.contains("...rest") && !entry.contains("__spreadValues"),
        "{entry}"
    );
    assert!(entry.contains("\"./chunk-shared.js?v=1\""), "{entry}");
    assert_valid_module_graph(&modules);
}

#[test]
fn minified_esbuild_object_helpers_from_a_shared_chunk_recover_spread_and_rest() {
    // The helpers are recognized by the chunk's own `Object` aliases, which
    // the minifier renamed along with them.
    let shared = format!("{ESBUILD_MINIFIED_OBJECT_HELPERS}export{{y as a,z as b,A as c}};\n");
    let consumer = r#"import{a as e,b as r,c as a}from"./chunk-shared.js";function s(o){let t=o,{id:n}=t,f=a(t,["id"]);return r(e({},f),{kept:n})}export{s as withoutId};
"#;
    let modules = unpack_esm_files(&[("entry-alpha.js", consumer), ("chunk-shared.js", &shared)]);
    let entry = module_code(&modules, "entry-alpha.js");
    assert!(
        entry.contains("...rest") && entry.contains("kept"),
        "{entry}"
    );
    assert!(
        !entry.contains("({}, ") && !entry.contains("\"id\""),
        "{entry}"
    );
    assert_valid_module_graph(&modules);
}

#[test]
fn esbuild_object_helpers_relayed_through_another_module_recover_spread_and_rest() {
    // Unpack can split a shared chunk into modules; its public file then
    // only relays the helpers, and consumers still import them from it.
    let shared =
        format!("{ESBUILD_OBJECT_HELPERS}export {{ __spreadValues, __spreadProps, __objRest }};\n");
    let relay = r#"import { __spreadValues } from "./chunk-helpers.js";
export { __spreadValues };
export { __spreadProps, __objRest } from "./chunk-helpers.js";
"#;
    let modules = unpack_esm_files(&[
        ("entry-alpha.js", ESBUILD_OBJECT_HELPER_CONSUMER),
        ("chunk-shared.js", relay),
        ("chunk-helpers.js", &shared),
    ]);
    let entry = module_code(&modules, "entry-alpha.js");
    assert!(
        entry.contains("...rest") && !entry.contains("__spreadValues("),
        "{entry}"
    );
    assert_valid_module_graph(&modules);
}

#[test]
fn reassigned_minified_esbuild_spread_export_is_not_a_helper() {
    let shared = format!(
        "{ESBUILD_MINIFIED_OBJECT_HELPERS}globalThis.swap=()=>{{y=(a,b)=>b}};export{{y as a,z as b,A as c}};\n"
    );
    let consumer = r#"import{a as e}from"./chunk-shared.js";function s(o){return e({},o)}export{s as copy};
"#;
    let modules = unpack_esm_files(&[("entry-alpha.js", consumer), ("chunk-shared.js", &shared)]);
    let entry = module_code(&modules, "entry-alpha.js");
    assert!(entry.contains("({}, "), "{entry}");
}

#[test]
fn minified_esbuild_object_helpers_exported_in_place_recover_spread_and_rest() {
    // The scope-hoist split writes the bindings a piece shares as
    // `export var`, beside the `Object` aliases the helpers read.
    let shared = r#"var u=Object.defineProperty,v=Object.defineProperties;var w=Object.getOwnPropertyDescriptors;var m=Object.getOwnPropertySymbols;var q=Object.prototype.hasOwnProperty,r=Object.prototype.propertyIsEnumerable;var p=(a,b,c)=>b in a?u(a,b,{enumerable:!0,configurable:!0,writable:!0,value:c}):a[b]=c;export var y=(a,b)=>{for(var c in b||={})q.call(b,c)&&p(a,c,b[c]);if(m)for(var c of m(b))r.call(b,c)&&p(a,c,b[c]);return a};export var z=(a,b)=>v(a,w(b));export var A=(a,b)=>{var c={};for(var d in a)q.call(a,d)&&b.indexOf(d)<0&&(c[d]=a[d]);if(a!=null&&m)for(var d of m(a))b.indexOf(d)<0&&r.call(a,d)&&(c[d]=a[d]);return c};
"#;
    let consumer = r#"import{y as e,z as r,A as a}from"./chunk-shared.js";function s(o){let t=o,{id:n}=t,f=a(t,["id"]);return r(e({},f),{kept:n})}export{s as withoutId};
"#;
    let modules = unpack_esm_files(&[("entry-alpha.js", consumer), ("chunk-shared.js", shared)]);
    let entry = module_code(&modules, "entry-alpha.js");
    assert!(
        entry.contains("...rest") && entry.contains("kept"),
        "{entry}"
    );
    assert!(
        !entry.contains("({}, ") && !entry.contains("\"id\""),
        "{entry}"
    );
    assert_valid_module_graph(&modules);
}

// Webpack 5 runtime-id conditions (`__webpack_require__.j`) in a module that
// several entry runtimes share.

/// A webpack 5 entry runtime (CommonJS chunk loading) whose `.j` is
/// `runtime_id`. Its own table holds module 582, which the shared module
/// loads under a runtime condition.
fn runtime_with_id(runtime_id: &str, entry_id: &str) -> String {
    format!(
        r#"(()=>{{"use strict";var e={{{entry_id}(e,r,t){{var s=t(805);globalThis.sink=s.A}},582(e,r,t){{function n(e){{return"k:"+e}}t.d(r,{{K:()=>n}})}}}};const r={{}};function t(o){{const n=r[o];if(void 0!==n)return n.exports;const s=r[o]={{exports:{{}}}};return e[o](s,s.exports,t),s.exports}}t.m=e,t.x=()=>{{let e=t.O(void 0,[804],()=>t({entry_id}));return e=t.O(e),e}},(()=>{{const e=[];t.O=(r,o,n)=>{{if(!o){{for(var s=0;s<e.length;s++){{let[o,n]=e[s],u=!0;for(var i=0;i<o.length;i++)t.O.require(o[i])?o.splice(i--,1):u=!1;if(u){{e.splice(s--,1);const t=n();void 0!==t&&(r=t)}}}}return r}}e.push([o,n])}}}})(),t.d=(e,r)=>{{for(var o in r)t.o(r,o)&&!t.o(e,o)&&Object.defineProperty(e,o,{{enumerable:!0,get:r[o]}})}},t.f={{}},t.e=e=>{{const r=[];return t.f.require(e,r),Promise.all(r)}},t.u=e=>"shared.js",t.o=(e,r)=>Object.prototype.hasOwnProperty.call(e,r),t.j={runtime_id},(()=>{{const e={{{runtime_id}:1}};t.O.require=r=>e[r],t.f.require=(r,o)=>{{if(!e[r]){{const o=require("./"+t.u(r));e[r]||(r=>{{const o=r.modules,n=r.ids,s=r.runtime;for(var i in o)t.o(o,i)&&(t.m[i]=o[i]);s&&s(t);for(var u=0;u<n.length;u++)e[n[u]]=1;t.O()}})(o)}}}}}})(),(()=>{{const e=t.x;t.x=()=>(t.e(804),e())}})(),t.x()}})();"#
    )
}

/// A CommonJS webpack 5 chunk holding the shared module 805 with `body` as
/// its factory body (`r, i, a` = module, exports, require).
fn shared_chunk(body: &str) -> String {
    format!(r#""use strict";exports.ids=[804],exports.modules={{805(r,i,a){{{body}}}}};"#)
}

fn unpack_runtime_inputs(
    runtimes: &[(&str, &str)],
    shared_body: &str,
    emit_source_map: bool,
) -> wakaru_core::driver::test_support::UnpackOutput {
    let mut inputs = runtimes
        .iter()
        .enumerate()
        .map(|(index, (runtime_id, entry_id))| UnpackInput {
            filename: format!("entry{index}.js"),
            source: runtime_with_id(runtime_id, entry_id),
        })
        .collect::<Vec<_>>();
    inputs.push(UnpackInput {
        filename: "shared.js".into(),
        source: shared_chunk(shared_body),
    });
    unpack_files(
        inputs,
        DecompileOptions {
            emit_source_map,
            ..Default::default()
        },
    )
    .expect("unpack should succeed")
}

fn output_module<'a>(
    output: &'a wakaru_core::driver::test_support::UnpackOutput,
    name: &str,
) -> &'a str {
    &output
        .modules
        .iter()
        .find(|(filename, _)| filename == name)
        .unwrap_or_else(|| panic!("missing {name}: {:?}", output.modules))
        .1
}

fn runtime_id_warnings(output: &wakaru_core::driver::test_support::UnpackOutput) -> Vec<&str> {
    output
        .warnings
        .iter()
        .filter(|warning| warning.message.contains("runtime id `require.j`"))
        .map(|warning| warning.message.as_str())
        .collect()
}

const SHARED_23: &str = "if(23==a.j)var j=a(582);i.A=23==a.j?class{run(e){return j.K(e)}}:null";

#[test]
fn webpack5_runtime_id_conditions_fold_for_the_only_runtime() {
    for emit_source_map in [false, true] {
        let output = unpack_runtime_inputs(&[("23", "966")], SHARED_23, emit_source_map);
        let shared = output_module(&output, "module-805.js");
        assert!(
            shared.contains("import { K } from \"./module-582.js\""),
            "{shared}"
        );
        assert!(shared.contains("export class A"), "{shared}");
        assert!(!shared.contains("require.j"), "{shared}");
        assert!(!shared.contains("if ("), "{shared}");
        assert!(
            runtime_id_warnings(&output).is_empty(),
            "{:?}",
            output.warnings
        );
        assert_valid_module_graph(&output.modules);
    }
}

#[test]
fn webpack5_runtime_id_condition_no_runtime_takes_is_dropped() {
    let output = unpack_runtime_inputs(&[("695", "966")], SHARED_23, false);
    let shared = output_module(&output, "module-805.js");
    assert!(!shared.contains("module-582"), "{shared}");
    assert!(!shared.contains("class"), "{shared}");
    assert!(shared.contains("null"), "{shared}");
    assert!(shared.contains("export"), "{shared}");
    assert!(!shared.contains("require.j"), "{shared}");
    assert!(
        runtime_id_warnings(&output).is_empty(),
        "{:?}",
        output.warnings
    );
}

#[test]
fn webpack5_runtime_id_regex_with_nested_groups_folds() {
    let body = "if(/^(1(143|92)|2(341|723))$/.test(a.j))var j=a(582);i.A=!/^(1(143|92)|2(341|723))$/.test(a.j)?null:class{run(e){return j.K(e)}}";
    let output = unpack_runtime_inputs(&[("192", "966")], body, false);
    let shared = output_module(&output, "module-805.js");
    assert!(
        shared.contains("import { K } from \"./module-582.js\""),
        "{shared}"
    );
    assert!(shared.contains("export class A"), "{shared}");
    assert!(!shared.contains(".test("), "{shared}");

    // `1341` is no id of the pattern: the nested groups do not match it.
    let output = unpack_runtime_inputs(&[("1341", "966")], body, false);
    let shared = output_module(&output, "module-805.js");
    assert!(!shared.contains("module-582"), "{shared}");
    assert!(!shared.contains("class"), "{shared}");
    assert!(!shared.contains(".test("), "{shared}");
}

#[test]
fn webpack5_runtime_id_string_ids_follow_loose_and_strict_equality() {
    let body = r#"if("main"==a.j)var j=a(582);if("main"!==a.j)var k=a(582);i.A="main"===a.j?class{run(e){return j.K(e)}}:null"#;
    let output = unpack_runtime_inputs(&[(r#""main""#, "966")], body, false);
    let shared = output_module(&output, "module-805.js");
    assert!(shared.contains("export class A"), "{shared}");
    assert!(!shared.contains("require.j"), "{shared}");

    // `23 == "23"` is true, `23 === "23"` is false.
    let body = "if(23==a.j)var j=a(582);i.A=23===a.j?null:class{run(e){return j.K(e)}}";
    let output = unpack_runtime_inputs(&[(r#""23""#, "966")], body, false);
    let shared = output_module(&output, "module-805.js");
    assert!(
        shared.contains("import { K } from \"./module-582.js\""),
        "{shared}"
    );
    assert!(shared.contains("export class A"), "{shared}");
    assert!(!shared.contains("require.j"), "{shared}");
}

#[test]
fn webpack5_runtime_id_conditions_fold_when_two_runtimes_agree() {
    let body =
        "if(/^(23|695)$/.test(a.j))var j=a(582);i.A=17!=a.j?class{run(e){return j.K(e)}}:null";
    let output = unpack_runtime_inputs(&[("23", "966"), ("695", "967")], body, false);
    let shared = output_module(&output, "module-805.js");
    assert!(shared.contains("export class A"), "{shared}");
    assert!(!shared.contains("require.j"), "{shared}");
    assert!(!shared.contains("if ("), "{shared}");
    assert!(
        runtime_id_warnings(&output).is_empty(),
        "{:?}",
        output.warnings
    );
}

#[test]
fn webpack5_runtime_id_conditions_stay_when_runtimes_disagree() {
    let output = unpack_runtime_inputs(&[("23", "966"), ("695", "967")], SHARED_23, false);
    let shared = output_module(&output, "module-805.js");
    assert!(shared.contains("require.j == 23"), "{shared}");
    assert_eq!(
        runtime_id_warnings(&output),
        ["webpack runtime id `require.j` is kept in its runtime conditions: the runtimes of this build in the input (`23`, `695`) take different branches; the split output does not define `require.j`, so these conditions read `undefined` when they run"],
        "{:?}",
        output.warnings
    );
}

#[test]
fn webpack5_runtime_id_conditions_stay_without_a_runtime() {
    let output = unpack_files(
        vec![UnpackInput {
            filename: "shared.js".into(),
            source: shared_chunk(SHARED_23),
        }],
        DecompileOptions::default(),
    )
    .expect("unpack should succeed");
    let shared = output_module(&output, "module-805.js");
    assert!(shared.contains("require.j == 23"), "{shared}");
    assert_eq!(
        runtime_id_warnings(&output),
        ["webpack runtime id `require.j` is kept in its runtime conditions: no webpack runtime of this build in the input sets the id; the split output does not define `require.j`, so these conditions read `undefined` when they run"],
        "{:?}",
        output.warnings
    );
}

#[test]
fn webpack5_runtime_id_fold_ignores_j_on_other_bindings() {
    // `o.j` is an object property, and the inner `a` shadows the loader.
    let body = "var o={j:23};function f(a){return 23==a.j}i.A=23==o.j?f:null";
    let output = unpack_runtime_inputs(&[("23", "966")], body, false);
    let shared = output_module(&output, "module-805.js");
    assert!(shared.contains("o.j"), "{shared}");
    assert!(shared.contains("a.j"), "{shared}");
    assert!(!shared.contains("true"), "{shared}");
    assert!(
        runtime_id_warnings(&output).is_empty(),
        "{:?}",
        output.warnings
    );
}

fn unpack_sources(files: &[(&str, String)]) -> wakaru_core::driver::test_support::UnpackOutput {
    unpack_files(
        files
            .iter()
            .map(|(filename, source)| UnpackInput {
                filename: filename.to_string(),
                source: source.clone(),
            })
            .collect(),
        DecompileOptions::default(),
    )
    .expect("unpack should succeed")
}

#[test]
fn webpack5_runtime_id_assigned_inside_an_if_test_folds() {
    // A minifier merged the bootstrap's `t.m = e` and `t.j = 23` into `if`
    // tests.
    let runtime = runtime_with_id("23", "966")
        .replace("t.m=e,", "if(t.m=e,0);")
        .replace(",t.j=23,", ";if(t.j=23,!1);");
    assert!(runtime.contains("if(t.m=e,0);") && runtime.contains("if(t.j=23,!1);"));
    // The runtime is still detected: its ids come from the detected input.
    assert_eq!(
        unpack_sources(&[("entry0.js", runtime.clone())]).detected_formats,
        [wakaru_core::BundleFormat::Webpack5]
    );
    let output = unpack_sources(&[
        ("entry0.js", runtime),
        ("shared.js", shared_chunk(SHARED_23)),
    ]);
    let shared = output_module(&output, "module-805.js");
    assert!(
        shared.contains("import { K } from \"./module-582.js\""),
        "{shared}"
    );
    assert!(!shared.contains("require.j"), "{shared}");
    assert!(
        runtime_id_warnings(&output).is_empty(),
        "{:?}",
        output.warnings
    );
}

#[test]
fn webpack5_runtime_id_assigned_in_a_runtime_module_iife_folds() {
    // Unminified webpack wraps each runtime module in an IIFE.
    let runtime = runtime_with_id("23", "966").replace(",t.j=23,", ",(()=>{t.j=23})(),");
    assert!(runtime.contains("(()=>{t.j=23})()"));
    let output = unpack_sources(&[
        ("entry0.js", runtime),
        ("shared.js", shared_chunk(SHARED_23)),
    ]);
    let shared = output_module(&output, "module-805.js");
    assert!(shared.contains("export class A"), "{shared}");
    assert!(!shared.contains("require.j"), "{shared}");
    assert!(
        runtime_id_warnings(&output).is_empty(),
        "{:?}",
        output.warnings
    );
}

#[test]
fn webpack5_runtime_id_set_in_a_nested_arrow_is_ignored() {
    // `t.j = 695` runs in a callback, not as the runtime's own id.
    let runtime = runtime_with_id("23", "966").replace(",t.j=23,", ",t.j=23,t.g=()=>{t.j=695},");
    assert!(runtime.contains("t.g=()=>{t.j=695}"));
    let output = unpack_sources(&[
        ("entry0.js", runtime),
        ("shared.js", shared_chunk(SHARED_23)),
    ]);
    let shared = output_module(&output, "module-805.js");
    assert!(shared.contains("export class A"), "{shared}");
    assert!(!shared.contains("require.j"), "{shared}");
    assert!(
        runtime_id_warnings(&output).is_empty(),
        "{:?}",
        output.warnings
    );
}

/// A webpack 5 runtime-only chunk (`optimization.runtimeChunk`): an empty
/// module table and JSONP chunk loading through `self.<global>`.
fn runtime_only_chunk(runtime_id: &str, global: &str) -> String {
    format!(
        r#"(()=>{{"use strict";var e,r={{}},t={{}};function o(e){{var n=t[e];if(void 0!==n)return n.exports;var a=t[e]={{exports:{{}}}};return r[e](a,a.exports,o),a.exports}}o.m=r,e=[],o.O=(t,r,n,a)=>{{if(!r){{var l=1/0;for(f=0;f<e.length;f++){{for(var[r,n,a]=e[f],i=!0,s=0;s<r.length;s++)(!1&a||l>=a)&&Object.keys(o.O).every(e=>o.O[e](r[s]))?r.splice(s--,1):(i=!1,a<l&&(l=a));if(i){{e.splice(f--,1);var c=n();void 0!==c&&(t=c)}}}}return t}}a=a||0;for(var f=e.length;f>0&&e[f-1][2]>a;f--)e[f]=e[f-1];e[f]=[r,n,a]}},o.d=(e,r)=>{{for(var t in r)o.o(r,t)&&!o.o(e,t)&&Object.defineProperty(e,t,{{enumerable:!0,get:r[t]}})}},o.o=(e,r)=>Object.prototype.hasOwnProperty.call(e,r),o.j={runtime_id},(()=>{{var e={{{runtime_id}:0}};o.O.j=r=>0===e[r];var r=(r,t)=>{{var n,a,[i,l,s]=t,u=0;if(i.some(r=>0!==e[r])){{for(n in l)o.o(l,n)&&(o.m[n]=l[n]);if(s)var c=s(o)}}for(r&&r(t);u<i.length;u++)a=i[u],o.o(e,a)&&e[a]&&e[a][0](),e[a]=0;return o.O(c)}},t=self.{global}=self.{global}||[];t.forEach(r.bind(null,0)),t.push=r.bind(null,t.push.bind(t))}})()}})();"#
    )
}

/// A JSONP chunk pushing the shared module 805 (with `body` as its factory
/// body) and module 582 into `self.<global>`.
fn jsonp_shared_chunk(global: &str, body: &str) -> String {
    format!(
        r#"(self.{global}=self.{global}||[]).push([[804],{{805(r,i,a){{{body}}},582(e,r,t){{function n(e){{return"k:"+e}}t.d(r,{{K:()=>n}})}}}}]);"#
    )
}

#[test]
fn webpack5_runtime_id_from_a_runtime_only_chunk_folds() {
    let runtime = runtime_only_chunk("23", "webpackChunk_demo");
    let runtime_alone = unpack_sources(&[("runtime.js", runtime.clone())]);
    assert!(
        runtime_alone.detected_formats.is_empty(),
        "{:?}",
        runtime_alone.detected_formats
    );
    let output = unpack_sources(&[
        ("runtime.js", runtime),
        (
            "shared.js",
            jsonp_shared_chunk("webpackChunk_demo", SHARED_23),
        ),
    ]);
    let shared = output_module(&output, "module-805.js");
    assert!(
        shared.contains("import { K } from \"./module-582.js\""),
        "{shared}"
    );
    assert!(shared.contains("export class A"), "{shared}");
    assert!(!shared.contains("require.j"), "{shared}");
    assert!(
        runtime_id_warnings(&output).is_empty(),
        "{:?}",
        output.warnings
    );
    // The runtime-only chunk's own output is what it was alone.
    let [(_, alone)] = runtime_alone.modules.as_slice() else {
        panic!("{:?}", runtime_alone.modules);
    };
    assert_eq!(output_module(&output, "runtime.js"), alone);
}

#[test]
fn webpack5_runtime_id_from_a_runtime_inside_a_loader_wrapper_folds() {
    // A loader script guards the runtime IIFE inside its own wrapper.
    let runtime = format!(
        "(function(){{if(!window.demoLoaded){{{}window.demoLoaded=1}}}})();",
        runtime_only_chunk("23", "webpackChunk_demo")
    );
    let output = unpack_sources(&[
        ("loader.js", runtime),
        (
            "shared.js",
            jsonp_shared_chunk("webpackChunk_demo", SHARED_23),
        ),
    ]);
    let shared = output_module(&output, "module-805.js");
    assert!(shared.contains("export class A"), "{shared}");
    assert!(!shared.contains("require.j"), "{shared}");
    assert!(
        runtime_id_warnings(&output).is_empty(),
        "{:?}",
        output.warnings
    );
}

#[test]
fn webpack5_runtime_id_with_a_choice_of_global_objects_folds() {
    // The runtime and its chunks pick the global object at run time. The
    // runtime also holds an unrelated `i.values = i.values || []`.
    let global_object = r#"("u">typeof self?self:global)"#;
    let runtime = runtime_only_chunk("23", "webpackChunk_demo")
        .replace(
            "t=self.webpackChunk_demo=self.webpackChunk_demo||[];",
            &format!("t={global_object}.rspackChunk_demo||=[];"),
        )
        .replace(
            "o.m=r,",
            "o.m=r,o.v=function(i){var n=i.values=i.values||[];return n},",
        );
    assert!(runtime.contains("rspackChunk_demo||=[]") && runtime.contains("i.values"));
    let chunk = jsonp_shared_chunk("webpackChunk_demo", SHARED_23).replace(
        "(self.webpackChunk_demo=self.webpackChunk_demo||[])",
        &format!("({global_object}.rspackChunk_demo||=[])"),
    );
    assert!(chunk.contains("rspackChunk_demo||=[]"));
    let output = unpack_sources(&[("runtime.js", runtime), ("shared.js", chunk)]);
    let shared = output_module(&output, "module-805.js");
    assert!(shared.contains("export class A"), "{shared}");
    assert!(!shared.contains("require.j"), "{shared}");
    assert!(
        runtime_id_warnings(&output).is_empty(),
        "{:?}",
        output.warnings
    );
}

#[test]
fn webpack5_runtime_id_from_another_builds_runtime_only_chunk_does_not_count() {
    let output = unpack_sources(&[
        ("runtime.js", runtime_only_chunk("23", "webpackChunk_other")),
        (
            "shared.js",
            jsonp_shared_chunk("webpackChunk_demo", SHARED_23),
        ),
    ]);
    let shared = output_module(&output, "module-805.js");
    assert!(shared.contains("require.j == 23"), "{shared}");
    assert_eq!(
        runtime_id_warnings(&output),
        ["webpack runtime id `require.j` is kept in its runtime conditions: no webpack runtime of this build in the input sets the id; the split output does not define `require.j`, so these conditions read `undefined` when they run"],
        "{:?}",
        output.warnings
    );
}

// Code splitting: esbuild, Bun, and rolldown declare the lazy-module helpers
// in a shared chunk that every other chunk imports.
const SPLIT_RUNTIME_OBJECT_HELPERS: &str = r#"var __getOwnPropNames = Object.getOwnPropertyNames;
var __esm = (fn, res) => function __init() {
  return fn && (res = (0, fn[__getOwnPropNames(fn)[0]])(fn = 0)), res;
};
var __commonJS = (cb, mod) => function __require() {
  return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
};
export { __esm, __commonJS };
"#;

const SPLIT_CONSUMER_OBJECT_FACTORIES: &str = r#"import { __commonJS } from "./chunk-runtime.js";
var require_alpha = __commonJS({
  "src/alpha.js"(exports, module) {
    module.exports = { label: "alpha-provider" };
  }
});
var require_beta = __commonJS({
  "src/beta.js"(exports, module) {
    module.exports = { label: require_alpha().label + "-beta-provider" };
  }
});
console.log(require_beta().label);
"#;

// `a` is `__esm`, `b` `__commonJS`, `c` rolldown's `__esmMin`; `d` is no
// helper.
const SPLIT_RUNTIME_MINIFIED: &str = "var m=(b,a)=>()=>(b&&(a=b(b=0)),a),n=(b,a)=>()=>(a||b((a={exports:{}}).exports,a),a.exports),q=(e,t,n)=>()=>{if(n)throw n[0];try{return e&&(t=e(e=0)),t}catch(e){throw n=[e],e}},w=b=>({default:b});export{m as a,n as b,q as c,w as d};\n";

const SPLIT_CONSUMER_MINIFIED: &str = r#"import{b as e}from"./chunk-runtime.js";var l=e((f,o)=>{o.exports={label:"minified-alpha-provider"}});var s=e((f,o)=>{o.exports={label:l().label+"-beta"}});console.log(s().label);
"#;

fn split_inputs(files: &[(&str, &str)]) -> Vec<UnpackInput> {
    files
        .iter()
        .map(|(filename, source)| UnpackInput {
            filename: filename.to_string(),
            source: source.to_string(),
        })
        .collect()
}

/// The one module whose code holds `needle`.
fn module_holding<'a>(modules: &'a [(String, String)], needle: &str) -> &'a (String, String) {
    let holding: Vec<_> = modules
        .iter()
        .filter(|(_, code)| code.contains(needle))
        .collect();
    match holding.as_slice() {
        [only] => only,
        _ => panic!("expected one module holding {needle:?}: {modules:#?}"),
    }
}

fn lazy_helper_warnings(output: &wakaru_core::driver::test_support::UnpackOutput) -> Vec<String> {
    output
        .warnings
        .iter()
        .filter(|warning| {
            warning.kind == wakaru_core::UnpackWarningKind::LazyHelperImportUnresolved
        })
        .map(|warning| format!("{}: {}", warning.filename, warning.message))
        .collect()
}

#[test]
fn factories_wrapped_by_a_helper_imported_from_another_input_split() {
    for (runtime, consumer, providers) in [
        (
            SPLIT_RUNTIME_OBJECT_HELPERS,
            SPLIT_CONSUMER_OBJECT_FACTORIES,
            ["\"alpha-provider\"", "-beta-provider"],
        ),
        (
            SPLIT_RUNTIME_MINIFIED,
            SPLIT_CONSUMER_MINIFIED,
            ["\"minified-alpha-provider\"", "}-beta"],
        ),
    ] {
        // The consumer may arrive before or after the chunk it imports from.
        for files in [
            [("entry.js", consumer), ("chunk-runtime.js", runtime)],
            [("chunk-runtime.js", runtime), ("entry.js", consumer)],
        ] {
            let output = unpack_files(split_inputs(&files), DecompileOptions::default())
                .expect("split chunks should unpack");
            assert!(
                output
                    .detected_formats
                    .contains(&wakaru_core::BundleFormat::Esbuild),
                "{:?}",
                output.detected_formats
            );
            let (alpha, _) = module_holding(&output.modules, providers[0]);
            let (beta, _) = module_holding(&output.modules, providers[1]);
            assert!(
                alpha != beta && alpha != "entry.js" && beta != "entry.js",
                "{:#?}",
                output.modules
            );
            let entry = module_code(&output.modules, "entry.js");
            assert!(entry.contains("chunk-runtime.js"), "{entry}");
            assert_valid_module_graph(&output.modules);
            assert!(lazy_helper_warnings(&output).is_empty());
        }
    }
}

#[test]
fn helper_import_with_a_url_query_or_fragment_splits_like_the_plain_path() {
    for (runtime, consumer) in [
        (
            SPLIT_RUNTIME_OBJECT_HELPERS,
            SPLIT_CONSUMER_OBJECT_FACTORIES,
        ),
        (SPLIT_RUNTIME_MINIFIED, SPLIT_CONSUMER_MINIFIED),
    ] {
        let unpack = |specifier: &str| {
            let consumer = consumer.replace("./chunk-runtime.js", specifier);
            unpack_files(
                split_inputs(&[("entry.js", &consumer), ("chunk-runtime.js", runtime)]),
                DecompileOptions::default(),
            )
            .expect("split chunks should unpack")
        };
        let plain = unpack("./chunk-runtime.js");
        assert!(plain.modules.len() > 2, "{:#?}", plain.modules);
        for specifier in [
            "./chunk-runtime.js?v=1",
            "./chunk-runtime.js#part",
            "./chunk-runtime.js?v=1#part",
        ] {
            let output = unpack(specifier);
            assert!(
                output
                    .detected_formats
                    .contains(&wakaru_core::BundleFormat::Esbuild),
                "{specifier}: {:?}",
                output.detected_formats
            );
            assert!(
                lazy_helper_warnings(&output).is_empty(),
                "{specifier}: {:?}",
                output.warnings
            );
            // The output differs only in the specifier, kept as written.
            let entry = module_code(&output.modules, "entry.js");
            assert!(entry.contains(&format!("\"{specifier}\"")), "{entry}");
            let without_suffix: Vec<(String, String)> = output
                .modules
                .iter()
                .map(|(name, code)| (name.clone(), code.replace(specifier, "./chunk-runtime.js")))
                .collect();
            assert_eq!(without_suffix, plain.modules, "{specifier}");
            assert_valid_module_graph(&output.modules);
        }
    }
}

#[test]
fn helper_import_prefers_the_input_named_as_written() {
    // The saved file name holds the query; the file without it is no helper.
    let consumer = SPLIT_CONSUMER_MINIFIED.replace("chunk-runtime.js", "chunk-runtime.js?v=1");
    let output = unpack_files(
        split_inputs(&[
            ("entry.js", &consumer),
            (
                "chunk-runtime.js",
                "function n(b){return b}export{n as b};\n",
            ),
            ("chunk-runtime.js?v=1", SPLIT_RUNTIME_MINIFIED),
        ]),
        DecompileOptions::default(),
    )
    .expect("split chunks should unpack");
    assert!(
        output
            .detected_formats
            .contains(&wakaru_core::BundleFormat::Esbuild),
        "{:?}",
        output.detected_formats
    );
}

#[test]
fn imported_esm_initializers_split_beside_commonjs_factories() {
    for helper in ["a", "c"] {
        let consumer = format!(
            "import{{b as r,{helper} as t}}from\"./chunk-runtime.js\";var a;var i=t(()=>{{a={{label:\"esm-init-provider\"}}}});var s=r((e,o)=>{{i(),o.exports=a.label}});console.log(s());\n"
        );
        let output = unpack_files(
            split_inputs(&[
                ("entry.js", &consumer),
                ("chunk-runtime.js", SPLIT_RUNTIME_MINIFIED),
            ]),
            DecompileOptions::default(),
        )
        .expect("split chunks should unpack");
        let (init, code) = module_holding(&output.modules, "\"esm-init-provider\"");
        assert!(
            init != "entry.js",
            "the initializer stays in the entry: {code}"
        );
        // `c`, rolldown's `__esmMin`, keeps a thrown error; esbuild's `__esm` does not.
        assert_eq!(
            code.contains("throw __wakaru_i_error[0]"),
            helper == "c",
            "{helper}: {code}"
        );
        assert_valid_module_graph(&output.modules);
    }
}

#[test]
fn inlined_factory_wrapped_by_an_imported_helper_becomes_its_own_module() {
    // rolldown's minifier inlines a factory used once into the call that
    // runs it.
    let consumer = r#"import{b as o,d as l}from"./chunk-runtime.js";var c=l(o((e,t)=>{t.exports={label:"inlined-imported-provider"}})());console.log(c.default.label);
"#;
    let output = unpack_files(
        split_inputs(&[
            ("entry.js", consumer),
            ("chunk-runtime.js", SPLIT_RUNTIME_MINIFIED),
        ]),
        DecompileOptions::default(),
    )
    .expect("split chunks should unpack");
    let (provider, _) = module_holding(&output.modules, "\"inlined-imported-provider\"");
    assert!(provider.ends_with("require_c.js"), "{provider}");
    let entry = module_code(&output.modules, "entry.js");
    assert!(entry.contains("require_c()"), "{entry}");
    assert_valid_module_graph(&output.modules);
}

#[test]
fn helper_import_without_its_input_is_not_split_and_warns() {
    for consumer in [SPLIT_CONSUMER_OBJECT_FACTORIES, SPLIT_CONSUMER_MINIFIED] {
        let output = unpack_files(
            split_inputs(&[("entry.js", consumer)]),
            DecompileOptions::default(),
        )
        .expect("a lone consumer should unpack");
        assert!(
            output.detected_formats.is_empty(),
            "{:?}",
            output.detected_formats
        );
        assert_eq!(output.modules.len(), 1, "{:?}", output.modules);
        let warnings = lazy_helper_warnings(&output);
        assert!(
            matches!(warnings.as_slice(), [warning]
                if warning.starts_with("entry.js: ") && warning.contains("\"./chunk-runtime.js\"")),
            "{warnings:?}"
        );
        assert!(!output.has_errors());
    }
}

#[test]
fn helper_import_with_a_url_suffix_and_no_such_input_still_warns() {
    for specifier in ["./chunk-runtime.js?v=1", "./chunk-runtime.js#part"] {
        let consumer = SPLIT_CONSUMER_MINIFIED.replace("./chunk-runtime.js", specifier);
        let output = unpack_files(
            split_inputs(&[
                ("entry.js", &consumer),
                ("chunk-other.js", SPLIT_RUNTIME_MINIFIED),
            ]),
            DecompileOptions::default(),
        )
        .expect("a consumer without its runtime should unpack");
        let warnings = lazy_helper_warnings(&output);
        assert!(
            matches!(warnings.as_slice(), [warning]
                if warning.starts_with("entry.js: ") && warning.contains(&format!("{specifier:?}"))),
            "{warnings:?}"
        );
    }
}

/// A chunk with one factory of an imported helper and a concatenated body
/// whose parts read other inputs: statically, by `import()`, and from another
/// directory.
const SPLIT_CONSUMER_CONCATENATED: &str = r#"import{b as e,d as w}from"./chunk-runtime.js?v=1";import{unit}from"../lib/unit.js";import{step}from"./step.js";
var l=e((f,o)=>{o.exports={label:"alpha-provider"}});
function a1(){return w(step).default}
function a2(){return a1()+1}
function a3(){return a2()*2}
function a4(){return a3()+5}
function firstTotal(){return a4()}
function b1(){return unit+10}
function b2(){return b1()+10}
function b3(){return b2()*20}
function b4(){return b3()+50}
function secondTotal(){return b4()}
function c1(){return import("./step.js")}
function c2(){return c1()}
function c3(){return c2()}
function c4(){return c3()}
function loadStep(){return c4()}
const total=firstTotal()+secondTotal();
console.log(total,l().label,await loadStep());
export{total};
"#;

#[test]
fn concatenated_body_beside_imported_helpers_splits_again() {
    let files = [
        ("app/assets/page.js", SPLIT_CONSUMER_CONCATENATED),
        ("app/assets/chunk-runtime.js", SPLIT_RUNTIME_MINIFIED),
        ("app/assets/step.js", "export const step = 7;\n"),
        ("app/lib/unit.js", "export const unit = 1;\n"),
    ];
    for (policy, level) in [
        (ScopeHoistPolicy::Inspect, RewriteLevel::Standard),
        (ScopeHoistPolicy::Recursive, RewriteLevel::Aggressive),
    ] {
        for raw in [false, true] {
            let mut inputs: Vec<_> = files
                .iter()
                .map(|(filename, source)| {
                    prepare_unpack_input_with_policy(
                        filename.to_string(),
                        source.to_string(),
                        !raw,
                        policy,
                        false,
                    )
                    .expect("input should prepare")
                })
                .collect();
            let exports: Vec<InputHelperExports> =
                inputs.iter().map(|input| input.helper_exports()).collect();
            for input in &mut inputs {
                let warnings = link_imported_lazy_helpers(input, &exports).expect("links");
                assert!(warnings.is_empty(), "{warnings:?}");
            }
            let options = DecompileOptions {
                level,
                ..Default::default()
            };
            let modules: Vec<(String, String)> =
                unpack_prepared_inputs_with_policy(inputs, options, raw, policy)
                    .expect("inputs should unpack")
                    .modules
                    .into_iter()
                    .map(|module| (module.filename, module.code))
                    .collect();

            // Raw output is flat: the entry keeps its provisional name.
            let children = if raw { "entry/" } else { "assets/page/entry/" };
            let child_holding = |needle: &str| {
                modules
                    .iter()
                    .find(|(name, code)| name.contains(children) && code.contains(needle))
                    .unwrap_or_else(|| {
                        panic!("{policy:?} raw={raw}: no child holds {needle}: {modules:#?}")
                    })
            };
            let up = if raw { "../" } else { "../../" };
            let (_, first) = child_holding("a1()");
            assert!(
                first.contains(&format!("from \"{up}chunk-runtime.js?v=1\""))
                    && first.contains(&format!("from \"{up}step.js\"")),
                "{first}"
            );
            let (_, second) = child_holding("unit + 10");
            assert!(
                second.contains(&format!("from \"{up}../lib/unit.js\"")),
                "{second}"
            );
            let (_, load) = child_holding("import(");
            assert!(load.contains(&format!("import(\"{up}step.js\")")), "{load}");
            // Raw output drops the inputs' directories, so `../lib` names no
            // output there, in the unsplit module either.
            if !raw {
                assert_valid_module_graph(&modules);
                assert_eq!(
                    unreachable_modules(&modules, "app/assets/page.js"),
                    [] as [&str; 0],
                    "{policy:?}: {modules:#?}"
                );
            }
        }
    }
}

/// A concatenated body whose last statement `effect` follows two groups of
/// declarations that `total` reads, and `extra` declarations.
fn inspect_concatenated_body(extra: &str, effect: &str) -> Vec<(String, String)> {
    let source = format!(
        r#"
function a1() {{ return 1; }}
function a2() {{ return a1() + 1; }}
function a3() {{ return a2() * 2; }}
function a4() {{ return a3() + 5; }}
function firstTotal() {{ return a4(); }}
function b1() {{ return 10; }}
function b2() {{ return b1() + 10; }}
function b3() {{ return b2() * 20; }}
function b4() {{ return b3() + 50; }}
function secondTotal() {{ return b4(); }}
{extra}
const total = firstTotal() + secondTotal();
{effect}
export {{ total }};
"#
    );
    let input = prepare_unpack_input_with_policy(
        "page.js".to_string(),
        source,
        true,
        ScopeHoistPolicy::Inspect,
        false,
    )
    .expect("input should prepare");
    unpack_prepared_inputs_with_policy(
        vec![input],
        DecompileOptions::default(),
        false,
        ScopeHoistPolicy::Inspect,
    )
    .expect("input should unpack")
    .modules
    .into_iter()
    .map(|module| (module.filename, module.code))
    .collect()
}

#[test]
fn inspect_entry_imports_a_cluster_that_only_runs_effects() {
    let modules = inspect_concatenated_body(
        r#"function c1() { return Promise.resolve(7); }
function c2() { return c1(); }
function c3() { return c2(); }
function loadStep() { return c3(); }"#,
        "console.log(total, await loadStep());",
    );
    let (effect, _) = modules
        .iter()
        .find(|(_, code)| code.contains("console.log"))
        .expect("one module should hold the statement");
    assert_ne!(effect, "entry.js", "{modules:#?}");
    let entry = module_code(&modules, "entry.js");
    assert!(
        entry.contains(&format!("import \"./{effect}\";")),
        "{entry}"
    );
    assert_eq!(
        unreachable_modules(&modules, "entry.js"),
        [] as [&str; 0],
        "{modules:#?}"
    );
    assert_valid_module_graph(&modules);
}

#[test]
fn inspect_entry_adds_no_effect_import_for_a_linked_cluster() {
    let modules = inspect_concatenated_body("", "console.log(total);");
    assert!(modules.len() > 1, "{modules:#?}");
    assert!(
        modules.iter().all(|(_, code)| !code.contains("import \"")),
        "{modules:#?}"
    );
    assert_eq!(
        unreachable_modules(&modules, "entry.js"),
        [] as [&str; 0],
        "{modules:#?}"
    );
}

#[test]
fn imported_name_that_no_input_proves_a_helper_is_not_split() {
    let runtimes = [
        // The exporter writes the helper binding after declaring it: an
        // export is a live binding, so the importer may call another value.
        "var n=(b,a)=>()=>(a||b((a={exports:{}}).exports,a),a.exports);globalThis.swap=()=>{n=b=>b};export{n as b};\n",
        // The export has the call shape but is no lazy helper.
        "function n(b){return b}export{n as b};\n",
        // The exporter does not export that name.
        "var n=(b,a)=>()=>(a||b((a={exports:{}}).exports,a),a.exports);export{n as z};\n",
    ];
    for runtime in runtimes {
        let output = unpack_files(
            split_inputs(&[
                ("entry.js", SPLIT_CONSUMER_MINIFIED),
                ("chunk-runtime.js", runtime),
            ]),
            DecompileOptions::default(),
        )
        .expect("split chunks should unpack");
        assert!(
            !output
                .detected_formats
                .contains(&wakaru_core::BundleFormat::Esbuild),
            "split on an unproven helper:\n{runtime}\n{:?}",
            output.modules
        );
        let entry = module_code(&output.modules, "entry.js");
        assert!(entry.contains("minified-alpha-provider"), "{entry}");
        // The import resolved, so there is nothing to warn about.
        assert!(lazy_helper_warnings(&output).is_empty());
    }
}

#[test]
fn helper_import_from_another_directory_resolves_against_the_importer() {
    let consumer =
        SPLIT_CONSUMER_MINIFIED.replace("./chunk-runtime.js", "../shared/chunk-runtime.js");
    let output = unpack_files(
        split_inputs(&[
            ("dist/pages/entry.js", &consumer),
            ("dist/shared/chunk-runtime.js", SPLIT_RUNTIME_MINIFIED),
        ]),
        DecompileOptions::default(),
    )
    .expect("split chunks should unpack");
    assert!(output
        .detected_formats
        .contains(&wakaru_core::BundleFormat::Esbuild));
    module_holding(&output.modules, "\"minified-alpha-provider\"");
    assert_valid_module_graph(&output.modules);
}

#[test]
fn component_wrapper_import_is_no_lazy_helper_evidence() {
    // A framework wrapper has the call shape, but nothing calls what it
    // returns with no arguments.
    let chunk = r#"import{d as w,m as memo}from"./index-shared.js";var C=w({setup(){return{label:"wrapped-component"}}});var M=memo(()=>1);console.log(C,M);
"#;
    let output = unpack_files(
        split_inputs(&[("page.js", chunk)]),
        DecompileOptions::default(),
    )
    .expect("a lone chunk should unpack");
    assert!(
        lazy_helper_warnings(&output).is_empty(),
        "{:?}",
        output.warnings
    );
    assert_eq!(output.modules.len(), 1);
}

#[test]
fn exported_factory_that_only_other_chunks_call_splits_with_its_runtime() {
    let vendor = r#"import{b as e}from"./chunk-runtime.js";var l=e((f,o)=>{o.exports={label:"vendor-only-provider"}});export{l as t};
"#;
    let output = unpack_files(
        split_inputs(&[
            ("vendor.js", vendor),
            ("chunk-runtime.js", SPLIT_RUNTIME_MINIFIED),
        ]),
        DecompileOptions::default(),
    )
    .expect("split chunks should unpack");
    assert!(output
        .detected_formats
        .contains(&wakaru_core::BundleFormat::Esbuild));
    let (provider, _) = module_holding(&output.modules, "\"vendor-only-provider\"");
    assert!(provider != "vendor.js", "{:?}", output.modules);
    assert_valid_module_graph(&output.modules);

    // Alone, the exported factory is no evidence for a warning.
    let alone = unpack_files(
        split_inputs(&[("vendor.js", vendor)]),
        DecompileOptions::default(),
    )
    .expect("a lone chunk should unpack");
    assert!(
        lazy_helper_warnings(&alone).is_empty(),
        "{:?}",
        alone.warnings
    );
}

#[test]
fn require_specifier_written_as_a_template_literal_unpacks_like_a_string() {
    // Some Rolldown releases print `require` specifiers as template literals.
    let unpack = |specifier: &str| {
        let output = unpack_files(
            vec![
                UnpackInput {
                    filename: "consumer.js".to_string(),
                    source: format!(
                        r#""use strict";
Object.defineProperty(exports, "__esModule", {{ value: true }});
var lib = require("./lib.js");
var wrapped = lib.wrap(require({specifier}));
exports.run = function () {{ return wrapped; }};
"#
                    ),
                },
                UnpackInput {
                    filename: "lib.js".to_string(),
                    source: "exports.wrap = function (m) { return [m]; };\n".to_string(),
                },
                UnpackInput {
                    filename: "beta.js".to_string(),
                    source: "exports.value = 1;\n".to_string(),
                },
            ],
            DecompileOptions::default(),
        )
        .expect("plain multi-file inputs should decompile through unpack barrier");
        assert_valid_module_graph(&output.modules);
        (output.modules, format!("{:?}", output.warnings))
    };
    let (modules, warnings) = unpack("`./beta.js`");
    let consumer = &modules
        .iter()
        .find(|(name, _)| name == "consumer.js")
        .expect("consumer module should exist")
        .1;
    assert!(consumer.contains(r#"from "./beta.js""#), "{consumer}");
    assert_eq!((modules, warnings), unpack(r#""./beta.js""#));
}

#[test]
fn imported_helper_require_without_a_literal_source_keeps_the_module_commonjs() {
    // shape: hypothetical. An imported function wraps a require whose
    // argument is not one string literal. The Phase 2 stage that hoists
    // such requires into imports takes only a literal source, so the
    // consumer must not become ESM around the require; a literal source
    // still becomes an import.
    for (arg, recovered) in [
        (r#""./be" + "ta.js""#, false),
        ("lib.name", false),
        (r#"("./beta.js")"#, true),
    ] {
        let output = unpack_files(
            vec![
                UnpackInput {
                    filename: "consumer.js".to_string(),
                    source: format!(
                        r#""use strict";
Object.defineProperty(exports, "__esModule", {{ value: true }});
exports.run = run;
var lib = require("./lib.js");
var wrapped = lib.wrap(require({arg}));
function run() {{ return wrapped; }}
"#
                    ),
                },
                UnpackInput {
                    filename: "lib.js".to_string(),
                    source: "exports.wrap = function (m) { return [m]; };\nexports.name = \"./beta.js\";\n"
                        .to_string(),
                },
                UnpackInput {
                    filename: "beta.js".to_string(),
                    source: "exports.value = 1;\n".to_string(),
                },
            ],
            DecompileOptions::default(),
        )
        .expect("plain multi-file inputs should decompile through unpack barrier");
        assert_valid_module_graph(&output.modules);
        let consumer = output
            .modules
            .iter()
            .find(|(name, _)| name == "consumer.js")
            .map(|(_, code)| code)
            .expect("consumer module should exist");
        assert!(
            !(consumer.contains("require(") && consumer.contains("export ")),
            "an ES module consumer must not call require ({arg}):\n{consumer}"
        );
        assert!(
            output.warnings.is_empty(),
            "unexpected warnings ({arg}): {:?}",
            output.warnings
        );
        assert_eq!(
            consumer.contains("export ") && !consumer.contains("require("),
            recovered,
            "{arg}:\n{consumer}"
        );
    }
}

/// A `.cjs` input of `--unpack` beside other inputs, and a `.cjs` input
/// that is not a bundle alone, stay CommonJS: Node loads a `.cjs` file as
/// CommonJS whatever it contains, so ESM syntax there would not load. The
/// `.js` consumer still becomes ESM and reads the providers through their
/// default import, `module.exports`.
#[test]
fn commonjs_inputs_named_cjs_stay_commonjs() {
    let counter = r#""use strict";
var total = 0;
function makeCounter(start) {
  return { start: start, step: function () { total += 1; return start + total; } };
}
module.exports = makeCounter;
module.exports.label = "counter";
module.exports.peek = function () { return total; };
"#;
    let shape = r#"exports.area = function (w, h) { return w * h; };
exports.kind = "shape";
"#;
    // A TypeScript enum compiled to CommonJS without the predeclaration:
    // `UnEnum` folds it into an export in a `.js` file.
    let palette = r#""use strict";
var Color;
(function (Color) {
    Color[Color["Red"] = 0] = "Red";
    Color[Color["Blue"] = 1] = "Blue";
})(Color = exports.Color || (exports.Color = {}));
"#;
    let app = r#"var makeCounter = require("./counter.cjs");
var shape = require("./shape.cjs");
var palette = require("./palette.cjs");
globalThis.sink = function () {
  var c = makeCounter(1);
  return [makeCounter.label, c.step(), makeCounter.peek(), shape.area(4, 5), shape.kind, palette.Color.Blue].join(",");
};
"#;
    let input = |filename: &str, source: &str| UnpackInput {
        filename: filename.into(),
        source: source.into(),
    };
    for level in [
        wakaru_core::RewriteLevel::Minimal,
        wakaru_core::RewriteLevel::Standard,
        wakaru_core::RewriteLevel::Aggressive,
    ] {
        let output = unpack_files(
            vec![
                input("app.js", app),
                input("counter.cjs", counter),
                input("shape.cjs", shape),
                input("palette.cjs", palette),
            ],
            DecompileOptions {
                level,
                ..Default::default()
            },
        )
        .expect("the inputs unpack");
        assert_valid_module_graph(&output.modules);
        let code = |name: &str| {
            output
                .modules
                .iter()
                .find(|(filename, _)| filename == name)
                .map(|(_, code)| code.as_str())
                .unwrap_or_else(|| panic!("no {name}: {:#?}", output.modules))
        };
        for (name, kept) in [
            ("counter.cjs", "module.exports = makeCounter"),
            ("shape.cjs", "exports.kind = \"shape\""),
            ("palette.cjs", "exports.Color"),
        ] {
            let provider = code(name);
            assert!(
                !provider.contains("export ") && !provider.contains("import "),
                "{level:?} {name}: {provider}"
            );
            assert!(provider.contains(kept), "{level:?} {name}: {provider}");
        }
        assert!(
            code("counter.cjs").starts_with("\"use strict\""),
            "{}",
            code("counter.cjs")
        );
        if level >= wakaru_core::RewriteLevel::Standard {
            let app = code("app.js");
            assert!(app.contains("import "), "{level:?}: {app}");
            assert!(!app.contains("require("), "{level:?}: {app}");
        }
    }
    // One `.cjs` input that is not a bundle.
    let output = unpack(
        palette,
        DecompileOptions {
            filename: "palette.cjs".into(),
            ..Default::default()
        },
    )
    .expect("the input unpacks");
    assert_valid_module_graph(&output.modules);
    for (name, code) in &output.modules {
        assert!(
            !code.contains("export ") && code.contains("exports.Color"),
            "{name}: {code}"
        );
    }
}

/// The consumer of [`bundled_tslib_interop_helpers_become_imports`] under a
/// `.cjs` name stays CommonJS: its requires and helper calls stay, and no
/// later pass turns them into imports.
#[test]
fn bundled_tslib_interop_helpers_stay_calls_in_a_cjs_consumer() {
    let consumer = r#""use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.run = run;
const tslib_1 = require("./tslib.js");
const widget_js_1 = tslib_1.__importDefault(require("./widget.js"));
const format_js_1 = tslib_1.__importDefault(require("./format.js"));
function run() {
    return [new widget_js_1.default("w").label(), (0, format_js_1.default)("v")];
}
"#;
    let inputs = [
        ("tslib.js", TSLIB_INTEROP_HELPERS),
        ("consumer.cjs", consumer),
        ("widget.js", TSC_DEFAULT_CLASS_PROVIDER),
        ("format.js", MODULE_EXPORTS_FUNCTION_PROVIDER),
    ]
    .into_iter()
    .map(|(filename, source)| UnpackInput {
        filename: filename.to_string(),
        source: source.to_string(),
    })
    .collect();
    let output = unpack_files(inputs, DecompileOptions::default()).expect("the inputs unpack");
    assert_valid_module_graph(&output.modules);
    let consumer = &output
        .modules
        .iter()
        .find(|(name, _)| name == "consumer.cjs")
        .expect("the consumer")
        .1;
    assert!(
        !consumer.contains("import ") && !consumer.contains("export "),
        "{consumer}"
    );
    assert!(
        consumer.contains("__importDefault(require(\"./widget.js\"))"),
        "{consumer}"
    );
}

/// Webpack string ids whose directories differ only in case.
const WEBPACK5_DIRECTORY_CASE_TWINS: &str = r#"
(() => {
  var __webpack_modules__ = {
    "b/Qo": (module) => { module.exports = "qo"; },
    "B/qT": (module, exports, __webpack_require__) => {
      module.exports = __webpack_require__("b/Qo") + "qt";
    },
    "R/W3": (module, exports, __webpack_require__) => {
      module.exports = __webpack_require__("B/qT") + "w3";
    }
  };
  var __webpack_module_cache__ = {};
  function __webpack_require__(moduleId) {
    var cachedModule = __webpack_module_cache__[moduleId];
    if (cachedModule !== undefined) return cachedModule.exports;
    var module = __webpack_module_cache__[moduleId] = { exports: {} };
    __webpack_modules__[moduleId](module, module.exports, __webpack_require__);
    return module.exports;
  }
  console.log(__webpack_require__("R/W3"), __webpack_require__("b/Qo"));
})();
"#;

#[test]
fn directories_that_differ_only_in_case_get_one_spelling() {
    let input = || {
        vec![UnpackInput {
            filename: "bundle.js".to_string(),
            source: WEBPACK5_DIRECTORY_CASE_TWINS.to_string(),
        }]
    };
    for output in [
        unpack_files(input(), DecompileOptions::default()).expect("unpack"),
        unpack_files_raw(input(), &DecompileOptions::default()).expect("raw unpack"),
    ] {
        let mut names: Vec<&str> = output
            .modules
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["R/W3.js", "b/Qo.js", "b/qT.js", "entry.js"]);
        assert!(
            validate_output_modules(&output.modules).is_empty(),
            "imports should follow the spelling: {:#?}",
            output.modules
        );
    }
}

#[test]
fn a_physical_input_keeps_its_spelling_of_a_shared_directory() {
    let output = unpack_files(
        vec![
            UnpackInput {
                filename: "bundle.js".to_string(),
                source: WEBPACK5_DIRECTORY_CASE_TWINS.to_string(),
            },
            UnpackInput {
                filename: "B/plain.js".to_string(),
                source: "export const plain = 1;".to_string(),
            },
        ],
        DecompileOptions::default(),
    )
    .expect("unpack");
    let mut names: Vec<&str> = output
        .modules
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["B/Qo.js", "B/plain.js", "B/qT.js", "R/W3.js", "entry.js"]
    );
    assert_eq!(validate_output_modules(&output.modules), vec![]);
}

/// The code of every module in the order an ES module loader evaluates them
/// from `entry`. Panics on an import cycle.
fn evaluated_code(modules: &[(String, String)], entry: &str) -> String {
    fn visit(
        modules: &[(String, String)],
        name: &str,
        active: &mut Vec<String>,
        done: &mut Vec<String>,
        out: &mut String,
    ) {
        if done.iter().any(|seen| seen == name) {
            return;
        }
        assert!(
            !active.iter().any(|seen| seen == name),
            "import cycle: {active:?} -> {name}"
        );
        active.push(name.to_string());
        let code = module_code(modules, name);
        for line in code.lines().filter(|line| {
            line.starts_with("import ") || (line.starts_with("export ") && line.contains(" from "))
        }) {
            if let Some((_, rest)) = line.split_once("\"./") {
                let specifier = rest.split('"').next().unwrap_or_default();
                visit(modules, specifier, active, done, out);
            }
        }
        active.pop();
        done.push(name.to_string());
        out.push_str(code);
    }
    let mut out = String::new();
    visit(modules, entry, &mut Vec::new(), &mut Vec::new(), &mut out);
    out
}

#[test]
fn scope_hoisted_modules_evaluate_in_source_order() {
    let group = |name: &str| {
        format!(
            "function {name}1(v) {{ return [v, '{name}']; }}\n\
             function {name}2(v) {{ return {name}1(v); }}\n\
             function {name}3(v) {{ return {name}2(v); }}\n\
             function {name}(v) {{ return {name}3(v); }}\n"
        )
    };
    let cases = [
        // A bare statement sets up what a later declaration reads.
        (
            format!(
                "{}const registry = new Map();\nregistry.set('theme', alpha('dark'));\n\
                 {}const theme = registry.get('theme');\n{}console.log(beta(theme), gamma(1));",
                group("alpha"),
                group("beta"),
                group("gamma")
            ),
            ["new Map()", ".set(", "registry.get(", "console.log("],
        ),
        // A method is assigned before a call that runs while loading.
        (
            format!(
                "{}var Panel = function () {{ this.size = alpha(2); }};\n\
                 Panel.prototype.open = function () {{ return this.size; }};\n\
                 {}var opened = new Panel().open();\n{}console.log(opened, beta(3), gamma(4));",
                group("alpha"),
                group("beta"),
                group("gamma")
            ),
            [
                "this.size = ",
                ".prototype.open",
                "new Panel()",
                "console.log(",
            ],
        ),
        // A bare call advances a seed between two reads of it.
        (
            format!(
                "{}let seed = 7;\nfunction next() {{ seed = seed * 31 % 101; return seed; }}\n\
                 const first = next();\n{}next();\nconst second = beta(next());\n\
                 {}console.log(first, second, gamma(5));",
                group("alpha"),
                group("beta"),
                group("gamma")
            ),
            ["seed = 7", "first = next()", "\nnext();", "second = "],
        ),
    ];
    for (source, order) in cases {
        for raw in [true, false] {
            let inputs = vec![UnpackInput {
                filename: "app.js".to_string(),
                source: source.clone(),
            }];
            let options = DecompileOptions {
                heuristic_split: true,
                ..Default::default()
            };
            let output = if raw {
                unpack_files_raw(inputs, &options)
            } else {
                unpack_files(inputs, options)
            }
            .expect("the source should unpack");
            assert!(output.modules.len() > 2, "{:#?}", output.modules);
            assert_valid_module_graph(&output.modules);
            let entry = output
                .modules
                .iter()
                .map(|(name, _)| name.as_str())
                .find(|name| matches!(*name, "entry.js" | "app.js"))
                .expect("an entry exists");
            assert!(unreachable_modules(&output.modules, entry).is_empty());
            let evaluated = evaluated_code(&output.modules, entry);
            let positions = order.map(|needle| {
                evaluated
                    .find(needle)
                    .unwrap_or_else(|| panic!("{needle} in:\n{evaluated}"))
            });
            assert!(positions.is_sorted(), "{order:?} in:\n{evaluated}");
        }
    }
}

#[test]
fn nested_scope_split_exports_the_commonjs_exports_from_the_parent() {
    let group = |name: &str| {
        format!(
            "function {name}1() {{ return 1; }}
            function {name}2() {{ return {name}1() + 1; }}
            function {name}3() {{ return {name}2() * 2; }}
            function {name}4() {{ return {name}3() + 3; }}
            function {name}5() {{ return {name}4() + 4; }}\n"
        )
    };
    let source = format!(
        r#"(self.webpackChunkdemo = self.webpackChunkdemo || []).push([[0], {{
          100: function(module, exports, require) {{
            "use strict";
            var tools = require(200);
            {}{}
            module.exports.write = function(value) {{ return tools.join(alpha5(), beta5(), value); }};
            module.exports.read = beta5;
          }},
          200: function(module, exports, require) {{
            exports.join = function(a, b, c) {{ return a + b + c; }};
          }},
          300: function(module, exports, require) {{
            var codec = require(100);
            console.log(codec.write(1), codec.read());
          }}
        }}]);"#,
        group("alpha"),
        group("beta")
    );
    let output = unpack_files(
        vec![UnpackInput {
            filename: "chunk.js".to_string(),
            source,
        }],
        DecompileOptions {
            heuristic_split: true,
            level: wakaru_core::RewriteLevel::Aggressive,
            ..Default::default()
        },
    )
    .expect("the chunk should unpack");

    let code = |filename: &str| -> &str {
        &output
            .modules
            .iter()
            .find(|(name, _)| name == filename)
            .unwrap_or_else(|| panic!("no {filename} in {:#?}", output.modules))
            .1
    };
    let parent = code("module-100.js");
    assert!(parent.contains("export const write = "), "{parent}");
    assert!(parent.contains("as read }"), "{parent}");
    let children = output
        .modules
        .iter()
        .filter(|(name, _)| name.starts_with("module-100/"))
        .collect::<Vec<_>>();
    assert_eq!(children.len(), 2, "{:#?}", output.modules);
    for (name, child) in children {
        assert!(
            !child.contains("write") && !child.contains("read"),
            "{name}:\n{child}"
        );
    }
    assert_eq!(validate_output_modules(&output.modules), vec![]);
}
