// Runs test files one after another for run.mjs, which kills it when one hangs.
import { readFileSync } from "node:fs";
import { instantiate, QueryError } from "../../js/facetful/core.js";
import { udfs } from "../../js/facetful/udfs.js";
import { DuckDB, DuckDBError } from "../../js/facetful/duckdb/worker.js";
import { parse, Skip } from "./slt.mjs";

const mode = process.argv[2]; // "facetful" | "small"
const wasm = readFileSync(new URL("../../js/facetful/facetful_wasm.wasm", import.meta.url));
const dec = new TextDecoder();
const quote = (n) => `"${n.replaceAll('"', '""')}"`;
const isNull = (c, i) => !((c.validity[i >> 3] >> (i & 7)) & 1);
function cell(c, i) {
  if (isNull(c, i)) return null;
  if (c.kind === "text") {
    const t = c.dict ?? c, k = c.dict ? c.codes[i] : i;
    return dec.decode(t.bytes.subarray(t.offsets[k], t.offsets[k + 1]));
  }
  if (c.kind === "bool") return !!c.values[i];
  if (c.kind === "date") return iso(c.values[i] * 864e5, 10);
  if (c.kind === "timestamp") return iso(c.values[i], 23);
  return c.values[i];
}
const iso = (ms, n) => { const d = new Date(ms); return Number.isNaN(+d) ? `time ${ms}` : d.toISOString().slice(0, d.getUTCFullYear() > 9999 ? 30 : n).replace("T", " "); };
const table = (r) => Array.from({ length: r.rowCount }, (_, i) => r.columns.map((c) => cell(c, i)));
const near = (a, b) => Object.is(a, b) || a === b || (Number.isFinite(a) && Number.isFinite(b) && Math.abs(a - b) <= 1e-11 * Math.max(Math.abs(a), Math.abs(b)));
const same = (a, b) => a.length === b.length && a.every((r, i) => r.length === b[i].length && r.every((v, j) => near(v, b[i][j])));
const key = (r) => JSON.stringify(r.map((v) => (typeof v === "number" ? (Number.isFinite(v) ? +v.toPrecision(10) : String(v)) : v)));
const sorted = (rows) => rows.map((r) => [key(r), r]).sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0)).map((x) => x[1]);
const show = (rows) => JSON.stringify(rows.slice(0, 4), (_, v) => (typeof v === "number" && !Number.isFinite(v) ? String(v) : v)).slice(0, 300);
const first = (e) => String(e?.message ?? e).split("\n")[0].slice(0, 200);

