# Public Rust API

The supported behavioral contract of the `wakaru` façade lives in the crate's
rustdoc (`cargo doc -p wakaru --no-deps`): exact signatures, per-item
semantics, defaults, and failure behavior are documented on the items
themselves, and the crate-root examples are compile-checked doctests. This
document records what rustdoc is the wrong place for: the design decisions,
compatibility boundaries, and internal invariants behind that surface.

## Publishing model

The public façade is published as `wakaru`. Cargo cannot package a façade with
an unpublished path dependency, so `wakaru-core` is also published as a
lockstep, exact-version implementation dependency. It remains explicitly
unsupported as an integration surface and may change whenever the façade
version changes.

## Goals

- Expose Wakaru as a compiler-like service, not as an SWC transformation
  toolkit.
- Keep parsed and prepared modules internal until final output requires text.
- Detect and parse each input once in the normal path.
- Represent partial recovery explicitly instead of requiring callers to infer
  it from warning strings.
- Keep inputs, module artifacts, provenance, diagnostics, and detection
  reports structurally associated.
- Leave room to add formats and diagnostics without another breaking release.

## Surface overview

Two root operations — `decompile(Source, DecompileOptions)` and
`unpack(Vec<Source>, UnpackOptions)`, with `UnpackJob` as unpack's
incremental-intake form — plus optional namespaces: `bun` (single-file
executable extraction), `debug` (normalize, rule tracing, rule metadata),
`gtm` (Google Tag Manager container extraction), `rsc` (experimental React
Server Components payload decoding), `sourcemap` (embedded-source
extraction), and `vue` (experimental standalone SFC recovery). See rustdoc for everything else.

## Design decisions

- Publish the stable façade as `wakaru`; publish `wakaru-core` first as its
  exact-version, unsupported implementation dependency.
- Owned `Source` inputs: passing an owned `String` lets Wakaru move it into
  SWC's source storage instead of imposing a `source.to_string()` copy.
- Use private option fields with builder methods so options can grow without
  breaking callers; result types are `#[non_exhaustive]`.
- One `ModuleOutput` artifact type for both operations; single-file decompile
  uses `EntryStatus::Unknown` and empty provenance rather than a second
  single-file-only module type.
- Keep `InputReport::module_indices`, because synthesized modules can have no
  provenance.
- Keep the failure-oriented name `ModuleStatus::DecompileFailed`; it always
  carries at least one diagnostic.
- Use `DiagnosticCode::WebpackFactoryRecoveryFailed`
  (`webpack_factory_recovery_failed`) when one structurally identified webpack
  factory is preserved as opaque while its container's other modules continue.
- `Error` is reserved for fatal operation failures; recoverable per-module
  problems are `Diagnostic` + `ModuleStatus`. SWC error types and
  `anyhow::Error` are never part of the public contract.
- Keep `Vec<Source>` on the convenience function for a simple bindable
  signature.
- Add `UnpackJob` for incremental intake. A `Vec`-only API cannot bound
  directory-walk memory: every candidate string is already resident before
  Wakaru gets a chance to drop skipped inputs. Both forms delegate to the same
  detection and processing implementation.
- Add `UnpackJob::push_all` for inputs that are all kept anyway. It prepares
  them in parallel and registers them in input order, so the receipts, ids,
  and output equal those of one push after another. `unpack` and the CLI use
  it.
- Return `InputReceipt` from `UnpackJob::push` so detection progress is
  available during intake.
- Make the receipt provisional for an input that calls a name imported from
  a relative path in factory position (`var x = name(fn)`) and also calls
  `x()` or exports `x`, or calls the inlined `name(fn)()`: a code-split
  esbuild/Bun/rolldown chunk imports `__commonJS` and `__esm` from a shared
  chunk that may be pushed later. `finish` detects such an input again with
  the helpers its siblings prove, and its `InputReport` is final; it may
  move from `Plain` or `HeuristicScopeHoisted` to an esbuild/Bun
  `Structural` split. The input is kept, with its source, under every
  `UnmatchedInput` policy until then; the policy is applied to its final
  detection. Rejected: a CLI-only pre-scan before pushing, since API callers
  that stream inputs would not get the split.
- Evaluate `UnmatchedInput::Error` at `finish`, preserving operation-level
  failure semantics while keeping the job usable after every successful push.
- Keep a bundle whose split a detector refused as `InputDetection::Plain`
  and report the format and reason on `InputReport::refusal` (and the
  receipt), so every existing `UnmatchedInput` policy treats it as before.
  `UnmatchedInput::SkipUnrecognized` is the one policy that tells them
  apart: it processes a refused input as one file and skips the rest. The
  core prepares a refused input's AST even when plain ASTs are not
  requested, so processing it does not parse it again.
- Represent heuristic scope-hoist recovery as
  `InputDetection::HeuristicScopeHoisted` instead of pretending it identified
  a bundler; `BundleFormat` stays structural-only.
- Keep Inspect evidence context separate from module provenance:
  `ModuleOutput::inspection_context` repeats the pre-cap scope-hoist component
  spans on unambiguous fine siblings, while `provenance` continues to describe
  only the bytes attributed to that output module. Empty context is the normal
  case and does not imply missing module provenance.
- CLI defaults may differ from library defaults (the CLI selects
  `DceMode::TransformOnly`; the library default is `Off`).
