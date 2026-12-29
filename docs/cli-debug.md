# Debug and experimental CLI (`wakaru debug`)

`wakaru debug` is where Wakaru exposes development tools and early or
experimental features before their best long-term interface is clear. Anyone
can use these commands, but they favor exploration and feedback over
compatibility. The command group is hidden from top-level `wakaru --help`; run
`wakaru debug --help` to see what is available in your installed version.

## Compatibility policy

The commands and behavior described here document the current version, not a
stability promise:

- A minor release may add, remove, or rename a `debug` command or flag.
- Argument signatures, human-readable output, JSON schemas, findings, and exit
  behavior may change in a minor release without a deprecation period.
- Hidden or experimental status does not relax Wakaru's correctness, path
  safety, or fail-closed requirements.

If you automate a `debug` command outside the Wakaru repository, pin the Wakaru
version and review this document when upgrading.

If one of these commands is useful in your work, we want to hear how you use
it. Real workflows, representative inputs, missing capabilities, awkward
parts, desired output, and ideas from experience can all help shape a better
supported feature.

The compatibility policy above applies to the CLI command group only. The
published Rust `wakaru::debug` namespace is governed by its rustdoc and
[public-api.md](public-api.md).

## `debug trace`

```bash
wakaru debug trace input.js
wakaru debug trace input.js --from RemoveVoid --until UnEsm
wakaru debug trace input.js --all
wakaru debug trace input.js --dce
wakaru debug trace input.js -o trace.txt --force
```

Runs the normal single-file rule pipeline and prints the initial source plus a
unified diff for each rule that changes the rendered output. `--all` includes
unchanged rules; `--from` and `--until` select an inclusive rule range;
`--level` selects the rewrite level; `-m` / `--source-map` supplies a source
map. Dead-code removal matches a normal decompile: only dead code the
transforms created is removed, and `--dce` switches to the full sweep. Output
goes to stdout unless `-o` is supplied. A `--from` rule that the
pipeline runs after the `--until` rule is rejected as an option error. When
no rule in the traced range changed the rendered output, the command prints a
single note line saying so instead of an empty trace.

This command is intentionally single-file only. Full bundle recovery uses the
two-phase cross-module pipeline, so tracing a bundle as one source file would
misrepresent that execution path. See [debugging.md](debugging.md) for the
rule-regression workflow.

## `debug normalize`

```bash
wakaru debug normalize input.js
wakaru debug normalize input.js --rename --format
echo 'function f(a){return g(a)}' | wakaru debug normalize --rename
```

Parses and reprints one source file for structure-oriented comparisons.
Syntax variants that print differently but mean the same thing are folded
first: single-statement bodies of `if`/`else` and loops become blocks (an
`else if` chain stays a chain) and a zero-argument `new X` becomes `new X()`,
so a minifier's brace elision does not defeat the comparison. `--rename`
applies scope-correct deterministic alpha-renaming while preserving
free/global names, and `--format` runs the final formatter. The reproduction
matrices use this command to compare differently mangled forms.

The input is optional when stdin is piped; use `-` explicitly to select stdin.
Output is written to stdout.

For example, `--rename` turns:

```js
function load(appId) {
    return fetchModule(appId);
}
```

into:

```js
function $0($1) {
    return fetchModule($1);
}
```

The local function and parameter receive deterministic names, while the free
reference `fetchModule` remains unchanged.

## `debug enumerate-chunks`

```bash
wakaru debug enumerate-chunks bundle.js
cat bundle.js | wakaru debug enumerate-chunks -
```

Inspects one JavaScript input for statically enumerable lazy-chunk references
and writes JSON to stdout. It parses and detects the input, but does not unpack
or decompile modules, write files, or make network requests. The input is
optional when stdin is piped; use `-` explicitly to select stdin.

The current root shape is:

```json
{
  "input": "bundle.js",
  "detected_format": "webpack5",
  "enumeration": {
    "public_path": {"status": "static", "value": "/assets/"},
    "assets": [{
      "kind": "js",
      "status": "enumerated",
      "template": "[id].[map].js",
      "urls": [{"chunk_id": "101", "url": "101.aaaa1111.js", "source": "filename_map"}]
    }],
    "relative_imports": [
      {"specifier": "./lazy-beta.js", "kind": "dynamic_import"}
    ]
  }
}
```

`detected_format` is `null` when structural bundle detection finds no known
format. `enumeration` is `null` when neither of these fail-closed sources
produces a fact:

