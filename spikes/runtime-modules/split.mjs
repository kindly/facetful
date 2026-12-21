// Input is the unstripped linked module. Binaryen 130's flat declaration
// names are also the names that wasm-split accepts in a split list.
import { appendFileSync, readFileSync as read, writeFileSync as write } from "node:fs";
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
  // Record every function pointer. Only audited private callbacks can move.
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

// Each enabled expansion owns its entry points. Stop at another module's
// gates while walking the graph, then keep common helpers in the primary.
const combined = name === "combined";
const primaryName = combined ? "auto" : name === "full" ? "core" : "base";
const parts = [];
function part(label, symbols, boundaries) {
  const gates = new Set(boundaries.map(([fn]) => fn));
  for (const [symbol, fn] of exported) if (symbols.test(symbol)) gates.add(fn);
  parts.push({ label, gates, boundaries, output: combined ? "auto-" + label : label });
}

if (name !== "base") {
  const mask = one(/6search10group_maskNt/);
  part("search", /^(table_.*search|load_index_|search_suggest_)/, [
    [one(/6search5parse$/), /6search7spec_of$/],
    [mask, /6filter16evaluate_pendingNt/],
    ...(combined ? [[mask, /5batch14execute_familyNt/]] : []),
    [one(/6search11eval_search$/), /4eval13eval_call_vec$/],
    [one(/6search9eval_rank$/), /4eval13eval_call_vec$/],
    [one(/3SrcE11start_indexB/), /9TableLoad.*3SrcE4takeB/],
    [one(/3SrcE18begin_search_indexB/), /^load_finish$/],
    [one(/3SrcE17search_index_stepB/), /^table_attach$/],
    [one(/12search_indexNt\w+_11SearchIndex5merge$/), /^table_attach$/],
  ]);
}
if (name !== "full") {
  const boundaries = [
    [one(/6filter16evaluate_pendingNt.*3SrcEB/), /5batch14execute_familyNt/],
    [one(/6Binder11finish_call$/), /6Binder(4bind|9bind_call)$/],
    [one(/6binder10loosen_cmp$/), /6Binder4bind$/],
  ];
  if (combined) {
    // Filtered suggestions and expression/rank search need both modules.
    const evalVec = one(/4eval8eval_vec$/);
    boundaries.push(
      [one(/4exec11filter_rowsNt/), /^table_search_suggest$/],
      [evalVec, /6search11eval_search$/],
      [evalVec, /6search9eval_rank/],
    );
  }
  part(
    "general",
    /^(prepared_|query_run|query_batch$|table_materialize$|compile_|image_open_table$|outcome_image$)/,
    boundaries,
  );
}

// The table also contains private Rust closures and their vtable shims.
// Move only callbacks whose enclosing function runs exclusively in one
// expansion. Keep shared, generic and unfamiliar targets resident. Pin each
// count to the audited toolchain and still check every incoming direct edge.
// Binaryen leaves forwarding stubs in the original function table.
function callbacks(label, groups) {
  const part = parts.find((p) => p.label === label);
  const selected = [];
  for (const [pattern, expected] of groups) {
    const matches = [...indirect].filter((fn) => pattern.test(fn));
    assert.equal(matches.length, expected, "review indirect targets for " + pattern);
    for (const fn of matches) {
      indirect.delete(fn);
      part.gates.add(fn);
      selected.push(fn);
    }
  }
  write(part.output + "-callbacks.txt", selected.sort().join("\n") + "\n");
}
if (combined) {
  callbacks("general", [
    [/4exec4eval13eval_call_vecs/, 10],
    [/4exec4eval16eval_dict_scalars/, 4],
    [/4exec4eval12udf_call_vecs/, 2],
    [/4exec3aggNt\w+_6AggAcc11finish_lanes/, 2],
    [/4exec6output15gather_segmentsNt/, 2],
  ]);
  callbacks("search", [
    [/12search_index.*12IndexBuilder(3new|6finish|9add_group)/, 6],
    [/4exec6search9eval_ranks/, 6],
    [/4exec6search(5parse|16has_phrase_word|10token_tag|8has_word|11eval_search|7suggest)/, 12],
  ]);
}

