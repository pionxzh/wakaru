mod common;

use common::{assert_eq_normalized, inspect_rule_output, normalize};
use swc_core::common::{sync::Lrc, FileName, Mark, SourceMap, GLOBALS};
use swc_core::ecma::ast::{Expr, Ident, JSXElementName, Module};
use swc_core::ecma::codegen::{text_writer::JsWriter, Config, Emitter};
use swc_core::ecma::parser::{lexer::Lexer, EsSyntax, Parser, StringInput, Syntax};
use swc_core::ecma::transforms::base::resolver;
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};
use wakaru_core::facts::{collect_module_facts, ModuleFacts, ModuleFactsMap};
use wakaru_core::namespace_decomposition::run_namespace_decomposition;
use wakaru_core::{apply_rules, RulePipelineOptions};

/// Parse ESM source, collect facts, run namespace decomposition with given
/// cross-module facts, and return the emitted code.
fn run_decomp(source: &str, facts: &ModuleFactsMap) -> String {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let fm = cm.new_source_file(
            FileName::Custom("test.js".to_string()).into(),
            source.to_string(),
        );
        let lexer = Lexer::new(
            Syntax::Es(EsSyntax {
                jsx: true,
                ..Default::default()
            }),
            Default::default(),
            StringInput::from(&*fm),
            None,
        );
        let mut parser = Parser::new_from(lexer);
        let mut module = parser.parse_module().expect("parse failed");

        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));

        run_namespace_decomposition(&mut module, facts, None, unresolved_mark);

        let mut output = Vec::new();
        {
            let mut emitter = Emitter {
                cfg: Config::default().with_minify(false),
                cm: cm.clone(),
                comments: None,
                wr: JsWriter::new(cm, "\n", &mut output, None),
            };
            emitter.emit_module(&module).expect("emit failed");
        }
        String::from_utf8(output).expect("utf8")
    })
}

/// Like `run_decomp` but also runs `UnImportRename` (and friends) afterward.
/// Used to verify that rewritten usages carry the right `SyntaxContext` so that
/// downstream `(sym, ctxt)` renaming matches them.
fn run_decomp_then_rename(source: &str, facts: &ModuleFactsMap) -> String {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let fm = cm.new_source_file(
            FileName::Custom("test.js".to_string()).into(),
            source.to_string(),
        );
        let lexer = Lexer::new(
            Syntax::Es(EsSyntax {
                jsx: true,
                ..Default::default()
            }),
            Default::default(),
            StringInput::from(&*fm),
            None,
        );
        let mut parser = Parser::new_from(lexer);
        let mut module = parser.parse_module().expect("parse failed");

        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));

        run_namespace_decomposition(&mut module, facts, None, unresolved_mark);
        apply_rules(
            &mut module,
            unresolved_mark,
            RulePipelineOptions::between("UnImportRename", "UnImportRename"),
        );

        let mut output = Vec::new();
        {
            let mut emitter = Emitter {
                cfg: Config::default().with_minify(false),
                cm: cm.clone(),
                comments: None,
                wr: JsWriter::new(cm, "\n", &mut output, None),
            };
            emitter.emit_module(&module).expect("emit failed");
        }
        String::from_utf8(output).expect("utf8")
    })
}

fn run_decomp_then_late_pipeline(source: &str, facts: &ModuleFactsMap) -> String {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let fm = cm.new_source_file(
            FileName::Custom("test.js".to_string()).into(),
            source.to_string(),
        );
        let lexer = Lexer::new(
            Syntax::Es(EsSyntax {
                jsx: true,
                ..Default::default()
            }),
            Default::default(),
            StringInput::from(&*fm),
            None,
        );
        let mut parser = Parser::new_from(lexer);
        let mut module = parser.parse_module().expect("parse failed");

        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));

        run_namespace_decomposition(&mut module, facts, None, unresolved_mark);
        apply_rules(
            &mut module,
            unresolved_mark,
            RulePipelineOptions::between("UnTemplateLiteral", "DeadImports"),
        );

        let mut output = Vec::new();
        {
            let mut emitter = Emitter {
                cfg: Config::default().with_minify(false),
                cm: cm.clone(),
                comments: None,
                wr: JsWriter::new(cm, "\n", &mut output, None),
            };
            emitter.emit_module(&module).expect("emit failed");
        }
        String::from_utf8(output).expect("utf8")
    })
}

/// Collect facts from ESM source (simulates a target module).
fn facts_for(source: &str) -> ModuleFacts {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let fm = cm.new_source_file(
            FileName::Custom("target.js".to_string()).into(),
            source.to_string(),
        );
        let lexer = Lexer::new(
            Syntax::Es(EsSyntax::default()),
            Default::default(),
            StringInput::from(&*fm),
            None,
        );
        let mut parser = Parser::new_from(lexer);
        let mut module = parser.parse_module().expect("parse failed");

        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));

        collect_module_facts(&module)
    })
}

