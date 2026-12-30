#!/usr/bin/env node

import { runMatrix, standardLowerers } from "../lib/runner.mjs";
import { structuralValidator } from "../lib/compare.mjs";

// One small snippet per everyday construct, to see where a producer prints
// something wakaru does not turn back. A snippet counts as recovered only when
// the output matches the source structurally, so style rewrites (a returned
// ternary printed as `if`) also count as misses: compare tools with each other
// rather than reading the total as a recovery rate. Each function is used
// twice, because a minifier inlines a function that is used once.
const cases = {
  "string-literals": `use("a", 'b', "it's", "line\\nbreak");`,
  "object-string-values": `const config = { mode: "dark", "data-id": "x", nested: { kind: "k" } }; use(config); use(config);`,
  "computed-string-member": `function f(o) { return o["data-id"] + o.name + o["class"]; } use(f); use(f);`,
  "typeof-global": `function f() { return typeof window === "undefined" ? null : window.location; } use(f); use(f);`,
  "typeof-local": `function f(x) { if (typeof x === "undefined") return "none"; return typeof x === "string" ? "s" : "o"; } use(f); use(f);`,
  "undefined-compare": `function f(x) { return x === undefined ? 1 : x; } use(f); use(f);`,
  "null-loose": `function f(x) { return x == null ? 1 : x; } use(f); use(f);`,
  "switch-strings": `function f(k) { switch (k) { case "a": return 1; case "b": return 2; case "c": return 3; default: return 0; } } use(f); use(f);`,
  "switch-statements": `function f(k) { switch (k) { case "a": run(1); break; case "b": run(2); break; default: run(0); } } use(f); use(f);`,
  "if-else-chain": `function f(k) { if (k === "a") { run(1); } else if (k === "b") { run(2); } else { run(3); } } use(f); use(f);`,
  "early-return": `function f(a, b) { if (!a) return; if (b) { run(b); return; } run(a); } use(f); use(f);`,
  "while-loop": `function f(n) { while (n > 0) { run(n); n--; } } use(f); use(f);`,
  "for-of": `function f(list) { for (const item of list) { run(item); } } use(f); use(f);`,
  "for-in": `function f(o) { for (const key in o) { run(key, o[key]); } } use(f); use(f);`,
  "for-classic": `function f(list) { for (let i = 0; i < list.length; i++) { run(list[i]); } } use(f); use(f);`,
  "logical-assign": `function f(o) { o.a ||= 1; o.b &&= 2; o.c ??= 3; return o; } use(f); use(f);`,
  "exponent": `function f(a, b) { a **= 2; return a ** b; } use(f); use(f);`,
  "optional-chain": `function f(o) { return o?.a?.b; } use(f); use(f);`,
  "optional-call": `function f(o) { return o.run?.("x"); } use(f); use(f);`,
  "optional-string-key": `function f(o) { return o?.["data-id"]; } use(f); use(f);`,
  "nullish-string": `function f(o) { return o.name ?? "none"; } use(f); use(f);`,
  "destructure-defaults": `function f({ a = 1, b = "x", ...rest }) { return run(a, b, rest); } use(f); use(f);`,
  "array-destructure": `function f(pair) { const [a, b] = pair; return run(a, b); } use(f); use(f);`,
  "spread-call": `function f(...args) { return run("x", ...args); } use(f); use(f);`,
  "object-spread": `function f(o) { return { ...o, kind: "k" }; } use(f); use(f);`,
  "object-spread-seeded": `function f(o) { return { kind: "k", ...o }; } use(f); use(f);`,
  "template-literal": "function f(a, b) { return `hello ${a}, ${b}!`; } use(f); use(f);",
  "tagged-template": "function f(a) { return css`color: ${a};`; } use(f); use(f);",
  "multiline-template": "const text = `one\ntwo\nthree`; use(text); use(text);",
  "computed-object-key": `function f(k) { return { [k]: 1, ["a" + k]: 2 }; } use(f); use(f);`,
  "class-basic": `class A { constructor(x) { this.x = x; } get y() { return this.x; } static make() { return new A("s"); } } use(A); use(A);`,
  "class-extends": `class A extends B { constructor() { super("a"); this.kind = "a"; } run() { return super.run("x"); } } use(A); use(A);`,
  "generator": `function* f(list) { for (const item of list) { yield item; } yield "end"; } use(f); use(f);`,
  "async-function": `async function f(url) { const res = await load(url); return res.json(); } use(f); use(f);`,
  "async-try": `async function f(url) { try { return await load(url); } catch (error) { report("failed", error); } } use(f); use(f);`,
  "async-loop": `async function f(list) { for (const item of list) { await run(item); } } use(f); use(f);`,
  "async-arrow": `const f = async (x) => { await run(x); await run("y"); }; use(f); use(f);`,
  "async-generator": `async function* f(list) { for (const item of list) { yield await run(item); } } use(f); use(f);`,
  "for-await": `async function f(stream) { for await (const chunk of stream) { run(chunk); } } use(f); use(f);`,
  "optional-catch": `function f() { try { run(); } catch { report("x"); } } use(f); use(f);`,
  "try-finally": `function f() { try { return run(); } finally { done("x"); } } use(f); use(f);`,
  "new-map": `function f() { return new Map([["a", 1], ["b", 2]]); } use(f); use(f);`,
  "regex-flags": `const re = /a.b/s; use(re); use(re);`,
  "sequence-returns": `function f(a) { run(a); log("x"); return a; } use(f); use(f);`,
  "booleans": `function f(a) { return a ? true : false; } use(f); use(f);`,
  "infinity": `function f() { return [Infinity, 1000000, 0.5]; } use(f); use(f);`,
  "commonjs-require-string": `const path = require("path"); use(path.join("a", "b")); use(path); use(path);`,
  "define-property": `Object.defineProperty(target, "name", { value: "x" });`,
  "enum-iife": `var Color; (function (Color) { Color[Color["Red"] = 0] = "Red"; Color[Color["Blue"] = 1] = "Blue"; })(Color || (Color = {})); use(Color); use(Color);`,
  "string-enum-iife": `var Mode; (function (Mode) { Mode["Dark"] = "dark"; Mode["Light"] = "light"; })(Mode || (Mode = {})); use(Mode); use(Mode);`,
  "jsx-create-element": `import React from "react"; use(React.createElement("div", { className: "a" }, "text", React.createElement(Foo, null)));`,
  "jsx-runtime": `import { jsx, jsxs } from "react/jsx-runtime"; use(jsxs("div", { className: "a", children: ["text", jsx(Foo, {})] }));`,
};

const snippets = Object.entries(cases).map(([name, source]) => ({ name, source }));
const allSources = snippets.map((snippet) => snippet.source);

runMatrix({
  name: "common-syntax",
  snippets,
  transformers: standardLowerers(allSources),
  ...structuralValidator(),
});
