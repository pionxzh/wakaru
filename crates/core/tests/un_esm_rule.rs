use crate::common::{
    self, assert_eq_normalized, render_pipeline, render_pipeline_between, render_pipeline_until,
    render_pipeline_until_with_filename, render_pipeline_until_with_level,
};
use wakaru_core::{validate_output_modules, OutputFindingKind, RewriteLevel};

// Stop before DeadImports (the final cleanup pass) so that synthetic inputs
// with unused specifiers don't get stripped — these tests exercise UnEsm's
// shape, not downstream dead-code elimination.
fn apply(input: &str) -> String {
    render_pipeline_until(input, "SmartRename")
}

fn apply_with_level(input: &str, level: RewriteLevel) -> String {
    render_pipeline_until_with_level(input, "SmartRename", level)
}

#[test]
fn bare_require_to_import() {
    // require('side-effect') → import 'side-effect'
    let input = "require('side-effect');";
    let expected = r#"import "side-effect";"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn minimal_does_not_convert_bare_require_to_import() {
    let input = "require('side-effect');";
    let output = apply_with_level(input, RewriteLevel::Minimal);
    assert_eq_normalized(&output, input);
}

/// `UnEsm` itself runs at every level; only the single-file runner stands it
/// down below standard. TypeScript calls a module's own exported binding as
/// `(0, exports.foo)()` (producer typescript@5.9.3 `--module commonjs`), and
/// below standard `UnIndirectCall` keeps that member callee. Once the read
/// becomes the export's local, `UnEsm` drops the wrapper.
#[test]
fn minimal_un_esm_calls_export_locals_directly() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.v = exports.foo = void 0;
const foo = () => 1;
exports.foo = foo;
exports.v = (0, exports.foo)();
"#;
    let expected = r#"
"use strict";
export const foo = () => 1;
export const v = foo();
"#;
    let output = common::render_rule(input, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Minimal)
    });
    assert_eq_normalized(&output, expected);
}

#[test]
fn local_require_binding_not_converted_to_import() {
    let input = r#"
function require(x) {
  return x;
}
var foo = require("foo");
"#;
    let output = render_pipeline_until(input, "UnEsm");
    assert_eq_normalized(&output, input);
}

#[test]
fn default_require_to_import() {
    let input = "var foo = require('foo');";
    let expected = r#"import foo from "foo";"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn local_self_require_stays_at_the_commonjs_boundary() {
    let input = r#"
var self = require("./module-1.js");
for (var key in self) globalThis[key] = self[key];
"#;
    let expected = r#"
var self = require("./module-1.js");
for (var key in self) {
  globalThis[key] = self[key];
}
"#;
    let output = render_pipeline_until_with_filename(input, "UnEsm", "module-1.js");

    assert_eq_normalized(&output, expected);
}

#[test]
fn local_self_require_keeps_the_complete_commonjs_surface() {
    let input = r#"
var self = require("./module-1.js");
var dependency = require("./module-2.js");
exports.value = dependency.value;
consume(self, dependency);
"#;
    let output = render_pipeline_until_with_filename(input, "UnEsm", "module-1.js");

    assert_eq_normalized(&output, input);
    assert!(
        !output.contains("import ") && !output.contains("export "),
        "a self-requiring module must not cross only part of its CommonJS boundary:\n{output}"
    );
}

