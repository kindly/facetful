// Tables DuckDB reads from their .facetful images against the same tables
// copied into it: every query must give the same answer, to the bit.
//
//   node js/facetful/duckdb/image-smoke.mjs [queries.sql] [image.facetful]
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { instantiate } from "../core.js";
import { DuckDB, DuckDBError } from "./worker.js";

const root = new URL("../../../", import.meta.url);
const facetful = await instantiate(readFileSync(new URL("js/facetful/facetful_wasm.wasm", root)));
const [read, copied] = [await DuckDB.start(), await DuckDB.start()];

/** Open an image both ways, as table `name`. */
function both(name, image) {
  read.openImage(name, image, { keep: 1 << 20 });
  const { handle } = facetful.openTable(image.slice());
  facetful.catalogRegister(name, handle);
  const schema = facetful.schema(handle);
  const all = facetful.query(handle, `select ${schema.map((c) => `"${c.name.replaceAll('"', '""')}"`).join(", ")} from "${name}"`, { dictText: true });
  copied.createTable(name, all.rowCount, all.columns, schema);
  return schema;
}
let answered = 0, refused = 0;
function same(sql) {
  const run = (db) => {
    try { return db.query(sql); } catch (e) { if (!(e instanceof DuckDBError)) throw e; return { error: e.message.split("\n")[0] }; }
  };
  const [a, b] = [run(read), run(copied)];
  if (a.error || b.error) {
    assert.ok(a.error && b.error, `${sql}\n read: ${a.error ?? "answered"}\n copied: ${b.error ?? "answered"}`);
    refused++;
    return;
  }
  assert.deepEqual(a, b, sql);
  answered++;
  return a;
}

// every type, NULLs, a NaN, seven rows to a group, wide and narrow codes
{
  const n = 5000, r = (i, k) => ((i * 2654435761 + k * 40503) >>> 7) % 1000;
  const valid = (k) => Uint8Array.from({ length: n }, (_, i) => (r(i, k) % 9 ? 1 : 0));
  const num = (name, f, more = {}) => ({ name, kind: "num", data: Float64Array.from({ length: n }, (_, i) => f(i)), isInt: true, ...more });
  const enc = new TextEncoder();
  const text = (name, f, validity) => {
    const parts = Array.from({ length: n }, (_, i) => enc.encode(f(i)));
    const offsets = new Uint32Array(n + 1);
    parts.forEach((p, i) => (offsets[i + 1] = offsets[i] + p.length));
    const bytes = new Uint8Array(offsets[n]);
    parts.forEach((p, i) => bytes.set(p, offsets[i]));
    return { name, kind: "text", offsets, bytes, ...(validity && { validity }) };
  };
  for (const groupTarget of [7, 2048, 3000, 65536]) {
    const img = facetful.compileTable(n, [
      num("i8", (i) => (r(i, 1) % 200) - 100), num("i16", (i) => r(i, 2) * 30 - 15000), num("i32", (i) => i * 100003), num("i64", (i) => i * 1e12),
      num("n8", (i) => r(i, 3) % 100, { validity: valid(1) }), num("up", (i) => i),
      num("f", (i) => (i % 1000 === 77 ? NaN : r(i, 4) / 7), { isInt: false }), num("fn", (i) => -r(i, 5) / 3, { isInt: false, validity: valid(2) }),
      num("d", (i) => i - 2500, { temporal: "date" }), num("ts", (i) => (i - 2500) * 86399999, { temporal: "timestamp", validity: valid(3) }),
      num("none", () => 0, { validity: new Uint8Array(n) }),
      text("few", (i) => ["", "a", "Zürich", "a much longer value than twelve bytes"][r(i, 6) % 4], valid(4)), text("some", (i) => `value ${r(i, 7)}`),
      text("many", (i) => (i % 50 ? `row number ${i} é` : ""), valid(5)), text("blank", () => ""),
    ], { groupTarget });
    const schema = both("t", facetful.imageBytes(img).slice());
    for (const c of schema) {
      same(`select "${c.name}" from t`);
      same(`select count(*), count("${c.name}"), min("${c.name}"), max("${c.name}"), count(distinct "${c.name}") from t`);
      same(`select "${c.name}" as v, count(*) as n, sum(up) as s from t group by 1 order by 1, 2`);
      same(`select rowid, "${c.name}" from t where rowid % 777 = 5 order by rowid desc`);
      for (const op of ["=", "<", "<=", ">", ">=", "<>", "is distinct from"]) for (const at of [0, 77, 2500, 4999]) {
        same(`select count(*), sum(up) from t where "${c.name}" ${op} (select any_value("${c.name}") from t where up = ${at})`);
        const lit = copied.query(`select "${c.name}"::varchar as v from t where up = ${at}`).columns[0];
        const v = new TextDecoder().decode(lit.bytes);
        if (lit.validity[0] & 1) same(`select count(*), sum(up) from t where "${c.name}" ${op} '${v}'`), same(`select up from t where '${v}' ${op} "${c.name}" and up between 40 and 4000`);
      }
    }
    for (const sql of [
      "select * from t", "select count(*) from t", "select t from t where up < 3", "from t order by f desc, up limit 20", "from t limit 5 offset 4000",
      "select f from t where f > 142 order by up", "select count(*) from t where f = 'nan'", "select count(*) from t where ts > '1969-06-01' and ts <= timestamp '1970-01-05 23:59:59.995'",
      "select count(*) from t where ts < 'infinity' or d >= '-infinity'", "select count(*) from t where d between '1969-01-01' and '1970-02-01'",
      "select few, some, sum(f) from t where fn is not null group by all order by all",
      "select a.up from t a join t b on a.up = b.i8 where b.up > 100 order by 1", "select * from (from t where up = 5) union all (from t where up = 4000)",
      "select (select sum(f) from t where up < 50) a, (select sum(f) from t where up > 4950) b", "select up, many, lag(many) over (order by up) from t where few = 'a' order by up",
      "with x as (select * from t where up < 100), y as (select * from t where up > 4900) select count(*), sum(x.up), sum(y.up) from x, y",
      "select count(*) from t where up in (1, 4000) or up = 9", "select x.many from t x where exists (from t y where y.up = x.up + 4990)",
      "pivot t on few using count(*) group by i8 order by i8", "select columns('i.*') from t where none is null order by up limit 3", "select many || some from t where length(many) > 5",
      "select string_agg(some, ',' order by up desc) from t where up < 2100", "select list(few order by up) from t where up > 4980", "select nothing from t", "select up from nowhere",
      "summarize t", "select distinct on (few) few, up from t order by few, up", "select a.few, count(*) from t a semi join t b on a.many = b.many and b.up > 4000 group by all order by all",
    ]) same(sql);
  }
  console.log(`images of every type: OK (${answered} queries answered alike, ${refused} refused alike)`);
}

// what is held of an image, and an image that is damaged
{
  const image = new Uint8Array(readFileSync(new URL("spikes/facet-spike/data-200000.facetful", root)));
  read.openImage("big", image);
  const at = read.imageRead("big");
  read.query("select sum(id) from big where id >= 199000");
  const some = read.imageRead("big") - at;
  assert.ok(some > 0 && some < 300_000, `a filter on a sorted column read ${some} bytes`);
  read.query("select sum(id) from big where id >= 199000");
  assert.equal(read.imageRead("big") - at, some, "read again");
  read.openImage("big", image, { keep: 0 });
  for (const cut of [10, 100, 5000, image.length - 1]) assert.throws(() => read.openImage("bad", image.subarray(0, cut)), DuckDBError);
  assert.throws(() => read.query("select * from bad"), /bad does not exist/);
  read.openImage("bad", { size: image.length, read: (o, n) => { if (n > 100_000 && n < 600_000) throw new Error("gone"); return image.subarray(o, o + n); } });
  assert.throws(() => read.query("select sum(capacity) from bad"), /could not be read/);
  assert.equal(read.query("select count(*) from big").columns[0].values[0], 200000, "another table after a failed read");
  read.closeImage("big");
  assert.throws(() => read.query("from big"), /big does not exist/);

  // two groups told to be at one place, of one row and of two: what is held
  // for the first is too short for the second
  const small = facetful.imageBytes(facetful.compileTable(3, [{ name: "x", kind: "num", data: Float64Array.of(2 ** 40, 2 ** 41, 2 ** 42), isInt: true }], { groupTarget: 2 })).slice();
  const view = (b) => new DataView(b.buffer, b.byteOffset, b.byteLength);
  const footer = small.length - 8 - view(small).getUint32(small.length - 8, true);
  assert.equal(view(small).getUint32(footer + 8, true), 2, "groups");
  const entry = (g) => footer + 12 + g * 45; // offset u64, rows u32, then the column's
  read.openImage("small", small);
  assert.deepEqual([...read.query("select x from small").columns[0].values], [2 ** 40, 2 ** 41, 2 ** 42]);
  const overlap = small.slice();
  overlap.set(small.subarray(entry(1), entry(1) + 45), entry(0));
  overlap.set(small.subarray(entry(0), entry(0) + 45), entry(1));
  view(overlap).setBigUint64(entry(0), view(small).getBigUint64(entry(0), true), true);
  view(overlap).setBigUint64(entry(1), view(small).getBigUint64(entry(0), true), true);
  read.openImage("small", overlap);
  assert.throws(() => read.query("select x from small"), /overlap/);
  for (const at of [2n ** 64n - 8n, 2n ** 64n - 40n, 2n ** 63n]) {
    const far = small.slice();
    view(far).setBigUint64(entry(1), at, true);
    assert.throws(() => read.openImage("small", far), DuckDBError, `a group at ${at}`);
  }

  // a header past the 64 KB read first
  const wide = facetful.compileTable(2, Array.from({ length: 900 }, (_, i) => ({ name: `${"a rather long column name ".repeat(4)}${i}`, kind: "num", data: Float64Array.of(i, i + 1), isInt: true })));
  read.openImage("wide", facetful.imageBytes(wide).slice());
  assert.equal(read.query(`select sum("${"a rather long column name ".repeat(4)}899") from wide`).columns[0].values[0], 1799);
  console.log("reads and damage: OK");
}

// queries of the caller's, over an image of theirs
if (process.argv[3]) {
  answered = refused = 0;
  both("t", new Uint8Array(readFileSync(process.argv[3])));
  for (const sql of readFileSync(process.argv[2], "utf8").split("\n").filter((l) => l && !l.startsWith("--"))) same(sql);
  console.log(`${process.argv[2]}: OK (${answered} answered alike, ${refused} refused alike)`);
}
