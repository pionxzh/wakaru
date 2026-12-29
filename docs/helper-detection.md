# Helper Detection Design

> **Before proposing a generic matcher to "reduce the LOC" here, read
> [learnings/helper-detection-pattern-engine.md](learnings/helper-detection-pattern-engine.md).**
> Replacing bespoke detection with a corpus matcher / ast-grep-style DSL /
> skeleton-pattern engine was built, measured against real bundles, and
> reverted: ~93% of detection is marker-based or stateful and can't be
> expressed as a fixed pattern, and the migratable remainder is too small for a
> shared engine to pay off. The size is the cost of the problem, not a missing
> abstraction. Keep matchers bespoke.

Design notes for detecting and restoring transpiler runtime helpers in wakaru.
See [architecture.md](architecture.md) for overall pipeline structure and
[rule-dependency-inventory.md](rule-dependency-inventory.md) for where helper
rules sit in the pipeline ordering.

## Problem

Transpilers (Babel, TypeScript/tslib, SWC) inject runtime helper functions to polyfill modern syntax for older targets. In bundled output, these helpers appear in several forms:

1. **Imported** from a runtime package — `require("@babel/runtime/helpers/interopRequireDefault")` or `import _extends from "@babel/runtime/helpers/extends"`
2. **Inlined** at the top of each module — the function body is copied directly, no import
3. **Hoisted** into a shared webpack module — accessed via numeric `require(42)`, name lost entirely
4. **Minified** — parameter and function names are mangled, but the body structure is preserved

The TS wakaru handles case 1 (match by import path) and case 3 (top level declaration, matching with regex). Rust wakaru should handle all four.

## Approach: match by function body shape

Instead of matching import paths or function names, detect helpers by their **AST structure** (ignoring variable names). This naturally handles all four cases above.

Example — `interopRequireDefault` across transpilers and minifiers:

```js
// Babel 7
function _interopRequireDefault(obj) { return obj && obj.__esModule ? obj : { default: obj }; }
// SWC
function _interopRequireDefault(obj) { return obj && obj.__esModule ? obj : { "default": obj }; }
// Minified
function(e) { return e && e.__esModule ? e : { default: e }; }
```

The essential shape is always: single param, conditional on `__esModule`, returns `{default: param}`. A matcher checks these structural properties and ignores names.

## What we decided NOT to do

These ideas were explored and rejected:

- **Custom IR layer** — SWC's AST is already high-level (has CallExpr, AwaitExpr, YieldExpr, etc.). A second IR would duplicate representation and debugging cost without solving the actual problems. We already do generator-to-async restoration directly on SWC AST in `un_async_await.rs`.

- **CFG hashing / structural fingerprints** — Sounds appealing but fragile in practice. Small codegen/minifier changes scramble naive hashes, and stable canonicalization is the hard part (not storing the graph). Overkill for functions that are typically 1-5 lines.

- **Version auto-detect via runtime strings** — Bundled code often strips version markers, and inlined helpers erase them entirely. Designing around version gating would fail on real-world bundles.

- **Configurable pass graphs / incremental re-analysis** — Premature optimization. The current linear pipeline in `crates/core/src/rules/pipeline.rs` is descriptor-based but still intentionally fixed-order.

## Architecture

Helper recovery is intentionally split into three layers. This gives us more
structure than scattered hand-written tuple checks, without committing to a
general AST pattern DSL.

### Binding-aware matching (`match_context.rs`)

`MatchContext` is used inside helper body-shape matchers when several
identifiers must refer to the same binding. It extracts named slots from
function params or discovered locals, then exposes checks like
`ctx.is_binding(expr, "source")` and `ctx.is_member_of(expr, "source", "default")`.

Use it when matching a helper implementation where shadowing or swapped
operands would produce a false positive. Examples include Babel helpers such as
`_classCallCheck`, `_inherits`, `_possibleConstructorReturn`, and
`_objectWithoutProperties`.

Do not use `MatchContext` as a full AST pattern engine. The surrounding matcher
should still be ordinary Rust over SWC nodes; `MatchContext` exists to make
binding identity explicit and hard to forget.

### Helper lifecycle utilities (`helper_matcher.rs`)

`helper_matcher.rs` contains the low-level binding primitives shared by helper
rules across Babel, TypeScript, webpack, and template helper recovery:

- `BindingKey` and extraction helpers such as `binding_key()`,
  `expr_binding_key()`, and `var_declarator_binding_key()`
- binding-safe predicates such as `ident_matches_binding()`,
  `expr_matches_binding()`, and `member_of_binding()`
- declaration cleanup helpers such as `removable_without_remaining_refs()`,
  `remaining_refs_outside_*()`, `remove_fn_decls_by_binding()`, and
  `remove_var_declarators_by_binding()`

Use these when a rule has already identified helper bindings and needs to track
uses, rewrite call sites, or remove consumed declarations. This keeps the common
scope-sensitive lifecycle code in one place while leaving each rule's semantic
matching local to that rule.

`remove_unused_helper_declarations()` is the shared cleanup entry point for
caller-proven function/variable declarations. It scans references across the
supplied module, computes a stable removable set, then removes declarations in
both module items and nested statement lists (including function bodies).
Mixed variable declarations retain unrelated declarators. Direct exports and
references from sibling scopes keep a helper alive. It returns the removable
set so a caller can apply its import policy separately; it does not remove
imports or prove that arbitrary initializers are safe to discard.

Destructuring, ES6 class, private-field helper, and regenerator cleanup use this
entry point, as does the shared transpiler-helper lifecycle. Rules still own
candidate selection: ES6 class retains its declaration-shape checks and defers
cleanup until all lists are rewritten; destructuring accepts only function
declarations or direct function/arrow initializers for its name-based consumed
helpers. Its sliced-to-array helpers still go through dependency cleanup.
Interop module evaluation, private backing-map initialization, and regenerator
mark bookkeeping remain rule-specific.

