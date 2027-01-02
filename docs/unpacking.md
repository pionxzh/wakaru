# Unpacking and Module Boundaries

Read this for detector changes, factory normalization, scope-hoisted
splitting, or raw/multi-input unpack behavior. Start with
[architecture.md](architecture.md) for the shared pipeline; use
[fact-system.md](fact-system.md) for the phase barrier and consumers of
detector-owned facts, and [cli.md](cli.md) for user-facing options.

The dispatch implementation in `crates/core/src/unpacker/mod.rs` defines
detection order. Bun executable container parsing is a separate intake layer;
see [bun-standalone.md](bun-standalone.md). Google Tag Manager containers are
another one — their parts are templates, not modules — and are described in
[gtm.md](gtm.md).

## Detection order and supported shapes

Each unpacker detects a specific bundle format and extracts individual modules.
The payload may include a prepared AST as described below. Detection is
attempted in order — first match wins:

1. **webpack5** — IIFE/arrow with module factory array or object, including
   runtime-only entry files, an IIFE bootstrap whose own table is empty
   because production builds concatenated the dependency-free app code into
   the runtime (accepted only with the proven require lifecycle and an
   extracted entry; the unwrapped `output.iife: false` form still needs a
   non-empty table), inline startup (both webpack's own
   `var __webpack_exports__ = {}` form and Vercel ncc's variant), and the
   unwrapped `output.iife: false` form. `experiments.outputModule` bundles that
   carry top-level ESM `export`/`import` declarations are left untouched — their
   public surface can't yet be recovered faithfully. A bootstrap whose
   concatenated root wraps modules in the `__webpack_require__.cw` runtime
   splits each wrapped module into its own file, without a module table (see
   [Webpack 5 concatenated CommonJS
   modules](#webpack-5-concatenated-commonjs-modules)) or as extra modules of
   one (see [Webpack 5 wrapped modules beside a module
   table](#webpack-5-wrapped-modules-beside-a-module-table))
2. **webpack4** — `(function(modules) { ... })([...])` with `__webpack_require__` runtime,
   webpack 1 to 4. The entry module is the one the startup records in
   `__webpack_require__.s` (or the computed `__webpack_require__['s']` an
   obfuscator writes); webpack 1 records none (see [Webpack 4 code
   around the bootstrap](#webpack-4-code-around-the-bootstrap))
3. **webpack5 chunk** — JSONP chunk push with a webpack module object
   (`(self.X = self.X || []).push(…)`; the logical-assignment form
   `(self.X ||= []).push(…)` that rspack writes when its target supports
   logical assignment; or `(Array.isArray(self.X) ? self.X : (self.X =
   [])).push(…)`, which newer webpack writes so that a page element whose `id`
   is the global's name is replaced instead of reused), or the ESM chunk form (`output.chunkFormat: "module"`)
   that exports the chunk ids and modules (`export const __webpack_esm_ids__ =
   [...]` and `export const __webpack_esm_modules__ = {...}`; older releases
   name them `ids`/`modules` or `__webpack_ids__`/`__webpack_modules__`, and
   Rspack exports `__rspack_esm_ids` beside `__webpack_modules__`).
   An ESM entry chunk whose runtime is a chunk of its own (producer
   `rspack@2.3.2 output.module optimization.runtimeChunk`) also imports the
   runtime's require and every chunk it needs, installs them, and starts its
   entry module (`import { __webpack_require__ as e } from "./runtime.js";
   import * as t from "./main.js"; e.C(t), e(e.s = 128);`). That protocol
   is runtime work and leaves the split, as a JSONP push's startup callback
   does, and the started module is marked as the entry.
4. **Turbopack** — Next.js 15.3+ production chunks: the client
   `globalThis.TURBOPACK` push and the server `module.exports` payload. See
   [Turbopack](#turbopack) below
5. **browserify family** — a numeric-keyed table called by browser-pack's
   prelude, `(function(){ ... return r })()({1:[function(...){...}, {...}], ...}, {}, [1])`,
   or by the prelude function itself (`(function e(t,n,r){ ... })(…)`,
   `!function r(e,n,t){ ... }(…)`), including Cocos Creator 2.x's
   string-keyed `window.__require` variant
6. **Closure ModuleManager** — Google/Closure shared-namespace module segments,
   usually guarded by loader `try/catch` blocks and optionally labeled by
   `/*_M:id*/`. Consecutive labels are retained as empty logical modules, and
   proven enclosing top-level and leading wrapper bootstrap code is preserved
   in each output. An unguarded statement in a direct response or after wrapper
   segment extraction begins rejects the shape rather than guessing placement.
   The `_ModuleManager_initialize(...)` graph is decoded to validate module
   identities and response ordering. Dependency indexes must refer to an
   earlier graph record, matching Closure Library's one-pass runtime decoder;
   forward indexes reject the candidate. Loader dependencies are not fabricated
   as ESM imports.
7. **SystemJS** — top-level `System.register(...)` modules
8. **esbuild / Bun** — scope-hoisted ESM namespace boundaries
   (`__export(ns, ...)`) and CJS factory helpers (`__commonJS` / `__esm`).
   Bun's bundler emits the same helper shapes as esbuild, so CJS-interop
   bundles from Bun are detected and split by this unpacker. rolldown's
   `__commonJSMin` has the same shape too, but rolldown passes each factory
   in an extra pair of parentheses (`__commonJSMin(((exports, module) =>
   { … }))`); the parser removes those parentheses before detection (see
   the parsing note under Driver in [architecture.md](architecture.md)). Its minifier
   also inlines a factory used once into the call that runs it
   (`c = l(o((e, t) => { … })())`); such a factory gets its own declarator
   first (`require_c = o(…), c = l(require_c())`). Building the closure
   earlier changes nothing, since the factory still runs at the call. This
   is done only for a call in a top-level `var` initializer or expression
   statement (not in a function, class, accessor, or loop, where the
   factory could run more than once), and only for a helper declared by one
   top-level `var` before the call and never written, or imported from
   another input that proves it (below). rolldown's `__esmMin = (fn, res,
   err) => () => { if (err) throw err[0]; try { return fn && (res = fn(fn =
   0)), res } catch (e) { throw err = [e], e } }` takes a third parameter
   and is matched by its whole body; its factories become lazy ES module
   initializers like `__esm`'s. Unlike `__esm`, it keeps an error the factory
   threw and throws it again on every later call, so an initializer kept as
   a guarded function does too: it checks a kept error before its run-once
   guard (`if (__wakaru_x_error) throw __wakaru_x_error[0]`) and runs the
   body in a `try` whose `catch` keeps the error and rethrows it. An
   initializer that becomes plain module code instead (one reached only
   through a lowered `import()`, `lazy_import.rs`) needs nothing: an ES
   module whose evaluation throws keeps that error, and every later
   `import()` of it rejects with the same error.
   With code splitting, esbuild, Bun, and rolldown declare these helpers in
   one shared chunk, and every other chunk imports them by name (`import { b
   as e } from "./chunk-X.js"; var l = e((f, o) => { … })`). Such a chunk is
   split only when the chunk it imports from is among the inputs of the same
   run and proves the export is a helper: its binding is declared by one
   top-level `var` with a helper initializer, exported through an `export {
   … }` list, and never written in that chunk (an export is a live binding,
   so a write there could change what the importer calls). How the importer
   calls a name proves nothing. Each input is detected when it is pushed,
   before the inputs after it are known, so an input that calls a name
   imported from a relative path in factory position, and either calls the
   binding it initializes with no arguments or exports that binding, keeps
   its source and is detected again once all inputs are known and one proves
   the name (Driver intake below). The
   specifier is resolved against the importing input's path, and a URL query
   or fragment on it (`./chunk-X.js?v=1`, `wild-observed`) is ignored unless
   an input's own name holds it or a query parameter has no value
   (`?raw` asks for the file's text, not its module). The emitted
   factory modules need no helper; the chunk keeps its import of the shared
   chunk, so load order does not change. When the path names no input, the
   chunk is not split by that import; it gets a non-error
   `lazy_helper_import_unresolved` warning naming it only when it calls such a
   binding with no arguments (or the factory is inlined into its call), not
   for an exported binding alone.
   Preserved Bun path comments are used only as filename hints for modules
   already found through structural helper patterns; they are not module
   boundaries by themselves. A lazy factory's object key is normally its
   module path. The virtual module esbuild builds for a template or
   concatenated `import()` / `require()` specifier is keyed by a label
   instead (`import("./locale/**/*.json") in src/i18n.js`); it is named
   after the binding that holds its lookup map, in the importer's directory
   (`src/globImport_locale_json.js`). An ES module that esbuild reaches only
   through a lowered `import()` (`Promise.resolve().then(() => (init_x(),
   x_exports))`, directly or as a `__glob` map value) is emitted as a plain
   module named after its initializer's key, and each loader becomes
   `import("./x.js")` (`esbuild_lazy_import_source_semantics` in
   [rewrite-assumptions.md](rewrite-assumptions.md)). A module whose
   initializer or namespace object has any other reference, or whose
   declarations are read outside it, keeps its initializer. A `__glob` map
   whose every entry becomes such an `import()`, and which is only called,
   collapses: each call becomes `import()` of its own specifier, whose
   leading static text is rewritten from the calling module to the matched
   modules' output directory, and the map leaves the bundle with its virtual
   module and that module's initializer calls. It collapses only when every
   key, after that leading text, is the rest of its target's output path. A
   minified build has no path keys, so matched modules named after their
   bindings take their glob key as their name instead, below the output root
   (`../pages/home.js` names `pages/home.js`). An ES module's `import` of a
   bundled CommonJS module becomes a top-level `var import_x =
   __toESM(require_x())`. Unpack emits a set of CommonJS factories as plain
   CommonJS modules, every call of them in a factory body as
   `require("./x.js")`, and every such top-level declaration as `import *
   as import_x from "./x.js"` (`import_hoisting_eagerness`): the largest
   set where each factory's body reads and writes no top-level binding of
   the bundle but the factories of the set, and each call sits in the body
   of a factory of the set (inside a function of it too, which stays a lazy
   `require` there) or is such a declaration. Unpack decides each
   declaration on the bundle, with its own proof of `__toESM`, wherever the
   helper's declaration ends up; a `__toESM` helper nothing calls any more
   is dropped. The declaration qualifies when no statement before it is a
   hoisting barrier or calls through a top-level binding, other than a
   function the bundle declares at top level (`init()`) and esbuild's
   `__export` (unpack may turn the binding into an import, and a discarded
   call into an import is a barrier). A call of a `__toESM` binding or a
   method of a top-level object stops it. Node's module cache runs each module once, at its
   first `require`, and returns the same `module.exports` to every later
   one, as the factory's cache does. A factory may be imported by several
   ES modules and required by several CommonJS ones. A factory on a cycle
   of such calls keeps its cached callable: the modules would later convert
   to ESM, where a member of the cycle that reads another one's partial
   exports meets bindings not yet initialized.
   One call that is none of these, such as a call in a function of an ES
   module or of an `__esm` initializer, or a use other than a call, keeps
   the factory's cached callable, and with it every factory of the set that
   calls it or that it calls. A factory ran in the bundle's strict mode: a
   module unpack emits starts with `"use strict"` when the bundle has
   top-level ES module syntax or a `"use strict"` prologue (an `--format=esm`
   build that exports something), unless its own prologue has one. An
   `--format=iife` build is sloppy, and so is an `--format=esm` build with
   no import or export, which reads as a script. The
   import reads what the module becomes: unpack reads it as the `__toESM`
   call it stands for, a wildcard interop in the importer's require edges,
   so `import_x.default` becomes the
   namespace when the module converts to named exports, and the default
   import when it becomes `export default v`. When the module stays
   CommonJS, `import_x` becomes its default import, `module.exports`
   itself: `__toESM` copied each property as a getter, so `import_x.count`
   sees a later `exports.count = …`, which a namespace import of a CommonJS
   module, a snapshot taken when it finished loading, would not.
   `import_x.default` then becomes the binding for an unmarked module and
   stays a member read for a module marked `__esModule`; any use other than
   a static member read keeps the namespace import. A write through
   `import_x.default` keeps an unmarked module CommonJS. The
   declaration may also hold other declarators, as after a minifier merges
   it with its neighbours; a declarator before the call counts as a
   statement before it. The `isNodeMode` form `__toESM(require_x(), 1)`
   keeps the cached callable
   (`unpacker/esbuild/eager_commonjs.rs` lists every condition). The body
   may test its module object as a UMD wrapper does (`typeof module`,
   `module && !module.nodeType && module`, `module.exports`), directly or
   through a local that holds it; a property only a CommonJS module object
   has (`module.id`, `module.hot`), or `module` passed along, keeps the
   cached callable, since the factory's `module` is `{ exports: {} }`. esbuild's
   dynamic-require helper (`var __require = ((x) => typeof require !==
   "undefined" ? require : …)(…)`), proven by the same body check as in
   heuristic splitting, is dropped and each call becomes the `require` call
   the source made, in the entry, split modules, and factory bodies alike.
   It stays, with every call, when one use is not a direct call or one call
   sits in a function that mentions a local `require`
   (`unpacker/esbuild/dynamic_require.rs`). A restored call that ran
   through the host's `require` where the host has none threw `Dynamic
   require of "x" is not supported`; the output calls `require` directly.
   A factory body whose only use of the global `require` is such calls with
   a string specifier that is not a path (`require("lib")`, not
   `require("./x")`, `require(name)`, or `require.resolve`) still becomes a
   plain CommonJS module above: its own `require` resolves a package name
   as the host's did, and always exists, so the call that could throw in
   the bundle loads the package. A scope module that reads a top-level
   `x = require("pkg")` or `x = __toESM(require("pkg"))` of a CommonJS or
   UMD bundle gets its own copy of the declaration and of the helpers it
   calls, as its source had its own import of the package: the module may read
   `x` while it loads, before the entry that it would import `x` from.
   The entry drops its declaration when nothing there reads it and a module
   the entry imports has a copy. A relative path, or a binding with a write
   other than `x = __toESM(x)`, is not copied
   (`unpacker/esbuild/external_requires.rs`). Other bindings that stay in the synthetic entry (a
   declaration the last-module boundary search leaves in the remainder, or a
   restored lazy-module namespace object reached through the `import()`
   lowering `then(() => (init_x(), ns_x))`) are exported from `entry.js` and
   imported by the scope modules that reference them. When the entry's own
   export list already uses a binding's name for another binding (a minified
   `export{l as r}` beside the linked `r`), the importers use the binding's
   existing export alias, or a fresh name (`r$2`) the entry exports it under
   when it has none. The edge is added only
   where the resulting entry/module cycle provably cannot observe the
   entry's initializers: every consumer reference sits inside a function or
   class bound to a top-level name unreachable from eager or unknown-timing
   references. Reachability propagates through guard dependencies and namespace
   exports until a fixed point: calling `start` which references `read` exposes
   `read`'s dependencies too. Recursive groups with no early or unknown root
   remain deferred. Unclassified references, including adopted support shapes
   other than hoisted function declarations, count as unknown timing.
   Alternatively, the owner may be a hoisted function whose transitive
   references stay within such functions
   and external imports. A reference whose timing
   cannot be proven (a callback flowing into an eager expression, an
   object-literal method or getter at top level, a computed key, an
   immediately invoked body, a locally called function), an eager read of
   entry state, or a write cannot use the entry this way. Then the extraction
   starts over with another layout. The code in front of the first namespace,
   which is every module the bundler gave no namespace object, moves into a
   module of its own (`shared.js`). The entry imports it first, so it runs
   first, as in the bundle, and the other modules import its bindings. This
   needs front code that uses nothing declared behind it, whose bindings
   nothing behind it writes, and that does not assign the bundle's own
   exports. A module that still uses entry state it cannot import is not
   split out: its body, namespace object, and `__export` call stay in the
   entry. That can leave another module without its import, so this repeats
   until every module is linked. A module that a factory uses, that writes a
   factory's state, or that a lowered `import()` loads is not moved back; it
   keeps the unlinked reference, which `debug validate` reports as
   `unresolved_reference`. The guard analysis does not infer callback
   scheduling: an eagerly reached function that reads entry state only in a
   Promise callback counts as an early read.
   Mutable state and hoisted support functions that write it share one
   synthetic owner. A standalone factory whose body assigns a top-level
   binding directly is a writer of that state as well: every factory writing
   the same binding joins one group, the group declares the binding once, and
   the entry declaration moves with it so entry reads become imports. An
   entry function declaration that writes the group's state joins the unit
   the same way when its binding is never reassigned and its other
   dependencies already have an emitted owner; entry calls it through an
   import. Any other entry writer either relocates as a statement or cancels
   the split: the group demotes back into entry, a CommonJS factory as a
   synthesized cached callable and a lazy ESM initializer as a guarded init
   function. A factory declared beside other variables in one statement
   (`var state, init = __esm(...)`) is not part of that statement's entry
   code, so its body's writes are the factory's and do not count as entry
   writes. State declared beside a demoted factory is declared in entry
   again. Compatibility forwarding files are discarded with a demoted
   owner; entry imports of factory-owned bindings are synthesized only after
   final ownership is known, so no link to a cancelled split survives.
   When a scope module or merged factory still references the
   demoted group, demotion is impossible and the entry writer's assignment
   to the imported state remains as a residual that output validation
   reports.
   Grouping joins standalone factories only. When a scope module owns the
   state, a factory that writes it merges into the scope module even if it
   also writes entry state no module claimed: the scope module adopts that
   state with its declaration, and a factory writing only adopted state
   merges on a later round. Adoption needs a movable top-level declaration
   and no other entry writer, since an entry write would become an
   assignment to an import. A factory that cannot merge stays standalone
   without declaring the scope module's state, so its write stays unlinked
   and output validation reports it as `unresolved_reference`.
   Standalone CommonJS factories participate in that grouping
   alongside lazy ESM initializers; each retains its own callable wrapper and
   cache/initialization guard. A CommonJS factory that assigns top-level
   state also preassigns that state like a lazy ESM initializer does: a scope
   module that writes the same state claims the factory and emits it as an
   exported cached callable, and any other module that calls the factory
   imports it from its owner. Synthesized cache and guard names avoid the
   names already declared in the module they land in and every identifier
   the factory body mentions, since a body local or parameter would shadow
   the helper inside the callable.
   A standalone group whose file keeps a `.cjs`/`.cts` factory key
   (producer esbuild@0.25 `--bundle`, not minified: `"dep.cjs"(exports,
   module) {…}` called in a function of an ES module) cannot export its
   callable as ESM, since Node loads that file as CommonJS. When every
   factory in the group is a CommonJS factory that writes no top-level
   binding, the group owns no support declaration, state, or writer, and
   every top-level binding its factories read from another file is the
   callable of another such group, the file is written as CommonJS: it
   first sets `exports.require_dep = require_dep` for each callable, then
   takes the callables it calls with `const { require_x } =
   require("./x.cjs")`, then declares the callables, and starts with `"use
   strict"` when the bundle ran strict. A callable is a function
   declaration and is published before the file's first `require`, so a
   cycle of such files meets every callable on the partial exports. An ES
   module importer keeps `import { require_dep } from "./dep.cjs"`, which
   Node links through the `exports.require_dep` assignment. Any other group
   with such a name demotes into the entry like a group an entry writer
   cancels, so no `.cjs` file holds ESM syntax; when that demotion is
   impossible too, the group keeps its ESM callable under the `.cjs` name
   and output validation reports it (`commonjs_groups.rs`).
   An unconsumed hoisted entry function can also
   move into a scope module when every binding it writes belongs to that module
   and its other dependencies are itself, that module's bindings, or existing
   imports. A writer reached only from entry may also retain read-only entry
   dependencies through imports: adopted hoisted functions receive the same
   deferred-body profile as ordinary declarations, so the existing timing guard
   checks these edges per consumer. Write checks include the complete adopted
   declaration, even when its target is entry-owned rather than factory-owned.
   Those writes retain the existing unlinked boundary; avoiding an import write
   does not by itself recover shared entry state. An unsafe sibling does not
   suppress a safe consumer's import or gain permission to import the same
   binding. Entry initializers stay in place. Writers reached from extracted
   modules with entry-owned dependencies, or writers spanning owners,
   are not adopted by this path; property mutations and shadowed locals do not
   count as writes to the exported binding. Functions whose own binding is
   reassigned stay in entry, avoiding a new imported-function write.
   A scope module that adopts a runtime helper (`__toESM`, `__copyProps`)
   also adopts the `Object` aliases the helper reads (`var __defProp =
   Object.defineProperty`, `var __hasOwnProp =
   Object.prototype.hasOwnProperty`): the entry imports that module before
   its own declarations run. A minified build declares several helpers in
   one statement; a helper declared beside `__commonJS` stays in the entry
   while entry code still reads it.
   A module that only `import()` loads exports only its `__export` names,
   the namespace the `import()` returns, so it adopts a support declaration
   only when nothing outside it reads one: the entry, another module, or a
   factory reading the helper keeps it out. Other scope modules adopt first,
   so a declaration they share with such a module lands in one that exports
   it. One that stays in the entry is linked from the entry even when the
   module reads it eagerly (as an `__esm` initializer's `__toESM(require_x())`
   does): `import()` runs the module in a later job, after the entry
   finished evaluating. A bundle with a top-level `await` gets neither: the
   entry could wait for the `import()` while the module waits for the entry,
   so the module adopts the declaration as before, and the import of it it
   cannot export gets the link warning.
   A module that is only its `__esm` initializer at the top level (its
   namespace `var ns = {}; __export(ns, { … })`, the `var x;` state the
   initializer assigns, and the initializer) forms no scope module, so its
   namespace object, when something reads it, is restored into the entry.
   When the initializer's own
   body uses the object, as `__reExport(ns, __toESM(require_x()))` for
   `export * from` a CommonJS module does, the initializer's file declares
   it with its getters and exports it instead, and every reader imports it
   from there: the initializer copies the CommonJS names into the same
   object the readers see. The re-export stays a `__reExport` call, not
   `export * from`, because the CommonJS target is emitted exporting its
   `require_x()` initializer rather than its names.
   In `--format=cjs` output (producer `esbuild@0.28 --bundle --format=cjs
   --platform=node`, minified or not), the entry module ends with `module.exports =
   __toCommonJS(entry_exports)`. That namespace is the entry's own exports,
   so it is no module boundary: it stays in `entry.js`, where `UnEsm` turns
   it into the entry's named exports and drops the `0 && (module.exports =
   { … })` annotation esbuild adds for Node's cjs-module-lexer.
9. **Metro** — React Native/Expo plain-JavaScript bundles made of top-level
   `__d(factory, moduleId, dependencyMap)` definitions and `__r(entryId)`
   startup calls. The extractor resolves indexed dependencies, normalizes the
   fixed seven factory parameters, and recovers Metro's default/namespace
   import loaders. When dynamic import, prefetch, maybe-sync, or `resolveWeak`
   leaves dependency-map accesses in the extracted module, the full map is
   preserved as a local binding. Every definition using the selected runtime
   prefix must parse before any modules are emitted, preventing partial tables
   with dangling imports. Indexed/file RAM bundles and Hermes bytecode are
   separate binary formats and are not handled by this detector.

If nothing matches directly, `wrappers.rs` unwraps UMD factory, AMD
`define()`, and whole-file synchronous zero-argument IIFE wrapper shapes and
retries the same detection chain on each unwrapped candidate. The plain-IIFE
path covers esbuild/Rollup browser output, including a single named-global
declaration such as `var app = (() => { ... })()`. A terminal `return expr`
retains `expr` as an evaluated startup statement. Named function expressions,
function-only binding observations (`this`, `arguments`, or `new.target`),
parameters, async/generator wrappers, nested function-level returns, and
top-level siblings retain their original boundary. A UMD factory or AMD
`define()` candidate keeps the top-level statements beside the wrapper in
its place, so a raw banner or footer around a UMD library reaches the
detector as code around the bundle (see [Webpack 5 code around the
bootstrap](#webpack-5-code-around-the-bootstrap)) instead of being dropped.
Those statements are added only once the wrapper's own body is detected as a
bundle, and candidates are built one at a time: every `define()` of a
RequireJS bundle is a wrapper, and a copy of the file for each would exhaust
memory.

A candidate is the factory's body without its parameters. Detectors that take
modules out of a bootstrap do not need them. The esbuild/rolldown splitter
keeps the library's own code as the entry, so when that code reads a
parameter, the splitter gets the factory lifted with its parameters bound
instead (`lifted_factory_module` in `amd.rs`; the lift is the one described in
[Plain UMD files](#plain-umd-files), and a `define` call without a dependency
array passes `require`, `exports`, and `module`). When the lift is refused, or
other top-level code stands beside the wrapper, the file is not split: its
entry would read names that nothing declares.

A UMD factory that Terser left as `return t = {…}, n = {}, function e(r) {…}(1);
var t, n` is retried with the assignments back as the `var`'s initializers
(`var t = {…}, n = {}; return function e(r) {…}(1)`): they run first and
in order, so the code is the same, and the webpack bootstrap is then a
region like any other. A directly invoked require in the factory's final
`return` is a startup call; the value the factory returns is wrapper
plumbing and is kept only when it has an effect. Finally, **AMD** (`amd.rs`)
detects files of top-level `define(id, deps, factory)` calls and splits each
define into a module (see [Code beside AMD defines](#code-beside-amd-defines)
for a file that also holds other code), or lifts a file whose only statement
is a UMD wrapper call (see [Plain UMD files](#plain-umd-files)).

When nothing matches and the input has a top-level expression statement that
is a comma sequence, detection runs once more with each element of such a
statement as its own statement (`sequence_split.rs`). A minifier merges a
bundle statement with code minified alongside it into one sequence: a raw
banner or footer, a snippet a plugin injects before minification (producer
`webpack@5.111.1` + `@sentry/webpack-plugin@5.4.1` + Terser:
`!function(){try{…}catch(e){}}(),(()=>{…})();`), or every named `define` of an
r.js build (producer `r.js@2.3.7` `optimize=uglify`). At statement level
`a, b;` runs exactly as `a; b;`. An element that a statement cannot begin with
gets parentheses around its leftmost part (`(function(){…})()`), and a string
element is parenthesized so it cannot become a directive. Each element keeps
its own span, so source ranges and raw extraction point at the element. Only
top-level statements split; a sequence inside a function stays as it is.

The second pass runs webpack 5 (bootstrap, runtime-only entry, chunk),
webpack 4, Browserify, and AMD's path for defines, in that order. Each builds
its output from the AST, where a split element carries its parentheses. The
other detectors copy top-level statements as source text (Turbopack's
prelude, esbuild's scope hoisting, Closure's shared bootstrap), which would
lose an element's `;` and parentheses, and no producer is known to merge
their bundles into a sequence. AMD's single-UMD fallback is left out because
it belongs to the input as parsed. The split moves nodes in place and is
undone when the second pass finds nothing, so an input that is still no
bundle keeps its plain output, and an input detected without the split is
never re-detected. AMD leaves a file with a `define` inside a sequence to the
second pass, which sees every define.

### Code beside AMD defines

A file with two or more named defines can hold other top-level code: the
helpers of `typescript@5.4.5 --module amd --outFile`, which stand before the
first define, or UMD libraries concatenated with the modules (a wrapper keeps
its own `define` call and is not a module). A define only hands its factory to
the loader, so the other code runs the same with the defines taken out. It
goes to `entry.js`, in source order. In it, `require("id")`,
`require(["id", …], callback)`, and `requirejs` get the file of each id that
has a define (`require(["./app/main.js"], callback)`); other ids stay as
written.

When a factory reads a name that code declares, all of the code goes to
`prelude.js` instead and there is no `entry.js`. The modules import the name
from it, under the limits of [webpack 5](#webpack-5-code-around-the-bootstrap)
for a name that something writes later. `global` is an ordinary name here:
Terser hoists the parameters of a UMD wrapper to a top-level
`var global, factory`, and a module's `typeof global` then finds that
variable. TypeScript's `__assign` assigns itself when it is first called, to a
function that does the same, so a copy of the old value is as good. A prelude
of TypeScript helpers is removed when every call was recovered.

A define that no module can stand for stays in that code as written, also in a
file of only defines: its factory uses its own `this`, `arguments`, or
`new.target`, or is not written in place (`define("log", window.app.log)`; the
loader calls the value if it is a function). A module that depends on it, or on
a wrapper's own `define`, requires it by its id.

The file with that code is the entry. When a prelude only declares names, the
last define is the entry, as in a file of only defines.

The input stays one file when:

- it has only one define that can be a module: that is mostly a library that
  names itself;
- a define has no id;
- the code declares `require`, `requirejs`, or `define`: the file holds its
  own loader;
- the code runs, with `require("id")`, a module that reads one of its names,
  directly or through other modules: that module would load a prelude that is
  still running;
- a name cannot be bound, as for webpack 5.

## Vercel ncc

Vercel ncc CommonJS output with an IIFE webpack bootstrap is handled as a
webpack5 producer, not as a separate bundle format. Its module table is
extracted normally, while the statements beginning at the binding ultimately
assigned to `module.exports` become a synthetic `entry.js`.
`__nccwpck_require__` calls are normalized to `require()` and numeric module
IDs are rewritten to the emitted module filenames. This recovers the
JavaScript module graph; files emitted separately by ncc's asset relocation
loader are not reconstructed by the unpacker. ncc's `.mjs` output uses a
top-level runtime rather than this IIFE shape and is not structurally split.

### Webpack 5 trailing startup calls

A trailing IIFE is extracted as webpack's entry wrapper only when it occupies
the whole startup region, optionally preceded by a standalone unused empty-object
anchor or a canonical `__webpack_exports__ = {}` anchor used exclusively by
webpack export helpers. A live anchor passed to application code or captured by
a closure retains its declaration and wrapper, even with the canonical name.
A library build's final hand-off of the anchor does not count as such a use,
and is dropped: `return …, o` in a UMD factory (also after the return is
lowered to `…, o;`), `module.exports = o` in `commonjs2` output, the copy
into `exports` through an alias with the guarded `__esModule` copy in
`commonjs` output, and the named copies, filtered copy loop, and
`__esModule` definition in `commonjs-static` output. Terser merges these
into comma sequences and into the head of the copy loop
(`for (var n in (() => {…})(), exports.k = o.k, o)`); those are split into
statements first. The anchor then becomes the entry's own `exports`, since
the library's exports are the entry module's. This holds whether the entry
code follows the anchor directly or sits in the strict-mode wrapper webpack
places between the anchor and the hand-off
(`let o = {}; (() => { "use strict"; r.r(o); r.d(o, {…}); … })(); module.exports = o`),
whatever the anchor's name; the wrapper is unwrapped as above. So is a
wrapper with no hand-off after it, when a build that keeps unused exports
leaves the anchor behind. The anchor stays a local when any other code reads
it, when the hand-off's `module` or `exports` is a binding of the startup,
or when the hand-off's alias or loop variable is used anywhere else.
`entry.js` is then an ES module, so `require()` of it returns its namespace:
the same export names, as live bindings rather than the copies `commonjs`
and `commonjs-static` make, and with no `__esModule` property unless it has
a default export (the bundle's library sets that property).

A library stored on a global (`output.library` of type `window`, `assign`, or
`var`) hands the anchor to that global instead
(`(window.acme = window.acme || {}).tools = o`). That assignment is the
library's effect, so it stays, and the anchor stays a local object holding the
exports as getters. The strict-mode wrapper between the two is opened when its
body uses the anchor only through webpack's export helpers; otherwise the
wrapper stays. A top-level binding of the body whose name the statements after
the wrapper also mention gets a new name (`o_1`), except that a body with a
direct `eval` then stays in its wrapper. A library of type `assign-properties`
copies the exports onto the global object and reads the anchor's `__esModule`,
so the anchor keeps that property.

Entry declarations and side effects before an authored trailing call remain in
`entry.js`, including entry expressions merged into the last runtime sequence.
Terser can also merge the wrapper itself into that sequence
(`r.d = ..., r.o = ..., (() => { ... })()`); the wrapper at the end of the
sequence is unwrapped like a standalone one. A library whose bootstrap returns
the entry's exports can have the runtime and the startup in that `return`
(`return r.d = ..., r.o = ..., r(100)`); the runtime is split from it the same
way. Raw extraction uses the same boundary.

Terser's `join_vars` (and Rspack's minifier) can declare a startup binding in
the runtime's first statement (`var e, r = {…}, t = {}`); `entry.js` keeps
that declaration. Terser also hoists the entry's `let`s into one `let r, t;`
at the top of the bootstrap; nothing before the startup mentions those
bindings, so `entry.js` declares them the same way. A trailing wrapper that writes such a binding is not
unwrapped, since its body alone would lose the declaration.

Terser's `hoist_funs` moves the entry's function declarations to the top of the
bootstrap, in front of the runtime. A function declared there goes to
`entry.js` when nothing in the runtime mentions it, directly or through
another function; the functions the runtime reaches are dropped with it. A
trailing wrapper beside such functions is not unwrapped.

Terser can inline a single-use require function into the startup and call it
with the entry id (`!function r(id) { ... }(100)`). Its body is runtime, never
entry code. The statement holding the call and every statement after it are
entry code, and `entry.js` gets them in webpack's unrolled form: a library
build that consumes the call (`window.lib = function r(id) { ... }(100)`)
becomes `var lib = require("./module-100.js"); window.lib = lib;`, which
`UnEsm` turns into an import, and a declaration
(`var lib = function r(id) { ... }(100)`) becomes
`var lib = require("./module-100.js")`. An `output.library` of type
`commonjs2` makes Terser merge the call into a comma sequence with
`module.exports = {}`; each element then becomes its own statement. Babel's
interop around a CommonJS entry makes the call an argument
(`var m = interop(function r(id) { ... }(100))`), which becomes
`var m = interop(require("./module-100.js"))`. A bare or
`!`-prefixed call with nothing after it only marks module 100 as the entry.
The entry code moves only when it means the same outside the bootstrap: it
shares no binding with the runtime left behind, and it does not read the
bootstrap function's `this` or `arguments` or return from it (a final
`return` is lowered as in the startup region). Otherwise the bundle stays one
file, because dropping that code would lose the library's exports or the
call that starts the app.

Wrapper removal requires an anonymous synchronous, non-generator function or
synchronous arrow, with no parameters or call arguments. Async and generator
calls retain their invocation boundaries; an async IIFE must not turn into
top-level await. Doing so would make module evaluation wait for an unawaited
call and turn that call's rejection into a module-evaluation failure. This
restriction applies to raw extraction as well as normal unpacking.

### Webpack 5 concatenated CommonJS modules

From 5.110.0, `optimization.concatenateModules` can hoist a CommonJS module
into the concatenated root module (producer `webpack@5.112.2` mode
production, target node, with and without Terser). Its body becomes a
function wrapped by the `concatenation wrap` runtime, and every use of the
module calls the accessor that returns:

```js
const __webpack_require__ = {};
__webpack_require__.cw = (body) => {
  var mod;
  return () => {
    if (body) { var fn = body; body = 0; mod = { exports: {} };
      fn.call(mod.exports, mod, mod.exports); }
    return mod.exports;
  };
};
// MODULE: ./provider.js
var provider_namespaceFn = __webpack_require__.cw(function(module, exports) { … });
provider_namespaceFn();            // at the import's position
… provider_namespaceFn().count …
```

The accessor runs the body once, on the first call, with the exports object
as `this` and second argument and a module object that exists before the
body runs (a cycle sees the partial exports), and returns `mod.exports`, so
a body that replaces `module.exports` is honored. That is `require()` of the
body as a CommonJS file. Each wrapped body becomes its own module with its
parameters named `module` and `exports`, every accessor call becomes
`require("./<file>")`, and the rest of the bootstrap becomes `entry.js`. A
strict bootstrap or file gives each module a `"use strict"` directive. The
file is the path of the `// MODULE: <path>` comment before the declaration,
otherwise `module-cw-<n>.js` in declaration order.

The runtime is recognized by its shape, not its names: as a property of the
require-scope object (`R.cw = …`, or `const R = { cw: …, d: … }` beside
webpack's other helpers), in a binding of its own (Terser with several
wrapped modules), or inlined into the call of its only accessor (Terser
with one: `var r = (r => { … })(function(r, t) { … })`). Its helpers and the
require-scope object stay in `entry.js` while entry code uses them, and go
when nothing does.

The import-position stub `X();` becomes `var X = require("./<file>");` and
every later call `X()` reads `X` (a call of a module's exported function,
`X()()`, becomes `X()`), so the pipeline sees an import, when both hold:

- every top-level statement before the stub runs nothing a call could see:
  directives, function declarations, declarations and assignments to
  bootstrap bindings of literals, functions, and plain object or array
  literals, and other stubs. No bootstrap function has run yet, so the stub
  is the first call;
- the body uses its module object only as `module.exports`, outside any
  function or class in it, so `module.exports` cannot change once the body
  returns, and every later call returns what the stub returned.

A module that the stub's body loads on every run (a pass-through
`module.exports = (helper_namespaceFn())`) is complete after the stub as
well, and is bound right after it. Otherwise the calls stay `require()`
calls, which keeps `entry.js` CommonJS. They also stay when entry code reads
an `__esModule` marker (webpack's `.n` interop helper, which stays local
code): binding the accessor would let the pipeline turn the provider into an
ES module, whose namespace has no marker.

The input stays one file when the split could change behavior:

- an accessor is used other than as a zero-argument call (passed as a value,
  reassigned, called with arguments), or the runtime member could be
  replaced (another write to it, or the require-scope object escapes);
- a wrapped body reads a bootstrap binding other than an accessor (a
  concatenated ES module's binding, the require-scope object, a helper):
  such a body is not moved, and no part of the bundle is split;
- a wrapped body reads `arguments` or `new.target` or returns, or, as an
  arrow, reads `this` (the bootstrap's, not the exports object);
- the rest of the bootstrap reads its `this` or `arguments` or returns;
- the bootstrap binds the name `require` anywhere, or has a `with` statement
  or a direct `eval`;
- code around the bootstrap declares `require`, `module`, or `exports`, or a
  wrapped body reads a name it declares (see [Webpack 5 code around the
  bootstrap](#webpack-5-code-around-the-bootstrap); here there is no
  `prelude.js`).

### Webpack 5 wrapped modules beside a module table

The runtime also wraps ES modules: everything a module reached through
`require()` imports runs lazily, so webpack wraps those modules too, and a
wrapped ES module defines its exports with `__webpack_require__.r(exports)`
and `__webpack_require__.d(exports, …)` (the 5.108+ array form included).
Modules the concatenated root cannot hold, such as one a lazy chunk also
imports, stay in the module table, and webpack declares an accessor for each
beside the wrappers (producer `webpack@5.112.2` mode production, target web,
concatenateModules, with and without Terser; `webpack@5.110.3` with Terser,
whose bodies are function expressions):

```js
function n(id) { … }               // the table's require function
n.cw = (body) => { … };
var a = () => n(184),              // EXTERNAL MODULE: a table module
  o = n.cw((e, t) => {
    n.d(t, { describe: () => s });
    function s(v) { return (0, a().T)(v); }
    function l() { return n.e(913).then(() => n(913)); }
  }),
  c = {};                          // NAMESPACE OBJECT of a wrapped module
n.r(c), n.d(c, { describe: () => o().describe });
const d = o();                     // entry code
```

A wrapped body that reads `n` is a module factory `(module, exports,
__webpack_require__)` with the require function closed over, and `n` calls
it the same way (`fn.call(module.exports, module, module.exports, n)`). So
the table path takes each wrapped body as one more table module, named as
above, and the factory pipeline recovers its `require.d` exports, lazy
`require.e` imports, and `require(id)` edges like any other. Every
zero-argument call of an accessor, a wrapper's or a table module's, becomes
`n(<id>)`, which loads the module once and returns its `module.exports`, as
the accessor does. Beside that:

- a namespace object a moved body reads, or one declared among the
  accessors that entry code reads, becomes a module of its own,
  `module-cw-namespace-<n>.js`, holding its `n.r` / `n.d` calls, and every
  read of it loads that module; one nothing reads goes with its calls;
- a body's read of a table module loaded in place (`var X = n(<id>)`, one
  object per module) becomes a fresh load, which returns the same object
  when the module replaces `module.exports` only while it loads (its module
  parameter used only as `module.exports`, outside every function in it);
- the import-position stubs bind as above, from the first statement after
  the declarations and loads on; a table module load does not stop the scan,
  since a table module cannot call an accessor, and neither does the
  namespace object of a binding, `n.t(x, 2)`, which lists `x`'s own
  property names and reads no property
  (`webpack_namespace_object_source_semantics` in rewrite-assumptions.md).

`n` gets a name no other identifier of the bootstrap spells (usually
`__webpack_require__`), so no binding can capture the inserted calls. The
wrappers sit at the top level of the bootstrap or of its last top-level
startup IIFE that builds them (`(() => { "use strict"; n.cw(…)(); … })()`,
which also covers a wrapper called where it is built). Code may follow that
IIFE, such as an `output.library` assignment (`Lib = __webpack_exports__`):
the IIFE runs once at its position and nothing after it sees its bindings. A
wrapper anywhere else keeps them all in `entry.js`.

The reads keep their values because nothing can run a moved body, an
accessor, or a namespace getter before what they read is initialized: before
the first declaration nothing (the runtime, a table module) mentions a
binding declared from there on; from there to the last declaration the
statements only declare values, call `n`'s members (`n.cw`, `n.r`,
`n.d`), and load table modules (`n(<id>)`, which Terser merges into the
declarations, `var r = n.cw(…), t = n(338);`, producer `webpack@5.113.0`
mode production, target node), since a table module cannot reach an
accessor; after that, up to the last load a body reads, statements read only
their own bindings, `n`, globals, and table module accessors; and an
accessor or a moved namespace object is read in place only after that. This relies on webpack's runtime
helpers keeping their meaning, as the rest of the table path does: `n.d`
and `n.r` define properties without calling the functions they get, and
`n.cw` is the runtime installed once.

The wrapped modules stay in `entry.js`, and only the table splits, when:

- an accessor of a wrapped module is used other than as a zero-argument
  call, or the runtime member is called other than to build a wrapper;
- a body reads a bootstrap binding other than `n`, an accessor, a namespace
  object, or a table module loaded in place, or one of those orders does not
  hold;
- a body reads `arguments` or `new.target` or returns, or, as an arrow,
  reads `this`;
- a table module a body reads through a loaded binding can replace
  `module.exports` later, or is not in the table;
- the bootstrap has a `with` statement or a direct `eval`, or a moved module
  fails factory normalization.

`entry.js` does not keep the runtime: the pipeline recovers the helpers
entry code calls, such as `n.d` and `n.r`, but no rule recovers `n.cw`. So
each call `n.cw(f)` that stays becomes `(body => { … })(f)`, a call of a
copy of the runtime function, the form Terser writes for a runtime used
once. The runtime reads nothing around it and keeps no state between calls,
so each copy returns the same kind of accessor the member did. When the
member is used other than through calls (another install or write, or a
read as a value), is installed other than as `n.cw = …` on the require
function, or `n` is written, no copy can stand in for it, and the input
stays one file.

### Webpack 5 bundles inside a factory

A package published as a webpack UMD library and bundled again keeps its own
bootstrap: the outer build folds the UMD wrapper to an assignment, and the
factory reads `self, module.exports = (() => { var table = {…}; …; return …,
r(5); })()` (wild-observed). When the library needs no runtime helper, the
return is `return function r(id) {…}(5)` (producer `webpack@5.111.1`
`output.library.type: "umd"`, bundled by `webpack@5.111.1`, both with
Terser).

`webpack5_nested.rs` extracts such a table after the outer one. The library's
modules go below the factory's name (`module-40/module-5.js`), take the ids
`40/5`, so no reference of the outer build can link to them, and are searched
for a nested bundle in turn. The factory keeps
`module.exports = require("./module-40/module-5.js")`. This runs for every
webpack 5 bootstrap and chunk, at every level and in raw output.

A nested factory can read a binding of the outer one: ProvidePlugin in the
outer build declares `var n = r(60).Buffer` beside the library and rewrites
its modules to read `n` (wild-observed). When that binding is declared once
before the library, never written, and only loads a module and reads members of
it, each nested module that reads it gets its own copy of the declaration. The
module is loaded by then, so the copy reads the same value.

The factory stays whole when:

- the bootstrap's value is not exactly the entry module's exports, or its
  startup does anything besides loading that module;
- a nested factory reads any other outer binding, the outer factory's
  `module`, `exports`, or `require`, or a binding of the library's bootstrap;
- a nested factory is opaque or loads an id its table lacks, which would link
  to the outer build's module of that id;
- a nested factory uses its loader in another way than a linked `require`, a
  runtime helper without build state (`r.d`, `r.o`, `r.g`, …), or the argument
  webpack passes to an AMD factory (`factory.call(exports, require, exports,
  module)`). Chunk loading and runtime ids would be read as the outer
  build's.

### Webpack 5 code around the bootstrap

Top-level statements before or after the bootstrap IIFE run before or after
the bundle: a BannerPlugin `raw: true` banner or footer added after
minification (producer `webpack@5.111.1` `stage:
PROCESS_ASSETS_STAGE_REPORT`), or scripts concatenated with the bundle. They
go to `entry.js` verbatim, in source order around the startup. When the
startup only marks an entry module, `entry.js` is written anyway, with that
module's `require` between the two parts. Directives and empty statements
alone do not write `entry.js`.

When the surrounding code has ES module exports (an ES module bundler placed
a webpack bundle among its own code), those are the exports of `entry.js`. The
bundle entry's exports object then stays a local.

The entry's top-level bindings were bootstrap locals. One whose name the
surrounding code declares at its top level or reads as a global is renamed,
so neither side captures the other. The input stays one file when the
surrounding code declares a name entry normalization uses (`require`,
`exports`, `module`, `global`, `define`), or when the bootstrap has no
startup to place it around: otherwise the code would be in no output file.
At BannerPlugin's default stage Terser merges the banner and the bootstrap
into one comma sequence; detection splits it (see the end of [Detection
order](#detection-order-and-supported-shapes)) and the banner lands in
`entry.js` the same way.

A module factory can read a name that the surrounding code declares at its
top level (`var`, `let`, `const`, `function`, or `class`): the input is a
classic script, so that declaration is a global. Split, the declaration is
module-scoped. When the code before the bootstrap declares the name, that code
goes to `prelude.js` instead of `entry.js`, and `prelude.js` exports every
name a module reads. Each module that reads one gets
`var { name } = require("./prelude.js")` as its first statement, which
`UnEsm` turns into `import { name } from "./prelude.js"` when the module
becomes ESM. `entry.js` loads the prelude first, before the startup, and
binds the names the startup and the code after the bootstrap read. A raw
banner's `var` (producer `webpack@5.111.1` BannerPlugin `raw: true` +
Terser) and the helpers esbuild declares when it minifies the bundle
(producer `esbuild@0.25.0 --minify --keep-names` over webpack output) have
this shape. Only a free name of the factory counts: a binding of the factory
or of the bootstrap with that name is another variable. Without such a read,
the code before the bootstrap stays in `entry.js`.

The code before the bootstrap runs to its end before any factory, so every
module reads the value it left, unless something writes the binding later. A
module that stays CommonJS copies the value when it loads the prelude, and an
ES module reads the live binding; both read the same value only while no one
writes it. So the input stays one file when:

- a factory reads a name that only the code after the bootstrap declares, or
  that it redeclares: that code runs after every module (a script
  concatenated after the bundle, wild-observed; javascript-obfuscator
  declares its string-array functions after the code it rewrites, producer
  `javascript-obfuscator@5.9.0 --string-array true
  --string-array-threshold 1 --compact true`);
- a factory or the code after the bootstrap writes the name (an assignment,
  `++`, `delete`, or a destructuring target), or the code before writes it
  inside a function or class body, which can run after a module copied it;
- the code after the bootstrap declares or writes any name the code before
  declares, or the code before reads a name the code after declares: the
  two end up in different files;
- the code before has a `with` statement or a direct `eval`, or a module that
  reads a name has one, or may declare the name or `require` in its own
  top-level scope;
- the name is one unpacking gives a meaning of its own (`require`, `module`,
  `exports`, `global`, `define`) or one a strict-mode binding cannot take
  (`eval`, `arguments`, `let`, `yield`, `await`, `static`, and the reserved
  words `implements` to `public`);
- a factory is opaque (it keeps its raw body and gets no binding).

`prelude.js` is an ES module once it exports, so the code before the
bootstrap runs in strict mode, as it already did in `entry.js`.

esbuild's `--keep-names` helper wraps the getters webpack's `require.d`
installs: `require.d(exports, { label: l(() => p, "label") })`. A helper
declared before the bundle as `var l = (a, e) => u(a, "name", { value: e,
configurable: !0 })`, where `u` is `Object.defineProperty` or a top-level
alias of it, and never reassigned, returns its first argument after naming
it. A getter wrapped by it under a key equal to the name loses the call:
unwrapped, the arrow takes the key as its name anyway, and `UnEsm` reads only
an unwrapped getter.

`entry.js` is a module, so its imports are hoisted: the entry module
evaluates before a banner that writes globals only from inside a function
(see [`import_hoisting_eagerness`](rewrite-assumptions.md#import_hoisting_eagerness)).
Surrounding code that assigns an undeclared name (`x = 1`) is kept as written.
That write creates a global only in sloppy code: when `entry.js` becomes ESM,
it throws a `ReferenceError`, as it does in any module that becomes ESM.

### Webpack 4 code around the bootstrap

webpack 4 keeps the code around its bootstrap call the same way. Its
BannerPlugin has no stage, so Terser always merges a raw banner into the
bootstrap's statement (producer `webpack@4.47.0` + Terser), which detection
splits. The startup only requires entry modules, so `entry.js` holds the code
before the bootstrap, a `require` of each entry module in startup order, and
the code after it, as for [Browserify](#browserify-and-cocos-creator). The
entry modules then take `entry-<id>.js` names (a string-keyed table keeps its
path names) and only `entry.js` is marked as the entry. A declaration before
the bootstrap that a factory reads moves that code to `prelude.js`, as for
[webpack 5](#webpack-5-code-around-the-bootstrap) (producer `webpack@4.47.0`
BannerPlugin `raw: true` + Terser, with a banner `var`). The input stays one
file when the code declares `require` at its top level, a factory uses a
declaration of the code that `prelude.js` cannot bind (as for webpack 5), or
the bootstrap starts no entry module.

webpack 1 starts its entry module with a plain call of the require function,
last in the bootstrap's `return`: `return __webpack_require__(0);`, or
`return t.m=r,t.c=n,t.p="",t(0)` with `-p` (producer `webpack@1.15.0`). That
call marks the entry only in the bootstrap's own top-level `return`, with one
literal id, and only when the callee is the bootstrap's function declaration
that calls `modules[id]`: directly, through `.call`, or through the decoded
computed member an obfuscator writes for `.call` (producer
`javascript-obfuscator@5.9.0` `--string-array true`). Several bundles
concatenated in one file are split at the first; the later ones are code
after it and stay in `entry.js`.

### Webpack 5 chunk prelude

Top-level code beside an async chunk's push (or, in an ESM chunk, beside its
chunk exports) runs when the chunk script loads, outside every module: a raw banner or footer (as its own statement at the
report stage, merged into the push's sequence at the default stage), a
loaded-flag write after the push, or the release and debug-id snippet
`@sentry/webpack-plugin` injects before every chunk (producer
`webpack@5.111.1` + `@sentry/webpack-plugin@5.4.1` + Terser, split as in
[Detection order](#detection-order-and-supported-shapes)). That code goes,
in source order, to a prelude file named after the chunk's first numeric id
(`prelude-204.js`, otherwise `prelude.js`), and every module of the chunk
starts with `require("./prelude-204.js")`, which `UnEsm` turns into
`import "./prelude-204.js"` when the module becomes ESM. The code then still
runs once before any of the chunk's modules evaluates; a prelude file nothing
loaded would never run, and the chunk has no `entry.js`. In multi-input
unpack each chunk input gets its own prelude, and filename uniquing rewrites
the `require` with the file. Directives and empty statements alone write no
prelude. The prelude is not a webpack factory, so it gets none of the factory
runtime facts.

The `require` goes after the module's directive prologue. An opaque factory
and an empty one (whose empty body tells the driver to restore
`module.exports = {}`) get none, nor does a factory that declares its own
top-level `require`. When no module of the chunk can take it, or a module
already uses the prelude's name, the input stays one file. Order against the
push is not kept: code after the push runs before the modules, which matches
the original unless the push itself runs modules (a third, runtime element).
A top-level declaration in the prelude becomes module-scoped instead of
global. A chunk module that reads one declared before the push binds it, and
the prelude exports it, as for
[webpack 5](#webpack-5-code-around-the-bootstrap): the module's `require`
becomes `var { name } = require("./prelude-204.js")`. That section's limits
apply, with the code after the push in the role of the code after the
bootstrap, except the ones about the two parts declaring, writing, or reading
each other's names: here both parts share the prelude file. A prelude that
exports is an ES module, so its code then runs in strict mode. esbuild's
minifier writes its helpers this way before every chunk push (producer
`esbuild@0.25.0 --minify --keep-names` over a webpack chunk).

### Webpack 5 runtime-id conditions

A module that several entry runtimes share can test which runtime is
running: `if (23 == r.j) var a = r(582)`, `e.A = 23 == r.j ? class {} : null`,
the `===`, `!=`, and `!==` forms, string ids (`"main" == r.j`), and, for
many runtimes, `/^(23|695)$/.test(r.j)` with nested groups
(`/^(1(143|92)|2(341|723))$/`) (producer `webpack@5.111` with Terser, two
entries sharing a chunk). `r` is the factory's loader parameter. Each entry
runtime assigns its own id in its bootstrap (`__webpack_require__.j = 23`).
The split output has no runtime, so a kept `require.j` reads `undefined` in
CommonJS output, and the conditional requires keep the module CommonJS.

Detection records the ids each input's bootstraps assign
(`webpack5_runtime_id.rs`): `R.j = <literal>` in the input's top level or an
IIFE body, where the IIFE is a top-level statement or sits, a few levels
deep, in another such body or in a block or `if` branch there (a loader
script can guard the runtime:
`(function(){ if (!window.x) { (()=>{ /* runtime */ })() } })()`,
wild-observed), where `R` is a function declared in that body that also
gets `R.m = <table>`. Both assignments count in any expression position of
the body's statements, since Terser merges bootstrap statements into an `if`
test (`if (u.m = o, u.n = …, …) {…}`), a `return` argument, a declarator, or
a `for` header (wild-observed), and inside an IIFE there, since unminified
webpack wraps each runtime module in one
(`!function(){ __webpack_require__.j = 23 }()`, wild-observed); they do not
count inside any other nested function, arrow, or class, where a `.j` is not
the runtime's id. The ids of an input
no detector splits are read too, with the chunk-loading global it binds as
its build identity: a webpack 5 runtime-only chunk
(`optimization.runtimeChunk`) has an empty module table, so it stays a plain
input. Such an input that binds no global counts only when no detected input
names one. Its own output does not change. A plain input that the public API's
unmatched-input policy skips never reaches the driver, so its runtime does
not count. Before the rule pipeline, the driver
evaluates every such condition in a webpack 5 factory against the ids of the
runtimes of the module's build among the inputs (the build identity of
[cross-input rewrites](#driver-intake-and-raw-output); runtime reachability of
each module is not modeled). Only a `.j` read on the free `require` counts:
extraction renamed the loader parameter to it and refuses a factory where a
free `require` is used other than as a call, so a shadowing local `require`
or an `o.j` stays as it is. `==` follows JavaScript loose equality
(`23 == "23"`), `===` does not, and a regex is matched for real over the
grammar webpack emits (literal characters, escapes, groups, `|`, character
classes); a regex with flags or any other syntax is not a condition.

When every runtime gives the same result for every condition of the module,
an `if` keeps only the taken branch (a `var` the dropped branch declares
stays as a bare `var`; a dropped branch that declares a function keeps its
`if`), a `?:` keeps the taken operand, and any other condition becomes
`true` or `false`. The requires then become unconditional and `UnEsm` can
turn the module into ESM. A branch that no runtime among the inputs takes is
dropped on purpose: code for runtimes absent from the input is not kept.
When the runtimes disagree, or no runtime of the build is among the inputs
(for example, a runtime inlined in HTML), the module is left as it was, with
a non-error `runtime_residual` warning. Raw output keeps the conditions.

## Turbopack

Turbopack production chunks register factories into a runtime shared by
every chunk of the app. The client form is
`(globalThis.TURBOPACK || (globalThis.TURBOPACK = [])).push([script, ...])`,
also with a computed `globalThis["TURBOPACK_…"]` global; the server form is
`module.exports = [...]`. From Next.js 15.5 the payload is runs of numeric ids,
each followed by one factory; extra ids before a factory share it (see merged
groups below). Next.js
15.3–15.4 used `(G = G || []).push([script, { id: factory }])`, 15.4 also
`id: [factory, [aliasId]]`. Beside the containers a file may hold only
expression statements. The debug-id polyfill that `turbopack.debugIds`
(Next.js 16+) prepends to every client and server chunk is matched by its
exact text and dropped: it only records the chunk's id in
`globalThis._debugIds`. Any other statement runs when the chunk loads and
belongs to no factory, so those statements are emitted together, in source
order, as an entry module `prelude.js`; their order relative to the container
is not kept. A runtime registration (`{ otherChunks, runtimeModuleIds }`)
holds no modules.
The server form, which has no distinctive global, must be the only statement
besides the debug-id polyfill, and is accepted only when a factory calls a
module-protocol member on its first parameter.

Each factory runs as `factory(ctx, module, exports)`. The detector translates
it into webpack's `(module, exports, require)` form and prepares it with the
webpack 5 normalizer, so the existing webpack ESM and CommonJS recovery
applies. Only members with a known meaning are translated:

- `ctx.r(id)` and `ctx.i(id)` become `require(id)`; a computed id stays a
  runtime `require(expr)`.
- `ctx.s([...])` becomes `require.r(exports)` plus `require.d` getters and
  value assignments. Next.js 16 encodes a value as `name, 0, value`; 15.5 and
  the 16 server output use `name, getter`; 15.3–15.4 pass `{ name: getter }`.
  A setter is not translated. A second argument naming the factory's own id
  is the current module; one naming another id is a merged group.
- Merged groups: Turbopack merges modules into one factory, lists their ids
  before it, and registers each module's exports with `ctx.s(bindings, id)`.
  The runtime runs the factory once and each registration fills that id's
  module-cache entry, so an id a registration names without listing it is a
  module too, which other factories (and the group itself) read through the
  cache. The factory becomes the module of its first listed id. It exports
  the other members' bindings under aliases (the exported name, or
  `name_<id>` when that name is `default` or already taken), and each other
  member becomes a facade module of live `export { alias as name } from`
  re-exports, so `ctx.i(member)` resolves to the facade. A group is accepted
  only when every registration is a top-level `ctx.s` with an id, every
  listed id has one, no exported name repeats within a member, and no
  unlisted member is another factory's id or another group's member;
  otherwise the factory stays opaque. Extra ids before a factory whose
  registrations name no other id stay aliases of its first id.
- `ctx.v(x)`, `ctx.n(x)`, and `ctx.q(url)` become `module.exports = x`, as a
  statement or wherever the call's result is discarded (a UMD branch, a `&&`
  right operand, the expression body of a discarded arrow IIFE). `ctx.q`
  exports an asset URL; the runtime's deployment suffix is not modeled. A
  value export whose result is used is not translated.
- `ctx.m` becomes the module parameter. All three parameters get fresh
  spellings first, so synthesized references cannot be captured. From Next
  15.4.0, `ctx.e` is Turbopack's compile-time replacement for a free
  top-level `this` in a CommonJS module, and nothing else compiles to it.
  Outside any function, constructor, class field, or static block it becomes
  `this` again, so TypeScript's `(this && this.__name) || …` helper guards
  stay recognizable and `UnEsm` keeps a module that uses its top-level `this`
  CommonJS. Below those it stays the exports parameter.
- A generated async loader module becomes
  `module.exports = () => Promise.resolve().then(() => require(target))`,
  which the webpack lazy-import pass of Phase 2 restores as
  `import(target)` when the target's facts allow it
  (`webpack_lazy_import_source_semantics` in rewrite-assumptions.md).
  `ctx.A(loader)` (15.5+) and `ctx.r(loader)(ctx.i)` (15.3–15.4) inline that
  expression when the loader is in the same input, and otherwise call
  `require(loader)()`, which the multi-input numeric rewrite resolves when the
  loader's chunk is also an input.
- `ctx.r` read without a call is dropped where its value is discarded (the
  AMD branch of a UMD wrapper reads it in a comma expression) and otherwise
  becomes the require parameter, as when Turbopack's `define` wrapper passes
  it to the factory the way webpack passes `__webpack_require__`.
  `ctx.r.bind(ctx)`, the bound form App Router server page entries pass, also
  becomes the require parameter; a residual member bound the same way stays
  `__turbopack_context__.<letter>.bind(__turbopack_context__)`.
- `ctx.f(map)`, the runtime's `require.context` that dynamic `import()` and
  `require()` with a template request compile to, becomes a call to a local
  `moduleContext` function inserted at the top of the module: a copy of the
  runtime implementation (call, `keys`, `resolve`, `import`). Each entry's
  `module: () => ctx.r(id)` or `ctx.A(id)` is translated in place, so the
  require stays inside its thunk and loading stays lazy. From 16.1 the
  runtime drops a `?query` or `#fragment` from the request before the
  lookup. The copy does the same unless the chunk is a 15.2–15.4 object
  container; 15.5–16.0 flat chunks cannot be told apart from 16.1 ones and
  get the newer behavior, which differs only for a request that contains
  `?` or `#`. A call with a constant key listed in an object-literal map
  (Next.js resolves its instrumentation hook this way) becomes that entry's
  `module` body directly. A factory with a local `Object` or `Error` binding
  stays opaque, since the copy reads those globals.
- `ctx.x("name", () => require("name"))`, a server external, becomes
  `require("name")`; `ctx.g` becomes `globalThis` when no local binding has
  that spelling.
- Runtime members without a module-graph meaning, called or read as a
  value, are kept as `__turbopack_context__.<letter>`, and the module gets a
  non-error `runtime_residual` diagnostic: chunk loading (`ctx.l`, `ctx.L`),
  path and file URL resolution for the `import.meta.url` emulation (`ctx.P`;
  `ctx.F` from 16.3), the host `require` (`ctx.t`), and the throwing require
  stub (`ctx.z`). These letters kept their meaning from 15.3 through 16.4
  canary. They reach no module graph or export, so the module still
  recovers; the residual name is undefined in the split output. A factory
  that already uses that spelling stays opaque.
- 15.3–15.4 factories destructure `{ g, __dirname, m, e }` from `ctx`. The
  `m`/`e` bindings become fresh module/exports parameters, and a body that the
  minifier wrapped in a block is spliced to the top level when its
  declarations cannot collide.

Any other use, such as `ctx.j`, async modules,
a worker or chunk base path (`ctx.b`), a read of
`__dirname`, or the context escaping as a value, keeps that factory opaque
with a `decompile_failed` diagnostic. Runtime letters changed meaning
across releases, so an unknown member is never guessed. A translated factory
that the webpack normalizer cannot rename to `module`/`exports`/`require`,
such as an AMD branch that reads a free `module`, stays opaque on its own
with a `webpack_factory_recovery_failed` diagnostic.

Turbopack can inline a module into its importer, and those boundaries are
not recoverable. The strict-mode factory groups, `ctx.S` re-exports, and the
inverted `ctx.s` tag of unreleased 16.4 canary builds are rejected; a canary
container keeps the original fallback.

## Browserify and Cocos Creator

Cocos Creator 2.x project-script bundles are treated as a Browserify dialect,
not as a new public `BundleFormat`. The detector recognizes the assignment to
`window.__require`, string module and entry IDs, `[factory, dependencyMap]`
tuples, and paired factory-scope `cc._RF.push/pop` registration markers. The
marker scan accepts top-level comma sequences produced by minifiers without
descending into nested functions. Dependency-map targets found in the same
table are rewritten to relative emitted filenames. When a request is absent
from the map, the extractor models Cocos's basename retry against named modules
in the same table; requests still unresolved after that remain intact because
Cocos can delegate them to a previously loaded `__require` bundle. Registration
markers are preserved because removing them would change Cocos runtime behavior.
The frame's `module` argument does not block export recovery
(`cocos_registration_frame` in
[rewrite-assumptions.md](rewrite-assumptions.md)), so a script's own reads and
writes of its exports become ESM bindings.

browser-pack 6.0.4 and later wrap the prelude in a function that returns it,
so the table call's callee is a call: `(function(){function r(e,n,t){…}return
r})()({…},{},[1])`. Any call is accepted there. Releases 0.6 to 6.0.3 write
the prelude function itself as the callee, `(function e(t,n,r){…})(…)`, and
Terser's default options inline 6.1's wrapper into the same form behind a
`!`: `!function r(e,n,t){…}({…},{},[1])` (producer `browserify@17.0.1` +
`terser@5.51.2`). A statement-level `!` is accepted in both forms.

A function called directly could be any loader, so its body must be the
prelude. It is checked by structure, because every release ships it
minified: three parameters `(modules, cache, entry)`; a declared require
function `(name, …)` that reads `cache[name]`, tests `modules[name]`, and
calls `modules[name][0]` (through `.call` from 0.8 on); and a call of that
require function with an `entry[…]` element in the prelude's own scope.
Nested functions do not count, and the require function's own scope must
not redeclare `modules`, `cache`, or `name`. A function that fails any check
leaves the input one file. So does a prelude called without an entry list or
with a table that is not an object literal.

Not detected in either form: browser-pack 0.5 and earlier, whose prelude
takes the parent `require` as a fourth argument; the `require=` assignment
browser-pack writes in front of the prelude for bundles that expose modules
(producer `browserify@17.0.1 -r`); and the `--standalone` UMD wrapper
(producer `browserify@17.0.1 --standalone`), which nests the prelude call in
its factory. Both stay one file.

Ordinary Browserify numeric module tables use an unambiguous dependency-map
request path as the emitted filename when every hint for that module agrees.
Ambiguous or missing hints retain `module-<id>.js`; entry names remain
`entry.js` / `entry-<id>.js`, and path collisions are suffixed
case-insensitively. Dependency rewrites always use the final emitted filename.

Top-level statements before or after the prelude call (or the Cocos
`window.__require` assignment) run before or after the bundle. As with
[webpack 5](#webpack-5-code-around-the-bootstrap), they go to `entry.js`
verbatim, in source order, around a `require` of each entry module in the
prelude's entry order. The entry modules then take `entry-<id>.js` names, and
only `entry.js` is marked as the entry. Directives and empty statements alone
change nothing. Surrounding code that declares `require` at its top level
keeps the input as one file, because it would capture those requires. A
top-level declaration before the prelude call that a factory reads moves that
code to `prelude.js`, and a declaration a factory uses otherwise keeps the
input whole, as for [webpack 5](#webpack-5-code-around-the-bootstrap); a
dependency map is not factory code. A factory's extra parameter (browser-pack
passes the outer require and its tables after `exports`) is a binding of the
factory, not the declaration, and normalization drops it, so only a read at
the place the input reads the declaration is bound.

## Plain UMD files

A file whose only statement is a UMD wrapper call (a function called with a
root value and a factory, whose body calls the factory and tests `define`,
`exports`, or `module`) becomes one `module.js` holding the factory body
(`emit_plain_umd_module` in `amd.rs`). The output follows Node's module rules,
so the lift follows the branch Node takes (`umd_node_branch.rs`): the walk
evaluates the wrapper's tests with Node's values for the globals it reads
(`typeof module` is `"object"`, `typeof define` is `"undefined"`, and so on,
plus values the wrapper's own variables take on that branch) and must reach
exactly one factory call, either `factory(...)` or
`module.exports = factory(...)`. Each argument of that call must be
`exports`, `module`, `require`, or `require("<literal>")`. rollup
(`format: "umd"`, also after Terser or esbuild minification) and Babel's
`@babel/plugin-transform-modules-umd` emit this form.

Each factory parameter is then bound to its argument at module scope, after
the factory's directive prologue and in parameter order, so the `require`
calls run in the order the call made them: `var dep = require("dep")`, which
the rules turn into an import, or `var extra;` for a parameter the call does
not pass. With `module.exports = factory(...)` the factory's return value
becomes `module.exports`; a factory that returns nothing ends with
`module.exports = void 0`, as the call leaves it. A parameter that receives
`exports`, `module`, or `require` takes that name through `BindingRenamer`,
so a minified `e.x = …` reads as `exports.x = …`. When the rename would change what another name resolves to
(the body also reads the free `exports`), the parameter stays an alias
(`var e = exports`).

The file keeps its wrapper, as without `--unpack`, when the lift cannot
match what Node runs:

- a test the walk cannot decide, such as one on the wrapper's root
  parameter (`e.document ? t(e, !0) : …`, a hand-written wrapper), or a
  branch that does more than call the factory (`var v = factory(…)`);
- a factory argument other than the four forms above, such as the root
  value or a literal;
- a wrapper argument other than the factory whose evaluation could have an
  effect (a call, a member read). A plain read such as `window` is dropped:
  it throws only outside a browser, so the lifted module runs where the
  original threw and changes nothing the original did;
- a factory that is async or a generator, has a non-identifier parameter,
  reads `this`, `arguments`, or `new.target`, declares `exports`, `module`,
  or `require`, declares a function named like a parameter, binds a
  parameter named `exports`, `module`, or `require` to another value, or
  (as a named function expression) refers to its own name;
- a return value that Node's branch discards.

tsc `--module umd` (producer `typescript@5.9.3`) is not lifted: its wrapper
takes only the factory, so it is not a UMD wrapper call by the definition
above, and its Node branch is `var v = factory(require, exports)`.

## Factory normalization and failure boundaries

Factory-based webpack, Browserify/Cocos, and Metro extraction removes the
factory wrapper and gives its runtime parameters canonical names. Before doing
so, the unpackers check top-level collisions, pre-existing free references, and
nested-scope shadowing. Bound locals that would capture a canonical runtime
name are hygienically renamed first. A pre-existing free reference cannot be
renamed without changing host-environment lookup. Browserify/Cocos and Metro
reject the candidate in that case, and normal fallback preserves the original
bundle; webpack isolates the factory as described below.

A webpack 5 factory keeps the strict mode it ran in. When every module is
strict, webpack writes one `"use strict"` at the top of the bootstrap (or of
the file, for `output.iife: false` and for chunk files) and drops the
directive from each factory. The module table and chunk paths then start
every emitted module with `"use strict"`, unless its own prologue has one,
when the bootstrap's prologue has the directive or the file has a
`"use strict"` prologue or ES module syntax (an ES module chunk). A module
that stays CommonJS keeps the directive. One that becomes an ES module loses
it at output, as any top-level directive does there, unless a `.cjs` file
name keeps it. `entry.js` gets the directive the same way when it holds only
the startup or when the file itself is strict. Code around a strict
bootstrap in a sloppy file stays sloppy, so that `entry.js` gets none. An
opaque factory keeps its raw body without one. Sloppy bundles stay sloppy.
Webpack 4 needs none of this: it writes the directive into each strict
factory.

Webpack and translated (Turbopack) factories make one exception for a free
`require`: when every free `require` is a direct call whose first argument is
neither a number nor a string naming a module id, the loader parameter takes
the name `require` and the two merge. The output already treats `require` as
the host require (externals become `require("name")`), and a bundler leaves a
free `require` only where the author opted out of bundling
(`__non_webpack_require__`, `turbopackIgnore`), so the merged call is the
author's own text. In a browser chunk the original free call throws, while
the output resolves it. A free `require` used as a value, a member, or under
`typeof`, and any free `module` or `exports`, still counts as a capture.

Webpack has a narrower partial-failure path for two factory-local failures. A
minified factory may reuse its `module`, `exports`, or loader parameter as an
ordinary local after its last runtime use, and a factory may read one of the
canonical names free (webpack emits a free `require` for
`__non_webpack_require__` and keeps `typeof exports` free in ESM modules). When
a `module` or loader reuse boundary cannot be proved, an `exports` write cannot
be kept (below), or the rename would capture a free reference, Wakaru
preserves that factory's extracted body unchanged and marks only that module
as failed (the `webpack_factory_recovery_failed` warning names the reused
parameter by its canonical name); other factories in the same structurally proven
container remain recoverable, with numeric and string module IDs alike. A
fixed-point pass removes failed factory IDs from the rewrite map before
retrying dependants, so a call to an opaque factory follows the absent-ID
behavior: the call stays `require(<id>)`, numeric or string with the id as
written, and `runtime_residual` reports it as an opaque module. The consumer
reads no facts from the opaque module, even when a named ID is also a valid
relative path to its emitted file. The opaque body never enters rule processing,
fact collection, filename recovery, or recursive scope splitting. Other
normalization failures still reject the whole container, except in factories
another detector translated (Turbopack), which fail one at a time. A container
with no recoverable factory still uses the original whole-input fallback.

For a provable reuse boundary, localization runs before webpack's ordinary,
position-insensitive runtime normalization. Only immediately evaluated uses
before the first unconditional write, plus supported loader uses in that
write's initializer, receive the canonical `module`, `exports`, or `require`
identity. The write is lifted to a new `var` local and every later use follows
that local. Contexts inside a prepared module follow detector conventions; the
driver re-derives them with the resolver at the Phase 1 handoff, so rules that
classify identifiers by `unresolved_mark` see the local as a module-local
binding rather than an undeclared global. Runtime-helper members and mapped
module calls in a loader prefix can then use the normal webpack recovery path; post-write calls
and members stay attached to the new local value even when a numeric argument
happens to match a module-table ID. Webpack 5's
`module = require.hmd(module)` / `nmd(module)` decorators return the module
they receive, so they are runtime-preserving operations, not lifetime
boundaries. The normalizer reduces each one on the factory's own `module`
binding to a plain `module` read in any expression position, such as
`(module = require.nmd(module)).exports = ...` or an IIFE argument, and drops
the read in top-level statement position. A decorator on a shadowing inner
parameter keeps its write. A
first real write may be a top-level assignment, a `var` redeclaration of the
factory parameter, or a direct element inside a top-level/initializer sequence
when splitting the sequence preserves its evaluation result. It may also be the
first evaluated operand of such a statement or element, such as the member
object in `(param = value).key = other`: UglifyJS inlines a tsc enum IIFE this
way and reuses a parameter that is dead after the `require.d` getters as the
enum temp (producer `typescript@5.9.3` ESM, then `webpack@4.47.0` or
`webpack@5.111.1`, then `uglify-js@3.19.3`). Every operand evaluated before
the write sits in an earlier statement or element, so those keep the canonical
identity (the getters still define on the real `exports`), and the rest of the
element follows the local. A write the element reaches only after reading the
old value (an assignment target's object, an earlier argument or operand) or
only conditionally is not a boundary. A consumed alias
reset on the guaranteed-once right-hand side of a top-level `for ... in` is
also supported by replacing the reset with the localized value before lifting
its initializer. An exact `module.exports = exportsParameter = value` bridge,
including one element of a top-level comma sequence, keeps the assignment chain
in place and introduces an uninitialized local for the parameter's second
lifetime. This bridge requires a declared, unwritten default binding and one
whole-value export assignment, with no module-object escape or direct eval.
Complex initializers and unproven defaults take the kept-write path below, so
later ESM recovery cannot erase properties observable through the alias. Proven
named property writes stay on the default object as well as becoming named
exports.
Numeric calls
absent from the current table remain explicit `require(<number>)` runtime calls
and never synthesize an ESM edge; so do string calls the detector recorded as
absent, as `require("<id>")` with the id as written. Webpack 5's pure `.g` and `.amdO`
runtime-member reads may occur in a conditional loader prefix because its
normalizer consumes them. One read of the old value in the write's own
initializer is exact:
`param = param.exports = value` (or `var param = param.exports = value`),
which UglifyJS's default `merge_vars` emits for core-js 2's
`var global = module.exports = ...` (producer `core-js@2.6.12` under
`webpack@4.47.0` or `webpack@5.111.1`, then `uglify-js@3.19.3`). The old
value is read once, as the object of the `.exports` write, inside the
right-hand side and before the rebinding, so it takes the canonical name and
the local starts as `var _param = module.exports = value`. The same holds for
the `exports` parameter with any static property,
`param = param.name = value` from `var local = exports.name = value` (same
producers), which starts `var _param = exports.name = value` instead of
taking the kept-write path below. `value` itself must not read the parameter
unless it is a function value. Any other first write takes the in-place split
below.

A written `exports` parameter whose boundary cannot be proved (or that is
already spelled `exports`) keeps every write instead: the parameter takes the
name `exports` and `t = module.exports = value` becomes
`exports = module.exports = value`, in a nested function, an `if` test, a
member object, or anywhere else. This is the original program, not an
inference: webpack calls each factory with `module.exports` as both the
receiver and the `exports` argument, so the parameter is a writable
module-local binding that starts as `module.exports`, which is what a
CommonJS module's own `exports` is. No relation between `exports` and
`module.exports` after the write is assumed. `UnEsm` keeps a module that writes
its `exports` binding CommonJS, and consumers link to it normally. A `var`
redeclaration of the parameter (which resolves as a local once the wrapper is
gone, and may sit in a nested block) is lowered to an assignment in place, and
a bare `var t` is dropped; a redeclaration that is not a plain statement (a
`for` head or a destructuring pattern) keeps the factory opaque. So does a
written `exports` passed to a loader member call such as `require.d(exports,
...)`, because later recovery reads those calls as definitions on the module's
exports object, unless the in-place split applies. A free `exports` reference
in such a factory is a free-name capture, as above. The `module` parameter is a writable wrapper binding in
Node too, but `UnEsm` does not keep a module that writes its `module` binding
CommonJS (only an `exports` write counts as an escape), so a kept `module`
write could reach ESM output as a free assignment; a `module` write is never
kept. Neither is a loader write: a loader must stay canonical for module-id
calls.

When neither path applies, `webpack_parameter_lifetime.rs` splits the
parameter with every write left in place. It walks the factory body in
evaluation order and tracks whether the parameter still holds the value webpack
passed, already holds a value the factory wrote, or may hold either. A
reference in the first state takes the canonical name; one in the second takes
an uninitialized local (`var _n;`) declared before the statement with the first
write. So `t.kinds = ((n = {})[k.A] = 0, n)`, a tsc ES5 computed key whose temp
UglifyJS merged into the loader, becomes
`exports.kinds = ((_n = {})[k.A] = 0, _n)`. Branches join, a loop that writes
the parameter starts its body in the third state, and `try`, `switch`, and
labeled blocks assume any exit point. The factory stays opaque when a reference
is in the third state, when a closure, class, or hoisted function captures the
parameter before the write, when the factory has a direct `eval`, or when a
loader call before the write has no static, mapped id. Before the write, the
`module` object and the loader may be used through a member or a call; as plain
values they are accepted only as the arguments webpack passes to an AMD factory,
`factory.call(exports, require, exports, module)`, which the recovered module
keeps.

Webpack 4 passes a module that reads `module` as a value through a generated
decorator: `(function (m) { ... }).call(this, require(<id>)(module))`, where
`<id>` is `buildin/module.js` (CommonJS) or `buildin/harmony-module.js` (ES
modules). Both stand in for the host's `module`, like webpack 5's `nmd` /
`hmd`, and calling the CommonJS one on a real `module` replaces its `loaded`
with a getter, so the host's later `module.loaded = true` throws. The detector
recognizes a decorator module by its factory body (the exact set of member
definitions and result, minified or not; production ids are numeric) and
reduces each `require(<id>)(module)` in the same table to `module`. A
one-parameter wrapper that then receives `module` is lifted with its
parameter renamed to `module` when it is the only statement besides
`require.r(exports)`, its body cannot observe the function boundary, it never
writes the parameter, and it declares no `module`, `exports`, or `require`;
otherwise the wrapper stays as `.call(this, module)`. The decorator modules
are still emitted.

## Scope-hoisted splitting

Pure ESM scope-hoisted output (from esbuild, Bun, Rollup, or Vite) without
`__export` / `__commonJS` markers has no runtime markers to detect. When no
bundle format matches, the driver falls back to heuristic scope-hoisted
splitting (`scope_hoist.rs`, format `scope-hoisted`): it clusters top-level
declarations by reference graph and derives the output modules from the
clusters. This fallback is on by default for `--unpack` (disabled by
`--unpack=strict`) and requires a minimum declaration count plus at least two
groups of code; otherwise the file goes through single-file decompile. The
same splitter also runs on detected modules to break up scope-hoisted chunks
nested inside another bundle format (at aggressive level, and at any level
under `--unpack=inspect`). That nested split writes the parent and its
children as ES modules linked by `import`, so it leaves a module whole when
the module, run through `UnEsm` and the late factory-IIFE recovery, still
references a free `module` or `exports` other than as a `typeof` operand. The
split is also dropped when a module it makes imports a relative path that no
module of the bundle has, unless the unsplit module already imported that
path: another input (a shared runtime chunk), or an id outside the input. When
the bundle's modules move below their input's public path, a child carries
such a specifier as the input wrote it and the move rebases it, as it does for
the detector's own modules; otherwise the split rebases it to the child's
directory. A module that imports `./entry.js`, or a path the split gives to
one of its own modules, stays whole, because that import would read as a link
to the split.

A classic script can declare one function name more than once. Concatenated
scripts that each carry their own inline transpiler helpers have this shape
(producer `babel@7.29` preset-env, ie11 target, `sourceType: "script"` per
file, then `terser@5.51` given every file, with or without `enclose`). The
declarations share one binding, and only the last one is ever created, so a
call placed before it already runs the last body. Module scope rejects the
repeat, and every module that kept two copies would fail to parse. Before
clustering, the splitter therefore drops the earlier copies and keeps the
last one. Only direct statements of the split scope count: the module body, or
the body of a lifted IIFE. If a `var`, `let`, `const`, class, import, or export
declaration in that scope binds the same name, the scope is not split: in a
Script a `var` initializer replaces the function when it runs, and module
scope rejects that pair too.

Two partitions come from that graph: Inspect under `--unpack=inspect`, and
Executable otherwise.

The **Executable** modules, loaded from the entry, evaluate the input's
statements in source order, and their imports form no cycle. They are
segments, each a run of consecutive top-level items, and an entry. The
bundler writes modules one after another, so a true module is such a run, and
the reference clusters only tell where one ends. The steps are:

1. Divide merged statements. Minifiers join neighbouring declarations into
   one `var a = 1, b = 2` and neighbouring expression statements into one
   comma sequence after concatenation, so one statement can hold code of
   several modules. Each declarator of a top-level declaration and each
   element of a top-level sequence becomes its own item. Exported
   declarations, loop heads, and statements below other control flow stay
   whole.
2. Cut between items of different clusters. An item that declares nothing,
   or whose cluster has fewer than the minimum number of declarations, stays
   with the item before it.
3. Place each function declaration in the segment of the earliest item that
   needs it, directly or through other declared functions. The engine creates
   declared functions before any statement runs, so their position has no
   effect. Classes, functions held by a variable, functions another item
   assigns to, and functions whose name another item also declares keep their
   place.
4. Join segments until each one refers only to itself and earlier ones. A
   segment that refers to a binding of a later one takes in everything up to
   that binding. A reference inside a function body counts too, because the
   import it needs would load the later segment first. All declarations of
   one name and all items that assign to it also share one segment, because
   an imported binding is read-only.

For example, in `A B C D` where `B` reads a `const` that `D` declares, the
result is the two segments `A` and `B C D`.

The entry holds the input's interface and no program code. In this order, it
contains an import of each module the input imports or re-exports from, one
import per segment in source order (named where the entry itself uses the
binding, otherwise for its effects only), and the input's exports. The
external imports come first because the input evaluated those modules before
its own body. Some code cannot leave the entry, and then it stays there
together with everything after it:

- a top-level `await`: a module that waits does not hold back a sibling that
  does not import it;
- a `return` that belongs to a lifted IIFE body, because it ends the rest of
  that body;
- an `export default` of a value without a name, which has no binding to
  export from another module;
- a use of the input's own CommonJS exports (a free `module` or `exports`,
  except under `typeof`), because those exports belong to the file that stands
  for the input. In a whole asset this applies only when a top-level statement
  assigns to them unconditionally; otherwise a free `module` is at most a
  bundled library's probe.

An input with a top-level `using` declaration is not split, since the resource
has to outlive every segment. Neither is an input whose joined segments leave
fewer than two groups.

The **Inspect** modules are the clusters themselves, split recursively,
including those whose imports form a cycle. Its entry collects the items that
belong to no cluster. The finer module graph is for static inspection and may
not execute.

An Inspect cluster that runs startup effects stays its own module even when no
chain of symbol imports leads to it from the entry, as when a bare statement
reads the entry's bindings. The entry then carries a side-effect import of it
(`import "./chunk_x.js"`), so every module with startup effects is reachable
from the entry. Because of the cycle, that module can run before the entry has
initialized the bindings it reads. An unreachable cluster with no startup
effects gets no import. A nested module stays whole when such side-effect
imports would be the only links from its entry.

Inspect's cross-item write policy depends on where the source came from. A
direct scope-hoisted asset (a whole Rollup/Vite-style chunk) accepts a
write merge only when the writer's and owner's clusters are neighbors in
top-level item order (their item-index hulls overlap or touch): true modules
in such chunks are almost always one contiguous run of items, so a distant
runtime write hub is transitive glue, not same-module evidence. A nested
module body extracted from a structural bundle measured markedly weaker
contiguity, so there Inspect instead retains write merges when they connect at
most eight pre-existing clusters, and inside a larger write-connected
component also retains degree-one writer edges when their leaf-only residual
component stays within that cap — but only when doing so leaves the final
post-folding cluster count unchanged for each write component; both increases
and decreases fall back to the conservative component cap instead of being
allowed to cancel across independent components.

For corpus analysis, `cargo run -p wakaru-core --example scope_hoist_trace --
path/to/bundle.js` emits item ranges, Signal 1–5 clusters, cross-write topology,
the selected Inspect partition, and the Executable modules as JSON. This is an internal research
surface rather than part of the supported `wakaru` façade API.

When Inspect splits one oversized write component into multiple fine modules,
each unambiguous child also carries the full pre-cap component ranges as
analysis context. Siblings therefore share one context identity without
sharing a package identity. A synthetic entry that folds items from several
components receives no context, and normal executable output always leaves the
field empty. Nested context is retained only when its generated ranges map
precisely back to the physical input.

## Detector payload and runtime facts

Unpackers emit module metadata with source text and, when available, a private
prepared normalized AST sidecar. They do not run the normal decompile rule
pipeline — that's the driver's job. Prepared payloads cross the same Phase 1
boundary as source-only payloads; there is no format-specific rule route.
Bundler-specific extraction normalization (factory parameter renaming,
dependency-map or module-ID rewriting, and runtime helper removal) remains in
the relevant unpacker because those transforms are tightly coupled to the
bundle format. Detector-owned metadata can additionally carry a narrowly
proven runtime invariant into the normal driver when applying it during
extraction would violate raw passthrough. Webpack5 and Metro can hand their
normalized ASTs directly to Phase 1, avoiding an emit/parse cycle; raw unpack
and source-map mode materialize the sidecar to source text.
For numeric webpack factories, this metadata preserves the runtime type and
value of a syntactically numeric container key; the public string module ID
alone cannot distinguish `17` from `"17"`, and the latter does not prove the
runtime ID type. A separate legacy-container bit records when the
Webpack 4 `module.i` spelling is available. Exact CSS-loader runtime adapters
consume these facts during normal processing. Numeric identity substitution is
kept independent from any `module.exports` recovery in the same factory, while
the optional conditional-locals default requires a complete CommonJS runtime
surface proof. A variable-held synchronous UMD factory can also recover its
default when its sole call uses the generated `.call(exports, require, exports, module)`
arguments and its anonymous, parameterless body does not observe that invocation
context. The call stays in place; its undefined-result guard and initial empty
export object are preserved. Reassignment, escape, direct eval, `with`, and
other unmodeled CommonJS runtime references keep the original form.
Generated AMD callbacks whose complete body returns a captured local binding
can also lose their `.call(exports, require, exports, module)` or
`.apply(exports, [])` shell. The binding read remains at the original call site,
and the undefined-result guard is retained; no stable-function or non-undefined
inference is required. When this eliminates the complete `exports`/`require`
surface, initialization-time `module.exports` reads and whole-value writes can
use one fresh local initialized to `{}`. Conditional paths, repeated writes,
and immediately invoked bodies stay in place, followed by one ordinary CJS
assignment for the existing ESM recovery pipeline. Deferred runtime references,
module-object escape/reassignment, dynamic scope, and slot calls/tags/deletes
reject the candidate. An enclosing `.call(this)` is removed only for an
anonymous synchronous parameterless function that cannot observe its invocation
context. This is not general CommonJS runtime emulation or a mixed-format
output mode.
Recursively split children inherit neither detector fact.
Detector output may also carry a private per-module failure sidecar. The normal
driver turns it into an operational diagnostic plus
`ModuleStatus::DecompileFailed` while preserving the raw extracted body; raw
detector APIs may discard this metadata because raw output has no graph-quality
contract.

## Output source maps

`--emit-source-map` maps each unpacked module back into its input. Phase 2
re-parses every module's extracted text, so the Phase 2 emitter only knows
positions in that intermediate text. The missing hop comes from extraction:

- Extractors that print a module record emitter points (extracted offset →
  input offset) when the driver passes `SourcePositions::Record`. Pieces
  assembled by string concatenation go through `MappedCode`, which shifts
  each piece's points by the length before it; synthesized glue text has no
  points.
- A module whose code is a verbatim slice of the input (plain inputs, opaque
  webpack factories, whole-source fallbacks, unlowerable SystemJS registers)
  records the slice start in `verbatim_source_offset` instead.
- Nested scope-split children compose their points through the parent's
  offsets (`InputOffsets::compose`). The import-specifier rewrites that
  follow the split are applied as edits that shift later points and drop
  points inside the replaced text.
- A SystemJS dynamic-export register re-unpacks a printed inner bundle. That
  outer hop is recorded in every mode so prepared inner modules' points
  always target the real input.

Phase 2 maps each emitter position through those offsets and converts the
input offset with a per-input UTF-16 line index. Only exact points map;
anything without one stays unmapped. Each output position keeps a single
mapping, the innermost node's (the single-file builder shares this rule;
see `add_innermost_mappings`). The line index is built only when maps
are requested. Unpack maps name the input and omit `sourcesContent`, which
would repeat the whole input in every module's map.

Requesting maps must not change the unpacked code or provenance. A run that
splits nested modules (Inspect, and `auto` at aggressive) therefore always
records points: each child's ranges are mapped to the input through its
parent's. The ESM-recovered split attempt is keyed on
`UnpackedModule::mapped_in_every_mode` (points recorded by prepared-module
materialization and Closure emission), never on whether points are present.
Recording points costs emitter bookkeeping per token, which is why extraction
discards them in every other run.

The map path prints a prepared module AST and parses it again, which gives
every node a real span, and Phase 2 keys each `require()` edge by its call's
span (see [fact-system.md](fact-system.md)). A detector that builds a module
AST therefore gives each call it translates the span of the input call it
replaces, so both modes key the same edges.

## Input source maps

An input with a source map of its own (`prepare_unpack_input_with_source_map`,
or `Source::with_source_map` in the facade) records positions as for output
maps, and its `InputOrigin` keeps the parsed map. Phase 2 then reparses every
module, as the output-map path does, and after the late recovery passes runs
`ImportDedup`, source-map renaming, and `UnImportRename`. Renaming reads an
identifier's position through the same chain: Phase 2 span → extracted offset →
`InputOffsets` → input offset → line and UTF-16 column, then looks the name up
in the input's map. An identifier without an exact point casts no vote.
Renaming keeps names unique per scope and drops any rename that changes
resolution (see `sourcemap_rename.rs`). An input re-prepared by the
lazy-helper link keeps its origin, map included.

Under `--unpack=inspect`, an input map also splits a concatenated module
along the original files the map names (`split_nested_module_by_source` in
`scope_split.rs`, `split_module_by_source` in `scope_hoist.rs`). The
module goes through the same ESM recovery as the heuristic nested split, then
source-map renaming, so the names that link the files are the recovered ones.
A multi-declarator declaration is split per declarator, since a minifier joins
declarations from different files. Each top-level item goes to the file most
of its identifiers map to, an item with no mapped identifier stays with the
item before it, and a name declared more than once stays with its first
declaration's file. A minifier that inlined one file's code into another
leaves that code with the file it now sits in.

Each file becomes a module at its original path below the map's scheme and
project prefix (`webpack://app/./src/a.ts` → `src/a.js`); a path another
module already holds gets a numbered name. The entry keeps the extracted
module's filename, its module declarations, webpack's ES module marker, and
the items of the file it is named after, and imports every other file in the
order its first item ran. Relative specifiers move with the item that holds
them. The split merges no cycle, so like the rest of Inspect output its ES
module evaluation order can differ from the order the concatenation ran in.
A module whose map names fewer than two files, or whose split does not parse
or resolve, goes to the heuristic split instead. A direct scope-hoisted asset
(no detector) uses the heuristic split only.

## Running the output

Unpack output targets Node's rules for ESM and CommonJS. Most modules come
back as ESM, and a module whose exports cannot be recovered safely stays
CommonJS. The tree has no `package.json`, so Node's syntax detection picks
each `.js` file's format. An ESM module imports a CommonJS sibling with a
default import, which Node resolves to the live `module.exports`. A
CommonJS module keeps `require("./x.js")` of a sibling that came back as
ESM, which needs `require(esm)`: Node v22.12 or v20.19 and later. The
exceptions are listed under [Known gaps](#known-gaps).

A module whose file name is `.cjs` or `.cts` stays CommonJS whatever the
bundle made of it, because Node loads such a file as CommonJS. The name
comes from the bundle (webpack `optimization.moduleIds: "named"` or a
development build, a non-minified esbuild factory key, Browserify's
dependency map) or from an `--unpack` input. `UnEsm` keeps every such
module CommonJS in every unpack phase, raw extraction included, through
the same `filename_keeps_commonjs` test a single-file decompile uses. A
webpack harmony module under such a name (producer webpack@4.47.0
`optimization.namedModules` builds a `.cjs` file with ES module syntax as
one) still has its `require.d`/`require.r` calls lowered to
`Object.defineProperty(exports, …)` getters and the `__esModule` marker,
as for any harmony module that stays CommonJS. `UnEnum` publishes no
enum as an ES module export there. An ES module importer of such a
provider reads it through its default import, the live `module.exports`;
an esbuild cached callable under such a name keeps its named import of the
callable, in the CommonJS form described under esbuild above.

A bundler that rebuilds the tree reads that import by the `__esModule`
convention instead, because a `.js` importer with no package type is not
Node-mode ESM to it. The rebuild breaks only when an ESM module
default-imports a CommonJS sibling that sets `__esModule`: the import then
reads `exports.default`, usually `undefined`. A sibling without the marker
(`module.exports = …`) reads the same under both rules, and a tree with no
CommonJS module is unaffected.

Adding `"type": "module"` alone makes it worse, because the CommonJS files
named `.js` then load as ESM. To rebuild, rename every file without module
syntax (`import`, `export`, `import.meta`, or top-level `await`) to `.cjs`,
update every import and kept `require("./x.js")` call that names them, and
add `{"type": "module"}` at the root. esbuild and webpack then read the
import the way Node does. Scripts with no CommonJS references are renamed
too: as ESM they would switch to strict mode and module scope, and a UMD
wrapper's `typeof module` test would take another branch. Emitting that
layout directly is a proposal:
[mixed-module-output-interop.md](proposals/mixed-module-output-interop.md).

## Known gaps

- **Code around some bundles is still dropped or blocks the split.**
  webpack 4, webpack 5, and Browserify keep top-level code around the bundle
  statement in `entry.js` (see [Webpack 5 code around the
  bootstrap](#webpack-5-code-around-the-bootstrap)), and a webpack 5 async
  chunk keeps it in a [prelude](#webpack-5-chunk-prelude). Elsewhere:
  - a CommonJS chunk (`exports.ids = …; exports.modules = {…}`) drops its
    other top-level statements; only a JSONP chunk gets a
    [prelude](#webpack-5-chunk-prelude). esbuild's minifier writes its
    helpers before such a chunk, and its modules then call an unbound name
    (producer `webpack@5.111.1` + `esbuild@0.28.0` esbuildMinify keepNames,
    target node);
  - a webpack 5 ESM chunk with `import`/`export` declarations beside its
    chunk exports, other than an entry chunk's startup, or one that also
    exports runtime modules, stays whole. webpack's own ESM entry chunk is one of
    them (producer `webpack@5.112.2 output.module
    optimization.runtimeChunk`): it inlines the entry module after the
    install, reading the imported require;
  - a SystemJS bundle with `output.banner` or `output.footer` set to code
    (producer `rollup@4.63.6` `format: "system"`, unminified) drops it.

  AMD, Closure, Metro, and Turbopack were not checked with a producer.
- **Some webpack 5 wrapped modules stay in `entry.js`.** Beside a module
  table, the wrapped modules stay in `entry.js`, with a copy of their
  runtime, when [a check](#webpack-5-wrapped-modules-beside-a-module-table) fails, and
  always in the `output.iife: false` form, whose bootstrap is the file's
  top level. A table module's accessor does not bind at its
  import-position stub: entry calls of it stay `require()` calls in place.
  When entry code
  reads an `__esModule` marker, a split `entry.js` keeps its `require()`
  calls and stays CommonJS: the pipeline
  does not recover webpack's memoized default-interop shape
  (`function d() { return d.c || (d.c = __webpack_require__.n(X())); }`).
- **Some webpack libraries inside a webpack factory stay whole.** Only a
  library whose value is its entry module's exports is split (see [Webpack 5
  bundles inside a factory](#webpack-5-bundles-inside-a-factory)). One whose
  entry webpack inlined after the runtime, as for an ESM entry
  (`var o = {}; return (() => { …; r.d(o, {…}); })(), o`), one published
  unminified, whose wrapper calls a factory function
  (`o = () => (() => {…})(), module.exports = o()`; both producer
  `webpack@5.111.1` `output.library.type: "umd"`), and one in a webpack 4
  bootstrap are not.
- **A repeated function declaration around a webpack 5 bootstrap.** Code
  around the bootstrap goes to `entry.js` verbatim, and `entry.js` becomes an
  ES module when it imports the startup module. When that code declares one
  function name twice (wild-observed: classic scripts with per-file Babel
  helpers concatenated with a bundle), `entry.js` does not parse. Only
  [scope-hoisted splitting](#scope-hoisted-splitting) drops the earlier
  copies.
- **A hand-written UMD wrapper keeps its wrapper.** A plain UMD file lifts
  only when Node's branch is a plain factory call with CommonJS arguments
  (see [Plain UMD files](#plain-umd-files)). A wrapper that tests its root
  argument there, or passes it to the factory (wild-observed: a library
  wrapper whose Node branch is `module.exports = e.document ? t(e, !0) :
  function (e) { … }`), stays whole, so its factory body is not recovered
  as a module of its own. The same holds for tsc's `--module umd` output.
- **Some esbuild glob imports stay lookup maps.** A template or concatenated
  `import()` / `require()` specifier (producer `esbuild@0.25.0 --bundle
  --platform=node`) keeps its `__glob` map and the call through it
  (`` globImport_locale_json(`./locale/${l}.json`) ``) instead of the original
  `import()`, unless every match is an ES module loaded only through the
  map and the keys name the matched modules' output files.
  Over CommonJS modules the entries keep `__toESM(require_x())`: the target
  is emitted exporting its `require_x()` initializer, so a native `import()`
  of it would return the initializer instead of the module. A literal
  `import()` of a CommonJS module lowered the same way stays lowered for the
  same reason.
- **`export *` from CommonJS into an escaping esbuild namespace.** When the
  entry's namespace object escapes (`globalThis.x = entry_exports` in an
  iife build) and the entry module re-exports a CommonJS module
  (`__reExport(entry_exports, __toESM(require_x()))`), the split output
  throws: the namespace's module copies into a namespace object it declares
  after that call, and `entry.js` builds its own copy of the namespace with
  only the `__export` getters.
- **Relative `require` inside a top-level expression.** A module binding
  assigned inside an expression (`r = f((e = require("./m")).x)`) is not
  turned into an import, so the module stays CommonJS. rspack production
  entries emit this shape.
- **rspack inline `require.n` getter.** An inline `require.n` getter called
  in place in an rspack (1.7) entry (`(() => e && e.__esModule ? e.default :
  e)()`) is not collapsed: `UnWebpackInterop` matches only a getter bound to a
  declared variable. webpack 5 builds of the same source do not have this
  shape. (rspack's version metadata, `require.rv` and `require.ruid`, is
  treated as runtime and stays out of the entry.)
- **A kept `require` of a provider recovered as ESM.** A relative `require`
  that stays a call keeps its module CommonJS, and it returns the provider's
  module namespace once that provider becomes ESM. After every Phase 2 rule,
  `run_kept_require_default_reads` makes such a require read what it read
  before, where it can:
  - a provider that was `module.exports = v` (also `var o = module.exports =
    v` or a webpack normalizer's `export default`) and now exports only `v`
    as default: the call reads `.default`. If the provider also marked itself
    `__esModule` (a Babel runtime helper's shim, whose `default` is
    `module.exports` itself, or a module ending in Next's default-object tail,
    whose `module.exports` became its default), a `.default` read of it
    already meant that default and stays as it is;
  - the same with named exports beside the default: a call, a `new`, or a
    read of a name that is not a named export reads `.default`, directly or
    through a binding every use of which is one of those;
  - a provider that marked itself `__esModule`: a local interop helper around
    the call, which returned it unchanged, is dropped;
  - the same provider, when it never replaced `module.exports`, read through
    webpack's `require.n` getter (`require.n(x).a`, or `x()` of the getter):
    `UnWebpackInterop` put the binding where the getter was read, and those
    reads, found again by the positions the input recorded, read `.default`.

  What is left is reported as `commonjs_require_of_esm`: a binding of such a
  provider passed on as a value (code that calls it and also reads a named
  export from it needs both), read as an optional member (`x?.name`), or used to call a named export that reads
  `this`; and an interop default of a marked provider whose helper the rule
  range removed, when the provider replaced `module.exports` or the reads
  cannot be found again (a read copied, or without a position in the input),
  or of a marked provider without a default export. An interop still in the
  output works: Node (since v22.12 and v20.19) adds `__esModule` to the
  namespace of a module with a default export, so the interop reads that
  default.
- **A provider whose exports object escapes to a function unpack does not
  follow.** A provider that a module of the input writes to stays CommonJS
  (the plan built at barrier 0, [fact-system.md](fact-system.md#shape);
  one whose only export is `module.exports = v` becomes `export default v`
  when every write lands on `v`): a
  member assignment, update, or `delete` on the required value, the target
  of `Object.assign` / `Object.defineProperty`, or a function of the same
  module that writes the parameter the value is passed in. A value passed to
  a function in another module (`installer.install(p)`) or to one unpack
  cannot identify (a global, a method of an object, a reassigned binding) is
  not followed, so the provider still becomes ESM, and a write there throws
  at runtime. Unpack reports the consumer as `commonjs_exports_escape`,
  unless barrier 0 proves the callee is an interop helper its module
  exports. Passing a provider to a registration function of another module
  is wild-observed; unpack does not read that function's body to see
  whether it writes the value. A write through an alias of the required
  value (`var q = p; q.f = …`) is not seen either.
  Consumers outside the input are covered by
  [`exports_object_closed_to_consumers`](rewrite-assumptions.md#exports_object_closed_to_consumers)
  instead.
- **A transpiler helper module that barrier 0 cannot prove.** `UnEsm`
  proves a default or wildcard interop helper bundled as its own module
  only when the export storage analysis maps the export to a function with
  the helper's body ([fact-system.md](fact-system.md#shape)). Unproven, so
  the consumer keeps the call (or Phase 2 imports it from the facts after
  the provider's `UnEsm`):
  - tslib's UMD build (`tslib.js`), which defines every helper inside a
    callback and exports it through `exporter("__importDefault", …)`; no
    stage proves it (producer `webpack@4` resolving tslib's UMD `main`, an
    older build of the artificial suite);
  - tslib's `__exportStar` and `__createBinding`: the plan carries interop
    helpers only, so `tslib_1.__exportStar(require("./x"), exports)` through
    a bundled tslib keeps its module CommonJS (hypothetical bundle; tsc's
    `importHelpers` output has this call);
  - a helper module the input already wrote as ESM, which barrier 0 does
    not read.
- **A module only the Phase 2 late ESM recovery converts.** The rules
  after `UnEsm` can expose a shape that recovery converts:
  `UnVariableMerging` hoists `for (var r = require("./x"), …)` out of the
  loop head, and `UnEnum` expands a TypeScript enum IIFE that assigns the
  export (both wild-observed). Phase 1b runs the same rules on its
  prediction clone, so the module's facts say ESM and its consumers read it
  that way ([fact-system.md](fact-system.md#shape)). Its own imports do not
  get that help: the late `UnEsm` makes them after the cross-module passes
  ran, so they miss the provider repairs, and a default import of a
  named-only CommonJS provider stays and fails to link. The prediction also
  runs without the other modules' facts, so a cross-module pass or a rule
  that reads facts could still move a module's format away from it. A
  written provider is held CommonJS through that recovery, so neither
  reaches it; an unwritten one is not held.
- **A write to a webpack harmony provider.** A provider webpack compiled
  from ESM (`require.r` / `require.d`) becomes ESM even when a consumer
  writes to it. Its exports object is ordinary, with a getter per export:
  overwriting an export fails in the bundle too, but adding a new property
  (`p.extra = 1`, producer hypothetical) works there and fails after unpack.
- **An esbuild `.cjs` group that can neither be CommonJS nor demote.** A
  standalone factory group under a `.cjs`/`.cts` name that reads state or a
  binding outside the CommonJS form, and that a scope module or merged
  factory also references, keeps its `export function` callable in the
  `.cjs` file, which Node cannot load (producer hypothetical; output
  validation reports it).

## Production-build scope

Development builds are a non-goal. Wakaru targets shipped, production
bundles; artifacts that only appear in dev-mode output — such as webpack's
`devtool: 'eval'` family, which wraps every module body in an `eval("...")`
string for fast rebuilds — are intentionally not recovered. Such bodies pass
through as-is rather than being unwrapped. Don't propose eval-string
unwrapping or other dev-build-only recovery work.

## Driver intake and raw output

The function names below refer to internal/test-support adapters. The
supported Rust surface is `wakaru::unpack` / `UnpackJob`; see
[public-api.md](public-api.md).

**`unpack_files(inputs, options)`** — multi-source unpack for an entry plus
chunk files. Each input is detected independently, detected module sets are
merged, and the same two-phase pipeline runs once over the combined module set
so cross-module facts can see modules from every input file.

The legacy `wakaru-core` `unpack*` entry points exist only under the doc-hidden
`driver::test_support` namespace for the crate's integration tests. They adapt
the same `prepare_unpack_input` intake and structured executor result used by
the façade; no production caller or second detector loop remains.

Before the two-phase pipeline starts, multi-source unpack stabilizes the merged
module set: filenames are made unique before fact collection, and webpack
module IDs, numeric or string, are mapped to those final filenames so
entry/chunk references can be rewritten across physical input files.

A numeric reference only links within its own build. One page often loads
several unrelated builds (an app, an ad SDK, a support widget), each numbering
its modules from its own table. Each input's build identity is the
chunk-loading global it pushes into (`(self.webpackChunk_app =
self.webpackChunk_app || []).push(…)`, `(self.webpackChunk_app ||=
[]).push(…)`, the `Array.isArray` form, Turbopack's `globalThis.TURBOPACK…`)
or, for a runtime, the one it binds to a local (`var n = self.webpackChunk_app
= self.webpackChunk_app || []`, `||= []`, or `const n =
Array.isArray(self.webpackChunk_app) ? … : (self.webpackChunk_app = [])`).
The global object may also be a choice between globals
(`("u" > typeof self ? self : global).rspackChunk ||= []`, wild-observed
from an Rspack build). An input that names a global matches only
inputs sharing a name; inputs that name none (CommonJS and ESM chunks and their
runtime, server chunks, a self-contained bundle) match only each other. A
reference is rewritten when exactly one candidate of its build carries the ID,
so the same ID in an unrelated build no longer blocks the rewrite, and two
candidates in one build stay ambiguous and keep the numeric call.
The rewrite covers every loader webpack emits for a lazy `import()`, within
one input and across inputs: `require(id)`, `require.bind(require, id)`
(`null` receiver in webpack 4), and `require.t(id, mode)` or
`require.t.bind(require, id, mode)` when `mode & 1` makes the first argument a
module id. Behind a chunk load, `require.e(chunk).then(…)` with any of those
loaders, or an arrow or parameterless `function` that returns one, takes the
chunk-qualified id when the chunk file is named after its id, and otherwise
the plain lookup above. Phase 2 then restores `import()` from the resolved
loader and drops the chunk loads (`webpack_lazy_import_source_semantics` in
[rewrite-assumptions.md](rewrite-assumptions.md)). A loader whose module is in
no input keeps its numeric id, and the module gets a `runtime_residual`
warning for the `require.e` or `require.t` it still calls.
In normal output, opaque factories still reserve their numeric IDs but cannot
become rewritten callers or targets. Recoverable siblings remain eligible for
cross-input rewrites; an opaque factory does not disable its whole container.

String IDs (webpack's hashed, named, or custom module ids) follow the same
build and single-candidate rules, through the plain lookup only. A string call
needs evidence that the loader made it: once the factory's loader parameter is
renamed to `require`, an unresolved `require("NOtv")` looks like a host
`require("pkg")` (webpack externals) or a reference the input already
rewrote. So the detector records, before that rename, the string IDs each
factory passes to its loader that its own table lacks, and only those calls
may link. An ID that a free `require` in the same factory also passes is left
out. Targets are webpack 4/5 factories keyed by their table entry's property
key, as the runtime looks them up: `"2638"` names key `2638`, and `"0366"`
(a hashed id of digits) names only key `"0366"`. An opaque target reserves its
ID like a numeric one. A named ID's specifier is rebased to the
consumer's final path like any other rewritten edge.

**`unpack_raw(source)`** — bundle splitting without the normal decompile rule
pipeline. It returns detector output after only the extraction and
bundler-coupled cleanup needed to make each extracted module stand alone.
Webpack/browserify/Metro extractors use named extraction normalization helpers
for that boundary work, such as factory parameter renaming, numeric/string
module ID rewrites, Metro dependency-map resolution, `require.n` access
normalization, and wrapper/decorator removal.
They do not run a slice of the normal rule pipeline. Webpack ESM markers and
export getters remain in raw output so the later decompile pipeline can recover
live ESM exports without guessing.

**`unpack_files_raw(inputs)`** — multi-source raw unpack. It merges raw
detector output from all inputs and skips the normal decompile pipeline.

The CLI also accepts directory inputs with `--unpack`. It expands directories
recursively to `.js`, `.mjs`, and `.cjs` candidates while skipping hidden
files/directories and `node_modules`, then hands all candidates to
`UnpackJob::push_all` with `UnmatchedInput::Process`, as if they were passed
explicitly: a chunk that holds one module is not detected as a bundle, and
dropping it would break the imports of the files around it. The CLI does not
run a separate boolean detection preflight.

**Imported lazy-module helpers.** `UnpackJob::push` (and each input of
`unpack_files`) detects an input before the inputs after it are known, so an
esbuild/Bun/rolldown chunk that imports `__commonJS` or `__esm` from a shared
chunk finds no helper then (see item 8 above). At push, each input records
the exports it proves to be lazy helpers, and an input that calls a name
imported from a relative path in factory position (`var x = name(fn)` where
the module also calls `x()` or exports `x`, or the inlined `name(fn)()`)
keeps its source; its receipt is provisional. A component wrapper whose
result is never called bare or exported does not qualify. Such
an input is retained even under a plain-input policy that would skip it.
`finish` resolves its specifiers against the other inputs' paths (skipped
inputs included, a URL query or fragment ignored as in item 8) and, when one
proves the imported name, detects the input again with that name treated as a
helper (`driver/unpack/helper_link.rs`). The new detection replaces the first only
when it is an esbuild/Bun split, so the input's report may move from plain
or scope-hoisted to structural; otherwise the first detection, the push
action, and the plain-input policy stand. Only such an input is detected a
second time. A specifier that names no input gets a
`lazy_helper_import_unresolved` warning on the importing input when the
zero-argument call or inlined form is present; an exported binding alone
retains the input but does not warn. This runs
before the shared phases, not at the fact barrier (see
[fact-system.md](fact-system.md)): it decides which modules exist.

### Refused splits

A detector that returns no bundle has either not matched its format or
matched it and refused the split. The first kind is a plain input. The
second is still one file of the bundle set, so callers that skip plain
inputs need to tell them apart. A detector marks the point where its format
is proven with `refusal::commit` (`unpacker/refusal.rs`); any return without
a result after that point records a `SplitRefusal` with the format and, when
the failing check names one, the reason. The first refusal during an
input's detection is reported on its prepared input and on the façade's
`InputReport::refusal`, and only when no later detector or the heuristic
scope-hoist split succeeds.

Commit points: webpack 5 after the module table and webpack's require
lifecycle are proven (an unwrapped `output.iife: false` bootstrap with
top-level `import`/`export` refuses with `esm_declarations`); a webpack 5
JSONP chunk push; a webpack 5 ESM chunk once it exports both its ids and a
modules container; webpack 4 once the bootstrap is called with a table holding
a factory; Browserify/Cocos once the dialect matches; Turbopack once the
registration containers parse; Metro once every definition of the selected
prefix parses; SystemJS once every top-level register parses. Closure
ModuleManager, esbuild/Bun, AMD/UMD, the CommonJS chunk form (`exports.modules
= {...}`), and heuristic scope hoisting never commit: their rejections are
part of recognizing the shape, and AMD/UMD wrappers kept whole are common in
ordinary library files.
