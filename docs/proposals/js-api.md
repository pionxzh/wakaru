# JavaScript API

Status: **PROPOSED.** Direction agreed with the maintainer: ship a Node.js
API that runs the installed CLI binary as a child process, publish the WASM
build as experimental, and add a native (napi-rs) backend later only if call
latency becomes a measured problem. Not started. The open questions at the
end need answers before implementation.

## Problem

v1 has no JavaScript API. The only supported surfaces are the CLI and the
Rust crate. Public projects still depend on the v0 packages
(`@wakaru/unminify`, `@wakaru/unpacker`) to call Wakaru from code. Those
packages have not been updated in years, and their ESM build has a broken
`prettier` import, so callers load the CJS build through `createRequire`.

The observed call patterns:

- one step in a Node pipeline: string in, string out, followed by Babel
  passes or LLM renaming;
- server-side use: an SSR route or a local HTTP bridge;
- a per-call timeout and a concurrency cap around every call.

Some callers also run a hand-picked subset of rules. v1 does not offer that:
rule names and rule selection stay private (see
[public-api.md](../public-api.md#not-public)). `level`, `dce`, and
`formatter` are the supported knobs.

## Decision: child process first

Two backends were compared:

| | Child process (`wakaru --json`) | napi-rs native addon |
|---|---|---|
| Build and release | No new artifacts. Reuses the five platform binaries. | A `.node` file per platform; larger install. |
| Per-call cost | Process start, plus JSON and file I/O for large strings. | In-process; lowest latency. |
| Failure isolation | Stack overflow, OOM, and timeouts kill only the child. A timeout is `kill()`. | Stack overflow and OOM abort the host Node process. Panics can be caught; aborts cannot. |
| Stack and `RLIMIT_AS` handling | Already done by the CLI. | Must be rebuilt in the addon: own large-stack thread and Rayon pool. |
| API reach | Limited to what the CLI exposes. In-memory multi-input unpack needs temp files. | Full: `UnpackJob` intake, progress, cancellation between modules. |

Wakaru's typical call is heavy. Unpacking a real bundle takes seconds to
minutes, so process start is noise, and isolation protects callers that run
untrusted or very large inputs. The case where the addon wins is many small
`decompile` calls, one per file.

So the first version uses the child process. The JS types do not expose the
backend, so a napi backend can replace it later without a caller change.
Revisit trigger: users report per-call latency on many small inputs. At that
point compare napi with a long-lived child process (the esbuild model: one
process, a stdin protocol), which removes start cost and keeps isolation.

## Package

The API ships in the existing packages; no new package. `@wakaru/cli` gains
a `main`/`exports` entry, and the `wakaru` alias package re-exports it, so
`import { decompile, unpack } from 'wakaru'` works. The binary is resolved
with the same platform table as `npm/bin/wakaru`; a `WAKARU_BINARY`
environment variable overrides it.

## API sketch

Field names follow the CLI JSON, converted to camelCase. The compatibility
rules of [cli.md](../cli.md#machine-readable-output-compatibility) carry
over: fields and category values are only added within a major version.
Recovered code is not covered.

```ts
type Level = 'minimal' | 'standard' | 'aggressive'

interface CommonOptions {
  level?: Level          // default 'standard'
  dce?: boolean          // full reachability sweep (--dce)
  formatter?: boolean    // --formatter
  diagnostics?: boolean  // --diagnostics: adds output-parse checks
  signal?: AbortSignal   // kills the child process
  timeout?: number       // ms; kills the child process
}

interface Warning {
  filename: string
  kind: string           // e.g. 'decompile_failed'; open set
  isError: boolean
  message: string
}

interface DecompileResult {
  code: string
  warnings: Warning[]
  elapsedMs: number
}

declare function decompile(code: string, options?: CommonOptions): Promise<DecompileResult>

interface InputFile {
  filename: string       // normalized relative path; '..' and roots rejected
  code: string
}

interface ModuleOutput {
  filename: string
  kind: string           // 'javascript' | 'vue_sfc'; open set
  status: string         // 'decompiled' | ...; open set
  code: string
  sourceFilename?: string
}

interface UnpackOptions extends CommonOptions {
  mode?: 'auto' | 'strict' | 'inspect'   // --unpack=<mode>
}

interface UnpackResult {
  detectedFormats: string[]
  safety: string
  modules: ModuleOutput[]
  warnings: Warning[]
  total: number
  failed: number
  elapsedMs: number
}

declare function unpack(
  input: string | InputFile[],   // a string is one input named 'bundle.js'
  options?: UnpackOptions,
): Promise<UnpackResult>
```

### Behavior

- `decompile` pipes the code through stdin and reads `code` from the JSON.
- `unpack` writes the inputs into a fresh temp directory, runs
  `wakaru <dir> --unpack[=mode] --json -o <out>`, reads each module's file
  from `<out>` by its `filename`, and removes both directories. Directory
  input follows the CLI's scan rules: only `.js`, `.mjs`, and `.cjs` files
  are inputs.
- Error-class warnings do not reject the promise. The CLI exits nonzero but
  still writes every module and the JSON; the result carries them, and
  `failed` counts the affected modules. This matches the CLI contract.
- The promise rejects only for a fatal failure (no JSON on stdout), an
  abort, or a timeout. The error carries the exit code and stderr.

### Out of scope for the first version

Input source maps (`--source-map`), emitted source maps, `provenance.json`,
`--raw`, Bun executables, GTM containers, RSC payloads, and `debug`
subcommands. Each can be added later as an option or a namespace without a
breaking change.

## Gap in the CLI contract

A fatal error under `--json` prints plain text to stderr and nothing to
stdout. For example, an input that does not parse:

```
Error: failed to parse <stdin>: Error { error: (19..19, TS1109) }
```

The wrapper can only pass that text through. Decided: under `--json`, a
fatal error also writes `{"error": {"kind": "...", "message": "..."}}` to
stdout. This adds output where there was none, so it fits the additive
compatibility rule. It lets the wrapper reject with a typed error instead of
parsing stderr. It ships together with the API: the error kinds become part
of the JS contract, so they are settled in the first version. The `kind`
values are an open set, like warning kinds.

## WASM

Publish `crates/wasm` as `@wakaru/wasm`, marked experimental. It covers
browser and extension tools, WebContainers, and platforms without a prebuilt
binary (musl, armv7, FreeBSD); those currently get `Unsupported platform`.

Before publishing:

- Enable `wasm-opt` and measure the size. The current unoptimized build is
  about 24 MB, too large for most edge runtimes.
- Align its exported types with the API sketch above where they overlap.
- Document the limits: single-threaded, slower than native, a fixed stack,
  and a 4 GiB memory ceiling, so large bundles may fail.

Whether the Node API falls back to WASM on an unsupported platform is a
later decision; it depends on how the experimental package is used.

## v0 migration

- Run `npm deprecate` on `@wakaru/unminify` and `@wakaru/unpacker` with a
  message that points to `wakaru`.
- Document the mapping in the README: `runDefaultTransformationRules({ source })`
  → `decompile(source)`; `unpack(source)` → `unpack(source)`.
- Rule-subset calls (`runTransformationRules(file, rules)`) have no
  equivalent. The migration note says so and names `level` as the knob.

## Open questions

1. Default `timeout`: none (caller decides), or a large default?
2. Does the result include `provenance` in the first version? It is cheap
   here (`--provenance` writes a file) and Inspect-style callers want it.
3. Test layout: a Node test suite in `npm/` that runs against the release
   binary in CI, on all five platforms or on Linux only?