#[test]
fn linkable_default_self_import_keeps_existing_recovery() {
    let input = r#"
var self = require("./module-1.js");
module.exports = function api() {};
consume(self);
"#;
    let output = render_pipeline_until_with_filename(input, "UnEsm", "module-1.js");

    assert!(
        output.contains(r#"import self from "./module-1.js""#)
            && output.contains("export default")
            && output.contains("function api()")
            && !output.contains("require("),
        "a self-cycle with a real default surface should retain existing recovery:\n{output}"
    );
}

#[test]
fn named_self_surface_uses_the_proven_namespace_boundary() {
    let input = r#"
var self = require("./module-1.js");
exports.value = function value() {
  return self.value;
};
"#;
    let output = render_pipeline_until_with_filename(input, "UnEsm", "module-1.js");

    assert!(
        output.contains(r#"import * as self from "./module-1.js""#)
            && output.contains("export const value")
            && output.contains("return self.value")
            && !output.contains("require("),
        "a static read from a proven named self surface should use the existing namespace proof:\n{output}"
    );
}

#[test]
fn same_basename_in_another_directory_is_not_a_self_require() {
    let input = r#"
var sibling = require("../module-1.js");
consume(sibling);
"#;
    let expected = r#"
import sibling from "../module-1.js";
consume(sibling);
"#;
    let output = render_pipeline_until_with_filename(input, "UnEsm", "nested/module-1.js");

    assert_eq_normalized(&output, expected);
}

#[test]
fn shadowed_self_require_spelling_does_not_block_unesm() {
    let input = r#"
function inspect(require) {
  return require("./module-1.js");
}
var dependency = require("./module-2.js");
consume(inspect, dependency);
"#;
    let expected = r#"
import dependency from "./module-2.js";
function inspect(require) {
  return require("./module-1.js");
}
consume(inspect, dependency);
"#;
    let output = render_pipeline_until_with_filename(input, "UnEsm", "module-1.js");

    assert_eq_normalized(&output, expected);
}

#[test]
fn multi_declarator_require_to_imports() {
    let input = r#"
var react = require("react"), jsx = require("react/jsx-runtime"), ctx = react.createContext(null);
"#;
    let expected = r#"
import react from "react";
import jsx from "react/jsx-runtime";
const ctx = react.createContext(null);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn exported_require_to_import_and_export_specifier() {
    let input = r#"
export const dep = require("./dep.js");
export const value = dep.value;
"#;
    let expected = r#"
import dep from "./dep.js";
export { dep };
export const value = dep.value;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn mixed_exported_require_declaration_preserves_other_exports() {
    let input = r#"
export const local = 1, dep = require("./dep.js"), value = dep.value;
"#;
    let expected = r#"
import dep from "./dep.js";
export const local = 1;
export { dep };
export const value = dep.value;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn destructure_require_to_named_import() {
    // var { a, b: c } = require('foo')
    // UnEsm produces: import { a, b as c } from "foo"
    // UnImportRename then renames the alias `c` back to the imported name `b`
    let input = "var { a, b: c } = require('foo');";
    let expected = r#"import { a, b } from "foo";"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn empty_destructure_require_keeps_the_load() {
    let input = r#"
var {} = require("./setup.js");
var x = 1, {} = require("./polyfill.js");
use(x);
"#;
    let expected = r#"
import "./setup.js";
import "./polyfill.js";
const x = 1;
use(x);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn empty_destructure_require_joins_the_import_of_its_source() {
    let input = r#"
var {} = require("foo");
var { bar } = require("foo");
use(bar);
"#;
    let expected = r#"
import { bar } from "foo";
use(bar);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn property_require_to_named_import() {
    // UnEsm produces: import { baz as foo } from "bar"
    // UnImportRename then renames `foo` to `baz` (the imported name)
    let input = "var foo = require('bar').baz;";
    let expected = r#"import { baz } from "bar";"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn default_property_require() {
    let input = "var foo = require('bar').default;";
    let expected = r#"import foo from "bar";"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn webpack_default_getter_collapses_to_import() {
    let input = r#"
var r = require('foo');
var o = () => r && r.__esModule ? r.default : r;
function load() {
  return o();
}
"#;
    let expected = r#"
import r from "foo";
function load() {
  return r;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn merge_same_source_imports() {
    let input = r#"
var foo = require('foo');
var { bar } = require('foo');
"#;
    let expected = r#"import foo, { bar } from "foo";"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn commonjs_object_keys_reexport_loop_becomes_export_star() {
    let input = r#"
var source = require("./source.js");
Object.keys(source).forEach(function(key) {
  key !== "default" && key !== "__esModule" &&
    (key in exports && exports[key] === source[key] ||
      (exports[key] = source[key]));
});
"#;
    let expected = r#"export * from "./source.js";"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn commonjs_object_keys_reexport_loop_with_extra_binding_use_is_unchanged() {
    let input = r#"
var source = require("./source.js");
Object.keys(source).forEach(function(key) {
  key !== "default" && key !== "__esModule" &&
    (key in exports && exports[key] === source[key] ||
      (exports[key] = source[key]));
});
observe(source);
"#;
    let output = apply(input);
    assert!(
        !output.contains("export * from"),
        "an escaped require binding must keep the re-export loop:\n{output}"
    );
    assert!(output.contains("Object.keys(source)"));
}

#[test]
fn babel_export_star_with_export_names_and_getters_becomes_export_star() {
    // Babel's default (non-loose) output when the module also has its own
    // export: early-return guards, `_exportNames`, and live getters.
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
var _exportNames = { local: true };
exports.local = void 0;
var _provider = require("./provider.js");
Object.keys(_provider).forEach(function (key) {
  if (key === "default" || key === "__esModule") return;
  if (Object.prototype.hasOwnProperty.call(_exportNames, key)) return;
  if (key in exports && exports[key] === _provider[key]) return;
  Object.defineProperty(exports, key, {
    enumerable: true,
    get: function get() {
      return _provider[key];
    }
  });
});
var local = exports.local = 1;
"#;
    let expected = r#"
"use strict";
export * from "./provider.js";
export const local = 1;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn minified_babel_export_star_with_export_names_becomes_export_star() {
    let input = r#"
"use strict";Object.defineProperty(exports,"__esModule",{value:!0});var _exportNames={local:!0};exports.local=void 0;var _provider=require("./provider.js");Object.keys(_provider).forEach(function(e){"default"!==e&&"__esModule"!==e&&(Object.prototype.hasOwnProperty.call(_exportNames,e)||e in exports&&exports[e]===_provider[e]||Object.defineProperty(exports,e,{enumerable:!0,get:function(){return _provider[e]}}))});var local=exports.local=1;
"#;
    let expected = r#"
"use strict";
export * from "./provider.js";
export const local = 1;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn babel_export_star_loop_in_or_chain_form_becomes_export_star() {
    let input = r#"
var source = require("./source.js");
Object.keys(source).forEach(function(key) {
  "default" === key || "__esModule" === key || key in exports && exports[key] === source[key] || (exports[key] = source[key]);
});
"#;
    assert_eq_normalized(&apply(input), r#"export * from "./source.js";"#);
}

#[test]
fn babel_export_star_loop_away_from_its_require_becomes_export_star() {
    // Terser merges adjacent declarations, so the require binding is not the
    // statement right before its loop.
    let input = r#"
var other = require("./other.js"), source = require("./source.js");
Object.keys(source).forEach(function(key) {
  "default" !== key && "__esModule" !== key && (key in exports && exports[key] === source[key] || (exports[key] = source[key]));
});
exports.run = function() { return other.value; };
"#;
    let output = apply(input);
    assert!(
        output.contains(r#"export * from "./source.js";"#),
        "{output}"
    );
    assert!(!output.contains("Object.keys"), "{output}");
    assert!(
        !output.contains("source.js\")"),
        "the consumed require must go:\n{output}"
    );
}

#[test]
fn export_star_loop_without_default_skip_is_unchanged() {
    // `export *` never re-exports `default`; a loop that copies it is not one.
    let input = r#"
var source = require("./source.js");
Object.keys(source).forEach(function(key) {
  "__esModule" !== key && (key in exports && exports[key] === source[key] || (exports[key] = source[key]));
});
"#;
    let output = apply(input);
    assert!(!output.contains("export * from"), "{output}");
    assert!(output.contains("Object.keys(source)"), "{output}");
}

#[test]
fn export_star_loop_that_can_overwrite_exports_is_unchanged() {
    // Without a skip of the module's own keys the loop overwrites the
    // module's own exports, which `export *` cannot do.
    let input = r#"
var source = require("./source.js");
Object.keys(source).forEach(function(key) {
  "default" !== key && (exports[key] = source[key]);
});
"#;
    let output = apply(input);
    assert!(!output.contains("export * from"), "{output}");
}

#[test]
fn export_star_loop_that_only_skips_es_module_needs_local_exports_after_it() {
    // An `__esModule` skip does not protect `x`: the loop overwrites it with
    // the source's `x`, while in ESM the local export shadows the star one.
    let input = r#"
var source = require("./source.js");
exports.x = 1;
Object.keys(source).forEach(function(key) {
  if (key === "default" || key === "__esModule") return;
  exports[key] = source[key];
});
"#;
    let output = apply(input);
    assert!(!output.contains("export * from"), "{output}");

    // A write inside a function may run before the loop.
    let input = r#"
var source = require("./source.js");
init();
Object.keys(source).forEach(function(key) {
  if (key === "default" || key === "__esModule") return;
  exports[key] = source[key];
});
function init() { exports.x = 1; }
"#;
    let output = apply(input);
    assert!(!output.contains("export * from"), "{output}");

    // A top-level write after the loop overwrites the copy, as the local
    // export shadows the star export in ESM.
    let input = r#"
var source = require("./source.js");
Object.keys(source).forEach(function(key) {
  if (key === "default" || key === "__esModule") return;
  exports[key] = source[key];
});
exports.x = 1;
"#;
    assert_eq_normalized(
        &apply(input),
        r#"export * from "./source.js"; export const x = 1;"#,
    );
}

#[test]
fn export_star_helper_that_only_skips_es_module_is_unchanged() {
    // A helper cannot see the exports at its call site, so it must skip keys
    // the target already owns.
    let input = r#"
var __exportStar = (this && this.__exportStar) || function(m, exports) {
    for (var p in m) if (p !== "default" && p !== "__esModule") exports[p] = m[p];
};
exports.x = 1;
__exportStar(require("./provider.js"), exports);
"#;
    let output = apply(input);
    assert!(!output.contains("export * from"), "{output}");
}

#[test]
fn export_star_loop_with_extended_export_names_is_unchanged() {
    // `_exportNames.y = true` makes the loop skip `y`, which `export *`
    // would re-export.
    let input = r#"
var _exportNames = { x: true };
_exportNames.y = true;
exports.x = 1;
var _source = require("./source.js");
Object.keys(_source).forEach(function (key) {
  if (key === "default" || key === "__esModule") return;
  if (Object.prototype.hasOwnProperty.call(_exportNames, key)) return;
  if (key in exports && exports[key] === _source[key]) return;
  Object.defineProperty(exports, key, {
    enumerable: true,
    get: function () { return _source[key]; }
  });
});
"#;
    let output = apply(input);
    assert!(!output.contains("export * from"), "{output}");
}

#[test]
fn export_star_loop_with_extra_effect_is_unchanged() {
    let input = r#"
var source = require("./source.js");
Object.keys(source).forEach(function(key) {
  if (key === "default" || key === "__esModule") return;
  track(key);
  exports[key] = source[key];
});
"#;
    let output = apply(input);
    assert!(!output.contains("export * from"), "{output}");
    assert!(output.contains("track(key)"), "{output}");
}

#[test]
fn export_names_listing_a_name_the_module_does_not_export_is_unchanged() {
    // The loop skips `hidden`, but `export *` would re-export it.
    let input = r#"
var _exportNames = { hidden: true };
var source = require("./source.js");
Object.keys(source).forEach(function(key) {
  if (key === "default" || key === "__esModule") return;
  if (Object.prototype.hasOwnProperty.call(_exportNames, key)) return;
  exports[key] = source[key];
});
"#;
    let output = apply(input);
    assert!(!output.contains("export * from"), "{output}");
}

#[test]
fn export_star_loop_with_shadowed_object_is_unchanged() {
    let input = r#"
var Object = makeObject();
var source = require("./source.js");
Object.keys(source).forEach(function(key) {
  "default" !== key && "__esModule" !== key && (key in exports && exports[key] === source[key] || (exports[key] = source[key]));
});
"#;
    let output = apply(input);
    assert!(!output.contains("export * from"), "{output}");
}

#[test]
fn typescript_inline_export_star_helper_becomes_export_star() {
    let input = r#"
"use strict";
var __createBinding = (this && this.__createBinding) || (Object.create ? (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    var desc = Object.getOwnPropertyDescriptor(m, k);
    if (!desc || ("get" in desc ? !m.__esModule : desc.writable || desc.configurable)) {
      desc = { enumerable: true, get: function() { return m[k]; } };
    }
    Object.defineProperty(o, k2, desc);
}) : (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    o[k2] = m[k];
}));
var __exportStar = (this && this.__exportStar) || function(m, exports) {
    for (var p in m) if (p !== "default" && !Object.prototype.hasOwnProperty.call(exports, p)) __createBinding(exports, m, p);
};
Object.defineProperty(exports, "__esModule", { value: true });
exports.local = void 0;
__exportStar(require("./provider.js"), exports);
__exportStar(require("./other.js"), exports);
exports.local = 1;
"#;
    let expected = r#"
"use strict";
export * from "./provider.js";
export * from "./other.js";
export const local = 1;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn minified_typescript_inline_export_star_helper_becomes_export_star() {
    let input = r#"
"use strict";var __createBinding=this&&this.__createBinding||(Object.create?function(e,t,r,o){void 0===o&&(o=r);var i=Object.getOwnPropertyDescriptor(t,r);i&&!("get"in i?!t.__esModule:i.writable||i.configurable)||(i={enumerable:!0,get:function(){return t[r]}}),Object.defineProperty(e,o,i)}:function(e,t,r,o){void 0===o&&(o=r),e[o]=t[r]}),__exportStar=this&&this.__exportStar||function(e,t){for(var r in e)"default"===r||Object.prototype.hasOwnProperty.call(t,r)||__createBinding(t,e,r)};Object.defineProperty(exports,"__esModule",{value:!0}),__exportStar(require("./provider.js"),exports);
"#;
    assert_eq_normalized(
        &apply(input),
        r#""use strict";
export * from "./provider.js";"#,
    );
}

#[test]
fn typescript_export_star_helper_with_unproven_body_is_unchanged() {
    // The `this.__exportStar` marker alone does not prove the helper: this
    // body copies `default` too.
    let input = r#"
var __exportStar = (this && this.__exportStar) || function(m, exports) {
    for (var p in m) if (!Object.prototype.hasOwnProperty.call(exports, p)) exports[p] = m[p];
};
__exportStar(require("./provider.js"), exports);
"#;
    let output = apply(input);
    assert!(!output.contains("export * from"), "{output}");
    assert!(output.contains("__exportStar("), "{output}");
}

#[test]
fn export_star_helper_still_called_elsewhere_keeps_its_declaration() {
    let input = r#"
var __exportStar = (this && this.__exportStar) || function(m, exports) {
    for (var p in m) if (p !== "default" && !Object.prototype.hasOwnProperty.call(exports, p)) exports[p] = m[p];
};
__exportStar(require("./provider.js"), exports);
__exportStar(other, target);
"#;
    let output = apply(input);
    assert!(
        output.contains(r#"export * from "./provider.js";"#),
        "{output}"
    );
    assert!(output.contains("__exportStar(other, target)"), "{output}");
    assert!(output.contains("var __exportStar = "), "{output}");
}

#[test]
fn tslib_namespace_export_star_becomes_export_star() {
    let input = r#"
"use strict";Object.defineProperty(exports,"__esModule",{value:!0}),exports.local=void 0;const tslib_1=require("tslib");tslib_1.__exportStar(require("./provider.js"),exports),tslib_1.__exportStar(require("./other.js"),exports),exports.local=1;
"#;
    let output = apply(input);
    assert!(
        output.contains(r#"export * from "./provider.js";"#),
        "{output}"
    );
    assert!(
        output.contains(r#"export * from "./other.js";"#),
        "{output}"
    );
    assert!(!output.contains("__exportStar"), "{output}");
    assert!(!output.contains("exports"), "{output}");
}

#[test]
fn export_star_helper_call_on_module_exports_is_unchanged() {
    let input = r#"
const tslib_1 = require("tslib");
tslib_1.__exportStar(require("./provider.js"), module.exports);
"#;
    let output = apply(input);
    assert!(!output.contains("export * from"), "{output}");
}

#[test]
fn swc_external_export_star_helper_becomes_export_star() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", {
    value: true
});
Object.defineProperty(exports, "local", {
    enumerable: true,
    get: function() {
        return local;
    }
});
const _export_star = require("@swc/helpers/_/_export_star");
_export_star._(require("./provider.js"), exports);
_export_star._(require("./other.js"), exports);
const local = 1;
"#;
    let output = apply(input);
    assert!(
        output.contains(r#"export * from "./provider.js";"#),
        "{output}"
    );
    assert!(
        output.contains(r#"export * from "./other.js";"#),
        "{output}"
    );
    assert!(!output.contains("_export_star"), "{output}");
}

#[test]
fn swc_export_star_helper_from_another_path_is_unchanged() {
    let input = r#"
const _export_star = require("./export-star.js");
_export_star._(require("./provider.js"), exports);
"#;
    let output = apply(input);
    assert!(
        !output.contains("export * from \"./provider.js\""),
        "{output}"
    );
}

#[test]
fn minified_swc_inline_export_star_helper_becomes_export_star() {
    let input = r#"
"use strict";function _export_star(e,r){return Object.keys(e).forEach(function(t){"default"===t||Object.prototype.hasOwnProperty.call(r,t)||Object.defineProperty(r,t,{enumerable:!0,get:function(){return e[t]}})}),e}Object.defineProperty(exports,"__esModule",{value:!0}),_export_star(require("./provider.js"),exports);
"#;
    assert_eq_normalized(
        &apply(input),
        r#""use strict";
export * from "./provider.js";"#,
    );
}

#[test]
fn swc_inline_export_star_helper_becomes_export_star() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
_export_star(require("./provider.js"), exports);
function _export_star(from, to) {
    Object.keys(from).forEach(function(k) {
        if (k !== "default" && !Object.prototype.hasOwnProperty.call(to, k)) {
            Object.defineProperty(to, k, {
                enumerable: true,
                get: function() {
                    return from[k];
                }
            });
        }
    });
    return from;
}
"#;
    assert_eq_normalized(
        &apply(input),
        r#""use strict";
export * from "./provider.js";"#,
    );
}

#[test]
fn multiple_defaults_separate_imports() {
    // Two require() calls for the same module produce the same value;
    // ImportDedup canonicalizes to the first local binding.
    let input = r#"
var foo = require('foo');
var bar = require('foo');
"#;
    let expected = r#"
import foo from "foo";
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn mutable_require_binding_uses_a_separate_import_binding() {
    let input = r#"
var dependency = require("./dependency.js");
dependency = replacement;
consume(dependency);
"#;
    let expected = r#"
import _dependency from "./dependency.js";
let dependency = _dependency;
dependency = replacement;
consume(dependency);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);

    let findings = validate_output_modules(&[
        ("entry.js".to_string(), output),
        (
            "dependency.js".to_string(),
            "export default {};".to_string(),
        ),
    ]);
    assert!(
        !findings
            .iter()
            .any(|finding| finding.kind == OutputFindingKind::AssignToImport),
        "mutable local must not write to the synthesized import: {findings:#?}"
    );
}

#[test]
fn written_const_require_binding_preserves_its_authored_contract() {
    let input = r#"
const dependency = require("./dependency.js");
dependency = replacement;
consume(dependency);
"#;
    let expected = r#"
import _dependency from "./dependency.js";
const dependency = _dependency;
dependency = replacement;
consume(dependency);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn redeclared_require_binding_uses_a_separate_import_binding() {
    let input = r#"
var dependency = require("./dependency.js");
var dependency = replacement;
exports.value = dependency.make();
"#;
    let output = apply(input);
    assert!(output.contains("import _dependency from"), "{output}");
    assert!(
        validate_output_modules(&[
            ("entry.js".to_string(), output.clone()),
            (
                "dependency.js".to_string(),
                "export default {};".to_string()
            ),
        ])
        .is_empty(),
        "an import cannot share its name with a redeclared var:\n{output}"
    );
}

#[test]
fn nested_write_to_require_binding_stays_on_the_local() {
    let input = r#"
var dependency = require("./dependency.js");
function replaceDependency(next) {
    dependency = next;
}
consume(dependency, replaceDependency);
"#;
    let expected = r#"
import _dependency from "./dependency.js";
let dependency = _dependency;
function replaceDependency(next) {
    dependency = next;
}
consume(dependency, replaceDependency);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn update_to_require_binding_stays_on_the_local() {
    let input = r#"
var counter = require("./counter.js");
counter++;
consume(counter);
"#;
    let expected = r#"
import _counter from "./counter.js";
let counter = _counter;
counter++;
consume(counter);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn mutable_destructured_require_uses_a_separate_import_binding() {
    let input = r#"
var { value } = require("./dependency.js");
value = replacement;
consume(value);
"#;
    let expected = r#"
import _value from "./dependency.js";
let { value } = _value;
value = replacement;
consume(value);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn mutable_named_property_require_uses_a_separate_import_binding() {
    let input = r#"
var value = require("./dependency.js").value;
value = replacement;
consume(value);
"#;
    let expected = r#"
import { value as value_1 } from "./dependency.js";
let value = value_1;
value = replacement;
consume(value);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn mutable_default_property_require_uses_a_separate_import_binding() {
    let input = r#"
var value = require("./dependency.js").default;
value = replacement;
consume(value);
"#;
    let expected = r#"
import _value from "./dependency.js";
let value = _value;
value = replacement;
consume(value);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn exported_mutable_require_retains_the_local_export() {
    let input = r#"
export let dependency = require("./dependency.js");
dependency = replacement;
"#;
    let expected = r#"
import _dependency from "./dependency.js";
export let dependency = _dependency;
dependency = replacement;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn multiple_mutable_requires_share_the_canonical_import() {
    let input = r#"
var first = require("./dependency.js");
var second = require("./dependency.js");
first = replacementOne;
second = replacementTwo;
consume(first, second);
"#;
    let expected = r#"
import _first from "./dependency.js";
let first = _first;
let second = _first;
first = replacementOne;
second = replacementTwo;
consume(first, second);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn module_exports_default() {
    let input = "module.exports = 1;";
    let expected = "export default 1;";
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn called_module_exports_assignment_preserves_export_and_call() {
    let input = r#"(module.exports = factory)(argument);"#;
    let expected = r#"
const _default = factory;
export default _default;
_default(argument);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn called_module_exports_assignment_evaluates_rhs_once() {
    let input = r#"(module.exports = createFactory())(argument);"#;
    let expected = r#"
const _default = createFactory();
export default _default;
_default(argument);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn called_module_exports_assignment_as_member_receiver_preserves_export_and_call() {
    let input = r#"
(module.exports = factory)("versions", []).push(record);
"#;
    let expected = r#"
const _default = factory;
export default _default;
_default("versions", []).push(record);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn called_module_exports_assignment_receiver_chain_evaluates_rhs_once() {
    let input = r#"
(module.exports = createFactory())(argument).result.consume();
"#;
    let expected = r#"
const _default = createFactory();
export default _default;
_default(argument).result.consume();
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn called_local_module_exports_assignment_is_not_transformed() {
    let input = r#"
const module = { exports: null };
(module.exports = factory)(argument);
"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnEsm"), input);
}

#[test]
fn module_exports_assignment_in_single_var_initializer_preserves_binding() {
    let input = r#"
var value = module.exports = createValue();
use(value);
"#;
    let expected = r#"
const value = createValue();
export default value;
use(value);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn module_exports_assignment_in_single_var_initializer_evaluates_rhs_once() {
    let input = r#"
var value = module.exports = makeValue(sideEffect());
consume(value);
"#;
    let output = apply(input);
    assert_eq!(output.matches("makeValue(sideEffect())").count(), 1);
    assert!(output.contains("export default value;"));
}

#[test]
fn local_module_exports_assignment_in_var_initializer_is_not_transformed() {
    let input = r#"
const module = { exports: null };
var value = module.exports = createValue();
"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnEsm"), input);
}

#[test]
fn module_exports_assignment_in_split_multi_var_initializer_preserves_order() {
    let input = r#"
var before = observeBefore(), value = module.exports = createValue(), after = observeAfter();
"#;
    let expected = r#"
var before = observeBefore();
var value = createValue();
export default value;
var after = observeAfter();
"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnEsm"), expected);
}

#[test]
fn chained_local_module_exports_assignment_preserves_order() {
    let input = r#"
let value;
value = module.exports = createValue();
consume(value);
"#;
    let expected = r#"
let value;
const _default = createValue();
export default _default;
value = _default;
consume(value);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn chained_local_module_exports_assignment_evaluates_rhs_once() {
    let input = r#"
let value;
value = module.exports = makeValue(sideEffect());
"#;
    let output = apply(input);
    assert_eq!(output.matches("makeValue(sideEffect())").count(), 1);
    assert!(output.contains("export default _default;"));
    assert!(output.contains("value = _default;"));
}

#[test]
fn chained_local_module_exports_assignment_with_local_module_is_not_transformed() {
    let input = r#"
const module = { exports: null };
let value;
value = module.exports = createValue();
"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnEsm"), input);
}

#[test]
fn chained_unresolved_module_exports_assignment_is_not_transformed() {
    let input = r#"value = module.exports = createValue();"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnEsm"), input);
}

#[test]
fn chained_const_module_exports_assignment_is_not_transformed() {
    let input = r#"
const value = initialValue;
value = module.exports = createValue();
"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnEsm"), input);
}

#[test]
fn chained_member_module_exports_assignment_is_not_transformed() {
    let input = r#"holder.value = module.exports = createValue();"#;
    assert_eq_normalized(&render_pipeline_until(input, "UnEsm"), input);
}

#[test]
fn module_exports_default_ident_not_affected() {
    // CJS module.exports = ident still produces export default (the declaration
    // is before the export, so no TDZ issue).
    let input = r#"
const o = { foo: 1 };
module.exports = o;
"#;
    let expected = r#"
const o = { foo: 1 };
export default o;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn stable_default_binding_replaces_later_commonjs_mirror_reads() {
    let input = r#"
const api = () => "ready";
module.exports = api;
if (typeof window !== "undefined") {
  window.syntheticApi = module.exports;
}
"#;
    let expected = r#"
const api = () => "ready";
export default api;
if (typeof window !== "undefined") {
  window.syntheticApi = api;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
    assert!(validate_output_modules(&[("entry.js".into(), output)])
        .iter()
        .all(|finding| finding.kind != OutputFindingKind::EsmCommonJsResidual));
}

#[test]
fn stable_default_read_recovery_rejects_a_second_assignment() {
    let input = r#"
const api = () => "ready";
module.exports = api;
if (legacy) module.exports = replacement;
window.syntheticApi = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("window.syntheticApi = module.exports"),
        "a conditional second value must keep default reads fail closed:\n{output}"
    );
}

#[test]
fn stable_default_read_recovery_rejects_a_reassigned_capture() {
    let input = r#"
let api = () => "ready";
module.exports = api;
api = replacement;
window.syntheticApi = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("window.syntheticApi = module.exports"),
        "a mutable capture does not prove the later CommonJS value:\n{output}"
    );
}

#[test]
fn stable_default_read_recovery_rejects_hidden_direct_eval_writes() {
    let input = r#"
let api = () => "ready";
module.exports = api;
eval("api = replacement");
window.syntheticApi = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("window.syntheticApi = module.exports"),
        "direct eval can replace a capture without an AST write site:\n{output}"
    );
}

#[test]
fn stable_default_read_recovery_preserves_direct_calls() {
    let input = r#"
const api = function() { return this.value; };
module.exports = api;
consume(module.exports());
"#;
    let output = apply(input);
    assert!(
        output.contains("consume(module.exports())"),
        "a direct CommonJS call supplies module as its receiver:\n{output}"
    );
}

#[test]
fn a_method_of_the_exported_object_reads_it_through_a_binding() {
    let input = r#"
module.exports = {
  alpha(n) { return n * 2; },
  beta: function(n) { return module.exports.alpha(n) + 1; },
  get gamma() { return module.exports.beta(1); },
  delta: () => module.exports
};
"#;
    let expected = r#"
var _default = {
    alpha (n) {
        return n * 2;
    },
    beta: function(n) {
        return _default.alpha(n) + 1;
    },
    get gamma () {
        return _default.beta(1);
    },
    delta: ()=>_default
};
export default _default;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
    assert!(validate_output_modules(&[("entry.js".into(), output)])
        .iter()
        .all(|finding| finding.kind != OutputFindingKind::EsmCommonJsResidual));
}

#[test]
fn a_self_reading_exported_object_decompiles_to_a_linkable_default() {
    let input = r#"
module.exports = {
  alpha: function(n) { return n * 2; },
  beta: function(n) { return module.exports.alpha(n) + 1; }
};
"#;
    let output = render_pipeline(input);
    assert!(output.contains("export default _default;"), "{output}");
    assert!(output.contains("return _default.alpha(n) + 1;"), "{output}");
    assert!(!output.contains("module.exports"), "{output}");
}

#[test]
fn a_top_level_read_after_the_exported_value_reads_its_binding() {
    let input = r#"
module.exports = makeApi();
module.exports.start();
window.syntheticApi = module.exports;
later(function () { return module.exports.ready; });
"#;
    let expected = r#"
const _default = makeApi();
export default _default;
_default.start();
window.syntheticApi = _default;
later(function() {
    return _default.ready;
});
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn a_self_read_in_a_callable_exported_value_reads_its_binding() {
    // The body of a function, an arrow, or a class method runs only when
    // it is called, after the assignment.
    for (input, expected) in [
        (
            r#"
module.exports = function first() { return module.exports.tag; };
"#,
            r#"
const _default = function first() {
    return _default.tag;
};
export default _default;
"#,
        ),
        (
            r#"
module.exports = (value = module.exports.fallback) => value;
"#,
            r#"
const _default = (value = _default.fallback)=>value;
export default _default;
"#,
        ),
        (
            r#"
module.exports = class Second {
  constructor() { this.tag = module.exports.tag; }
  static make() { return module.exports.name; }
};
"#,
            r#"
const _default = class Second {
    constructor(){
        this.tag = _default.tag;
    }
    static make() {
        return _default.name;
    }
};
export default _default;
"#,
        ),
    ] {
        assert_eq_normalized(&apply(input), expected);
    }
}

#[test]
fn a_self_read_while_the_exported_class_is_defined_keeps_the_module() {
    // A heritage clause, a static field, and a computed key run while the
    // class is defined, before the assignment.
    for input in [
        r#"
module.exports = class Second extends module.exports.Base { make() { return 1; } };
"#,
        r#"
module.exports = class Second { static tag = module.exports.tag; make() { return module.exports.tag; } };
"#,
        r#"
module.exports = class Second { [module.exports.key]() { return 1; } };
"#,
    ] {
        let output = apply(input);
        assert!(
            !output.contains("_default"),
            "{input}
{output}"
        );
    }
}

#[test]
fn a_self_read_of_the_exported_value_avoids_taken_names() {
    let input = r#"
var _default = 1;
module.exports = { alpha() { return module.exports.beta + _default; }, beta: 2 };
"#;
    let output = apply(input);
    assert!(
        output.contains("_default_2.beta + _default"),
        "the binding must not capture an existing name:\n{output}"
    );
}

#[test]
fn a_self_read_that_may_run_before_the_exported_value_keeps_the_module() {
    // A hoisted function declared after the assignment, a function made
    // before it, a read
    // while the object is built, and a method of a nested object, which the
    // outer literal may call while it is built: each may read the original
    // `exports` object in CommonJS, before an ES binding is initialized.
    for input in [
        r#"
module.exports = { alpha: 1, beta() { return module.exports.alpha; } };
function read() { return module.exports.alpha; }
"#,
        r#"
var read = function () { return module.exports.alpha; };
module.exports = { alpha: 1, beta() { return module.exports.alpha; } };
"#,
        r#"
module.exports = { alpha: 1, beta: module.exports.alpha };
"#,
        r#"
module.exports = { alpha: { beta() { return module.exports.gamma; } }.beta() };
"#,
    ] {
        let output = apply(input);
        assert!(!output.contains("_default"), "{input}\n{output}");
    }
}

#[test]
fn a_write_through_the_exported_value_keeps_its_self_reads() {
    // The statement-level rewrites own written shapes: a named write that
    // may run before the assignment or outside the top level, a value passed
    // to a callee that may define properties, a second assignment, a
    // `module` alias, a direct call, whose receiver is `module`, and a
    // direct eval.
    for input in [
        r#"
module.exports = { alpha() { return module.exports.beta; } };
function set() { module.exports.beta = 1; }
"#,
        r#"
module.exports = { alpha() { return module.exports.beta; } };
if (ready) module.exports.beta = 1;
"#,
        r#"
module.exports = { alpha() { return module.exports.beta; } };
Object.defineProperty(module.exports, "beta", { value: 1 });
"#,
        r#"
module.exports = { alpha() { return module.exports.beta; } };
if (legacy) module.exports = replacement;
"#,
        r#"
module.exports = { alpha() { return module.exports.beta; } };
register(module);
"#,
        r#"
module.exports = function () { return 1; };
consume(module.exports());
"#,
        r#"
module.exports = { alpha() { return module.exports.beta; } };
eval("module.exports.beta = 1");
"#,
    ] {
        let output = apply(input);
        assert!(!output.contains("_default"), "{input}\n{output}");
    }
}

#[test]
fn a_name_added_to_the_exported_value_stays_on_the_default() {
    // `require` returned the value with `beta` on it: the named export
    // keeps its last write, and the default carries every write.
    let input = r#"
module.exports = { alpha: 1 };
module.exports.beta = 2;
module.exports.beta = 3;
module.exports.gamma = module.exports.alpha;
"#;
    let expected = r#"
const _default = {
    alpha: 1
};
export default _default;
_default.beta = 2;
export const beta = _default.beta = 3;
export const gamma = _default.gamma = _default.alpha;
"#;
    assert_eq_normalized(&apply(input), expected);
    // A self-read in the value reads the binding that holds the name.
    let input = r#"
module.exports = { alpha() { return module.exports.beta; } };
module.exports.beta = 1;
"#;
    let output = apply(input);
    assert!(output.contains("return _default.beta;"), "{output}");
    assert!(
        output.contains("export const beta = _default.beta = 1;"),
        "{output}"
    );
    assert!(!output.contains("module.exports"), "{output}");
}

#[test]
fn an_added_name_of_a_stable_binding_exports_the_binding() {
    // A local declared once and never written: the write on the default
    // stays in place, and the export renames name the local after the
    // export, as without the whole value.
    let input = r#"
var t = function () { return 1; };
module.exports = t();
module.exports.alpha = t;
"#;
    let expected = r#"
export const alpha = function() {
    return 1;
};
const _default = alpha();
export default _default;
_default.alpha = alpha;
"#;
    assert_eq_normalized(&apply(input), expected);
    // A local written later keeps the export of the written value.
    let input = r#"
var t = 1;
module.exports = { beta: 2 };
module.exports.alpha = t;
t = 3;
"#;
    let output = apply(input);
    assert!(
        output.contains("export const alpha = _default.alpha = t;"),
        "{output}"
    );
}

#[test]
fn a_default_property_written_on_the_exported_value_stays_a_property() {
    // Without an `__esModule` mark, `require` returned `v`, with a
    // `default` property on it: `v` stays the default export.
    for (input, expected) in [
        (
            r#"
module.exports = { alpha: 1 };
module.exports.default = { alpha: 2 };
"#,
            r#"
const _default = {
    alpha: 1
};
export default _default;
_default.default = {
    alpha: 2
};
"#,
        ),
        (
            r#"
function first() { return 1; }
module.exports = first;
module.exports.default = first;
"#,
            r#"
function first() {
    return 1;
}
export default first;
first.default = first;
"#,
        ),
        (
            r#"
var first = { alpha: 1 };
module.exports = first;
module.exports.default = module.exports;
"#,
            r#"
const first = {
    alpha: 1
};
export default first;
first.default = first;
"#,
        ),
    ] {
        assert_eq_normalized(&apply(input), expected);
    }
}

#[test]
fn a_marked_or_deferred_default_write_keeps_its_lowering() {
    // A mark makes `module.exports.default` the default export.
    let output = apply(
        r#"
var first = { alpha: 1 };
module.exports = first;
module.exports.default = { alpha: 2 };
module.exports.__esModule = true;
"#,
    );
    assert!(output.contains("export default {"), "{output}");
    assert!(!output.contains("first.default"), "{output}");
    // A write that may not run leaves the module to the statement path.
    let input = r#"
module.exports = { alpha: 1 };
if (ready) module.exports.default = 2;
"#;
    assert!(!apply(input).contains("_default"));
}

#[test]
fn exports_named_const() {
    let input = "exports.foo = 1;";
    let expected = "export const foo = 1;";
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn stable_named_function_exports_replace_later_self_reads() {
    let input = r#"
Object.defineProperty(exports, "__esModule", { value: true }),
  exports.second = exports.first = void 0;
var helper = (
  exports.first = function(value) { return value + 1; },
  exports.second = function(value) { return exports.first(value); },
  consume(exports.second(1)),
  function(value) { return value; }
);
"#;
    let expected = r#"
export const first = function(value) {
    return value + 1;
};
export const second = function(value) {
    return first(value);
};
consume(second(1));
const helper = value => value;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
    assert!(validate_output_modules(&[("entry.js".into(), output)])
        .iter()
        .all(|finding| finding.kind != OutputFindingKind::EsmCommonJsResidual));
}

#[test]
fn named_export_read_recovery_preserves_direct_eval_receiver_reads() {
    let input = r#"
exports.method = function() { return eval("this.value"); };
consume(exports.method());
"#;
    let output = apply(input);
    assert!(
        output.contains("consume(exports.method())"),
        "direct eval can observe the CommonJS receiver:\n{output}"
    );
}

#[test]
fn named_export_read_recovery_rejects_hidden_direct_eval_property_writes() {
    let input = r#"
exports.method = () => 1;
eval("exports.method = replacement");
consume(exports.method());
"#;
    let output = apply(input);
    assert!(
        output.contains("consume(exports.method())"),
        "direct eval can replace the CommonJS property without an AST write site:\n{output}"
    );
}

#[test]
fn stable_named_object_exports_replace_later_member_reads() {
    let input = r#"
exports.events = createEvents();
exports.notify = () => exports.events.dispatch("ready");
"#;
    let expected = r#"
export const events = createEvents();
export const notify = () => events.dispatch("ready");
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn property_storage_keeps_a_later_reset() {
    let input = r#"
exports.method = () => 1;
exports.method = void 0;
consume(exports.method());
"#;
    let expected = r#"
export let method = () => 1;
method = undefined;
consume(method());
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn named_export_read_recovery_preserves_receiver_dependent_functions() {
    let input = r#"
exports.method = function() { return this.value; };
consume(exports.method());
"#;
    let output = apply(input);
    assert!(
        output.contains("consume(exports.method())"),
        "ordinary functions still observe the CommonJS receiver:\n{output}"
    );
}

#[test]
fn named_export_read_recovery_preserves_receiver_dependent_optional_calls_and_tags() {
    let input = r#"
exports.method = function() { return this.value; };
consume(exports.method?.());
consume(exports.method`value`);
"#;
    let output = apply(input);
    assert!(
        output.contains("consume(exports.method?.())")
            && output.contains("consume(exports.method`value`)"),
        "optional calls and tags also supply the CommonJS receiver:\n{output}"
    );
}

#[test]
fn property_storage_follows_repeated_writes() {
    let input = r#"
exports.first = () => 1;
exports.first = () => 2;
exports.second = () => exports.first();
"#;
    let expected = r#"
export let first = () => 1;
first = () => 2;
export const second = () => first();
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn named_export_read_recovery_rejects_computed_exports_mutation() {
    let input = r#"
exports.first = () => 1;
exports[key] = replacement;
consume(exports.first());
"#;
    let output = apply(input);
    assert!(
        output.contains("consume(exports.first())"),
        "a computed mutation can alias any recovered property:\n{output}"
    );
}

#[test]
fn named_export_read_recovery_rejects_prototype_mutating_member_uses() {
    let getter_installer = r#"
exports.first = () => 1;
exports.__defineGetter__("first", () => () => 2);
consume(exports.first());
"#;
    let output = apply(getter_installer);
    assert!(
        output.contains("consume(exports.first())"),
        "a legacy getter installer can redefine any proven property:\n{output}"
    );

    let prototype_write = r#"
exports.first = () => 1;
exports.__proto__ = fallback;
consume(exports.first());
"#;
    let output = apply(prototype_write);
    assert!(
        output.contains("consume(exports.first())"),
        "a prototype write changes lookup without a visible property write:\n{output}"
    );
}

#[test]
fn property_storage_reads_before_the_write_see_the_hoisted_var() {
    // The hoisted `var` is undefined at the earlier read, like the property.
    let input = r#"
consume(exports.first);
exports.first = () => 1;
"#;
    let expected = r#"
consume(first);
export var first = () => 1;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn property_storage_rewrites_hoisted_function_declarations() {
    let input = r#"
invoke();
exports.first = () => 1;
function invoke() { return exports.first(); }
"#;
    let expected = r#"
invoke();
export var first = () => 1;
function invoke() {
  return first();
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn local_exports_binding_not_converted_to_export() {
    let input = r#"
var exports = {};
exports.foo = 1;
"#;
    let output = render_pipeline_until(input, "UnEsm");
    assert_eq_normalized(&output, input);
}

#[test]
fn esmodule_marker_on_arbitrary_object_does_not_create_exports_alias() {
    let input = r#"
Object.defineProperty(moduleExports, "__esModule", { value: true });
moduleExports.Service = void 0;
class Service {}
moduleExports.Service = Service;
"#;
    let expected = r#"
Object.defineProperty(moduleExports, "__esModule", {
    value: true
});
moduleExports.Service = undefined;
class Service {}
moduleExports.Service = Service;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn define_property_getter_on_exports_to_named_export() {
    let input = r#"
const rawCache = require("./raw-cache.js");
Object.defineProperty(exports, "rawCache", {
  enumerable: true,
  get() {
    return rawCache;
  }
});
"#;
    let expected = r#"
import rawCache from "./raw-cache.js";
export { rawCache };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn define_property_getter_to_mutable_binding_stays_live() {
    let input = r#"
let value = 1;
Object.defineProperty(exports, "value", {
  enumerable: true,
  get() {
    return value;
  }
});
value = 2;
"#;
    let expected = r#"
export let value = 1;
value = 2;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn define_property_member_getter_becomes_live_reexport() {
    let input = r#"
const dep = require("./dep.js");
Object.defineProperty(exports, "renamed", {
  enumerable: true,
  get() {
    return dep.value;
  }
});
"#;
    let expected = r#"
export { value as renamed } from "./dep.js";
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn define_property_member_arrow_getter_becomes_live_reexport() {
    let input = r#"
var dep = require("./dep.js");
Object.defineProperty(exports, "value", {
  enumerable: true,
  get: () => dep.value
});
"#;
    let expected = r#"
export { value } from "./dep.js";
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn define_property_member_getter_supports_default_reexport() {
    let input = r#"
const dep = require("./dep.js");
Object.defineProperty(exports, "default", {
  enumerable: true,
  get: () => dep.value
});
"#;
    let expected = r#"
export { value as default } from "./dep.js";
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn live_reexport_retains_import_when_require_binding_has_other_reads() {
    let input = r#"
const dep = require("./dep.js");
Object.defineProperty(exports, "value", {
  enumerable: true,
  get() {
    return dep.value;
  }
});
consume(dep.other);
"#;
    let expected = r#"
import dep from "./dep.js";
export { value } from "./dep.js";
consume(dep.other);
"#;
    assert_eq_normalized(&apply(input), expected);
}

const BABEL_INTEROP_REQUIRE_WILDCARD: &str = r#"
function _interopRequireWildcard(e, t) { if ("function" == typeof WeakMap) var r = new WeakMap(), n = new WeakMap(); return (_interopRequireWildcard = function (e, t) { if (!t && e && e.__esModule) return e; var o, i, f = { __proto__: null, default: e }; if (null === e || "object" != typeof e && "function" != typeof e) return f; if (o = t ? n : r) { if (o.has(e)) return o.get(e); o.set(e, f); } for (const t in e) "default" !== t && {}.hasOwnProperty.call(e, t) && ((i = (o = Object.defineProperty) && Object.getOwnPropertyDescriptor(e, t)) && (i.get || i.set) ? o(f, t, i) : f[t] = e[t]); return f; })(e, t); }
"#;

#[test]
fn define_property_getter_of_wildcard_import_becomes_live_reexport() {
    // Babel defines the getters before the wildcard require, which
    // `UnInteropRequireWildcard` has turned into a namespace import by the
    // time `UnEsm` runs.
    let input = format!(
        r#"
Object.defineProperty(exports, "__esModule", {{ value: true }});
Object.defineProperty(exports, "count", {{
  enumerable: true,
  get: function () {{
    return _dep.count;
  }}
}});
Object.defineProperty(exports, "depDefault", {{
  enumerable: true,
  get: function () {{
    return _dep.default;
  }}
}});
var _dep = _interopRequireWildcard(require("./dep.js"));
{BABEL_INTEROP_REQUIRE_WILDCARD}
"#
    );
    let expected = r#"
export { count } from "./dep.js";
export { default as depDefault } from "./dep.js";
"#;
    assert_eq_normalized(&apply(&input), expected);
}

#[test]
fn live_reexport_of_wildcard_import_retains_import_with_other_reads() {
    let input = format!(
        r#"
Object.defineProperty(exports, "count", {{
  enumerable: true,
  get: function () {{
    return _dep.count;
  }}
}});
var _dep = _interopRequireWildcard(require("./dep.js"));
consume(_dep.other);
{BABEL_INTEROP_REQUIRE_WILDCARD}
"#
    );
    let expected = r#"
import * as _dep from "./dep.js";
export { count } from "./dep.js";
consume(_dep.other);
"#;
    assert_eq_normalized(&apply(&input), expected);
}

#[test]
fn define_property_member_getter_rejects_reassigned_require_binding() {
    let input = r#"
let dep = require("./dep.js");
dep = replacement;
Object.defineProperty(exports, "value", {
  enumerable: true,
  get() {
    return dep.value;
  }
});
"#;
    let output = apply(input);
    assert!(output.contains("Object.defineProperty(exports, \"value\""));
    assert!(!output.contains("export { value } from"));
}

const SWC_EXPORT_HELPER: &str = r#"
function _export(target, all) {
    for(var name in all)Object.defineProperty(target, name, {
        enumerable: true,
        get: Object.getOwnPropertyDescriptor(all, name).get
    });
}
"#;

const ESBUILD_CJS_HELPERS: &str = r#"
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
"#;

#[test]
fn swc_export_helper_getters_become_live_exports() {
    let input = format!(
        r#"
Object.defineProperty(exports, "__esModule", {{ value: true }});
{SWC_EXPORT_HELPER}
_export(exports, {{
    get bump () {{
        return bump;
    }},
    get count () {{
        return count;
    }},
    get default () {{
        return main;
    }}
}});
let count = 0;
function bump() {{
    count += 1;
}}
function main() {{
    return count;
}}
"#
    );
    let expected = r#"
export let count = 0;
function bump() {
    count += 1;
}
export { bump };
function main() {
    return count;
}
export { main as default };
"#;
    assert_eq_normalized(&apply(&input), expected);
}

#[test]
fn older_swc_export_helper_with_function_values_becomes_live_exports() {
    let input = r#"
function _export(target, all) {
    for(var name in all)Object.defineProperty(target, name, {
        enumerable: true,
        get: all[name]
    });
}
_export(exports, {
    count: function() {
        return count;
    },
    bump: function() {
        return bump;
    }
});
var count = 0;
function bump() {
    count += 1;
}
"#;
    let expected = r#"
export let count = 0;
function bump() {
    count += 1;
}
export { bump };
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn minified_swc_export_loops_become_live_exports() {
    // A minifier inlines swc's `_export` helper into the module: swc keeps
    // the getter object in a variable and loops over it, Terser calls the
    // helper's function expression in place.
    let rest = "let count = 0; function bump() { count += 1; } function main() { return count; }";
    let accessors = "{ get bump() { return bump; }, get count() { return count; }, get default() { return main; } }";
    let values = "{ bump: function() { return bump; }, count: function() { return count; }, default: function() { return main; } }";
    let accessor_get = "Object.getOwnPropertyDescriptor(m, k).get";
    for source in [
        format!(
            "var m = {accessors}; for (var k in m) Object.defineProperty(exports, k, {{ enumerable: !0, get: {accessor_get} }}); {rest}"
        ),
        format!(
            "var m = {values}; for (var k in m) Object.defineProperty(exports, k, {{ enumerable: !0, get: m[k] }}); {rest}"
        ),
        format!(
            "!function(t, m) {{ for (var k in m) Object.defineProperty(t, k, {{ enumerable: !0, get: {accessor_get} }}); }}(exports, {accessors}); {rest}"
        ),
        format!(
            "!function(t, m) {{ for (var k in m) Object.defineProperty(t, k, {{ enumerable: !0, get: m[k] }}); }}(exports, {values}); {rest}"
        ),
    ] {
        let expected = r#"
export let count = 0;
function bump() {
    count += 1;
}
export { bump };
function main() {
    return count;
}
export { main as default };
"#;
        assert_eq_normalized(&apply(&source), expected);
    }
}

#[test]
fn swc_export_loop_over_an_object_used_elsewhere_stays_commonjs() {
    // The loop defines the getters the object holds when it runs; an object
    // that something else can reach may hold others by then.
    for source in [
        "var m = { count: function() { return count; } }; register(m); for (var k in m) Object.defineProperty(exports, k, { enumerable: true, get: m[k] }); var count = 0;",
        "var m = { count: function() { return count; } }; m.extra = function() { return 1; }; for (var k in m) Object.defineProperty(exports, k, { enumerable: true, get: m[k] }); var count = 0;",
        "var m = { count: function() { return count; } }; setup(); for (var k in m) Object.defineProperty(exports, k, { enumerable: true, get: m[k] }); var count = 0;",
        "var m = { count: function() { return count; } }; for (var k in m) Object.defineProperty(exports, k, { enumerable: true, get: m[k] }); register(m); var count = 0;",
    ] {
        let output = apply(source);
        assert!(output.contains("Object.defineProperty(exports, k"), "{output}");
    }
}

#[test]
fn getter_helper_keeps_entries_its_getter_read_does_not_expect() {
    // The accessor-reading helper would define `get: undefined` for a value
    // entry; the call stays as written.
    let input = format!(
        r#"
{SWC_EXPORT_HELPER}
_export(exports, {{
    count: function() {{
        return count;
    }}
}});
var count = 0;
"#
    );
    let output = apply(&input);
    assert!(output.contains("_export(exports"), "{output}");
}

#[test]
fn getter_helper_keeps_a_map_with_a_repeated_name() {
    // Defining the same non-configurable property twice throws.
    let input = r#"
function _export(target, all) {
    for(var name in all)Object.defineProperty(target, name, {
        enumerable: true,
        get: all[name]
    });
}
_export(exports, {
    count: () => count,
    count: () => other
});
var count = 0;
var other = 1;
"#;
    let output = apply(input);
    assert!(output.contains("_export(exports"), "{output}");
}

#[test]
fn getter_helper_string_name_becomes_quoted_live_export() {
    let input = format!(
        r#"
{SWC_EXPORT_HELPER}
_export(exports, {{
    get "a-b" () {{
        return v;
    }}
}});
var v = 1;
function bump() {{
    v++;
}}
exports.bump = bump;
"#
    );
    let output = apply(&input);
    assert!(!output.contains("exports"), "{output}");
    assert!(output.contains(r#"v as "a-b""#), "{output}");
}

#[test]
fn esbuild_to_common_js_namespace_becomes_live_exports() {
    let input = format!(
        r#"
{ESBUILD_CJS_HELPERS}
var mod_exports = {{}};
__export(mod_exports, {{
  count: () => count,
  default: () => mod_default,
  reset: () => reset
}});
module.exports = __toCommonJS(mod_exports);
let count = 0;
function reset() {{
  count = 0;
}}
var mod_default = count;
"#
    );
    let output = apply(&input);
    for helper in [
        "__export",
        "__toCommonJS",
        "__copyProps",
        "__hasOwnProp",
        "mod_exports",
    ] {
        assert!(!output.contains(helper), "{helper} left in {output}");
    }
    assert!(!output.contains("module.exports"), "{output}");
    assert!(output.contains("export let count = 0"), "{output}");
    assert!(output.contains("export { reset }"), "{output}");
}

#[test]
fn esbuild_to_common_js_namespace_drops_the_lexer_annotation() {
    // `--format=cjs` appends `0 && (module.exports = {...})` so Node's
    // cjs-module-lexer finds the names; it never runs.
    let input = format!(
        r#"
{ESBUILD_CJS_HELPERS}
var entry_exports = {{}};
__export(entry_exports, {{
  get: () => get
}});
module.exports = __toCommonJS(entry_exports);
function get() {{
  return 1;
}}
// Annotate the CommonJS export names for ESM import in node:
0 && (module.exports = {{
  get
}});
"#
    );
    let output = apply(&input);
    assert!(!output.contains("module"), "{output}");
    assert!(!output.contains("__toCommonJS"), "{output}");
    assert!(output.contains("export { get }"), "{output}");
}

#[test]
fn minified_esbuild_to_common_js_namespace_becomes_live_exports() {
    let input = r#"var n=Object.defineProperty;var u=Object.getOwnPropertyDescriptor;var x=Object.getOwnPropertyNames;var s=Object.prototype.hasOwnProperty;var b=(t,r)=>{for(var o in r)n(t,o,{get:r[o],enumerable:!0})},c=(t,r,o,p)=>{if(r&&typeof r=="object"||typeof r=="function")for(let e of x(r))!s.call(t,e)&&e!==o&&n(t,e,{get:()=>r[e],enumerable:!(p=u(r,e))||p.enumerable});return t};var h=t=>c(n({},"__esModule",{value:!0}),t);var k={};b(k,{get:()=>j});module.exports=h(k);function j(){return 1}0&&(module.exports={get});"#;
    let output = apply(input);
    assert!(!output.contains("module"), "{output}");
    assert!(output.contains("export function get()"), "{output}");
}

#[test]
fn lexer_annotation_stays_when_the_namespace_stays() {
    let input = format!(
        r#"
{ESBUILD_CJS_HELPERS}
var mod_exports = {{}};
__export(mod_exports, {{
  count: () => count
}});
module.exports = __toCommonJS(mod_exports);
let count = 0;
exports.extra = 1;
0 && (module.exports = {{
  count
}});
"#
    );
    let output = apply(&input);
    assert!(output.contains("__toCommonJS(mod_exports)"), "{output}");
    assert!(output.contains("count\n"), "{output}");
}

#[test]
fn esbuild_to_common_js_namespace_stays_when_module_reads_exports() {
    // Getters on `exports` would differ from getters on the replaced
    // `module.exports` once the module refers to `exports` itself.
    let input = format!(
        r#"
{ESBUILD_CJS_HELPERS}
var mod_exports = {{}};
__export(mod_exports, {{
  count: () => count
}});
module.exports = __toCommonJS(mod_exports);
let count = 0;
exports.extra = 1;
"#
    );
    let output = apply(&input);
    assert!(output.contains("__toCommonJS(mod_exports)"), "{output}");
}

#[test]
fn sucrase_named_export_from_becomes_reexport() {
    let input = r#"
Object.defineProperty(exports, "__esModule", {value: true}); function _createNamedExportFrom(obj, localName, importedName) { Object.defineProperty(exports, localName, {enumerable: true, configurable: true, get: () => obj[importedName]}); }
var _depjs = require('./dep.js'); _createNamedExportFrom(_depjs, 'depCount', 'depCount'); _createNamedExportFrom(_depjs, 'depDefault', 'default'); _createNamedExportFrom(_depjs, 'renamed', 'depCount');
"#;
    let expected = r#"
export { depCount } from "./dep.js";
export { default as depDefault } from "./dep.js";
export { depCount as renamed } from "./dep.js";
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn sucrase_named_export_from_keeps_call_on_written_source() {
    let input = r#"
function _createNamedExportFrom(obj, localName, importedName) { Object.defineProperty(exports, localName, {enumerable: true, configurable: true, get: () => obj[importedName]}); }
var _depjs = require('./dep.js'); _createNamedExportFrom(_depjs, 'depCount', 'depCount');
_depjs = other;
"#;
    let output = apply(input);
    assert!(output.contains("_createNamedExportFrom(_depjs"), "{output}");
}

const PARCEL_EXPORT: &str = r#"
function $parcel$export(e, n, v, s) {
  Object.defineProperty(e, n, {get: v, set: s, enumerable: true, configurable: true});
}
"#;

#[test]
fn parcel_library_exports_are_recovered() {
    // producer parcel@2.12.0, library target (outputFormat commonjs)
    let input = format!(
        r#"
function $parcel$defineInteropFlag(a) {{
  Object.defineProperty(a, '__esModule', {{value: true, configurable: true}});
}}
{PARCEL_EXPORT}
$parcel$defineInteropFlag(module.exports);
$parcel$export(module.exports, "default", () => greet);
$parcel$export(module.exports, "last", () => last);
function greet(n) {{ last = n; return "hi " + n; }}
let last = null;
"#
    );
    let expected = r#"
function greet(n) { last = n; return `hi ${n}`; }
export { greet as default };
export let last = null;
"#;
    assert_eq_normalized(&apply(&input), expected);
}

#[test]
fn parcel_export_setter_of_the_exported_binding_is_dropped() {
    // producer parcel@2.12.0, CommonJS source file
    let input = format!(
        r#"
{PARCEL_EXPORT}
$parcel$export(module.exports, "add", () => add, (v) => add = v);
var add;
add = function(a, b) {{ return a + b; }};
"#
    );
    let expected = r#"
let add;
export { add };
add = function(a, b) { return a + b; };
"#;
    assert_eq_normalized(&apply(&input), expected);
}

#[test]
fn parcel_export_setter_with_another_target_stays() {
    let input = format!(
        r#"
{PARCEL_EXPORT}
$parcel$export(module.exports, "a", () => a, (v) => b = v);
let a = 1;
let b = 2;
use(b);
"#
    );
    let output = apply(&input);
    assert!(output.contains("set: (v)=>b = v"), "{output}");
    assert!(!output.contains("export "), "{output}");
}

#[test]
fn module_that_writes_an_export_through_its_setter_stays_commonjs() {
    let input = format!(
        r#"
{PARCEL_EXPORT}
$parcel$export(module.exports, "a", () => a, (v) => a = v);
let a = 1;
module.exports.a = 5;
use(a);
"#
    );
    let output = apply(&input);
    assert!(output.contains("set: (v)=>a = v"), "{output}");
    assert!(output.contains("module.exports.a = 5"), "{output}");
    assert!(!output.contains("export "), "{output}");
}

#[test]
fn parcel_export_on_a_local_namespace_stays() {
    let input = format!(
        r#"
{PARCEL_EXPORT}
const ns = {{}};
$parcel$export(ns, "a", () => a);
$parcel$export(module.exports, "ns", () => ns);
const a = 1;
"#
    );
    let output = apply(&input);
    assert!(
        output.contains(r#"$parcel$export(ns, "a", ()=>a)"#),
        "{output}"
    );
    assert!(output.contains("export const ns = {}"), "{output}");
}

#[test]
fn parcel_export_inlined_as_a_called_function_is_recovered() {
    // producer parcel library output + webpack@5.114.5 + terser: the name is
    // written into the body
    let input = r#"
!function(e, r, n) { Object.defineProperty(e, "Ring", { get: r, set: n, enumerable: !0, configurable: !0 }); }(module.exports, () => a);
function a() { return 1; }
"#;
    let expected = r#"
export function Ring() { return 1; }
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn parcel_export_inlined_into_temporaries_is_recovered() {
    // producer parcel@2.12.0 library output + webpack@5.114.5 + terser@5.51.4
    let input = r#"
var t, r, n, o;
t = module.exports;
r = "only";
n = () => u;
Object.defineProperty(t, r, { get: n, set: o, enumerable: !0, configurable: !0 });
const u = () => 42;
"#;
    let expected = r#"
export const only = () => 42;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn parcel_export_temporaries_read_elsewhere_stay() {
    let input = r#"
var t, r, n, o;
t = module.exports;
r = "only";
n = () => u;
Object.defineProperty(t, r, { get: n, set: o, enumerable: !0, configurable: !0 });
const u = () => 42;
use(r);
"#;
    let output = apply(input);
    assert!(output.contains("Object.defineProperty(t, r"), "{output}");
}

#[test]
fn parcel_export_inlined_with_an_undefined_setter_is_recovered() {
    // producer parcel@2.12.0 library output + webpack@5.114.5 + @swc/core
    // minify
    let input = r#"
Object.defineProperty(module.exports, "only", { get: () => t, set: void 0, enumerable: !0, configurable: !0 });
let t = () => 42;
"#;
    let expected = r#"
export let only = () => 42;
"#;
    assert_eq_normalized(&apply(input), expected);
}

const SWC_INTEROP_REQUIRE_WILDCARD: &str = r#"
function _getRequireWildcardCache(nodeInterop) {
    if (typeof WeakMap !== "function") return null;
    var cacheBabelInterop = new WeakMap();
    var cacheNodeInterop = new WeakMap();
    return (_getRequireWildcardCache = function(nodeInterop) {
        return nodeInterop ? cacheNodeInterop : cacheBabelInterop;
    })(nodeInterop);
}
function _interop_require_wildcard(obj, nodeInterop) {
    if (!nodeInterop && obj && obj.__esModule) return obj;
    if (obj === null || typeof obj !== "object" && typeof obj !== "function") return {
        default: obj
    };
    var cache = _getRequireWildcardCache(nodeInterop);
    if (cache && cache.has(obj)) return cache.get(obj);
    var newObj = {
        __proto__: null
    };
    var hasPropertyDescriptor = Object.defineProperty && Object.getOwnPropertyDescriptor;
    for(var key in obj){
        if (key !== "default" && Object.prototype.hasOwnProperty.call(obj, key)) {
            var desc = hasPropertyDescriptor ? Object.getOwnPropertyDescriptor(obj, key) : null;
            if (desc && (desc.get || desc.set)) Object.defineProperty(newObj, key, desc);
            else newObj[key] = obj[key];
        }
    }
    newObj.default = obj;
    if (cache) cache.set(obj, newObj);
    return newObj;
}
"#;

#[test]
fn swc_star_and_namespace_reexport_of_one_source_are_recovered() {
    let input = format!(
        r#"
Object.defineProperty(exports, "__esModule", {{ value: true }});
{SWC_EXPORT_HELPER}
_export(exports, {{
    get ns () {{
        return _dep;
    }},
    get own () {{
        return own;
    }}
}});
var _dep = /*#__PURE__*/ _interop_require_wildcard(_export_star(require("./dep.js"), exports));
function _export_star(from, to) {{
    Object.keys(from).forEach(function(k) {{
        if (k !== "default" && !Object.prototype.hasOwnProperty.call(to, k)) {{
            Object.defineProperty(to, k, {{
                enumerable: true,
                get: function() {{
                    return from[k];
                }}
            }});
        }}
    }});
    return from;
}}
{SWC_INTEROP_REQUIRE_WILDCARD}
var own = 1;
"#
    );
    let output = apply(&input);
    assert!(!output.contains("require"), "{output}");
    assert!(!output.contains("exports"), "{output}");
    assert!(output.contains(r#"export * from "./dep.js";"#), "{output}");
    assert!(
        output.contains(r#"import * as _dep from "./dep.js";"#),
        "{output}"
    );
    assert!(output.contains("_dep as ns"), "{output}");
}

#[test]
fn namespace_export_star_needs_a_helper_that_returns_its_source() {
    // tslib's `__exportStar` returns nothing; the namespace would wrap
    // `undefined`.
    let input = r#"
var __exportStar = (this && this.__exportStar) || function(m, exports) {
    for (var p in m) if (p !== "default" && !Object.prototype.hasOwnProperty.call(exports, p)) exports[p] = m[p];
};
var tslib_1 = require("tslib");
var _dep = tslib_1.__importStar(__exportStar(require("./dep.js"), exports));
consume(_dep);
"#;
    let output = apply(input);
    assert!(!output.contains("export *"), "{output}");
}

const ESBUILD_ESM_INTEROP_HELPERS: &str = r#"
var __create = Object.create;
var __getProtoOf = Object.getPrototypeOf;
var __reExport = (target, mod, secondTarget) => (__copyProps(target, mod, "default"), secondTarget && __copyProps(secondTarget, mod, "default"));
var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {}, __copyProps(
  isNodeMode || !mod || !mod.__esModule ? __defProp(target, "default", { value: mod, enumerable: true }) : target,
  mod
));
"#;

#[test]
fn esbuild_star_and_namespace_reexports_are_recovered() {
    let input = format!(
        r#"
{ESBUILD_CJS_HELPERS}
{ESBUILD_ESM_INTEROP_HELPERS}
var mod_exports = {{}};
__export(mod_exports, {{
  ns: () => ns,
  own: () => own
}});
module.exports = __toCommonJS(mod_exports);
__reExport(mod_exports, require("./dep.js"), module.exports);
var ns = __toESM(require("./dep.js"));
const own = 1;
"#
    );
    let output = apply(&input);
    for leftover in ["require", "exports", "__reExport", "__toESM"] {
        assert!(!output.contains(leftover), "{leftover} left in {output}");
    }
    assert!(output.contains(r#"export * from "./dep.js";"#), "{output}");
    assert!(
        output.contains(r#"import * as ns from "./dep.js";"#),
        "{output}"
    );
    assert!(output.contains("export { ns }"), "{output}");
}

#[test]
fn esbuild_to_esm_is_proven_through_builtin_aliases() {
    // esbuild@0.25 `--minify` helpers, before any other rule: the helpers
    // call `Object` methods through the bundle's aliases and write `true` as
    // `!0`. UnEsm alone proves them, so the lowering does not depend on alias
    // inlining having run.
    let input = r#"
var d=Object.create;var p=Object.defineProperty;var m=Object.getOwnPropertyDescriptor;var w=Object.getOwnPropertyNames;var h=Object.getPrototypeOf,x=Object.prototype.hasOwnProperty;
var s=(r,e,n,i)=>{if(e&&typeof e=="object"||typeof e=="function")for(let o of w(e))!x.call(r,o)&&o!==n&&p(r,o,{get:()=>e[o],enumerable:!(i=m(e,o))||i.enumerable});return r};
var v=(r,e,n)=>(n=r!=null?d(h(r)):{},s(e||!r||!r.__esModule?p(n,"default",{value:r,enumerable:!0}):n,r));
var a=v(require("./dep.js"));
console.log(a.default);
"#;
    let output = render_pipeline_between(input, "UnEsm", "UnEsm");
    assert!(
        output.contains(r#"import * as a from "./dep.js";"#),
        "{output}"
    );
    for leftover in ["require", "__esModule", "getOwnPropertyNames"] {
        assert!(!output.contains(leftover), "{leftover} left in {output}");
    }
}

// The helpers of rolldown@1.0.0-beta.9 (cjs output). Each test gives
// the loop of `__copyProps`.
fn rolldown_to_esm(copy_loop: &str) -> String {
    format!(
        r#"
var __create = Object.create;
var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getProtoOf = Object.getPrototypeOf;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __copyProps = (to, from, except, desc) => {{
	if (from && typeof from === "object" || typeof from === "function") {copy_loop}
	return to;
}};
var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {{}}, __copyProps(isNodeMode || !mod || !mod.__esModule ? __defProp(target, "default", {{
	value: mod,
	enumerable: true
}}) : target, mod));
const dep = __toESM(require("dep"));
console.log(dep.default);
"#
    )
}

#[test]
fn rolldown_to_esm_is_proven_through_its_names_array() {
    let loops = [
        // rolldown@1.0.0-beta.9
        r#"for (var keys = __getOwnPropNames(from), i = 0, n = keys.length, key; i < n; i++) {
		key = keys[i];
		if (!__hasOwnProp.call(to, key) && key !== except) __defProp(to, key, {
			get: ((k) => from[k]).bind(null, key),
			enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable
		});
	}"#,
        // rolldown@1.0.0 `minify: true`
        "for(var keys=__getOwnPropNames(from),i=0,n=keys.length,key;i<n;i++)key=keys[i],!__hasOwnProp.call(to,key)&&key!==except&&__defProp(to,key,{get:(e=>from[e]).bind(null,key),enumerable:!(desc=__getOwnPropDesc(from,key))||desc.enumerable});",
        // rolldown@1.0.0-beta.1 `minify: true`
        "for(var keys=__getOwnPropNames(from),i=0,n=keys.length,key;i<n;i++)if(key=keys[i],!__hasOwnProp.call(to,key)&&key!==except)__defProp(to,key,{get:(e=>from[e]).bind(null,key),enumerable:!(desc=__getOwnPropDesc(from,key))||desc.enumerable});",
    ];
    for copy_loop in loops {
        let output = render_pipeline_between(&rolldown_to_esm(copy_loop), "UnEsm", "UnEsm");
        assert!(
            output.contains(r#"import * as dep from "dep";"#),
            "{output}"
        );
        for leftover in ["require", "__esModule", "getOwnPropertyNames"] {
            assert!(!output.contains(leftover), "{leftover} left in {output}");
        }
    }
}

#[test]
fn a_names_array_loop_that_copies_other_values_stays() {
    let loops = [
        // Every getter reads the last name: they share one `key` binding.
        "for (var keys = __getOwnPropNames(from), i = 0, n = keys.length, key; i < n; i++) { key = keys[i]; if (!__hasOwnProp.call(to, key) && key !== except) __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable }); }",
        // The first name is skipped.
        "for (var keys = __getOwnPropNames(from), i = 1, n = keys.length, key; i < n; i++) { key = keys[i]; if (!__hasOwnProp.call(to, key) && key !== except) __defProp(to, key, { get: ((k) => from[k]).bind(null, key), enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable }); }",
    ];
    for copy_loop in loops {
        let output = render_pipeline_between(&rolldown_to_esm(copy_loop), "UnEsm", "UnEsm");
        assert!(output.contains("__toESM(require("), "{output}");
    }
}

#[test]
fn esbuild_to_esm_in_node_mode_stays() {
    // `isNodeMode` makes `default` the whole module even for a module marked
    // `__esModule`, which a namespace import would not.
    let input = format!(
        r#"
{ESBUILD_CJS_HELPERS}
{ESBUILD_ESM_INTEROP_HELPERS}
var import_dep = __toESM(require("./dep.js"), 1);
console.log(import_dep.default);
"#
    );
    let output = apply(&input);
    assert!(output.contains("__toESM("), "{output}");
}

#[test]
fn sucrase_star_and_namespace_reexports_are_recovered() {
    let input = r#"
"use strict";Object.defineProperty(exports, "__esModule", {value: true}); function _interopRequireWildcard(obj) { if (obj && obj.__esModule) { return obj; } else { var newObj = {}; if (obj != null) { for (var key in obj) { if (Object.prototype.hasOwnProperty.call(obj, key)) { newObj[key] = obj[key]; } } } newObj.default = obj; return newObj; } } function _createStarExport(obj) { Object.keys(obj) .filter((key) => key !== "default" && key !== "__esModule") .forEach((key) => { if (exports.hasOwnProperty(key)) { return; } Object.defineProperty(exports, key, {enumerable: true, configurable: true, get: () => obj[key]}); }); }
var _depjs = require('./dep.js'); var _depjs2 = _interopRequireWildcard(_depjs); exports.ns = _depjs2; _createStarExport(_depjs);

 const own = 1; exports.own = own;
"#;
    let output = apply(input);
    for leftover in [
        "require",
        "exports",
        "_createStarExport",
        "_interopRequireWildcard(",
    ] {
        assert!(!output.contains(leftover), "{leftover} left in {output}");
    }
    assert!(output.contains(r#"export * from "./dep.js";"#), "{output}");
    assert!(output.contains("import * as _depjs2 from"), "{output}");
}

#[test]
fn source_only_star_helper_must_skip_default() {
    // Without the `default` filter the copy would re-export `default`,
    // which `export *` never does.
    let input = r#"
function _createStarExport(obj) { Object.keys(obj) .filter((key) => key !== "__esModule") .forEach((key) => { if (exports.hasOwnProperty(key)) { return; } Object.defineProperty(exports, key, {enumerable: true, configurable: true, get: () => obj[key]}); }); }
var _depjs = require('./dep.js'); _createStarExport(_depjs);
"#;
    let output = apply(input);
    assert!(!output.contains("export *"), "{output}");
}

#[test]
fn define_property_member_getter_rejects_member_writes() {
    let input = r#"
const dep = require("./dep.js");
dep.value = replacement;
Object.defineProperty(exports, "value", {
  enumerable: true,
  get() {
    return dep.value;
  }
});
"#;
    let output = apply(input);
    assert!(output.contains("Object.defineProperty(exports, \"value\""));
    assert!(!output.contains("export { value } from"));
}

#[test]
fn define_property_member_getter_of_escaped_require_stays_live_reexport() {
    let input = r#"
const dep = require("./dep.js");
consume(dep);
Object.defineProperty(exports, "value", {
  enumerable: true,
  get() {
    return dep.value;
  }
});
"#;
    let expected = r#"
import dep from "./dep.js";
consume(dep);
export { value } from "./dep.js";
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn define_property_member_getter_rejects_member_delete() {
    let input = r#"
const dep = require("./dep.js");
delete dep.value;
Object.defineProperty(exports, "value", {
  enumerable: true,
  get() {
    return dep.value;
  }
});
"#;
    let output = apply(input);
    assert!(output.contains("Object.defineProperty(exports, \"value\""));
    assert!(!output.contains("export { value } from"));
}

#[test]
fn define_property_member_getter_rejects_dynamic_property() {
    let input = r#"
const dep = require("./dep.js");
Object.defineProperty(exports, "value", {
  enumerable: true,
  get() {
    return dep[key];
  }
});
"#;
    let output = apply(input);
    assert!(output.contains("Object.defineProperty(exports, \"value\""));
    assert!(!output.contains("export { value } from"));
}

#[test]
fn define_property_getter_on_arbitrary_object_is_not_export() {
    let input = r#"
Object.defineProperty(moduleExports, "__esModule", {
  value: true
});
Object.defineProperty(moduleExports, "helperValue", {
  enumerable: true,
  get() {
    return helperValue;
  }
});
const helperValue = createHelperValue();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn define_property_default_getter_uses_live_export_specifier() {
    let input = r#"
const value = createValue();
Object.defineProperty(exports, "default", {
  enumerable: true,
  get() {
    return value;
  }
});
"#;
    let expected = r#"
const value = createValue();
export { value as default };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn define_property_getter_with_call_return_is_not_export() {
    let input = r#"
Object.defineProperty(exports, "value", {
  enumerable: true,
  get() {
    return compute();
  }
});
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn define_property_getter_with_unresolved_return_is_not_export() {
    let input = r#"
Object.defineProperty(exports, "value", {
  enumerable: true,
  get() {
    return globalValue;
  }
});
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn define_property_getter_with_effectful_descriptor_is_not_export() {
    let input = r#"
const value = createValue();
Object.defineProperty(exports, "value", {
  enumerable: computeEnumerable(),
  get() {
    return value;
  }
});
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn local_module_binding_not_converted_to_export() {
    let input = r#"
var module = { exports: {} };
module.exports = value;
"#;
    let output = render_pipeline_until(input, "UnEsm");
    assert_eq_normalized(&output, input);
}

#[test]
fn exports_named_same_ident() {
    let input = r#"
function foo() {}
exports.foo = foo;
"#;
    let expected = r#"
function foo() {}
export { foo };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn exports_default_prop() {
    let input = "exports.default = 42;";
    let expected = "export default 42;";
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn module_exports_default_mirror_keeps_real_default() {
    let input = r#"
exports.default = value;
module.exports = exports.default;
"#;
    let expected = "export default value;";
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn module_exports_default_mirror_blocks_unsafe_intervening_call() {
    let input = r#"
exports.default = value;
mutate(exports);
module.exports = exports.default;
"#;
    // `mutate(exports)` blocks the mirror, and the call still passes the whole
    // `exports` object after conversion, so the module stays CommonJS.
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn module_exports_default_mirror_blocks_rebinding_exports() {
    let input = r#"
exports.default = value;
exports = other;
module.exports = exports.default;
"#;
    let output = common::render_rule(input, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(&output, input);
}

#[test]
fn module_exports_default_mirror_allows_safe_intervening_aliases() {
    let input = r#"
exports.default = value;
var imported;
imported = dependency;
var alias = imported;
module.exports = exports.default;
"#;
    let expected = r#"
export default value;
let imported;
imported = dependency;
const alias = imported;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn module_exports_default_mirror_keeps_alias_value() {
    let input = r#"
const makeDefault = () => ({});
const entry = makeDefault;
exports.default = entry;
module.exports = exports.default;
"#;
    let expected = r#"
const makeDefault = () => ({});
export default makeDefault;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn export_dedup_void_init() {
    // void 0 → undefined after RemoveVoid rule, but the un_esm rule runs and detects void expr
    let input = r#"
exports.foo = void 0;
exports.foo = 1;
"#;
    let expected = "export const foo = 1;";
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn global_value_export_declares_a_local_binding() {
    // `export { window as WIN }` would name a binding the module never
    // declares. The CommonJS write copies the value, so a const does too.
    let input = r#"
exports.WIN = window;
exports.EventTarget = EventTarget;
"#;
    let expected = r#"
export const WIN = window;
const _EventTarget = EventTarget;
export { _EventTarget as EventTarget };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn void_of_a_call_is_not_an_export_sentinel() {
    // Only `void <literal>` is a placeholder. `void f()` still calls `f`, and
    // as the last write it is the export's real value.
    let input = r#"
exports.foo = void first();
exports.foo = 1;
exports.bar = void second();
"#;
    let expected = r#"
export let foo = void first();
foo = 1;
export const bar = void second();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn repeated_top_level_writes_keep_every_write() {
    // Each write is a write to the property storage, including the earlier
    // value that code between the writes can observe.
    let input = r#"
exports.foo = sideEffect1();
setup();
exports.foo = sideEffect2();
"#;
    let expected = r#"
export let foo = sideEffect1();
setup();
foo = sideEffect2();
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn dropped_default_sentinel_leaves_no_statement() {
    // Babel declares the default export with a `void 0` placeholder before
    // assigning the real value. Evaluating the placeholder has no effect.
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.default = void 0;
var _default = function (a) { return a; };
exports.default = _default;
module.exports = exports.default;
"#;
    let expected = r#"
"use strict";
const _default = function(a) {
    return a;
};
export default _default;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn dropped_sequence_default_sentinel_leaves_no_statement() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: !0 }), exports.default = void 0, exports.default = (a)=>a.b, module.exports = exports.default;
"#;
    let expected = r#"
"use strict";
export default ((a)=>a.b);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn dropped_module_exports_of_hoisted_binding_leaves_no_statement() {
    // Reading a function or `var` binding cannot throw, so the dropped
    // `exports.value = s` needs no leftover read. Without a mark,
    // `module.exports.default = r` is a property of the default.
    let input = r#"
function r(a) { return a; }
var s = 1;
module.exports = r;
module.exports.default = r;
exports.value = s;
exports.value = 2;
"#;
    let expected = r#"
function r(a) {
    return a;
}
const s = 1;
export default r;
r.default = r;
export const value = 2;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn dropped_export_keeps_read_that_can_throw() {
    // A lexical binding read can throw before initialization, and an
    // unresolved read can throw a ReferenceError. Keep both reads: the
    // default export reads `early` where the input assigned it, and without
    // a mark `module.exports.default = early` is a property of it.
    let input = r#"
module.exports = early;
let early = 1;
module.exports.default = early;
exports.other = missing;
exports.other = 2;
"#;
    let expected = r#"
export default early;
let early = 1;
early.default = early;
missing;
export const other = 2;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn non_top_level_require_unchanged() {
    // VarDeclToLetConst converts var to const since bar is never reassigned.
    let input = r#"
function fn() {
  var bar = require('bar');
}
"#;
    let expected = r#"
function fn() {
  const bar = require('bar');
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn module_exports_default_with_prop() {
    let input = "module.exports.foo = 1;";
    let expected = "export const foo = 1;";
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn exports_named_diff_ident() {
    // UnEsm produces: function bar() {} + export { bar as foo }
    // UnExportRename then renames `bar` → `foo` and promotes to `export function foo() {}`
    let input = r#"
function bar() {}
exports.foo = bar;
"#;
    let expected = r#"export function foo() {}"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn exports_default_prop_module_exports() {
    let input = "module.exports.default = 42;";
    let expected = "export default 42;";
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn webpack_export_getter_iife_becomes_named_exports() {
    let input = r#"
((exports_1, B)=>{
  for (const G in B) {
    Object.defineProperty(exports_1, G, {
      enumerable: true,
      get: B[G]
    });
  }
})(exports, {
  Foo() { return A; },
  Bar() { return B; }
});
const A = 1;
const B = 2;
if ((typeof exports.default === "function" || typeof exports.default === "object" && exports.default !== null) && exports.default.__esModule === undefined) {
  Object.defineProperty(exports.default, "__esModule", {
    value: true
  });
  Object.assign(exports.default, exports);
  module.exports = exports.default;
}
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

const DEFAULT_COMPAT_POSTAMBLE: &str = r#"
if ((typeof exports.default === "function" || typeof exports.default === "object" && exports.default !== null) && exports.default.__esModule === undefined) {
  Object.defineProperty(exports.default, "__esModule", {
    value: true
  });
  Object.assign(exports.default, exports);
  module.exports = exports.default;
}
"#;

#[test]
fn named_only_commonjs_surface_drops_dead_default_compat_postamble() {
    let input = format!(
        r#"
const answer = 42;
exports.answer = answer;
{DEFAULT_COMPAT_POSTAMBLE}
"#
    );
    let output = apply(&input);
    assert_eq_normalized(&output, "export const answer = 42;");
    assert!(
        validate_output_modules(&[("entry.js".into(), output)]).is_empty(),
        "the recovered named-only module should not retain CommonJS residuals"
    );
}

#[test]
fn logical_expression_default_compat_postamble_is_proven_after_normalization() {
    let input = r#"
const answer = 42;
exports.answer = answer;
("function" == typeof exports.default || "object" == typeof exports.default && null !== exports.default) && void 0 === exports.default.__esModule && (Object.defineProperty(exports.default, "__esModule", {
  value: true
}), Object.assign(exports.default, exports), module.exports = exports.default);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, "export const answer = 42;");
}

/// The postamble reads `exports` until the getter is converted; only then can
/// it be proven dead, so the module must not be rolled back before that.
#[test]
fn getter_exports_beside_a_dead_default_compat_postamble_convert() {
    let input = format!(
        r#"
Object.defineProperty(exports, "getLocale", {{ enumerable: true, get: function () {{ return getLocale; }} }});
function getLocale(value) {{ return false; }}
{DEFAULT_COMPAT_POSTAMBLE}
"#
    );
    let output = apply(&input);
    assert!(
        output.contains("export { getLocale }") || output.contains("export function getLocale"),
        "{output}"
    );
    assert!(!output.contains("exports"), "{output}");
}

#[test]
fn recovered_default_keeps_default_compat_postamble() {
    let input = format!(
        r#"
const answer = 42;
exports.default = answer;
{DEFAULT_COMPAT_POSTAMBLE}
"#
    );
    let output = apply(&input);
    // The postamble is not dead when a default exists, and it reads the whole
    // `exports` object, so the module stays CommonJS.
    assert!(output.contains("exports.default = answer"), "{output}");
    assert!(
        output.contains("Object.assign(exports.default, exports)")
            && output.contains("module.exports = exports.default"),
        "default-object compatibility is not dead when a default exists:\n{output}"
    );
}

#[test]
fn webpack_default_only_getter_rewrites_default_compat_postamble() {
    // A lowered `require.d` getter takes the same default-only compatibility
    // rewrite as an `Object.defineProperty` getter.
    let input = format!(
        r#"
require.d(exports, {{
  default() {{ return answer; }}
}});
const answer = 42;
{DEFAULT_COMPAT_POSTAMBLE}
"#
    );
    assert_eq_normalized(
        &apply(&input),
        r#"
const answer = 42;
export { answer as default };
if ((typeof answer === "function" || typeof answer === "object" && answer !== null) && answer.__esModule === undefined) {
    Object.defineProperty(answer, "__esModule", {
        value: true
    });
    answer.default = answer;
}
"#,
    );
}

#[test]
fn recovered_default_only_getter_rewrites_default_compat_postamble() {
    let input = r#"
Object.defineProperty(exports, "__esModule", {
  value: true
});
Object.defineProperty(exports, "default", {
  enumerable: true,
  get: function() {
    return entry;
  }
});
function entry() {}
("function" == typeof exports.default || "object" == typeof exports.default && null !== exports.default) && void 0 === exports.default.__esModule && (Object.defineProperty(exports.default, "__esModule", {
  value: true
}), Object.assign(exports.default, exports), module.exports = exports.default);
"#;

    let output = apply(input);
    assert_eq_normalized(
        &output,
        r#"
function entry() {}
export { entry as default };
if ((typeof entry === "function" || typeof entry === "object" && entry !== null) && entry.__esModule === undefined) {
    Object.defineProperty(entry, "__esModule", {
        value: true
    });
    entry.default = entry;
}
"#,
    );
    assert!(
        validate_output_modules(&[("entry.js".into(), output)]).is_empty(),
        "the rewritten default-only adapter should leave no CommonJS residual"
    );
}

/// `UnEsm` turns a require wrapped in the wildcard interop helper into a
/// namespace import before it rewrites the default-only postamble. That
/// import comes from the module's own CommonJS and adds no export, so the
/// postamble is still rewritten. Shape `wild-observed`: SWC's wildcard
/// interop around a require, then Next.js's self-replacing default tail. A
/// local helper stands in here for the helper module of a bundle.
#[test]
fn wildcard_interop_import_does_not_block_default_only_postamble_recovery() {
    let input = format!(
        r#"
Object.defineProperty(exports, "__esModule", {{
  value: true
}});
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get: function() {{
    return entry;
  }}
}});
var _dependency = _interopRequireWildcard(require("./dependency.js"));
function _interopRequireWildcard(e) {{
  if (e && e.__esModule) return e;
  if (null === e || "object" != typeof e && "function" != typeof e) return {{ default: e }};
  var r = {{}};
  for (var a in e) "default" !== a && Object.prototype.hasOwnProperty.call(e, a) && (r[a] = e[a]);
  return r.default = e, r;
}}
function entry() {{
  return _dependency.read();
}}
{DEFAULT_COMPAT_POSTAMBLE}
"#
    );

    assert_eq_normalized(
        &apply(&input),
        r#"
import * as _dependency from "./dependency.js";
function entry() {
    return _dependency.read();
}
export { entry as default };
if ((typeof entry === "function" || typeof entry === "object" && entry !== null) && entry.__esModule === undefined) {
    Object.defineProperty(entry, "__esModule", {
        value: true
    });
    entry.default = entry;
}
"#,
    );
}

#[test]
fn shadowed_exports_and_module_do_not_block_default_only_postamble_recovery() {
    let input = format!(
        r#"
Object.defineProperty(exports, "__esModule", {{
  value: true
}});
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{
    return entry;
  }}
}});
function entry(exports, module) {{
  return exports ?? module;
}}
{DEFAULT_COMPAT_POSTAMBLE}
"#
    );

    let output = apply(&input);
    assert!(!output.contains("Object.assign(exports.default, exports)"));
    assert!(!output.contains("module.exports = exports.default"));
    assert!(output.contains("export { entry as default }"));
    assert!(output.contains("entry.default = entry"));
}

#[test]
fn default_only_type_helper_is_preserved_on_the_recovered_binding() {
    let input = r#"
const typeOf = require("./typeof.js");
Object.defineProperty(exports, "default", {
  enumerable: true,
  get() {
    return entry;
  }
});
function entry() {}
if ((typeof exports.default === "function" || typeOf(exports.default) === "object" && exports.default !== null) && exports.default.__esModule === undefined) {
  Object.defineProperty(exports.default, "__esModule", {
    value: true
  });
  Object.assign(exports.default, exports);
  module.exports = exports.default;
}
"#;

    let output = apply(input);
    assert!(output.contains("typeOf(entry) === \"object\""), "{output}");
    assert!(output.contains("entry.default = entry"), "{output}");
    assert!(!output.contains("exports.default"), "{output}");
    assert!(!output.contains("module.exports"), "{output}");
}

/// A module that stays CommonJS keeps its `__esModule` marker: a consumer's
/// interop helper (`m.__esModule ? m : { default: m }`) reads it to pick the
/// default.
#[test]
fn commonjs_module_keeps_its_esmodule_marker() {
    let input = r#"
Object.defineProperty(exports, "__esModule", { value: true });
exports.default = function main() { return 1; };
var t = exports;
t.extra = 2;
"#;
    let output = apply(input);
    assert!(
        output.contains("exports.default = function main"),
        "{output}"
    );
    assert!(
        output.contains(r#"Object.defineProperty(exports, "__esModule""#),
        "{output}"
    );
}

#[test]
fn commonjs_module_keeps_a_nested_esmodule_marker() {
    let input = r#"
var api = { a: 1 };
exports.default = api;
exports.api = api;
if (typeof window === "undefined" || window !== exports) {
  Object.defineProperty(exports, "__esModule", { value: true });
} else {
  delete exports.default;
}
"#;
    let output = apply(input);
    assert!(output.contains("exports.default = api"), "{output}");
    assert!(
        output.contains(r#"Object.defineProperty(exports, "__esModule""#),
        "{output}"
    );
}

#[test]
fn converted_module_drops_top_level_and_nested_esmodule_markers() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.answer = 42;
function mark() {
  if (ready) {
    exports.__esModule = true;
  }
}
"#;
    let output = apply(input);
    assert!(output.contains("export const answer = 42"), "{output}");
    assert!(!output.contains("__esModule"), "{output}");
    assert!(!output.contains("exports"), "{output}");
}

/// `Object.assign(exports.default, exports)` copies every enumerable getter
/// in definition order, so the rewrite lists the getter bindings in that order.
/// The copy is what lets an unpacked consumer read a named export through the
/// default import (`import o from; o.useStatus()`).
#[test]
fn recovered_default_with_named_getters_rewrites_default_compat_postamble() {
    let input = r#"
Object.defineProperty(exports, "__esModule", {
  value: true
});
Object.defineProperty(exports, "default", {
  enumerable: true,
  get: function() {
    return entry;
  }
});
Object.defineProperty(exports, "useStatus", {
  enumerable: true,
  get: function() {
    return status;
  }
});
function entry() {}
function status() {}
("function" == typeof exports.default || "object" == typeof exports.default && null !== exports.default) && void 0 === exports.default.__esModule && (Object.defineProperty(exports.default, "__esModule", {
  value: true
}), Object.assign(exports.default, exports), module.exports = exports.default);
"#;

    let output = apply(input);
    assert_eq_normalized(
        &output,
        r#"
function entry() {}
export { entry as default };
export function useStatus() {}
if ((typeof entry === "function" || typeof entry === "object" && entry !== null) && entry.__esModule === undefined) {
    Object.defineProperty(entry, "__esModule", {
        value: true
    });
    Object.assign(entry, {
        default: entry,
        useStatus
    });
}
"#,
    );
    assert!(
        validate_output_modules(&[("entry.js".into(), output)]).is_empty(),
        "the rewritten adapter should leave no CommonJS residual"
    );
}

#[test]
fn default_compat_postamble_copies_named_getters_in_definition_order() {
    let input = format!(
        r#"
Object.defineProperty(exports, "answer", {{
  enumerable: true,
  get() {{ return answer; }}
}});
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
Object.defineProperty(exports, "aria-label", {{
  enumerable: true,
  get() {{ return label; }}
}});
function entry() {{}}
const answer = 42;
const label = "label";
{DEFAULT_COMPAT_POSTAMBLE}
"#
    );

    let output = apply(&input);
    assert!(
        output.contains(
            "Object.assign(entry, {\n        answer,\n        default: entry,\n        \"aria-label\": label\n    });"
        ),
        "{output}"
    );
    assert!(!output.contains("exports"), "{output}");
    assert!(!output.contains("module.exports"), "{output}");
}

/// Unminified output tests the marker with `typeof`; the rewrite keeps the
/// test as written, so that spelling is taken too.
#[test]
fn typeof_undefined_default_compat_postamble_is_taken() {
    const TYPEOF_POSTAMBLE: &str = r#"
if ((typeof exports.default === 'function' || (typeof exports.default === 'object' && exports.default !== null)) && typeof exports.default.__esModule === 'undefined') {
  Object.defineProperty(exports.default, '__esModule', { value: true });
  Object.assign(exports.default, exports);
  module.exports = exports.default;
}
"#;
    let with_default = format!(
        r#"
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
Object.defineProperty(exports, "answer", {{
  enumerable: true,
  get() {{ return answer; }}
}});
function entry() {{}}
const answer = 42;
{TYPEOF_POSTAMBLE}
"#
    );
    let output = apply(&with_default);
    assert!(
        output.contains("typeof entry.__esModule === 'undefined'"),
        "{output}"
    );
    assert!(output.contains("default: entry"), "{output}");
    assert!(!output.contains("exports"), "{output}");

    let named_only = format!("const answer = 42;\nexports.answer = answer;\n{TYPEOF_POSTAMBLE}");
    assert_eq_normalized(&apply(&named_only), "export const answer = 42;");
}

#[test]
fn non_exact_default_surfaces_keep_default_compat_postamble() {
    let cases = [
        (
            "non-enumerable named getter",
            format!(
                r#"
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
Object.defineProperty(exports, "answer", {{
  get() {{ return answer; }}
}});
function entry() {{}}
const answer = 42;
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "named re-export getter",
            format!(
                r#"
const dependency = require("./dependency.js");
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
Object.defineProperty(exports, "answer", {{
  enumerable: true,
  get() {{ return dependency.answer; }}
}});
function entry() {{}}
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "named data property",
            format!(
                r#"
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
exports.answer = 42;
function entry() {{}}
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "duplicate named getter",
            format!(
                r#"
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
Object.defineProperty(exports, "answer", {{
  enumerable: true,
  get() {{ return answer; }}
}});
Object.defineProperty(exports, "answer", {{
  enumerable: true,
  get() {{ return replacement; }}
}});
function entry() {{}}
const answer = 42;
const replacement = 43;
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "prototype getter name",
            format!(
                r#"
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
Object.defineProperty(exports, "__proto__", {{
  enumerable: true,
  get() {{ return base; }}
}});
function entry() {{}}
const base = {{}};
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "exports alias",
            format!(
                r#"
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
const publicApi = exports;
function entry() {{}}
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "other module use",
            format!(
                r#"
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
inspect(module);
function entry() {{}}
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "direct eval",
            format!(
                r#"
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
function entry() {{ eval(source); }}
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "default assignment instead of generated getter",
            format!("function entry() {{}}\nexports.default = entry;\n{DEFAULT_COMPAT_POSTAMBLE}"),
        ),
        (
            "authored ESM default",
            format!(
                "function entry() {{}}\nexport {{ entry as default }};\n{DEFAULT_COMPAT_POSTAMBLE}"
            ),
        ),
        (
            "mixed authored ESM surface",
            format!(
                r#"
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
function entry() {{}}
export const answer = 42;
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "authored import beside the generated surface",
            format!(
                r#"
import dependency from "./dependency.js";
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
function entry() {{ return dependency; }}
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "getter re-export",
            format!(
                r#"
const dependency = require("./dependency.js");
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return dependency.default; }}
}});
                {DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "shadowed Object helper",
            format!(
                r#"
const Object = customObject;
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
function entry() {{}}
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "duplicate default getter",
            format!(
                r#"
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return replacement; }}
}});
function entry() {{}}
function replacement() {{}}
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "spread default getter argument",
            format!(
                r#"
Object.defineProperty(...exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
function entry() {{}}
{DEFAULT_COMPAT_POSTAMBLE}
"#
            ),
        ),
        (
            "postamble is not final",
            format!(
                r#"
Object.defineProperty(exports, "default", {{
  enumerable: true,
  get() {{ return entry; }}
}});
function entry() {{}}
{DEFAULT_COMPAT_POSTAMBLE}
observe(entry);
"#
            ),
        ),
        (
            "postamble has an alternate branch",
            r#"
Object.defineProperty(exports, "default", {
  enumerable: true,
  get() { return entry; }
});
function entry() {}
if ((typeof exports.default === "function" || typeof exports.default === "object" && exports.default !== null) && exports.default.__esModule === undefined) {
  Object.defineProperty(exports.default, "__esModule", {
    value: true
  });
  Object.assign(exports.default, exports);
  module.exports = exports.default;
} else {
  observe(exports.default);
}
"#
            .to_string(),
        ),
        (
            "effectful compatibility descriptor",
            r#"
Object.defineProperty(exports, "default", {
  enumerable: true,
  get() { return entry; }
});
function entry() {}
if ((typeof exports.default === "function" || typeof exports.default === "object" && exports.default !== null) && exports.default.__esModule === undefined) {
  Object.defineProperty(exports.default, "__esModule", {
    value: true,
    configurable: touch(exports)
  });
  Object.assign(exports.default, exports);
  module.exports = exports.default;
}
"#
            .to_string(),
        ),
        (
            "typeof test against another type",
            r#"
Object.defineProperty(exports, "default", {
  enumerable: true,
  get() { return entry; }
});
function entry() {}
if ((typeof exports.default === "function" || typeof exports.default === "object" && exports.default !== null) && typeof exports.default.__esModule === "boolean") {
  Object.defineProperty(exports.default, "__esModule", {
    value: true
  });
  Object.assign(exports.default, exports);
  module.exports = exports.default;
}
"#
            .to_string(),
        ),
        (
            "multi-argument type helper",
            r#"
Object.defineProperty(exports, "default", {
  enumerable: true,
  get() { return entry; }
});
function entry() {}
if ((typeof exports.default === "function" || typeOf(exports.default, exports) === "object" && exports.default !== null) && exports.default.__esModule === undefined) {
  Object.defineProperty(exports.default, "__esModule", {
    value: true
  });
  Object.assign(exports.default, exports);
  module.exports = exports.default;
}
"#
            .to_string(),
        ),
        (
            "CommonJS type helper receiver",
            r#"
Object.defineProperty(exports, "default", {
  enumerable: true,
  get() { return entry; }
});
function entry() {}
if ((typeof exports.default === "function" || exports.typeOf(exports.default) === "object" && exports.default !== null) && exports.default.__esModule === undefined) {
  Object.defineProperty(exports.default, "__esModule", {
    value: true
  });
  Object.assign(exports.default, exports);
  module.exports = exports.default;
}
"#
            .to_string(),
        ),
    ];

    for (name, input) in cases {
        let output = apply(&input);
        assert!(
            output.contains("Object.assign(exports.default, exports)")
                && output.contains("module.exports = exports.default"),
            "{name} must fail closed:\n{output}"
        );
    }
}

#[test]
fn dynamic_commonjs_surfaces_keep_default_compat_postamble() {
    let cases = [
        (
            "computed write",
            format!("const name = chooseName();\nexports[name] = 1;\n{DEFAULT_COMPAT_POSTAMBLE}"),
        ),
        (
            "exports alias",
            format!("const publicApi = exports;\npublicApi.answer = 42;\n{DEFAULT_COMPAT_POSTAMBLE}"),
        ),
        (
            "hidden default descriptor",
            format!(
                "Object.defineProperty(exports, \"default\", {{ value: 42 }});\n{DEFAULT_COMPAT_POSTAMBLE}"
            ),
        ),
        (
            "dynamic getter helper",
            format!(
                "const name = chooseName();\nrequire.d(exports, name, () => 42);\n{DEFAULT_COMPAT_POSTAMBLE}"
            ),
        ),
        (
            "direct eval",
            format!("exports.answer = 42;\neval(source);\n{DEFAULT_COMPAT_POSTAMBLE}"),
        ),
        (
            "hoisted default writer",
            format!(
                "exports.answer = 42;\n{DEFAULT_COMPAT_POSTAMBLE}\nfunction installDefault() {{ exports.default = 42; }}"
            ),
        ),
        (
            "prototype reassignment",
            format!(
                "exports.__proto__ = {{ default: {{}} }};\nexports.answer = 42;\n{DEFAULT_COMPAT_POSTAMBLE}"
            ),
        ),
        (
            "legacy default getter installer",
            format!(
                "exports.answer = 42;\nexports.__defineGetter__(\"default\", () => ({{ answer: exports.answer }}));\n{DEFAULT_COMPAT_POSTAMBLE}"
            ),
        ),
    ];

    for (name, input) in cases {
        let output = apply(&input);
        assert!(
            output.contains("Object.assign(exports.default, exports)")
                && output.contains("module.exports = exports.default"),
            "{name} must fail closed:\n{output}"
        );
    }
}

#[test]
fn prototype_mutating_exports_write_stays_commonjs_residual() {
    let output = apply("exports.__proto__ = { legacy: true };\nexports.answer = 42;\n");
    assert!(
        !output.contains("export const __proto__"),
        "a prototype write is not a named export:\n{output}"
    );
    assert!(
        output.contains("exports.__proto__"),
        "the prototype write must stay visible as a residual:\n{output}"
    );
    assert!(
        output.contains("export const answer = 42"),
        "ordinary named exports still convert around the residual:\n{output}"
    );
}

#[test]
fn export_getter_map_with_prototype_mutating_name_stays_residual() {
    let input = r#"
require.d(exports, {
  __proto__() { return legacy; },
  real() { return value; }
});
const value = 1;
"#;
    let output = apply(input);
    assert!(
        output.contains("require.d(exports"),
        "converting would synthesize a prototype write for the __proto__ entry:\n{output}"
    );
    assert!(
        !output.contains("export "),
        "no partial conversion of the remaining map entries:\n{output}"
    );
}

#[test]
fn single_export_getter_with_prototype_mutating_name_stays_residual() {
    let output = apply("require.d(exports, \"__proto__\", () => 42);\n");
    assert!(
        output.contains("require.d(exports"),
        "the original own accessor definition must stay as a residual:\n{output}"
    );
}

#[test]
fn webpack_export_getter_iife_recovers_live_default_after_declaration() {
    let input = r#"
((target, getters) => {
  for (const key in getters) {
    Object.defineProperty(target, key, {
      enumerable: true,
      get: getters[key]
    });
  }
})(exports, {
  dim() { return dim; },
  default() { return logger; }
});
function dim(value) {
  return value;
}
const logger = {
  warn(value) { console.warn(value); }
};
"#;
    let output = apply(input);
    assert!(
        !output.contains("Object.defineProperty") && !output.contains("getters"),
        "the recognized getter-map helper should be removed:\n{output}"
    );
    assert!(
        output.contains("export { dim };") || output.contains("export function dim"),
        "the named getter should remain a live named export:\n{output}"
    );
    assert!(
        output.contains("export { logger as default };"),
        "the default getter should remain a live default export:\n{output}"
    );
    let declaration = output
        .find("const logger")
        .expect("logger declaration should remain");
    let export = output
        .find("export { logger as default };")
        .expect("default export should be recovered");
    assert!(
        declaration < export,
        "the default export must be deferred past its declaration:\n{output}"
    );
}

const GETTER_LOOP_IIFE: &str = r#"
((target, getters) => {
  for (const key in getters) {
    Object.defineProperty(target, key, {
      enumerable: true,
      get: getters[key]
    });
  }
})"#;

#[test]
fn webpack_getter_loop_exports_of_written_bindings_stay_live() {
    // The getters read the binding on every access, so a binding written
    // after the getter loop must not become a snapshot export.
    for (getters, rest, expected) in [
        (
            "{ Kind() { return G; } }",
            "var G; G = { A: \"a\" };",
            "var G; export { G as Kind }; G = { A: \"a\" };",
        ),
        (
            "{ Foo() { return A; } }",
            "let A = 1; function bump() { A = 2; }",
            "let A = 1; export { A as Foo }; function bump() { A = 2; }",
        ),
    ] {
        let source = format!("{GETTER_LOOP_IIFE}(exports, {getters}); {rest}");
        let output = common::render_rule(&source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, expected);
    }
}

#[test]
fn webpack_getter_loop_exports_that_are_also_read_stay_live() {
    // A read of the property sends the name through property storage unless
    // the analysis sees the getter. Declaring the export at the loop would be
    // a snapshot, and a TDZ error for a `let` declared after it.
    for (getters, rest, expected) in [
        (
            "{ Foo() { return A; } }",
            "let A = 1; function bump() { A = 2; } use(exports.Foo);",
            "let A = 1; export { A as Foo }; function bump() { A = 2; } use(A);",
        ),
        (
            "{ Foo: () => A }",
            "function read() { return exports.Foo; } const A = 1;",
            "function read() { return A; } const A = 1; export { A as Foo };",
        ),
    ] {
        let source = format!("{GETTER_LOOP_IIFE}(exports, {getters}); {rest}");
        let output = common::render_rule(&source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, expected);
    }
}

#[test]
fn webpack_getter_loop_with_a_repeated_key_stays_commonjs() {
    // The loop defines the key once, with the last getter. Lowering each
    // entry would define it twice, and the second non-configurable
    // definition throws.
    let source =
        format!("{GETTER_LOOP_IIFE}(exports, {{ Foo: () => A, Foo: () => B }}); let A = 1, B = 2;");
    let output = common::render_rule(&source, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(&output, &source);
}

#[test]
fn webpack_getter_loop_with_default_drops_the_default_compat_postamble() {
    let source = format!(
        "{GETTER_LOOP_IIFE}(exports, {{ Foo() {{ return A; }}, default() {{ return D; }} }}); let A = 1; function D() {{}}{DEFAULT_COMPAT_POSTAMBLE}"
    );
    let output = common::render_rule(&source, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(
        &output,
        "let A = 1; export { A as Foo }; function D() {} export { D as default };",
    );
}

#[test]
fn webpack_getter_default_deferred_to_end() {
    // Webpack5 export getters place the getter map at the top of the module,
    // before declarations.  Named exports are fine (live bindings), but
    // `default` exports evaluate eagerly.  The default entry must be deferred
    // to the end of the module body to avoid TDZ violations.
    let input = r#"
require.d(exports, {
  default() { return o; },
  VERSION() { return VERSION; }
});
const r = { apiBase: "https://example.com" };
const o = r;
const VERSION = "2.1.0";
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn direct_webpack_export_getters_become_named_exports() {
    let input = r#"
require.d(exports, "APP_NAME", ()=>n);
require.d(exports, "readSetting", ()=>i);
const n = "Revenue Console";
function i(t, e = null) {
  return e;
}
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn webpack_array_form_values_and_getters_become_exports() {
    // webpack 5.108+ defines `const` exports at the end of the module with an
    // array: a `0` slot is followed by the value of a data property, any
    // other slot is a getter.
    let input = r#"
require.d(exports, { f: () => f });
const limit = 1;
const config = { a: 1 };
function f() { return limit; }
let count = 0;
require.d(exports, ["cfg", 0, config, "count", () => count, "limit", 0, limit]);
"#;
    let expected = r#"
const limit = 1;
const config = {
    a: 1
};
function f() {
    return limit;
}
export { f };
export let count = 0;
export { config as cfg };
export { limit };
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn rspack_value_definitions_become_exports() {
    // rspack's `require.d(exports, getters, values)` defines each entry of
    // the third object as a data property holding its value.
    let input = r#"
const table = { a: 1 };
function f() { return table; }
require.d(exports, { f: () => f }, { table });
"#;
    let expected = r#"
const table = {
    a: 1
};
function f() {
    return table;
}
export { f };
export { table };
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn rspack_method_value_definitions_become_exports() {
    // producer @rspack/core@2.4.0 + terser `compress.unsafe_methods`, reduced
    let input = r#"
let base = "tag";
require.d(exports, { live() { return base; } }, {
  limit: 42,
  pick(a, b) { return a + b; },
  async later(a) { await a; return base; },
  *steps(n) { yield n; },
  setBase(x) { base = x; }
});
"#;
    let expected = r#"
export let live = "tag";
export const limit = 42;
export const pick = function(a, b) {
    return a + b;
};
export const later = async (a)=>{
    await a;
    return live;
};
export const steps = function*(n) {
    yield n;
};
export const setBase = function(x) {
    live = x;
};
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn webpack_getter_of_an_inlined_constant_becomes_an_export() {
    // producer terser inlines a single-use `const` into its export getter
    let input = r#"
require.r(exports);
require.d(exports, {
  limit: () => 42,
  below: () => -1,
  on: () => !0,
  tag: function () { return "tag"; },
  none() { return null; },
  missing: () => void 0,
  live: () => n
});
let n = 1;
n++;
"#;
    let expected = r#"
export let missing;
export const limit = 42;
export const below = -1;
export const on = true;
export const tag = "tag";
export const none = null;
missing = undefined;
export let live = 1;
live++;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn getter_helper_of_an_inlined_constant_becomes_an_export() {
    // The helper of Babel and SWC, and esbuild's, share the getter lowering.
    let input = r#"
function _export(target, all) {
  for (var name in all) Object.defineProperty(target, name, { enumerable: true, get: all[name] });
}
_export(exports, {
  limit: function () { return 42; },
  live: function () { return n; }
});
let n = 1;
n++;
"#;
    let expected = r#"
export const limit = 42;
export let live = 1;
live++;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn getter_returning_a_regular_expression_stays_a_getter() {
    // Each read of the getter makes a new object.
    let input = r#"
require.r(exports);
require.d(exports, { pattern: () => /a/g });
"#;
    let output = apply(input);
    assert!(
        output.contains("Object.defineProperty(exports, \"pattern\""),
        "{output}"
    );
}

#[test]
fn export_names_that_are_not_identifiers_are_quoted() {
    let input = r#"
require.r(exports);
require.d(exports, { "live-name": () => n, "0": () => 42, ok: () => n }, { "set-it": (x) => { n = x; } });
let n = 1;
"#;
    let expected = r#"
const _0 = 42;
export { _0 as "0" };
const _set_it = (x)=>{
    ok = x;
};
export { _set_it as "set-it" };
export let ok = 1;
export { ok as "live-name" };
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn getter_of_a_quoted_import_member_becomes_a_re_export() {
    let input = r#"
require.r(exports);
require.d(exports, { "mid-name": () => dep["live-name"], same: () => dep.same, "a b": () => dep["a b"] });
var dep = require("./dep.js");
"#;
    let expected = r#"
export { "live-name" as "mid-name" } from "./dep.js";
export { same } from "./dep.js";
export { "a b" } from "./dep.js";
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn commonjs_write_to_a_quoted_export_name_becomes_a_quoted_export() {
    let input = r#"
const value = make();
exports["btn-primary"] = value;
exports["btn-size"] = 12;
exports.plain = 1;
"#;
    let expected = r#"
const value = make();
export { value as "btn-primary" };
const _btn_size = 12;
export { _btn_size as "btn-size" };
export const plain = 1;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn rspack_method_value_reading_super_keeps_the_definition() {
    // hypothetical: `super` is legal in a method only.
    let input = r#"
require.d(exports, {}, { pick() { return super.toString(); } });
"#;
    let output = apply(input);
    assert!(
        output.contains("require.d(exports") && output.contains("super.toString()"),
        "{output}"
    );
}

#[test]
fn webpack_getter_returning_a_require_member_becomes_a_re_export() {
    let input = r#"
require.d(exports, ["take", () => effects.take]);
var effects = require("./effects.js");
"#;
    assert_eq_normalized(&apply(input), r#"export { take } from "./effects.js";"#);
}

#[test]
fn webpack_getter_of_unresolved_module_id_member_becomes_snapshot_after_require() {
    // A module id the unpacker could not resolve has no source to re-export
    // from; the getter's value once the require has run is what remains.
    let input = r#"
require.d(exports, { take: () => effects.take, local: () => local });
var effects = require(11111);
var other = require("./other.js");
var local = other.make();
"#;
    let expected = r#"
import other from "./other.js";
const effects = require(11111);
export const take = effects.take;
export const local = other.make();
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn webpack_getter_of_unresolved_module_id_member_stays_behind_other_code() {
    let input = r#"
require.d(exports, { take: () => effects.take, local: () => local });
var local = 1;
var effects = require(11111);
"#;
    let output = apply(input);
    assert!(
        output.contains("Object.defineProperty(exports, \"take\""),
        "{output}"
    );
    assert!(!output.contains("export const take"), "{output}");
}

#[test]
fn webpack_module_that_stays_commonjs_defines_its_exports_without_the_runtime() {
    // An aliased `exports` keeps the module CommonJS inside the conversion
    // attempt. The split output has no webpack runtime, so the getters and
    // the marker become definitions on the real `exports`.
    let input = r#"
require.r(exports);
require.d(exports, { a: () => a });
var alias = exports;
alias.extra = 1;
const a = 1;
"#;
    let output = apply(input);
    assert!(!output.contains("require."), "{output}");
    assert!(!output.contains("export "), "{output}");
    assert!(
        output.contains(r#"Object.defineProperty(exports, "__esModule", {"#),
        "{output}"
    );
    assert!(
        output.contains(r#"Object.defineProperty(exports, "a", {"#),
        "{output}"
    );
}

#[test]
fn webpack_module_reading_its_module_object_stays_commonjs() {
    // webpack 5 binds `__webpack_module__` in a harmony module as
    // `var __webpack_internal_module__ = module`. ESM has no `module`, so the
    // alias would throw on load: the module stays CommonJS, with its runtime
    // calls lowered.
    // shape: producer webpack@5.111 mode=none; names are synthetic.
    let input = r#"
require.r(exports);
var __webpack_internal_module__ = module;
const alpha = "alpha";
const host = true ? __webpack_internal_module__ : 0;
if (host) host.exports.flag = "webpack";
require.d(exports, ["alpha", 0, alpha]);
"#;
    let output = apply(input);
    assert!(!output.contains("require."), "{output}");
    assert!(!output.contains("export "), "{output}");
    assert!(output.contains("= module;"), "{output}");
    assert!(
        output.contains(r#"Object.defineProperty(exports, "__esModule", {"#),
        "{output}"
    );
    assert!(output.contains("exports.alpha = alpha;"), "{output}");
}

#[test]
fn module_testing_its_module_object_stays_commonjs() {
    // Terser folds the alias into a test of `module` itself. A plain
    // CommonJS module is gated the same way.
    for input in [
        r#"require.d(exports, { alpha: () => alpha }); const alpha = "alpha"; module && (module.exports.flag = "webpack");"#,
        r#"const dep = require("./dep"); exports.alpha = dep.alpha; register(module);"#,
    ] {
        let output = apply(input);
        assert!(!output.contains("export "), "{output}");
        assert!(!output.contains("import "), "{output}");
        assert!(!output.contains("require.d"), "{output}");
    }
}

#[test]
fn module_passing_its_module_object_inside_a_function_still_converts() {
    // Only a use while the module loads keeps it CommonJS. A dynamic-require
    // helper given `module` in a function body throws only when called,
    // here under a `try` that expects it to.
    let output = apply(
        r#"const dep = require("./dep"); function load() { try { return dep.dynamicRequire(module, "perf_hooks"); } catch (e) { return; } } exports.load = load;"#,
    );
    assert!(output.contains(r#"from "./dep""#), "{output}");
    assert!(output.contains("export { load };"), "{output}");
}

#[test]
fn module_reading_a_member_of_its_module_object_still_converts() {
    // A static member read other than `module.exports` does not use the
    // object as a value; `typeof module` is safe without the binding.
    let output = apply(
        r#"exports.alpha = 1; if (typeof module === "object" && module.hot) { module.hot.accept(); }"#,
    );
    assert!(output.contains("export const alpha = 1;"), "{output}");
}

#[test]
fn repeated_webpack_definition_keys_are_not_lowered() {
    // The runtime skips a key `exports` already owns, while a second
    // `Object.defineProperty` of the same key would throw.
    let input = r#"
require.d(exports, { a: () => a });
require.d(exports, ["a", 0, b]);
const a = 1;
const b = 2;
"#;
    let output = apply(input);
    assert!(!output.contains("defineProperty"), "{output}");
    assert_eq!(output.matches("require.d(exports").count(), 2, "{output}");
}

// shape: producer webpack@5.111.1 production concatenateModules=false +
// uglify-js@3.19.3. UglifyJS inlines a function declaration used only by
// its export getter into that getter (`inlined_export_getter_declaration`).
#[test]
fn webpack_getter_of_an_inlined_function_exports_one_declaration() {
    let input = r#"
require.d(exports, { G: () => function(e) { return "<" + e + ">"; } });
require.d(exports, ["f", 0, "provider"]);
"#;
    let expected = r#"
function G(e) {
    return `<${e}>`;
}
export { G };
export const f = "provider";
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn webpack_getter_of_an_inlined_async_or_generator_function_exports_it() {
    // shape: producer webpack@5.111.1 production concatenateModules=false +
    // uglify-js@3.19.3, from `export async function` and `export function*`.
    let input = r#"
require.d(exports, { Hh: () => async function(e) { return e; }, Jk: () => function*(e) { yield e; } });
"#;
    let output = apply(input);
    assert!(output.contains("async function Hh(e)"), "{output}");
    assert!(output.contains("function* Jk(e)"), "{output}");
    assert!(output.contains("export { Hh }"), "{output}");
    assert!(output.contains("export { Jk }"), "{output}");
    assert!(!output.contains("exports"), "{output}");
}

#[test]
fn webpack_getter_of_an_inlined_recursive_function_keeps_its_self_reference() {
    // shape: producer webpack@5.111.1 production concatenateModules=false +
    // uglify-js@3.19.3 keeps a recursive function's own name. Here the name
    // and the export name are both taken by module bindings, so the
    // declaration gets a fresh name and the self reference follows it.
    let input = r#"
require.d(exports, { fK: () => function e(r) { return r <= 1 ? 1 : r * e(r - 1); } });
var e = 5, fK = 6;
globalThis.sink = [e, fK];
"#;
    let expected = r#"
function _fK(r) {
    if (r <= 1) {
        return 1;
    }
    return r * _fK(r - 1);
}
export { _fK as fK };
const e = 5;
const fK = 6;
globalThis.sink = [
    e,
    fK
];
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn webpack_es5_getter_of_an_inlined_function_exports_the_declaration() {
    // shape: producer webpack@5.114.5 production target=[web,es5]
    // concatenateModules=false + @swc/core@1.16.32 minify, from a recursive
    // `export function flat` beside an export another statement declares.
    let input = r#"
require.d(exports, { B: function() { return function t(r) { return r > 1 ? t(r - 1) : r; }; }, K: function() { return s; } });
function s(t) { return new Set(t); }
"#;
    let expected = r#"
function B(r) {
    if (r > 1) {
        return B(r - 1);
    }
    return r;
}
export { B };
export function K(t) {
    return new Set(t);
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn webpack_es5_getter_that_does_more_than_return_a_function_stays() {
    // shape: hypothetical. An async getter returns a promise, and a getter
    // with another statement runs it on each access.
    for getter in [
        "async function() { return function() { return 1; }; }",
        "function() { count(); return function() { return 1; }; }",
    ] {
        let input =
            format!("require.d(exports, {{ G: {getter} }});\nrequire.d(exports, [\"f\", 0, 1]);\n");
        let output = apply(&input);
        assert!(!output.contains("function G"), "{getter}: {output}");
    }
}

#[test]
fn webpack_getter_of_an_inlined_function_that_writes_its_own_name_stays_commonjs() {
    // shape: hypothetical. Assigning a function expression's own name does
    // nothing; on a declaration it would rebind the export.
    let input = r#"
require.d(exports, { G: () => function e() { e = null; return 1; } });
require.d(exports, ["f", 0, 1]);
"#;
    let output = apply(input);
    assert!(!output.contains("export "), "{output}");
    assert!(
        output.contains("Object.defineProperty(exports, \"G\""),
        "{output}"
    );
}

#[test]
fn webpack_getter_of_an_arrow_or_class_keeps_its_getter() {
    // shape: hypothetical. Only a function expression is an inlined function
    // declaration; any other value a getter returns stays in the getter.
    for (getter, kept) in [
        // The getter keeps `exports`, and the module's only runtime calls
        // lower, so it stays CommonJS with the getter in method form.
        ("() => (v) => v + 1", "return (v)=>v + 1;"),
        ("() => class {}", "return class {"),
        ("() => make()", "return make();"),
    ] {
        let input =
            format!("require.d(exports, {{ G: {getter} }});\nrequire.d(exports, [\"f\", 0, 1]);\n");
        let output = apply(&input);
        assert!(output.contains(kept), "{getter}: {output}");
        assert!(!output.contains("function G"), "{getter}: {output}");
        assert!(!output.contains("export "), "{getter}: {output}");
        assert!(!output.contains("require.d"), "{getter}: {output}");
    }
}

#[test]
fn webpack_module_with_a_leftover_exports_use_and_lowerable_runtime_calls_stays_commonjs() {
    // shape: hypothetical. `Object.assign` takes the whole `exports`, which
    // ESM does not have. `require.r` and `require.d` lower to definitions on
    // the real `exports`, so the module runs as CommonJS.
    let input = r#"
require.r(exports);
require.d(exports, { x: () => x, resolved: () => path });
const x = 1;
const path = require.resolve("./dep");
Object.assign(exports, { y: 2 });
"#;
    let output = apply(input);
    assert!(!output.contains("export "), "{output}");
    assert!(!output.contains("require.r("), "{output}");
    assert!(!output.contains("require.d"), "{output}");
    assert!(
        output.contains(r#"Object.defineProperty(exports, "__esModule", {"#),
        "{output}"
    );
    assert!(
        output.contains(r#"Object.defineProperty(exports, "x", {"#),
        "{output}"
    );
    assert!(output.contains("Object.assign(exports, {"), "{output}");
}

#[test]
fn webpack_module_with_a_leftover_exports_use_and_another_runtime_helper_stays_esm() {
    // shape: hypothetical. No CommonJS loader defines `require.p` or
    // `require.e`, so restoring CommonJS would not make the module run; the
    // converted form keeps the recovered exports.
    for helper in [
        r#"const url = require.p + "a.png";"#,
        "function load() { return require.e(1); }",
    ] {
        let input = format!(
            "require.r(exports);\nrequire.d(exports, {{ x: () => x }});\nconst x = 1;\n{helper}\nObject.assign(exports, {{ y: 2 }});\n"
        );
        let output = apply(&input);
        assert!(output.contains("export "), "{helper}: {output}");
        assert!(
            output.contains("Object.assign(exports, {"),
            "{helper}: {output}"
        );
    }
}

#[test]
fn module_with_a_leftover_exports_use_and_a_plain_require_member_stays_commonjs() {
    // shape: hypothetical. `apply`, `call`, and `bind` come from
    // `Function.prototype`, and `cache`, `main`, and `extensions` are Node's
    // own `require` properties: all work under CommonJS, so none is a bundler
    // runtime helper, and the module is restored like any other.
    for member_use in [
        "function load() { return require.apply(this, arguments); }",
        r#"function load() { return require.call(null, "./alpha"); }"#,
        r#"const load = require.bind(null, "./alpha");"#,
        r#"function forget(id) { delete require.cache[id]; return require.cache; }"#,
        "const isMain = require.main === module;",
        r#"function hook() { return require.extensions[".beta"]; }"#,
    ] {
        let input =
            format!("exports.alpha = 1;\n{member_use}\nObject.assign(exports, {{ beta: 2 }});\n");
        let output = apply(&input);
        assert!(!output.contains("export "), "{member_use}: {output}");
        assert!(
            output.contains("Object.assign(exports, {"),
            "{member_use}: {output}"
        );
    }
}

#[test]
fn webpack_module_with_a_leftover_exports_use_and_a_plain_require_member_stays_commonjs() {
    // shape: hypothetical. Alongside lowerable `require.r` and `require.d`
    // calls, a `Function.prototype` call or a Node-own `require` property
    // still runs under CommonJS.
    for member_use in [
        "function load() { return require.apply(this, arguments); }",
        "const isMain = require.main === module;",
    ] {
        let input = format!(
            "require.r(exports);\nrequire.d(exports, {{ alpha: () => alpha }});\nconst alpha = 1;\n{member_use}\nObject.assign(exports, {{ beta: 2 }});\n"
        );
        let output = apply(&input);
        assert!(!output.contains("export "), "{member_use}: {output}");
        assert!(!output.contains("require.d"), "{member_use}: {output}");
        assert!(
            output.contains(r#"Object.defineProperty(exports, "alpha", {"#),
            "{member_use}: {output}"
        );
        assert!(
            output.contains("Object.assign(exports, {"),
            "{member_use}: {output}"
        );
    }
}

#[test]
fn webpack_getter_of_an_inlined_function_also_written_stays_commonjs() {
    // shape: hypothetical. The getter is not the export's only definition,
    // so the declaration is not the export's value: the module keeps the
    // getter as the bundle defined it.
    let input = r#"
require.d(exports, { G: () => function(e) { return e; } });
require.d(exports, ["f", 0, 1]);
exports.G = 1;
"#;
    let output = apply(input);
    assert!(!output.contains("export "), "{output}");
    assert!(!output.contains("function G"), "{output}");
    assert!(!output.contains("function _G"), "{output}");
}

#[test]
fn webpack_export_getter_to_mutable_binding_stays_live() {
    let input = r#"
let value = 1;
require.d(exports, "value", () => value);
value = 2;
"#;
    let expected = r#"
export let value = 1;
value = 2;
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn direct_webpack_export_getter_member_return_does_not_leak_helper() {
    let input = r#"
const effects = require("./effects.js");
require.d(exports, "take", ()=>effects.take);
"#;
    let output = apply(input);
    assert!(
        !output.contains("require.d"),
        "webpack export getter helper should not survive:\n{output}"
    );
    insta::assert_snapshot!(output);
}

#[test]
fn direct_webpack_export_getter_map_becomes_named_exports() {
    let input = r#"
require.d(exports, {
  APP_NAME() { return n; },
  readSetting() { return i; }
});
const n = "Revenue Console";
function i(t, e = null) {
  return e;
}
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn unused_iife_with_webpack_export_getters_becomes_module_exports() {
    let input = r#"
"use strict";
((t)=>{
  require.d(exports, "VERSION", ()=>o);
  require.d(exports, "getConfig", ()=>i);
  require.d(exports, "mergeConfig", ()=>u);
  const r = {
    apiBase: "https://example.com",
    timeout: 5000
  };
  exports.default = r;
  const o = "2.1.0";
  function i(t) {
    return r[t];
  }
  function u(t) {
    return { ...r, ...t };
  }
})(require("./module-11.js"));
"#;
    let output = apply(input);
    assert!(
        !output.contains("require.d"),
        "webpack export getter helper should not survive:\n{output}"
    );
    assert!(
        output.contains("\"use strict\""),
        "the leading strict directive must survive IIFE exposure:\n{output}"
    );
    insta::assert_snapshot!(output);
}

#[test]
fn iife_with_used_param_keeps_webpack_export_getter_wrapped() {
    let input = r#"
((t)=>{
  require.d(exports, "value", ()=>t.value);
})(require("./dep.js"));
"#;
    let output = apply(input);
    assert!(
        output.contains("require.d"),
        "webpack export getter should stay wrapped when the IIFE param is used:\n{output}"
    );
    insta::assert_snapshot!(output);
}

#[test]
fn webpack_export_getter_iife_keeps_non_compat_if_block() {
    let input = r#"
((exports_1, B)=>{
  for (const G in B) {
    Object.defineProperty(exports_1, G, {
      enumerable: true,
      get: B[G]
    });
  }
})(exports, {
  Foo() { return A; }
});
const A = 1;
if (flag) {
  Object.defineProperty(exports.default, "__esModule", {
    value: true
  });
  Object.assign(exports.default, exports);
  module.exports = exports.default;
}
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn void_only_export_is_an_uninitialized_export() {
    // TypeScript emits only the sentinel for `export let foo;`. The property
    // exists, so an importer of `foo` must still link.
    let input = "exports.foo = void 0;";
    let expected = "export let foo;";
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn self_ref_pattern_removed() {
    let input = "module.exports.default = module.exports;";
    let expected = "";
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn coupled_lazy_default_helper_uses_live_binding_and_preserves_self_mirrors() {
    let input = r#"
function helper(value) {
  module.exports = helper = (next) => typeof next;
  module.exports.default = module.exports;
  return helper(value);
}
module.exports = helper;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    let expected = r#"
function helper(value) {
  helper = next => typeof next;
  helper.default = helper;
  return helper(value);
}
export { helper as default };
helper.default = helper;
"#;
    assert_eq_normalized(&output, expected);
    assert!(
        validate_output_modules(&[("entry.js".into(), output)]).is_empty(),
        "the recovered live default should be a valid ESM module"
    );
}

#[test]
fn coupled_lazy_default_helper_ignores_shadowed_module_bindings() {
    let input = r#"
function helper(value) {
  {
    const module = { exports: "local" };
    consume(module.exports);
  }
  module.exports = helper = (next) => next;
  module.exports.default = module.exports;
  return helper(value);
}
module.exports = helper;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("consume(module.exports)"),
        "a lexically shadowed module binding must remain untouched:\n{output}"
    );
    assert_eq!(
        output.matches("module.exports").count(),
        1,
        "only the shadowed local read should remain:\n{output}"
    );
    assert!(output.contains("export { helper as default }"), "{output}");
}

#[test]
fn coupled_lazy_default_helper_handles_mutually_exclusive_replacements() {
    let input = r#"
function helper(value) {
  if (supportsFastPath) {
    module.exports = helper = fastPath;
  } else {
    module.exports = helper = slowPath;
  }
  module.exports.default = module.exports;
  return helper(value);
}
module.exports = helper;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    assert!(
        !output.contains("module.exports"),
        "every whole-value replacement is coupled to the same helper binding:\n{output}"
    );
    assert!(
        output.contains("helper = fastPath") && output.contains("helper = slowPath"),
        "both runtime branches must keep their original binding updates:\n{output}"
    );
    assert!(output.contains("export { helper as default }"), "{output}");
}

#[test]
fn coupled_lazy_default_helper_handles_called_sequence_value() {
    let input = r#"
function helper() {
  return (module.exports = helper = () => true,
    module.exports.__esModule = true,
    module.exports.default = module.exports)();
}
module.exports = helper;
module.exports.__esModule = true;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    assert!(
        !output.contains("module.exports"),
        "the called sequence should use the proven coupled binding:\n{output}"
    );
    assert!(
        output.contains("helper.__esModule = true"),
        "a nested marker that is part of the runtime value must stay observable:\n{output}"
    );
    assert!(output.contains("export { helper as default }"), "{output}");
}

#[test]
fn coupled_lazy_default_helper_fails_closed_on_uncoupled_module_replacement() {
    let input = r#"
function helper(value) {
  module.exports = chooseOtherValue();
  module.exports.default = module.exports;
  return value;
}
module.exports = helper;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("module.exports = chooseOtherValue()")
            && output.contains("module.exports.default = module.exports"),
        "an uncoupled CommonJS replacement must remain visible:\n{output}"
    );
    assert!(
        !output.contains("export { helper as default }"),
        "the ordinary snapshot default must not be upgraded without coupling proof:\n{output}"
    );
}

#[test]
fn coupled_lazy_default_helper_fails_closed_on_independent_binding_write() {
    let input = r#"
function helper(value) {
  helper = chooseOtherValue();
  module.exports = helper = (next) => next;
  module.exports.default = module.exports;
  return helper(value);
}
module.exports = helper;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("module.exports"),
        "the helper and CommonJS value can diverge before the coupled write:\n{output}"
    );
    assert!(!output.contains("export { helper as default }"), "{output}");
}

#[test]
fn coupled_lazy_default_helper_fails_closed_on_direct_eval() {
    let input = r#"
function helper(value) {
  eval(source);
  module.exports = helper = (next) => next;
  module.exports.default = module.exports;
  return helper(value);
}
module.exports = helper;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("module.exports"),
        "direct eval can observe or mutate both candidate identities:\n{output}"
    );
    assert!(!output.contains("export { helper as default }"), "{output}");
}

#[test]
fn coupled_lazy_default_helper_fails_closed_on_receiver_sensitive_call() {
    let input = r#"
function helper(value) {
  module.exports = helper = (next) => next;
  module.exports.default = module.exports;
  return module.exports(value);
}
module.exports = helper;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("module.exports(value)"),
        "a direct member call supplies the CommonJS module as `this`:\n{output}"
    );
    assert!(!output.contains("export { helper as default }"), "{output}");
}

#[test]
fn coupled_lazy_default_helper_fails_closed_on_exports_alias_use() {
    let input = r#"
function helper(value) {
  module.exports = helper = (next) => next;
  exports.alias = helper;
  module.exports.default = module.exports;
  return helper(value);
}
module.exports = helper;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("module.exports"),
        "exports still names the initial object after module.exports is replaced:\n{output}"
    );
    assert!(!output.contains("export { helper as default }"), "{output}");
}

#[test]
fn existing_import_absorbed() {
    let input = r#"
import { a } from 'foo';
var { b } = require('foo');
"#;
    let expected = r#"import { a, b } from "foo";"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn compound_assign_not_transformed() {
    // module.exports += 1 should NOT be transformed
    let input = "module.exports += 1;";
    let expected = "module.exports += 1;";
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn bracket_notation_module_exports_transformed() {
    // module["exports"] is normalized to module.exports by UnBracketNotation,
    // then converted to ESM by UnEsm
    let input = r#"module["exports"] = 1;"#;
    let expected = "export default 1;";
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn export_name_takes_priority_over_conflicting_local() {
    // When exports.a = expr and `a` is already a local binding,
    // the local should be renamed so the export keeps the clean name.
    let input = r#"
var a = 0;
exports.a = function(x) { return a + x; };
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn export_conflict_rename_avoids_nested_shadow_capture() {
    let input = r#"
var a = 0;
function f(_a) { return a + _a; }
exports.a = function(x) { return a + f(x); };
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn export_conflict_rename_preserves_object_pattern_key() {
    let input = r#"
var obj = { a: 1 };
var { a } = obj;
exports.a = function(x) { return a + x; };
"#;
    let output = render_pipeline_until(input, "UnEsm");
    // Destructuring must produce `{ a: _a }`, not `{ _a }` — the property key stays `a`.
    insta::assert_snapshot!(output);
}

/// A `var` in a module-level `for` head binds at module scope, so it must
/// yield the export name like a top-level declaration. Shape: producer
/// webpack@4.47.0 production, target node, concatenateModules off, Terser
/// (webpack's default minimizer), an `export default function` module whose
/// hoisted locals Terser folds into the loop head; the input is that
/// module's factory body with its `exports` parameter named. Wild-observed.
#[test]
fn export_conflict_renames_var_declared_in_for_head() {
    let input = r#"
"use strict";for(var n=new Map,o=0,i=0,u=0,c=Number(process.env.TABLE_LIMIT||64),a=[],f=0;f<12;++f)a.push(3*f+1);function l(e){if(n.size>c&&(n.clear(),u++),n.has(e))return o++,n.get(e);i++;var r=a[e];return n.set(e,r),r}exports.a=function(e,r,t){return e.slice(r,t).map(l).join("-")+o+i+u};
"#;
    let output = render_pipeline(input);
    assert_eq_normalized(
        &output,
        r#"
const map = new Map;
let o = 0;
let i = 0;
let u = 0;
const c = Number(process.env.TABLE_LIMIT || 64);
const _a = [];
for (let f = 0; f < 12; ++f) {
    _a.push(3 * f + 1);
}
function l(e) {
    if (map.size > c) {
        map.clear();
        u++;
    }
    if (map.has(e)) {
        o++;
        return map.get(e);
    }
    i++;
    const r = _a[e];
    map.set(e, r);
    return r;
}
export const a = function(e, r, t) {
    return e.slice(r, t).map(l).join("-") + o + i + u;
};
"#,
    );
}

/// The same collision through every other module-level statement that can
/// hold a `var`; a `var` inside a nested function keeps its name.
#[test]
fn export_conflict_renames_var_nested_in_module_statements() {
    let input = r#"
if (globalThis.flag) var A = 1;
try { var b = globalThis.x; } catch (e) {}
for (var [c] of globalThis.rows) ;
label: { var e = 5; }
function f() { var d = 2; return d + A + b + c + e; }
exports.A = globalThis.flag ? class {} : null;
exports.b = function () { return f(); };
exports.c = function () { return 3; };
exports.d = function () { return 4; };
exports.e = function () { return 5; };
"#;
    let output = render_pipeline_until(input, "UnEsm");
    assert_eq_normalized(
        &output,
        r#"
if (globalThis.flag) {
    var _A = 1;
}
try {
    var _b = globalThis.x;
} catch (e) {}
for (var [_c] of globalThis.rows);
label: {
    var _e = 5;
}
function f() {
    var d = 2;
    return d + _A + _b + _c + _e;
}
export const A = globalThis.flag ? class {
} : null;
export const b = function() {
    return f();
};
export const c = function() {
    return 3;
};
export const d = function() {
    return 4;
};
export const e = function() {
    return 5;
};
"#,
    );
}

#[test]
fn no_rename_when_export_name_is_free() {
    // No conflict — export name is not used by any local binding
    let input = r#"
var b = 0;
exports.a = function(x) { return b + x; };
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn reserved_named_export_uses_safe_local_binding() {
    let input = r#"
exports.eval = function(source) {
    return eval(source);
};
exports.in = 1;
"#;
    let expected = r#"
var _eval = function(source) {
    return eval(source);
};
export { _eval as eval };
var _in = 1;
export { _in as in };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn named_export_does_not_capture_existing_global_reference() {
    let input = r#"
var marker = typeof runtime !== "undefined" && runtime.pid ? runtime.pid : "";
module.exports = function() {
    return marker;
};
module.exports.runtime = function() {
    return marker;
};
"#;
    // The default carries `runtime` too, as the required function did.
    let expected = r#"
const marker = typeof runtime !== "undefined" && runtime.pid ? runtime.pid : "";
const _default = function() {
    return marker;
};
export default _default;
const _runtime = _default.runtime = function() {
    return marker;
};
export { _runtime as runtime };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn compound_exports_assignment_in_var_decl() {
    // var s = exports.history = expr → split into var s = expr + export { s as history }
    let input = r#"
var s = exports.history = createBrowserHistory();
use(s);
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn compound_exports_same_name_merges_to_export_decl() {
    // var SessionContext = exports.SessionContext = expr
    // → export var SessionContext = expr (merge preserves original decl kind)
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.SessionContext = void 0;
var SessionContext = exports.SessionContext = React.createContext(undefined);
use(SessionContext);
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn compound_exports_declarator_exports_one_binding() {
    for (source, expected) in [
        // The local is written later: the export is a snapshot of the first
        // value, next to the local declaration.
        (
            "var s = exports.history = create(); s = 2; use(s);",
            "var s = create(); export const history = s; s = 2; use(s);",
        ),
        // The property is written later: the export is the property's own
        // binding, declared by the first write.
        (
            "var s = exports.history = create(); exports.history = 3;",
            "export var history = create(); history = 3;",
        ),
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, expected);
    }
}

// ============================================================
// Require hoisting from complex expressions
// ============================================================

#[test]
fn hoist_require_from_seq_expr_in_export_default() {
    let input = r#"
let i;
export default (i = require("./a.js"), require("./b.js"), i.foo);
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn hoist_require_call_invocation() {
    let input = r#"
export default require("./factory.js")();
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn inline_conditional_interop_to_import() {
    let input = r#"
let i;
const a = (i = require("./react.js")) && i.__esModule ? i : { default: i };
console.log(a);
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn inline_conditional_interop_default_only_to_default_import() {
    let input = r#"
let n;
const r = (n = require("./base.js")) && n.__esModule ? n : { default: n };
function build() {
  return factory(r.default);
}
"#;
    let expected = r#"
import r from "./base.js";
let n;
function build() {
  return factory(r);
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);

    let expected_final = r#"
import base from "./base.js";
function build() {
  return factory(base);
}
"#;
    assert_eq_normalized(&render_pipeline(input), expected_final);
}

#[test]
fn inline_conditional_interop_default_recovery_is_binding_aware() {
    let input = r#"
let n;
const r = (n = require("./dep.js")) && n.__esModule ? n : { default: n };
function read(r) {
  return r.default;
}
consume(r.default, read(other()));
"#;
    let expected = r#"
import r from "./dep.js";
let n;
function read(r) {
  return r.default;
}
consume(r, read(other()));
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn inline_conditional_interop_default_recovery_handles_optional_member_read() {
    let input = r#"
let n;
const r = (n = require("./dep.js")) && n.__esModule ? n : { default: n };
consume(r?.default);
"#;
    let output = apply(input);
    assert!(
        !output.contains(".default") || !output.contains("import r from"),
        "default-only recovery must rewrite every accepted access: {output}"
    );
}

#[test]
fn inline_conditional_interop_default_recovery_rejects_mixed_wrapper_uses() {
    let input = r#"
let n;
const r = (n = require("./dep.js")) && n.__esModule ? n : { default: n };
consume(r.default, r);
"#;
    let output = apply(input);
    assert!(
        output.contains("consume(r.default, r)"),
        "a wrapper that escapes must keep its Babel interop semantics: {output}"
    );
}

#[test]
fn inline_conditional_interop_default_recovery_rejects_writes() {
    let input = r#"
let n;
const r = (n = require("./dep.js")) && n.__esModule ? n : { default: n };
r.default = replacement;
"#;
    let output = apply(input);
    assert!(
        output.contains(".default = replacement") && !output.contains("import r from"),
        "a written wrapper property must not use the default-only recovery: {output}"
    );
}

#[test]
fn inline_conditional_interop_default_recovery_rejects_dynamic_properties() {
    let input = r#"
let n;
const r = (n = require("./dep.js")) && n.__esModule ? n : { default: n };
consume(r[key]);
"#;
    let output = apply(input);
    assert!(
        output.contains("[key]") && !output.contains("import r from"),
        "a dynamically accessed wrapper must not use the default-only recovery: {output}"
    );
}

#[test]
fn inline_conditional_interop_default_recovery_rejects_used_require_temp() {
    let input = r#"
let n;
const r = (n = require("./dep.js")) && n.__esModule ? n : { default: n };
consume(r.default, n);
"#;
    let output = apply(input);
    assert!(
        output.contains("n = _n")
            && output.contains("consume(n.default, n)")
            && !output.contains("import r from"),
        "a require temp used outside the helper must keep its assignment: {output}"
    );
}

#[test]
fn inline_conditional_interop_default_recovery_preserves_late_let_tdz() {
    let input = r#"
const r = (n = require("./dep.js")) && n.__esModule ? n : { default: n };
let n;
consume(r.default);
"#;
    let expected = r#"
import _n from "./dep.js";
n = _n;
const r = n;
let n;
consume(r.default);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn inline_conditional_interop_rejects_mismatched_shape() {
    let input = r#"
let i;
let j;
const a = (i = require("./react.js")) && j.__esModule ? i : { default: j };
"#;
    let output = apply(input);
    assert!(
        output.contains("require(\"./react.js\")") && output.contains("j.__esModule"),
        "mismatched inline conditional should not be hoisted as Babel interop: {output}"
    );
}

#[test]
fn plain_export_default_require_not_hoisted() {
    // export default require("...") should NOT be hoisted — it's a valid re-export
    // that namespace_decomposition can see through.
    let input = r#"
export default require("./module.js");
"#;
    let output = apply(input);
    insta::assert_snapshot!(output);
}

#[test]
fn coupled_lazy_default_helper_fails_closed_on_compound_module_write() {
    // `*=` reads module.exports before writing; deleting the read-modify-
    // write is not a coupled replacement.
    let input = r#"
function helper(value) {
  module.exports *= helper = (next) => next;
  module.exports.default = module.exports;
  return helper(value);
}
module.exports = helper;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("module.exports *="),
        "a compound CommonJS write must remain visible:\n{output}"
    );
    assert!(
        !output.contains("export { helper as default }"),
        "compound writes must fail the coupling proof:\n{output}"
    );
}

#[test]
fn coupled_lazy_default_helper_fails_closed_on_logical_module_write() {
    // `||=` only evaluates its right side when module.exports is falsy;
    // the original never reassigns the helper here.
    let input = r#"
function helper(value) {
  module.exports ||= helper = (next) => next;
  module.exports.default = module.exports;
  return helper(value);
}
module.exports = helper;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("module.exports ||="),
        "a conditional CommonJS write must remain visible:\n{output}"
    );
    assert!(
        !output.contains("export { helper as default }"),
        "logical assignment must fail the coupling proof:\n{output}"
    );
}

#[test]
fn coupled_lazy_default_helper_fails_closed_on_optional_chained_module_use() {
    // The rewriter substitutes only plain `module.exports` members; an
    // optional-chained access would survive as an orphaned free `module`.
    let input = r#"
function helper(value) {
  module.exports = helper = (next) => next;
  module.exports.default = module.exports;
  return module?.exports(value);
}
module.exports = helper;
module.exports.default = module.exports;
"#;
    let output = apply(input);
    assert!(
        output.contains("module.exports = helper"),
        "the coupled write must stay when an optional-chained use exists:\n{output}"
    );
    assert!(
        !output.contains("export { helper as default }"),
        "optional-chained module access must fail the coupling proof:\n{output}"
    );
}

// ---------------------------------------------------------------------------
// Top-level Call args: require("mod").Name → named import
//
// Producer: a CJS compiler emits a static `require(mod).Name` as a direct
// argument of an immediately-evaluated top-level call (typically an IIFE).
// UnEsm already converts `var x = require("mod").Name` via NamedProp; this
// shape never reached that classifier. `.default` args use a parallel pass.
// ---------------------------------------------------------------------------

fn apply_unesm(input: &str) -> String {
    render_pipeline_until(input, "UnEsm")
}

#[test]
fn toplevel_iife_require_named_member_arg_to_named_import() {
    let input = r#"
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
import { UIBase } from "./UIBase.js";
(function (base) {
  use(base);
})(UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
    assert!(
        !output.contains("require("),
        "the hoisted named member must become an import:\n{output}"
    );
}

#[test]
fn toplevel_iife_require_named_member_arg_survives_later_rules() {
    let input = r#"
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let output = apply(input);
    assert!(
        output.contains("import { UIBase } from \"./UIBase.js\"") && !output.contains("require("),
        "later rules must keep the named import:\n{output}"
    );
}

#[test]
fn toplevel_var_init_iife_require_named_member_arg_to_named_import() {
    let input = r#"
var Child = (function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
import { UIBase } from "./UIBase.js";
var Child = function (base) {
  use(base);
}(UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_iife_computed_ident_require_named_member_arg_to_named_import() {
    // UnBracketNotation may already fold this to `.UIBase`; UnEsm must still
    // accept `is_ident_prop` computed strings if the member survives.
    let input = r#"
(function (base) {
  use(base);
})(require("./UIBase.js")["UIBase"]);
"#;
    let expected = r#"
import { UIBase } from "./UIBase.js";
(function (base) {
  use(base);
})(UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_arg_reuses_existing_named_prop() {
    let input = r#"
var UIBase = require("./UIBase.js").UIBase;
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
import { UIBase } from "./UIBase.js";
(function (base) {
  use(base);
})(UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_arg_reuses_existing_named_prop_through_full_pipeline() {
    // Replacing the argument with make_ident() would drop the resolved ctxt of
    // `var UIBase`, so DeadImports would treat the named import as unused.
    let input = r#"
var UIBase = require("./UIBase.js").UIBase;
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
import { UIBase } from "./UIBase.js";
((base) => {
  use(base);
})(UIBase);
"#;
    let output = render_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_iife_require_named_member_arg_keeps_import_through_full_pipeline() {
    let input = r#"
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
import { UIBase } from "./UIBase.js";
((base) => {
  use(base);
})(UIBase);
"#;
    let output = render_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_does_not_reuse_later_named_prop() {
    let input = r#"
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
var UIBase = require("./UIBase.js").UIBase;
var keep = require("./keep.js");
"#;
    let expected = r#"
(function(base) {
    use(base);
})(require("./UIBase.js").UIBase);
var UIBase = require("./UIBase.js").UIBase;
var keep = require("./keep.js");
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_does_not_reuse_mutated_named_prop() {
    let input = r#"
var UIBase = require("./UIBase.js").UIBase;
UIBase = other;
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
var keep = require("./keep.js");
"#;
    let output = apply_unesm(input);
    // The argument's require stays a call, so the module stays CommonJS.
    assert!(
        output.contains("})(require(\"./UIBase.js\").UIBase)")
            && output.contains("var keep = require(\"./keep.js\")"),
        "a mutated NamedProp local must not be reused as the call argument:\n{output}"
    );
}

#[test]
fn toplevel_iife_require_default_member_arg_to_default_import() {
    let input = r#"
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import keep from "./keep.js";
import UIBase from "./UIBase.js";
(function (base) {
  use(base);
})(UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
    assert!(
        !output.contains("require("),
        "the hoisted default member must become an import:\n{output}"
    );
}

#[test]
fn toplevel_require_default_member_uses_readable_fallback_for_numeric_module_name() {
    let input = r#"
(function (base) {
  use(base);
})(require("./module-42.js").default);
consume(require("./module-43.js").default);
consume(require("./module-44.js").default);
"#;
    let expected = r#"
import defaultExport from "./module-42.js";
import defaultExport_1 from "./module-43.js";
import defaultExport_2 from "./module-44.js";
(function (base) {
  use(base);
})(defaultExport);
consume(defaultExport_1);
consume(defaultExport_2);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_avoids_readable_fallback_collision() {
    let input = r#"
let defaultExport = existing;
consume(require("./module-42.js").default);
"#;
    let expected = r#"
import defaultExport_1 from "./module-42.js";
let defaultExport = existing;
consume(defaultExport_1);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_ternary_arg_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
f(cond ? require("./UIBase.js").UIBase : other);
"#;
    let expected = r#"
var keep = require("./keep.js");
f(cond ? require("./UIBase.js").UIBase : other);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_inside_then_callback_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
then(function () {
  return require("./UIBase.js").UIBase;
});
"#;
    let expected = r#"
var keep = require("./keep.js");
then(function() {
    return require("./UIBase.js").UIBase;
});
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_inside_function_body_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
function wrap() {
  (function (base) {
    use(base);
  })(require("./UIBase.js").UIBase);
}
"#;
    let expected = r#"
var keep = require("./keep.js");
function wrap() {
    (function(base) {
        use(base);
    })(require("./UIBase.js").UIBase);
}
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_dynamic_require_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require(dyn).UIBase);
"#;
    let expected = r#"
var keep = require("./keep.js");
(function(base) {
    use(base);
})(require(dyn).UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_spread_arg_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
f(...require("./UIBase.js").UIBase);
"#;
    let expected = r#"
var keep = require("./keep.js");
f(...require("./UIBase.js").UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_computed_dynamic_key_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js")[key]);
"#;
    let expected = r#"
var keep = require("./keep.js");
(function(base) {
    use(base);
})(require("./UIBase.js")[key]);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_local_require_binding_is_left_alone() {
    let input = r#"
function require(x) {
  return x;
}
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn toplevel_require_named_member_comma_expr_arg_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
(function (base) {
  use(base);
})((0, require("./UIBase.js").UIBase));
"#;
    let expected = r#"
var keep = require("./keep.js");
(function(base) {
    use(base);
})((0, require("./UIBase.js").UIBase));
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_existing_import_local() {
    let input = r#"
import { UIBase } from "./other.js";
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
import { UIBase } from "./other.js";
import keep from "./keep.js";
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_existing_let_binding() {
    let input = r#"
let UIBase = 0;
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
let UIBase = 0;
var keep = require("./keep.js");
(function(base) {
    use(base);
})(require("./UIBase.js").UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_unresolved_reference() {
    let input = r#"
observe(UIBase);
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
observe(UIBase);
var keep = require("./keep.js");
(function(base) {
    use(base);
})(require("./UIBase.js").UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_unresolved_assignment_target() {
    // The write sits in a function: a top-level global write before the
    // requires would be a hoisting barrier and keep them as calls.
    let input = r#"
function reset() { UIBase = globalValue; }
var keep = require("./keep.js");
consume(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
function reset() {
    UIBase = globalValue;
}
var keep = require("./keep.js");
consume(require("./UIBase.js").UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_unresolved_jsx_tag() {
    let input = r#"
render(<UIBase />);
var keep = require("./keep.js");
consume(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
render(<UIBase/>);
var keep = require("./keep.js");
consume(require("./UIBase.js").UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_two_sources_one_local() {
    let input = r#"
var keep = require("./keep.js");
(function (a) {
  use(a);
})(require("./A.js").A);
(function (b) {
  use(b);
})(require("./B.js").A);
"#;
    let expected = r#"
var keep = require("./keep.js");
(function(a) {
    use(a);
})(require("./A.js").A);
(function(b) {
    use(b);
})(require("./B.js").A);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_eval_of_name() {
    let input = r#"
eval("UIBase");
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
eval("UIBase");
var keep = require("./keep.js");
(function(base) {
    use(base);
})(require("./UIBase.js").UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_dynamic_eval() {
    let input = r#"
eval(source);
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").UIBase);
"#;
    let expected = r#"
eval(source);
var keep = require("./keep.js");
(function(base) {
    use(base);
})(require("./UIBase.js").UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_reserved_prop() {
    let input = r#"
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./X.js").class);
"#;
    let expected = r#"
var keep = require("./keep.js");
(function(base) {
    use(base);
})(require("./X.js").class);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_illegal_ident_prop() {
    let input = r#"
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./X.js")["foo-bar"]);
"#;
    let expected = r#"
var keep = require("./keep.js");
(function(base) {
    use(base);
})(require("./X.js")["foo-bar"]);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_invalid_unicode_ident_prop() {
    let input = r#"
var keep = require("./keep.js");
f(require("./X.js")["a²"]);
"#;
    let expected = r#"
var keep = require("./keep.js");
f(require("./X.js")["a²"]);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_early_self_read_keeps_commonjs_boundary() {
    let input = r#"
consume(require("./module-1.js").value);
exports.value = 1;
"#;
    let output = render_pipeline_until_with_filename(input, "UnEsm", "module-1.js");

    assert_eq_normalized(&output, input);
    assert!(
        !output.contains("import ") && !output.contains("export "),
        "a direct named self-read must not cross only part of its CommonJS boundary:\n{output}"
    );
}

#[test]
fn toplevel_require_named_member_fails_closed_on_provider_member_write() {
    let input = r#"
consume(require("./dep.js").UIBase);
require("./dep.js").UIBase = replacement;
consume(require("./dep.js").UIBase);
"#;
    let output = apply_unesm(input);

    assert_eq_normalized(&output, input);
}

#[test]
fn toplevel_require_named_member_fails_closed_on_other_provider_member_mutations() {
    let mutations = [
        r#"require("./dep.js").UIBase += replacement;"#,
        r#"require("./dep.js").UIBase++;"#,
        r#"delete require("./dep.js").UIBase;"#,
        r#"for (require("./dep.js").UIBase in values) {}"#,
        r#"for (require("./dep.js").UIBase of values) {}"#,
    ];

    for mutation in mutations {
        let input = format!(
            r#"
consume(require("./dep.js").UIBase);
{mutation}
consume(require("./dep.js").UIBase);
"#
        );
        let output = apply_unesm(&input);

        assert!(
            !output.contains("import { UIBase }")
                && output.matches("require(\"./dep.js\").UIBase").count() >= 2,
            "provider mutation must keep fresh member reads:\n{output}"
        );
    }
}

#[test]
fn toplevel_require_named_member_does_not_reuse_local_across_provider_member_write() {
    let input = r#"
var UIBase = require("./dep.js").UIBase;
require("./dep.js").UIBase = replacement;
consume(require("./dep.js").UIBase);
"#;
    let expected = r#"
var UIBase = require("./dep.js").UIBase;
require("./dep.js").UIBase = replacement;
consume(require("./dep.js").UIBase);
"#;
    let output = apply_unesm(input);

    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_sibling_named_import_does_not_block_recovery() {
    let input = r#"
import { keep } from "./keep.js";
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import { keep } from "./keep.js";
import UIBase from "./UIBase.js";
(function (base) {
  use(base);
})(UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_var_init_iife_require_default_member_arg_to_default_import() {
    let input = r#"
var Child = (function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import UIBase from "./UIBase.js";
var Child = function (base) {
  use(base);
}(UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_iife_computed_require_default_member_arg_to_default_import() {
    let input = r#"
(function (base) {
  use(base);
})(require("./UIBase.js")["default"]);
"#;
    let expected = r#"
import UIBase from "./UIBase.js";
(function (base) {
  use(base);
})(UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_arg_reuses_existing_default_prop() {
    let input = r#"
var UIBase = require("./UIBase.js").default;
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import UIBase from "./UIBase.js";
(function (base) {
  use(base);
})(UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_arg_reuses_existing_default_import() {
    let input = r#"
import UIBase from "./UIBase.js";
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import UIBase from "./UIBase.js";
(function (base) {
  use(base);
})(UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_promotes_type_only_import_for_runtime_value() {
    let input = r#"
import type UIBase from "./UIBase.js";
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let output = wakaru_core::decompile(
        input,
        wakaru_core::DecompileOptions {
            filename: "fixture.ts".to_string(),
            ..Default::default()
        },
    )
    .expect("TypeScript input should decompile")
    .code;
    let expected = r#"
import UIBase from "./UIBase.js";
((base) => {
  use(base);
})(UIBase);
"#;

    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_arg_reuses_existing_default_import_through_full_pipeline() {
    let input = r#"
import UIBase from "./UIBase.js";
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import UIBase from "./UIBase.js";
((base) => {
  use(base);
})(UIBase);
"#;
    let output = render_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_arg_reuses_existing_default_prop_through_full_pipeline() {
    let input = r#"
var UIBase = require("./UIBase.js").default;
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import UIBase from "./UIBase.js";
((base) => {
  use(base);
})(UIBase);
"#;
    let output = render_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_iife_require_default_member_arg_keeps_import_through_full_pipeline() {
    let input = r#"
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import UIBase from "./UIBase.js";
((base) => {
  use(base);
})(UIBase);
"#;
    let output = render_pipeline(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_shares_local_across_same_source_args() {
    let input = r#"
(function (first) {
  use(first);
})(require("./UIBase.js").default);
(function (second) {
  use(second);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import UIBase from "./UIBase.js";
(function (first) {
  use(first);
})(UIBase);
(function (second) {
  use(second);
})(UIBase);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_falls_back_when_basename_matches_import() {
    let input = r#"
import { UIBase } from "./other.js";
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import { UIBase } from "./other.js";
import keep from "./keep.js";
import defaultExport from "./UIBase.js";
(function (base) {
  use(base);
})(defaultExport);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_falls_back_when_basename_matches_let() {
    let input = r#"
let UIBase = 0;
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import keep from "./keep.js";
import defaultExport from "./UIBase.js";
let UIBase = 0;
(function (base) {
  use(base);
})(defaultExport);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_falls_back_when_basename_is_unresolved() {
    let input = r#"
observe(UIBase);
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import keep from "./keep.js";
import defaultExport from "./UIBase.js";
observe(UIBase);
(function (base) {
  use(base);
})(defaultExport);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_falls_back_for_unresolved_assignment_target() {
    let input = r#"
function reset() { UIBase = globalValue; }
consume(require("./UIBase.js").default);
"#;
    let expected = r#"
import defaultExport from "./UIBase.js";
function reset() { UIBase = globalValue; }
consume(defaultExport);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_falls_back_for_named_default_declaration() {
    let input = r#"
export default function UIBase() {}
consume(require("./UIBase.js").default);
"#;
    let expected = r#"
import defaultExport from "./UIBase.js";
export default function UIBase() {}
consume(defaultExport);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_ternary_arg_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
f(cond ? require("./UIBase.js").default : other);
"#;
    let expected = r#"
var keep = require("./keep.js");
f(cond ? require("./UIBase.js").default : other);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_inside_then_callback_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
then(function () {
  return require("./UIBase.js").default;
});
"#;
    let expected = r#"
var keep = require("./keep.js");
then(function() {
    return require("./UIBase.js").default;
});
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_inside_function_body_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
function wrap() {
  (function (base) {
    use(base);
  })(require("./UIBase.js").default);
}
"#;
    let expected = r#"
var keep = require("./keep.js");
function wrap() {
    (function(base) {
        use(base);
    })(require("./UIBase.js").default);
}
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_dynamic_require_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require(dyn).default);
"#;
    let expected = r#"
var keep = require("./keep.js");
(function(base) {
    use(base);
})(require(dyn).default);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_spread_arg_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
f(...require("./UIBase.js").default);
"#;
    let expected = r#"
var keep = require("./keep.js");
f(...require("./UIBase.js").default);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_local_require_binding_is_left_alone() {
    let input = r#"
function require(x) {
  return x;
}
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn toplevel_require_default_member_comma_expr_arg_is_left_alone() {
    let input = r#"
var keep = require("./keep.js");
(function (base) {
  use(base);
})((0, require("./UIBase.js").default));
"#;
    let expected = r#"
var keep = require("./keep.js");
(function(base) {
    use(base);
})((0, require("./UIBase.js").default));
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_fails_closed_on_unknown_eval() {
    let input = r#"
eval(source);
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
eval(source);
var keep = require("./keep.js");
(function(base) {
    use(base);
})(require("./UIBase.js").default);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_falls_back_when_eval_mentions_basename() {
    let input = r#"
eval("UIBase");
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import keep from "./keep.js";
import defaultExport from "./UIBase.js";
eval("UIBase");
(function (base) {
  use(base);
})(defaultExport);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_fails_closed_on_eval_of_synthetic_name() {
    let input = r#"
import { UIBase } from "./other.js";
eval("defaultExport");
var keep = require("./keep.js");
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let expected = r#"
import { UIBase } from "./other.js";
import keep from "./keep.js";
eval("defaultExport");
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_early_self_read_keeps_commonjs_boundary() {
    let input = r#"
consume(require("./module-1.js").default);
exports.default = 1;
"#;
    let output = render_pipeline_until_with_filename(input, "UnEsm", "module-1.js");

    assert_eq_normalized(&output, input);
    assert!(
        !output.contains("import ") && !output.contains("export "),
        "a direct default self-read must not cross only part of its CommonJS boundary:\n{output}"
    );
}

#[test]
fn toplevel_require_default_member_fails_closed_on_provider_member_write() {
    let input = r#"
consume(require("./dep.js").default);
require("./dep.js").default = replacement;
consume(require("./dep.js").default);
"#;
    let output = apply_unesm(input);

    assert_eq_normalized(&output, input);
}

#[test]
fn toplevel_require_default_member_fails_closed_on_other_provider_member_mutations() {
    let mutations = [
        r#"require("./dep.js").default += replacement;"#,
        r#"require("./dep.js").default++;"#,
        r#"delete require("./dep.js").default;"#,
        r#"for (require("./dep.js").default in values) {}"#,
        r#"for (require("./dep.js").default of values) {}"#,
    ];

    for mutation in mutations {
        let input = format!(
            r#"
consume(require("./dep.js").default);
{mutation}
consume(require("./dep.js").default);
"#
        );
        let output = apply_unesm(&input);

        assert!(
            !output.contains("import ")
                && output.matches("require(\"./dep.js\").default").count() >= 2,
            "provider mutation must keep fresh default member reads:\n{output}"
        );
    }
}

#[test]
fn toplevel_require_default_member_does_not_reuse_later_default_prop() {
    let input = r#"
(function (base) {
  use(base);
})(require("./UIBase.js").default);
var UIBase = require("./UIBase.js").default;
var keep = require("./keep.js");
"#;
    let expected = r#"
import defaultExport from "./UIBase.js";
import UIBase from "./UIBase.js";
import keep from "./keep.js";
(function (base) {
  use(base);
})(defaultExport);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_does_not_reuse_mutated_default_prop() {
    let input = r#"
var UIBase = require("./UIBase.js").default;
UIBase = other;
(function (base) {
  use(base);
})(require("./UIBase.js").default);
var keep = require("./keep.js");
"#;
    let expected = r#"
import _UIBase from "./UIBase.js";
import defaultExport from "./UIBase.js";
import keep from "./keep.js";
var UIBase = _UIBase;
UIBase = other;
(function (base) {
  use(base);
})(defaultExport);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_skips_written_binding_and_reuses_later_stable() {
    // Basename UIBase is taken and eval mentions `defaultExport`, so recovery is
    // only possible by reusing the later unwritten DefaultProp.
    let input = r#"
import { UIBase } from "./other.js";
eval("defaultExport");
var keep = require("./keep.js");
var poisoned = require("./UIBase.js").default;
poisoned = other;
var helper = require("./UIBase.js").default;
(function (base) {
  use(base);
})(require("./UIBase.js").default);
"#;
    let output = apply_unesm(input);
    assert!(
        output.contains("import keep from \"./keep.js\"")
            && output.contains("import helper from \"./UIBase.js\"")
            && output.contains("})(helper)")
            && !output.contains("require(\"./UIBase.js\").default"),
        "a later unwritten DefaultProp must still be reusable after a mutated one:\n{output}"
    );
}

#[test]
fn toplevel_require_default_member_does_not_reuse_local_across_provider_member_write() {
    let input = r#"
var UIBase = require("./dep.js").default;
require("./dep.js").default = replacement;
consume(require("./dep.js").default);
"#;
    let expected = r#"
var UIBase = require("./dep.js").default;
require("./dep.js").default = replacement;
consume(require("./dep.js").default);
"#;
    let output = apply_unesm(input);

    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_named_member_failure_does_not_block_default_member() {
    let input = r#"
import { A } from "./other.js";
var keep = require("./keep.js");
(function (a) {
  use(a);
})(require("./A.js").A);
(function (b) {
  use(b);
})(require("./B.js").default);
"#;
    let expected = r#"
import { A } from "./other.js";
import keep from "./keep.js";
import B from "./B.js";
(function (a) {
  use(a);
})(require("./A.js").A);
(function (b) {
  use(b);
})(B);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn toplevel_require_default_member_failure_does_not_block_named_member() {
    let input = r#"
var keep = require("./keep.js");
require("./B.js").default = replacement;
(function (a) {
  use(a);
})(require("./A.js").A);
(function (b) {
  use(b);
})(require("./B.js").default);
"#;
    let expected = r#"
var keep = require("./keep.js");
require("./B.js").default = replacement;
(function(a) {
    use(a);
})(require("./A.js").A);
(function(b) {
    use(b);
})(require("./B.js").default);
"#;
    let output = apply_unesm(input);
    assert_eq_normalized(&output, expected);
}

#[test]
fn stable_default_named_write_preserves_the_object_property() {
    let input = "class Engine {} module.exports = Engine; module.exports.value = next(); observe(Engine.value);";
    let output = render_pipeline_until(input, "UnEsm");
    assert!(output.contains("Engine.value = next()"), "{output}");
    assert_eq!(output.matches("next()").count(), 1, "{output}");
    assert!(output.contains("export const value ="), "{output}");
}

#[test]
fn stable_default_duplicate_named_writes_keep_property_effects() {
    let input = "class Engine {} module.exports = Engine; module.exports.value = first(); observe(Engine.value); module.exports.value = void 0;";
    let output = render_pipeline_until(input, "UnEsm");
    assert!(output.contains("Engine.value = first()"), "{output}");
    assert!(
        output.contains("Engine.value = void 0") || output.contains("Engine.value = undefined"),
        "{output}"
    );
}

#[test]
fn swc_async_runtime_require_preserves_its_namespace_export() {
    let input = r#"var helper = require("@swc/helpers/_/_async_to_generator"); consume(helper._(unknown));"#;
    assert_eq_normalized(
        &apply_unesm(input),
        r#"import * as helper from "@swc/helpers/_/_async_to_generator"; consume(helper._(unknown));"#,
    );
}

#[test]
fn swc_async_runtime_unsafe_namespace_uses_keep_the_commonjs_boundary() {
    for effect in [
        "helper = custom;",
        "var helper = custom;",
        "helper._ = custom;",
        "delete helper._;",
        "Object.defineProperty(helper, '_', { value: custom });",
        "consume(helper);",
        "with (scope) { observe(); }",
        "eval(code);",
        "helper(unknown);",
    ] {
        let input = format!(
            r#"var helper = require("@swc/helpers/_/_async_to_generator"); {effect} exports.load = function() {{ return helper._(unknown); }};"#
        );
        assert_eq_normalized(&apply_unesm(&input), &input);
    }
}

#[test]
fn swc_async_runtime_namespace_conversion_requires_exact_unresolved_require() {
    for input in [
        r#"function require(path) { return custom; } var helper = require("@swc/helpers/_/_async_to_generator"); consume(helper._);"#,
        r#"var helper = require("@swc/helpers/_/_async_to_generator/extra"); consume(helper._);"#,
        r#"var helper = require("@swc/helpers/_/_async_to_generator", extra); consume(helper._);"#,
    ] {
        assert!(!apply_unesm(input).contains("import * as helper"));
    }
}

#[test]
fn esm_only_modules_keep_import_ordering_and_export_cleanup() {
    let input = r#"
import { first } from "a";
use(first);
import { second } from "b";
import { third } from "a";
var value = makeValue();
export { value };
var alias = value;
export default alias;
"#;
    let expected = r#"
import { first } from "a";
import { third } from "a";
import { second } from "b";
use(first);
export var value = makeValue();
export default value;
"#;
    let output = common::render_rule(input, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(&output, expected);
}

#[test]
fn chained_export_initializers_do_not_duplicate_recovered_bindings() {
    for root in ["exports", "module.exports"] {
        for value in ["void 0", "undefined"] {
            for count in [2, 3, 8] {
                let names: Vec<_> = (0..count).map(|index| format!("value{index}")).collect();
                let chain = names
                    .iter()
                    .map(|name| format!("{root}.{name} = "))
                    .collect::<String>();
                let declarations = names
                    .iter()
                    .map(|name| format!("const {name} = () => 1; {root}.{name} = {name};"))
                    .collect::<String>();
                let source = format!("{chain}{value}; {declarations} function dynamic(code) {{ return eval(code); }}");
                let once = common::render_pipeline_between(&source, "UnCurlyBraces", "UnEsm");
                let twice = common::render_pipeline_between(&once, "UnCurlyBraces", "UnEsm");
                assert_eq_normalized(&once, &twice);
                assert!(
                    !once.contains("exports."),
                    "initializer must be fully consumed: {once}"
                );
                let findings = validate_output_modules(&[("entry.js".into(), twice.clone())]);
                assert!(findings.is_empty(), "{findings:?}\n{twice}");
                for name in &names {
                    assert!(
                        twice.contains(&format!("export const {name} =")),
                        "missing value: {twice}"
                    );
                }
            }
        }
    }
}

#[test]
fn chained_export_initializers_preserve_effectful_and_shadowed_values() {
    for source in [
        "exports.left = exports.right = void sideEffect();",
        "const undefined = sideEffect(); exports.left = exports.right = undefined;",
        "const exports = {}; exports.left = exports.right = void 0;",
        "const module = { exports: {} }; module.exports.left = module.exports.right = void 0;",
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq!(
            output.matches("sideEffect()").count(),
            source.matches("sideEffect()").count(),
            "{output}"
        );
        if source.starts_with("const exports") || source.starts_with("const module") {
            assert!(
                !output.contains("export const"),
                "local objects are not CommonJS: {output}"
            );
        }
    }
}

#[test]
fn conditional_named_exports_become_live_bindings() {
    for root in ["exports", "module.exports"] {
        let source = r#"
if (flag) {
  $ROOT.current = first();
} else {
  $ROOT.current = second();
}
function read() {
  return $ROOT.current();
}
function reset() {
  $ROOT.current = third();
  return $ROOT.current;
}
exports.snapshot = read;
"#
        .replace("$ROOT", root);
        let expected = r#"
export var current;
if (flag) {
  current = first();
} else {
  current = second();
}
function read() {
  return current();
}
function reset() {
  current = third();
  return current;
}
export { read as snapshot };
"#;

        let output = common::render_rule(&source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, expected);
    }
}

#[test]
fn leading_conditional_export_sentinels_are_removed() {
    let source = r#"
"use strict";
import dependency from "./dependency.js";
function readDependency() {
  return dependency;
}
exports.current = void 0;
module.exports.ready = undefined;
if (flag) {
  exports.current = first();
  module.exports.ready = true;
} else {
  exports.current = second();
  module.exports.ready = false;
}
consume(readDependency(), exports.current, module.exports.ready);
"#;
    let expected = r#"
import dependency from "./dependency.js";
export var current;
export var ready;
"use strict";
function readDependency() {
  return dependency;
}
if (flag) {
  current = first();
  ready = true;
} else {
  current = second();
  ready = false;
}
consume(readDependency(), current, ready);
"#;

    let output = common::render_rule(source, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(&output, expected);

    let pipeline_output = common::render_pipeline(source);
    assert!(
        pipeline_output.contains("export let current;"),
        "{pipeline_output}"
    );
    assert!(
        pipeline_output.contains("export let ready;"),
        "{pipeline_output}"
    );
    assert!(
        !pipeline_output.contains("current = undefined"),
        "{pipeline_output}"
    );
    assert!(
        !pipeline_output.contains("ready = undefined"),
        "{pipeline_output}"
    );
    assert!(
        validate_output_modules(&[
            ("entry.js".into(), pipeline_output.clone()),
            ("dependency.js".into(), "export default {};".into()),
        ])
        .is_empty(),
        "{pipeline_output}"
    );
}

#[test]
fn require_declarations_do_not_end_the_export_sentinel_prefix() {
    let source = r#"
const dependency = require("dependency");
exports.current = void 0;
if (flag) {
  exports.current = dependency.first();
} else {
  exports.current = dependency.second();
}
"#;
    let expected = r#"
import dependency from "dependency";
export var current;
if (flag) {
  current = dependency.first();
} else {
  current = dependency.second();
}
"#;

    let output = common::render_rule(source, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(&output, expected);
}

#[test]
fn conditional_export_sentinels_after_other_code_are_preserved() {
    for prefix in [
        "sideEffect();",
        "require('side-effect');",
        "const marker = 1;",
        "exports.current = initial;",
    ] {
        let source = format!(
            "{prefix} exports.current = void 0; if (flag) {{ exports.current = next(); }} consume(exports.current);"
        );
        let output = common::render_rule(&source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert!(
            output.contains("current = void 0") || output.contains("current = undefined"),
            "{output}"
        );
    }

    let shadowed = r#"
const undefined = fallback;
exports.current = undefined;
if (flag) {
  exports.current = next();
}
consume(exports.current);
"#;
    let output = common::render_rule(shadowed, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    // The shadowed `undefined` is a value, not a sentinel: its initializer
    // reaches the export.
    assert!(output.contains("current = fallback"), "{output}");

    let effectful_void = r#"
exports.current = void sideEffect();
if (flag) {
  exports.current = next();
}
consume(exports.current);
"#;
    let output = common::render_rule(effectful_void, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq!(output.matches("sideEffect()").count(), 1, "{output}");
    assert!(output.contains("current = void sideEffect()"), "{output}");
}

#[test]
fn conditional_named_export_chains_share_live_bindings() {
    let source = r#"
if (flag) {
  exports.left = module.exports.right = makeValue();
}
consume(exports.left, module.exports.right);
"#;
    let expected = r#"
export var left;
export var right;
if (flag) {
  left = right = makeValue();
}
consume(left, right);
"#;

    let output = common::render_rule(source, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(&output, expected);
}

#[test]
fn conditional_named_export_bindings_do_not_capture_existing_names() {
    let source = r#"
const current = local;
if (flag) {
  exports.current = next();
}
consume(current, exports.current);
"#;
    let expected = r#"
var _current;
export { _current as current };
const current = local;
if (flag) {
  _current = next();
}
consume(current, _current);
"#;

    let output = common::render_rule(source, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(&output, expected);
}

#[test]
fn conditional_named_exports_keep_the_commonjs_boundary_when_the_module_gate_fails() {
    for source in [
        "const alias = exports; if (flag) { exports.value = 1; } exports.ready = 1;",
        "module.exports = replacement; if (flag) { exports.value = 1; } exports.ready = 1;",
        "if (flag) { exports[key] = 1; } exports.ready = 1;",
        "if (flag) { delete exports.value; } exports.ready = 1;",
        "if (flag) { exports.value = 1; } eval('value'); exports.ready = 1;",
        "if (flag) { exports.value = 1; } with (scope) { observe(); } exports.ready = 1;",
        "Object.defineProperty(exports, 'value', { value: 0 }); if (flag) { exports.value = 1; } exports.ready = 1;",
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, source);
    }
}

/// Once the `exports` binding is reassigned or aliased, a static
/// `exports.x` access no longer proves which object it touches, so no part of
/// the module may be converted.
#[test]
fn rebound_or_aliased_exports_keeps_the_commonjs_boundary() {
    for source in [
        "exports.a = 1; exports = { b: 2 }; exports.c = 3; module.exports.d = 4;",
        "exports.a = 1; function reset() { exports = { b: 2 }; } exports.c = 3;",
        "exports.a = 1; [exports] = [other];",
        "var alias = exports; alias.a = 1; exports.b = 2;",
        "exports.a = 1; function current() { return exports; }",
        "exports.a = 1; holder = { exports };",
        // The Node idiom that replaces the exported object and keeps the
        // binding pointing at it.
        "function Parser() {} exports = module.exports = Parser; exports.Parser = Parser;",
        "function Parser() {} module.exports = exports = Parser; exports.Parser = Parser;",
        "(function (root) { function Parser() {} if (typeof exports !== 'undefined') { if (typeof module !== 'undefined' && module.exports) { exports = module.exports = Parser; } exports.Parser = Parser; } else { root.Parser = Parser; } })(this);",
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, source);
    }
}

/// Passing `exports` to a call does not fail the gate, because recognized
/// helpers that take it (`__exportStar`, `require.d`) are recovered. When the
/// call survives conversion, the ES module would throw on it, so the module
/// stays CommonJS.
#[test]
fn surviving_exports_call_arguments_keep_the_commonjs_boundary() {
    for source in [
        "register(exports);\nexports.a = 1;\n",
        "__exportStar(require(12345), exports);\nexports.own = 1;\n",
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, source);
    }

    // TypeScript's helper with a module id the unpacker could not resolve.
    let source = r#"
"use strict";
var __createBinding = (this && this.__createBinding) || (Object.create ? (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    var desc = Object.getOwnPropertyDescriptor(m, k);
    if (!desc || ("get" in desc ? !m.__esModule : desc.writable || desc.configurable)) {
      desc = { enumerable: true, get: function() { return m[k]; } };
    }
    Object.defineProperty(o, k2, desc);
}) : (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    o[k2] = m[k];
}));
var __exportStar = (this && this.__exportStar) || function(m, exports) {
    for (var p in m) if (p !== "default" && !Object.prototype.hasOwnProperty.call(exports, p)) __createBinding(exports, m, p);
};
Object.defineProperty(exports, "__esModule", { value: true });
exports.own = void 0;
__exportStar(require(12345), exports);
exports.own = 1;
"#;
    let output = render_pipeline(source);
    assert!(
        output.contains("__exportStar(require(12345), exports);"),
        "{output}"
    );
    assert!(output.contains("exports.own = 1;"), "{output}");
    assert!(
        !output
            .lines()
            .any(|line| line.starts_with("export ") || line.starts_with("import ")),
        "{output}"
    );

    // A recognized helper call is still recovered.
    let output = render_pipeline(&source.replace("require(12345)", "require(\"./dep\")"));
    assert!(output.contains("export * from \"./dep\";"), "{output}");
    assert!(!output.contains("exports"), "{output}");
}

/// rollup's `Symbol.toStringTag` marker passes `exports` to a call, so it
/// must be gone before conversion or the module would stay CommonJS.
#[test]
fn rollup_to_string_tag_markers_do_not_keep_commonjs() {
    // rollup 4.63, `format: "cjs"`, `generatedCode.symbols`.
    for input in [
        "'use strict';\n\nObject.defineProperty(exports, Symbol.toStringTag, { value: 'Module' });\n\nconst a = 1;\nexports.b = 2;\nfunction setB(v) { exports.b = v; }\n\nexports.a = a;\nexports.setB = setB;\n",
        "'use strict';\n\nObject.defineProperties(exports, { __esModule: { value: true }, [Symbol.toStringTag]: { value: 'Module' } });\n\nconst a = 1;\nfunction f() { return a; }\n\nexports.a = a;\nexports.default = f;\n",
    ] {
        let output = render_pipeline(input);
        assert!(!output.contains("exports"), "{output}");
        assert!(!output.contains("toStringTag"), "{output}");
        assert!(output.contains("export"), "{output}");
    }
}

/// A top-level `this` in CommonJS is `module.exports`; in ESM it is
/// `undefined`. Converting would make writes throw and reads change value.
#[test]
fn top_level_this_keeps_the_commonjs_boundary() {
    for source in [
        "this.value = 1; exports.other = 2;",
        "var root = typeof self == 'object' ? self : this; exports.root = root;",
        "(function (root) { root.ready = true; })(this); exports.other = 2;",
        "exports.a = 1; observe(typeof this);",
        // No export at all: the require alone would become an import.
        "var dep = require('dep'); this.value = dep;",
        // Arrows, a class heritage, and a computed class key see the outer `this`.
        "const read = () => this.value; exports.read = read;",
        "class Child extends (this.Base || Object) {} exports.Child = Child;",
        "class Keyed { [this.key]() {} } exports.Keyed = Keyed;",
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, source);
    }
}

#[test]
fn this_bound_by_a_function_or_class_body_does_not_keep_commonjs() {
    for source in [
        "function self() { return this; } exports.self = self;",
        "exports.object = { get value() { return this.v; }, method() { return this.v; } };",
        "class Holder { constructor() { this.a = 1; } b = this.a; static { this.c = 1; } read() { return this.a; } } exports.Holder = Holder;",
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert!(output.contains("export"), "{output}");
        assert!(!output.contains("exports"), "{output}");
    }
}

/// TypeScript declares each helper as `(this && this.__name) || impl`. The
/// guard reads `undefined` in ESM and an absent property of the empty
/// `module.exports` in CommonJS, so both pick `impl`.
#[test]
fn typescript_helper_guards_on_this_do_not_keep_commonjs() {
    // TypeScript 5.9, `module: CommonJS`, `esModuleInterop`, target ES2015.
    let source = r#"
"use strict";
var __awaiter = (this && this.__awaiter) || function (thisArg, _arguments, P, generator) {
    function adopt(value) { return value instanceof P ? value : new P(function (resolve) { resolve(value); }); }
    return new (P || (P = Promise))(function (resolve, reject) {
        function fulfilled(value) { try { step(generator.next(value)); } catch (e) { reject(e); } }
        function rejected(value) { try { step(generator["throw"](value)); } catch (e) { reject(e); } }
        function step(result) { result.done ? resolve(result.value) : adopt(result.value).then(fulfilled, rejected); }
        step((generator = generator.apply(thisArg, _arguments || [])).next());
    });
};
var __importDefault = (this && this.__importDefault) || function (mod) {
    return (mod && mod.__esModule) ? mod : { "default": mod };
};
Object.defineProperty(exports, "__esModule", { value: true });
exports.run = run;
const dep_1 = __importDefault(require("./dep"));
function run() {
    return __awaiter(this, void 0, void 0, function* () { return (0, dep_1.default)(); });
}
"#;
    let output = render_pipeline(source);
    assert!(output.contains("from \"./dep\""), "{output}");
    assert!(output.contains("export { run }"), "{output}");
    assert!(!output.contains("exports"), "{output}");
    assert!(!output.contains("this"), "{output}");
}

/// Only the TypeScript helper guard shape is exempt: a guard whose property
/// the module also exports, or a non-helper name, still reads
/// `module.exports`.
#[test]
fn other_this_guards_keep_the_commonjs_boundary() {
    for source in [
        "var helper = this && this.helper || fallback; exports.a = helper;",
        "exports.__assign = mine; var __assign = this && this.__assign || fallback; exports.b = __assign;",
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, source);
    }
}

#[test]
fn property_storage_recovers_compound_deferred_and_read_only_names() {
    for (source, expected) in [
        (
            "if (flag) { exports.value += 1; } exports.ready = 1;",
            "export var value; if (flag) { value += 1; } export const ready = 1;",
        ),
        (
            "if (flag) { exports.value = 1; } function later() { exports.other = 2; } exports.ready = 1;",
            "export var value; export var other; if (flag) { value = 1; } function later() { other = 2; } export const ready = 1;",
        ),
        // A name that is only read was never an export; it stays a local.
        (
            "if (flag) { exports.value = 1; } observe(exports.other); exports.ready = 1;",
            "export var value; var other; if (flag) { value = 1; } observe(other); export const ready = 1;",
        ),
        (
            "if (flag) { exports.current = first(); } else { exports.current = second(); } consume(exports?.current);",
            "export var current; if (flag) { current = first(); } else { current = second(); } consume(current);",
        ),
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, expected);
    }
}

#[test]
fn mutable_named_export_values_are_snapshots() {
    let source = r#"
exports.a = 1;
if (flag) {
  exports.a = 2;
}
exports.b = exports.a;
function bump() {
  exports.a = 3;
}
exports.bump = bump;
"#;
    let expected = r#"
export var a = 1;
if (flag) {
  a = 2;
}
export const b = a;
function bump() {
  a = 3;
}
export { bump };
"#;

    let output = common::render_rule(source, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(&output, expected);
    let pipeline_output = common::render_pipeline(source);
    assert!(
        pipeline_output.contains("export const b = a;"),
        "{pipeline_output}"
    );
    assert!(
        validate_output_modules(&[("entry.js".into(), pipeline_output.clone())]).is_empty(),
        "{pipeline_output}"
    );

    let before_write = r#"
exports.b = exports.a;
if (flag) {
  exports.a = 1;
}
"#;
    let expected = r#"
export var a;
export const b = a;
if (flag) {
  a = 1;
}
"#;
    let output = common::render_rule(before_write, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(&output, expected);

    let same_name = r#"
var value = 1;
exports.value = value;
function bump() {
  value = 2;
}
"#;
    let expected = r#"
var value = 1;
var _value = value;
export { _value as value };
function bump() {
  value = 2;
}
"#;
    let output = common::render_rule(same_name, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(&output, expected);
}

#[test]
fn deferred_named_export_writes_use_property_storage() {
    let source = r#"
class Example {
  value = exports.field = createField();
  constructor() {
    exports.value = createValue();
  }
}
"#;

    let expected = r#"
export var field;
export var value;
class Example {
  value = field = createField();
  constructor() {
    value = createValue();
  }
}
"#;

    let output = common::render_rule(source, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(&output, expected);
}

#[test]
fn conditional_named_exports_validate_through_the_pipeline() {
    let source = r#"
var selected;
if (flag) {
  selected = exports.current = first();
} else {
  exports.current = second();
  selected = exports.current;
}
consume(selected, exports.current);
"#;
    let output = common::render_pipeline(source);

    assert!(output.contains("export let current;"), "{output}");
    assert!(!output.contains("exports."), "{output}");
    assert!(
        validate_output_modules(&[("entry.js".into(), output.clone())]).is_empty(),
        "{output}"
    );
}

#[test]
fn unsupported_named_export_chains_keep_the_commonjs_boundary() {
    for chain in [
        "module.exports.a = module.exports = void 0;",
        "module.exports = module.exports.default = function() { return marker; };",
        "module.exports = exports.default = exports.a = makeValue();",
        "exports.a = exports.__esModule = true;",
        "exports.a = module.exports.a = makeValue();",
        "exports[key()] = exports.b = void 0;",
        "exports.a = exports.b = local = makeValue();",
        "exports.a = local = makeValue();",
        "const initial = exports.a = exports.b = makeValue();",
        "if (flag) { exports.a = exports.b = makeValue(); }",
        "class Holder { static { exports.a = exports.b = makeValue(); } }",
    ] {
        let source = format!("const dep = require('dep'); {chain} exports.ready = dep; function dynamic(code) {{ return eval(code); }}");
        let once = common::render_rule(&source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&once, &source);
        let twice = common::render_rule(&once, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&twice, &once);
    }
}

#[test]
fn local_assignment_tails_keep_existing_export_recovery() {
    for source in [
        "var value; exports.item = value = makeValue();",
        "var Item = build(); exports.Item = Item; exports.Item = Item = decorate(Item);",
        "exports.Mode = void 0; var Mode; (function(Mode) { Mode[Mode.On = 1] = 'On'; })(Mode || (exports.Mode = Mode = {}));",
    ] {
        let output = common::render_pipeline(source);
        assert!(output.contains("export "), "{output}");
        assert!(!output.contains("exports."), "{output}");
        assert!(validate_output_modules(&[("entry.js".into(), output.clone())]).is_empty(), "{output}");
        assert_eq!(output.matches("makeValue()").count(), source.matches("makeValue()").count());
        assert_eq!(output.matches("decorate(").count(), source.matches("decorate(").count());
    }
}

#[test]
fn whole_named_export_chains_are_recovered_in_one_pass() {
    for (source, expected) in [
        (
            "exports.a = exports.b = function () { return 1; };",
            "export var b = function () { return 1; }; export { b as a };",
        ),
        (
            "exports.left = exports.right = () => 2;",
            "export var right = () => 2; export { right as left };",
        ),
        (
            "exports.a = module.exports.b = void 0; const a = 1; exports.a = a; const b = 2; module.exports.b = b;",
            "export const a = 1; export const b = 2;",
        ),
        (
            "module.exports = exports.default = function () { return 1; };",
            "export default function () { return 1; };",
        ),
        (
            "module.exports = exports.helper = function () { return 1; };",
            "export var helper = function () { return 1; }; export default helper;",
        ),
        (
            "module.exports = module.exports.flag = 1;",
            "export const flag = 1; export default 1;",
        ),
        (
            "var u; u = exports.paint = () => {}; use(u);",
            "var u; export var paint = () => {}; u = paint; use(u);",
        ),
        (
            "let u; u = exports.paint = 1; use(u);",
            "let u; export const paint = 1; u = 1; use(u);",
        ),
        (
            "const b = 1; exports.a = exports.b = () => b;",
            "const b = 1; var a = () => b; export { a as b }; export { a };",
        ),
        (
            "exports.foo = exports.default = function () {};",
            "var foo = function () {}; export default foo; export { foo };",
        ),
        (
            "exports.decode = exports.parse = require(\"qs-decode\"); exports.encode = exports.stringify = require(\"qs-encode\");",
            "import parse from \"qs-decode\"; import stringify from \"qs-encode\"; export { parse }; export { parse as decode }; export { stringify }; export { stringify as encode };",
        ),
        (
            // A passthrough of a whole require stays CommonJS: as ESM,
            // `export default require(…)` would throw.
            "module.exports = exports.default = require(\"impl-lib\");",
            "module.exports = exports.default = require(\"impl-lib\");",
        ),
    ] {
        let once = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&once, expected);
        let twice = common::render_rule(&once, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&twice, &once);
    }
}

#[test]
fn named_export_chains_keep_the_boundary_under_dynamic_scope_or_receiver_replacement() {
    for source in [
        // The recovered exports become module bindings that direct eval or
        // `with` could observe.
        "exports.a = exports.b = () => {}; function dynamic(code) { return eval(code); }",
        "exports.a = module.exports.b = 1; eval('a');",
        "module.exports = exports.default = fn; function dynamic(code) { return eval(code); }",
        "with (scope) { exports.a = exports.b = 1; }",
        // Passing a wrapper binding to a call can replace or leak the object.
        "var P = require(\"./lib\"); P = function () { module.exports = {}; return 1; }; var Q = P; module.exports.a = module.exports.b = Q();",
        "var Lib = require(\"./lib\"); exports.a = exports.b = Lib.make(module);",
        "var Lib = require(\"./lib\"); exports.a = exports.b = Lib.make(exports);",
        "module.exports.a = module.exports.b = (module.exports = {}, 1);",
        "exports.a = exports.b = (exports = {}, 1);",
        "module.exports = exports.default = (exports = {}, fn);",
        "exports.a = exports.b = class { static { module.exports = {}; } };",
        // `module.exports === module` makes the exports key replace the slot.
        "module.exports.a = module.exports.exports = void 0;",
        "exports.a = exports.exports = 1;",
    ] {
        let once = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&once, source);
    }
}

#[test]
fn property_storage_recovers_named_export_chains_with_effectful_values() {
    // Every link writes a property-storage name, so the chain becomes one
    // assignment chain of module bindings with the same single evaluation.
    for source in [
        "exports.a = exports.b = makeValue();",
        "const require = load; exports.a = exports.b = require(\"x\");",
        "exports.a = exports.b = new Thing();",
        "exports.a = exports.b = void sideEffect();",
        "var Lib = require(\"./lib\"); var KEY = \"alpha\"; exports.a = exports.b = Lib.matcher(KEY);",
        "var counter = require(\"./lib\").matcher; exports.a = exports.b = counter(\"gamma\");",
        "var make = require(\"./make\"); exports.a = exports.b = make(1, void 0);",
        "var P = require(\"./lib\"); var Q = P; exports.a = exports.b = Q.make(1);",
        "var Lib = require(\"./lib\"); exports.a = exports.b = Lib.make(other());",
        "var Lib = require(\"./lib\"); exports.a = exports.b = Lib[key](1);",
        "var Lib = require(\"./lib\"); exports.a = exports.b = Lib.make(...xs);",
        "var Lib = require(\"./lib\"); exports.a = exports.b = Lib?.make(1);",
        "var Lib = require(\"./lib\"); exports.a = exports.b = Lib.make?.(1);",
        "var Lib = require(\"./lib\"); exports.a = exports.b = Lib.make(require);",
        "var Lib = require(\"./lib\"); exports.a = exports.b = Lib.make(/re/);",
        "var Lib = require(\"./lib\"); exports.a = exports.b = new Lib.Thing(1);",
        "var Lib = require(\"./lib\"); Lib = local; exports.a = exports.b = Lib.make(1);",
        "var Lib = require(\"./lib\"); var Lib = other; exports.a = exports.b = Lib.make(1);",
        "var Lib = require(\"./lib\"); function reset() { Lib = other; } exports.a = exports.b = Lib.make(1);",
        "var P = require(\"./lib\"); var P = other; var Q = P; exports.a = exports.b = Q(1);",
        "var P = require(\"./lib\"); var Q = P.make; function swap() { P = other; } exports.a = exports.b = Q(1);",
        "var P = require(\"./lib\"); var Q = P; Q = local; exports.a = exports.b = Q(1);",
        "function Lib() {} exports.a = exports.b = Lib.make(1);",
        "var Lib = { make() {} }; exports.a = exports.b = Lib.make(1);",
        "const require = load; var Lib = require(\"./lib\"); exports.a = exports.b = Lib.make(1);",
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert!(output.contains("a = b = "), "{source}\n{output}");
        assert!(!output.contains("exports"), "{source}\n{output}");
        assert!(
            !validate_output_modules(&[("entry.js".into(), output.clone())])
                .iter()
                .any(|finding| finding.kind == OutputFindingKind::DuplicateDeclaration),
            "{source}\n{output}"
        );
    }
}

#[test]
fn named_export_chains_with_a_require_that_stays_a_call_stay_commonjs() {
    // ESM has no `require`, so a module that keeps one stays CommonJS and
    // its chain stays an export chain.
    for source in [
        "exports.a = exports.b = require(name);",
        "exports.a = exports.b = require(\"x\", extra);",
        "exports.a = exports.b = require(...specs);",
        "var Lib = require(name); exports.a = exports.b = Lib.make(1);",
        "var Lib = require(\"./lib\", extra); exports.a = exports.b = Lib.make(1);",
        "var Lib = require(\"./lib\")[pick]; exports.a = exports.b = Lib.make(1);",
        "var Lib = require(\"./lib\")(); exports.a = exports.b = Lib.make(1);",
        "function scope() { var Lib = require(\"./lib\"); } exports.a = exports.b = Lib.make(1);",
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert!(
            output.contains("exports.a = exports.b = "),
            "{source}\n{output}"
        );
        assert!(!output.contains("export "), "{source}\n{output}");
    }
}

#[test]
fn whole_named_export_chains_validate_through_the_pipeline() {
    for source in [
        "exports.a = exports.b = function () { return 1; };",
        "module.exports = exports.default = function () { return 1; };",
        "var u; if (flag) { u = () => 1; } u = exports.paint = () => {}; exports.now = () => 1;",
        "exports.a = module.exports.b = void 0; const a = () => 1; exports.a = a; var b = () => 2; module.exports.b = b;",
        "exports.decode = exports.parse = require(\"qs-decode\"); exports.encode = exports.stringify = require(\"qs-encode\");",
        "var Lib = require(\"shared-lib\"); var KEY = \"alpha\"; exports.name = KEY; exports.root = KEY; exports.first = exports.second = Lib.matcher(KEY); exports.run = function (input) { return Lib.run(input, KEY); };",
        "var counter = require(\"shared-lib\").matcher; var T = \"gamma\"; exports.first = exports.second = counter(T);",
    ] {
        let output = common::render_pipeline(source);
        assert!(!output.contains("exports."), "{output}");
        assert!(output.contains("export "), "{output}");
        assert!(
            validate_output_modules(&[("entry.js".into(), output.clone())]).is_empty(),
            "{output}"
        );
    }
}

// ============================================================
// Export storage model (report only)
// ============================================================

/// `name=storage(binding)` per export name, in first-access order, or the
/// module gate failure.
fn export_storage(input: &str) -> Vec<String> {
    let report = wakaru_core::explain_commonjs_exports(input, Default::default())
        .expect("single-file input analyzes");
    if let Some(gate) = report.gate {
        return vec![format!("gate: {gate}")];
    }
    report
        .exports
        .iter()
        .map(|export| match &export.binding {
            Some(binding) => format!("{}={}({binding})", export.name, export.storage),
            None => format!("{}={}", export.name, export.storage),
        })
        .collect()
}

fn export_rejections(input: &str, name: &str) -> Vec<String> {
    let report = wakaru_core::explain_commonjs_exports(input, Default::default())
        .expect("single-file input analyzes");
    report
        .exports
        .into_iter()
        .find(|export| export.name == name)
        .map(|export| export.rejected)
        .unwrap_or_default()
}

#[test]
fn export_storage_property_writes_in_function_bodies() {
    let input = r#"
exports.count = void 0;
exports.count = 0;
exports.bump = bump;
function bump() { exports.count += 1; return exports.count < exports.limit; }
exports.limit = compute();
"#;
    assert_eq!(
        export_storage(input),
        ["count=property", "bump=mirror(bump)", "limit=property"]
    );
}

#[test]
fn export_storage_mirror_chains_in_declaration_and_assignment() {
    let input = r#"
exports.count = void 0;
let count = exports.count = start();
function inc() {
  exports.count = count = count + 1;
  return count;
}
exports.inc = inc;
"#;
    assert_eq!(
        export_storage(input),
        ["count=mirror(count)", "inc=mirror(inc)"]
    );
}

#[test]
fn export_storage_mirror_may_follow_through_other_mirror_statements() {
    let input = r#"
let [first, second] = load();
exports.second = second;
exports.first = first;
function swap() {
  [first, second] = [second, first];
  exports.first = first, exports.second = second;
}
exports.swap = swap;
"#;
    assert_eq!(
        export_storage(input),
        [
            "second=mirror(second)",
            "first=mirror(first)",
            "swap=mirror(swap)"
        ]
    );
}

#[test]
fn export_storage_lagging_copy_is_property_storage() {
    // The property keeps the first value while `n` moves on: a live export of
    // `n` would change what importers see.
    let input = r#"
let n = start();
exports.n = n;
exports.step = function () { n = n + 1; };
"#;
    assert_eq!(export_storage(input), ["n=property", "step=property"]);
    assert!(
        export_rejections(input, "n")[0].starts_with("mirror: a write of `n` is not mirrored"),
        "{:?}",
        export_rejections(input, "n")
    );
}

#[test]
fn export_storage_mirror_must_be_adjacent_when_the_property_is_read() {
    let input = r#"
let n = start();
log(exports.n);
exports.n = n;
"#;
    assert_eq!(export_storage(input), ["n=property"]);
}

#[test]
fn export_storage_write_inside_expression_arrow_is_not_mirrored_by_its_statement() {
    let input = r#"
let n = start();
const set = (v) => (n = v);
exports.n = n;
exports.set = set;
"#;
    assert_eq!(export_storage(input), ["n=property", "set=mirror(set)"]);
}

#[test]
fn export_storage_final_copy_of_unread_property_is_a_mirror() {
    // Rollup places every copy at the end of the module.
    let input = r#"
const limit = compute();
function twice(v) { return v * limit; }
exports.limit = limit;
exports.twice = twice;
"#;
    assert_eq!(
        export_storage(input),
        ["limit=mirror(limit)", "twice=mirror(twice)"]
    );
}

#[test]
fn export_storage_copied_parameter_is_not_a_mirror_candidate() {
    let input = r#"
exports.level = compute();
function setLevel(v) { exports.level = v; }
exports.setLevel = setLevel;
"#;
    assert_eq!(
        export_storage(input),
        ["level=property", "setLevel=mirror(setLevel)"]
    );
    assert!(export_rejections(input, "level").is_empty());
}

#[test]
fn export_storage_getters() {
    let input = r#"
var dep = require("dep");
let live = compute();
Object.defineProperty(exports, "live", { enumerable: true, get: function () { return live; } });
Object.defineProperty(exports, "other", { enumerable: true, get: function () { return dep.other; } });
function bump() { live = live + 1; }
exports.bump = bump;
"#;
    assert_eq!(
        export_storage(input),
        [
            "live=getter(live)",
            "other=getter(dep.other)",
            "bump=mirror(bump)"
        ]
    );
}

#[test]
fn export_storage_getter_with_a_write_is_unrecovered() {
    let input = r#"
let live = compute();
Object.defineProperty(exports, "live", { enumerable: true, get: function () { return live; } });
exports.live = other();
"#;
    assert_eq!(export_storage(input), ["live=unrecovered"]);
}

#[test]
fn export_storage_receiver_sensitive_call_is_unrecovered() {
    let input = r#"
exports.run = function () { return this.state; };
exports.check = () => 1;
exports.run();
exports.check();
"#;
    assert_eq!(export_storage(input), ["run=unrecovered", "check=property"]);
}

#[test]
fn export_storage_module_gates() {
    for (input, gate) in [
        (
            "exports.a = 1; register(exports);",
            "`exports` is passed to a call",
        ),
        (
            "exports.a = 1; var alias = exports;",
            "`exports` is used as a value",
        ),
        ("exports.a = 1; exports[key] = 2;", "computed `exports` key"),
        (
            "exports.a = 1; module.exports = other;",
            "`module.exports` is used as a value",
        ),
        ("exports.a = 1; exports = other;", "`exports` is reassigned"),
        ("exports.a = 1; module[key] = 2;", "computed `module` key"),
        (
            "exports.a = 1; delete exports.a;",
            "`delete` of an `exports` property",
        ),
    ] {
        let storage = export_storage(input);
        assert!(
            storage.len() == 1 && storage[0].starts_with(&format!("gate: {gate}")),
            "{input}: {storage:?}"
        );
    }
    assert!(export_storage("const a = 1; export { a };").is_empty());
    // `module.exports.name` is the same object as `exports.name`.
    assert_eq!(
        export_storage("exports.a = 1; module.exports.b = 2; module.hot && module.hot.accept();"),
        ["a=property", "b=property"]
    );
    // An identity comparison with `module` reads no export property.
    assert_eq!(
        export_storage("exports.a = 1; exports.main = require.main === module; f(module !== x);"),
        ["a=property", "main=property"]
    );
    assert!(export_storage("exports.a = 1; f(module == x);")[0]
        .starts_with("gate: `module` is referenced"));
}

#[test]
fn property_storage_recovers_typescript_self_reads_beside_a_require_main_check() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.isMain = exports.Box = void 0;
exports.bump = bump;
exports.Box = { read() { return exports.Box.value; }, value: 1 };
function bump() { exports.Box.value += 1; return exports.Box.read(); }
exports.isMain = typeof require !== "undefined" && require.main === module;
"#;
    let output = render_pipeline(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(output.contains("return Box.value;"), "{output}");
    assert!(output.contains("Box.value += 1;"), "{output}");
    assert!(output.contains("require.main === module"), "{output}");
}

// ============================================================
// Property storage recovery
// ============================================================

#[test]
fn property_storage_recovers_typescript_writes_in_function_bodies() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.limit = exports.count = void 0;
exports.bump = bump;
exports.count = 0;
function bump() {
  exports.count += 1;
  return exports.count < exports.limit;
}
exports.limit = 3;
"#;
    let output = render_pipeline(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(output.contains("export let count = 0;"), "{output}");
    assert!(output.contains("count += 1;"), "{output}");
    assert!(output.contains("return count < limit;"), "{output}");
    assert!(
        validate_output_modules(&[("entry.js".into(), output.clone())]).is_empty(),
        "{output}"
    );
}

#[test]
fn property_storage_takes_over_a_seed_local() {
    let input = r#"
let n = 0;
exports.n = n;
function step() { exports.n++; }
exports.step = step;
"#;
    let expected = r#"
export let n = 0;
function step() {
  n++;
}
export { step };
"#;
    assert_eq_normalized(&apply(input), expected);

    // A local that is used again stays, and the export gets its own binding.
    let used_again = r#"
let n = 0;
exports.n = n;
log(n);
function step() { exports.n++; }
"#;
    let output = apply(used_again);
    assert!(output.contains("let _n = n;"), "{output}");
    assert!(output.contains("_n++;"), "{output}");
    assert!(output.contains("log(n);"), "{output}");
}

#[test]
fn property_storage_avoids_names_that_would_be_shadowed() {
    let input = r#"
exports.count = 0;
function setCount(count) { exports.count = count; }
function read() { return exports.count; }
exports.setCount = setCount;
exports.read = read;
"#;
    let output = apply(input);
    assert!(output.contains("_count = count;"), "{output}");
    assert!(output.contains("return _count;"), "{output}");
    assert!(output.contains("_count as count"), "{output}");
}

#[test]
fn property_storage_exports_string_names() {
    let input = r#"
exports["a-b"] = compute();
function bump() { exports["a-b"] += 1; }
exports.bump = bump;
"#;
    let output = apply(input);
    assert!(output.contains("_a_b += 1;"), "{output}");
    assert!(output.contains(r#"_a_b as "a-b""#), "{output}");
    assert!(!output.contains("exports"), "{output}");
}

#[test]
fn property_storage_rewrites_calls_through_reassigned_values() {
    // call_receiver_independence: the `exports` receiver of `exports.f()` is
    // an artifact of lowering `f()`.
    let input = r#"
exports.current = first();
function read() { return exports.current(); }
function reset() { exports.current = second(); }
exports.read = read;
exports.reset = reset;
"#;
    let output = apply(input);
    assert!(output.contains("return current();"), "{output}");
    assert!(output.contains("current = second();"), "{output}");
    assert!(!output.contains("exports"), "{output}");
}

#[test]
fn export_getter_inside_a_function_fails_the_storage_gate() {
    // A later recovery unwraps the factory IIFE; its `exports` accesses must
    // reach it unchanged.
    let input = r#"
((t) => {
  require.d(exports, "VERSION", () => o);
  const r = t.make();
  exports.default = r;
  const o = "1.0.0";
})(require("./dependency.js"));
"#;
    let storage = export_storage(input);
    assert!(
        storage.len() == 1
            && storage[0].starts_with("gate: an export getter is defined inside a function"),
        "{storage:?}"
    );
    let output = common::render_rule(input, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert!(output.contains("exports.default = r"), "{output}");
}

#[test]
fn export_sentinels_after_typescript_helper_declarations_are_removed() {
    let input = r#"
"use strict";
var __awaiter = this && this.__awaiter || function (thisArg, body) { return body(); };
exports.endpoint = void 0;
exports.endpoint = "https://example.com/report";
function report() { return exports.endpoint; }
exports.report = report;
"#;
    let output = apply(input);
    assert!(!output.contains("endpoint = undefined"), "{output}");
    assert!(
        output.contains("endpoint = \"https://example.com/report\""),
        "{output}"
    );

    // A call before the sentinel may write the property, so the sentinel
    // stays.
    let after_call = r#"
setup();
exports.endpoint = void 0;
exports.endpoint = compute();
function setup() { exports.endpoint = 1; }
function report() { return exports.endpoint; }
"#;
    let output = apply(after_call);
    assert!(output.contains("endpoint = undefined"), "{output}");
}

// ============================================================
// Mirror storage recovery
// ============================================================

fn assert_valid_esm(output: &str) {
    assert!(
        validate_output_modules(&[("entry.js".into(), output.to_string())]).is_empty(),
        "{output}"
    );
}

#[test]
fn mirror_storage_exports_the_local_live() {
    // Babel keeps the local as the storage and copies every write into the
    // property, including writes inside functions.
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.inc = inc;
exports.mode = exports.count = void 0;
let count = exports.count = 0;
let mode = exports.mode = "off";
function inc() {
  exports.count = count = count + 1;
  if (count > 2) {
    exports.mode = mode = "on";
  }
  return count;
}
"#;
    let output = apply(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(output.contains("count = count + 1;"), "{output}");
    assert!(output.contains("mode = \"on\";"), "{output}");
    // Live exports of the locals, not snapshot copies.
    assert!(
        !output.contains("_count") && !output.contains("_mode"),
        "{output}"
    );
    assert_valid_esm(&output);
}

#[test]
fn mirror_storage_follows_a_reassigned_function() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.impl = void 0;
exports.swap = swap;
let impl = function () { return 1; };
exports.impl = impl;
function swap() {
  exports.impl = impl = function () { return 2; };
}
"#;
    let output = apply(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(!output.contains("_impl"), "{output}");
    assert_valid_esm(&output);
}

#[test]
fn mirror_storage_drops_update_mirrors() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.next = next;
exports.n = void 0;
let n = exports.n = 0;
function next() {
  var _n;
  _n = n++, exports.n = n, _n;
  exports.n = ++n;
  return n;
}
"#;
    let output = apply(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(output.contains("++n"), "{output}");
    assert_valid_esm(&output);
}

#[test]
fn mirror_storage_rewrites_reads_inside_function_declarations() {
    // Reads inside hoisted function bodies can run before the copy; the
    // mirror proves the property equals the local everywhere.
    let input = r#"
exports.helper = helper;
exports.run = run;
function helper() { return 1; }
function run() { return exports.helper() + exports.helper.length; }
"#;
    let output = apply(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(
        output.contains("return helper() + helper.length;"),
        "{output}"
    );
    assert_valid_esm(&output);
}

#[test]
fn mirror_storage_falls_back_to_property_storage_when_the_local_is_shadowed() {
    let input = r#"
let count = exports.count = 0;
function bump() { exports.count = count = count + 1; }
function read(count) { return exports.count + count; }
exports.bump = bump;
exports.read = read;
"#;
    let output = apply(input);
    assert!(!output.contains("exports"), "{output}");
    // The read must not resolve to the parameter.
    assert!(!output.contains("return count + count"), "{output}");
    assert_valid_esm(&output);
}

#[test]
fn mirror_storage_falls_back_to_property_storage_for_a_read_before_the_declaration() {
    // The property is `undefined` before the declaration runs; the lexical
    // local would throw in its temporal dead zone.
    let input = r#"
log(exports.value);
let value = exports.value = 1;
function bump() { exports.value = value = value + 1; }
exports.bump = bump;
"#;
    let output = apply(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(!output.contains("log(value)"), "{output}");
    assert_valid_esm(&output);
}

#[test]
fn mirror_storage_keeps_typescript_enum_initializers_for_un_enum() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.Mode = void 0;
var Mode;
(function (Mode) {
  Mode[Mode["On"] = 0] = "On";
  Mode[Mode["Off"] = 1] = "Off";
})(Mode || (exports.Mode = Mode = {}));
"#;
    let output = render_pipeline(input);
    assert!(output.contains("const Mode = {"), "{output}");
    assert!(!output.contains("exports"), "{output}");
}

/// Terser can inline the enum IIFE, which leaves the initializer outside any
/// call. `UnEnum` only folds the IIFE argument, so the inlined initializer
/// must be recovered as an ordinary mirror instead of being left to it.
#[test]
fn inlined_typescript_enum_initializers_are_recovered_as_mirrors() {
    // TypeScript 4.3.5, then Terser 5.51 with `toplevel` and two passes.
    let input = r#""use strict";var e;Object.defineProperty(exports,"__esModule",{value:!0}),exports.Kind=exports.Mode=void 0,(e=exports.Mode||(exports.Mode={})).ON="ON",e.OFF="OFF",(exports.Kind||(exports.Kind={})).A="A";"#;
    let output = render_pipeline(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(
        output.contains("Mode") && output.contains("Kind"),
        "{output}"
    );
    assert_valid_esm(&output);

    // The same initializer next to an export that the statement path owns.
    let input = r#""use strict";var e;Object.defineProperty(exports,"__esModule",{value:!0}),(e=exports.Mode||(exports.Mode={})).ON="ON",e.OFF="OFF",exports.Ready=1;"#;
    let output = render_pipeline(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(
        output.contains("Mode") && output.contains("Ready"),
        "{output}"
    );
    assert_valid_esm(&output);
}

/// producer cocos-creator@2.4.15 web-mobile debug=true (typescript 4.1.3):
/// every project script is framed by `cc._RF.push(module, uuid, script)` and
/// `cc._RF.pop()`. The frame keeps the `module` handle but never touches an
/// export property (`cocos_registration_frame`), so self-reads and writes of
/// exported bindings still recover as ESM.
const COCOS_SCRIPT: &str = r#"
"use strict";
cc._RF.push(module, "3bef5Le3hpAOpiDGBEs58AA", "a");
Object.defineProperty(exports, "__esModule", {
  value: true
});
exports.bump = exports.counter = exports.Mode = exports.Shop = exports.Box = void 0;
exports.Box = {
  read: function() {
    return exports.Box.value;
  },
  value: 1
};
var Shop;
(function(Shop) {
  function make() {
    return "made";
  }
  Shop.make = make;
})(Shop = exports.Shop || (exports.Shop = {}));
var Mode;
(function(Mode) {
  Mode[Mode["A"] = 0] = "A";
  Mode[Mode["B"] = 1] = "B";
})(Mode = exports.Mode || (exports.Mode = {}));
exports.counter = 0;
function bump() {
  exports.counter += 1;
  return exports.counter;
}
exports.bump = bump;
cc._RF.pop();
"#;

#[test]
fn cocos_registration_frame_does_not_block_export_storage() {
    let output = render_pipeline(COCOS_SCRIPT);
    assert!(!output.contains("exports"), "{output}");
    assert!(
        output.contains("cc._RF.push(module,") && output.contains("cc._RF.pop()"),
        "the registration frame is kept:\n{output}"
    );
    assert!(output.contains("return Box.value"), "{output}");
    assert!(output.contains("counter += 1"), "{output}");
    assert!(output.contains("const Mode = {"), "{output}");
}

#[test]
fn module_outside_a_registration_frame_still_blocks_export_storage() {
    // A push without its pop, a push inside a function, and `module` passed
    // to any other call are not registration frames.
    let body = "exports.Box = { read: function() { return exports.Box.value; }, value: 1 };";
    for (open, close) in [
        ("cc._RF.push(module, \"uuid\", \"a\");", ""),
        (
            "function register() { cc._RF.push(module, \"uuid\", \"a\"); } register();",
            "cc._RF.pop();",
        ),
        (
            "track(module); cc._RF.push(module, \"uuid\", \"a\");",
            "cc._RF.pop();",
        ),
    ] {
        let frame = format!("{open} … {close}");
        let input = format!("{open}\n{body}\n{close}\n");
        let output = apply(&input);
        assert!(output.contains("exports.Box.value"), "{frame}\n{output}");
    }
}

/// producer typescript@5.9.3 module=CommonJS target=ES2020: an exported
/// namespace takes the enum initializer argument, but `UnEnum` only folds
/// enum bodies, so the initializer must be recovered as a mirror here.
#[test]
fn typescript_namespace_initializer_is_recovered_as_a_mirror() {
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.Shop = void 0;
var Shop;
(function (Shop) {
    function make() { return "made"; }
    Shop.make = make;
})(Shop || (exports.Shop = Shop = {}));
"#;
    let output = render_pipeline(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(output.contains("Shop || (Shop = {})"), "{output}");
    assert_valid_esm(&output);

    // producer typescript@4.3.5 module=CommonJS target=ES2020 writes the
    // older `L = exports.x || (exports.x = {})`; its IIFE parameter has the
    // same name as the local, which does not shadow the argument.
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.Shop = void 0;
var Shop;
(function (Shop) {
    function make() { return "made"; }
    Shop.make = make;
})(Shop = exports.Shop || (exports.Shop = {}));
"#;
    let output = render_pipeline(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(output.contains("Shop = Shop || {}"), "{output}");
    assert_valid_esm(&output);
}

/// producer cocos-creator@2.4.15 web-mobile debug=false minifies with
/// uglify-es, which drops the unused enum local and leaves the collapsed
/// `exports.x || (exports.x = {})` argument. With an enum body it stays for
/// `UnEnum`, whatever other exports the module has.
#[test]
fn collapsed_enum_initializer_is_left_for_un_enum() {
    let input = r#"
exports.other = 1;
(function (e) {
  e[e.None = 0] = "None";
})(exports.Mode || (exports.Mode = {}));
"#;
    let output = render_pipeline(input);
    assert!(output.contains("export const Mode = {"), "{output}");
    assert!(!output.contains("exports"), "{output}");
    assert_valid_esm(&output);

    // Another read keeps `UnEnum` from folding, so property storage still
    // recovers the name.
    let input = r#"
exports.other = 1;
(function (e) {
  e[e.None = 0] = "None";
})(exports.Mode || (exports.Mode = {}));
log(exports.Mode.None);
"#;
    let output = render_pipeline(input);
    assert!(!output.contains("exports"), "{output}");
    assert_valid_esm(&output);
}

/// An exported enum is left for `UnEnum` only when `UnEnum` folds it. A
/// function defined before the IIFE that reads the export keeps `UnEnum`
/// from folding, so the export is recovered here instead of leaving
/// `exports.Mode` in ES module output.
#[test]
fn enum_initializer_un_enum_declines_is_recovered_here() {
    // shape: producer typescript@5.9.3 module=CommonJS (enum emit), with a
    // hypothetical earlier reader.
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.readMode = exports.Mode = void 0;
function readMode() { return exports.Mode; }
exports.readMode = readMode;
var Mode;
(function (Mode) {
  Mode[Mode["On"] = 0] = "On";
})(Mode || (exports.Mode = Mode = {}));
"#;
    let output = render_pipeline(input);
    assert!(!output.contains("exports"), "{output}");
    // `readMode` and the export read the binding the IIFE argument writes.
    assert!(output.contains("export { _Mode as Mode }"), "{output}");
    assert!(output.contains("return _Mode;"), "{output}");
    assert!(output.contains("(_Mode = Mode = {})"), "{output}");
    assert_valid_esm(&output);

    // The older `L = exports.x || (exports.x = {})` argument.
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.readMode = exports.Mode = void 0;
function readMode() { return exports.Mode; }
exports.readMode = readMode;
var Mode;
(function (Mode) {
  Mode[Mode["On"] = 0] = "On";
})(Mode = exports.Mode || (exports.Mode = {}));
"#;
    let output = render_pipeline(input);
    assert!(!output.contains("exports"), "{output}");
    assert_valid_esm(&output);
}

#[test]
fn namespace_initializer_does_not_hide_a_shadowed_read() {
    // A read under a parameter with the local's name cannot become that
    // name, so the export falls back to property storage.
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.peek = exports.Shop = void 0;
var Shop;
(function (Shop) {
    Shop.make = function () { return "made"; };
})(Shop = exports.Shop || (exports.Shop = {}));
function peek(Shop) { return [Shop, exports.Shop]; }
exports.peek = peek;
"#;
    let output = render_pipeline(input);
    assert!(!output.contains("exports"), "{output}");
    assert!(!output.contains("[Shop, Shop]"), "{output}");
    assert_valid_esm(&output);
}

#[test]
fn mirror_storage_recovers_alongside_a_babel_export_star_loop() {
    // The loop's `exports[key]` would fail the storage gate, but the loop
    // becomes `export * from` first; the aliased export is still mirrored.
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
var _exportNames = { x: true, y: true, set: true };
exports.set = set;
exports.y = exports.x = void 0;
var _dep = require("./dep.js");
Object.keys(_dep).forEach(function (key) {
  if (key === "default" || key === "__esModule") return;
  if (Object.prototype.hasOwnProperty.call(_exportNames, key)) return;
  if (key in exports && exports[key] === _dep[key]) return;
  Object.defineProperty(exports, key, {
    enumerable: true,
    get: function () { return _dep[key]; }
  });
});
let x = exports.y = exports.x = 1;
function set() {
  exports.y = exports.x = x = 2;
}
"#;
    let output = apply(input);
    assert!(output.contains(r#"export * from "./dep.js";"#), "{output}");
    assert!(!output.contains("exports"), "{output}");
    // Both names export one live local; a later pass picks its name.
    assert!(
        output.contains("export let y = 1;") && output.contains("export { y as x };"),
        "{output}"
    );
    assert!(output.contains("y = 2;"), "{output}");
    let findings = validate_output_modules(&[
        ("entry.js".into(), output.clone()),
        ("dep.js".into(), "export const z = 1;".into()),
    ]);
    assert!(findings.is_empty(), "{findings:?}\n{output}");
}

#[test]
fn rollup_star_and_namespace_reexports_are_recovered() {
    // rollup shares `dep_js` between the namespace helper and the star loop.
    let inputs = [
        r#"
'use strict';

var dep_js = require('./dep.js');

function _interopNamespaceDefault(e) {
    var n = Object.create(null);
    if (e) {
        Object.keys(e).forEach(function (k) {
            if (k !== 'default') {
                var d = Object.getOwnPropertyDescriptor(e, k);
                Object.defineProperty(n, k, d.get ? d : {
                    enumerable: true,
                    get: function () { return e[k]; }
                });
            }
        });
    }
    n.default = e;
    return Object.freeze(n);
}

var dep_js__namespace = /*#__PURE__*/_interopNamespaceDefault(dep_js);

const own = 1;

exports.ns = dep_js__namespace;
exports.own = own;
Object.keys(dep_js).forEach(function (k) {
    if (k !== 'default' && !Object.prototype.hasOwnProperty.call(exports, k)) Object.defineProperty(exports, k, {
        enumerable: true,
        get: function () { return dep_js[k]; }
    });
});
"#,
        r#""use strict";var dep_js=require("./dep.js");function _interopNamespaceDefault(e){var t=Object.create(null);return e&&Object.keys(e).forEach(function(r){if("default"!==r){var n=Object.getOwnPropertyDescriptor(e,r);Object.defineProperty(t,r,n.get?n:{enumerable:!0,get:function(){return e[r]}})}}),t.default=e,Object.freeze(t)}var dep_js__namespace=_interopNamespaceDefault(dep_js);const own=1;exports.ns=dep_js__namespace,exports.own=1,Object.keys(dep_js).forEach(function(e){"default"===e||Object.prototype.hasOwnProperty.call(exports,e)||Object.defineProperty(exports,e,{enumerable:!0,get:function(){return dep_js[e]}})});"#,
    ];
    for input in inputs {
        let output = apply(input);
        for leftover in ["require", "exports", "_interopNamespaceDefault"] {
            assert!(!output.contains(leftover), "{leftover} left in {output}");
        }
        assert!(output.contains(r#"export * from "./dep.js";"#), "{output}");
        assert!(
            output.contains("import * as dep_js__namespace from"),
            "{output}"
        );
        assert!(output.contains("dep_js__namespace as ns"), "{output}");
    }
}

fn un_esm_standard(source: &str) -> String {
    common::render_rule(source, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    })
}

#[test]
fn require_after_a_global_write_stays_a_call() {
    // producer webpack@5.111.1 concatenateModules: an inner module patches a
    // global, and the next inner module's external require follows it.
    // An import would load the provider before the patch.
    let input = r#"
var origFetch = globalThis.fetch;
globalThis.fetch = function spy() {};
var player = require("./player");
var util = require("./util");
exports.report = function () { return player.check(util); };
"#;
    let expected = r#"
var origFetch = globalThis.fetch;
globalThis.fetch = function spy() {};
var player = require("./player");
var util = require("./util");
exports.report = function() {
    return player.check(util);
};
"#;
    let output = un_esm_standard(input);
    assert_eq_normalized(&output, expected);
    assert_eq_normalized(&un_esm_standard(&output), &output);
}

#[test]
fn require_after_a_require_that_stays_a_call_stays_a_call() {
    let input = r#"
require("dotenv").config();
var db = require("./db");
module.exports = { db: db };
"#;
    let expected = r#"
require("dotenv").config();
var db = require("./db");
module.exports = {
    db: db
};
"#;
    assert_eq_normalized(&un_esm_standard(input), expected);
}

#[test]
fn require_after_a_declaration_that_calls_a_require_result_stays_a_call() {
    for first in [
        r#"var env = require("dotenv").config();"#,
        r#"var env = require("dotenv")(process.env);"#,
        r#"var env = { presets: require("./themes").ZP.getPresets() };"#,
    ] {
        let input = format!(
            r#"
{first}
var db = require("./db");
module.exports = {{ db: db, env: env }};
"#
        );
        let output = un_esm_standard(&input);
        assert!(output.contains("var db = require(\"./db\")"), "{output}");
        assert!(!output.contains("from \"./db\""), "{output}");
    }
}

#[test]
fn require_after_a_declaration_that_reads_a_required_value_becomes_an_import() {
    let input = r#"
var make = require("./make").create;
var db = require("./db");
module.exports = { db: db, make: make };
"#;
    let output = un_esm_standard(input);
    assert!(output.contains("from \"./db\""), "{output}");
    assert!(!output.contains("require("), "{output}");
}

#[test]
fn require_after_a_discarded_call_into_a_provider_stays_a_call() {
    let input = r#"
var polyfill = require("./polyfill");
polyfill.install();
var lib = require("./lib");
exports.run = function () { return lib.go(); };
"#;
    let expected = r#"
var polyfill = require("./polyfill");
polyfill.install();
var lib = require("./lib");
exports.run = function() {
    return lib.go();
};
"#;
    assert_eq_normalized(&un_esm_standard(input), expected);
}

#[test]
fn require_after_kept_results_and_local_calls_becomes_an_import() {
    // A provider call whose result is kept, a helper IIFE, a local call, and
    // export plumbing are not barriers.
    let input = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
var lib = require("./lib");
var made = lib.make();
var helper = function () { return 1; }();
setup();
var other = require("./other");
exports.value = other.read(made, helper);
"#;
    let output = un_esm_standard(input);
    assert!(output.contains("import other from \"./other\""), "{output}");
    assert!(!output.contains("require("), "{output}");
}

#[test]
fn require_after_a_conditional_require_stays_a_call() {
    let input = r#"
if (process.env.TRACE) require("./trace");
var a = require("./a");
exports.a = a;
"#;
    let output = un_esm_standard(input);
    assert!(output.contains("var a = require(\"./a\")"), "{output}");
    assert!(!output.contains("import "), "{output}");
}

#[test]
fn a_provider_call_through_an_import_is_still_a_barrier() {
    // A later UnEsm run sees the earlier provider as an import; the barrier
    // must stay where the first run found it.
    let input = r#"
import { b } from "./tuple";
b("topLeft", "topRight");
var toast = require("./toast");
exports.show = function () { return toast.Z(); };
"#;
    let output = un_esm_standard(input);
    assert!(
        output.contains("var toast = require(\"./toast\")"),
        "{output}"
    );
    assert!(!output.contains("from \"./toast\""), "{output}");
}

#[test]
fn keeps_commonjs_module_with_with_statement() {
    // ESM is strict code, where `with` is a syntax error.
    let input = r#"
Object.defineProperty(exports, "__esModule", { value: true });
var a = require("a");
with (o) {
    use(a);
}
exports.foo = 1;
"#;
    let output = apply(input);
    assert!(!output.contains("export "), "{output}");
    assert!(!output.contains("import "), "{output}");
    assert!(output.contains("__esModule"), "{output}");
    assert!(output.contains("require(\"a\")"), "{output}");
}

// ESM has no `require`: a module that would become ESM with a `require` call
// left in it stays CommonJS (`BARRIER_REQUIRE_IN_ESM` direction A).

#[test]
fn require_inside_a_function_keeps_the_module_commonjs() {
    let input = r#"
var lib = require("./lib");
exports.load = function () { return require("./provider").value(); };
exports.tag = lib.tag;
"#;
    let output = un_esm_standard(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn conditional_require_keeps_the_module_commonjs() {
    let input = r#"
var P = typeof Promise === "function" ? Promise : require("./promise-shim").Promise;
exports.P = P;
"#;
    let output = un_esm_standard(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn numeric_id_require_does_not_keep_the_module_commonjs() {
    // A module outside the input fails to load in CommonJS too.
    let input = r#"
var a = require("./a");
exports.load = function () { return require(123); };
exports.a = a.x;
"#;
    let output = un_esm_standard(input);
    assert!(output.contains(r#"from "./a""#), "{output}");
    assert!(output.contains("require(123)"), "{output}");
    assert!(output.contains("export const load"), "{output}");
}

// ESM has no `module`: a module that would become ESM with a whole-value
// `module.exports = v` left in it stays CommonJS.

#[test]
fn branched_whole_value_with_a_convertible_require_keeps_the_module_commonjs() {
    let input = r#"
var provider = require("./provider.js");
if (typeof window !== "undefined") {
    module.exports = function (who) { return provider.default(who); };
} else {
    module.exports = { a: provider.answer, label: "x" };
}
"#;
    let output = un_esm_standard(input);
    assert_eq_normalized(&output, input);
    let output = apply(input);
    assert!(!output.contains("import "), "{output}");
    assert!(output.contains(r#"require("./provider.js")"#), "{output}");
}

#[test]
fn branched_whole_value_with_a_property_write_keeps_the_module_commonjs() {
    let input = r#"
if (typeof window !== "undefined") {
    module.exports = function () { return 1; };
} else {
    module.exports = { a: 1 };
}
module.exports.tag = "cond";
"#;
    let output = un_esm_standard(input);
    assert_eq_normalized(&output, input);
    let output = apply(input);
    assert!(!output.contains("export "), "{output}");
    assert!(
        output.contains(r#"module.exports.tag = "cond""#),
        "{output}"
    );
}

#[test]
fn whole_value_in_a_function_body_keeps_the_module_commonjs() {
    let input = r#"
var foo = require("./foo");
function setup(value) { module.exports = value; }
setup(foo.bar);
exports.tag = 1;
"#;
    let output = un_esm_standard(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn whole_value_nested_in_a_top_level_assignment_keeps_the_module_commonjs() {
    let input = r#"
var foo = require("./foo");
module.exports = foo.bar || (module.exports = 3);
"#;
    let output = un_esm_standard(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn unbranched_whole_value_with_a_property_write_still_becomes_esm() {
    let input = r#"
module.exports = function () { return 1; };
module.exports.tag = "cond";
"#;
    let output = apply(input);
    assert!(output.contains("export default _default;"), "{output}");
    // The default carries `tag` too, as the required function did.
    assert!(
        output.contains(r#"export const tag = _default.tag = "cond""#),
        "{output}"
    );
    assert!(!output.contains("module.exports"), "{output}");
}

#[test]
fn branched_whole_value_with_nothing_to_convert_stays_commonjs() {
    let input = r#"
if (typeof window !== "undefined") {
    module.exports = function () { return 1; };
} else {
    module.exports = { a: 1 };
}
"#;
    let output = un_esm_standard(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn whole_value_in_a_conditional_expression_statement_keeps_the_module_commonjs() {
    // The minified form of the branch, before `UnConditionals` turns it into
    // an `if`.
    let input = r#"
var provider = require("./provider.js");
typeof window !== "undefined" ? module.exports = provider.default : module.exports = { a: provider.answer };
module.exports.tag = "cond";
"#;
    let output = un_esm_standard(input);
    assert_eq_normalized(&output, input);
    let output = apply(input);
    assert!(!output.contains("import "), "{output}");
    assert!(!output.contains("export "), "{output}");
}

#[test]
fn whole_value_in_function_bodies_keeps_the_module_commonjs() {
    // An IIFE body, a function called at the top level, and a function
    // called only later.
    for input in [
        r#"
var provider = require("./provider.js");
(function () { var api = provider.make(); module.exports = api; })();
"#,
        r#"
var provider = require("./provider.js");
function install(value) { module.exports = value; }
install(provider.make());
"#,
        r#"
var provider = require("./provider.js");
exports.install = function () { module.exports = provider.make(); };
exports.tag = 1;
"#,
    ] {
        let output = un_esm_standard(input);
        assert_eq_normalized(&output, input);
        let output = apply(input);
        assert!(!output.contains("import "), "{output}");
        assert!(!output.contains("export "), "{output}");
    }
}

#[test]
fn other_residual_module_uses_do_not_keep_the_module_commonjs() {
    // Only a whole-value assignment keeps the module CommonJS: a `module.hot`
    // guard, and an assignment to a local `module`, do not.
    let input = r#"
var foo = require("./foo");
if (module.hot) { module.hot.accept(); }
function wrap(module) { module.exports = 1; }
module.exports = foo.bar;
"#;
    let output = un_esm_standard(input);
    assert!(output.contains(r#"from "./foo""#), "{output}");
    assert!(output.contains("export default"), "{output}");
    assert!(output.contains("module.hot"), "{output}");
}

#[test]
fn harmony_module_turns_loads_terser_inlined_into_imports() {
    // shape: producer webpack@5.111.1 + terser, each single-use import
    // binding inlined into its use; ids and names are synthetic.
    let input = r#"
const o = require("./module-100.js").A.make(["a"]);
const s = { ...require("./module-200.js") };
const c = (0, require("./module-300.js").Z)(alpha, "beta");
require.d(exports, { M: () => o, S: () => s, C: () => c });
"#;
    let output = un_esm_standard(input);
    assert!(!output.contains("require("), "{output}");
    for source in ["./module-100.js", "./module-200.js", "./module-300.js"] {
        assert!(output.contains(&format!(r#"from "{source}""#)), "{output}");
    }
    assert!(output.contains(".A.make("), "{output}");
    assert!(output.contains("export"), "{output}");

    let pipeline = render_pipeline(input);
    assert!(!pipeline.contains("require("), "{pipeline}");
    assert!(pipeline.contains(r#"from "./module-100.js""#), "{pipeline}");
}

#[test]
fn harmony_module_inlined_loads_keep_their_order() {
    let input = r#"
var a = require("./a.js");
const b = require("./b.js").make(a.x);
const c = require("./c.js").make(b);
require.d(exports, { c: () => c });
"#;
    let output = un_esm_standard(input);
    let a = output.find(r#""./a.js""#).expect("a");
    let b = output.find(r#""./b.js""#).expect("b");
    let c = output.find(r#""./c.js""#).expect("c");
    assert!(a < b && b < c, "{output}");
    assert!(!output.contains("require("), "{output}");
}

#[test]
fn harmony_module_with_a_lazy_require_stays_commonjs_with_lexer_visible_exports() {
    // The split output has no webpack runtime, so `require.r` and `require.d`
    // become the definitions they make. Node's `cjs-module-lexer` finds a
    // getter written as a method, not as an arrow.
    let input = r#"
function o() { return require("./p.js").q; }
require.r(exports);
require.d(exports, { q: () => o });
"#;
    let output = un_esm_standard(input);
    assert_eq_normalized(
        &output,
        r#"
function o() { return require("./p.js").q; }
Object.defineProperty(exports, "__esModule", { value: true });
Object.defineProperty(exports, "q", { enumerable: true, get() { return o; } });
"#,
    );
}

#[test]
fn harmony_module_keeps_a_global_write_barrier() {
    // producer webpack@5.111.1 concatenateModules: an inner module's global
    // write precedes the next inner module's load, which therefore stays a
    // call in place, so the module stays CommonJS.
    let input = r#"
globalThis.fetch = spy;
var d = require("./dep.js");
function f() { return d.x; }
require.d(exports, { r: () => f });
"#;
    let output = un_esm_standard(input);
    assert!(!output.contains("import "), "{output}");
    assert!(
        output.contains(r#"var d = require("./dep.js")"#),
        "{output}"
    );
    assert!(output.contains("get () {"), "{output}");
    assert!(!output.contains("require.d"), "{output}");
}

#[test]
fn harmony_module_keeps_a_require_in_a_pattern_default_conditional() {
    // A pattern default runs only when the value is undefined, so hoisting
    // its load into an import would run it on every evaluation.
    for (declaration, source) in [
        (r#"const { a = require("./q.js") } = cfg;"#, "./q.js"),
        (r#"const [a = require("./r.js")] = list;"#, "./r.js"),
        (r#"let a; ({ a = require("./s.js") } = cfg);"#, "./s.js"),
    ] {
        let input = format!("{declaration}\nrequire.d(exports, {{ a: () => a }});\n");
        let output = un_esm_standard(&input);
        assert!(!output.contains("import "), "{output}");
        assert!(
            output.contains(&format!(r#"= require("{source}")"#)),
            "{output}"
        );
        let pipeline = render_pipeline(&input);
        assert!(!pipeline.contains("import "), "{pipeline}");
        assert!(
            pipeline.contains(&format!(r#"require("{source}")"#)),
            "{pipeline}"
        );
    }
}

#[test]
fn requires_an_export_object_runs_first_become_imports() {
    // shape: authored CommonJS bundled by webpack@5.111.1; wild-observed as a
    // data table of `module.exports = {…}` providers.
    let input = r#"
module.exports = {
  kind: "table",
  alpha: require("./alpha.js"),
  "beta-gamma": require("./beta.js"),
  list: [require("./gamma.js")]
};
"#;
    let output = render_pipeline(input);
    assert!(!output.contains("require("), "{output}");
    let alpha = output.find(r#"import alpha from "./alpha.js";"#);
    let beta = output.find(r#"import beta_gamma from "./beta.js";"#);
    let gamma = output.find(r#"from "./gamma.js";"#);
    assert!(
        alpha.is_some() && alpha < beta && beta < gamma,
        "imports keep the order of the requires:\n{output}"
    );
    assert!(output.contains("export default {"), "{output}");
    assert!(output.contains("alpha,"), "{output}");
    assert!(output.contains(r#""beta-gamma": beta_gamma"#), "{output}");
}

#[test]
fn a_require_after_another_effect_of_its_statement_stays_in_place() {
    // hypothetical: an import would load the provider before the call, or
    // run it when the condition is false.
    for input in [
        r#"module.exports = { stamp: stamp(), delta: require("./delta.js") };"#,
        r#"module.exports = { a: flag ? require("./a.js") : null };"#,
        r#"module.exports = { a: flag && require("./a.js") };"#,
        r#"module.exports = { ...base, a: require("./a.js") };"#,
        r#"module.exports = { [key()]: require("./a.js") };"#,
        r#"exports.a = register(), exports.b = { b: require("./b.js") };"#,
    ] {
        let output = un_esm_standard(input);
        assert!(!output.contains("import "), "{input}\n{output}");
        assert!(output.contains("require("), "{input}\n{output}");
    }
}

#[test]
fn a_called_or_assigned_require_keeps_its_own_handling() {
    // hypothetical: a require whose result is called or assigned is not a
    // value passed on, so no binding is made for it.
    for input in [
        r#"module.exports = { tag: require("./tag.js")("x") };"#,
        r#"var t; module.exports = { a: (t = require("./a.js")) && t.b };"#,
        r#"register({ forced: require("./forced.js").check() });"#,
    ] {
        let output = un_esm_standard(input);
        assert!(!output.contains("import "), "{input}\n{output}");
    }
}

#[test]
fn a_require_inside_a_statement_after_a_barrier_stays_in_place() {
    // hypothetical: the provider may read the global the first statement
    // writes.
    let input = r#"
globalThis.flag = true;
module.exports = { a: require("./a.js") };
"#;
    let output = un_esm_standard(input);
    assert!(!output.contains("import "), "{output}");
    assert!(output.contains(r#"a: require("./a.js")"#), "{output}");
}

#[test]
fn a_require_passed_to_a_call_becomes_an_import_when_it_runs_first() {
    // shape: producer webpack@5.111.1 + Terser on core-js-style CommonJS,
    // where the registering function stays bound: `$({ …, forced: r(3) }, …)`.
    let input = r#"
var $ = require("./export.js");
$({ target: "Feature", forced: require("./forced.js") }, { label: "x" });
"#;
    let output = render_pipeline(input);
    assert!(!output.contains("require("), "{output}");
    let export = output
        .find(r#"from "./export.js";"#)
        .expect("export import");
    let forced = output
        .find(r#"import forced from "./forced.js";"#)
        .expect("forced import");
    assert!(export < forced, "{output}");
    assert!(output.contains("forced\n"), "{output}");
}

#[test]
fn imported_helper_call_of_a_require_is_left_for_cross_module_recovery() {
    // Unpack resolves a top-level `var x = helper(require(p))` from the
    // helper module's facts after `UnEsm`; until then the module stays on its
    // way to ESM.
    let input = r#"
var h = require("./helper.js");
var x = h.default(require("./p.js"));
exports.y = x;
"#;
    let unpack_stage = |source: &str| {
        common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
                .with_later_unpack_stages(true)
        })
    };
    let output = unpack_stage(input);
    assert!(output.contains(r#"from "./helper.js""#), "{output}");
    assert!(output.contains(r#"(require("./p.js"))"#), "{output}");

    // The cross-module pass reads only that binding, so a call in another
    // position that runs first in its statement gets one.
    let output = unpack_stage(
        r#"
var h = require("./helper.js");
exports.y = h.wrap(require("./p.js"));
"#,
    );
    assert!(output.contains(r#"from "./helper.js""#), "{output}");
    assert!(
        output.contains(r#"const p = h.wrap(require("./p.js"));"#),
        "{output}"
    );
    assert!(output.contains("export { p as y }"), "{output}");

    // After a hoisting barrier no later stage takes it: the provider would
    // load before the global write.
    let output = unpack_stage(
        r#"
var h = require("./helper.js");
window.flag = 1;
var x = h.default(require("./p.js"));
exports.y = x;
"#,
    );
    assert!(!output.contains("import "), "{output}");
    assert!(
        output.contains(r#"h.default(require("./p.js"))"#),
        "{output}"
    );
}

#[test]
fn imported_helper_call_of_a_require_keeps_a_single_file_commonjs() {
    // A single file has no cross-module stage to convert the call later.
    let input = r#"
var h = require("./helper.js");
var x = h.default(require("./p.js"));
exports.y = x;
Object.assign(exports, require("./q.js") || {});
"#;
    let output = un_esm_standard(input);
    assert!(!output.contains("import "), "{output}");
    let output = render_pipeline(input);
    assert!(!output.contains("import "), "{output}");
    assert!(!output.contains("export "), "{output}");
    assert!(output.contains(r#"require("./p.js")"#), "{output}");
}

#[test]
fn require_assigned_inside_an_export_sequence_becomes_an_import() {
    // wild-observed in minified CommonJS:
    // `module.exports = (a = (i = r(2)).base, o = a.Words, i.Hash)`.
    let input = r#"
var i, a, o;
module.exports = (a = (i = require("./core.js")).base, o = a.Words, i.Hash);
"#;
    let output = render_pipeline(input);
    assert!(output.contains(r#"from "./core.js""#), "{output}");
    assert!(!output.contains("require("), "{output}");
    assert!(output.contains("const base = "), "{output}");
}

#[test]
fn chained_require_assignment_inside_an_export_sequence_becomes_an_import() {
    // wild-observed in minified CommonJS: `(a = (i = c = r(2)).base, …)`.
    let input = r#"
var i, c, a, o;
module.exports = (a = (i = c = require("./core.js")).base, o = a.Words, i.Hash);
"#;
    let output = render_pipeline(input);
    assert!(output.contains(r#"from "./core.js""#), "{output}");
    assert!(!output.contains("require("), "{output}");
    let c = output.find("c = ").expect("c assigned");
    let i = output.find("i = ").expect("i assigned");
    assert!(c < i, "{output}");
}

#[test]
fn webpack_getter_loop_needs_the_global_object() {
    let render = |source: &str| {
        common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        })
    };
    let global = render(&format!(
        "{GETTER_LOOP_IIFE}(exports, {{ Foo() {{ return A; }} }}); let A = 1;"
    ));
    assert!(global.contains("export { A as Foo }"), "{global}");

    // A module binding named `Object` is not the global, so the loop is not
    // webpack's getter definition and nothing becomes an export.
    let local = render(&format!(
        "import {{ Object }} from \"lib\";\n{GETTER_LOOP_IIFE}(exports, {{ Foo() {{ return A; }} }}); let A = 1;"
    ));
    assert!(!local.contains("export {"), "{local}");
    assert!(local.contains("Object.defineProperty"), "{local}");
}

/// ES module code is strict and parses under the module goal. A sloppy
/// CommonJS module with a construct that is an early error there stays
/// CommonJS, as one with a `with` statement does.
#[test]
fn strict_only_syntax_keeps_the_module_commonjs() {
    for source in [
        "var counter = 1; function drop() { return delete counter; } exports.drop = drop;",
        "var counter = 1; function drop() { return delete (counter); } exports.drop = drop;",
        "function pick(a, a) { return a; } exports.pick = pick;",
        "exports.pick = function (a, a) { return a; };",
        "function bump() { arguments = 1; } exports.bump = bump;",
        "function bump() { arguments++; } exports.bump = bump;",
        "function bump() { [eval] = [1]; } exports.bump = bump;",
        "function bump() { var eval = 1; return eval; } exports.bump = bump;",
        "function bump(arguments) { return arguments; } exports.bump = bump;",
        "function bump() { try { run(); } catch (eval) {} } exports.bump = bump;",
        "function bump() { function eval() {} } exports.bump = bump;",
        "var let = 1; exports.read = function () { return let; };",
        "exports.run = function () { outer: function inner() {} };",
        "exports.run = function () { { function inner() { return 1; } function inner() { return 2; } } };",
        "function read() { return 1; } function read() { return 2; } exports.read = read;",
        "var read = 1; function read() { return 2; } exports.read = read;",
        "var scope = {}; exports.read = function () { with (scope) { return value; } };",
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert!(!output.contains("export "), "{source}\n{output}");
        assert!(output.contains("exports."), "{source}\n{output}");
    }
}

/// Names a module may still use: an export name that is a strict reserved
/// word, and `eval` or `arguments` only read.
#[test]
fn strict_mode_names_that_esm_allows_still_convert() {
    for (source, expected) in [
        (
            "function read() { return 1; } exports.static = read;",
            "function read() { return 1; } export { read as static };",
        ),
        (
            "exports.read = function () { return eval(arguments[0]); };",
            "var _read = function () { return eval(arguments[0]); }; export { _read as read };",
        ),
        (
            "var counter = { value: 1 }; exports.drop = function () { return delete counter.value; };",
            "var counter = { value: 1 }; export const drop = function () { return delete counter.value; };",
        ),
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, expected);
    }
}

/// Strict code rejects legacy octal numbers and string escapes. A module
/// that becomes ESM gets the standard form of each value; one that stays
/// CommonJS keeps them as written.
#[test]
fn legacy_octal_literals_become_standard_forms_in_esm() {
    let source =
        r#"exports.codes = { 010: "\01", other: "\101\8", wide: 08, zero: "\0", seq: "\08" };"#;
    let output = common::render_rule(source, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert_eq_normalized(
        &output,
        r#"export const codes = { 8: "\x01", other: "\x418", wide: 8, zero: "\0", seq: "\x008" };"#,
    );

    let kept = r#"exports.codes = { 010: "\01" }; var counter = 1; exports.drop = function () { return delete counter; };"#;
    let output = common::render_rule(kept, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    });
    assert!(output.contains(r#""\01""#), "{output}");
    assert!(output.contains("010"), "{output}");
}

/// The whole pipeline: the construct reaches `UnEsm` and the output stays a
/// CommonJS module that loads in a sloppy script; the legacy literals of a
/// module that becomes ESM leave no parse error behind.
#[test]
fn strict_only_syntax_stays_commonjs_through_the_pipeline() {
    let kept = render_pipeline(
        "var counter = 1; function drop() { return delete counter; } exports.drop = drop;",
    );
    assert!(kept.contains("delete counter"), "{kept}");
    assert!(kept.contains("exports.drop"), "{kept}");
    assert!(!kept.contains("export "), "{kept}");

    // Only a script parse accepts these; the reserved word reaches `UnEsm`.
    for source in [
        "var yield = 1; exports.read = function () { return yield; };",
        "function read(package) { return package; } exports.read = read;",
        "var await = 1; exports.read = function () { return await; };",
    ] {
        let kept = render_pipeline(source);
        assert!(kept.contains("exports.read"), "{source}\n{kept}");
        assert!(!kept.contains("export "), "{source}\n{kept}");
    }

    let converted =
        render_pipeline(r#"function code() { return "\01" + 010; } exports.code = code;"#);
    assert!(converted.contains("export "), "{converted}");
    assert!(
        validate_output_modules(&[("code.js".to_string(), converted.clone())]).is_empty(),
        "{converted}"
    );
}

/// webpack writes `export * from` a CommonJS module it cannot list the
/// exports of as one guarded getter for each name some consumer reads
/// (producers webpack@4.47, with the name as an argument, and
/// webpack@5.114, with an object of getters).
#[test]
fn webpack_guarded_getters_become_export_star() {
    let expected = r#"export * from "./dep.js";"#;
    for source in [
        r#"var r = require("./dep.js"); require.o(r, "foo") && require.d(exports, { foo: function () { return r.foo; } });"#,
        r#"var r = require("./dep.js"); require.o(r, "foo") && require.d(exports, "foo", function () { return r.foo; });"#,
        r#"var r = require("./dep.js"); if (require.o(r, "foo")) require.d(exports, { foo: () => r.foo });"#,
        r#"var r = require("./dep.js"); if (require.o(r, "foo")) { require.d(exports, { foo: () => r.foo }); }"#,
        r#"var r = require("./dep.js"); if (Object.prototype.hasOwnProperty.call(r, "foo")) { require.d(exports, { foo: () => r.foo }); }"#,
        // One getter for each name, one source.
        r#"var r = require("./dep.js"); require.o(r, "foo") && require.d(exports, { foo: () => r.foo }); require.o(r, "bar") && require.d(exports, { bar: () => r.bar });"#,
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, expected);
    }
}

#[test]
fn webpack_guarded_getters_of_two_sources_become_two_export_stars() {
    // webpack does not know which source has `foo`, so both guard it.
    let output = common::render_rule(
        r#"var a = require("./a.js"); var b = require("./b.js");
require.o(a, "foo") && require.d(exports, { foo: () => a.foo });
require.o(b, "foo") && require.d(exports, { foo: () => b.foo });"#,
        |mark| wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard),
    );
    assert_eq_normalized(
        &output,
        r#"export * from "./a.js"; export * from "./b.js";"#,
    );
}

#[test]
fn a_guarded_getter_of_another_name_is_not_an_export_star() {
    for guarded in [
        // The guard, the export, and the member read name different things.
        r#"require.o(r, "foo") && require.d(exports, { bar: () => r.foo });"#,
        r#"require.o(r, "foo") && require.d(exports, { foo: () => r.bar });"#,
        r#"require.o(r, "bar") && require.d(exports, { foo: () => r.foo });"#,
        r#"require.o(s, "foo") && require.d(exports, { foo: () => r.foo });"#,
        // `export *` leaves `default` out.
        r#"require.o(r, "default") && require.d(exports, { default: () => r.default });"#,
        // The other branch runs when the source lacks the name.
        r#"if (require.o(r, "foo")) require.d(exports, { foo: () => r.foo }); else missing();"#,
    ] {
        let source =
            format!(r#"var r = require("./dep.js"); var s = require("./other.js"); {guarded}"#);
        let output = common::render_rule(&source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert!(!output.contains("export *"), "{source}\n{output}");
    }
}

fn un_esm(source: &str) -> String {
    common::render_rule(source, |mark| {
        wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
    })
}

// shape: producer webpack@4.47, alone and minified by terser@5.51. webpack
// tests the key against the names the module exports itself, or against
// `default` alone when there are none.
#[test]
fn webpack4_copy_loops_become_export_star() {
    for (source, expected) in [
        (
            r#"var dep = require("./dep.js");
for (var key in dep) if (key !== "default") (function (name) { require.d(exports, name, function () { return dep[name]; }); }(key));"#,
            r#"export * from "./dep.js";"#,
        ),
        (
            r#"var r = require("./dep.js");
for (var o in r) ["default"].indexOf(o) < 0 && function (e) { require.d(exports, e, (function () { return r[e]; })); }(o);"#,
            r#"export * from "./dep.js";"#,
        ),
        // The key declared with the binding.
        (
            r#"var o, r = require("./dep.js");
for (o in r) ["default"].indexOf(o) < 0 && function (e) { require.d(exports, e, (function () { return r[e]; })); }(o);"#,
            r#"export * from "./dep.js";"#,
        ),
        // Names the module exports itself.
        (
            r#"require.d(exports, "own", function () { return own; });
var dep = require("./dep.js");
for (var key in dep) if (["default", "own"].indexOf(key) < 0) (function (name) { require.d(exports, name, function () { return dep[name]; }); }(key));
const own = 1;"#,
            r#"export * from "./dep.js"; export const own = 1;"#,
        ),
        // webpack shares the binding with the module's own imports.
        (
            r#"var dep = require("./dep.js");
for (var key in dep) if (key !== "default") (function (name) { require.d(exports, name, function () { return dep[name]; }); }(key));
console.log(dep.alpha);"#,
            r#"import dep from "./dep.js"; export * from "./dep.js"; console.log(dep.alpha);"#,
        ),
    ] {
        assert_eq_normalized(&un_esm(source), expected);
    }
}

// shape: producer webpack@4.47. It writes the loops in the reverse order of
// the `require` calls, which run the sources in the order of the source's
// `export * from` declarations.
#[test]
fn webpack4_copy_loops_of_several_sources_take_the_order_of_the_requires() {
    let output = un_esm(
        r#"var a = require("./a.js"), b = require("./b.js");
for (var key in b) if (["default"].indexOf(key) < 0) (function (name) { require.d(exports, name, function () { return b[name]; }); }(key));
for (var key in a) if (["default"].indexOf(key) < 0) (function (name) { require.d(exports, name, function () { return a[name]; }); }(key));"#,
    );
    assert_eq_normalized(
        &output,
        r#"export * from "./a.js"; export * from "./b.js";"#,
    );
}

// shape: producer webpack@5.111, alone, minified by terser@5.51, and with ES5
// output. It collects the getters in an object, one variable for all sources.
#[test]
fn webpack5_re_export_objects_become_export_star() {
    for (source, expected) in [
        (
            r#"var dep = require("./dep.js");
var getters = {};
for (const key in dep) if (key !== "default") getters[key] = () => dep[key];
require.d(exports, getters);"#,
            r#"export * from "./dep.js";"#,
        ),
        (
            r#"var r = require("./dep.js"), i = {};
for (var a in r) "default" !== a && (i[a] = function (e) { return r[e]; }.bind(0, a));
require.d(exports, i);"#,
            r#"export * from "./dep.js";"#,
        ),
        // Names the module exports itself, in the reversed test a minifier
        // writes, and webpack's list of values.
        (
            r#"var r = require("./dep.js"), i = {};
for (let e in r) 0 > ["own", "default"].indexOf(e) && (i[e] = () => r[e]);
require.d(exports, i);
require.d(exports, ["own", 0, 1]);"#,
            r#"export * from "./dep.js"; export const own = 1;"#,
        ),
        (
            r#"var a = require("./a.js");
var getters = {};
for (const key in a) if (key !== "default") getters[key] = () => a[key];
require.d(exports, getters);
var getters = {};
var b = require("./b.js");
for (const key in b) if (key !== "default") getters[key] = () => b[key];
require.d(exports, getters);"#,
            r#"export * from "./a.js"; export * from "./b.js";"#,
        ),
        (
            r#"var a = require("./a.js"), b = require("./b.js"), i = {};
for (const e in a) "default" !== e && (i[e] = () => a[e]);
require.d(exports, i);
i = {};
for (const e in b) "default" !== e && (i[e] = () => b[e]);
require.d(exports, i);"#,
            r#"export * from "./a.js"; export * from "./b.js";"#,
        ),
    ] {
        assert_eq_normalized(&un_esm(source), expected);
    }
}

// shape: producer webpack@5.111 output.library type window: the entry defines
// its exports on a local object, which a later statement stores on a global.
#[test]
fn webpack5_re_export_object_into_a_local_object_defines_each_name() {
    let output = un_esm(
        r#"var dep = require("./dep.js");
let lib = {};
require.r(lib);
var getters = {};
for (const key in dep) if (["own", "none", "default"].indexOf(key) < 0) getters[key] = () => dep[key];
require.d(lib, getters);
var own = "own-value";
require.d(lib, ["own", 0, own, "none", 0, undefined]);
window.acme = lib;"#,
    );
    assert!(!output.contains("getters"), "got:\n{output}");
    assert!(
        output.contains("Object.defineProperty(lib, key, {"),
        "got:\n{output}"
    );
    let own = output.find("require.d(lib, [").expect("own names stay");
    assert!(output.contains("()=>own"), "got:\n{output}");
    let copy = output.find("for").expect("the loop stays");
    assert!(
        own < copy,
        "names every loop skips go first, got:\n{output}"
    );
}

// shape: hypothetical: webpack lists only a `const` by value.
#[test]
fn webpack5_definition_by_value_of_a_reassigned_binding_stays_behind_the_loop() {
    let output = un_esm(
        r#"var dep = require("./dep.js");
let lib = {};
require.r(lib);
var getters = {};
for (const key in dep) if (["own", "default"].indexOf(key) < 0) getters[key] = () => dep[key];
require.d(lib, getters);
let own = 1;
require.d(lib, ["own", 0, own]);
own = 2;
window.acme = lib;"#,
    );
    let own = output.find("require.d(lib, [").expect("own name stays");
    let copy = output.find("for").expect("the loop stays");
    assert!(copy < own && output.contains("0,"), "got:\n{output}");
}

// shape: hypothetical: the second loop does not skip the later name.
#[test]
fn webpack5_definitions_stay_behind_a_loop_that_may_define_the_same_name() {
    let output = un_esm(
        r#"var a = require("./a.js"), b = require("./b.js");
let lib = {};
require.r(lib);
var getters = {};
for (const key in a) if (["own", "default"].indexOf(key) < 0) getters[key] = () => a[key];
require.d(lib, getters);
getters = {};
for (const key in b) if (key !== "default") getters[key] = () => b[key];
require.d(lib, getters);
require.d(lib, ["own", 0, 1]);
window.acme = lib;"#,
    );
    let own = output.find("require.d(lib, [").expect("own name stays");
    let last_loop = output.rfind("for").expect("the loops stay");
    assert!(last_loop < own, "got:\n{output}");
}

// shape: hypothetical: the first loop does more than copy.
#[test]
fn webpack5_re_export_object_with_one_unreadable_loop_stays_whole() {
    let output = un_esm(
        r#"var a = require("./a.js"), b = require("./b.js");
let lib = {};
var getters = {};
for (const key in a) if (seen(key) && key !== "default") getters[key] = () => a[key];
require.d(lib, getters);
getters = {};
for (const key in b) if (key !== "default") getters[key] = () => b[key];
require.d(lib, getters);
window.acme = lib;"#,
    );
    assert!(!output.contains("defineProperty"), "got:\n{output}");
    assert_eq!(output.matches("require.d(lib, getters)").count(), 2);
}

#[test]
fn a_getter_object_with_another_use_is_not_an_export_star() {
    for statements in [
        // Another name in the object.
        r#"var getters = {}; getters.extra = () => 1; for (const key in dep) if (key !== "default") getters[key] = () => dep[key]; require.d(exports, getters);"#,
        r#"var getters = { extra: () => 1 }; for (const key in dep) if (key !== "default") getters[key] = () => dep[key]; require.d(exports, getters);"#,
        // Defined before the loop fills it.
        r#"var getters = {}; require.d(exports, getters); for (const key in dep) if (key !== "default") getters[key] = () => dep[key];"#,
        // The second loop adds to the first one's getters.
        r#"var getters = {}; for (const key in dep) if (key !== "default") getters[key] = () => dep[key]; for (const key in other) if (key !== "default") getters[key] = () => other[key]; require.d(exports, getters);"#,
        // Something else reads it.
        r#"var getters = {}; for (const key in dep) if (key !== "default") getters[key] = () => dep[key]; require.d(exports, getters); console.log(getters);"#,
        // Every getter reads the last key.
        r#"var getters = {}; for (var key in dep) if (key !== "default") getters[key] = () => dep[key]; require.d(exports, getters);"#,
        // The values, not getters of them.
        r#"var getters = {}; for (const key in dep) if (key !== "default") getters[key] = dep[key]; require.d(exports, getters);"#,
    ] {
        let source = format!(
            r#"var dep = require("./dep.js"), other = require("./other.js"); {statements}"#
        );
        let output = un_esm(&source);
        assert!(!output.contains("export *"), "{source}\n{output}");
    }
}

#[test]
fn a_keyed_getter_loop_that_is_not_a_re_export_is_not_an_export_star() {
    for statements in [
        // `export *` leaves `default` out.
        r#"for (var key in dep) if (["own"].indexOf(key) < 0) (function (name) { require.d(exports, name, function () { return dep[name]; }); }(key));"#,
        // The loop skips a name that `export *` would add.
        r#"for (var key in dep) if (["default", "missing"].indexOf(key) < 0) (function (name) { require.d(exports, name, function () { return dep[name]; }); }(key));"#,
        // Copies the listed names.
        r#"for (var key in dep) if (["default"].indexOf(key) >= 0) (function (name) { require.d(exports, name, function () { return dep[name]; }); }(key));"#,
        // Reads another source.
        r#"for (var key in dep) if (key !== "default") (function (name) { require.d(exports, name, function () { return other[name]; }); }(key));"#,
        // The getter reads the loop's key, the last one by then.
        r#"for (var key in dep) if (key !== "default") (function (name) { require.d(exports, name, function () { return dep[key]; }); }(key));"#,
        // Something reads the key after the loop.
        r#"for (var key in dep) if (key !== "default") (function (name) { require.d(exports, name, function () { return dep[name]; }); }(key)); console.log(key);"#,
        // More than the copy.
        r#"for (var key in dep) if (key !== "default") (function (name) { require.d(exports, name, function () { return dep[name]; }); seen(name); }(key));"#,
    ] {
        let source = format!(
            r#"var dep = require("./dep.js"), other = require("./other.js"); {statements} require.d(exports, "own", function () {{ return 1; }});"#
        );
        let output = un_esm(&source);
        assert!(!output.contains("export *"), "{source}\n{output}");
    }
}

#[test]
fn commonjs_strings_written_as_template_literals_recover() {
    // Some Rolldown releases print `require` specifiers and the `__esModule`
    // name of a minified CommonJS chunk as template literals.
    let input = r#"
"use strict";
Object.defineProperty(exports, `__esModule`, { value: true });
var a = require(`dep-view`);
exports.run = () => a.view(`x`);
"#;
    let output = crate::common::render(input);
    assert!(output.contains(r#"from "dep-view""#), "{output}");
    assert!(output.contains("export const run"), "{output}");
    assert!(!output.contains("__esModule"), "{output}");
}

/// An export declares no module binding under a name a direct eval may refer
/// to, and a local of that name keeps it.
#[test]
fn named_export_adds_no_binding_a_direct_eval_may_read() {
    for (source, expected) in [
        (
            r#"exports.a = 1; exports.b = eval("typeof a");"#,
            r#"var _a = 1; export { _a as a }; export const b = eval("typeof a");"#,
        ),
        (
            r#"var a = 2; exports.a = 1; exports.f = function () { return eval("a"); };"#,
            r#"var a = 2; var _a = 1; export { _a as a }; export const f = function () { return eval("a"); };"#,
        ),
        (
            r#"var a = 2; exports.a = 1; exports.f = function (code) { return eval(code); };"#,
            r#"var a = 2; var _a = 1; export { _a as a }; var _f = function (code) { return eval(code); }; export { _f as f };"#,
        ),
        (
            r#"var n = 0; exports.a = n; n = 1; exports.b = eval("typeof a");"#,
            r#"var n = 0; var _a = n; export { _a as a }; n = 1; export const b = eval("typeof a");"#,
        ),
        // The prefixed local avoids the names the source mentions too.
        (
            r#"exports.a = 1; exports.b = eval("typeof a + typeof _a");"#,
            r#"var _a_2 = 1; export { _a_2 as a }; export const b = eval("typeof a + typeof _a");"#,
        ),
        // A local exported by its own name adds no binding.
        (
            r#"function read(code) { return eval(code); } exports.read = read;"#,
            r#"function read(code) { return eval(code); } export { read };"#,
        ),
    ] {
        let output = common::render_rule(source, |mark| {
            wakaru_core::rules::UnEsm::new(mark, RewriteLevel::Standard)
        });
        assert_eq_normalized(&output, expected);
    }
}
