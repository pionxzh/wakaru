# Rule Dependency Inventory

**Authority split:** the registry in `crates/core/src/rules/pipeline.rs`
(`RULE_DESCRIPTORS`, `RuleDescriptor::requires`, per-rule enable gates) owns
*what* — the full rule list, execution order, stage membership, repeat passes,
and enforced ordering edges. This document owns *why* — safety rationale,
level-gating reasons, fragile orderings, and experiment results that code
cannot express. When the two disagree about order or edges, the registry is
right. Rules with nothing non-obvious to say have no entry here; absence of an
entry means "no known constraints beyond the registry", not "undocumented".

See also: [Fact system](fact-system.md) for the cross-module barrier and the
fact-aware rules that shipped, [Rewrite assumptions](rewrite-assumptions.md)
for the named semantic assumptions levels may rely on,
[Debugging](debugging.md) for tracing which rule caused a regression.

## Vocabulary

- **Prerequisite status:** `suspected` (inferred from code reading),
  `confirmed` (validated by test/experiment — see the experiment log below),
  plus qualifiers `soft` (only a narrow subpattern depends on it) and
  `fragile` (current position works only because downstream matchers assume a
  specific shape).
- **Safety** (internal rule metadata): `safe` (semantics-preserving),
  `heuristic` (high-confidence pattern match), `aggressive` (may change
  semantics). This describes how risky the rewrite logic is in principle —
  it is *not* the user-facing level.