// ── Namespace import decomposition ─────────────────────────────────

#[test]
fn decompose_namespace_import_to_named() {
    let target_facts = facts_for(
        r#"
export function createStore() {}
export function applyMiddleware() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-11.js", target_facts);

    let input = r#"
import * as r from "./module-11.js";
const p = r.createStore(u, r.applyMiddleware(d));
"#;
    let expected = r#"
import { applyMiddleware, createStore } from "./module-11.js";
const p = createStore(u, applyMiddleware(d));
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

/// Below standard `UnIndirectCall` keeps `(0, r.x)(…)`. Calling the imported
/// binding has no receiver either, so the wrapper goes with the member.
#[test]
fn decomposed_indirect_call_drops_comma_wrapper() {
    let target_facts = facts_for(
        r#"
export function helper() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-11.js", target_facts);

    let input = r#"
import r from "./module-11.js";
const v = (0, r.helper)(1);
const w = (0, other.helper)(2);
"#;
    let expected = r#"
import { helper } from "./module-11.js";
const v = helper(1);
const w = (0, other.helper)(2);
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

/// `t.describe()` passes the namespace as `this`, and the provider's
/// `describe` reads it, so that name keeps its member call while the others
/// decompose.
#[test]
fn receiver_reading_export_called_through_namespace_stays_a_member_call() {
    let target_facts = facts_for(
        r#"
export const label = "x";
export const describe = function () { return this.label; };
export function plain() { return 1; }
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-11.js", target_facts);

    let input = r#"
import * as t from "./module-11.js";
const a = t.describe();
const b = t.plain();
const c = t.label;
"#;
    let expected = r#"
import * as t from "./module-11.js";
import { label, plain } from "./module-11.js";
const a = t.describe();
const b = plain();
const c = label;
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

/// Reading the function or calling it without a receiver passes no `this`
/// either way, so those uses still decompose.
#[test]
fn receiver_reading_export_without_a_member_call_decomposes() {
    let target_facts = facts_for(
        r#"
export const describe = function () { return this.label; };
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-11.js", target_facts);

    let input = r#"
import * as t from "./module-11.js";
const f = t.describe;
const v = (0, t.describe)();
"#;
    let expected = r#"
import { describe } from "./module-11.js";
const f = describe;
const v = describe();
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

/// Function declarations, renamed exports, the default export, a tagged
/// template, and an optional call all count.
#[test]
fn receiver_reading_exports_keep_every_receiver_passing_call() {
    let target_facts = facts_for(
        r#"
function run() { return this; }
export { run as go };
export default function () { return this; }
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-11.js", target_facts);

    let input = r#"
import * as t from "./module-11.js";
t.go();
t.default();
t.go`x`;
t.go?.();
"#;
    let expected = r#"
import * as t from "./module-11.js";
t.go();
t.default();
t.go`x`;
t.go?.();
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

/// Babel's `_extends` reads `this` only to forward it to `Object.assign` or
/// a copy loop, neither of which reads it, so its calls still decompose.
#[test]
fn receiver_forwarding_helper_export_decomposes() {
    // shape: webpack 4 module holding Babel's `_extends`, as recovered in the
    // webpack4_unpack fixture (`module-7.js`).
    let target_facts = facts_for(
        r#"
export function a() {
    return (a = Object.assign ? Object.assign.bind() : function(e) {
        for(let t = 1; t < arguments.length; t++){
            const n = arguments[t];
            for(const r in n){
                if (Object.prototype.hasOwnProperty.call(n, r)) {
                    e[r] = n[r];
                }
            }
        }
        return e;
    }).apply(this, arguments);
}
"#,
    );
    assert!(target_facts.receiver_observing_exports.is_empty());
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-7.js", target_facts);

    let input = r#"
import * as r from "./module-7.js";
const v = r.a(q, e);
"#;
    let expected = r#"
import { a } from "./module-7.js";
const v = a(q, e);
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

/// Babel's async wrapper only forwards `this` to the generator it builds, so
/// the export observes its receiver exactly when that generator does.
#[test]
fn async_wrapper_export_follows_its_generator() {
    // shape: producer @babel/core@7.28.5 @babel/plugin-transform-async-to-generator@7.28.6
    // on `export async function fetchData(a) { return await load(a); }` and
    // `export async function describe() { return await this.label; }`.
    let target_facts = facts_for(
        r#"
function asyncGeneratorStep(n, t, e, r, o, a, c) { try { var i = n[a](c), u = i.value; } catch (n) { return void e(n); } i.done ? t(u) : Promise.resolve(u).then(r, o); }
function _asyncToGenerator(n) { return function () { var t = this, e = arguments; return new Promise(function (r, o) { var a = n.apply(t, e); function _next(n) { asyncGeneratorStep(a, r, o, _next, _throw, "next", n); } function _throw(n) { asyncGeneratorStep(a, r, o, _next, _throw, "throw", n); } _next(void 0); }); }; }
export function fetchData(_x) {
  return _fetchData.apply(this, arguments);
}
function _fetchData() {
  _fetchData = _asyncToGenerator(function* (a) {
    return yield load(a);
  });
  return _fetchData.apply(this, arguments);
}
export function describe() {
  return _describe.apply(this, arguments);
}
function _describe() {
  _describe = _asyncToGenerator(function* () {
    return yield this.label;
  });
  return _describe.apply(this, arguments);
}
"#,
    );
    assert_eq!(target_facts.receiver_observing_exports, vec!["describe"]);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-11.js", target_facts);

    let input = r#"
import * as t from "./module-11.js";
t.fetchData(1);
t.describe();
"#;
    let expected = r#"
import * as t from "./module-11.js";
import { fetchData } from "./module-11.js";
fetchData(1);
t.describe();
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

/// The minified wrapper forwards inside its own replacement, and the async
/// helper is imported, so only the generator literal is visible.
#[test]
fn minified_async_wrapper_with_imported_helper_decomposes() {
    // shape: hypothetical, reduced from Terser output of a Babel async wrapper
    // whose `_asyncToGenerator` and regenerator runtime come from other modules.
    let target_facts = facts_for(
        r#"
import J from "./async-to-generator.js";
import V from "./regenerator.js";
export function fetchData(U) {
    return te.apply(this, arguments);
}
function te() {
    return (te = J(V.mark(function U(B) {
        return V.wrap(function(U) {
            return U.abrupt("return", load(B));
        }, U);
    }))).apply(this, arguments);
}
"#,
    );
    assert!(target_facts.receiver_observing_exports.is_empty());
}

/// An export whose value is a wrapping call counts by the function literals
/// passed to it; a call with none says nothing about a receiver.
#[test]
fn wrapping_call_export_follows_its_function_literals() {
    // shape: producer @babel/core@7.28.5 @babel/plugin-transform-async-to-generator@7.28.6
    // on `exports.describe = async function () { return this.label; }`, after
    // `UnEsm`; `make` and `count` are hypothetical controls.
    let target_facts = facts_for(
        r#"
export const describe = _asyncToGenerator(function* () {
  return this.label;
});
export const make = build();
export const count = wrap(function () { return 1; });
"#,
    );
    assert_eq!(target_facts.receiver_observing_exports, vec!["describe"]);
}

/// A receiver forwarded to a function the module cannot see may be read
/// there, so the export keeps its member calls.
#[test]
fn receiver_forwarded_to_unknown_function_counts_as_observed() {
    let target_facts = facts_for(
        r#"
import impl from "./impl.js";
export function run() {
    return impl.apply(this, arguments);
}
"#,
    );
    assert_eq!(target_facts.receiver_observing_exports, vec!["run"]);
}

/// UnEsm keeps the property write when it recovers
/// `module.exports.size = function () { … }` after `module.exports = f`.
#[test]
fn export_through_an_assignment_chain_follows_its_function_literal() {
    let target_facts = facts_for(
        r#"
const f = function () { return 1; };
export default f;
export const size = f.size = function () { return this.n; };
export const flag = f.flag = true;
"#,
    );
    assert_eq!(target_facts.receiver_observing_exports, vec!["size"]);
}

#[test]
fn reserved_export_name_uses_safe_import_alias() {
    let target_facts = facts_for(
        r#"
const value = 1;
export { value as in };
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-2.js", target_facts);

    let input = r#"
import r from "./module-2.js";
console.log(r.in);
"#;
    let expected = r#"
import { in as in_1 } from "./module-2.js";
console.log(in_1);
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected);
}

#[test]
fn namespace_bare_access_prevents_decomposition() {
    // `Object.keys(r)` is a bare usage — the namespace object itself is needed,
    // so decomposition isn't safe.
    let target_facts = facts_for(r#"export function foo() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import * as r from "./mod.js";
r.foo();
Object.keys(r);
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import * as r from"),
        "should keep namespace import, got: {output}"
    );
}

#[test]
fn namespace_default_access_becomes_a_default_import() {
    // A namespace's `default` property is the provider's default export, so
    // the default import takes over the namespace's own name.
    let target_facts = facts_for(
        r#"
export default function d() {}
export function foo() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import * as r from "./mod.js";
r.foo();
r.default();
"#;
    let expected = r#"
import r, { foo } from "./mod.js";
foo();
r();
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn namespace_default_access_reuses_a_sibling_default_import() {
    let target_facts = facts_for(r#"export default function d() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import d, * as r from "./mod.js";
r.default(d);
"#;
    let expected = r#"
import d from "./mod.js";
d(d);
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn default_import_default_access_prevents_decomposition() {
    // The `default` property of a default import is a property of the
    // exported value, not another import.
    let target_facts = facts_for(
        r#"
export default function d() {}
export function foo() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import r from "./mod.js";
r.foo();
r.default();
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import r from"),
        "should keep the default import when .default is accessed, got: {output}"
    );
}

#[test]
fn namespace_default_access_without_a_provider_default_prevents_decomposition() {
    let target_facts = facts_for(r#"export function foo() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import * as r from "./mod.js";
r.foo();
r.default();
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import * as r from"),
        "should keep the namespace import without a provider default, got: {output}"
    );
}

// ── Nested member access on a default import ───────────────────────

#[test]
fn nested_member_access_on_default_import_decomposes() {
    // The `u.d.take(e)` shape from a webpack 4 module. `u` is a default
    // import whose accessed prop is `d`; target module exports `d`.
    let target_facts = facts_for(r#"export function d() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-2.js", target_facts);

    let input = r#"
import u from "./module-2.js";
function g(e) {
    if (k = u.d.take(e)) return 1;
    if (k = u.d.put(e)) return 2;
    return 0;
}
"#;
    let output = run_decomp(input, &facts);
    assert!(
        !normalize(&output).contains("import u from"),
        "expected decomposition, got:\n{output}"
    );
}

#[test]
fn free_reference_with_export_spelling_uses_alias() {
    // `ready.run()` reads a global `ready`; importing the export as `ready`
    // would capture it.
    let target_facts = facts_for(
        r#"
export function ready() {}
export function other() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-2.js", target_facts);

    let input = r#"
import * as r from "./module-2.js";
ready.run(() => [r.ready(), r.other()]);
"#;
    let expected = r#"
import { other, ready as ready_1 } from "./module-2.js";
ready.run(() => [ready_1(), other()]);
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected);
}

#[test]
fn nested_member_access_with_collision_aliases() {
    // Top-level `const d` already exists, so the
    // accessed prop `u.d` must alias to `d_1` on decomposition.
    let target_facts = facts_for(r#"export function d() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-2.js", target_facts);

    let input = r#"
import u from "./module-2.js";
const d = { toString() { return "X"; } };
function g(e) { return u.d.take(e); }
"#;
    let output = run_decomp(input, &facts);
    assert!(
        !normalize(&output).contains("import u from"),
        "expected aliased decomposition, got:\n{output}"
    );
    assert!(
        normalize(&output).contains("d as d_1") || normalize(&output).contains("d_1.take"),
        "expected d_1 alias, got:\n{output}"
    );
}

#[test]
fn partial_decomposition_keeps_namespace_for_alias_heavy_import() {
    let target_facts = facts_for(
        r#"
export function a() {}
export function e() {}
export function f() {}
export function k() {}
export function s() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-2.js", target_facts);

    let input = r#"
import l from "./module-2.js";
function a(e) { return l.a(e); }
function f(e) { return l.f(e); }
function run(t, r, e) {
    const s = l.s(e);
    return l.k.apply(undefined, [t, ...r, e]) || s;
}
"#;
    let expected = r#"
import l, { k } from "./module-2.js";
function a(e) { return l.a(e); }
function f(e) { return l.f(e); }
function run(t, r, e) {
    const s = l.s(e);
    return k.apply(undefined, [t, ...r, e]) || s;
}
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn partial_namespace_decomposition_uses_separate_named_import() {
    let target_facts = facts_for(
        r#"
export function a() {}
export function e() {}
export function f() {}
export function k() {}
export function s() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-2.js", target_facts);

    let input = r#"
import * as l from "./module-2.js";
function a(e) { return l.a(e); }
function f(e) { return l.f(e); }
function run(t, r, e) {
    const s = l.s(e);
    return l.k.apply(undefined, [t, ...r, e]) || s;
}
"#;
    let expected = r#"
import * as l from "./module-2.js";
import { k } from "./module-2.js";
function a(e) { return l.a(e); }
function f(e) { return l.f(e); }
function run(t, r, e) {
    const s = l.s(e);
    return k.apply(undefined, [t, ...r, e]) || s;
}
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn lowercase_member_component_in_classic_jsx_keeps_namespace() {
    let target_facts = facts_for(
        r#"
export function a() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./router.js", target_facts);

    let input = r#"
import s from "./router.js";
const el = createElement(s.a, { history });
"#;
    let expected = r#"
import router from "./router.js";
const el = <router.a history={history}/>;
"#;
    assert_eq_normalized(
        &run_decomp_then_late_pipeline(input, &facts),
        expected.trim(),
    );
}

#[test]
fn decomposition_aliases_against_other_import_locals() {
    let target_facts = facts_for(
        r#"
export function a() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-9.js", target_facts);

    let input = r#"
import a from "./module-12.js";
import l from "./module-9.js";
a.a();
l.a.fixed();
"#;
    let expected = r#"
import a from "./module-12.js";
import { a as a_1 } from "./module-9.js";
a.a();
a_1.fixed();
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn decomposition_alias_survives_import_rename_cleanup() {
    let target_facts = facts_for(
        r#"
export function a() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-9.js", target_facts);

    let input = r#"
import a from "./module-12.js";
import l from "./module-9.js";
a.a();
l.a.fixed();
"#;
    let expected = r#"
import a from "./module-12.js";
import { a as a_1 } from "./module-9.js";
a.a();
a_1.fixed();
"#;
    assert_eq_normalized(&run_decomp_then_rename(input, &facts), expected.trim());
}

#[test]
fn decomposition_alias_survives_late_pipeline_cleanup() {
    let target_facts = facts_for(
        r#"
export function a() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-9.js", target_facts);

    let input = r#"
import a from "./module-12.js";
import l from "./module-9.js";
a.a();
export const buffers = l.a;
"#;
    // `ImportSourceRename` names the default import `module12`, which frees
    // `a`, so the decomposed alias drops its `_1` suffix.
    let expected = r#"
import module12 from "./module-12.js";
import { a } from "./module-9.js";
module12.a();
export const buffers = a;
"#;
    assert_eq_normalized(
        &run_decomp_then_late_pipeline(input, &facts),
        expected.trim(),
    );
}

#[test]
fn decomposition_aliases_after_skipped_alias_heavy_candidate() {
    let mut facts = ModuleFactsMap::new();
    facts.insert(
        "./module-12.js",
        facts_for(
            r#"
export function a() {}
export function b() {}
export function c() {}
"#,
        ),
    );
    facts.insert(
        "./module-9.js",
        facts_for(
            r#"
export function a() {}
"#,
        ),
    );

    let input = r#"
import a from "./module-12.js";
import l from "./module-9.js";
const b = 1;
const c = 2;
a.a();
a.b();
a.c();
export const buffers = l.a;
"#;
    let expected = r#"
import a from "./module-12.js";
import { a as a_1 } from "./module-9.js";
const b = 1;
const c = 2;
a.a();
a.b();
a.c();
export const buffers = a_1;
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn nested_member_access_with_inner_shadow_decomposes() {
    // `u` is a default import, but there's an inner
    // `function u(e) {}` in a different scope. The inner binding should NOT
    // block decomposition because it has a different SyntaxContext.
    let target_facts = facts_for(r#"export function d() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-2.js", target_facts);

    let input = r#"
import u from "./module-2.js";
const top = () => {
    function u(e) { return e; }
    return u(1);
};
function g(e) { return u.d.take(e); }
"#;
    let output = run_decomp(input, &facts);
    assert!(
        !normalize(&output).contains("import u from"),
        "inner function u should not block decomposition, got:\n{output}"
    );
}

// ── Default import decomposition ───────────────────────────────────

#[test]
fn decompose_default_import_to_named() {
    let target_facts = facts_for(
        r#"
export function createStore() {}
export function applyMiddleware() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-11.js", target_facts);

    let input = r#"
import r from "./module-11.js";
const p = r.createStore(u, r.applyMiddleware(d));
"#;
    let expected = r#"
import { applyMiddleware, createStore } from "./module-11.js";
const p = createStore(u, applyMiddleware(d));
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn apply_left_for_un_argument_spread() {
    // After decomposition, r.fn.apply(undefined, args) becomes fn.apply(undefined, args).
    // UnArgumentSpread (Stage 3) handles Pattern 1: fn.apply(null, args) → fn(...args).
    let target_facts = facts_for(
        r#"
export function createStore() {}
export function applyMiddleware() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-11.js", target_facts);

    let input = r#"
import r from "./module-11.js";
const p = r.createStore(u, r.applyMiddleware.apply(undefined, d));
"#;
    let expected = r#"
import { applyMiddleware, createStore } from "./module-11.js";
const p = createStore(u, applyMiddleware.apply(undefined, d));
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

// ── Safety: bare binding usage prevents decomposition ──────────────

#[test]
fn bare_binding_prevents_decomposition() {
    let target_facts = facts_for(r#"export function foo() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import r from "./mod.js";
console.log(r.foo);
doSomething(r);
"#;
    let output = run_decomp(input, &facts);
    // Should NOT decompose because `r` is used bare
    assert!(
        normalize(&output).contains("import r from"),
        "should keep default import, got: {output}"
    );
}

// ── Safety: computed access prevents decomposition ─────────────────

#[test]
fn computed_access_prevents_decomposition() {
    let target_facts = facts_for(r#"export function foo() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import r from "./mod.js";
r[someKey];
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import r from"),
        "should keep default import, got: {output}"
    );
}

#[test]
fn assignment_target_prevents_decomposition() {
    let target_facts = facts_for(r#"export function foo() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import r from "./mod.js";
r.foo = 1;
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import r from"),
        "should keep default import for member assignment, got: {output}"
    );
}

#[test]
fn update_target_prevents_decomposition() {
    let target_facts = facts_for(r#"export let foo = 0;"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import * as r from "./mod.js";
r.foo++;
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import * as r from"),
        "should keep namespace import for member update, got: {output}"
    );
}

#[test]
fn delete_target_prevents_decomposition() {
    let target_facts = facts_for(r#"export function foo() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import r from "./mod.js";
delete r.foo;
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import r from"),
        "should keep default import for member delete, got: {output}"
    );
}

// ── Safety: target doesn't export accessed name ────────────────────

#[test]
fn missing_export_prevents_decomposition() {
    let target_facts = facts_for(r#"export function bar() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import r from "./mod.js";
r.foo();
"#;
    let output = run_decomp(input, &facts);
    // `foo` is not exported by target, so don't decompose
    assert!(
        normalize(&output).contains("import r from"),
        "should keep default import, got: {output}"
    );
}

// ── Safety: unknown target module ──────────────────────────────────

#[test]
fn unknown_target_prevents_decomposition() {
    let facts = ModuleFactsMap::new(); // no facts at all

    let input = r#"
import r from "./unknown.js";
r.foo();
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import r from"),
        "should keep default import, got: {output}"
    );
}

// ── No-op when no default imports ──────────────────────────────────

#[test]
fn named_import_untouched() {
    let target_facts = facts_for(r#"export function foo() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import { foo } from "./mod.js";
foo();
"#;
    let output = run_decomp(input, &facts);
    assert_eq_normalized(&output, input.trim());
}

// ── Multiple decompositions ────────────────────────────────────────

#[test]
fn multiple_imports_decomposed() {
    let facts_a = facts_for(r#"export function x() {} export function y() {}"#);
    let facts_b = facts_for(r#"export function z() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./a.js", facts_a);
    facts.insert("./b.js", facts_b);

    let input = r#"
import a from "./a.js";
import b from "./b.js";
a.x();
a.y();
b.z();
"#;
    let expected = r#"
import { x, y } from "./a.js";
import { z } from "./b.js";
x();
y();
z();
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

// ── Regression: nested shadowing prevents decomposition ────────────

#[test]
fn inner_scope_shadow_uses_alias() {
    let target_facts = facts_for(r#"export function foo() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    // `foo` is a parameter in an inner function — decomposition aliases
    // the import to avoid collision: `import { foo as foo_1 } from "./mod"`
    let input = r#"
import r from "./mod.js";
function g(foo) { return r.foo + foo; }
"#;
    let expected = r#"
import { foo as foo_1 } from "./mod.js";
function g(foo) { return foo_1 + foo; }
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn var_decl_in_function_body_shadow_uses_alias() {
    let target_facts = facts_for(r#"export function a() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import h from "./mod.js";
function f(t) { var a = t; return h.a(a); }
"#;
    let expected = r#"
import { a as a_1 } from "./mod.js";
function f(t) { var a = t; return a_1(a); }
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn catch_param_shadow_uses_alias() {
    let target_facts = facts_for(r#"export function err() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import r from "./mod.js";
try { r.err(); } catch (err) { console.log(err); }
"#;
    let expected = r#"
import { err as err_1 } from "./mod.js";
try { err_1(); } catch (err) { console.log(err); }
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn arrow_param_shadow_uses_alias() {
    let target_facts = facts_for(r#"export function x() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import r from "./mod.js";
const fn = (x) => r.x + x;
"#;
    let expected = r#"
import { x as x_1 } from "./mod.js";
const fn = (x) => x_1 + x;
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

// ── Regression: mixed imports preserved ────────────────────────────

#[test]
fn mixed_import_preserves_named_specifiers() {
    let target_facts = facts_for(
        r#"
export function Fragment() {}
export function createElement() {}
export function useState() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./react.js", target_facts);

    let input = r#"
import React, { useState } from "./react.js";
React.createElement("div");
React.Fragment;
useState();
"#;
    let expected = r#"
import { useState, Fragment, createElement } from "./react.js";
createElement("div");
Fragment;
useState();
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

// ── Regression: aliased named specifier must not be reused for wrong export ──

#[test]
fn aliased_local_same_as_decomposed_prop_synthesizes_new_alias() {
    // Scenario: `import React, { foo as bar }` — local `bar` points at export `foo`.
    // When the user accesses `React.bar`, we need a specifier for export `bar`,
    // NOT reuse the existing local `bar`.
    let target_facts = facts_for(
        r#"
export function foo() {}
export function bar() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./react.js", target_facts);

    let input = r#"
import React, { foo as bar } from "./react.js";
bar();
React.bar();
"#;
    // `React.bar` needs a specifier for export `bar`. The existing local `bar`
    // points at export `foo`, so we must synthesize a separate alias `bar_1`.
    let expected = r#"
import { foo as bar, bar as bar_1 } from "./react.js";
bar();
bar_1();
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn aliased_local_matching_access_reuses_existing_local() {
    // `import React, { foo as bar }` and access `React.foo` — the existing local
    // `bar` already refers to export `foo`, so reuse it instead of adding a
    // redundant `{ foo }` specifier.
    let target_facts = facts_for(
        r#"
export function foo() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./react.js", target_facts);

    let input = r#"
import React, { foo as bar } from "./react.js";
bar();
React.foo();
"#;
    let expected = r#"
import { foo as bar } from "./react.js";
bar();
bar();
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

// ── Regression: ctxt propagated on reused aliased locals ──────────────

#[test]
fn reused_aliased_local_usage_has_binding_ctxt() {
    // Without ctxt propagation, rewritten usages carry `SyntaxContext::empty()`
    // while the original binding carries the real resolver ctxt. UnImportRename
    // then only renames the binding + original usages and misses the rewritten
    // ones, leaving an undefined `bar` reference.
    let target_facts = facts_for(
        r#"
export function foo() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./react.js", target_facts);

    let input = r#"
import React, { foo as bar } from "./react.js";
bar();
React.foo();
"#;
    // UnImportRename collapses `{ foo as bar }` → `{ foo }` and renames bar → foo
    // across all refs. Both call sites must end up as `foo()`.
    let expected = r#"
import { foo } from "./react.js";
foo();
foo();
"#;
    assert_eq_normalized(&run_decomp_then_rename(input, &facts), expected.trim());
}

#[test]
fn no_duplicate_specifier_when_already_imported() {
    let target_facts = facts_for(
        r#"
export function Fragment() {}
export function createElement() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./react.js", target_facts);

    // Fragment is already imported as named — decomposing React.Fragment
    // should NOT add a second Fragment specifier
    let input = r#"
import React, { Fragment } from "./react.js";
React.createElement("div");
React.Fragment;
"#;
    let expected = r#"
import { Fragment, createElement } from "./react.js";
createElement("div");
Fragment;
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

// ── JSX member expression decomposition ───────────────────────────

#[test]
fn jsx_lowercase_member_prevents_decomposition() {
    let target_facts = facts_for(r#"export function a() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    // <u.a> uses a lowercase prop — decomposing to <a> would produce an
    // HTML anchor element instead of a component reference.
    let input = r#"
import u from "./mod.js";
const x = <u.a />;
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import u from"),
        "lowercase JSX member should prevent decomposition, got: {output}"
    );
}

#[test]
fn jsx_factory_lowercase_member_arg_prevents_decomposition() {
    let target_facts = facts_for(r#"export function a() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    // `jsx(u.a, ...)` is equivalent to `<u.a />`; decomposing to `jsx(a, ...)`
    // would later recover as `<a />`, an intrinsic anchor element.
    let input = r#"
import u from "./mod.js";
const x = jsx(u.a, {});
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import u from"),
        "lowercase JSX factory tag should prevent decomposition, got: {output}"
    );
}

#[test]
fn jsx_factory_uppercase_member_arg_decomposes() {
    let target_facts = facts_for(r#"export function Icon() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import u from "./mod.js";
const x = jsx(u.Icon, {});
"#;
    let expected = r#"
import { Icon } from "./mod.js";
const x = jsx(Icon, {});
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn jsx_factory_namespace_default_arg_follows_the_namespace_name() {
    let target_facts = facts_for(r#"export default function Icon() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    // `jsx(Icon.default, ...)` becomes `jsx(Icon, ...)`: the tag takes the
    // namespace's name, so its case decides the recovered element.
    let input = r#"
import * as Icon from "./mod.js";
const x = jsx(Icon.default, {});
"#;
    let expected = r#"
import Icon from "./mod.js";
const x = jsx(Icon, {});
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());

    let input = r#"
import * as icon from "./mod.js";
const x = jsx(icon.default, {});
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import * as icon from"),
        "a lowercase namespace name would recover an intrinsic tag, got: {output}"
    );
}

#[test]
fn jsx_member_expr_decomposes() {
    let target_facts = facts_for(
        r#"
export function Switch() {}
export function Route() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-24.js", target_facts);

    let input = r#"
import o from "./module-24.js";
const a = <o.Switch><o.Route exact path="/" /></o.Switch>;
"#;
    let expected = r#"
import { Route, Switch } from "./module-24.js";
const a = <Switch><Route exact path="/" /></Switch>;
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn jsx_member_expr_bare_usage_prevents_decomposition() {
    let target_facts = facts_for(r#"export function Switch() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import o from "./mod.js";
const a = <o.Switch />;
doSomething(o);
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import o from"),
        "bare usage should prevent decomposition, got: {output}"
    );
}

#[test]
fn jsx_member_expr_with_expression_member_access() {
    let target_facts = facts_for(
        r#"
export function Switch() {}
export function createStore() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import o from "./mod.js";
const a = <o.Switch />;
const b = o.createStore();
"#;
    let expected = r#"
import { Switch, createStore } from "./mod.js";
const a = <Switch />;
const b = createStore();
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

// ── Computed property keys ─────────────────────────────────────────

#[test]
fn decomposes_a_member_access_in_a_computed_property_key() {
    // `UnComputedProperties` folds Babel's loose lowering into an object
    // literal, so an imported member access can end up in a computed key.
    let target_facts = facts_for(r#"export const observable = Symbol.observable;"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import * as r from "./mod.js";
export const store = {
    dispatch: d,
    [r.observable]: function() {
        return this;
    }
};
"#;
    let expected = r#"
import { observable } from "./mod.js";
export const store = {
    dispatch: d,
    [observable]: function() {
        return this;
    }
};
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn bare_namespace_in_a_computed_property_key_prevents_decomposition() {
    // A bare `r` in a computed key is a whole-object use. Missing it would
    // decompose the import away and leave `[r]` dangling.
    let target_facts = facts_for(r#"export function foo() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import * as r from "./mod.js";
r.foo();
export const table = {
    [r]: 1
};
"#;
    let output = run_decomp(input, &facts);
    assert!(
        normalize(&output).contains("import * as r from"),
        "should keep namespace import when a computed key uses it bare, got: {output}"
    );
}

#[test]
fn static_property_keys_are_not_namespace_uses() {
    // A plain `{ r: 1 }` key is not a reference to the binding.
    let target_facts = facts_for(r#"export function foo() {}"#);
    let mut facts = ModuleFactsMap::new();
    facts.insert("./mod.js", target_facts);

    let input = r#"
import * as r from "./mod.js";
r.foo();
export const table = {
    r: 1,
    "r": 2
};
"#;
    let expected = r#"
import { foo } from "./mod.js";
foo();
export const table = {
    r: 1,
    "r": 2
};
"#;
    assert_eq_normalized(&run_decomp(input, &facts), expected.trim());
}

#[test]
fn rewritten_usages_keep_the_spans_of_their_property_names() {
    // A wrapping `(0, r.x)` starts the member's span at `(`; the rewritten
    // identifier takes the property's span so the output map stays on `x`.
    struct Decompose<'a>(&'a ModuleFactsMap, Mark);
    impl VisitMut for Decompose<'_> {
        fn visit_mut_module(&mut self, module: &mut Module) {
            run_namespace_decomposition(module, self.0, None, self.1);
        }
    }
    struct Named(Vec<Ident>);
    impl Visit for Named {
        fn visit_expr(&mut self, expr: &Expr) {
            if let Expr::Ident(ident) = expr {
                self.0.push(ident.clone());
            }
            expr.visit_children_with(self);
        }
        fn visit_jsx_element_name(&mut self, name: &JSXElementName) {
            if let JSXElementName::Ident(ident) = name {
                self.0.push(ident.clone());
            }
        }
    }

    let target_facts = facts_for(
        r#"
export function createStore() {}
export function Box() {}
"#,
    );
    let mut facts = ModuleFactsMap::new();
    facts.insert("./module-11.js", target_facts);

    let input = r#"
import * as r from "./module-11.js";
const p = (0, r.createStore)(u);
const x = <r.Box />;
"#;
    let spans: Vec<(String, Option<String>)> = inspect_rule_output(
        input,
        |unresolved_mark| Decompose(&facts, unresolved_mark),
        |module, text| {
            let mut named = Named(Vec::new());
            module.visit_with(&mut named);
            named
                .0
                .into_iter()
                .filter(|ident| matches!(&*ident.sym, "createStore" | "Box"))
                .map(|ident| {
                    let start = text
                        .starting_at(ident.span)
                        .map(|rest| rest.chars().take(ident.sym.len()).collect());
                    (ident.sym.to_string(), start)
                })
                .collect()
        },
    );
    assert_eq!(
        spans,
        vec![
            ("createStore".to_string(), Some("createStore".to_string())),
            ("Box".to_string(), Some("Box".to_string())),
        ]
    );
}
