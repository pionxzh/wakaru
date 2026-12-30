#!/usr/bin/env node
// How well wakaru recovers Rolldown output, across the syntax matrices.
//
//   node scripts/repro/rolldown-report.mjs [matrix...] [--samples]
//
// Runs each matrix with `--rolldown` and lists the snippets that fail only
// for Rolldown: its minifier on top of a lowerer whose Terser row recovers, or
// its own lowering where esbuild's or the plain source's row recovers. A
// snippet that fails for every tool is a general gap and is not listed.
// `--samples` prints one lowered/recovered pair per listed snippet.

import { cpus } from "node:os";
import { spawn } from "node:child_process";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { runPool, wakaruCommand } from "./lib/runner.mjs";

const scriptDir = dirname(fileURLToPath(import.meta.url));
const allMatrices = [
  "async-await",
  "array-spread-rest",
  "optional-nullish",
  "common-syntax",
  "class-fields",
  "object-rest-spread",
  "enum",
  "template-literal",
  "parameters",
  "for-of-iteration",
  "class-accessor",
  "conditional-switch",
  "tslib-helpers",
];
const showSamples = process.argv.includes("--samples");
const requested = process.argv.slice(2).filter((arg) => !arg.startsWith("--"));
const unknown = requested.filter((name) => !allMatrices.includes(name));
if (unknown.length > 0) {
  throw new Error(`unknown matrix ${unknown.join(", ")} (available: ${allMatrices.join(", ")})`);
}
const matrices = requested.length > 0 ? requested : allMatrices;

const MINIFIED = "-rolldown-minify-mangle";
const OWN_LOWERING_PEERS = [
  "esbuild-es2015",
  "esbuild-es2015-terser-compress-mangle",
  "source-terser-compress",
  "source-terser-compress-mangle",
];

function runMatrixJson(name, env) {
  return new Promise((resolve, reject) => {
    const child = spawn(
      process.execPath,
      [join(scriptDir, `${name}-matrix/matrix.mjs`), "--json", "--rolldown"],
      { env },
    );
    const stdout = [];
    const stderr = [];
    child.stdout.on("data", (chunk) => stdout.push(chunk));
    child.stderr.on("data", (chunk) => stderr.push(chunk));
    child.on("error", reject);
    child.on("close", (code) =>
      code === 0
        ? resolve(JSON.parse(Buffer.concat(stdout).toString()))
        : reject(new Error(`${name} exited ${code}: ${Buffer.concat(stderr).toString().trim()}`)),
    );
  });
}

function summarize(result) {
  const rowsBySnippet = new Map();
  for (const row of result.rows) {
    const tools = rowsBySnippet.get(row.snippet) ?? new Map();
    for (const tool of row.tools) tools.set(tool, row);
    rowsBySnippet.set(row.snippet, tools);
  }
  const summary = { yes: 0, total: 0, errors: 0, only: [] };
  for (const [snippet, tools] of rowsBySnippet) {
    const failing = [];
    for (const [tool, row] of tools) {
      if (!tool.includes("rolldown")) continue;
      if (row.status !== "yes" && row.status !== "no") {
        summary.errors += 1;
        continue;
      }
      summary.total += 1;
      if (row.status === "yes") {
        summary.yes += 1;
        continue;
      }
      const peers = tool.endsWith(MINIFIED)
        ? [`${tool.slice(0, -MINIFIED.length)}-terser-compress-mangle`]
        : OWN_LOWERING_PEERS;
      if (peers.some((peer) => tools.get(peer)?.status === "yes")) failing.push([tool, row]);
    }
    if (failing.length > 0) summary.only.push({ snippet, failing });
  }
  return summary;
}

const processes = Math.min(4, matrices.length);
const env = {
  ...process.env,
  WAKARU: wakaruCommand(),
  WAKARU_REPRO_JOBS: process.env.WAKARU_REPRO_JOBS ?? String(Math.max(1, Math.floor(cpus().length / processes))),
};
const summaries = new Array(matrices.length);
await runPool(
  matrices.map((name, index) => ({ name, index })),
  async ({ name, index }) => {
    summaries[index] = summarize(await runMatrixJson(name, env));
  },
  processes,
);

let yes = 0;
let total = 0;
matrices.forEach((name, index) => {
  const summary = summaries[index];
  yes += summary.yes;
  total += summary.total;
  const only = summary.only.reduce((sum, { failing }) => sum + failing.length, 0);
  const errors = summary.errors > 0 ? `, ${summary.errors} not produced` : "";
  console.log(`\n## ${name}: ${summary.yes}/${summary.total} Rolldown rows recovered, ${only} fail only for Rolldown${errors}`);
  for (const { snippet, failing } of summary.only) {
    console.log(`- ${snippet}: ${failing.map(([tool]) => tool).join(", ")}`);
    if (showSamples) {
      const [tool, row] = failing[0];
      console.log(`\n  ${tool}\n\`\`\`js\n${row.lowered.trim()}\n\`\`\`\n\`\`\`js\n${row.recovered.trim()}\n\`\`\``);
    }
  }
});
console.log(`\n# ${yes}/${total} Rolldown rows recovered`);