- **User-facing levels** (`RewriteLevel` / `DecompileOptions.level`):
  `minimal` prefers direct, local, high-confidence rewrites; `standard`
  (default) recovers common generated-source patterns on strong local
  evidence; `aggressive` enables speculative recovery. Whole-rule gates are
  visible in the registry (each descriptor's enable gate); subpattern gates
  live inside the rule and are documented in the notes below. `minimal` aims
  for runtime-equivalent output within documented dynamic-scope limits;
  `standard`/`aggressive` are readability policies that may rely on named
  assumptions from [rewrite-assumptions.md](rewrite-assumptions.md).

## Confirmed dependency chains

Edges below are `confirmed` by experiment or by a dedicated regression test.
The registry enforces the executable subset via `RuleDescriptor::requires`;
`documented_rule_dependencies_are_declared` in
`crates/core/tests/pipeline_helpers_rule.rs` checks that the edges below and the
hard chains after them are declared there (UnAsyncAwait → UnWebpackInterop2
through UnObjectRest3).

```
UnBracketNotation ──→ UnInteropRequireDefault ──┐
UnIndirectCall ─────→ UnInteropRequireWildcard ──┤
UnAssignmentMerging ────────────────────────────┤
UnVariableMergingDeclsOnly ─────────────────────┤
UnWebpackInterop (pass 1, soft) ────────────────┤
                                                 ↓
                                              UnEsm
                                                 ↓
              consumed inline TS async helper cleanup (UnAsyncAwait)
                                                 ↓
                                       UnWebpackInterop2
```

UnAssignmentMerging owns safe chained-assignment normalization, including
pure `void <number>` values when RemoveVoid cannot introduce `undefined`.
Its CommonJS receiver checks allow static stores on one `module.exports`
object while retaining chains that would need a receiver or value capture.
UnEsm does not duplicate this splitter. It recovers a remaining top-level
named-export chain as one operation: a repeatable value (identifier,
primitive literal, `void <number>`) is stored per target; a function or
arrow expression, or a `require("literal")` call, is evaluated once into a
fresh `var` named after the innermost free export name, and every target,
including a `module.exports` slot or resolved local head, stores that
binding, so recovered exports stay snapshots. Creating a function runs no
code, and the require form takes the same provider-ordering deviation as the
single `exports.name = require(...)` recovery (`import_hoisting_eagerness`),
so no module-wide receiver analysis is needed. Any other effectful value,
including a call on a required binding, stays whole; export storage then
recovers a chain of named-export targets as `export let` bindings assigned
at the chain's position.
`module.exports = exports.default = value` becomes the default-export mirror
pair. The normalization skips a module with direct eval or `with`, because
the recovered exports become module bindings. A chain UnEsm cannot recover
this way (an effectful non-function value, inside control flow or an
initializer, a non-static key or the `exports` key, a `module.exports.default`
mirror, several targets beside a default, or other target kinds) keeps the
whole module at the CommonJS boundary before import/export classification.
The coupled form
`module.exports = exports = value` is not a named-export chain (its inner
target is the `exports` binding) and keeps its separate whole-module
recovery. A single static export followed only by resolved local assignments
stays on the existing classification path, preserving enum and decorator
recovery.

Other hard chains (consumer directly matches the producer's output shape):

```
UnPossibleConstructorReturn → UnEs6Class ──→ UnClassFields
UnPrototypeClass ───────────→ UnClassCallCheck2
ArgRest ────────────→ UnRestArrayCopy
ArrowFunction ──────→ ArrowReturn
UnWebpackDefineGetters → UnWebpackObjectGetters
UnNullishCoalescing ┬→ UnConditionals
UnOptionalChaining ─┘
UnToConsumableArray ┐
UnArgumentSpread ───┼→ UnSpreadArrayLiteral
UnArrayConcatSpread ┘
UnParameters → UnArrayConcatSpreadRest → UnSpreadArrayLiteral2 → UnEs6Class
FlipComparisons ──┐
RemoveVoid ───────┼→ UnParameters
UnConditionals ───┤
UnCurlyBraces ────┘
VarDeclToLetConst ──→ UnPrototypeClass
```

| Edge | Status | Evidence |
|------|--------|----------|
| UnInteropRequireDefault → UnEsm | confirmed | Exp 1 |
| UnInteropRequireWildcard → UnEsm | confirmed | Exp 1 |
| UnAssignmentMerging → UnEsm | confirmed | Exp 1 |
| UnWebpackInterop (pass 1) → UnEsm | confirmed **soft** | Exp 2: only the getter-wrapped default-access pattern needs it |
| UnEsm → TS async helper cleanup (UnAsyncAwait) | confirmed | Exp 3 |
| UnAsyncAwait → UnWebpackInterop2 | confirmed | Exp 5: async recovery exposes interop wrappers |
| LocalHelperContext → UnAsyncAwait | confirmed | consumes detected helper identities directly |
| UnCurlyBraces position | confirmed **fragile** | Exp 4: interop getter matchers assume expression-body arrows |
| UnWebpackInterop2 → UnEsm | historical / **superseded** | Exp 5 predates the current registry; UnEsm now runs first with late interop cleanup after |

## Rule notes

Grouped by pipeline area. Only rules with non-obvious constraints, safety
rationale, or level gating appear.

### Syntax normalization

- **UnComputedProperties** — runs before SimplifySequence, the only rule that
  does. Babel's loose computed-properties lowering is a single comma
  expression (`_n = {}, _n[k] = 1, _n`); once SimplifySequence splits it into
  statements the object-building shape is gone, so this rule has to see the
  sequence intact. It emits `PropName::Str` for string keys and leaves the
  identifier/numeric normalization to UnBracketNotation downstream rather
  than duplicating that logic. Level-gated to `standard` (assumption
  `set_computed_properties`).
- **SimplifySequence** — runs first among the rules that assume flat input;
  nearly everything downstream assumes flat statement lists. It keeps every
  split statement, including one that does nothing: an expression that was
  already dead in the input stays dead in the output. A rule that would leave
  a bare value behind when it removes a statement must drop that value
  itself, where it can tell the value came from its own rewrite.
- **FlipComparisons** — normalizes literals to the right-hand side.
  UnParameters pattern-matches `arg === undefined` with the literal on the
  right.
- **RemoveVoid** — conditional execution: `should_run()` bails if the module
  declares a local `undefined` binding, or contains `with` or a direct `eval`
  that could bind the name (the module-wide skip in
  [Rewrite assumptions](rewrite-assumptions.md#dynamic-scope-limits); a known
  eval source string blocks only when it mentions the name).
  UnParameters, UnOptionalChaining, and UnUndefinedInit all match the
  `undefined` identifier, not `void 0`, so a skipped module keeps `void 0` and
  those rules see nothing to recover.
- **UnInfinity** — conditional execution: `should_run()` bails on the same
  conditions as RemoveVoid, for a local `Infinity` binding. Runs before
  FlipComparisons, which moves `Infinity` to the right-hand side but not the
  `1 / 0` it is minified to.
- **UnIndirectCall** — level-gated by shape: `minimal` removes only
  indirect-call wrappers around direct identifier callees (`(0, fn)()` →
  `fn()`), excluding `eval` and calls inside `with`. Member callees and
  `Object(fn)()` wrappers require `standard` because
  `(0, obj.method)()` → `obj.method()` changes the receiver `this`; a
  same-module `obj` whose `method` visibly reads `this` keeps the wrapper at
  every level (`call_receiver_independence`). Enables
  interop helper detection downstream (`(0, x.default)()`). Below `standard`
  a member callee keeps its wrapper until a later pass replaces the member
  with a binding: `UnEsm` (an `exports.name` read becomes the export's local)
  and unpack's namespace decomposition (`ns.name` becomes an imported
  binding) drop the wrapper when they do. Until then fact-aware helper
  recovery cannot see the call.
- **UnBracketNotation** — critical early normalizer: the interop rules,
  UnObjectRest, UnWebpackInterop, and UnEsm all pattern-match dot-form
  `.default` / `.__esModule`.

### Transpiler helper unwrapping

- **UnInteropRequireDefault / UnInteropRequireWildcard** — need
  UnIndirectCall and UnBracketNotation to have normalized call and member
  shapes; both are confirmed prerequisites of UnEsm. UnInteropRequireDefault
  unwraps only helper runtime requires here, which the helper rules after it
  need; UnInteropRequireWildcard only drops unused inline TypeScript
  sub-helpers. UnEsm runs both in full once it commits to converting the
  module, because their output means an ESM default or namespace import.
- **UnObjectSpread** — safe because it only transforms when the first
  argument is `{}`. The esbuild `__spreadValues`/`__spreadProps` variant is
  stateful and deliberately rule-local — see
  [helper-detection.md](helper-detection.md).
- **UnObjectRest** — heuristic: a backward scan absorbs property accesses
  into the rest pattern; needs flat statements and dot notation.
- **UnClassCallCheck / UnPossibleConstructorReturn** — UnPossibleConstructorReturn
  removes return indirection so UnEs6Class sees constructor bodies.
  UnClassCallCheck removes a classCallCheck call only when it already sits in
  class syntax, so UnClassFields sees field initializers first. Plain
  functions keep the no-`new` throw. UnClassCallCheck2
  runs after UnPrototypeClass and strips guards that class recovery copied
  into a constructor.

### Structural restoration

- **UnCurlyBraces** — position is confirmed *fragile* (Exp 4): moving it to
  Stage 1 wraps arrow expression bodies into blocks
  (`() => expr` → `() => { return expr; }`), which the interop getter
  matchers in `un_webpack_interop.rs` do not recognize. The JS-era wakaru ran
  it first; the Rust pipeline cannot until those matchers handle the
  block-body form. Produces the block shapes UnConditionals and UnParameters
  expect; a ternary arrow body that UnConditionals keeps concise stays an
  expression. A body that is a lone `var` declaration is wrapped too, so later
  rules can split its declarators and VarDeclToLetConst can decide them; in
  statement position a `var` could never become `let` or `const`.
- **UnTypeConstructor** — whole rule is `aggressive` only. `+x` → `Number(x)`
  changes BigInt behavior from throwing to conversion, while `x + ""` →
  `String(x)` changes the coercion hint observed by `Symbol.toPrimitive`.
  Replacing a hole array with `Array(n)` also introduces a mutable global
  constructor lookup. `minimal` and `standard` preserve all three shapes.
- **UnBuiltinPrototype** — whole rule is `standard+`, under
  `terser_unsafe_proto`. It reverses Terser's opt-in `unsafe_proto` compression,
  whose producer-side matcher only transforms undeclared builtin references.
  Wakaru accepts that producer assumption and deliberately keeps a compact
  shape matcher instead of rebuilding a JS+TS scope model. `minimal`
  preserves literal receivers.
- **`__esModule` markers** — not a pipeline rule. `UnEsm` removes the
  `__esModule` marker and rollup's `Symbol.toStringTag` marker (with the
  `UnEsmoduleFlag` visitor, nested ones included) when it commits to
  converting a module. A module that stays CommonJS keeps them, because a
  consumer's interop check (`m.__esModule ? m : { default: m }`) reads the
  marker to pick the default. `UnEsmoduleFlag` used to run before UnEsm as
  a prerequisite marked confirmed by Exp 1, but Exp 1 moved UnEsm as a whole
  and never tested this edge alone; removing the marker that early lost it
  from every module that stayed CommonJS.
- **UnAssignmentMerging** — splits `a = b = val` into one statement per
  target, innermost first (`b = val; a = val;`), which is the order the
  chained form commits its writes (own setters, a throwing `const` write).
  Splitting also moves each target's reference evaluation next to its write,
  so a target is accepted only when that evaluation can neither throw nor
  change between the writes: a plain identifier, or a member rooted at the
  CommonJS wrapper bindings `module`, `exports`, `require`, with identifier,
  private-name, or string/number literal keys. A chain that writes both an
  `exports` property and a resolved local (`exports.count = count = 0`) stays
  whole: it is the evidence that the local stores the export, which UnEsm
  recovers as one operation (`commonjs_export_mirror_coverage`). Receivers containing another
  member read (`module.exports.x`, `exports.box.flag`) keep the chain: an inner
  write may replace the intermediate object even with ordinary data properties.
  Everything else keeps the chain at every level: a local root may be in TDZ
  (`root.x = inner = 1; let root = {}` throws before `inner` is written) or be
  reassigned by an inner setter, `this` throws before `super()` in a derived
  constructor, an undeclared global root throws, computed keys may run code,
  call receivers reorder calls. The value is evaluated once per split
  statement, so an identifier value (other than `undefined`) is accepted only
  when no write can change it: identifier targets must be resolved bindings
  or CommonJS names, and CommonJS-rooted member targets rely on
  `commonjs_exports_data_properties` (a setter on the module's own `exports`
  could reassign the value; accepted, not proven). An undeclared global
  identifier target may be a global-object accessor and splits only with a
  literal value. (The webpack unpacker's localized reused parameter,
  `var _publicValue`, now carries a non-unresolved context for this reason.) The remaining chains (`t.prototype.a = t.prototype.b = fn`,
  `o[A] = o[B] = true`, TypeScript's `ns.A = ns.B = void 0` on a local
  namespace object) are source form, not minifier output: swc's
  `merge_sequential_expr` (and terser's `collapse_vars`, from memory) only
  build a chain whose inner target is an identifier, and TypeScript
  synthesizes the `exports` chain against an object it owns. A `standard`
  same-root extension under a new setter assumption was considered and not
  taken for that reason (2026-09-06). Confirmed UnEsm prerequisite:
  `exports.foo = exports.bar = val` must be split before named export
  detection, and UnEsm's coupled `module.exports = helper = val` recovery
  re-merges the innermost-first pair. Also feeds UnVariableMerging.
- **UnVariableMergingDeclsOnly vs UnVariableMerging** — the decls-only subset
  runs early as a confirmed UnEsm prerequisite (one declarator per statement
  so CJS imports classify). It also takes the declarators out of a
  module-level `for` header that calls `require`, since a `require` left
  there keeps the whole module CommonJS in UnEsm; the late ESM recovery would
  convert it only after the cross-module import repairs. The full pass stays
  later because its for-loop initializer extraction interacts with
  var→let/const conversion and loop scoping. The full pass computes the
  existing test/update `must_keep` set and
  initializer dependency closure (the name scan reads `a?.b` and `a?.()` like
  their plain forms: UnOptionalChaining runs later, so a second run sees the
  chain where the first saw its lowered conditional, and both must keep the
  same declarators), then partitions in source order: a declarator
  with an initializer is extracted only while no kept declarator with an
  initializer precedes it (crossing one would reorder initializer effects); a
  declarator without an initializer is always extracted, since it evaluates
  nothing. The one exception is an inert initializer (a primitive, or an
  array or object literal of primitives, such as `e = {}`) under a plain
  name: it may cross kept initializers when the earlier write is provably
  unobservable (`can_move_past_kept` in `rules/un_variable_merging.rs` lists
  the conditions). The no-init case is load-bearing for UnForOf — the swc/babel
  iterator-protocol matcher needs the bare `step` pulled out of
  `for (var it = x[Symbol.iterator](), step; ...)`.
- **UnBuiltinAliases** — runs after `UnVariableMergingDeclsOnly` so minifier
  aliases such as `var e = Object.freeze, r = Object.defineProperty` have
  already been split into single-declarator statements. Runs before later
  helper-dependent recovery so helper body scanners see canonical
  `Object.freeze(...)` / `Object.defineProperty(...)` calls. `standard+`
  only: relies on `stable_builtins`, rejects `var` aliases with use-before-init,
  writes (including `++`/`delete`), or redeclarations instead of proving full
  var→const convertibility, and skips the whole module for every declaration
  kind when a `with` or direct `eval` is present (the dynamic-scope skip).
  It also runs before `UnEsm`, so it keeps every alias that a CommonJS export
  getter (`require.d`, `Object.defineProperty(exports, …, { get })`) returns
  whole: `UnEsm` exports that binding by name, and an inlined global would
  leave an ESM export of an undeclared binding.
- **UnArgumentSpread** — `standard+`. Pattern subtleties:
  `fn.apply(undefined, xs)` and `obj.fn.apply(obj, xs)` keep their receiver
  as a spread call, but `apply` and spread read `xs` differently (`apply`
  takes any array-like and treats `null`/`undefined` as no arguments; spread
  iterates and throws). At `standard` the argument list must be proven: an
  array literal or Array-building call, `arguments`, a rest parameter, an
  `arguments` copy, an `Array.prototype.slice.call` copy of `arguments` or of
  a proven Array, or an unwritten binding initialized to an Array, read
  where it already holds one (code comment on `ProvenArgumentLists`). A
  whole copy `...Array.prototype.slice.call(arguments)` is spread as
  `...arguments`, and a list `[a].concat(b…)` whose arguments are array
  literals or fresh Arrays is spread in place as `a, ...b`. Unknown
  lists and a `null` receiver convert only at `aggressive`
  (`apply_arguments_are_arrays`, `apply_null_receiver_unobserved`). An
  argument that carries a lowerer's spread helper (Closure's
  `arrayFromIterable`, or a recovered `[...xs]`) is evidence of a lowered
  spread call: then Closure's `null` and unmemoized member-chain receivers and
  swc's `this` on a call-result callee also recover
  (`lowered_spread_call_source_semantics`). The named
  `$jscomp.arrayFromIterable(xs)` is dropped from the spread; a renamed helper
  stays, since its body only proves an Array result.
  `obj.fn.apply(null, args)` is *intentionally skipped* — rewriting it to
  `fn(...args)` is not semantics-preserving without cross-module proof that
  the member is a plain imported function (candidate fact reader).
  A memoized receiver `(t = expr).fn.apply(t, args)` becomes
  `expr.fn(...args)` only when `TempIsolation` accepts dropping the write
  (every use of `t` is in that call); otherwise `(t = expr)` stays on the
  callee object. A temp reused by two sites therefore keeps both writes.
  A construct of a bound function, `new (F.bind(t, ...args))()` with `t`
  `null`/`void 0`/`undefined` and no outer arguments, becomes
  `new F(...args)` (`intrinsic_function_bind`). TypeScript's
  `new (F.bind.apply(F, list))()` reaches that shape through the `apply`
  rewrite in the same pass, so its list takes the `apply` proof. Babel 6's
  and Closure's `Function.prototype.bind.apply(F, [null].concat(...))` are
  recovered in the first pass when every concat argument is an array literal
  or a fresh Array (Babel 6's `Array.prototype.slice.call(arguments)` for
  `new C(...arguments)`), and otherwise only once the list is an array
  literal `[null, ...args]`: that
  needs UnToConsumableArray, UnArrayConcatSpread and UnSpreadArrayLiteral
  (and UnArrayConcatSpreadRest for a rest parameter), so these constructs
  convert in the second pass, UnArgumentSpread2, and an unproven
  `[null].concat(xs)` follows `concat_arguments_are_arrays`.
  UnArgumentSpread2 runs after VarDeclToLetConst, not right after
  UnAsyncAwait: a `var` Array is proven only in later statements of its own
  body and outside hoisted function declarations, while the `const` that
  VarDeclToLetConst makes of it is proven wherever it is read (a read in a
  nested block or in a function declaration).
  Babel 7's and swc's `_construct(C, list)` with two arguments becomes
  `new C(...list)` under the same list proof (`Reflect.construct` and its
  fallback read the list as an array-like); the three-argument
  `_wrapNativeSuper` call stays. The helper is proven by its body
  (`rules/construct_helper.rs`) as the first pass sees it, after
  UnCurlyBraces and SimplifySequence and before UnConditionals; that pass
  also rewrites the helper's own `apply` calls, so a later pass no longer
  recognizes it. It and the functions it calls are removed once no call
  remains.
- **UnTemplateLiteral** — level gating is per path, not per rule (the rule is
  always enabled because tagged-template helper recovery is provenance-checked
  and runs at every level). The `+`-chain path (`string_coercion_hint`) and the
  `.concat`-chain path (`concat_coercion_order`) are `standard+` for arbitrary
  substitutions; at `minimal` both rewrite only when every substitution is a
  primitive by syntax. The plus-chain path was deliberately kept at `standard`
  rather than demoted to `aggressive`: Babel loose, Babel 6, SWC loose,
  TypeScript ≤ 4.4, esbuild ≤ 0.12.5, and Closure (ES5 output) lower templates
  to plain concatenation, and the private fixtures recover ~3,000
  templates through it.
- **UnArrayConcatSpread** — array-literal arguments flatten at every level.
  An arbitrary concat argument becomes a spread only at `aggressive`, under
  `concat_arguments_are_arrays`, and never as the single argument of
  `[].concat(x)` (the castArray idiom); scalars, strings, and general
  iterables do not share concat's spread semantics. At `standard`, the later
  **UnArrayConcatSpreadRest** pass admits only existing rest parameters,
  canonical Babel/TypeScript `arguments`-copy arrays, and bindings initialized
  with a hole-free array literal, and only when every use after initialization
  is an intrinsic-concat operand (an argument of an Array receiver, or the
  receiver of its own `.concat`). Calls to functions whose whole body returns
  a hole-free array literal count as Arrays when every use of the function is
  a direct call. The same pass turns Closure Compiler's
  `$jscomp.arrayFromIterable(xs)` concat argument, or spread element, into a
  spread of `xs`, under the namespace check UnForOf uses, and spreads a call
  of the renamed ADVANCED helper, recognized by its body. It runs before
  UnEs6Class, followed by a second UnSpreadArrayLiteral pass, so a proven
  `[this].concat(args)` can expose `Base.call.apply(Base, [this, ...args])`
  without restoring the unsafe general heuristic.
- **UnNullishCoalescing** — pattern-level gating: strict null checks
  (`x === null || x === undefined`) run at all levels; loose
  `x != null ? x : y` requires `standard+` (assumes `no_document_all`);
  temp-based forms run at `minimal` when binding analysis proves the temp is
  isolated; plain forms on a member base (`x.p != null ? x.p : d`) require
  `standard`, and the three-read `||` form on a member base requires
  `aggressive`, because collapsing reads to one changes getter/proxy
  semantics (assumes `pure_getters`). Must run before UnConditionals, which
  would otherwise consume eligible ternaries.
- **UnOptionalChaining** — needs `undefined` identifiers (RemoveVoid).
  Gating mirrors UnNullishCoalescing: strict temp chains at every level;
  loose null checks and single-ternary member rereads
  (`a.cb == null ? undefined : a.cb(arg)` → `a.cb?.(arg)`) at `standard`;
  flattened chains that reread a member
  (`(_obj = obj) == null || _obj.method == null ? undefined : _obj.method(arg)`)
  at `aggressive` (`pure_getters`). Dropping the `.call` of a lowered
  optional call is `standard+` (`intrinsic_function_call`). Shares
  structural-equality helpers with UnNullishCoalescing. Must run before
  UnConditionals, which turns the statement form `x == null || x.m()` into
  an `if`; that form goes through the same ternary matchers and gates.

### Bundler artifacts and module system

- **UnWebpackInterop** — three passes, each for a different exposure point:
  pass 1 before UnEsm (confirmed-soft prerequisite — only the getter-wrapped
  default-access pattern needs pre-cleaning, Exp 2); pass 2 after
  UnAsyncAwait (async/regenerator recovery exposes interop getter shapes,
  Exp 5); pass 3 after UnEsm (catches `require.n(importBinding)` shapes
  exposed by import conversion).
- **UnEsm** — the module-system barrier. The rule runs at every level; its
  runner stands it down below `standard` on single-file input, because
  converting it changes what an unseen consumer's `require` returns
  (`single_file_esm_consumers` in
  [rewrite-assumptions.md](rewrite-assumptions.md)). Unpack recovers every module of the bundle together and needs
  `UnEsm` to remove the bundler runtime calls, so it runs at every level
  there. Its confirmed
  prerequisite chain is diagrammed above; multi-module unpack extracts
  cross-module facts from its output (see
  [fact-system.md](fact-system.md)). Historical experiments that placed it
  elsewhere are superseded — treat the registry as authoritative. Before
  anything else it hides every top-level `require` after the first hoisting
  barrier (a global write, a require that stays a call, or a discarded call
  into a required module; `import_hoisting_eagerness`), so those requires
  stay calls in place, and gives them back when it is done. A module
  that would become ESM with a require call left in it stays CommonJS
  (`import_hoisting_eagerness`; first it converts the module again: a
  webpack harmony module turns its inlined loads into imports, any other
  module moves the requires a statement runs before any other effect into
  bindings), and so does one that would keep a whole-value
  `module.exports = v` that is not a top-level statement. Static
  CommonJS live getters (`get: () => dep.member`) become source re-exports
  only when `dep` is a resolver-proven top-level literal `require()` binding
  and every use is a static member read; writes, dynamic reads, and escapes
  preserve the getter form. Static named CommonJS writes inside control-flow
  statements that run during module activation become module-scoped live ESM
  bindings; reads and later writes to the same property follow that binding.
  A write found only in a function, constructor, or instance field does not
  trigger recovery. Bare receiver uses, dynamic keys, receiver replacement,
  unsupported writes, direct eval/`with`, self-require, pre-existing ESM
  exports, or another CommonJS member access that would survive conversion
  preserve the whole CommonJS boundary. The synthesized declarations use
  fresh resolver contexts and collision-free emitted names, and precede
  VarDeclToLetConst so that rule decides their final declaration kind.
  A leading statement-level `exports.name = void 0` or unresolved
  `undefined` sentinel is omitted once recovery creates the same uninitialized
  binding, provided its prefix contains only directives, imports, hoisted
  function declarations, statically classified require declarations, and
  other sentinels. Later or effectful initializers remain.
  Ordinary `exports.public = local` assignments keep CommonJS snapshot
  semantics when `local` has any direct or deferred write: UnEsm captures its
  value at the assignment instead of emitting a live export alias. A proven
  `Object.defineProperty` or webpack getter remains live.
- **Relative namespace imports** (`relative_namespace_import.rs`) —
  `standard+`, single-file only, and part of the `UnEsm` runner rather than
  a rule of its own. Turns `UnEsm`'s default import of a relative `require`
  into a namespace import under `relative_require_esm_provider`. The runner
  collects the evidence before `UnEsm` removes the `__esModule` marker and
  unwraps interop calls (which rewrites a default import's `.default` reads
  into a named import's shape), runs `UnEsm`, adds the esbuild evidence, and
  then rewrites. It skips a run with module facts, where
  `provider_namespace_repair` decides, and a run that stops at UnEsm, which
  is unpack's first phase, before those facts exist.
- **UnIife** — two passes; the second runs after SmartRename, whose argument
  names make IIFE parameters readable.
  Exposes class IIFEs for UnEs6Class and enum IIFEs for UnEnum. Gating:
  param cleanup and literal hoisting are `standard+`; `.call()` unwrapping on
  arrows runs at all levels. Positional argument/parameter pairing stops at
  the first spread argument: its runtime length makes later syntactic
  positions unknown, so only arguments before it are extracted or renamed.
  The `(() => X)()` unwrap, literal extraction, and `.call` strip stay on
  purpose. Each is exact on producer output: the tsc async-arrow `__awaiter`
  IIFE, Terser's class-field and statement-body inlining with its `0`
  argument, Babel's PURE `createClass` IIFE, devalue's `__BUILD_MANIFEST`,
  and CoffeeScript/lodash `.call(this)`. The unwrap is also what exposes
  classes to UnEs6Class. The `.call` strip needs an effect-free `thisArg`.
  Parameter renaming copies only identifier arguments of three or more
  characters, never `undefined`/`NaN`/`Infinity`. Skipping host globals such
  as `window` was tried and rejected: it lost the `window_1` name. For an
  A/B, note that unpack's late ESM range runs UnIife again, so turning it off
  in the pipeline alone does not remove it.

### Complex pattern restoration

- **UnConditionals** — must run after `??`/`?.` recovery. Produces the
  if-statement form UnParameters needs. An expression statement (`a && f()`,
  `t ? f() : g()`) becomes an `if` only when a branch is an action (a call,
  assignment, update, `delete`, `yield`, `await`, or a sequence holding
  one). A return ternary splits into `if`/`return` unless
  `is_concise_ternary` keeps it: both branches are simple values
  (identifier, literal, member read, unary, or one binary operator between
  two of those), the alternate is not `undefined`/`void 0`, and the test
  holds no assignment, update, sequence, ternary, or function. A nested
  chain therefore still becomes an `if` chain or a `switch`. The split
  applies the predicate again to each consequent, so
  `return t ? (u ? a : b) : c` becomes `if (t) { return u ? a : b; }
  return c;`. UnCurlyBraces uses the same predicate to leave such an arrow
  body as an expression; ArrowReturn cannot fold a split body back. Switch recovery is limited to
  strict equality over one identifier with literal cases. The second pass is
  the final pipeline rule: SmartInline, ArrowFunction/ArrowReturn, and
  UnReturn expose conditionals the first pass could not see. Only the second
  pass (and its counterpart in the unpack cleanup tail) also converts actions
  nested under `&&`, `||`, or a ternary, such as `a && (b ? f() : g())`:
  UnEs6Class matches the inlined `_inherits` tail
  `t && (Object.setPrototypeOf ? ... : ...)` in that expression form, so the
  first pass must leave it alone. SimplifySequence
  and UnAssignmentMerging have already run, so the statements this rule
  builds are flattened the way they would flatten them: a sequence branch of
  a return ternary splits
  (`return c ? (a(), 1) : 2` becomes `if (c) { a(); return 1; } return 2;`),
  a sequence test moves its prefix in front of the `if`, and in a built
  block `(a = e).p = v` splits and a chain UnAssignmentMerging accepts
  (`a = b = 0`) splits through that rule's own check (neither in a module
  with `with`). The unpack tail's `UnConditionalsAssignmentOnly` splits
  chains in the blocks it builds the same way. Both passes run after UnIife,
  so a built statement also drops the discarded `!`/`void` prefix of an IIFE
  the way UnIife does (`c && (!function () {}(), d())`).
  UnAsyncAwait's tslib state-machine decoder accepts the split if-body form.
- **UnParameters** — needs the shapes produced by FlipComparisons,
  RemoveVoid, UnConditionals, and UnCurlyBraces. Pattern A
  (`if (arg === undefined) arg = val`) runs at all levels; `arguments[i]`
  reconstruction, object-alias defaults, and destructured-alias folding are
  `standard+`. Pattern A bails when a sloppy function or a nested arrow can
  observe the `arguments` mapping that a simple parameter list keeps
  (`arguments.length` and literal tail indexes are fine; other uses and direct
  `eval` are not), so a TypeScript rest-parameter copy loop blocks the first
  pass and UnParameters2 recovers the default after ArgRest has replaced the
  loop. Strict functions (a `"use strict"` directive on the module or an
  enclosing function, or a class body) never map `arguments`, so they skip
  this check. Guards convert in ascending parameter order within the first 15
  statements; a guard that follows other statements converts only when the
  default is side-effect-free (literals, function values, `this`, identifier
  reads, structures of those, `===`/`!==` and logical operators over them,
  comparisons between numbers and `arguments.length`; property reads at
  `standard+`), no skipped
  statement or hoisted function declaration mentions the parameter, and every
  value the default reads is stable across the skipped statements: a parameter
  it reads must not be written there (directly, by `++`, or by a closure
  created there), and an outer binding, global, or property read requires the
  skipped statements to be inert declarations (`var _this = this;`, `let t;`,
  and at `standard+` object destructuring declarations). A parameter read or
  written before its guard (ws `ping`, commander `_prepareUserArgs`) keeps the
  guard, and so does `seed = 1; if (a === void 0) a = seed;`.
  The `arguments[i]` forms (`var b = arguments.length > 1 && ... : d`, the
  alias `var b = arguments[1]`, and the inline expressions) are judged by what
  ran before them, not by proving that a default commutes with arbitrary
  code. A default moves when it already ran first: it is the first read its
  statement evaluates (a declaration's or `for` initializer,
  `return (read).then(f)`, `g(e, read)`, an IIFE's argument, an object
  literal's property; never the right
  side of `&&`/`||`/`??` or a conditional branch), and no later parameter
  has a default other than a constant. Before it, nothing may have run code
  (statements that run nothing, such as `var self = this, args = arguments;`
  and function declarations, and constants within its statement), or, for a
  side-effect-free default, nothing but inert statements and pure reads. Any
  other default moves only when it is side-effect-free and reads only
  parameters nothing before it wrote. A default that awaits or yields never
  moves. Every form also needs `arguments` unchanged before it: everything
  before is inert, or only read `arguments` (`.length`, literal indexes,
  `...arguments`, an intrinsic `slice` copy such as
  `Array.prototype.slice.call(arguments, 1)`, and `fn.apply(x, arguments)`
  under `intrinsic_function_call`), with no direct `eval`. A declaration or alias also
  needs its binding unmentioned before it. In sloppy functions the rewrites
  change which slots are mapped (a default unmaps the original parameters; a
  plain alias maps a new slot). That shows only through a write, so both are
  undone together when the body may write a changed slot's parameter (an
  assignment, also inside a closure; a closure that only reads it does not
  count), uses `arguments` other than through the reads listed above, or
  has a direct `eval` anywhere, and the
  rest of the function can see a changed slot; a Babel or TypeScript rest
  copy loop that starts past those slots does not count. Reads through the
  legacy `f.arguments` property are not considered.
  `Function.length` still drops to the first default's index
  (`function_length_unobserved` in `docs/rewrite-assumptions.md`). Index reads
  of a parameter (`var a = p[0], b = p[1];`) fold into an array pattern at
  `standard` only when the parameter receives the pairs of
  `Object.entries(x)` (a callback of `forEach`, `map`, `reduce`, …) or the
  reads hold a lowered element default (`t = p[1]; b = t === void 0 ? d : t`),
  the evidence `UnDestructuring` accepts; any other parameter folds at
  `aggressive`, because the pattern throws for a value that is not iterable
  and reads other values from a `Set`. A default such as `p = []` is no
  evidence: it applies only when the caller passes nothing. Pitfall: `stmts_reference_ident` matches by *emitted name*,
  ignoring SyntaxContext — intentional (prevents invalid parameter lists
  after rewriting) but can make folds bail when an alias was inlined to a
  short parameter name.
- **UnEnum** — needs the paired `var X; (function(X){...})(X || (X = {}))`
  visible as adjacent flat statements (SimplifySequence). It also recovers the
  TypeScript CommonJS publication form using the resolver-proven free `exports`
  binding. Split declarations are accepted only when intervening code touches
  neither the local nor public binding, and recovery is rejected when later
  code references the same public `exports` member, or when anything besides
  the IIFE argument writes or redeclares the local (the live
  `export { Local as Public }` would leak the write). Local and exported enum
  recovery both require literal values: computed member initializers are
  preserved because an object-literal rewrite can otherwise duplicate
  evaluation or observe the enum before publication. Numeric forward/reverse
  properties are emitted as consecutive pairs to preserve assignment order.
- **UnNamespace** — `standard+`, after UnEnum and ArrowFunction. It recovers
  simple TypeScript runtime namespace IIFEs as a block containing a stable
  alias to `X || (X = {})`, preserving repeated namespace augmentation and
  existing-object behavior instead of replacing the namespace with an object
  literal. The body must consist only of sequential static member assignments.
  Function-scoped declarations, direct eval (including in nested functions),
  lexical `this`/`arguments`/`new.target`, alias reassignment, and non-canonical
  initializer arguments preserve the IIFE.
- **UnJsx** — detects pragma imports via `unresolved_mark`. Dynamic-tag alias
  synthesis (creating `const Component = expr` for non-identifier tags)
  requires `aggressive`, or `standard` with strong JSX shape evidence.
  UnJsx2 runs after VarDeclToLetConst and before SmartRename2, so it
  capitalizes a lowercase `let x = <function, arrow or class>` component
  binding itself, taking `{Base}Component` on a name collision (the name
  SmartRename2 would give it); otherwise SmartRename2 names a component whose
  body only gained JSX in UnJsx2, after the last pass that would convert its
  call sites. Destructured `let` bindings stay with SmartRename.
- **UnEs6Class** — needs UnPossibleConstructorReturn and
  UnIife (class IIFE wrappers). It clones constructor bodies, so a
  classCallCheck statement inside the constructor survives recovery and is
  removed by UnClassCallCheck2 once the result is class syntax. A guard that
  names the inner constructor (the second argument of a helper call or IIFE,
  or the `instanceof` operand of a guard inlined as an `if` with Babel's
  message) is removed at commit time so that reference does not reject
  recovery. A class whose minifier spliced the wrapper body into the
  enclosing statement list (`e = function e() {…}; …; var n = e`) is rebuilt
  as that IIFE first, only when the constructor and methods temporaries are
  referenced nowhere outside the run; a rebuild that does not convert is
  discarded. Static *method* assignment recovery is part
  of class restoration; static *data field* recovery
  (`Ctor.x = value` → `static x = value`) requires `standard+` and is
  skipped for derived classes — inherited static setters make assignment
  observably different from field definition. It runs before
  UnRegenerator/UnAsyncAwait, so a Babel `_createClass` descriptor whose
  `value` is an `asyncToGenerator` wrapper call is not a method yet; when a
  descriptor value is an async or generator function after UnAsyncAwait, its
  runner runs UnEs6Class and UnAssertThisInitialized again. Constructor field
  helpers have already become assignments by then, so such a class keeps them
  in the constructor.
- **UnClassFields** — needs UnEs6Class. Babel and esbuild constructor field
  recovery (`_defineProperty(this, "x", value)`, `__publicField(this, "x",
  value)` → `x = value`) is `standard+`, base classes only, and skips
  initializers that reference constructor params or `arguments`. Direct
  constructor assignments are preserved unless another pattern proves they
  came from class fields. Private fields lowered to a WeakMap and private
  methods lowered to a WeakSet brand (tsc, Babel, swc, esbuild) are recovered
  in base and derived classes under the proofs in helper-detection.md;
  methods first, since a lowered method reads the maps outside the class.
- **UnAsyncAwait** — consumes `__awaiter`/`__generator` identities detected
  by `LocalHelperContext` directly (no alias renaming step). Its consumed
  inline TS helper cleanup must run after UnEsm (Exp 3: early cleanup strips
  `__esModule` patterns UnEsm needs for getter detection). Recovery exposes
  new shapes for the late UnObjectRest, UnArgumentSpread, and
  UnWebpackInterop passes.
  Both it and UnRegenerator rebuild control flow through
  `rules/state_machine.rs`: try regions nest (a region inside another
  region's try, catch, or finally part is rebuilt inside that part), and
  `if (!test) goto END; body; update; goto HEAD` runs become `for` loops in
  every flattened label range, including try parts and folded branches. Loop
  recovery is label-aware: statements at or after the back-edge target that
  precede the guard are the loop head and move into the body ahead of an
  `if (test) break;` (Terser splits a `sent()` consumer from its guard, which
  puts the awaited `next()` there), and a folded branch only rebuilds loops
  whose back-edge target lies strictly inside the branch, so a loop's own
  exit guard is never folded into an `if` around it. A bare back-edge with
  no exit guard is a `while (true)` loop over the statements since its
  target, including a back-edge to label 0 (a loop at the top of the
  function). Both rules run after UnWhileLoop, so a rebuilt loop with no
  update is built as `while` (the form UnWhileLoop gives `for (; test;)`
  and `for (;;)`); only a loop with an update stays a `for`. An
  early `return` nested in a branch (`if (c) return [2, value]`) decodes in
  place, since the value-return opcode carries no label semantics. A decode
  that still leaves a jump opcode fails closed and keeps the machine.

### Modernization

- **VarDeclToLetConst** — late by design: every rule that introduces new
  variables must run first. The contract cuts both ways: earlier rules that
  construct declarations must emit the consumed statements' kind (or `var`)
  and let this rule decide mutability — it converts `var` to `let`/`const`
  but never widens an existing `const`, so a hardcoded `const` on a binding
  that is later written ships a runtime `TypeError`. Unpack Phase 2's late
  ESM recovery runs `UnEsm` again after this rule, and its declarations
  (`export var name`, `var name = require(…)`) start as `var`; when the
  module then has a module-level `var`, Phase 2 runs this rule again.
- **ArgRest → UnRestArrayCopy** — hard chain: UnRestArrayCopy detects the
  Babel copy loop for rest params that ArgRest just created. ArgRest is
  `standard+`. Nested arrows read the enclosing function's `arguments`, so
  they are checked and rewritten with the body; nested regular functions and
  class constructors have their own `arguments` and are skipped (a constructor
  is a separate AST node, not a `Function`). A parameter initializer that
  mentions `arguments` blocks the rewrite, and so does any write through
  `arguments[i]` (assignment, update, `delete`, destructuring or loop-head
  target): the rest array is a copy, so the write would stay on `arguments`
  and a write past the end would change only the copy's `length`. The fresh
  rest name is `args`, or
  `args_1`, `args_2`, ... when the body or parameter list already spells that
  identifier anywhere (a declaration or a reference to an outer binding),
  since printed code has no `SyntaxContext` to keep them apart. A reused copy
  binding gets the same check: if another binding shares its name, choose an
  unused suffix and rename only the copy binding and its resolved references
  before removing the loop. This applies to functions and constructors.
  Getters and setters are skipped (a getter takes no parameters and a setter
  exactly one), but functions nested in them are still rewritten.
  ArgRest also recovers Closure Compiler's rest lowering,
  `H.apply(K, arguments)` where `K` is the fixed-parameter count and `H` is
  `$jscomp.getRestArguments` (under the namespace check UnForOf uses) or a
  renamed ADVANCED copy proven by its whole body. It runs after
  UnArgumentSpread has turned `fn.apply(null, $jscomp.arrayFromIterable(xs))`
  into `fn(...xs)` (or `fn(...h(xs))` for a renamed helper), and its helper
  matcher accepts the body both as emitted and after earlier rules split the
  loop head. A top-level `var xs = H.apply(K, arguments)` becomes `...xs`; a
  call elsewhere becomes a fresh `args`, only when it runs at most once per
  invocation (outside loops and nested arrows). A Closure `arrayFromIterable`
  call (named or renamed) around the never-written rest binding is dropped,
  since every accepted helper returns an Array argument unchanged. The
  module-wide `with`/direct-`eval` skip applies to this path.
- **ArrowFunction** — converts a function expression only where positive
  evidence shows its value never reaches `new`, because an arrow has no
  `[[Construct]]` or `prototype` and "never constructed" cannot be decided
  for an arbitrary value. The evidence: an immediately invoked callee
  (through parentheses, a sequence's last expression, `.call`, `.apply`); a
  binding declared once, never written, not exported by its declaration, and
  used only as `f()`, `f.call`, `f.apply`, or `typeof f` (from the
  module-wide binding use index); an inline argument whose same-module callee
  (a literal function, or a function binding declared once and never
  written, that does not read its own `arguments`) uses the matching simple
  parameter only that way, paired up to the first spread; an async function;
  and `builtin_callbacks_not_constructed`. A `with` statement or direct
  `eval` anywhere in the module disables the binding and parameter evidence.
  A binding the resolver placed in a script's top-level scope is shared with
  other scripts and never qualifies; the module counts as a script unless it
  has import/export syntax or a top-level `return` (only a function body,
  such as a module factory's, allows one). A function inside a top-level IIFE keeps its
  function-scope context after a rule unwraps the IIFE, so it still
  qualifies. A `let`/`const` inside a block also qualifies, although a block
  `var` that VarDeclToLetConst (which runs first) made `const` keeps its
  top-level context. Value wrappers that pass a value along unchanged — parentheses,
  a sequence's last expression, conditional and logical branches — are
  followed, and `function () {}.bind(this)` converts in the same positions.
  Everything else, including object property values, returned functions,
  member assignments, and callbacks to other APIs, stays a function. In
  `f.call.apply(…)`, `f` only supplies `Function.prototype.call` and is no
  callee. The rule runs at every level; only the
  `builtin_callbacks_not_constructed` positions need `standard`. Unpack's
  late ESM recovery runs it at the requested level. Raw output's
  normalization, which skips readability rewrites, converts only a top-level
  `(function () { … }).call(…)` factory wrapper, so the wrapped module body
  can still be recovered as ESM. Vue SFC
  recovery restores lowered arrows on its own analysis copy (see
  [vue-decompile.md](vue-decompile.md)).
- **Object-literal function values** — no rule rewrites `key: function () {}`
  to method shorthand. Method shorthand drops `[[Construct]]` and
  `prototype`, construction of a property can happen behind a helper or in
  another module, and the gain is a few characters per property (see
  [the removal learning](learnings/obj-method-shorthand-removal.md)).
- **Function-to-class callability guards** — IIFE return aliases are recorded
  for both variable initializers and later plain assignments, and so are plain
  identifier aliases (`var a = Foo`). A constructor passed through any of these
  to a binding used with `.call`/`.apply` remains an ordinary function until
  that call is consumed by a proven rewrite. A same-file `.call`/`.apply`
  also follows value edges: the last item of a comma sequence, both sides of
  `||`, and the right side of a plain `=` assignment, in an initializer or an
  IIFE return. A Babel legacy-decorator factory reaches its constructor that
  way (`var C = exports.C = Decorator(…) || Fallback`). Exported roots do not
  follow value edges. A parameter of a named function (`function F(p)`, or a
  `var F` bound to a function or arrow) is also an alias of the identifier
  each direct `F(x)` call in the scope passes at its position, so a mixin
  `function M(Base) { return function (_super) { … _super.apply(…) … }(Base); }`
  keeps `M(Model)`'s `Model` a function while that subclass stays lowered.
  Aliased (`var G = F; G(x)`) and cross-module calls are not followed.
  In multi-module unpack, exports another module still
  calls are seeded as required roots from `CallRequiredPlan` (see
  fact-system.md).
- **Constructed class members** — the same `CallabilityIndex` walk records
  members the scope constructs or whose `prototype` it reads (`new C.k`,
  `C.k.prototype`, `instanceof`, `extends`, and the `C.prototype.k` forms),
  closed over the same ordinary and value alias edges. `UnPrototypeClass`
  leaves such a member's assignment after the class; `UnEs6Class` keeps the
  whole wrapper (`class_members_not_constructed` in
  [rewrite-assumptions.md](rewrite-assumptions.md)).
- **ArrowFunction → ArrowReturn** — hard chain. ArrowFunction runs at every
  level: each conversion has positive evidence and checks the function-only
  blockers (`this`, `arguments`, named function expressions, `new.target`,
  direct eval); only the built-in callback positions need `standard`.
  The `this`/`arguments`/`new.target`/direct-eval checks cover parameter
  initializers and destructuring defaults as well as the body; both run in
  the function's own activation.
  The built-in callback positions rest on an assumption, so the rule stays
  out of `minimal`.
- **UnForOf** — `standard+`. TypeScript/Babel/SWC helper recovery is
  conservative: it requires the full emitted cleanup wrapper before removing
  iterator/error temporaries. Closure Compiler is a separate exact producer
  shape: an adjacent `$jscomp.makeIterator(iterable)` assignment plus the
  canonical `.next()` loop. It requires either the unresolved Closure runtime
  namespace or the canonical `var $jscomp = $jscomp || {}` bootstrap, and it
  compares candidate-local uses with the module-wide binding index so it bails
  if the iterator/result bindings escape any enclosing block or the iterator is
  used in the loop body.
  `for await` recovery (`rules/un_for_await.rs`) runs from the same statement
  walk and depends on three earlier rules: `UnRegenerator`/`UnAsyncAwait`
  must have restored `await` in the loop head (the protocol test is
  `!(step = await it.next()).done`), `UnVariableMerging` must have hoisted
  the loop-head declarators into statements, and `UnConditionals` must have
  turned the Terser `a && b && (await c())` close guard into an `if`. A
  protocol loop with no update arrives as `while` (from UnWhileLoop or the
  decoders) and is read as the matching `for`. The
  adapter callee gates the rewrite: Babel/SWC `_asyncIterator`
  (`TranspilerHelperKind::AsyncIterator`), tslib `__asyncValues`
  (`TsHelperKind::AsyncValues`), or esbuild's `__forAwait` matched by shape.
  Dependency-aware helper cleanup (`AsyncFromSyncIterator`, `__knownSymbol`)
  runs before the tslib inline cleanup so the adapter is still declared when
  the reference graph is walked. A lexical element that shares a printed
  name with the iterable is renamed inside the loop (`for (const e of e)`
  would evaluate the iterable in the element's TDZ); this applies to every
  for-of recovery path, not only `for await`.
- **UnUndefinedInit** — needs RemoveVoid; feeds VarDeclToLetConst. It keeps
  `= undefined` on a `var` where the initializer may reset a value: in a loop
  body (every iteration), on a binding declared more than once (another `var`,
  a parameter, a function declaration), after a write earlier in the source,
  and when a hoisted function declaration writes it. VarDeclToLetConst drops
  that initializer when the declaration becomes `let`, and keeps a bare
  loop-body `var` as `var` when a read can see the value an earlier iteration
  assigned (no write on every path before it).
- **UnPrototypeClass** — standard and above; a constructor whose members the
  scope enumerates stays a function (`prototype_methods_not_enumerated`). When
  it converts a constructor, its runner runs VarDeclToLetConst again: that
  rule keeps a `var` a hoisted function declaration before it reads, and a
  class is not hoisted. Runs
  before ArrowFunction so Closure Compiler's
  single-declarator anonymous function initializers remain available for class
  recovery. It also accepts ordinary function declarations. A constructor sharing
  an enclosing function parameter name stays in prototype form: replacing its
  function declaration with a lexical class would make the body invalid. This
  guard applies to the direct function body, not independently nested scopes. Nested candidates
  must have reached `const` through VarDeclToLetConst; module-level Closure
  variables are handled in place. Function-variable candidates with exact-binding
  pre-references (including references captured by earlier closures), multiple
  declarators, or named function expressions are preserved because converting
  them would change binding or recursion semantics. Function-variable candidates
  also stay in prototype form when an unrecognized interstitial call involving
  the constructor may replace its prototype; this call gate is specific to the
  newly supported variable shape and does not change the existing
  function-declaration recovery policy. Independently of constructor kind, an
  retained whole-prototype write (`Foo.prototype = <expr>`) anywhere in the
  scope — before the constructor, between methods, trailing, inside a nested
  function, or inside a recovered constructor/method body — blocks recovery: a
  class would bake the collected methods into its own non-writable `prototype`
  instead of the replacement object. Exact `Object.create` inheritance writes
  consumed by the recovery remain eligible.

### Cleanup and renaming

- **UnWebpackDefineGetters → UnWebpackObjectGetters** — hard chain: the
  second converts the `Object.defineProperties` calls the first produces
  into getter syntax.
- **UnImportRename / UnExportRename** — need UnEsm's import/export
  declarations; both rename via `BindingRenamer`.
- **SmartInline** — needs stable import/export bindings, so it runs after
  the rename rules. It removes alias declarations (`var h = p`) — any rule
  that needs aliases intact must run earlier. Getter functions
  (`const get = () => x`) stay: webpack's `require.n` getters belong to
  UnWebpackInterop, and any other is authored. Generic temp-var inlining is limited to generated-looking
  `const` aliases of proven-frozen local sources whose sole use is in the
  immediately following statement. Existing `let` and long-lived aliases
  remain available for SmartRename to recover use-site names; imports,
  unresolved globals, outer lexicals, dynamic scope, later same-scope writes,
  and any nested/deferred-body write are rejected. Gating: temp-var inlining,
  useState tuple folding, property-destructuring grouping, and builtin/global
  alias inlining (`const E = TypeError` → inline) are `standard` (assumes
  `stable_builtins`); index-based destructuring grouping (`obj[0]`, `obj[1]`
  → array destructuring) is `aggressive`.
- **MergeDeclarationInit** — runs after SmartInline and UnDestructuring so their
  assignment-form temporaries remain available. Adjacent top-level anonymous
  class assignments can merge when class creation has no user-code execution
  and the class does not reference the outer binding. This exposes an immutable
  initializer for UnExportRename2 without relaxing export write guards.
  After all statement-list and
  narrow top-level merges, it performs one module-wide resolved-write pass and
  promotes only the merged `let` bindings with no remaining direct write or
  relevant direct-eval source. The batched pass closes the ordering gap after
  `VarDeclToLetConst` without rerunning that broader rule or scanning once per
  binding; modules with no merged `let` skip the recheck. Its runner then runs
  ClassExpressionToDeclaration again, since a merged `const C = class { … }`
  appears only after that rule's own slot.
- **SmartRename** — after SmartInline (aliases removed, names stabilized).
  Candidate consumer of source-map-recovered names. Unpack's late ESM
  recovery runs it at `standard` and above, like the registry.
- **ImportSourceRename** — names a still-generated default or namespace
  import local, or a stable `x = require("<string>")` alias that UnEsm left
  (module scope or nested), after its source (`./module-221.js` →
  `module221`). A source
  path is the weakest naming evidence, so the rule runs after every pass that
  can name an import binding: the value-position renames of SmartRename and
  SmartRename2, UnImportRename2, UnExportRename2, and the JSX passes. No
  later rule renames these bindings or rewrites the `require` declarators.
  A rename frees the old short name, which an earlier UnExportRename or
  UnImportRename pass may have been blocked from taking, so when the rule
  renames anything it runs UnExportRename (leaving the bindings it just
  named alone) and then UnImportRename, limited to `_N` suffix aliases so a
  readable local a rename pass chose is not replaced by a short imported
  name, once more on the module. Unpack
  runs it on each finished Phase 2 module instead of in the rule range (the
  gate skips it under `UnpackPhase2` and `UnpackLatePrediction`): after the
  late ESM recovery and its `SmartRename` pass, source-map names, and the
  recovered-filename remap, so a provider that got its original filename
  back names the import, not its provisional `module-<id>`. Gated at
  `standard` like SmartRename. In a single-file decompile a source-map
  rename (`-m`) runs after the pipeline and overrides its names.
- **UnEsbuildKeepNames** — drops an esbuild `keepNames` wrapper
  (`__name(value, "x")`, `static { __name(this, "x") }`) only when the
  string equals the name the language gives the value without it, read
  from the binding's final name. It therefore runs after every pass that
  renames a binding (SmartRename2, UnExportRename2, ImportSourceRename); a
  string the final name does not match keeps the wrapper and the original
  name. Unpack skips it in the rule range and runs it on each finished
  Phase 2 module, after the late ESM recovery's SmartRename and
  UnExportRename passes and source-map names; a single-file decompile with
  `-m` runs it again after source-map names. Every level: it changes no
  observable `name`.
- **UnReturn** — removes tail `return undefined`; runs before the final
  UnConditionals pass, which can simplify patterns this exposes.

## Experiment log (2026-04-15, distilled)

Five pipeline-reordering experiments, each run against the full unit suite;
the most promising also ran against the real-world fixture corpus.
**Current-state note:** the live registry now runs UnEsm before UnAsyncAwait
and UnWebpackInterop2, with late interop cleanup after UnEsm. Read these as
evidence about fragile shapes, not as the current edge set.

1. **UnEsm → Stage 2 (after UnAssignmentMerging):** 1 unit failure
   (`webpack_default_getter_collapses_to_import`) — the webpack interop
   getter survives without UnWebpackInterop pass 1. Core `require()` →
   `import` conversion itself worked. Confirmed the interop/assignment
   edges in the table above.
2. **Disable both UnWebpackInterop passes:** same single failure, zero
   snapshot regressions — the dependency is narrow (getter-wrapped default
   access only), hence *confirmed soft*.
3. **TS async helper cleanup → Stage 2:** early cleanup stripped
   `__esModule` patterns before UnEsm could use them. Cleanup must stay
   after UnEsm.
4. **UnCurlyBraces → end of Stage 1:** wrapping arrow bodies into blocks
   made interop getters unrecognizable to `match_interop_cond`. Would be
   safe if the matchers in `un_webpack_interop.rs` handled
   `() => { return cond ? x.default : x; }` — the single change that would
   unlock the most pipeline flexibility.
5. **UnEsm → end of Stage 4:** all unit tests passed but one fixture file
   regressed: an interop wrapper leaked (UnWebpackInterop2 had not run),
   which broke UnJsx detection and degraded SmartRename output.
   **Superseded:** it proved interop wrappers exposed after async
   restoration materially affect output quality — not that UnWebpackInterop2
   must precede UnEsm. The current registry handles this with late interop
   passes.

**Sentinel test:** `webpack_default_getter_collapses_to_import` caught real
issues in 4 of 5 experiments. Treat it as the canary for pipeline-ordering
changes.

## Open questions and ideas

1. **Block-body-aware interop matching** — make `match_interop_cond` in
   `un_webpack_interop.rs` handle
   `() => { return mod && mod.__esModule ? mod.default : mod; }`. Unlocks
   moving UnCurlyBraces to Stage 1 and may simplify getter detection.
2. **Cross-module receiver proof for UnArgumentSpread** — a fact proving
   "binding X is a direct import, not a namespace" would make the receiver
   of `obj.fn.apply(void 0, args)` → `fn(...args)` safe to drop; the
   argument list still needs its own proof at `standard`.
3. **Source-map names for SmartRename** — feed recovered original names into
   rename decisions.
4. **SmartInline / SmartRename validation** — the late pipeline has complex
   interactions that have not had the same experimental treatment as the
   UnEsm neighborhood.