- `assets` describes webpack 4/5 runtime filename tables
  (`__webpack_require__.u`, `.miniCssF`, or webpack 4's `jsonpScriptSrc`).
- `relative_imports` describes literal relative specifiers from `import`,
  `export ... from`, and `import()`. The `kind` is `import`, `export_from`, or
  `dynamic_import`. Bare packages, absolute URLs, and computed specifiers are
  excluded. The field is omitted when empty.

For `assets`, `kind` is `js` or `css`. `status` is `enumerated`,
`no_static_chunk_ids`, or `dynamic_template`. `urls[].source` is
`filename_map` when an id comes from the filename lookup table, or
`ensure_call` when it comes from a binding-correlated literal webpack load
site. `template` is a debug rendering using placeholders such as `[id]`,
`[map]`, and `[map|id]`; it is absent for dynamic templates and is not a
machine-parseable contract.

`public_path.status` is `static`, `script_relative`, `runtime_computed`, or
`not_found`. A `value` is present only for a proven literal static path or the
literal suffix of webpack's canonical script-relative path. Asset URLs remain
relative and never include the public path. A caller can resolve
`public_path.value + urls[].url` against the bundle URL only for `static` and
`script_relative`; for the other statuses the complete request URL is not
known. Each `relative_imports[].specifier` is already a relative sibling URL and
should instead be resolved directly against the entry URL.

Runtime filename tables from other bundler families are not interpreted.
Their literal relative ESM specifiers can still appear in `relative_imports`.
Fetching any reported URL is the caller's responsibility.

## `debug validate`

```bash
wakaru debug validate out/
wakaru debug validate out/ --json
wakaru debug validate out/ --input bundle.js
```

Validates a normal unpack output directory as one emitted-module graph. It
reports dangling relative references, imports or re-exports of missing or
star-ambiguous names, local export clauses that name no declared binding,
duplicate exports or conflicting declarations (including nested block, switch,
loop, function-parameter/body, and catch-parameter scopes), and writes to
imported or `const` bindings. It also reports unresolved `module` / `exports`
runtime uses left in ESM output. Direct safe `typeof module` / `typeof exports`
probes are excluded.

Each file's source goal follows Node's rules for an output tree with no
`package.json`: `.mjs` / `.mts` files and files with module syntax are ESM,
`.cjs` / `.cts` files are CommonJS, and any other file is CommonJS or a
classic script, also when an ESM file imports it. An import of such a file is
not checked against its exports: Node gives the importer `module.exports` as
the default and the names cjs-module-lexer detects.

Const/import-write findings use resolved binding identity, but do not analyze
reachability, logical-assignment short circuits, or caught exceptions. They
can therefore occur in code that loads and executes successfully. A finding
also does not establish that Wakaru introduced the write: `--input` compares
free identifiers only and does not suppress pre-existing const/import writes.

Free identifiers are reported as `unresolved_reference` only when the graph
proves them wrong. Without `--input`, that proof is structural: exactly one
other emitted module declares the same name at module scope. Names declared by
several modules are ambiguous reused locals and stay silent. With repeatable
`--input PATH` file or directory arguments, the original bundle is parsed too,
and any free identifier in the output that is free nowhere in the input is
reported. Input evidence is authoritative: a name used freely by the input is
never reported even when the structural proof would match it. If any input
fails to parse, input comparison is skipped rather than run on a partial
baseline, and the failed input receives a `parse_error` finding.

ECMAScript built-ins and module-runtime names are never reported. For the
structural proof, well-known host globals declared by shim modules are excluded
too. Other writes to undeclared identifiers remain environment-dependent host
global accesses unless input or sibling-declaration evidence proves the name
wrong. There is no general free-identifier report without that evidence: host
globals would make it mostly noise. The sibling match compares spellings only,
which is why `--input` evidence overrides it. Leftover transpiler helpers are
not findings either; they are an output-quality question, not a broken
reference.

Human-readable findings use:

```text
filename:line:column: kind: message
```

The current JSON shape is:

```json
{
  "modules": 1,
  "findings": [{
    "filename": "entry.js",
    "line": 12,
    "column": 7,
    "kind": "assign_to_import",
    "message": "assignment to imported binding \"value\""
  }]
}
```

Locations are one-based. The command currently exits nonzero when findings
exist and errors when the directory contains no accepted JavaScript files.
The recursive scan accepts `.js`, `.mjs`, `.cjs`, `.jsx`, `.ts`, `.tsx`,
`.mts`, `.cts`, and extensionless emitted modules, including modules below
`node_modules`; hidden paths and unrelated extensions are excluded, as are
conventional extensionless text files such as `LICENSE`, `README`,
`CHANGELOG`, and `Makefile`.

Validate normal output only. Raw unpack output has no usable module-graph
contract. Directory validation reads only the emitted files, so it also scans
artifacts retained after a failed factory recovery. Unresolved numeric webpack
runtime calls in those artifacts are not interpreted as relative module edges.
See [debugging.md](debugging.md) for the fixture and regression workflow.

## `debug cjs-exports`

```bash
wakaru debug cjs-exports module.js
wakaru debug cjs-exports module.js --json
```

Reports how each CommonJS export name of one module would be stored, using
the storage models from
[the CommonJS export-storage proposal](proposals/cjs-export-storage.md):

- `getter`: a getter definition exposes a binding or a member of one, and
  nothing else writes the property.
- `mirror`: a module-level binding is the storage, and every write of the
  property copies it.
- `property`: the `exports` property itself is the storage.
- `unrecovered`: no model fits, for example a direct `exports.f()` call
  through a value that may be replaced or may read `this`.

The analysis runs the normal single-file pipeline up to, but not including,
`UnEsm`, so it sees the same shapes `UnEsm` does. It only reports; output is
unchanged. Bundles are rejected: unpack first and analyze one module file.

The text output prints one line per name with its access counts, followed by
each rejected model and its reason, with a `line:column` in the input when one
is known:

```text
count: property (writes 1, sentinels 1, other writes 1, reads 1, calls 0, getters 0, deferred 2)
inc: mirror `inc` (writes 1, sentinels 0, other writes 0, reads 0, calls 0, getters 0, deferred 0)
n: property (writes 1, sentinels 0, other writes 0, reads 0, calls 0, getters 0, deferred 0)
  - mirror: a write of `n` is not mirrored in the same or the next statement (3:30)
```

When a module-level condition fails (`exports` used as a value, passed to a
call, reassigned, or with a computed key; `module.exports` used as a value or
replaced; a
`delete` of an export; a direct `eval`; a `with` statement; or a top-level
`this`, which CommonJS binds to `module.exports`), no name is classified and
the command prints the failed condition instead. A TypeScript helper guard
`(this && this.__name) || impl` is not a top-level `this` use.
`module.exports.name` counts as `exports.name`. A copy loop or helper call
that `UnEsm` recovers as `export * from` is not counted: it copies another
module's exports, not this module's own. A getter helper call (swc
`_export`, esbuild `__export` with `module.exports = __toCommonJS(...)`,
sucrase `_createNamedExportFrom`, Parcel `$parcel$export`), including swc's helper inlined by a
minifier, counts as one getter definition per name:
`UnEsm` lowers those calls first, and so does the analysis.
`--json` prints `input`, `uses_exports`, `gate`, and an `exports` array with
`name`, `storage`, `binding`, `rejected`, and the access counts.

## `debug interop`

```bash
wakaru debug interop bundle.js
wakaru debug interop bundle.js --json
```

Unpacks one bundle and reports, for each module, what `require` of it
returned while it was CommonJS, and how it requires the other modules. Output
is unchanged; nothing is written but the report.

For each module, the first line names its `ProviderInterface`: the required
value (`CommonJs`, `Default`, `DefaultWithNamed`, `Marked`, `Replaced`, or
`ExportsObject`), whether it has a default export or a named surface, whether
it marked itself `__esModule`, and which import reads the required value
(`default`, `namespace`, or `none`). A module that a consumer in the input
writes to gets a line naming the first such consumer: `kept CommonJS` when it
stayed CommonJS, or `written by` when it became ESM because its only export
is one `module.exports = v` that every write lands on. A module that exports a default or
wildcard interop helper, proven before `UnEsm` by the export's storage and
the helper's body, gets a `helper exports` line (`module.exports` names a
required value that is the helper itself). Then each `require("src")` call of the
module, in source order, is one edge. A call of a CommonJS passthrough (a
module whose body is `module.exports = require("x")`) is shown under the
module the passthrough chain ends at, which `UnEsm` reads instead, followed
by `via` and the source the input wrote:

