# CLI Reference

Full reference for `@wakaru/cli`. For a quick start, see the
[README](../README.md).

## Decompile a single file

```bash
wakaru input.js -o output.js
```

Without `-o`, output goes to stdout. Stdin is also supported:

```bash
cat input.js | wakaru > output.js
```

A `.cjs` or `.cts` input is decompiled as CommonJS: its `require()` calls and
`module.exports` are left alone instead of being recovered as ESM syntax,
because Node loads such a file as CommonJS however it is written. Every other
input name still recovers ESM. `--unpack` follows the same rule: a `.cjs` or
`.cts` input file, and a recovered module that keeps such a name from the
bundle, stay CommonJS.

## Unpack bundles and chunks

```bash
wakaru bundle.js --unpack -o out/
wakaru bundle.js --unpack --raw -o out/       # raw split, skips the readability pipeline
wakaru bundle.js --unpack=strict -o out/      # structural detection only, no heuristic fallback
wakaru bundle.js --unpack=inspect -o out/     # finer boundaries for static inspection
wakaru entry.js chunk.js --unpack -o out/     # unpack multiple explicit files
wakaru dist/ --unpack -o out/                 # recursively scan a directory
wakaru ./compiled-app --unpack -o out/        # extract a Bun single-file executable
wakaru gtm.js --unpack -o out/                # split a Google Tag Manager container
```

Directory inputs are supported only with `--unpack`. Wakaru recursively scans
`.js`, `.mjs`, and `.cjs` files, skips hidden files/directories and
`node_modules`, and handles every file it finds as if it were passed
explicitly: bundles and chunks are split, and other files are decompiled as
one file each and placed like a plain input (see below). A chunk that holds a
single module, such as a Vite or esbuild page chunk, is such a file. A Google
Tag Manager container is split as it is for an explicit input. A file that
does not parse is skipped; the
`no parseable JavaScript files found in directory input` error means every
candidate was skipped or there were none.

A file can match a bundle format (webpack 4 or 5, a webpack 5 chunk push,
Browserify, Turbopack, Metro, or SystemJS) and still not be split, because
splitting would change what it does: for example, a module reads a name that
code after the bundle declares. Such a file is decompiled as one file. In a
directory scan, Wakaru also reports a non-error `bundle_split_refused`
warning that names the file, the matched format, and the reason. An explicit
input gets the same one-file output without this warning.

An explicit PE, Mach-O, or ELF file can be a Bun single-file executable. Wakaru
validates Bun's embedded module graph, selects its JS/JSX/TS/TSX entries, and
then sends those entries through the same unpack pipeline as ordinary bundle
files. It never runs the executable. This `--unpack` path does not write binary
assets; use `wakaru bun extract` when every embedded file is needed. Bun's
internal source-map blobs are not accepted as v3 input maps. When they embed
original source files, `--unpack` prints one `note:` line per executable to
stderr (not with `--json`) naming the `wakaru bun extract` command that writes
them; the unpacked output is unchanged. Executable
discovery is limited to explicit file paths: directory scans still consider
only `.js`, `.mjs`, and `.cjs` candidates, and stdin remains text input. Use
`--raw` to keep the embedded JavaScript close to its shipped form, and
`wakaru bun extract` for the file as the bundler emitted it.
See [bun-standalone.md](bun-standalone.md) for the container format, safety
properties, and current limits.

An explicit file or stdin can also be a Google Tag Manager container
(`gtm.js`). Wakaru recognizes it by the shape of its `data.resource` object,
skips the GTM runtime, and writes each Custom JS variable to
`macros/jsm-<n>.js`, each inline Custom HTML script to
`tags/html-<tag_id>-<n>.js`, and an `index.md` listing the macros, the tags with
the triggers that fire or block them, and the external
script URLs. With more than one input or a directory input, a container's
files go under a directory named after its input file. Each script is
decompiled on its own as a single file, without bundle detection; `--raw`
writes it as extracted. Container scripts appear in `--json` output as
modules, but `--provenance`, `--emit-source-map`, and `--vue-sfc` do not cover
them. See [gtm.md](gtm.md) for macro references and current
limits.

