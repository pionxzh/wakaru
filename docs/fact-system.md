# Cross-Module Fact System

See also: [Architecture](architecture.md) for the pipeline overview,
[Unpacking](unpacking.md) for detector and extraction boundaries,
[Rule dependency inventory](rule-dependency-inventory.md) for where fact-reading
rules fit in the pipeline.

## What it is

A barrier-and-read mechanism that lets Phase 2 rules read provider shape from
**other** modules in the same bundle. Most facts describe normalized ESM
imports/exports. Deliberately narrow pre-`UnEsm` facts preserve CommonJS
provider shape that `UnEsm` would otherwise erase: the proven identity and
statically declared properties of an object assigned directly to
`module.exports`, and whether the module marks itself `__esModule`; on the
consumer side, one record per `require()` call (its form, interop, and
uses). For object defaults, the identity proof is independent of
the property list: an empty list may describe a proven empty object rather
than an unknown value.

## Why it's simpler than the original proposal

The original design imagined rules writing per-module "observations" into
shared state, merging them at a barrier, and reading back immutable facts.
We do not need that. After `UnEsm` runs, ESM `import`/`export` declarations are
already a normalized, AST-level representation of module shape. That AST *is*
the fact. The exceptions are syntactic facts collected from the resolved input
before the rule range reaches `UnEsm`, such as whether raw `module.exports`
receives an object literal (or a stable local alias to one). `UnEsm` otherwise
erases the important distinction between that CommonJS value and ESM named
exports. All collectors
remain pure functions of one module — no rule-written observations and no
merge step.

## Shape

Multi-module unpack runs in two parallel phases with a barrier between them
(`crates/core/src/driver/unpack/phases.rs`). Phase 1 is itself split right
before `UnEsm`, so every module reaches `UnEsm` before any runs it
(barrier 0), and `UnEsm` can read a plan built from all modules:

```
Phase 1a (per module, parallel):
    obtain resolved AST (prepared detector AST, or parse → resolver)
    normalize exact detector-proven webpack runtime branches
    collect raw CommonJS provider facts (default object, exports shape)
    collect require edges: form and interop, keyed by call span
    rule range up to, not including, UnEsm
    add each edge's uses, on the AST UnEsm will see
    collect the interop helpers the module exports, on the same AST
    note whether the module is a CommonJS passthrough, on the same AST

──── barrier 0: InterfacePlan built from every module's require edges
     and helper exports ────

Phase 1b (per module, parallel):
    UnEsm, reading the plan; it first retargets each require of a CommonJS
      passthrough, reads whole-value members through the default import,
      and records the import tags
    clone barrier AST → recover webpack factory IIFE ESM shapes
    unless UnEsm left a settled ES module (no CommonJS the recovery converts):
      collect transpiler-helper facts on that clone   ← in parallel with the range
      clone barrier AST → Phase 2's rule range and cleanup, without facts
        → recover webpack factory IIFE ESM shapes     ← predicts Phase 2's format
    collect the other facts on the last clone         ← pure AST → facts
    retarget the require edges of passthroughs as UnEsm did
    collect_import_call_edges(&barrier_ast)           ← imports still under [[Call]]
    collect constructed-member suffixes(&barrier_ast) ← names only, same AST
    retain original barrier AST + Globals + unresolved mark + import tags
      (+ the AST the rule range left, for a module with no imports)

──── barrier: ModuleFactsMap assembled from all modules;
     CallRequiredPlan built;
     constructed-member suffixes unioned (not stored on ModuleFacts) ────

Phase 2 (per module, parallel; the late ESM recovery and the source-map
path's rerun through UnEsm read the same plan):
    resume retained barrier AST
    run_provider_namespace_repair(&mut module, facts) ← proven ESM namespace edges
    run_cross_module_lowered_dynamic_imports(...)    ← helper export facts
    run_cross_module_webpack_lazy_imports(...)       ← provider facts
    run_cross_module_interop_imports(...)            ← helper export facts
    import_unproven_helper_requires(...)             ← provider facts
    run_cross_module_ts_spread_helpers(...)          ← raw TS helper facts
    run_namespace_decomposition(&mut module, facts)  ← reads cross-module facts
    downgrade_unused_synthetic_imports(&mut module)  ← preserve require effects
    registry rule range resuming after UnEsm, through UnReturn
      (UnEs6Class / UnPrototypeClass read this module's CallRequiredPlan pins;
      the helper rules read provider helper facts; Phase 1b's run is adopted
      when the passes above left the AST as it was and the range reads no
      facts for the module)
    SimplifySequence, UnAssignmentMerging, late ESM recovery
    targeted late cleanup
    run_kept_require_default_reads(...)              ← a kept require of a provider now ESM
```

For a module `UnEsm` left CommonJS, in whole or in part, Phase 1b predicts
the format and exports Phase 2 reaches by running, on a clone, the steps
Phase 2 runs before its late ESM recovery that need no other module: the rule range after `UnEsm` through
`UnReturn` and the syntax cleanup (`run_rules_before_late_recovery`, shared
by both phases). Those rules can expose a shape the late recovery converts:
`UnVariableMerging` hoists `for (var r = require("./x"), …)` out of the loop
head, and `UnEnum` expands a TypeScript enum IIFE whose argument assigns the
export. Without them, the facts said CommonJS for a module Phase 2 turned
into ESM, and its consumers kept a bare `require` of it or a default import
it does not have. The transpiler-helper facts still come from a clone that
runs only the late recovery: the rule range rewrites helper bodies
(`UnConditionals`, `ArrowFunction`, DCE) into shapes the helper detectors do
not match. An ES module that reads no free `module` or `exports` after
`UnEsm`, and uses the free `require` only with a numeric module id (a
module outside the bundle, `require(123)`) or as webpack's namespace-object
helpers on a local object (`require.r(ns)`, `require.d(ns, …)`, which module
concatenation emits; both wild-observed), is settled
(`is_settled_es_module`). `UnEsm` makes imports from string specifiers
only, reads those helpers as exports only on `exports`, and no rule turns a
number into a string or a local into `exports`, so the late recovery has
nothing to convert in such a module. Its facts come from that recovery
alone and it skips the extra rule range. A converted webpack harmony module
is the usual case. A
module that has imports but still assigns `exports` takes the range too:
after the range, the late recovery can still turn those assignments into
export declarations (wild-observed), and its consumers' imports follow the
export names.