Two removal rules hold for every caller. Removal iterates until the removable
set is stable: a helper the module still references stays, and so does every
helper it references, because references inside a kept declaration count.
`remove_helpers_without_remaining_refs` and `removable_without_remaining_refs()`
implement this; a rule-local sweep must not call `remaining_refs_outside_*()`
once and remove the difference, because that skips every candidate declaration
and deletes a dependency of a kept candidate (an esbuild `__defProp` alias under
a kept `__defNormalProp`, a `__values` helper called from a kept `__generator`).
Import cleanup drops only an import that lost its last specifier; a bare
`import "./side.js"` is a side effect the module depends on and is never
removed by helper cleanup.

### Rule-local matching

Rules still own domain-specific shape recognition. For example:

- `transpiler_helper_utils.rs` classifies known Babel/TypeScript helper bodies
  and runtime imports.
- `un_typeof_polyfill.rs` recognizes Babel/SWC `typeof Symbol.iterator`
  polyfills, including the self-redefining cached function form. That form is
  matched against the declaration's `BindingKey`: both the cache assignment
  and recursive call must target the same function binding and the recursive
  argument must be the helper parameter.
- `un_to_consumable_array.rs` recognizes TypeScript `__spreadArray`. A
  bundler that inlines tslib's three-parameter `__spreadArray` drops its
  `this && this.__spreadArray` guard and its name, so the central TS
  collector also matches that helper by its whole body
  (`transpiler_helper_utils/ts_spread_array.rs`): the `pack ||
  arguments.length === 2` guard, the hole-filling copy loop as written or as
  Terser and esbuild compress it, and `to.concat(ar ||
  Array.prototype.slice.call(from))`, every name by binding and `Array` as
  the global. The binding must be declared once and never written. Calls
  then convert exactly as the named helper's do, at the same levels. tslib
  2.1 and 2.2 shipped a two-parameter `__spreadArray(to, from)` whose call
  sites the conversion does not accept, named or not, so its body is not
  matched.