Unpacked output follows Node's rules for ESM and CommonJS, except for the
cases listed in [Known gaps](unpacking.md#known-gaps). A module that stays
CommonJS is usually named `.js`, and an ESM module imports it with a default
import, which Node resolves to `module.exports`. A CommonJS module that
requires an ESM sibling needs `require(esm)`, Node v22.12 or v20.19 and
later. A bundler that rebuilds the output reads that import by the
`__esModule` convention instead: if the CommonJS module sets `__esModule`,
the import reads its `exports.default`, usually `undefined`. To rebuild, rename every file without module syntax
(`import`, `export`, `import.meta`, or top-level `await`) to `.cjs`, scripts
included, update the imports and kept `require()` calls that name them, and
add `{"type": "module"}` at the output root.
[Running the output](unpacking.md#running-the-output) explains why.

## Module provenance

```bash
wakaru bundle.js --unpack --provenance -o out/
```

`--provenance` writes `provenance.json` alongside the recovered modules.
Each entry maps an emitted filename to its `input`, extraction `ranges`, and
`extraction` strategy. Ranges are zero-based byte offsets with an exclusive
end, `[start, end)`. They identify the input regions used to recover a module,
not a position-by-position mapping of the rewritten code. Use
`--emit-source-map` for output position mappings.

If a recovered module has the name of a file the CLI writes itself
(`provenance.json` under `--provenance`, a GTM container's `index.md`, or
another module's `.map` under `--emit-source-map`; compared ignoring case),
or would need one of those names as a directory (`provenance.json/x.js`),
the run stops before writing anything rather than overwrite one with the
other. Rerun without the option that writes the second file. Two modules
where one would sit below the other's file name stop the run the same way.

Output filenames that differ only in case are one file on NTFS and on
default macOS volumes, so every filename collision check, here and in
`wakaru extract`, ignores case across Unicode: `É.js` and `é.js` collide, and
the second becomes `é_2.js`, with imports naming the file that was written.

`input` is the input path exactly as passed on the command line. Wakaru does
not make it absolute or resolve symlinks, and converts non-UTF-8 path bytes
lossily. A file found by scanning a directory input is the directory argument
joined with the file's path below it: `./dist` gives `./dist/sub/a.js`. Stdin
is `<stdin>`. A module from a Bun single-file executable is
`<executable path>#bun/<embedded path>`, with Bun's `/$bunfs/root/` prefix
removed from the embedded path. Its ranges index the embedded
file's bytes, not the executable's. All ranges of a module refer to its one
`input`. A file passed twice yields two inputs with the same `input` string.
A module with no source statements, such as an empty factory, has empty
`ranges` but still names its `input`. A module that no single input owns, such
as one Wakaru synthesizes for several inputs, has an empty `input` string.

## Extract every file from a Bun single-file executable

```bash
wakaru bun extract ./compiled-app -o extracted/
wakaru bun extract ./compiled-app -o extracted/ --json
wakaru bun extract ./compiled-app -o extracted/ --include-internals
```

This is a container operation, separate from `--unpack`. It writes every
validated Bun file record below `extracted/files/`, and the original source
files from Bun's embedded source maps below `extracted/sources/`, including JavaScript, CSS,
file-loader assets, WebAssembly, native add-ons, embedded SQLite databases,
and records using loader IDs unknown to this Wakaru version. It does not parse,
format, decompile, or execute their contents. Bun 1.3.3+ is supported.

Each file holds the bytes the bundler emitted. That is the stored record
byte-for-byte, except when Bun 1.4.1 or later stored non-ASCII JavaScript or a
`text` import as UTF-16: Wakaru writes that record as its UTF-8 transcode, the
bytes Bun encoded it from, and labels it `utf16le`.

A build compiled with `--sourcemap` embeds each record's original sources,
such as `src/index.ts`, with their full text. Wakaru writes each source path
below `sources/`, with every `..` component encoded as `%2E%2E` so the file
stays inside the directory: `../node_modules/pkg/x.js` becomes
`sources/%2E%2E/node_modules/pkg/x.js`. A path that several records carry with
identical bytes is written once; different bytes under one path get a numeric
suffix. Bun's mappings are not decoded.

`extracted/manifest.json` records each original Bun path, safe output path,
loader ID and known name, encoding, module format, server/client side, entry
status, stored byte length (`bytes`), written byte length (`output_bytes`),
and the executable byte range of the stored bytes. `--json` also prints that
manifest to stdout. Its `sources` list has one entry per source-map entry:
the `record` index, the `index` in that map, the original `path`, the
`output_path` (shared by identical repeats), `output_bytes`,
`compressed_bytes`, and the `executable_range` of the compressed bytes;
`source_file_count` counts the distinct files written. A record whose map
cannot be read, holds a corrupt frame, or would pass the extraction budget
has none of its sources written; it prints a stderr warning and appears in
`skipped_sources` with its `record` index and a `message`, and the rest of
the extraction continues. The manifest's
`schema` is 2; schema 1 wrote UTF-16 records as stored, labeled them `utf8`,
and had no `sources`. Unsafe path components and non-UTF-8 path bytes are
percent-encoded, and case-insensitive filename collisions receive stable
numeric suffixes. Wakaru never writes outside the selected output directory.

`--include-internals` additionally writes Bun's associated opaque source-map,
JavaScriptCore bytecode, and module-info regions below `extracted/internals/`.
These are runtime data, not ordinary project assets. In particular,
`source-map.bunmap` is Bun's whole serialized map, not a v3 JSON source map.

As with other directory-producing commands, Wakaru requires an empty or new
output directory unless `--force` is passed.

Structural unpacking supports webpack 4/5 (including Vercel ncc CommonJS output
with an IIFE webpack bootstrap), Turbopack production chunks from Next.js 15.3
and later, Browserify, Metro, Closure ModuleManager, SystemJS, esbuild/Bun
helper-based bundles, and AMD/UMD wrappers. Scope-hoisted
Rollup/Vite-style output is handled by the default heuristic fallback. For
supported ncc output, Wakaru extracts the webpack module table and preserves
its inline startup as `entry.js`; separately emitted asset files remain
external to the recovered JavaScript modules. ncc `.mjs` output uses a
top-level runtime and is not structurally split.

Webpack string module IDs keep their safe relative resource path, but emitted
JavaScript never keeps a misleading non-JavaScript filename. IDs ending in
`.js`, `.mjs`, `.cjs`, `.jsx`, `.ts`, `.tsx`, `.mts`, or `.cts` retain that
extension; every other or extensionless resource appends `.js` (for example,
`src/style.less` becomes `src/style.less.js`). Loader queries and URL fragments
are removed from filesystem names, and modules that then collide receive
stable numeric suffixes before consumer references are synthesized.

Every module filename is made writable on Windows, on every platform, so one
input gives the same output tree everywhere: the characters `<>:"|?*` and
ASCII control characters become `_`, a trailing dot or space becomes `_`, and
a reserved device name (`con`, `nul`, `com1.js`) gets a leading `_`. This
covers a path from the bundle, a name built from a module id (`node:fs` gives
`module-node_fs.js`) or from a minified binding (`con` gives `_con.js`), and
the name of an input that is not a bundle (`<stdin>` gives `_stdin_`).
Import specifiers between emitted modules use the same names.

In normal multi-input unpack, a heuristic scope-hoisted ESM input or structural
esbuild ESM chunk keeps its original safe relative input path as its public
entry filename. Generated children are namespaced beneath that filename's stem
(for example, `assets/index-<hash>.js` with children below
`assets/index-<hash>/`). This preserves sibling static imports, re-exports,
namespace imports, and dynamic imports that still address the physical input.
Plain passthrough inputs keep their relative directory structure too, so
same-named files from different directories coexist and sibling imports
between inputs stay resolvable. Parent-relative invocations (`wakaru --unpack
../dist/*.js`) drop the traversal prefix and keep the in-bounds remainder.
Generated modules yield to these reserved physical-input paths during collision
deduplication. Two physical ESM identities that normalize to the same path
(including a plain input colliding with a facade) fail as ambiguous instead of
silently suffixing either identity. Script-loaded bundle inputs do not reserve
their physical filenames. `--raw` skips the readability pipeline, so `--level`
does not apply to it. Modules from a scope-hoisted split (esbuild, Bun, Vite,
Rollup) are still normalized so they link as ESM: `UnEsm` runs at its minimal
level together with the rules it needs, which add braces to single-statement
bodies and split sequence statements, chained assignments, and multi-declarator
`var` statements. Modules of other formats are printed as extracted. Raw output
retains provisional extraction names, and does not apply public-path
reservations or promise a usable module graph.

`--unpack=inspect` recursively retains fine-grained scope-hoist boundaries,
including synthetic clusters whose emitted ESM imports form a cycle. The
resulting module graph may not preserve the bundle's initialization order and
must not be treated as executable reconstruction; the CLI always prints a
warning for this mode. `--raw` remains independent: without it Wakaru still
runs the normal readability pipeline over each inspection module. Normal
`--unpack` splits such a bundle into consecutive pieces that evaluate in
source order and import each other without a cycle.

With `--provenance`, fine modules split from the same oversized write component
also receive identical optional `context_ranges`. These ranges identify a
coarse evidence-pooling context in the original input; they do not assert that
the children came from one source package. Normal output and ambiguous
synthetic entries omit the field.

For ordinary Browserify numeric module tables, unambiguous dependency-map
request paths become readable output filenames. Missing or conflicting hints
retain the stable `module-<id>.js` fallback; entry names remain stable and
case-insensitive path collisions receive numeric suffixes.

Cocos Creator 2.x project-script bundles using `window.__require` are handled
as Browserify-family output. String-keyed factories are emitted as named
modules, local dependency-map targets are rewritten to those filenames, and
`cc._RF.push/pop` registration calls are preserved, including when production
compression combines them into comma sequences. Dependencies delegated to
another previously loaded Cocos bundle remain unresolved in single-file mode.

Metro plain JavaScript bundles are split from their `__d(...)` module table and
`__r(...)` startup calls, including prefixed definition globals, minified
factory parameters, and dynamic dependency-map metadata. Indexed/file RAM
bundles and Hermes bytecode are not JavaScript AST inputs and remain out of
scope.

Closure Library ModuleManager responses are split at guarded module segments,
using `/*_M:id*/` annotations and `_ModuleManager_initialize(...)` metadata to
validate identities and served order. The outputs remain shared-namespace
fragments: Wakaru preserves the shared top-level/wrapper bootstrap and loader
calls but does not fabricate ESM imports from ModuleManager dependency edges.
If an unguarded statement cannot be placed without guessing, structural
detection leaves the response unsplit; explicit-file fallback preserves the
input intact.

## Decode a React Server Components payload

```bash
wakaru rsc payload.rsc -o rsc.json                # a raw RSC payload
wakaru rsc page.html -o rsc.json                  # a saved Next.js page
wakaru rsc captured-flight.js                     # prints the JSON to stdout
```

`rsc` is experimental: its output can change in any release. It reads a React
Server Components payload (React's Flight wire format) and prints it as JSON.
It is not part of the decompile pipeline: a payload is data, not JavaScript
source, so no rule runs and nothing is decompiled.

The input is either a raw payload, as a `?_rsc=` request returns it, or a page
or script that holds Next.js `self.__next_f.push(...)` calls. Input that starts
with a row header (`1:`, or `:` for a hint row without an id) is a raw payload.
Anything else is searched for push calls; in a page (input that starts with
`<`), only `<script>` elements are searched. The calls are unescaped and
concatenated before decoding. The `format` field says which input was read:
`raw` or `next.__next_f`, and `next_entries` counts the push calls by kind.
Input that is neither fails with an error.

The output is `rows`, `assets`, and `problems`. Each row carries its `id` in
hex, as `$L1a` references spell it (`null` for a row written without one, such
as a React 19 hint), its `tag` letter (`null` for a model row), a `kind`
(`model`, `module-reference`, `hint`, `error`, `text`, or `other`), its raw
`payload`, and `json` when React reads the payload as JSON. `assets` lists the
scripts and stylesheets the payload loads, in payload order without repeats:
the chunks of each module reference and the file of each preload or preinit
hint, written as the payload writes them (a `?dpl=` query included). Paths in
model rows, such as an image source, are page content and are not listed.
When the input is a page, `scripts` lists the `src` of each `<script>`
element in page order without repeats: the bundler runtime (`webpack-*.js` or
`turbopack-*.js`), `main-app-*.js`, polyfills, and framework chunks a page
loads this way are not named in its payload, so `assets` alone misses them.
For a raw payload or a script, `scripts` is empty. Download the files in
`assets` and `scripts` and pass them to `--unpack`. `problems` lists the
rows and push calls that did not decode, with the byte offset each starts at;
`location` says whether the offset counts into the input (`capture`) or into
the Flight payload (`payload`). The rest of the output is still written, so a
capture cut mid-row loses only the tail.

Tag letters and framing follow React's client parser: a row is
`<hex id>:<tag><payload>`, a row with no tag is a JSON model, and the
length-prefixed rows (`T`, `A`, `O`, `o`, `b`, `U`, `S`, `s`, `L`, `l`, `G`,
`g`, `M`, `m`, `V`) are read by their length in bytes, so a text row may hold
newlines. Model rows keep React's `$` references (`"$L3"`, `"$undefined"`) as
plain strings: `rsc` decodes the transport, not the React tree it describes.
`__NEXT_DATA__`, build IDs, and manifest files are not collected yet; this
command only decodes the Flight stream.

## Formatter

```bash
wakaru input.js --formatter -o output.js
wakaru bundle.js --unpack --formatter -o out/
```

`--formatter` runs a final formatting pass after decompilation. Off by default.

With `--emit-source-map`, each map is rewritten to describe the formatted
output. Mappings at code the formatter removed (such as dropped parentheses)
are dropped. If a map cannot be carried across formatting, that file is
written unformatted with its original map, and Wakaru prints a warning.

## Source maps

```bash
wakaru input.js --source-map input.js.map -o output.js
wakaru bundle.js --unpack --source-map bundle.js.map -o out/
wakaru input.js --emit-source-map -o output.js    # emit output .map alongside decompiled file
```

Input source maps enable identifier recovery and import deduplication. Each
binding takes the original name most of its identifiers map to, kept unique
among the bindings of its scope with a `_2`, `_3` suffix. A name that would
change which binding any identifier refers to is not applied.

With `--unpack`, the input must be one JavaScript file, the one the map
describes; a directory, stdin, several inputs, a container such as a Bun
executable, and `--raw` are rejected. Each module reads the map through the
positions its extractor recorded in the bundle. Code the unpacker or the rules
synthesized (imports, exports, runtime glue) has no such position and keeps
its name.

With `--unpack=inspect`, the map also splits a module that concatenates
several original files (webpack's module concatenation) into one module per
file, at the path the map names (`webpack://app/./src/api.ts` becomes
`src/api.js`). The module keeps its filename and imports the others in their
original order. Code a minifier moved between files stays where it ended up,
and the split modules may not run in the bundle's order, like the rest of
`--unpack=inspect` output.

`--emit-source-map` writes a `.map` file alongside each decompiled JavaScript
output file, mapping the output back to the input. Vue SFC sidecars from
`--vue-sfc` do not get source maps. Unlike input `--source-map`, this option is
supported with `--unpack`.

With `--unpack`, each module's map points into the bundle it was extracted
from. Code the unpacker or the rules synthesized (imports, exports, runtime
glue) has no input position and stays unmapped. Unpack maps do not embed the
bundle in `sourcesContent`, because every module's map would repeat it;
single-file maps embed the input. Columns count UTF-16 code units, as the
source map format requires. Each map names its input by a path relative to
the map file, which is how source map consumers resolve `sources`; an input
without a file on disk (stdin, a Bun executable member) keeps its name.

## Vue SFC recovery

```bash
wakaru input.js --vue-sfc -o output.js
wakaru input.js --vue-sfc -o App.vue
wakaru custom/target.min.mjs --vue-sfc -o out/renamed.mjs
wakaru bundle.js --unpack --vue-sfc -o out/
```

`--vue-sfc` is an experimental, best-effort Vue 3 render recovery path. In
single-file mode without `-o`, stdout remains decompiled JavaScript. Use an
output path to write recovered Vue files.

With `-o`, `.vue` paths are Vue-only: `-o App.vue` writes the recovered SFC and
errors if recovery fails. Other output paths are JavaScript-primary: Wakaru
writes normal decompiled JavaScript to the requested path and, when Vue
recovery succeeds, also writes a sibling `.vue` sidecar named from the input
filename. For example, `custom/target.min.mjs --vue-sfc -o out/renamed.mjs`
writes `out/renamed.mjs` and `out/target.min.vue`.

In unpack mode, `--vue-sfc` is additive: every module still gets JavaScript
output, and recovered Vue render modules also get sibling `.vue` artifacts.
See [vue-decompile.md](vue-decompile.md) for the supported recovery scope and
[vue-sfc-recovery-status.md](vue-sfc-recovery-status.md) for current gaps and
follow-up targets.

## Extract original sources

```bash
wakaru extract input.js.map -o src/
```

Writes files embedded in the source map's `sourcesContent` to disk.
Each `sources` entry is treated as untrusted: the `webpack://` and
`webpack-internal://` schemes, leading slashes, `..` components, and a drive
at the start of the path (`C:\src`, `/C:/src`; a letter and a colon there
always reads as a drive) are dropped, with `/` and `\` both counted as
separators, so every file lands under the output directory. The rest of each
name is made writable on Windows the same way as a module path from a bundle
(a later `:` becomes `_`). Entries that collide (including by case) get a
`_2`, `_3`, … suffix instead of overwriting each other, as with `--unpack`.

An entry that cannot be written safely is skipped with a warning on stderr,
and the other entries are still written: one that would follow a symlink out
of the output directory, and one whose name another entry needs as a
directory (or the reverse). The command fails only when every entry is
skipped, or when a write itself fails.

## Rewrite level

Wakaru offers three rewrite levels so you can choose the right tradeoff for your use case:

| Level | When to use |
|-------|-------------|
| `minimal` | You need near-zero semantic changes — only safe, obvious transforms. Good for auditing or diffing where behavioral fidelity matters most. |
| `standard` | Default. Balanced readability and correctness for most use cases. |
| `aggressive` | You just want to read the code. Enables stronger intent-recovery heuristics that produce cleaner output but may alter edge-case behavior. |

```bash
wakaru input.js --level minimal
wakaru input.js --level standard      # default
wakaru input.js --level aggressive
wakaru input.js --dce                 # remove all dead code (full reachability sweep)
```

By default, only transform-induced dead code is removed; pre-existing dead code
in the input is preserved. `--dce` opts into a full reachability sweep.

The semantic contract behind the levels — which named assumptions each level
may rely on — is documented in
[rewrite-assumptions.md](rewrite-assumptions.md).

## JSON output

```bash
wakaru bundle.js --unpack --json -o out/    # machine-readable JSON to stdout
echo 'var a=1;' | wakaru --json             # single-file JSON (includes code)
```

`--json` writes structured JSON to stdout instead of human-readable summaries.
Warnings and errors are included in the JSON object. Useful for CI pipelines
and tooling integration. In unpack mode, each module includes an artifact
`kind` such as `javascript` or `vue_sfc` and a `status` such as `decompiled`,
`recovered_vue_sfc`, or `vue_sfc_fallback_js` for likely-Vue modules that
could not be recovered as SFC output.

## Exit status and failed modules

Wakaru exits nonzero for a fatal error, such as invalid arguments or an I/O
failure, and when any warning is error-class (`is_error: true` in JSON). An
error-class warning does not stop the run: Wakaru still writes every artifact,
`provenance.json`, and the JSON object, then prints the affected modules to
stderr and exits nonzero. A module that reports `decompile_failed` keeps its
extracted code without readability rewrites.

In unpack JSON, `total` counts modules and `failed` counts distinct modules
with at least one error-class warning, of any kind. `failed > 0` therefore
always comes with a nonzero exit. When `failed` is below `total`, the other
modules are still usable; the exit status alone does not separate that partial
result from a run that produced nothing.

| Error-class (`is_error: true`) | Non-error |
|---|---|
| `raw_normalization_failed`, `fact_collection_failed`, `webpack_factory_recovery_failed`, `decompile_failed`, `duplicate_declaration`, `output_parse_recovered`, `output_parse_failed` | `input_parse_recovered`, `tdz_violation`, `import_cycle`, `cross_module_class_call`, `commonjs_export_unrecovered`, `commonjs_require_unrecovered`, `commonjs_require_of_esm`, `commonjs_exports_escape`, `missing_imported_name`, `es_source_kept_commonjs`, `runtime_residual`, `gtm_unsupported_escape`, `bundle_split_refused`, `lazy_helper_import_unresolved` |

`duplicate_declaration`, `es_source_kept_commonjs`, and the `output_parse_*`
checks run only with `--diagnostics`. Without it, Wakaru does not re-parse emitted modules, so a
zero exit does not prove that every output file parses.

## Machine-readable output compatibility

Within one major version, these outputs change only by addition:

- the `wakaru --version` line, `wakaru <version>`;
- the `--json` object on stdout, for single-file and unpack runs;
- `provenance.json`;
- the exit status rules in the previous section.

Addition means two things. Any object can gain a new field. A string field
that names a category can gain a new value: module `kind` and `status`,
warning `kind`, `safety`, `detected_formats` entries, and the provenance
`format`, `strategy`, and `extraction`. An existing field keeps its name,
type, and meaning, and is never removed. Optional fields such as
`source_filename` and `context_ranges` stay absent when they do not apply.

Consumers should ignore fields they do not know, and treat an unknown category
value as unknown rather than as a parse error. Removing or renaming a field,
or changing its type or meaning, needs a new major version.

Recovered module code is not covered: any release can change it. Pin an exact
version only when you need byte-identical module output. Human-readable output
on stderr is not covered either. `debug` subcommands follow
their own [compatibility policy](cli-debug.md#compatibility-policy).

## Run under a memory limit

The `wakaru` command that npm installs is a Node.js script that starts the
platform binary. Node reserves a large block of virtual address space when it
starts, so under an address-space limit (`prlimit --as`, `ulimit -v`) Node
can fail before Wakaru runs. Under such a limit, run the platform binary
directly. It does not need Node:

- from an npm install: `node_modules/@wakaru/cli-<platform>-<arch>/wakaru`
  (`wakaru.exe` on Windows), or the path that
  `require.resolve("@wakaru/cli-linux-x64/wakaru")` returns;
- from [GitHub Releases](https://github.com/pionxzh/wakaru/releases): the
  binary in the archive for your platform.

Wakaru recovers modules in parallel, one worker thread per CPU core. Set
`RAYON_NUM_THREADS=1` to recover one module at a time, which lowers peak
memory. Peak memory grows with the largest module, not with the whole input:
a bundle that Wakaru does not split is one large module. With several inputs,
each worker also detects and splits one input at a time, largest first, so
the largest inputs are in memory together while they are split; one thread
splits them one after another.

Under an address-space limit, Wakaru shrinks its thread stacks to fit. An
expression nested thousands of levels deep can then overflow the stack and
abort. `RAYON_NUM_THREADS=1` leaves each thread a larger stack.

## Diagnostics and profiling

```bash
wakaru input.js --diagnostics                  # post-transform diagnostic checks to stderr
wakaru input.js --profile trace.json           # Chrome trace (open with chrome://tracing)
wakaru input.js --profile trace.json --profile-rules  # include per-rule spans
```

With `--diagnostics`, emitted declaration checks report `var` conflicts with
`let`, `const`, classes, or imports, including `var` declarations hoisted through
nested blocks. These are error-class `duplicate_declaration` warnings and make
the command exit nonzero. Repeated `var` declarations and legal inner-scope
shadowing do not count as conflicts.

Unpack also reports a non-error `cross_module_class_call` warning, with or
without `--diagnostics`, when a module still invokes an imported constructor
with `.call`/`.apply` after the providing module was allowed to become a
class because that call was expected to become `super()`. The named module may
throw `Class constructor … cannot be invoked without 'new'` at runtime. Rerun
with `--level minimal`, which keeps every cross-module `.call`/`.apply` target
a function.

Decompile and unpack both report a non-error `commonjs_export_unrecovered`
warning, with or without `--diagnostics`, when an output module has ESM
`import` or `export` declarations but still reads or writes an export through
`exports` or `module.exports`. ESM has no `exports` binding, so each such access
throws a `ReferenceError` when it runs. The message lists the export names in
first-appearance order; `exports` or `module.exports` in the list means the
whole object is still used as a value. Output that stayed CommonJS (no `import`
or `export`) does not get this warning, and neither do a direct
`typeof exports` probe or other `module` members such as `module.hot`.

A module that would come out as ESM with a `require` call left in it stays
CommonJS instead, since ESM has no `require`. Decompile and unpack report a
non-error `commonjs_require_unrecovered` warning, with or without
`--diagnostics`, when an ESM output module still calls `require` anyway: a
call a later unpack stage was expected to turn into an import. The message
lists the required specifiers, and each call throws a `ReferenceError` when
it runs. A webpack loader call whose module id no input links, numeric or
string, is not reported here: `runtime_residual` reports it.

Unpack reports a non-error `commonjs_require_of_esm` warning, with or without
`--diagnostics`, when a module that stayed CommonJS requires a module
recovered as ESM whose namespace differs from the CommonJS value it replaced.
`require` of an ES module returns its namespace. Unpack first rewrites the
reads it can: `.default` for a provider that was `module.exports = v`, per
use when the provider also has named exports, a local interop helper
dropped for a provider that marked itself `__esModule`, and `.default` where
webpack's `require.n` getter of such a provider was read. The warning names
what is left and why: the replaced `module.exports` value used as a value or
through an unknown read, or a marked provider whose default was read
through an interop. Node (since v22.12 and v20.19) adds `__esModule` to the
namespace of a module with a default export, so an interop still in the
output reads that default and is not reported. What is reported is an
interop that is gone (`UnWebpackInterop` removed `require.n`) where the
provider replaced `module.exports` or a read of it cannot be found again, or a
provider without a default export. A provider that a module of the input writes to
(`p.x = v`, `delete p.x`, `Object.assign(p, …)`, or a function of the same
module that writes the value passed to it) stays CommonJS, so the write lands
where it did. The exception is a provider whose only export is one
`module.exports = v`, when every write goes to `v` itself, not to `default`
or `__esModule` and not through an interop helper: it becomes
`export default v`, and a consumer that stays CommonJS reads
`require(p).default`, the same `v`. A write to a provider that writes named exports only, or that
marked itself `__esModule`, is reported here only when unpack could not read
the call's uses (a call a detector built without a source position): the
namespace is not extensible, so the write throws in strict code and is lost
in sloppy code.

Unpack reports a non-error `commonjs_exports_escape` warning, with or without
`--diagnostics`, when a module passes a provider's CommonJS exports object to
a function unpack does not follow, one in another module (other than an
interop helper that module is proven to export) or one it cannot identify,
and that provider is now
an ES module read through its namespace. If that function writes to the
object, the write throws when it runs. A function in the same module is
followed: if it writes the parameter, the provider stays CommonJS instead.

Unpack reports a non-error `missing_imported_name` warning, with or without
`--diagnostics`, when an ESM output module imports or re-exports a name that
the sibling ESM output module it names does not export. Node fails to link
such a module (`does not provide an export named …`), so none of the module
graph that imports it runs. A sibling with no `import` or `export` is
CommonJS to Node and is not checked; neither is a name that may come through
its `export *`, except `default`, which never does. `debug validate` reports
the same defect as a finding, with star exports resolved.

Unpack reports a non-error `lazy_helper_import_unresolved` warning, with or
without `--diagnostics`, on an input that looks like it uses a lazy-module
helper imported from a relative path that names none of the inputs: it
initializes a binding with a call of the imported name on a function, arrow,
or one-method object (`var x = e((exports, module) => { … })`) and also calls
that binding with no arguments (`x()`), or it calls the inlined form
`e((exports, module) => { … })()` at top level. A component wrapper whose
result is never called bare (`var C = defineThing({ setup() {} })`) gets no
warning. With code splitting, those bundlers put `__commonJS` and `__esm`
in a shared chunk, and an input is split by an imported helper only when the
chunk it comes from is passed in the same run and proves it. The message
names the imported names and the specifier. Passing that chunk, or the
directory that holds it, may split the input.

With `--diagnostics`, decompile and unpack report a non-error
`es_source_kept_commonjs` warning for a module that stayed CommonJS although
its input looks like the output of an ES module source (webpack's
`require.r`/`require.d`, an `__esModule` marker, a getter definition on
`exports`, or a require read through `.default`, `(0, require(x).y)()`, or
swc's `_(require(x))`), and that keeps a require running on every evaluation
of its body. Such a module is an ES module source whose transpiled shape
Wakaru does not convert yet. The message lists the evidence and each kept
require with its position: `top-level`, `function`, or `conditional`. A
module whose kept requires all sit in a function or a conditional position
wrote them itself and is not reported.

Unpack reports a non-error `runtime_residual` warning when a module keeps a
bundler runtime call that the split output does not define. Today these are
Turbopack runtime members without a module-graph meaning, such as chunk
loading (`__turbopack_context__.L(...)`), path resolution
(`__turbopack_context__.P(...)`), or the host `require`
(`__turbopack_context__.t`), and the webpack lazy-load members `require.e`
and `require.t` of an `import()` that Wakaru did not restore: its chunk was
not among the inputs, or the module it loads was recovered in a shape no
`import()` reads the same way. The message names the first such member. The
rest of the module is recovered; that call would throw if executed.

Unpack also reports `runtime_residual` for a webpack module that keeps
`require(id)` calls whose module id the split output does not link, numeric
(`require(17)`) or string (`require("q1tI")`, a hashed or named id). The
message lists each id with the reason: in no input, in an opaque module, or
in several modules of the build. Passing the chunk that holds the module, or
only one copy of it, links the call. A loader behind a chunk load
(`require.e(chunk).then(() => require(id))`) is covered by the `require.e`
report instead.

Unpack also reports `runtime_residual` for a webpack 5 module shared by
several entry runtimes that keeps its tests of the runtime id
(`require.j == 23`, `/^(23|695)$/.test(require.j)`). Wakaru folds those
tests when every runtime of the build among the inputs takes the same
branches. The message says why it did not: no runtime of the build is among
the inputs, or the runtimes take different branches. Passing the entry file
that holds the runtime folds them in the first case.

## Overwrite protection

Wakaru refuses to overwrite existing files unless `--force` is passed.