The two clones of an unsettled module run in parallel: the recovery for the
helper facts on another worker, the rule range on the current one. For a
module with no imports at the barrier, Phase 1b also keeps the AST the rule
range left, and Phase 2 adopts it instead of running the range again when
its cross-module passes left the barrier AST unchanged and the range reads
no facts for the module (`range_ignores_facts`): no import source of the
module names a module with transpiler-helper facts, no string call argument
(a `require("…")` among them) names one whose default export is an
`asyncToGenerator` helper, and `CallRequiredPlan` pins none of its exports.
Every other helper fact is read through an import binding only
(`UnRegenerator` alone follows a `require`), so a module that stays CommonJS
may require any other helper. The range reads
other modules only through those, and no rule in it reads the pipeline
mode, so its run with the facts equals the prediction's run without them. A
module with imports is not kept: the provider repairs usually rewrite its
imports, and the kept AST would only add to peak memory.

The prediction differs from Phase 2 where Phase 2 reads other modules:
the cross-module passes before the range, and the rules in the range that
read facts (cross-module helper calls, `CallRequiredPlan` pins). For a
module still CommonJS at the barrier, the cross-module passes take only
the requires of webpack lazy loads (`LaterUnpackStages::LazyLoads`, which
the prediction's `UnEsm` already leaves out); the other passes need an
import binding such a module lacks.

Each phase, Phase 1a and 1b included, hands modules to the Rayon pool largest-first by source length
(`driver/unpack/schedule.rs`). Per-module cost is heavily skewed, and Rayon's
default range splitting can leave the largest module to start after most
workers have gone idle, so it becomes the critical path of the phase.
Dispatching in descending size order is the longest-processing-time-first
heuristic; results are placed back in input order, so output never depends on
scheduling.

The normal no-source-map path runs the through-`UnEsm` range once. The retained
AST crosses the barrier together with the exact `Globals` and unresolved mark
that produced its `SyntaxContext`s, so downstream ctxt-sensitive rules keep a
continuous binding identity. Webpack5 and Browserify-family detectors can enter
Phase 1 with a resolved AST produced by detector normalization, avoiding an
emit → parse → resolver round trip. Source-map mode materializes that private
AST sidecar and follows the parser path because emitted mappings need
parser-owned module coordinates.

A structurally identified webpack factory whose reused `module`, `exports`, or
loader parameter cannot be localized safely, or whose rename would capture a
free reference, is deliberately absent from this fact system. Phase 1 inserts
empty facts and a stable `webpack_factory_recovery_failed` diagnostic; Phase 2
returns the raw extracted body without parsing or transforming it. Its ID,
numeric or string, is also excluded from synthesized module-edge maps, so
neither that opaque provider nor its consumers can create a false cross-module
fact. A consumer's output is the one it would have if the provider were absent
from the table, even when a named ID is also a valid relative path to the
opaque file. The missing import report makes dead-module elimination
conservatively retain the graph.

## Facts

`crates/core/src/facts.rs`:

- `ImportFact { local, source, kind: Default | Namespace | Named(imported) }`
- `ExportFact { exported, local, kind: Default | Named }`
- `HelperExportFact { exported, local, kind }`
- `ReexportFact { exported, imported, source }` — `export { A as B } from`
- `ImportCallEdge { source, imported, consumed_by_exports }`
- `ModuleFacts { imports, exports, helper_exports,
  commonjs_default_object,
  require_returns_exports_object, input_is_es_module, commonjs_value_is_default,
  replaces_module_exports,
  marks_es_module, require_edges, has_export_all, export_star_sources, reexports, import_call_edges,
  default_object_ident_properties, ts_helper_exports,
  ts_helper_namespace_factory_exports, receiver_observing_exports,
  stays_commonjs, exports_nothing }`
- `ModuleFactsMap` — keyed by normalized module specifier
  (handles `./foo`, `foo`, `foo.js` variants). A relative specifier that
  matches no key as written is looked up again without its URL query and
  fragment (`./foo.js?v=1`), unless a query parameter has no value
  (`./foo.js?raw` asks for the file's text, not its module); the interface
  plan's require edges match only as written, since a query on a `require`
  belongs to a bundler's loader

After Phase 1 collects every module's facts,
`ModuleFactsMap::propagate_relayed_helper_exports` carries helper facts
through modules that only relay a helper: `export { h } from "./p"`, or a
named import of `h` exported again. The relay exports the provider's own
binding, so it is the same helper. A shared chunk that the scope-hoist split
breaks into modules keeps its public file as such a relay, and consumers
still import the helpers from that file. The pass runs to a fixpoint, so a
chain of relays resolves.

Extraction (`collect_module_facts`) reads the post-Stage-2 AST. Before Stage 2,
`collect_commonjs_default_object` records only direct unresolved
`module.exports = {...}` assignments and stable top-level object aliases. Its
`Option<CommonJsDefaultObjectFact>` distinguishes an unknown value from a
proven object whose declared-property list is empty. Multiple whole-value
assignments, reassigned aliases, non-object values, nested callbacks, and
`exports.default` fail closed. Computed keys and spreads are omitted from the
declared-property list without weakening the proven object identity. The
collector does not mutate the AST or shared state.

`collect_require_returns_exports_object` records that nothing in the module can
replace `module.exports`, so requiring it returns its `exports` object: it has
no direct eval, and its only unresolved `module` references read
`module.exports` (`Object.defineProperty(module.exports, …)`,
`module.exports.x = v`). The `module` argument of a Cocos registration
frame does not count (`cocos_registration_frame` in
[rewrite-assumptions.md](rewrite-assumptions.md)). `UnEsm` turns both `exports.default = v` and
`module.exports = v` into a default export; only the first is one property
of the required value, which a consumer's whole `require` reads as the
namespace. `input_is_es_module` records the same for a module the input
wrote as ESM: it has an import or export declaration before any rule, no
free `module` or `exports`, and is not a webpack factory whose only
declaration is the `export default` a CommonJS runtime normalizer wrote
(`commonjs_value_is_default`). `require`
of it returns its namespace, where `default` is one property among the
others.

`collect_commonjs_value_is_default` records the other case: the module
assigns `module.exports` exactly once, in a position that runs on every
evaluation of its body (a top-level statement, sequence element, or `var`
initializer), and uses `module` only as `module.exports` and to read its
other fields by name (`module.id`). Its CommonJS value is then that
assignment's value, which becomes the default export. The
unpack driver also sets it for a webpack factory whose only ESM declaration
is the `export default` a CommonJS runtime normalizer wrote, and, through
`collect_default_object_tail`, for a module that ends in Next's
default-object tail (`module.exports = exports.default` when the default is a
function or an object, `default_object_tail_value` in
[rewrite-assumptions.md](rewrite-assumptions.md)). A consumer that
stays CommonJS keeps `require` of it, which returns the ES module's
namespace, so `run_kept_require_default_reads` reads `.default` where the
value was read. `collect_replaces_module_exports` records any assignment of
`module.exports`, for the warning when that pass cannot tell what the value
was.

The Phase 2 passes do not combine these booleans themselves:
`ProviderInterface::of` (`crates/core/src/provider_interface.rs`) derives,
from one provider's facts alone, what `require` of it returned
(`RequiredValue`: a module that stays CommonJS, `module.exports = v` alone or
beside named exports, a module marked `__esModule`, a value replaced another
way, or the `exports` object), which import reads that value, and whether
a namespace import holds what a default import meant. The consumer's side
is the module's own require edges (`require_edges`, below), which each pass
queries.

`RequireEdges::uses_whole_value` is the consumer half. It holds for a source
the module uses as the plain required value: every `require("src")` call is
a top-level `var x = require("src")`, and no call or binding of it is tested
for `__esModule` or passed to `require.n` or an interop helper. The helper
stage and `UnWebpackInterop` later replace an interop default
(`() => x && x.__esModule ? x.default : x`) with the plain binding, and
`UnEsm` merges every binding of one source into one default import, so after
Phase 1 the two meanings can no longer be told apart.

webpack's default getter is the one interop whose reads are kept apart. A
harmony consumer of a module webpack could not prove ESM declares
`var d = require.n(x)` (the extractors spell it as the arrow above) and
reads the default import as `d()` or `d.a`, and each named import as a
member of `x`. The input pass records the span of each getter read
(`RequireEdge::default_getter_reads`), and `UnWebpackInterop` gives the `x`
it puts there that span. `RequireEdges::default_getter_reads` returns them
for a source whose every call is such a declarator with no other interop or
`__esModule` read. After the fact barrier, `run_default_getter_repair`
(`provider_namespace_repair.rs`) reads them as `x.default` when the provider
marked itself `__esModule` and never replaced `module.exports`, which is
what `.n` returned for it: the default import stays for a provider that
stays CommonJS, and the namespace import replaces it for one whose namespace
is its exports. A module that stays CommonJS keeps `var x = require("./p")`,
and `run_kept_require_default_reads` (`kept_require.rs`) reads the same
reads as `x.default`. A getter nothing reads is
removed in the rule range, so its own `__esModule` and `.default` reads do
not count as uses.

`RequireEdges::reads_through_interop` is the opposite: the required value of
the source, or its top-level binding, goes to `require.n` or an interop
helper or has its `__esModule` read. Unpack reads it only for the
`commonjs_require_of_esm` warning: a module that stays CommonJS and read a
marked provider through an interop now meets its namespace, which carries
the marker only when the provider has a default export, and only while the
interop is still there to test it.

A wildcard interop helper is the exception that needs the provider's
`__esModule` marker. It returns a marked provider unchanged, so the binding is
the whole required value; for an unmarked provider it builds a copy whose
`default` is the whole `exports` object. `collect_marks_es_module` records the
provider half: a top-level `__esModule` marker (`Object.defineProperty`,
assignment, or webpack's `require.r(exports)`), read before `UnEsm` removes
it. The marker matcher is the one `UnEsmoduleFlag` uses, and it does not check
the descriptor's value. The marker also counts as an element of a top-level
sequence statement, where a minifier joins it with the statements after it.
`RequireEdges::uses_only_wildcard_interop` is the consumer half: every
`require("src")` call in the module is the argument of a top-level
`var x = wildcard(require("src"))`, with the helper declared or inlined at
the call site (a minifier inlines a single-use helper). Other positions, such
as a wildcard inside a lowered `import()`, do not count.

`require_edges` (`crates/core/src/require_edges.rs`) records each
`require("src")` call of the module as one edge, keyed by the call's span:
the form it is written in (a declarator, a destructure, a member read, an
interop helper argument, a bare statement, or inline), whether it sits in a
top-level statement, the interop around the call or its top-level binding,
and whether `__esModule` is read on it. These are read on the input, before
the rule range erases the interop. Phase 1a then adds how the
value is used on the AST `UnEsm` sees: static member reads, receiver-sensitive
member calls, member writes (assignment, update, `delete`, or the target of
`Object.assign` / `Object.defineProperty`), and escape. A call whose span is
dummy or shared with another call keeps what the input pass read but gets no
key and no uses. A detector that builds the module AST itself gives each
`require()` it translates the span of the input call it replaces (the
Turbopack translator does); what stays dummy is a call with no input call
behind it, such as the requires in Turbopack's synthesized facade and loader
modules. The webpack extractors inline `require.n(require(x))`
(`RequireNRewriter`) by cloning the inner call, so the clones share one span
and get no key. The esbuild unpacker lowers some `var x =
__toESM(require_x())` declarations to `import * as x from "./x.js"` itself
and marks the module it imports (`UnpackedModule::to_esm_namespace_imports`);
each namespace import of such a module is one edge too, keyed by the
import's span, read as the top-level wildcard interop declarator it stands
for, with the binding's uses.

What crosses barrier 0 is the plan (`InterfacePlan`,
`crates/core/src/interface_plan.rs`), built from each module's require edges
and whether requiring the module returned a writable CommonJS `exports`
object (it has no import or export declaration and is not a webpack harmony
module). A provider that some edge writes to is kept CommonJS: `UnEsm`, in
Phase 1b, in the late ESM recovery, and in the source-map path's rerun, leaves
the module as it is. An ES module has no `exports` object, so this is the only
format in which the consumer's write lands. An edge counts as a write for a
member assignment, update, or `delete` on the value, the target of an
`Object` method that writes, or the value passed to a function of the same
module that writes that parameter. A module that assigns
`module.exports` another module's required value writes that value when it
writes `module.exports.x` or a binding of the assignment,
`var t = module.exports = require("x"); t.x = …` (with a conditional,
`if (c) module.exports = require("a"); else module.exports = require("b")`,
every such value counts). A write through a module whose `module.exports`
may be another module's required value (`exports_from_requires`, read at
the end of Phase 1a: a CommonJS passthrough, a module whose body is
directives and one `module.exports = require("x")` (`passthrough_source`),
or a conditional one) counts on every module of the input that chain
reaches too: requiring it may return that module's value. The use collector follows such a call one
level, when the call reaches the function directly (a function literal, or a
binding declared once and never written, in a module without `with` or
direct eval) and the function does not read `arguments`. TypeScript's
guarded helper `this && this.__name || F`, declared or called where `this`
is the module's own, reaches its fallback `F` (both branches of
`c ? F1 : F2`), and writes when either branch does
([`typescript_helper_guard`](rewrite-assumptions.md#typescript_helper_guard)).
Interop and re-export helpers, read-only builtins (`Object.keys`,
`Object.prototype.hasOwnProperty.call` and the other `Object.prototype`
methods that only read their receiver), and functions that only read the
parameter do not count. A callee in another module, or one the collector
cannot identify, does not count either.
A write to a member of the `default` an interop helper gave the value
(`var x = interop(require(p)); x.default.name = …`, an update, or a
`delete`; `RequireUses::default_member_write`) counts on a provider that
never names `__esModule` (`collect_never_names_es_module`, read on the
input), whose interop `default` is its `exports` object. On a marked
provider it writes the provider's own `default` export, and on a
whole-value provider (below) the `v` of its `export default v`, so it does
not count there.

One written provider may still become ESM: one whose only export, read on
the input before any rule, is a single top-level `module.exports = v` (no
other `module.exports` member, no reference to the free `exports`, no
`__esModule` marker; `exports_only_whole_value`), when every write lands on
`v` itself. A `v` rooted at a `require` call (`require(s)`, a member chain
on it, or an identifier callee's first argument such as
`interopDefault(require(s))`) does not count: `UnEsm` makes a re-export or
an import of `s` from it, not `export default v`. Neither does esbuild's
`module.exports = __toCommonJS(ns)`, which `UnEsm` lowers to the names of
`ns` (its `default` getter included); Phase 1a asks the lowering itself on
the AST `UnEsm` will see (`lowers_to_commonjs_namespace`). A write lands on `v` when its consumer is CommonJS in the input
(an ES module or webpack harmony consumer writes through a namespace
import), reads the value with no interop helper and no `__esModule` test,
and names neither `default` nor `__esModule` (a member, a literal key of an
`Object` or `Reflect` method, or such a write by a same-module function;
`RequireUses::interop_key_write`). `UnEsm` then writes `export default v`.
A consumer that becomes ESM writes through its default import, which holds
`v`, and one that stays CommonJS reads `require(p).default` after the
barrier (`run_kept_require_default_reads`), the same `v`. The decision reads
only what both sides show before `UnEsm`, never the format a consumer ends
up in. Such a provider still counts as written, so its helpers are dropped.
When `UnEsm` leaves it CommonJS for another reason (a kept `require`), the
fact recovery and the Phase 2 late ESM recovery keep it CommonJS too
(`keep_commonjs` in `RulePipelineOptions`). The facts would predict the
conversion (Phase 1b, [Shape](#shape)), but a module only the late recovery
converts gets its own imports from that late `UnEsm`, after the provider
repairs ran, and the prediction runs without the other modules' facts: a
written provider whose format still moved away from it would take writes on
its namespace.

The plan also lists, for each consumer, the sources that resolve to another
module whose required value is the `v` of its one `module.exports = v`,
written or not (`whole_value_sources`). That fact (`required_whole_value`,
read on the input with the same `__toCommonJS` check) is wider than
`exports_only_whole_value`, which still alone decides the written providers
above. The module assigns `module.exports` once at the top level and uses
`module` only as `module.exports`; `v` is not rooted at `module.exports`,
and is rooted at a `require` call only as a member chain on the call
(`module.exports = require(s).x`, not a passthrough or a member of an
interop call around it): requiring the module returns that member, which
its default import holds whether `UnEsm` keeps the assignment CommonJS or
exports it as the default, so no fixpoint over `s` is needed. Every other `module.exports` may be read (a member, a
method call, the bare value) but is never written, updated, deleted, or
passed to a call, where `Object.defineProperty` may define a name `UnEsm`
then exports apart from the default. Two writes are allowed, each in a
top-level statement after the assignment. `module.exports.name = e`
(`name` neither `default` nor `__esModule`) adds a name, which `UnEsm`
exports by name and also writes on a binding of the default
(`export const name = _default.name = e`, or `_default.name = t` and an
export of `t` when `t` is a binding declared once and never written;
`rules/un_esm/default_self_reads.rs`). `module.exports.default = e`, as a
statement of its own in a module with no `__esModule` mark, is a plain
property of `v`: `UnEsm` keeps `v` the default export and writes
`_default.default = e` on its binding, so `require(p).default` reads that
member through the default import like any other name, while an interop
helper's `.default` still reads the default import itself. With a mark,
`UnEsm` makes the write the default export, so the provider is not listed.
The plan lists the added names with the source; a read of
one keeps the named import, and so does an object pattern that reads one,
has a rest element, or has a computed key. The free `exports` appears only in
`__esModule` marks on it: they mark the object the assignment orphans, not
`v`. A direct eval is trusted not to touch `module` or `exports`.
`require(p)` of such a provider returns `v`, and its ES form is
`export default v`, so `UnEsm` reads a member of it through one binding of
the value before it classifies the requires
(`rules/un_esm/whole_value_members.rs`): `var x = require(p).name` (a
static member chain), an object pattern
destructuring `require(p)` (defaults and rest included), a direct argument
of a top-level call, and the right side of a top-level assignment
(`exports.x = require(p).y`) become `var _p = require(p)` before the
statement and a read of `_p` in place, and `_p` becomes the default import.
The member is read where the input read it; only the provider's evaluation
moves, as for every require that becomes an import. This is the CommonJS
read whether or not `v` has the member, and whether the provider ends ESM
or stays CommonJS, where its default import is its `module.exports`. A
`.default` read is such a member too (the value is unmarked, so CommonJS
read `v.default`); those reads are taken before `UnEsm` unwraps interop
helpers, since an unwrapped `interop(require(p)).default` has the same
shape and reads the default import itself. The
binding is an earlier `var L = require(p)` declared once and never written,
or a fresh one named after the specifier's file stem, else `_` and the
first read's local (`_x` for `var x = require(p).name`) or member,
avoiding every name of the module and the names a direct
eval mentions. A direct eval of unknown code in the consumer does not stop
the rewrite (`UnEsm` makes its requires imports anyway) but skips the stem,
a likelier name for that code to read. A self-require is not a whole-value
source, and a
read in a function or a condition keeps its `require`. Single-file decompile and `--raw` have no
plan.

The same list holds, with no names, each module that assigns the whole
`module.exports` where `UnEsm` cannot convert it: in a top-level branch,
loop, `switch`, or `try`, a top-level conditional or logical expression
statement, or a function body (`keeps_whole_value_commonjs`, read on the
AST `UnEsm` sees; its doc comment lists the shapes left out). The plan also
marks each one kept (`keeps_commonjs`), as it does each provider whose
`require.t(x, 2)` namespace object a consumer still holds when `UnEsm`
starts (`webpack_namespace_object_source_semantics` in
rewrite-assumptions.md), so every `UnEsm` run that reads the
plan, the late recoveries included, keeps it CommonJS even after a later
pass moves the assignment out of its function. `require(p)` then returns
its `module.exports`, which the default import holds, and every name is
read through it.

The plan also names, for each consumer, the module at the end of every
CommonJS passthrough chain it requires (`passthrough_sources`): requiring
the passthrough returns what requiring that module returns, the same
object. Each `UnEsm` run that reads the plan first rewrites the consumer's
literal `require("./pass")` to that module's specifier
(`rewrite_passthrough_requires`), anywhere in the module, keeping the call
and its span, so the edge key and the import tags still name the call. A
chain is followed with a seen-set; one that meets itself again, or that
ends at the consumer itself, is left alone, and a passthrough's own
`require` is never rewritten, so the passthrough stays CommonJS. A
module of the input gets a relative specifier from the consumer; a bare or
`node:` source outside the input keeps the string the last passthrough
wrote (`"fs"`, `"node:crypto"`); a relative source that names no module of
the input is not followed. The whole-value and helper sources above are
read on the module at the end of the chain and listed under the rewritten
specifier, and Phase 1b rewrites the sources of the consumer's require
edges (and of the callees its values reach) the same way, keeping the
source the input wrote as `via`, before the edges cross the fact barrier.

A top-level
`var h = require("src").name` that no statement writes makes `h(x)` a call
of that module's `name` export, read from the same bindings `UnEsm` trusts
for a bundled helper (`top_level_required_bindings`). After the fact
barrier, a consumer that passes a provider now read through its namespace to
such a callee gets the `commonjs_exports_escape` warning (a callee the plan
proves is an interop helper export of its module is exempt). Sources resolve
to modules as `ModuleFactsMap::get_from` resolves them. A harmony provider is
left alone: its exports are getters the runtime defined.

The plan also carries the interop helpers each module exports
(`ProviderHelpers`, `crates/core/src/provider_helpers.rs`), read at the end
of Phase 1a on the AST `UnEsm` will see. A bundle can carry tslib,
`@babel/runtime`, or `@swc/helpers` as its own module, and a consumer then
reaches the helper through `require("./m.js")`, whose name proves nothing.
An export is a helper when the export storage analysis maps its name to a
function the module declares once and never writes (a getter, a mirrored
binding, or a property written once, a function literal included), and that
function has the body of a default or wildcard interop helper
(`classify_interop_helper_function`). The analysis runs without the
module's top-level `__esModule` markers, as `UnEsm` removes them, so
`require.r(exports)` does not fail its module gate. A module whose single
`module.exports = v` statement is its CommonJS value exports `v` itself, and
the Babel runtime shim's `module.exports.default = module.exports` adds a
`default` member when it is the only write of that property. `@babel/runtime`'s
versioned `interopRequireWildcard` replaces `module.exports` and its own
binding with a copy of itself on its first call; that module is proven only
when the copy has the helper's kind, the function's setup before the call
has no effect outside it, and the binding has no other write, so the value
a consumer reads is a helper of that kind before and after the first call
(`SelfReplacement`). A written
provider's helpers are dropped. Each `UnEsm` run that reads the plan adds the
helpers of the sources its module requires to its `LocalHelperContext`
(`with_bundled_helpers`): `ns.name(…)` through a never-assigned top-level
`ns = require("./m.js")`, the inlined `require("./m.js").name(…)`, and, for
a provider that is the helper, the binding of `require("./m.js")` or its
`.default`. `UnEsm` then unwraps those calls as it does for a local or
`tslib` helper, so a getter that re-exports through a bundled tslib's
`__importDefault` becomes `export { default } from`. The rules before
`UnEsm` ran before the barrier and do not see these helpers.

The passes after the barrier recognize an import synthesized from a require
by the import tags (`ImportTags`), not by a dummy span: when `UnEsm` turns a
`require()` into an import, it records each specifier's local binding,
after its own collision renames, with the key of the call it came from. A
specifier the input wrote that `UnEsm` merged into such an import is
recorded as merged, and the passes treat it as synthesized, as they did when
they read the dummy span. Another conversion `UnEsm` runs (an interop or
getter helper turning `var x = helper(require("./p"))` into an import) is
tagged by its declarator, and so is the cross-module interop import pass.
The binding `UnEsm` makes for whole-value member reads is tagged with the
key of every call it replaced.
The tags cross the barrier with the retained AST; the source-map path's
second run of the range records its own. Imports
`import_unproven_helper_requires` creates are not tagged: each binds a
value the pass reads at once, as a helper argument, which neither the
cleanup of unused synthesized bindings nor namespace decomposition acts
on.

Normal processing also restores webpack's runtime-created `module.exports = {}`
when structural webpack detection proves that a normalized extracted factory
body is empty. A non-empty factory gets the same restoration only when it has a
literal local self-require, cannot observe the original wrapper-created object
through unresolved `module` / `exports`, and contains no function-level
`this`, `arguments`, `new.target`, module syntax, or direct eval. The synthetic
assignment is inserted after the directive prologue and passes through the
ordinary `UnEsm` path, giving both the self edge and downstream consumers a
real default export. All other non-empty factories remain fail closed, and
`--raw` keeps detector output unchanged.

The same detector-owned boundary permits a normal-only webpack runtime
normalizer for two exact inner-UMD expressions whose CommonJS branch is
provable only because webpack initializes every factory's `module.exports`.
It selects a truthy `module.exports` arm, or recovers an undefined-guarded
`factory.apply(exports, [])` assignment only when the immediate factory returns
a stable, non-reassigned function binding. The module shell must be exact,
exactly one rewrite must match, and no unresolved CommonJS runtime references
may remain. Synthetic children from recursive splitting do not inherit the
proof; `--raw` remains detector passthrough.

For a module consisting solely of a synchronous IIFE called with `exports`,
normal processing also restores the runtime-created object, passes it to the
original IIFE, and exports that same mutable object as the CommonJS default.
The argument must be the entire free CommonJS runtime surface: any other
`module`, `exports`, or `require` reference, direct eval, or `with` blocks this
recovery. The IIFE body and its object aliases stay intact; no named exports
are guessed. Async/generator calls, spread or extra arguments, and conditional
or deferred calls are excluded. This uses the same detector-owned boundary and
does not change raw extraction.

That boundary also restores two exact CSS-loader runtime values without
attempting CSS source recovery. A three- or four-field CSS list tuple whose
first item is free `module.id` receives the numeric value preserved from its
actual webpack container key; legacy `module.i` is accepted only when the
detector also proves a Webpack 4-style container. Quoted numeric and named keys
stay unproven. This identity substitution is independent of ordinary
`module.exports` recovery: an unrelated default assignment continues through
the existing `UnEsm` path instead of suppressing the proven numeric value.
It still requires a stable module-identity surface: every free `module` use
must be a static or computed member read, `typeof`, or a static member write
to a property other than `id`/`i`. A rebinding, bare escape, computed write,
or direct identity write fails the substitution closed.
When the same module has one exact top-level conditional
`module.exports = value.locals` switch (an `if` or generated `&&` expression),
normal processing models webpack's initial empty exports object and lets
`UnEsm` recover a default export. That stronger proof fails closed on extra
CommonJS references, computed or multiple candidates, mismatched locals
values, and nested switches. Direct eval disables both recoveries. Synthetic
recursive children do not inherit the key facts, and `--raw` continues to
expose the detector's extracted factory body unchanged.

Helper export facts are still pure AST facts. They only record helper identity
when the exported local binding matches a known helper body shape or runtime
export shape after Stage 2. They do not speculate from consumer-side usage.

### Same-module recovery boundary

UnEsm also recovers narrowly proven same-module CommonJS reads: a later
`module.exports` read may use the sole stable default binding, and a later
`exports.name` read may use a uniquely assigned stable export binding. A
module whose one `module.exports = v` assigns any other value gets a binding
of `v` that becomes the default export
(`rules/un_esm/default_self_reads.rs`), and its reads of `module.exports`
read that binding when each sits in a top-level statement after the
assignment, in a function that is a property value of the object literal
`v`, or in the body of a function or arrow `v` or of a method or the
constructor of a class `v`. A top-level `module.exports.name = e` after
the assignment (`name` neither `default` nor `__esModule`) is kept for
the statement path, which exports `name` and writes it on the binding; in
a module with no `__esModule` mark, a top-level
`module.exports.default = e` after the assignment is written on the
binding and exports nothing (with an identifier value, the stable-default
path keeps it as `X.default = e` the same way); any other write, update, or `delete` through `module.exports`, a
`module.exports` passed to a call, a call of `module.exports` itself, or any
read that may run earlier leaves the module as it was. Direct
method calls additionally require a receiver-insensitive function. Earlier
`undefined` export declarations are permitted; multiple value writes, later
resets, computed writes, value escapes, receiver-sensitive calls, early
reads, direct eval, and hoisted function declarations remain fail closed.

When a literal unresolved `require()` resolves to the current output module,
`UnEsm` verifies the recovered self-import against that same module's export
surface. A synthesized default self-import with no default export rolls the
whole rule back for that module, keeping its CommonJS boundary visible.
A matching default export continues through ordinary recovery. A named-only
self surface may use the existing conservative provider-namespace proof, but
only when every observed use supports namespace semantics; whole-value,
mutable, computed, escaping, or otherwise incompatible reads still roll
back. This does not guess a namespace representation for CommonJS partial
exports.

Same-module `module.exports` / `exports.name` read recovery is not a
cross-module fact. `UnEsm` proves and consumes that identity within one resolved
AST before this barrier. An export whose storage is the property itself is
rewritten to one module binding at every read and write, including inside
function bodies. An export whose storage is a local that every write copies
into the property (`commonjs_export_mirror_coverage`) is exported live from
that local; the copies are dropped and every read becomes the local. Calls through a function that reads `this`, and
names that no storage model fits, stay as visible CommonJS residuals and are
reported as `commonjs_export_unrecovered`. The same local proof can recover Babel-style lazy
default helpers when one top-level function binding and `module.exports` are
replaced together on every whole-value write. The property mirrors remain real
mutations of that binding, while a live ESM default specifier exposes later
replacements. Consumers therefore observe the current implementation rather
than the CommonJS require-time snapshot: call results match the original
lazy-helper pattern, but object identity across a replacement does not.
Neither a live nor a snapshot binding reproduces require-time capture exactly;
the live side is the deliberate choice. Independent or compound writes,
optional-chained `module` access, early observation, direct eval,
receiver-sensitive calls, and additional CommonJS object escapes fail closed.

Two same-module proofs handle the exact
default-compatibility postamble. The named-only proof treats it as a dead branch
only when every `exports` access outside the postamble is a static, non-default
member access to an ordinary name. The default-bearing proof instead rewrites
the generated CommonJS adapter onto the recovered binding when the complete
surface is a set of top-level enumerable getters that each return a local
binding under a distinct name, one of them `default`, the postamble is the
final statement, and there is no authored ESM or other unresolved
`exports` / `module` use. An import `UnEsm` made earlier in the same
conversion, from a require the module wraps in an interop helper, is not
authored ESM: it adds no export the copy would read. Its observable `__esModule` definition and the copy
onto the default value remain: `.default = self` when `default` is the only
getter, otherwise `Object.assign(self, { ... })` listing every getter's binding
in definition order. Native ESM replaces only the final `module.exports`
reassignment. The copy has to stay because an unpacked consumer that imported
both the default and a named export reads them through one default binding.
A one-argument type helper in the guard need not be identified: its call and
receiver remain in place, and only the exact live `exports.default` getter
read becomes its recovered binding. Computed access, whole-object escape,
unresolved getter helpers, data properties, re-export getters, duplicate
getters, prototype-mutating member names (`__proto__`, `__defineGetter__`,
`__defineSetter__`), meaningful `module` use, and direct eval all fail closed.
Neither proof creates a default-object fact available to consumers.

## Rules that read facts

- **`UnEs6Class` / `UnPrototypeClass` cross-file `[[Call]]` pins** — a module
  that still calls an imported constructor with `.call` / `.apply` (including
  `F.call.apply(G, …)`, whose callee is `G`) needs that export to stay an
  ordinary function. Phase 1 records these import edges on the barrier AST,
  before late ESM recovery, because that is the AST class recovery resumes
  from. `CallRequiredPlan` resolves each edge to its defining export at the
  barrier: named-import renames, `export { A as B } from`, one `export *`,
  `export { t as Foo }`, `export default` IIFE returns, and
  `export default { Foo: local }` members are followed. Cycles, several
  `export *` sources, computed members, local aliases of an import, external
  specifiers, and a relative specifier that does not resolve from the
  importing file do not pin. Phase 2 seeds the pinned bindings into
  `CallabilityIndex` before alias propagation, so the constructor an exported
  IIFE returns stays a function too. Single-file `decompile()` has no plan.
  An edge whose call sits in an `extends` IIFE constructor is a prediction:
  Phase 1 runs the `UnEs6Class` matcher on the barrier AST, and when that
  subclass would become a class the call becomes `super()`, so it pins its base
  only if the subclass export is itself pinned. This is the one fact here that
  describes a later rewrite instead of the barrier AST. A misprediction that
  claims conversion leaves the original bug in place (base becomes a class, the
  consumer keeps `.call`). Keep the probe (`super_params_consumed_by_class_recovery`)
  in step with `UnEs6Class` and the spread rules that run before it. The
  probe covers `var C = IIFE` wrappers only; a wrapper in `return` position
  (a mixin's returned class) is never predicted, so its base stays pinned.
  `Minimal` makes no prediction: every cross-file `.call` / `.apply` target
  stays a function. At `Standard` and above, the plan remembers definitions it
  left unpinned only on a prediction; after Phase 2, a module that still calls
  one of them gets a `cross_module_class_call` warning.

- **`provider_namespace_repair`** — changes a default import `UnEsm`
  synthesized for a whole-object `require("./x")` into a namespace import when
  the provider facts prove a named or `export *` surface and no default export,
  or a default export whose provider requires as its `exports` object
  (`require_returns_exports_object`) or as the namespace of a module the
  input wrote as ESM (`input_is_es_module`) while the consumer used the whole value
  without an interop wrapper (`uses_whole_value` on the consumer's require
  edges), or through a wildcard interop of a provider marked `__esModule`
  (`uses_only_wildcard_interop` and `marks_es_module`). A provider marked
  `__esModule` with a default export that may have replaced
  `module.exports` (`RequiredValue::Marked`) is repaired when the consumer
  reads nothing of the whole value but `.default` (`reads_only_default`):
  Next's default-object tail returns the default value, which holds
  itself as `default`, when that is an object or a function, and the
  `exports` object, whose `default` getter returns it, when it is a
  primitive (`default_object_tail_value` in rewrite-assumptions.md).
  It accepts static member reads, `Object.keys(namespace)`, and namespace values
  used as `Object.assign` sources, and a namespace passed on as a value
  (`use(ns)`): the default import it replaces cannot link. Simple local aliases preserve that proof; an
  exact, unconditional top-level replacement assignment ends an alias's
  namespace lifetime after its right-hand side is evaluated. A conditional or
  nested replacement (`flag && (alias = value)`, which UglifyJS's
  `merge_vars` produces) is accepted too, but the alias may still hold the
  namespace, so its other uses stay checked. Hoisted function
  declarations are always checked against the original lifetime regardless of
  textual position. Authored imports, namespace mutation
  and `__esModule` observation remain unchanged, except that
  a `__esModule` read of a provider that never names the marker is accepted:
  its `exports` and its namespace both read `undefined`. A computed
  read (`ns[key]`) is accepted like a namespace passed on whole; a self-require
  keeps refusing both, because its fallback is CommonJS.
  A module that only the late ESM recovery converts has no such import at
  the barrier. The recovery's `UnEsm` tags the imports it makes, and the same
  repairs and the namespace decomposition run on them there
  (`link_late_imports`).
  Barrier 0 does not move this decision before `UnEsm`: whether a provider
  ends with a default export is known only after its own `UnEsm`, so `UnEsm`
  still makes the default import and this pass corrects it.
  The existing namespace decomposition pass can then recover narrower named
  imports where its own gates allow that rewrite. Single-file decompilation
  has no facts; the `UnEsm` runner makes the same rewrite
  for relative sources from evidence in the importing module alone
  (`relative_require_esm_provider` in rewrite-assumptions.md).
- **`run_commonjs_namespace_object_repair`** — gives webpack's namespace
  object `require.t(x, 2)` of a provider that stays CommonJS a namespace
  import of it: the default import `UnEsm` synthesized becomes one when the
  binding is read only as that argument, and gains one beside it otherwise.
  `UnWebpackInterop` then lowers the object to the namespace import
  (`webpack_namespace_object_source_semantics` in rewrite-assumptions.md).
- **`run_cross_module_lowered_dynamic_imports`** — restores a lowered
  `import()`, `Promise.resolve().then(() => _(require(x)))`, when `_` is
  imported from a module whose helper export fact proves it is the wildcard
  interop helper (swc's `externalHelpers` output, with `@swc/helpers` bundled
  as its own module, or tslib's `__importStar` under TypeScript's
  `importHelpers`). `UnEsm` restores the same shape with a local helper,
  and with a bundled one the plan proved at barrier 0; this pass covers a
  helper proven only by the facts after the provider's own `UnEsm`: a helper
  module the input already wrote as ESM, which barrier 0 does not read
  (tslib's ES module build passed as another input), a helper export only
  the late ESM recovery exposes, or an export storage barrier 0 cannot map
  (`lowered_dynamic_import_source_semantics` in rewrite-assumptions.md).
- **`run_cross_module_webpack_lazy_imports`** — restores `import()` from a
  webpack or Rspack lazy load whose module id unpack resolved to a sibling
  path, `require.e(1).then(() => require("./p"))` or
  `Promise.resolve().then(() => require.t("./p", 19))`, and drops its chunk
  loads. The provider's facts decide between `import("./p")` and
  `import("./p").then((ns) => ns.default)`
  (`ProviderInterface::required_value_import`, as for a kept require), or
  keep the loader. Phase 1 leaves the require of such a
  loader to this pass, so the consumer can still become ESM
  (`webpack_lazy_import_source_semantics` in rewrite-assumptions.md).
- **`import_unproven_helper_requires`** — after the interop pass, a
  `helper(require("./p"))` binding it left in an ES module (the helper is
  not proven, or the provider's facts give no import plan) keeps its call,
  and its require becomes an import of the value it returned, by the
  provider's facts (`ProviderInterface::required_value_import`). `UnEsm`
  made the module ESM
  expecting a later stage to take that require
  (`import_hoisting_eagerness`). With bundled helpers proven at barrier 0,
  the calls left here are of a function that is no interop helper (a
  CommonJS function another module exports, `wrap(require("./p"))`), or of
  a helper neither barrier 0 nor the facts prove.
- **`run_cross_module_interop_imports`** — turns a top-level
  `x = helper(require("./p"))` into an import of `./p` when `helper` is
  imported from a module whose facts prove it is a default or wildcard interop
  helper bundled as its own module: tslib under TypeScript's `importHelpers`
  (`__importDefault` matches Babel's `interopRequireDefault` body;
  `__importStar` is a raw TypeScript helper fact), `@babel/runtime`, or
  `@swc/helpers`. The import form follows the
  wrapped provider's facts: a marked provider gives its default export to
  `__importDefault` and its namespace to `__importStar`; for an unmarked one
  the helpers see the whole required value, which is the default export from
  `module.exports = value` or the namespace of a provider with named exports
  and no default. `.default` reads become the binding; other uses that the
  import cannot represent keep the call. `UnEsm` makes the same rewrite with a
  local or `tslib` helper, and with a bundled helper the plan proved at
  barrier 0 (see [Shape](#shape)); this pass covers a helper proven only by
  the facts after the provider's own `UnEsm`, the same three sources as the
  lowered `import()` restore above.
- **`run_cross_module_ts_spread_helpers`** — converts calls of TypeScript's
  `__spreadArray`, `__spreadArrays` and `__spread` imported from (or read off
  a namespace of) another module, when that module's raw TypeScript helper
  facts prove the export: by the helper's body, under any export name
  (webpack mangles tslib's export names), or by its registration under
  tslib's name. `UnToConsumableArray` runs before `UnEsm`, where a bundled
  tslib is still a `require` that nothing has proven, so this pass gives
  those calls the treatment a local helper's calls get. An export that only
  carries a tslib name keeps its calls. It runs before namespace
  decomposition, so a namespace read only for the helper gains no named
  import.
- **`namespace_decomposition`** — rewrites `import r from "./x"; r.foo()` into
  `import { foo } from "./x"; foo()` when `./x` exports `foo` and no collision
  prevents the rewrite. On a namespace import, `ns.default` becomes a default
  import named after the namespace when `./x` has a default export; on a
  default import, `.default` is a property of that value and blocks the
  rewrite. Handles aliased pre-existing specifiers, inner-scope
  shadowing, mixed default+named imports, and readability backoff when too many
  collisions would force aliasing. For imports synthesized from `require()`, it
  also discards an otherwise-inert top-level binding read left by interop-helper
  removal when the original namespace/default specifier can be removed in full;
  substantive whole-object reads and every write still fail closed. A name
  the provider's `receiver_observing_exports` lists (a function that reads
  `this`) and that the consumer calls as `r.foo()`, `r.foo?.()`, or a tag of
  `` r.foo`…` `` keeps that member call and the namespace import, at every
  level: the call passes `r` as `this`. Reads and receiverless `(0, r.foo)()`
  calls of it still decompose. A function that only forwards `this`
  (`g.apply(this, arguments)`, Babel's async wrapper), or an export whose value
  is a wrapping call (`_asyncToGenerator(function* () { … })`), is listed when
  what it forwards to reads `this`; `call_receiver_independence` in
  [rewrite-assumptions.md](rewrite-assumptions.md) has the rule. An export
  initialized through an assignment chain (`export const size = f.size =
  function () { … }`, as `UnEsm` recovers `module.exports.size = …`) is read
  at the chain's last value. A recognized transpiler helper is not listed.
- **`UnObjectSpread`** / **`UnObjectRest`** — in multi-module unpack,
  recognize object spread and rest helpers imported from another module whose
  default/named export fact proves it is an `ObjectSpread` / `Extends` or
  `ObjectWithoutProperties` helper. This covers helpers split into their own
  module before consumer calls are rewritten to object spread/rest syntax, and
  esbuild's `__spreadValues`, `__spreadProps` and `__objRest` in a shared
  chunk that each entry imports by name. esbuild's helpers are recognized
  against the module's own `Object` builtin aliases, which a minifier renames
  along with them, and `UnBuiltinAliases` inlines those aliases before
  `UnEsm`. So unpack proves them on the input, before Phase 1 runs any rule
  (`collect_esbuild_object_helper_exports`): a top-level binding declared
  once and never written, exported through `export { … }` or in place
  (`export var h = …`, as the scope-hoist split writes the bindings a piece
  shares). The proof is
  keyed by exported name, which late recovery keeps, and merged into the
  facts after it (`add_proven_helper_exports`). A converted import's
  specifier is dropped once nothing reads it; the import declaration stays,
  so the provider still evaluates where it did.
- **`UnRegenerator`** — in multi-module unpack, recognizes async-to-generator
  helpers that were hoisted into their own module and consumed through generated
  `require()`/interop aliases such as `h.default(...)`, but only when the target
  module's helper export fact proves the default export is the async helper.
  It also recognizes esbuild's `__async` imported by name from another module
  (`import { __async } from "./chunk.js"`, or a minified `import { a as t }`),
  as esbuild's code splitting and the scope-hoist split both emit it. The
  `EsbuildAsync` helper fact is proven from the exported binding's own
  initializer: a top-level `var`/`let`/`const` declared once and never
  written, whose name is `__async` (or a deconflicted or minified one) and
  whose body returns an unresolved `new Promise` that steps a generator
  through `.apply` (`__asyncGenerator` also calls `.apply`, but returns an
  iterator). Proving it needs the module's `unresolved_mark`, so plain
  `collect_module_facts` (no mark) never records it; unpack collects with
  the mark. Namespace members of the helper are not followed.
  A converted import's named specifier is dropped once nothing reads it; the
  import declaration stays.
- **`UnAsyncAwait`** — recognizes direct imports and namespace members only
  when raw TypeScript helper facts prove `__awaiter` / `__generator`. For
  scope-hoisted CommonJS wrappers, a separate provider-side fact proves that
  the imported zero-argument factory returns the registered helper namespace;
  consumer-side property spelling alone is never sufficient.

## Adding a new fact-reading rule

For a cross-module late pass that naturally runs at the Stage 2 barrier:

1. Put the pass in `crates/core/src/` as a free function taking
   `(&mut Module, &ModuleFactsMap)`.
2. Call it from `unpack_multi_module` between
   `apply_rules(..., RulePipelineOptions::until("UnEsm"))` and the
   post-`UnEsm`-through-`UnReturn` rule range.
3. Do all AST mutation locally to the module — never write back to
   `ModuleFactsMap`.
4. Add unit tests following `crates/core/tests/namespace_decomposition_rule.rs` (use
   `facts_for(source)` to synthesize a target module's facts).

For an existing rule that must stay at its current pipeline position, add an
optional fact-aware constructor and thread `ModuleFactsMap` through the
multi-module rule runner only. Single-file `decompile()` should keep using the
normal constructor.

A rule in the registry range after `UnEsm` through `UnReturn` that reads
facts in a new way must also be covered by `range_ignores_facts`
(`driver/unpack/phases.rs`): Phase 2 adopts Phase 1b's run of that range,
made without facts, whenever that check holds ([Shape](#shape)). The check
knows only provider helper facts read through import sources, the
`asyncToGenerator` default read through `require("…")`, and
`CallRequiredPlan` pins. Builds with debug assertions also run
the range with the facts at every adoption and panic when it prints
differently from the adopted AST (`assert_adopted_range_matches`), so the
unpack tests catch a fact read the check misses.

### Gotchas when synthesizing new idents

- **Use `DUMMY_SP` for new import specifiers, aliases, and rewritten usage
  idents.** `apply_sourcemap_renames()` skips idents only when `span.is_dummy()`;
  real spans would cause the source-map rename pass to vote on positions the
  bundler never emitted.
- **Propagate `SyntaxContext` when reusing an existing binding.** If your
  rewrite replaces `R.foo` with a reference to an *existing* local, stamp the
  existing local's ctxt on the new ident — otherwise later `(sym, ctxt)` passes
  (e.g. `UnImportRename` Stage 6) will rename the binding + original usages but
  miss yours, leaving an undefined reference. A newly created binding (an
  import local, an alias) gets its own context from
  `decl_utils::fresh_binding_ident`; clone that ident for its usages so binding
  and references share it. The resolver isn't re-run, so a context that is
  merely equal on both sides also matches, but every empty-context binding in
  the module then shares one identity.

## Non-goals

- No shared mutable state between rules in the same phase.
- No multi-round merging.
- No speculative facts ("this might be an X"). A fact holds iff the normalized
  post-Stage-2 AST says it does, or the narrow pre-`UnEsm` collector proves the
  exact raw CommonJS assignment shape. The one bounded exception is the
  class-recovery prediction on `ImportCallEdge` described above.

Rules that need heavier semantic conclusions (e.g. "this namespace projection
is always equivalent to a direct import binding") should derive them inside the
rule from the facts they read — not emit them back into the map.
