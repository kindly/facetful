// Input is the unstripped linked module. Binaryen 130's flat declaration
// names are also the names that wasm-split accepts in a split list.
import { readFileSync as read, writeFileSync as write } from "node:fs";
import { execFileSync as run } from "node:child_process";
import { createHash } from "node:crypto";
import { brotliCompressSync, gzipSync } from "node:zlib";
import assert from "node:assert/strict";

const name = process.argv[2];
const input = name + ".linked";
const wat = read(name + ".wat", "utf8");
const calls = new Map(),
  exported = new Map(),
  indirect = new Set();
let current;
for (const line of wat.split("\n")) {
  const def = /^ \(func \$(\S+)/.exec(line);
  if (def) {
    current = new Set();
    calls.set(def[1], current);
  }
  const exp = /^ \(export "([^"]+)" \(func \$([^)]+)/.exec(line);
  if (exp) exported.set(exp[1], exp[2]);
  // Conservatively keep every function pointer, irrespective of signature.
  if (line.startsWith(" (elem ")) {
    assert.match(line, /^ \(elem \$\d+ \(i32.const \d+\) (\$[^ ()]+ ?)+\)$/);
    for (const [, name] of line.matchAll(/ \$([^ )]+)/g)) if (!/^\d+$/.test(name)) indirect.add(name);
  }
  for (const [, name] of line.matchAll(/\(call \$([^ )]+)/g)) current.add(name);
}
assert.doesNotMatch(wat, /\((?:ref.func|return_call\w*|call_ref|start|table.set) /);
assert.ok(indirect.size && calls.size);
const original = new WebAssembly.Module(read(input));
assert.deepEqual(
  [...exported.keys()],
  WebAssembly.Module.exports(original)
    .filter((x) => x.kind === "function")
    .map((x) => x.name),
);

function one(pattern) {
  const hits = [...calls.keys()].filter((n) => pattern.test(n));
  assert.equal(hits.length, 1, "missing or ambiguous boundary " + pattern);
  return hits[0];
}

function reachable(roots, stop) {
  const seen = new Set();
  function visit(fn) {
    if (seen.has(fn) || stop.has(fn) || !calls.has(fn)) return;
    seen.add(fn);
    for (const child of calls.get(fn)) visit(child);
  }
  for (const fn of roots) visit(fn);
  return seen;
}
const flags = [
  "--enable-mutable-globals",
  "--enable-simd",
  "--enable-bulk-memory",
  "--enable-nontrapping-float-to-int",
  "--enable-sign-ext",
  "--enable-multivalue",
  "--enable-reference-types",
];

function optimize(file, output) {
  run("wasm-opt", [file, ...flags, "-O3", "--strip-debug", "--strip-producers", "-o", output], { stdio: "inherit" });
}

function report(names) {
  console.log("WASM bytes            raw      gzip    brotli");
  for (const n of names) {
    const b = read(n + ".wasm");
    console.log(
      n.padEnd(16),
      ...[b.length, gzipSync(b, { level: 9 }).length, brotliCompressSync(b).length].map((v) => String(v).padStart(8)),
    );
  }
}

if (name === "lite") {
  optimize(input, "lite.wasm");
  report(["lite"]);
  process.exit(0);
}

const base = name === "base";
const primaryName = base ? "base" : "core";
const secondaryName = base ? "general" : "search";
// Audit each direct caller of a deferred function, including calls created by LTO.
// Search uses syntax or index state. The facet split has one internal gate.
// query_facets validates every filter before entering execute_family.
// Other SQL and prepared results go straight to General.
const callers = base
  ? new Map([[one(/6filter16evaluate_pendingNt.*3SrcEB/), /5batch14execute_familyNt/]])
  : new Map([
      [one(/3sql4exec6search5parse$/), /6search7spec_of$/],
      [one(/3sql4exec6search10group_maskNt/), /6filter16evaluate_pendingNt/],
      [one(/3sql4exec6search11eval_search$/), /4eval13eval_call_vec$/],
      [one(/3sql4exec6search9eval_rank$/), /4eval13eval_call_vec$/],
      [one(/3SrcE11start_indexB/), /9TableLoad.*3SrcE4takeB/],
      [one(/3SrcE18begin_search_indexB/), /^load_finish$/],
      [one(/3SrcE17search_index_stepB/), /^table_attach$/],
      [one(/12search_indexNt\w+_11SearchIndex5merge$/), /^table_attach$/],
    ]);
const gates = new Set(callers.keys());
const deferred = base ? /^(prepared_|query_run|query_batch$)/ : /^(table_.*search|load_index_|search_suggest_)/;
for (const [symbol, fn] of exported) if (deferred.test(symbol)) gates.add(fn);

const core = reachable([...exported.values(), ...indirect], gates);
const secondaryFns = reachable(gates, new Set());
const moved = [...secondaryFns].filter((fn) => !core.has(fn)).sort();
assert.ok(moved.length > gates.size);
for (const name of indirect) assert.ok(!gates.has(name), name);
const edges = [];
for (const fn of core) {
  for (const child of calls.get(fn)) {
    if (!gates.has(child)) continue;
    assert.ok(callers.get(child)?.test(fn), "unaudited call: " + fn + " -> " + child);
    edges.push(fn + " -> " + child);
  }
}
assert.equal(edges.length, callers.size);
write(secondaryName + "-boundary.txt", edges.sort().join("\n") + "\n");
write(secondaryName + ".list", moved.join("\n") + "\n");
console.log(secondaryName + " functions:", moved.length, "direct calls across the boundary:", edges.length);

const id =
  "facetful-" +
  createHash("sha256")
    .update(read(input))
    .update(read(secondaryName + ".list"))
    .digest("hex")
    .slice(0, 24);
run(
  "wasm-split",
  [
    input,
    ...flags,
    "--split-funcs=@" + secondaryName + ".list",
    "--import-namespace=" + id,
    "--placeholder-namespace=" + id,
    "-o1",
    primaryName + ".raw",
    "-o2",
    secondaryName + ".raw",
  ],
  { stdio: "inherit" },
);
if (!base) optimize(input, "full.wasm");
for (const n of [primaryName, secondaryName]) optimize(n + ".raw", n + ".wasm");
const moduleOf = (n) => new WebAssembly.Module(read(n + ".wasm"));
const primary = moduleOf(primaryName);
const secondary = moduleOf(secondaryName);
const env = { opfs_read: () => -1, udf_call: () => -1, now_ms: Date.now };
const missing = {};
for (const entry of WebAssembly.Module.imports(primary)) {
  if (entry.module === "env") continue;
  assert.equal(entry.module, id + ".deferred");
  missing[entry.name] = () => {
    throw Error("unexpected call during install");
  };
}
assert.ok(Object.keys(missing).length);
const imports = WebAssembly.Module.imports(secondary);
assert.ok(imports.some((x) => x.kind === "table") && imports.every((x) => x.module === id));
const { exports } = new WebAssembly.Instance(primary, { env, [id + ".deferred"]: missing });
for (const symbol of WebAssembly.Module.exports(original)) assert.ok(symbol.name in exports, symbol.name);
const tables = Object.values(exports).filter((x) => x instanceof WebAssembly.Table);
const before = tables.map((t) => Array.from({ length: t.length }, (_, i) => t.get(i)));
new WebAssembly.Instance(secondary, { [id]: exports });
const changed = before.flatMap((slots, i) => slots.filter((fn, j) => fn !== tables[i].get(j)));
assert.equal(changed.length, Object.keys(missing).length, "unexpected table patch");
report([base ? "lite" : "full", primaryName, secondaryName]);