- `construct_helper.rs` recognizes Babel 7's and swc's `_construct` for
  `UnArgumentSpread`, which turns its two-argument calls into
  `new C(...list)`. Both bodies are accepted: Babel 7.21+'s
  `if (check()) return Reflect.construct.apply(null, arguments)` plus the
  bound-function fallback, and swc's (and older Babel's) self-redefinition
  to `Reflect.construct` or that fallback, followed by
  `_construct.apply(null, arguments)`. The redefinition may be an
  `if`/`else` or, as Terser folds it, one conditional assignment
  `_construct = check() ? Reflect.construct : function (…) {…}`
  (SimplifySequence has split Terser's `return _construct = …,
  _construct.apply(null, arguments)` by then). The native check must call a
  module-level function that probes `Reflect.construct`; the only writes to
  the helper binding allowed are inside its own body. The helper, its native
  check and its prototype setter go through `remove_unused_helper_declarations`
  once no call remains.
- `un_template_literal.rs` recognizes Babel/SWC/TypeScript tagged-template
  helper calls and cache factories. Detection uses body-shape signals —
  see "Tagged template body shapes" below.
- `un_webpack_interop.rs` recognizes webpack `require.n`, `require.t`, and
  `require.o` helper forms.
- `un_object_spread.rs` recognizes esbuild's mangled `__spreadValues` /
  `__spreadProps` helpers. This detection is **stateful** and stays rule-local
  on purpose: esbuild aliases `Object.defineProperty`,
  `Object.prototype.hasOwnProperty`, etc. into local variables, and the spread
  helpers are matched relative to those module-wide aliases rather than by a
  self-contained body shape. The central scanner's matchers are
  `fn(&Function) -> bool` and must not depend on bundler-specific module state,
  so moving this in would couple the scanner to esbuild internals. This is the
  documented "deliberate exception" the unification proposal anticipated; see
  [learnings/helper-detection-pattern-engine.md](learnings/helper-detection-pattern-engine.md).
  `un_object_rest.rs` matches `__objRest` the same way, and `un_regenerator.rs`
  matches `__async` by body. All three read declarations in any statement list
  (`helper_matcher::for_each_initialized_declarator`), because esbuild's IIFE
  format keeps the helpers in the IIFE's function body; a call is rewritten
  only when its callee resolves to the helper binding, and an alias or helper
  binding that is written anywhere is not one. Outside the module's own scope,
  `__async` must also apply its third parameter to the first two, since its
  top-level shape check (`new Promise` plus any `.apply`) is loose.
- `un_esbuild_keep_names.rs` recognizes esbuild's `keepNames` helper
  (`__name`) by body, the same way and in any statement list, through an
  `Object.defineProperty` alias or the global itself. It drops a wrapper only
  where the language gives the value the same `name` without it, and runs
  after every rename, so the string is compared with the final binding name.
  The unpacker's surrounding-code split reuses its descriptor check for the
  getters esbuild wraps in webpack's `require.d`. A helper imported from
  another module is not followed.
- `un_for_of.rs` recognizes Closure Compiler's `$jscomp.makeIterator` call
  locally. It does not freeze the helper function body, which is versioned
  runtime code outside the loop being recovered. Instead it requires the exact
  member name on either an unresolved `$jscomp` runtime or the canonical
  `var $jscomp = $jscomp || {}` namespace bootstrap, then verifies the complete
  adjacent `.next()` loop and whole-module binding non-escape conditions. This remains
  rule-local because the proof is the namespace-plus-consumer shape and no
  helper declaration is removed.
- `un_array_concat_spread.rs` recognizes `$jscomp.arrayFromIterable(xs)` the
  same way, by member name on the same namespace, as a concat argument or a
  spread element. The helper returns `xs` when it is an Array and otherwise
  an Array built by iterating it, so the call is replaced by a spread of `xs`.
  ADVANCED output renames the helper, so there the body is the proof:
  `a instanceof Array ? a : F(...)` with `F` returning a local array (also
  in the `if (a instanceof Array) return a; return F(...)` form that
  `UnConditionals` turns it into before the proof runs), or the inlined
  `if (!(a instanceof Array)) { ...; a = h } return a`. That proves
  only that the call returns an Array, so the concat becomes `...helper(xs)`
  and the call stays: a castArray-like body has the same outline.
- `arg_rest/closure.rs` recognizes `$jscomp.getRestArguments.apply(K,
  arguments)` the same way, by member name on the same namespace, and turns
  it into a rest parameter when `K` is the fixed-parameter count. Its
  ADVANCED rename is matched by the complete body (`Number(this)` start,
  copy `arguments[c]` to `b[c - a]`, return `b`), as emitted or with the
  loop head split into declarations. That body returns a fresh Array of the
  remaining arguments, which is exactly what a rest parameter holds, so the
  call is removed. When the rest binding is never written, an
  `arrayFromIterable` call around it (named or renamed) is dropped too:
  every accepted helper shape returns an Array argument unchanged. The
  helper declarations are left in place; the renamed ADVANCED helper goes
  through the normal transform-induced dead-code removal once unused.

This is deliberate. A helper matcher should encode the smallest semantic shape
that proves the transform is safe, while shared utilities handle binding
identity and declaration lifecycle mechanics.

### Detection (`transpiler_helper_utils.rs`)

The `collect_transpiler_helpers()` function scans module-level declarations (function declarations, function-assigned variables, TypeScript helper imports, and Babel runtime imports) and returns helper identities by running each candidate through a set of shape matchers or matching known runtime package paths.

Pipeline consumers do not call `collect_transpiler_helpers()` directly. `apply_rules()` lazily builds a `LocalHelperContext` the first time a helper rule needs local helper bindings, after earlier syntax normalization rules have run. Later helper rules in the same pipeline range reuse that context instead of rescanning the module. Direct rule tests can still run individual `VisitMut` rules; those rules build a local context for themselves.

```
scan module-level declarations
  → for each function body, run shape matchers
  → for each Babel runtime import, map the import path to a helper kind
  → for each tslib import/require alias, map the raw TS helper kind
  → collect (binding_key, TranspilerHelperKind) pairs
```

Shape matchers are plain functions over SWC nodes. Most are
`fn(&Function) -> bool`; self-referential helpers additionally receive the
declaration's binding identity. They check essential structural elements and
ignore variable names. Writing a new matcher for a new helper is just writing
a new predicate.

`LocalHelperContext` also records TypeScript and `tslib` helper identities. Consumers use those binding identities directly; for example `UnAsyncAwait` matches detected `__awaiter` / `__generator` aliases instead of first renaming aliases to canonical global names. Shared call-site helpers such as `is_helper_callee()` cover local helper bindings, tslib namespace members, and direct `require("tslib").helper` calls.

`UnAsyncAwait` uses the raw TS call-site helpers for known tslib namespace
members and direct `require("tslib").__awaiter` / `.__generator` calls in both
single-file and unpack pipelines. The namespace must match a collected binding,
and `require` must be unresolved; a `with` statement prevents member recovery
because it can override those lookups. The same callee checks drive generator
decoding and rollback, so a mixed alias/member wrapper cannot lose its awaiter
while returning an undecoded generator iterator.

Generator delegation carries the same context into the `__values` decoder,
including cross-module namespace facts. It removes only a one-argument,
non-spread call to a proven helper (or an unresolved canonical name), and
preserves dynamic lookup and reassigned helper bindings.

`UnRegenerator` also consumes modern SWC async runtime namespace facts. A
`require("@swc/helpers/_/_async_to_generator")` binding is a module object;
its `_` member is the helper function. The shared context keeps those identities
separate and also recognizes explicit namespace imports. Recovery requires
one declaration for the namespace binding and only static `_` reads: a second
`var helper = custom` is a replacement even without an assignment expression.
The shared binding-use index exposes this declaration proof separately from
use classification. Replacement, property mutation/deletion, namespace escape,
`with`, or direct `eval` retain the calls. Cleanup removes a helper only after
all references have disappeared, including unsupported calls left behind.

At `standard` and above, `UnEsm` preserves a proven read-only SWC async runtime
require as a namespace import. This keeps its identity through later helper-context
rebuilds and preserves the runtime's named-only export when a call cannot be
recovered. Unsafe namespace uses keep the CommonJS module boundary instead of
inventing an ESM default export or turning a mutable object into an immutable
namespace. This preparation runs after the existing self-require guard and
before ordinary require conversion; it does not broaden helper-package matching.

Helper utilities include `LocalHelperContext::helpers_of_kind()` (filter by kind), `remove_helper_declarations()` (delete the helper function), `helpers_with_remaining_refs()` (check if a helper binding is still referenced elsewhere), and TS cleanup helpers such as `remove_unused_inline_ts_helpers()` / `remove_unused_ts_helper_bindings()`.

`collect_module_facts()` records two helper export channels:

- `helper_exports` for semantic transpiler helpers represented by `TranspilerHelperKind` / public `HelperKind`.
  An anonymous default export (`module.exports = function (e) {…}` after a
  minifier drops the helper's name) is matched by the same body shapes.
- `ts_helper_exports` for raw TypeScript/tslib helpers such as `__awaiter`, `__generator`, and `__spreadArray`.
  A body-matched `__spreadArray` is a fact under whatever name the module
  exports it; unpack's late pass `run_cross_module_ts_spread_helpers`
  converts its consumers' calls ([fact-system.md](fact-system.md)).
  tslib's ES module build exports `__importStar` as a function declaration;
  that export is a fact only under its public name and with the helper's body
  shape (`ts_import_star_function_matches`).
- `ts_helper_namespace_factory_exports` for exported zero-argument CommonJS
  wrapper functions whose bodies both register raw tslib helpers and return the
  corresponding namespace object.

Cross-module consumers use both channels. `UnAsyncAwait`, for example, accepts
named helper imports, namespace members, and proven namespace-factory results;
it does not infer helper identity from a `.__awaiter` or `.__generator` property
name alone.

### Restoration

Each helper kind has its own dedicated rule struct (e.g., `UnInteropRequireDefault`, `UnInteropRequireWildcard`, `UnClassCallCheck`). Each rule implements `VisitMut` for focused rule execution and also exposes a cached pipeline entry point that receives `LocalHelperContext`, then rewrites call sites.

For example, `UnInteropRequireDefault`:
- `var _a = _interopRequireDefault(require("a"))` becomes `var _a = require("a")`
- `_a.default` becomes `_a` (at all reference sites), removing exactly one
  interop layer; deeper authored layers are retained
- The helper declaration is removed only when no reference to it survives
  outside the declaration itself. A helper that is the module's own export
  (Babel's runtime `interopRequireDefault` module), re-exported, or aliased
  keeps its declaration
- The registered rule unwraps only calls around a helper runtime `require`
  (`@babel/runtime/...`, `@swc/helpers/...`), so the helper rules after it
  see `_extends(...)`. Every other call is the default import's semantics,
  which is wrong while the module is CommonJS (`require("a")` is the whole
  module there), so `UnEsm` unwraps those only once it commits to
  converting the module. A module it keeps CommonJS keeps the calls, and
  so does a `require` inside a function or class body, which stays a
  `require` in a converted module.
  `UnInteropRequireWildcard` works the same way: its `import * as` output
  is produced inside `UnEsm` at the same point, right after the default
  unwrap
- In that pass, a wildcard interop of a `require` returned from a promise
  callback, `Promise.resolve().then(() => _interopRequireWildcard(require("./a")))`,
  is a lowered `import("./a")` and becomes that call. The forms that pass a
  non-literal specifier through the promise or a wrapper function are read
  the same way (`lowered_dynamic_import_source_semantics` in
  [rewrite-assumptions.md](rewrite-assumptions.md))
- In unpack mode, a default or wildcard interop helper bundled as its own
  module (tslib under TypeScript's `importHelpers`, `@babel/runtime` under
  plugin-transform-runtime, `@swc/helpers` under `externalHelpers`) is
  proven before `UnEsm`, at barrier 0: the provider's export storage maps
  the export to a function with the helper's body
  (`crates/core/src/provider_helpers.rs`), and `UnEsm` adds the export to
  its `LocalHelperContext` for each consumer that requires that provider
  (`with_bundled_helpers`). The consumer's calls then unwrap as a local or
  `tslib` helper's do, per proven export, never by the provider's name
  (see [fact-system.md](fact-system.md#shape)). `@babel/runtime`'s versioned
  `interopRequireWildcard`, which replaces `module.exports` and its own
  binding on its first call, is proven by that exact replacement (the copy
  it installs must have the helper's body), not by a looser reading of
  written bindings. A helper barrier 0 cannot
  map, but the facts after the provider's own `UnEsm` prove (a helper module
  the input wrote as ESM, a helper export only the late ESM recovery
  exposes), is still handled in Phase 2: `run_cross_module_interop_imports` turns
  `x = helper(require("./p"))` into an import, and
  `run_cross_module_lowered_dynamic_imports` restores the lowered
  `import()`

SWC AMD's assignment form `_a = _interopRequireDefault(_a)` — and the modern
external-helper spelling `_a = helper._(_a)`, proven against the exact
`@swc/helpers` import path — is recovered under a fail-closed proof: the
assignment must be the binding's unconditional top-level first use, with no
other writes and no earlier module evaluation able to observe the binding.
Rejected recoveries keep the wrapper call and helper in place. The full gate
inventory lives in `crates/core/src/rules/un_interop_require_default.rs` and
its tests.

`UnEsm` also handles Babel's equivalent helper body when it is inlined directly
at a `require()` site:

```js
var wrapped = (temp = require("a")) && temp.__esModule
  ? temp
  : { default: temp };
use(wrapped.default);
```

It recovers a default import only when every use of `wrapped` is a read through
`.default` and the assigned `temp` is a hoisted `var` or an earlier
uninitialized `let` used exclusively by that exact helper expression. A later
lexical declaration bails out so removing the assignment cannot erase a TDZ
failure. Bare, computed, written, or otherwise escaping wrapper uses also bail
out. This matcher stays rule-local because the proof combines
the producer shape with module-wide binding-use facts; helper names alone carry
no provenance. Calling a recovered `.default` binding also relies on the
`call_receiver_independence` assumption documented in
[rewrite-assumptions.md](rewrite-assumptions.md).

### Compressed TypeScript import-star factories

TypeScript 5.9's inline `__importStar` uses an `ownKeys` factory. Terser can
lift its local variable and turn the factory IIFE into a sequence expression.
Detection accepts that form only when its prefix assigns a function to a
single uninitialized `var` used exclusively by the helper declaration. An
external read/write, lexical declaration, extra prefix effect, `eval`, or
`with` prevents recognition, so helper cleanup cannot erase observable
initialization. This module-wide proof belongs in the helper collector; the
per-expression body matcher cannot establish that the lifted variable is private.

### Where it runs in the pipeline

Helper detection and restoration runs within **Stage 2** of the `apply_rules()` pipeline, after Stage 1 syntax normalization. Stage 1 rules like `UnIndirectCall` and `UnBracketNotation` must run first to normalize patterns like `(0, x.default)()` and `["default"]` before helper detection can match reliably.

## Transpiler helper coverage

Priority targets, roughly ordered by real-world frequency:

| Helper | Babel | tslib | SWC | Semantics |
|---|---|---|---|---|
| `interopRequireDefault` | `_interopRequireDefault` | — | `_interop_require_default` | Unwrap default import |
| `interopRequireWildcard` | `_interopRequireWildcard` | — | `_interop_require_wildcard` | Unwrap namespace import |
| `extends` | `_extends` | `__assign` | `_extends` | Object.assign polyfill |
| `classCallCheck` | `_classCallCheck` | — | `_class_call_check` | `if (!(this instanceof X)) throw` guard |
| `createClass` | `_createClass` | — | `_create_class` | defineProperties for class methods |
| `slicedToArray` | `_slicedToArray` | `__read` | `_sliced_to_array` | Destructuring arrays from iterables |
| `toConsumableArray` | `_toConsumableArray` | `__spreadArray` | `_to_consumable_array` | `[...arr]` polyfill |
| `arrayLikeToArray` | `_arrayLikeToArray` | — | `_array_like_to_array` | Array-rest copy sub-helper, including mangled declarations |
| `objectWithoutProperties` | `_objectWithoutProperties` | `__rest` | `_object_without_properties` | `const {a, ...rest} = obj` |
| `typeof` | `_typeof` | — | `_type_of` | Native `typeof`, including self-caching declarations |
| `asyncToGenerator` | `_asyncToGenerator` | `__awaiter` + `__generator` | `_async_to_generator` | async/await (already handled in `un_async_await.rs`) |
| `asyncIterator` | `_asyncIterator` (+ `AsyncFromSyncIterator` dependency) | `__asyncValues` | `_async_iterator` | `for await` adapter; the loop protocol is recovered by `un_for_await.rs`. esbuild's `__forAwait` (+ `__knownSymbol`) is matched by shape inside that rule |
| `exportStar` | inline `Object.keys(source).forEach` copy loop | `__exportStar` | `_export_star` | `export * from` in CommonJS output; recovered by `UnEsm` (`rules/un_esm/export_star.rs`), which proves inline loop and helper bodies by shape and trusts tslib / `@swc/helpers` by module path. Also sucrase's `_createStarExport(source)` and esbuild's `__reExport`, both proven by shape |

`exportStar` recovery stays within one module. A tslib copy bundled as its
own module and called through that module's namespace is not recognized:
neither the barrier-0 plan, which carries interop helpers only, nor the
module facts carry an `__exportStar` export. A Babel loop whose
`require()` binding is also used elsewhere (for example by an
`export { default } from` getter on the same source) keeps the loop.

A loop whose only module-key skip is `__esModule` overwrites any export the
module wrote before it, so it is recovered only when every other local
export is a top-level write after the loop; inline helpers must skip the
target's own keys. `_exportNames` must have no use outside its loop. Two
differences are accepted, because the result matches the ESM source the
compiler started from: an assignment loop copies once while `export *` is
live, and a name exported by two star sources is ambiguous in ESM where
CommonJS lets the later copy win.

Export getter helpers define every CommonJS export getter in one call: swc's
inline `_export(exports, { get x() { ... } })` (or, before swc 1.16, function
values), esbuild's `__export(ns, { x: () => x })` followed by
`module.exports = __toCommonJS(ns)`, and sucrase's
`_createNamedExportFrom(dep, "x", "y")`. Parcel's library build, the form some
npm packages publish, calls `$parcel$export(module.exports, "x", () => x)` once
per name, with `$parcel$defineInteropFlag(module.exports)` for a module that has
a default export; the same calls on a local namespace object stay. Minifiers
inline a Parcel helper with one call as a function called in place, as
assignments to temporaries, or as the bare `Object.defineProperty`. Its
`$parcel$exportWildcard(module.exports, source)` is not lowered. A minifier inlines swc's helper
into a loop over a getter object declared right before it, or into a call of
the helper's function in place (`!function (t, all) { ... }(exports, {...})`);
both take the same lowering when the loop body matches the helper's and the
object is read nowhere else. `UnEsm` first lowers each call to
one `Object.defineProperty(exports, "x", { enumerable: true, get })` per name
(`rules/un_esm/export_getters.rs`), then recovers those as live exports or
re-exports like any other getter definition. Helper bodies are proven by
shape. A map entry that does not match the helper's getter read, a repeated
or `__proto__` key, and an esbuild namespace when the module also refers to
`module` or `exports` keep the call unchanged. Webpack's runtime `require.d`
(object, single-name, array, and rspack value forms) goes through the same
lowering, by its runtime semantics rather than a proven body; a module that
stays CommonJS keeps those calls as written.

In single-file output, esbuild's `__reExport(ns, require("x"), module.exports)`
becomes `__reExport(exports, require("x"))` in the same lowering, which the
export-star recovery turns into `export * from "x"`, and
`var x = __toESM(require("x"))` becomes `import * as x from "x"`, like
Babel's wildcard interop. The `isNodeMode` form `__toESM(require("x"), 1)`
stays: it sets `default` to the whole module even when the module is marked
`__esModule`. The `__toESM` and `__copyProps` proofs accept the bundle's own
aliases of `Object.defineProperty`, `Object.getOwnPropertyNames`, and
`Object.getOwnPropertyDescriptor` (`var __defProp = Object.defineProperty`,
one declaration, no write) and a minified `!0`, so the proof does not depend
on alias inlining having run. `__commonJS` and `__esm` are bundler-level and
handled in the unpacker, not here.

`export * as ns from "x"` reaches `UnEsm` in three shapes. TypeScript
writes `exports.ns = __importStar(require("x"))`, which
`UnInteropRequireWildcard` gives its own `import * as ns from "x"` instead of
unwrapping it to the raw `require`. SWC nests its star helper in the
wildcard call when both re-exports share a source:
`var _x = WILDCARD(_export_star(require("x"), exports))`, which becomes
`export * from "x"` plus `import * as _x from "x"` only when the star helper
is proven to return its source (tslib's `__exportStar` returns nothing).
sucrase wraps a separate `var _x = require("x")`, which becomes a namespace
import when `_x` is declared once and never written. rollup does the same with
`_interopNamespaceDefault(_x)` and copies the star exports in a loop over the
same `_x`. That helper sets `default` to the whole module even for one marked
`__esModule`, but it is read as a wildcard interop anyway, so the output
matches the ESM source (`namespace_interop_source_semantics` in
[rewrite-assumptions.md](rewrite-assumptions.md)). The `interop: "compat"`
helper, which first returns a provider with a `default` key unchanged, is
read the same way. Once the namespace import
no longer reads `_x`, the loop is `_x`'s only use and becomes
`export * from "x"`.

`UnDestructuring` accepts a mangled `arrayLikeToArray` declaration only when
its body proves the complete helper contract: the canonical null/length guard,
an unresolved `Array(length)` allocation, a bounded element-for-element copy
loop, and return of that exact allocation. Near-matches with a different guard,
source index, output binding, or shadowed `Array` remain untouched.

`UnSlicedToArray` removes iterator materialization only together with a
proven destructuring group. Babel's, SWC's (called, or inlined as their `||`
chain), and TypeScript's `__read` helpers take any iterable, and native
destructuring of one is `standard` recovery under
[`iterator_materialization_independence`](rewrite-assumptions.md#iterator_materialization_independence);
at `minimal` their groups recover only from an array literal source, and keep
the helper otherwise. At `standard` and above, an adjacent return made
of ordered `temp[0]` through `temp[N - 1]` reads and eager binary operators
can recover a complete pattern with fresh, collision-free element bindings.
After all `N` reads, the expression may also contain literal or identifier
leaves, such as `temp[0] + temp[1] + other`. Leading and interleaved leaves
remain outside the current shared grammar; this does not mean every such
expression is unsafe. TypeScript's ordinary iterable `__read` path materializes
a fresh array, but Babel/SWC sliced helpers can return the input array itself.
For those fast paths, moving element reads into an earlier pattern can matter:
with `items = [1, 2]`, if reading the global `other` sets `items[0] = 10` and
returns `0`, `other + temp[0] + temp[1]` returns `12` when `temp` aliases
`items`. Reading `[a, b] = items` before that return instead produces `3`.
The position of `other` within the return did not change; the element reads
moved ahead of it. Widening the shared grammar therefore needs to account for
helper fast paths, rather than infer equivalence from `__read` alone.
This path accepts direct two-argument helper calls, not `_maybeArrayLike`
wrappers that pass a helper as an argument. The return must account for every
use of the temporary. Consumed bindings must each have one declaration; the
helper must remain stable, and namespace helpers must have only static member reads.
Only hoisted `var` declarations without initializers may intervene. Calls,
short-circuit expressions, escaped arrays, dynamic scope, and incomplete or
reordered reads retain their helper call; `minimal` retains this compressed
form too. A later rule is not assumed to reconstruct a pattern. Zero-length
calls also retain their binding if their result is still used. Groups with default elements are the one hand-off:
`UnSlicedToArray` skips them, and `UnDestructuring` drops the proven helper
call when the rebuilt top-level pattern covers exactly the `N` elements the
call materializes and has no rest element. `UnParameters2` then folds that
pattern into the parameter as before. Equal `N` establishes the group shape,
not default/iterator evaluation order. This recovery uses the
[`iterator_materialization_independence`](rewrite-assumptions.md#iterator_materialization_independence)
assumption at `standard` and above; `minimal` retains materialization for these
default groups.

Helper origin/binding identity alone is not enough to remove the call:
`UnDestructuring` filters these candidates with
`BindingUseIndex::collect_direct_write_bindings`, including writes in nested
functions. A write to a different, shadowed binding does not disqualify the
helper. This is a consumer requirement; other recognized helpers may legitimately
redefine themselves, so the shared origin map is not globally filtered.

`UnSlicedToArray` also restores callback-local destructuring when a proven
helper is applied directly to one callback parameter. It accepts either an
unconditional leading declaration such as
`const value = sliced(entry, 2)[1]` or a direct equality comparison of that
indexed result. The parameter must have no other uses, the limit and index must
be bounded literals, and the recovered array pattern retains trailing elisions
so it consumes exactly the helper's requested number of iterator values.
Conditional/deferred access, `arguments`, direct `eval`, `with`, and minimal
rewrite mode all preserve the lowered form.

### TypeScript default inheritance

`UnEs6Class` can consume the canonical `base !== null &&
base.apply(this, arguments) || this` default constructor at `standard` and
above, then recover `base.prototype.method.call(this, ...)` and static
`base.method.call(this, ...)` as native `super` calls. A wrapper with an
explicit constructor gets the same method-call recovery at `standard` once its
constructor has become `super(...)`. The source-recovery tradeoff is named
[`native_class_inheritance`](rewrite-assumptions.md#native_class_inheritance).

An explicit constructor's `var _this = base.call(this, ...) || this` becomes
`super(...)` at every level. `base.apply(this, args)` does too when `args` is
the canonical rest-argument copy (`var args = []; for (...) args[_i] =
arguments[_i];`) and the body reads it only once after the copy loop, so that
read is the `.apply` argument.

The anonymous, synchronous wrapper must have one ordinary superclass argument.
The extends call must use the exact resolved constructor and wrapper parameter,
with a proven TypeScript helper or a tslib namespace. In a Cocos Creator
project script, the free `__extends` counts as the helper
([`cocos_registration_frame`](rewrite-assumptions.md#cocos_registration_frame)). Helper aliases,
namespaces, the superclass parameter and the constructor require single,
stable declarations; namespaces must have only static member reads. Direct
`eval` or `with` disables this new path. The module's use index is shared with
nested visitors so writes outside the immediate wrapper still disqualify it.

Of the default frames, only the exact parameterless, single-return default
constructor is consumed, plus the frame TypeScript emits for a subclass with field initializers and no
constructor (without `downlevelIteration`): `var _this = <frame>;`, then
expression statements, then `return _this;`. That one becomes
`constructor(...args) { super(...args); ... }`, with the alias rewritten to
`this` as for explicit constructors. The alias needs a single declaration and
no writes, and an initializer that reads the function's own `this` keeps the
wrapper, because that `this` is the receiver, not the parent's result.
Superclass method calls require `this` as their first non-spread argument and
a static method name. Lexical arrows share the method's `super`; ordinary
nested functions and classes do not. Constructor bodies are not rewritten: a
superclass method call there could run before `super()`, where native `super`
cannot read `this`. Remaining superclass captures (including any left in an
explicit constructor), references to the removed inner constructor binding,
`.apply` method calls and dynamic method names retain the wrapper. The constructor
reference exception is a static, synchronous method with exactly one statement:
`return new C(...)`. Its sole reference to the original constructor is rebound
to the recovered class using resolver identity. A differently named outer
binding is supported only when the new name cannot collide with method
parameters; reads of the enclosing class variable also prevent recovery.
Deferred factories, constructor writes, and other inner-constructor uses remain
unsupported. This is not general
superclass recovery. Real TypeScript 5.9.3 and Terser 5.51.2 outputs are checked
in under `tests/fixtures/tslib-inheritance/`. The compressed variants use the
same module-mode Terser settings as the matrix; `fields/` holds the
field-initializer frame with its own runtime oracle. If compression lifts the
helper's `extendStatics` factory into a sequence, the TypeScript helper collector
checks both function bodies and the resolved factory call, then applies the
same module-wide private-local proof as the import-star factory. An external
reference, initialized/redeclared/lexical local, extra prefix effect, `eval`,
or `with` prevents recognition. Cleanup consumes the sequence only through
that proven helper identity.

After class recovery, a named tslib `__extends` import (including aliases) is
removed only if it was referenced before this pass and has no remaining uses.
Other specifiers, re-exports, and originally-unused imports are retained.
Dynamic lookup disables this cleanup. Removing the last specifier leaves
`import "tslib"` to preserve module evaluation; namespace imports are unchanged.
This is consumed-helper cleanup, not a general unused-import optimization.

A retained helper call must also survive the later `UnPrototypeClass` pass.
An unknown interleaved call receiving the constructor blocks prototype-method
folding for hoisted functions as well as variable-initialized functions. This
prevents a leftover `__extends(Child, Parent)` from trying to replace a native
class's non-writable `prototype`. Existing recovery across property-only calls
such as `Object.defineProperty(Child.prototype, ...)` remains unchanged.

### TypeScript decorated wrappers

TypeScript's legacy decorators lower to `__decorate` calls at the end of the
class wrapper, after the members:

```js
var C = function (_super) {
    ...
    __decorate([property], C.prototype, "label", void 0);
    C = __decorate([ccclass], C);  // minified: return __decorate([ccclass], C);
    return C;
}(cc.Component);
```

`UnEs6Class` peels that tail off, recovers the rest of the wrapper as usual,
and emits `var C = class extends ... {}` followed by the calls, retargeted to
the outer binding and with the class decorator's result assigned to it.
Decorators stay calls: `@` syntax in plain JavaScript means the standard
decorators proposal, whose semantics differ from TypeScript's legacy ones. The class stays anonymous because a class
decorator may return another constructor; a class name would give members an
immutable inner binding that still holds the undecorated class.

Only the Cocos Creator engine's global `__decorate` is recognized
([`cocos_registration_frame`](rewrite-assumptions.md#cocos_registration_frame));
an inline or tslib `__decorate` is not detected as a helper yet. The tail
must be member decorator calls (`__decorate([...], C.prototype | C, key,
desc)`) and an optional class decorator, either assigned to `C` before
`return C` or returned directly. It may name only the inner constructor and
globals: the wrapper's parameters, `this`, `arguments`, the outer binding,
or another binding spelled like it keep the wrapper. When the wrapper
returns the class decorator's result without assigning it, the inner
constructor stays undecorated, so a member that names it keeps the wrapper
too. The cross-module super-call prediction recognizes the same wrappers.

### Private-field backing-map lifetime

`UnClassFields` promotes a backing WeakMap only when one class owns it and
its initialization has a stable lifetime. It must have exactly one allocation,
as a statement of the module body or of a function body, the list the class is
in. It comes either before the class, or immediately after a class without
definition-time executable members. Owners include class declarations,
default-export classes, single-declarator class expressions, and class
assignments to resolved local bindings (the result of splitting tsc's
class-expression sequences). For class expressions, the owner binding is the
outer target, not an optional class self name. After the allocation, the
class may also sit inside a later statement's expression, as minified
factories return it (`return new class { … }`), but not inside a function, a
loop, or another class there. Local export lists, function declarations, empty
statements, other `local = new WeakMap()` or `new WeakSet()` allocations
(esbuild creates each of a class's maps in turn after it), and a default
export reading that exact owner binding may intervene; arbitrary identifiers,
calls, and other executable statements may not. A map allocated in a function
body must also be declared in that body: one declared outside would be reset
by a second call while the first call's instances still use it. Earlier
construction, later resets (including comma expressions), escaping maps
(including reads from a private method lowered outside the class), a second
initialization in the class, and unsupported map uses keep the lowered form.
These are proof requirements, not rewrite assumptions.

The initializers promoted are the constructor's leading ones. A derived class
defines its fields when `super(…)` returns, so there they must directly follow
the constructor's only super call, a top-level statement, and may not read a
binding the statements before it declare. In a base class, public field
initializers among them (Babel's `_defineProperty(this, "x", v)`, esbuild's
`__publicField(this, "x", v)`, a data-descriptor `Object.defineProperty`) are
promoted with them in order. A private field may also be promoted past
tsc's `this.x = v` field assignment, which stays in the constructor, when
neither can observe the other: both values are inert (below), the class
declares no `x` accessor, and `x` is not `__proto__` (the Execution
Environment Baseline rules out other inherited setters); a public field may
not, as that would reorder the own keys. A private-method brand add
(`__privateAdd(this, brand)`, Babel's `_classPrivateMethodInitSpec`,
`brand.add(this)`) may come first: when the method stays lowered, a promoted
field now runs before the brand exists, and a field promoted past one must
have a value that cannot observe it (a literal, a function, an empty literal
or builtin collection, or no value). A read whose rewrite would change its
meaning keeps the map: a callee or tag (`this.#x(…)` binds `this`) or a
`delete` operand.

Private methods are recovered first, because a lowered method reads the
class's maps outside the class. A method lowered to a WeakSet brand and a
function outside the class (esbuild's `__privateMethod(this, brand, fn)`,
tsc's `__classPrivateFieldGet(this, brand, "m", fn)`, Babel's
`_assertClassBrand(brand, this, fn)`, swc's and older Babel's
`_classPrivateMethodGet(this, brand, fn)`, each followed by
`.call(this, …)`) becomes `#fn(…) {…}` and `this.#fn(…)`. The constructor's
leading initializers must add the brand, once. The brand and the function
each have one definition, in the statement list that holds the class (a
`new WeakSet()` or `function` expression with the backing-map lifetime, or a
hoisted function declaration), and every other reference is that brand add
or such a call with `this` as the receiver in the class body or in a method
moving into it: never exported, written, read, or called otherwise, or the
class keeps every method lowered. The function must be a `function` that names neither itself
nor, by name, a class binding that is written or that the class body would
shadow. Private accessors, static private methods, and a class reached only
inside a later expression (`return new class {…}`) keep the lowered form.
esbuild's `__publicField(Ctor, "x", v)` after the class is not recovered as
a static field, as Babel's static `_defineProperty` is not.

tsc get/set calls accept resolver-proven tslib named aliases, namespaces,
direct `require("tslib")` members, and inline marker/body matches, and
require field mode `"f"` (method mode `"m"` for a private method). esbuild's
`__publicField` is matched by body over `__defNormalProp`, which must define
the exact data descriptor `{ enumerable, configurable, writable: true, value
}` through the global `Object.defineProperty` or a never-written alias of it
when the key is in the object, and assign it otherwise; `__publicField` must
pass its key through `typeof key !== "symbol" ? key + "" : key`. Babel 7.24+, swc (and older Babel releases with
the same descriptor helpers), and esbuild helpers are recognized by body in
`lowered_private_field_helpers.rs`, never by name, in any statement list (a
UMD wrapper or an unsplit module factory holds them in a function body). Each
helper's statements must do what the producer's does with its parameters,
following its brand, redeclaration, and descriptor sub-helpers through a
binding or an inline function (Terser's form for a single-use helper). Older
esbuild forms and the getter- and setter-free forms a minifier leaves in a
bundle without private accessors are accepted. The helpers pass the receiver
and map in different orders (Babel's get is `get(map, this)`), and swc stores
a `{ writable: true, value }` descriptor, which recovery unwraps and requires
exactly. An init helper with no read or write in the class cannot tell
Babel's value from swc's descriptor, so a descriptor-shaped value keeps the
lowered form. Every consumer requires `this` as the receiver, exact arity (an
esbuild getter or setter argument means an accessor), and no spread
arguments; a private name the class already uses keeps the map. Written helper
bindings or namespaces and dynamic `with` lookup prevent promotion. Helpers
reached through a bundled `@babel/runtime` or `@swc/helpers` module are not
recognized.

### Tagged template body shapes

`taggedTemplateLiteral` detection uses signal-based matching on a 2-param
function body. Three transpiler variants are recognized:

| Variant | Signals required | Body pattern |
|---|---|---|
| Babel spec | `slice_copy` + `freeze_define_raw` | `Object.freeze(Object.defineProperties(strings, {raw: {value: Object.freeze(raws)}}))` |
| Babel loose | `slice_copy` + `raw_assignment` | `strings.raw = raws` (simple property assignment) |
| TypeScript | `define_property_raw` | `Object.defineProperty(strings, "raw", {value: raws})` |

`slice_copy` matches `strings.slice(0)` (the fallback copy when `raws` is
absent). `raw_assignment` matches `strings.raw = raws` as an `AssignExpr`.
`define_property_raw` matches `Object.defineProperty(strings, "raw", ...)`.

The spec variant uses `Object.freeze` and `Object.defineProperties` as global
anchors, making it reliably detectable even when mangled. The loose variant
has no global anchors — it's detected only by the `slice(0)` + `.raw =`
combination on the two params. The esbuild variant aliases `Object.freeze` and
`Object.defineProperty` into local variables, which breaks global-anchored
matching in raw minified output. `UnBuiltinAliases` runs after early
declaration splitting and before helper-dependent structural recovery, so
module-scope builtin aliases are normalized back to global member reads before
the central body-shape scanner sees the helper.

## Handling version drift

Babel helpers do change across versions (bug fixes, spec compliance, browser capability changes). The solution is **relaxed matching** — check the essential semantic structure, not exact AST equality.

For `interopRequireDefault`, the essential structure has been stable for years because it's defined by the ES module spec: "if `__esModule`, return as-is; otherwise wrap in `{default: ...}`". If a future version fundamentally changes what a helper *does*, it's a new helper and gets a new matcher.

In practice, most variation across versions is:
- Different conditional forms (ternary vs if/else)
- Property access style (`.default` vs `["default"]`)
- Extra `Object.defineProperty` for non-configurable exports
- Added null checks

A good matcher checks for the presence of `__esModule` and `default` in the right structural positions, and tolerates everything else.