- Filesystem path validation, output-directory writes, filename collision
  handling, and source-map extraction to disk remain CLI responsibilities.
  The façade does check every unpack filename once before returning it: a
  name that is not a normalized relative path (a `..` segment, a root, or a
  drive, with either separator) fails the operation with `ErrorKind::Internal`
  rather than reaching a caller, whichever unpacker produced it.
- Container namespaces (`bun`, `gtm`) only extract: they return the pieces
  as data, and the caller feeds them to `decompile` or `unpack`. Output file
  names for the pieces and GTM's `index.md` are CLI layout, not façade API.
- Tracing remains the observability mechanism for phase and per-rule timings,
  but span names, fields, and nesting are instrumentation details, not a
  stable contract.

### Future framework recovery

Vue must not establish a per-framework end-to-end composition pattern. If
component recovery becomes a supported root workflow, or Wakaru adds Svelte,
Angular, or another framework, recovery is added as an option on `decompile`
and `unpack`: the integrated phase consumes Wakaru's module graph and prepared
state before final materialization instead of reparsing every emitted module
once per framework, resolves sibling imports from Wakaru's own module graph,
and emits a framework-neutral multi-file artifact associated with module
indices. Future framework namespaces may provide standalone recovery and
option types, but not `svelte::decompile`, `angular::decompile`, or
equivalent composition entry points. Private option fields and non-exhaustive
result types allow that integrated surface to be added without a breaking
change.

## Not public

The following remain private implementation details:

- `rules` and every individual rule visitor
- `facts` and cross-module fact maps
- `unpacker` and detector-specific entry points
- `UnpackedModule`, `UnpackResult`, and prepared AST types
- namespace decomposition and the other cross-module repair passes
- TDZ visitors and SWC-facing source-map rename helpers
- SWC AST, `Mark`, `SyntaxContext`, `SourceMap`, and visitor types
- output path and filesystem-oriented helpers

Rule names and stable rule metadata remain available through `debug`; rule
execution and AST mutation do not. Production visibility should not be
determined by the test layout: integration tests that need internals belong
crate-local, not behind widened `pub`.

## Internal processing boundary

This is not public API, but it is a required architectural invariant for the
public operations above. Every input becomes a `PreparedInput` (id, detection,
modules); every module carries a `ModulePayload` that is either a prepared AST
or source text. A plain input is a `PreparedInput` containing one module; a
structural or heuristic bundle contains zero or more extracted modules. All
selected modules cross the same fact-collection and phase-2 boundaries;
detector-specific work ends before that boundary, and the payload only
controls how the common pipeline obtains its initial AST. There is no
separate public or phase-level webpack route.

The executor returns one internal record per module, with code, output source
map, and provenance kept together. Provenance identifies its physical input
with a typed prepared-input ID; input identity is never encoded into a
filename or sentinel string for a later adapter to decode.

### Performance invariants

1. Each physical input is detected at most once per `unpack` call, except an
   input whose receipt is provisional: `finish` detects it once more when a
   sibling proves the lazy-module helpers it imports.
2. A compatible plain JavaScript input is parsed at most once before rules.
3. A prepared module is not emitted and reparsed before the rule pipeline.
4. `UnmatchedInput::Skip` and `SkipUnrecognized` do not require a separate
   detection preflight.
5. `UnpackJob::push` releases a skipped candidate's source before accepting
   the next candidate. Peak intake memory is therefore bounded by retained
   detected/processed inputs rather than every file visited by a directory
   walk. A candidate with a provisional receipt keeps its source until
   `finish`. `UnpackJob::push_all` gives this bound up: all its sources are
   in memory at once, and it prepares as many inputs at a time as the Rayon
   pool has threads, largest first, so the parse and detection state of the
   largest inputs adds up. A pool of one thread prepares them one after
   another.
6. Text is materialized only for final output, explicit raw output, or a
   recovery fallback.
7. Source-map modes may take an explicitly slower path when source-coordinate
   state cannot safely cross the parallel boundary.
8. All output ordering is deterministic regardless of Rayon scheduling.

These invariants prevent the public API from reintroducing the emit/parse
round trips removed by the prepared-AST work. They are enforced by span tests
in `wakaru-core` (see `docs/fact-system.md` and the driver tests).

### Stack depth

Parsing, the rules, and printing recurse once per level of expression
nesting, so stack use follows the deepest expression of an input, not its
size. Real code nests hundreds of levels: a builder's method chain of hundreds
of calls, a string concatenation of hundreds of terms. The platform default
stacks (1 MiB for the main thread on Windows, 2 MiB for a spawned thread)
overflow on such inputs, and a stack overflow aborts the process. In a release
build, a 2000-call method chain needs about 12 MiB. The CLI runs its work on a
thread with a 32 MiB stack and builds the global Rayon pool with the same
worker stack size; a caller of this API should do the same: call it from a
thread with a large stack, and build the Rayon pool it runs in (the global
one, or one it `install`s) with `ThreadPoolBuilder::stack_size`.

Reserved stacks count against an address-space limit (`RLIMIT_AS`, set by
`prlimit --as` or `ulimit -v`), one per worker. Under such a limit the CLI
shrinks the stacks so that together they reserve at most an eighth of it,
never below the 2 MiB default, and starts a thread whose stack cannot be
reserved on the default stack instead. Expressions nested deep enough to need
the full stack can then overflow it. On Linux with glibc, the CLI also keeps
glibc's `malloc` to one arena under such a limit: Wakaru allocates through
mimalloc, but glibc's `malloc` still runs on new threads and reserves 64 MiB
per arena, which can leave no room for the next thread's stack.
