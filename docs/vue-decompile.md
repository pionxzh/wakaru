# Vue Decompile

Wakaru's Vue support is a no-sourcemap, best-effort recovery path for generated
Vue 3 render modules. It does not parse original `.vue` single-file components;
instead it decompiles JavaScript first, recognizes Vue runtime helper calls, and
prints a reconstructed SFC-like artifact with Wakaru's own template printer.
This feature is experimental; see `docs/vue-sfc-recovery-status.md` for the
current status, known gaps, and follow-up targets.

Run:

```bash
cargo run -p wakaru-cli -- input.js --vue-sfc -o output.js
cargo run -p wakaru-cli -- bundle.js --unpack --vue-sfc -o unpacked/
```

In single-file mode without `-o`, stdout remains decompiled JavaScript.
Use an output path to write recovered Vue files.

With `-o`, only `.vue` output paths are Vue-only. `-o App.vue` writes the
recovered SFC and returns an error if the input cannot be recovered as Vue.
All other output paths are JavaScript-primary: Wakaru writes decompiled
JavaScript to the requested path, and when Vue recovery succeeds it also writes
a sibling `.vue` sidecar. The sidecar name comes from the input filename with
the final suffix replaced by `.vue`; for example,
`custom/target.min.mjs --vue-sfc -o out/renamed.mjs` writes
`out/renamed.mjs` and `out/target.min.vue`. Source maps, when requested, are
emitted only for the JavaScript artifact.

In unpack mode, `--vue-sfc` is additive: every module still gets a JavaScript
artifact, and recoverable Vue render modules also get a sibling `.vue`
artifact. The JavaScript artifact for a recoverable Vue module is named with a
`.vue.js` suffix so the recovered SFC can use the original `.vue` filename.
Modules that look like Vue render modules but cannot be recovered stay as
JavaScript fallback artifacts.

`--vue-sfc` intentionally does not work with `--raw`, because raw unpack output
skips the normal decompile pipeline that normalizes imports, aliases, and
render calls before Vue recovery runs.

Vue recovery parses the decompiled JavaScript into its own analysis copy.
Before matching, it turns every function expression that could be an arrow
(no own `this`, `arguments`, `new.target`, name, or generator) back into an
arrow, outside object property values. The template compiler emits render
functions, slots, and handlers as arrows, and an ES5-lowered build turns them
into functions that the JavaScript output keeps, because the pipeline's
`ArrowFunction` converts only values it can prove are never constructed. The
copy is never emitted as JavaScript.

## Playground preview

In the browser playground, enable the experimental **Vue SFC** switch after
pasting generated Vue 3 render JavaScript. Successful recovery adds a **Vue
SFC** tab to the output pane while keeping the normal **JavaScript** output
available. If the input is not recoverable, the playground stays on JavaScript
and reports **Not recovered** instead of emitting a partial SFC.

The preview displays recovered SFC source for inspection; it does not execute
the recovered script or render the component. Source mappings continue to
apply only to the JavaScript tab. Shared playground links preserve whether Vue
SFC recovery is enabled.

## Current Recovery Scope

Supported shapes:

- Vue 3 imports from `"vue"` after the normal decompile pipeline.
- `export function render(...)` modules.
- Vue compiler output with an `__isScriptSetup`-marked `setup(...)` method and a
  separate render function, including setup imports, declarations, top-level
  effects, and removal of compiler-only expose/return plumbing.
- Root `createElementBlock(...)` / `createElementVNode(...)` calls, including
  transparent `Fragment` children.
- Hoisted object props such as `_hoisted_1 = { class: "card" }`.
- Static string children.
- Static content the compiler lifts out of the render path: vnodes and children
  lists hoisted to module constants (Vue 3.4 and earlier), vnodes cached in the
  render function (Vue 3.5), and `createStaticVNode(...)` markup in either place.
  This includes components with `<style scoped>`. The scope id (`data-v-...`) that
  the compiler adds is left out.
- `toDisplayString(...)` text interpolation.
- Basic static attributes, dynamic `:class` / `:style`, and `@event`
  attributes, including cached compound-assignment handlers, destructured
  vnode-hook parameters, and `withModifiers(...)` / `withKeys(...)` event
  modifiers.
- `v-if` / `v-else-if` / `v-else` from Vue conditional render branches.
- `v-for` from `renderList(...)` fragment children, with collision-safe fallback
  names for nested list parameters.
- Component vnodes from `resolveComponent(...)` + `createVNode(...)` /
  `createBlock(...)`, including default and named component `v-model` pairs
  from `prop` + `onUpdate:prop`, plus component model modifier props such as
  `modelModifiers`.
- Dynamic component vnodes from `resolveDynamicComponent(...)` as
  `<component :is="...">`.
- Vnode calls with a single argument from a runtime chunk, such as
  `createVNode(Component)`. Their shape matches `toDisplayString(value)`, so the
  position decides: after `openBlock()`, or as an item of a children list.
- Vue's own components (`Transition`, `TransitionGroup`, `Teleport`,
  `KeepAlive`, `Suspense`) imported from a bundled runtime chunk. The runtime
  chunk's source names them; without it, only props that are specific to
  transitions do. They are written without an import.
- Components in the same file as the Vue runtime, as in an app that is bundled into
  one file. Hand-written render functions there, such as those of `RouterLink`,
  are not recovered. Their `<script setup>` imports Vue's public functions from
  `vue`. The definitions identify them, by the internal classes and property names
  that they use.
- Components that a minifier wrote into the only place that uses them, such as
  `createApp({ ... })` or a list of routes, when that is not inside a function.
- Component names from the file name of an imported chunk, such as `UserCard` from
  `./UserCard-AbCdEfGh.js`, when the component does not name itself. A file name
  that is only a hash, or a chunk that several components come from, gives no
  name: the import keeps its own, and `<component :is="...">` is used when that is
  not a tag name.
- Named slots with fallback text from `renderSlot(...)`.
- Runtime directives from `withDirectives(...)`, including `v-model` text
  inputs, `v-show`, directive arguments, modifiers, and custom
  `resolveDirective(...)` bindings.
- Simple component option objects as `<script>export default ...</script>`.

Known gaps:

- Import reconstruction for recovered component dependencies is heuristic. It
  handles common relative component imports, but unresolved or heavily rewritten
  dependencies are left as local bindings instead of fabricated imports.
- The `<script setup>` of a component in the same file as the Vue runtime includes
  the runtime functions that recovery does not identify. These are some less common
  functions, such as `withModifiers` and `normalizeClass`, and functions that a Vue
  version defines in a form that recovery does not know. Runtime functions that
  unpacking moves to a file of their own are imported from that file.
- Dynamic component model arguments.
- Multiple roots and advanced slot scopes beyond the covered fallback case.
- Strong source-name recovery after aggressive minification/mangling when the
  original public names are not present in the generated render code.

Use `scripts/repro/vue-render-matrix/` to reproduce Vue compiler output and
track which generated shapes the current recovery supports. Use
`scripts/repro/vue-docs-examples/` for the official Vue docs examples and
`scripts/repro/vue-public-corpus/` for manual runs against pinned public Vue
builds before distilling misses into neutral regression tests.