const gates = new Set(parts.flatMap((p) => [...p.gates]));
for (const fn of indirect) assert.ok(!gates.has(fn), fn);
const core = reachable([...exported.values(), ...indirect], gates);
for (const p of parts) {
  p.functions = reachable(p.gates, gates.difference(p.gates));
}
for (const p of parts) {
  for (const other of parts) {
    if (p !== other) for (const fn of p.functions.intersection(other.functions)) core.add(fn);
  }
}
for (const p of parts) {
  const moved = p.functions.difference(core);
  assert.ok(moved.size > p.gates.size);
  const edges = [];
  const counts = p.boundaries.map(() => 0);
  for (const [fn, children] of calls) {
    if (moved.has(fn)) continue;
    for (const child of children) {
      if (!moved.has(child)) continue;
      const index = p.boundaries.findIndex(([gate, caller]) => gate === child && caller.test(fn));
      assert.notEqual(index, -1, "unaudited call: " + fn + " -> " + child);
      counts[index]++;
      edges.push(fn + " -> " + child);
    }
  }
  p.boundaries.forEach(([, caller, count = 1], i) => assert.equal(counts[i], count, String(caller)));
  write(p.output + "-boundary.txt", edges.sort().join("\n") + "\n");
  p.list = [...moved].sort().join("\n") + "\n";
  write(p.output + ".list", p.list);
  console.log(p.output + " functions:", moved.size, "direct calls across the boundary:", edges.length);
}

const manifest = parts.map((p) => p.label + "\n" + p.list).join("\n");
write(primaryName + ".manifest", manifest);
const id = "facetful-" + createHash("sha256").update(read(input)).update(manifest).digest("hex").slice(0, 24);
const prefix = primaryName + "-raw-";
run(
  "wasm-split",
  [
    input,
    ...flags,
    "--multi-split",
    "--manifest=" + primaryName + ".manifest",
    "--out-prefix=" + prefix,
    "--import-namespace=" + id,
    "--placeholder-namespace=" + id,
    "-o",
    primaryName + ".raw",
  ],
  { stdio: "inherit" },
);
if (name === "full") optimize(input, "full.wasm");
optimize(primaryName + ".raw", primaryName + ".wasm");
const moduleOf = (n) => new WebAssembly.Module(read(n + ".wasm"));
const primary = moduleOf(primaryName);
const env = { opfs_read: () => -1, udf_call: () => -1, now_ms: Date.now };
const missing = {};
for (const entry of WebAssembly.Module.imports(primary)) {
  if (entry.module === "env") continue;
  assert.ok(
    parts.some((p) => entry.module === id + "." + p.label),
    entry.module,
  );
  (missing[entry.module] ??= {})[entry.name] = () => {
    throw Error("unexpected call during install");
  };
}
const { exports } = new WebAssembly.Instance(primary, { env, ...missing });
for (const symbol of WebAssembly.Module.exports(original)) assert.ok(symbol.name in exports, symbol.name);
const tables = Object.values(exports).filter((x) => x instanceof WebAssembly.Table);
const changed = new Set();
for (const p of parts) {
  optimize(prefix + p.label + ".wasm", p.output + ".wasm");
  // Both expansions import the same primary. Mark their roles with
  // empty custom sections so a swapped pair fails before table writes.
  const role = Buffer.from("facetful." + p.label);
  assert.ok(role.length < 127);
  appendFileSync(p.output + ".wasm", Buffer.concat([Buffer.from([0, role.length + 1, role.length]), role]));
  const secondary = moduleOf(p.output);
  const imports = WebAssembly.Module.imports(secondary);
  assert.ok(imports.some((x) => x.kind === "table") && imports.every((x) => x.module === id));
  const before = tables.map((t) => Array.from({ length: t.length }, (_, i) => t.get(i)));
  new WebAssembly.Instance(secondary, { [id]: exports });
  const count = changed.size;
  before.forEach((slots, i) =>
    slots.forEach((fn, j) => {
      if (fn === tables[i].get(j)) return;
      const slot = i + ":" + j;
      assert.ok(!changed.has(slot), "overlapping table patch " + slot);
      changed.add(slot);
    }),
  );
  const stubs = Object.keys(missing[id + "." + p.label]);
  assert.ok(stubs.length);
  assert.equal(changed.size - count, stubs.length, "unexpected table patch");
}
const references = combined ? [] : [name === "base" ? "lite" : "full"];
report([...references, primaryName, ...parts.map((p) => p.output)]);