const READS = /^\s*(--[^\n]*\n\s*)*(\(*\s*)?(select|with|from|values)\b/i;
// answers that are not the same twice, or depend on where it runs
const UNSTABLE = /\b(random|setseed|now|today|current_\w+|get_current_\w+|transaction_timestamp|localtime\w*|uuid\w*|gen_random_uuid|nextval|currval|version|txid_current|pg_\w+|duckdb_\w+|getvariable|current_setting|getenv|tablesample|using\s+sample|read_\w+|glob|hash|sniff_csv|parquet_\w+|pragma_\w+|information_schema|sqlite_master|test_all_types|test_vector_types)\b|'now'|'today'|\.(csv|parquet|json)/i;
// settings that make DuckDB's own answers other than its defaults give
const SETTINGS = /\b(default_null_order|null_order|default_order|integer_division|ieee_floating_point_ops|default_collation|old_implicit_casting|order_by_non_integer_literal|scalar_subquery_error_on_multiple_rows|calendar|timezone|lambda_syntax)\b/i;

const send = (m) => process.send(m);

async function runFile(path) {
  const records = parse(readFileSync(path, "utf8"));
  const db = await DuckDB.start({ print() {}, printErr() {} });
  try { db.exec("create schema twin"); } catch (e) { throw new Error(`setup: ${first(e)}`); }
  let engine = null, views = [];
  let twins = new Map(); // lowercased name -> { handle } | { why }
  const fresh = async () => {
    engine = await instantiate(wasm);
    for (const u of udfs) engine.registerFunction(u.name, u.signature, u.fn);
    engine.setStrictTables(true);
    twins = new Map();
    const img = engine.compileTable(1, [{ name: "no_such_column", kind: "num", data: Float64Array.of(0), isInt: true }]);
    engine.none = engine.openImage(img).handle;
    engine.catalogRegister("no_such_table", engine.none);
    views = table(db.query("select view_name from duckdb_views() where not internal")).map((r) => r[0]);
  };

  // The table in the types facetful has, in both engines: the question is
  // whether they answer alike over the same data.
  const twin = (name) => {
    const k = name.toLowerCase();
    if (twins.has(k)) return twins.get(k);
    let t;
    try {
      const d = db.query(`describe main.${quote(name)}`);
      const types = [];
      const cols = table(d).map(([n, ty]) => {
        const as = /^(U?(TINY|SMALL|BIG|HUGE)INT|U?INTEGER|BOOLEAN)$/.test(ty) ? "BIGINT" : /^(FLOAT|DOUBLE|DECIMAL.*)$/.test(ty) ? "DOUBLE"
          : ty === "DATE" ? "DATE" : /^TIMESTAMP/.test(ty) ? "TIMESTAMP" : "VARCHAR";
        types.push(`${quote(n)} ${as}`);
        return as === "TIMESTAMP" ? `date_trunc('milliseconds', ${quote(n)}::TIMESTAMP) as ${quote(n)}` : `${quote(n)}::${as} as ${quote(n)}`;
      });
      db.exec(`create or replace table twin.${quote(name)} (${types.join(", ")})`); // no collations
      db.exec(`insert into twin.${quote(name)} select ${cols.join(", ")} from main.${quote(name)}`);
      const r = db.query(`select * from twin.${quote(name)}`);
      if (r.rowCount > 300000) throw new DuckDBError("too many rows");
      for (const c of r.columns) {
        if (c.values) for (let i = 0; i < r.rowCount; i++) if (!isNull(c, i) && ((c.kind === "int" && Math.abs(c.values[i]) > 2 ** 53) || ((c.kind === "date" || c.kind === "timestamp") && !(c.values[i] * (c.kind === "date" ? 864e5 : 1) >= -62135596800000 && c.values[i] * (c.kind === "date" ? 864e5 : 1) < 253402300800000)))) throw new DuckDBError(`values facetful's ${c.kind} does not hold`);
      }
      const img = engine.compileTable(r.rowCount, r.columns.map((c) => {
        const validity = Uint8Array.from({ length: r.rowCount }, (_, i) => +!isNull(c, i));
        if (c.kind === "text") return { name: c.name, kind: "text", offsets: c.offsets, bytes: c.bytes, validity };
        return { name: c.name, kind: "num", data: Float64Array.from(c.values), isInt: c.kind === "int", temporal: c.kind === "date" || c.kind === "timestamp" ? c.kind : undefined, validity };
      }));
      const { handle } = engine.openImage(img);
      engine.catalogRegister(name, handle);
      t = { handle };
    } catch (e) {
      if (e instanceof WebAssembly.RuntimeError) engine = null;
      t = { why: first(e) };
    }
    twins.set(k, t);
    return t;
  };

  const ask = (sql) => {
    db.exec("set search_path = 'twin,main'");
    try { return { rows: table(db.query(sql)) }; }
    catch (e) { if (!(e instanceof DuckDBError)) throw e; return { error: first(e) }; }
    finally { db.exec("set search_path = 'main'"); }
  };

  for (const r of records) {
    if (r.kind === "sleep") { await new Promise((done) => setTimeout(done, r.ms)); continue; }
    const report = (result, more) => send({ path, line: r.line, sql: r.sql, result, ...more });
    if (r.connection) { if (r.kind !== "query") try { db.exec(r.sql); } catch {} report("skipped", { why: "several connections" }); continue; }
    const reads = READS.test(r.sql) && !/\b(insert|update|delete)\b[\s\S]*\b(into|set|from|returning)\b/i.test(r.sql);
    if (!reads) {
      // both answer as DuckDB does out of the box
      if (mode === "facetful" && /^\s*(set|pragma|reset)\b/i.test(r.sql) && SETTINGS.test(r.sql)) continue;
      let error;
      try { db.exec(r.sql); } catch (e) { if (!(e instanceof DuckDBError)) throw e; error = first(e); }
      if (engine && !/^\s*(set|pragma|reset|explain|analyze)\b/i.test(r.sql)) engine = null;
      if (mode === "small" && r.kind === "ok" && error) report("setup", { why: error });
      continue;
    }

    if (mode === "small") {
      if (r.kind === "query" && /<(REGEX|FILE|!REGEX)>/.test(r.expected.join())) { report("skipped", { why: "expected as a pattern" }); continue; }
      let got, error;
      try { got = table(db.query(r.sql)); } catch (e) { if (!(e instanceof DuckDBError)) throw e; error = first(e); }
      if (r.kind === "maybe") continue;
      if (r.kind === "error") { report(error ? "match" : "wrong", { why: "expected an error", got: got && show(got) }); continue; }
      if (error) { report("refused", { why: error }); continue; }
      if (r.kind === "ok") { report("match"); continue; }
      if (/hashing to/.test(r.expected[0] ?? "")) { report("skipped", { why: "expected as a hash" }); continue; }
      report(...asExpected(got, r));
      continue;
    }

    if (r.kind === "maybe") continue;
    if (UNSTABLE.test(r.sql)) { report("skipped", { why: "not the same twice, or reads files or catalogs" }); continue; }
    if (!engine) await fresh();
    let names;
    try { names = db.tables(r.sql); } catch (e) { names = []; }
    names.push(...views.filter((v) => !names.includes(v) && new RegExp(`\\b${v.replace(/\W/g, "\\$&")}\\b`, "i").test(r.sql)));
    let handle = engine.none, why;
    for (const n of names) { const t = twin(n); if (!engine) await fresh(); if (t.handle) handle = t.handle; else if (!/does not exist/.test(t.why)) why = t.why; }
    if (why) { report("skipped", { why: `table: ${why}` }); continue; }
    const want = ask(r.sql);
    let got, error;
    try { got = table(engine.query(handle, r.sql)); }
    catch (e) {
      error = e;
      if (!(e instanceof QueryError)) { engine = null; report("wrong", { why: "crash", got: first(e), want: want.error ?? show(want.rows) }); continue; }
    }
    if (want.error) { report(error ? "both refuse" : "answers an error", { why: want.error, got: got && show(got) }); continue; }
    if (error) { report(error.unsupported ? "refused" : "wrong", { why: error.unsupported ? first(error).replace(/^error: /, "") : `final: ${first(error)}`, want: show(want.rows) }); continue; }
    if (same(got, want.rows)) { report("match"); continue; }
    const diff = { got: show(got), want: show(want.rows) };
    if (got.length === want.rows.length && same(sorted(got), sorted(want.rows))) {
      // rows alike and the order not: a tie, or wrong
      if (/\border\s+by\b/i.test(r.sql)) report("wrong", { why: "order", ...diff });
      else report("match");
      continue;
    }
    report("wrong", { why: "answer", ...diff });
  }
}

/** Against the text in the file, as sqllogictest compares it. */
function asExpected(got, r) {
  const width = r.types.length;
  if (!r.expected.length && r.label && got.length) return ["skipped", { why: "expected as another query's answer" }];
  const lines = r.expected;
  let want = lines.map((l) => l.split("\t"));
  if (width > 1 && lines.length && !want.every((x) => x.length === width)) {
    if (want.every((x) => x.length === 1) && lines.length % width === 0) want = Array.from({ length: lines.length / width }, (_, i) => lines.slice(i * width, i * width + width));
    else return ["skipped", { why: "expected in a form not read here" }];
  }
  const text = (v) => (v === null ? "NULL" : v === "" ? "(empty)" : v === true ? "true" : v === false ? "false" : String(v).replaceAll("\0", "\\0"));
  // 0044-03-15 (BC) is the year -43
  const bc = (w) => w.replace(/^(\d+)(-\d\d-\d\d) \(BC\)( .*)?$/, (_, y, md, t) => `-${String(y - 1).padStart(6, "0")}${md}${t ?? ""}`);
  const eq = (v, w, j) => {
    if (/\(BC\)/.test(w) && typeof v === "string" && bc(w).startsWith(v.replace(/\.0*$/, ""))) return true;
    if (/^-?infinity$/.test(w) && /^time /.test(v)) return true;
    const t = text(v);
    if (t === w || t.replaceAll("\n", "\\n") === w) return true;
    if (typeof v === "boolean") return w === String(+v) || w.toLowerCase() === t;
    if (typeof v === "number") { const n = w === "true" ? 1 : w === "false" ? 0 : Number(w); return n === v || (Number.isNaN(v) && /^-?nan$/i.test(w)) || (Number.isFinite(n) && Math.abs(n - v) <= 0.011 * Math.abs(n) * (r.types[j] === "R" ? 1 : 1e-4) + 1e-12) || (/^-?inf/i.test(w) && v === (w[0] === "-" ? -Infinity : Infinity)); }
    if (/^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d{3}$/.test(t)) return Math.abs(Date.parse(t.replace(" ", "T") + "Z") - Date.parse(w.replace(/[+-]\d\d$/, "").replace(" ", "T").replace(/(\.\d{3})\d+/, "$1") + (w.includes(":") ? "Z" : ""))) < 2;
    return /^time /.test(t) || v !== null && typeof v === "string" && Number.isFinite(+v) && v.trim() !== "" && +v === +w;
  };
  const all = (a, b) => a.length === b.length && a.every((x, i) => x.length === b[i].length && x.every((v, j) => eq(v, b[i][j], j)));
  if (all(got, want)) return ["match"];
  if (got.length === want.length) {
    want = want.map((r) => r.map((w, j) => (typeof got[0][j] === "boolean" && /^[01]$/.test(w) ? (w === "1" ? "true" : "false") : w)));
    const s = (rows, f) => [...rows].sort((a, b) => { const x = a.map(f).join("\t"), y = b.map(f).join("\t"); return x < y ? -1 : x > y ? 1 : 0; });
    if (all(s(got, text), s(want, (x) => x))) return ["match"];
    if (r.sort === "valuesort") return ["skipped", { why: "valuesort" }];
  }
  return ["wrong", { why: "answer", got: show(got), want: JSON.stringify(want.slice(0, 4)).slice(0, 300) }];
}

process.on("message", async (path) => {
  try { await runFile(path); send({ path, done: true }); }
  catch (e) { send({ path, done: true, ...(e instanceof Skip ? { skip: e.message } : { crash: String(e?.stack ?? e).slice(0, 400) }) }); }
});
send({ ready: true });