- its form (declarator, destructure, member read, interop helper argument,
  bare statement, or inline), `nested` when it is not in a top-level
  statement, the interop around it, and an `__esModule` read, all read on the
  module as extracted, before any rule;
- `uses`: how the value is used on the module as it reaches `UnEsm` (member
  reads, receiver-sensitive member calls, calls, member writes,
  `Object.assign` / `Object.defineProperty` targets, escape, and, for a value
  passed to a function, whether a function of the module writes it, or the
  callee is in another module or unknown);
- `import`: the import specifiers made from the call after the passes at the
  fact barrier, followed by what `UnEsm` made when a pass changed it (a
  member read of a module whose only export is one `module.exports = v`
  shows the default import it reads through, such as `default _p`, on every
  edge that binding stands for); or
  `no import` with the reason (the module stays CommonJS, the require stays a
  call, or the call is not on the AST `UnEsm` sees).

```text
module-11111.js
  provider: ExportsObject (default export no, named surface yes, __esModule no; read by namespace import)
  require("./module-22222.js"): declarator `alpha`
    uses: reads epsilon
    import: named epsilon as epsilon (UnEsm made default alpha)
  require("./module-33333.js"): declarator `beta`
    uses: reads zeta, writes gamma
    import: default beta
```

A call whose span is dummy or shared with another call (a detector that
builds its module AST itself can write such calls) is listed last with no
uses and no import. `--json` prints `input` and a `modules` array; each module
has `filename`, `stays_commonjs`, `written_by` (the first consumer that
writes to it, or `null`),
`helper_exports`, `provider`, and `edges`, and each edge has
`source`, `via` (the passthrough the input named, or `null`), `keyed`,
`form`, `top_level`, `interop`, `esmodule_tested`, `uses`,
`un_esm_imports`, `imports`, and `no_import_reason`.
