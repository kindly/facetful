// The two workers together in Node, through the public API: where a query
// goes when it moves between facetful and DuckDB, and what is left when one
// of them stops. The browser (browser-duckdb-smoke.mjs) covers reading images.
//
//   node js/facetful/tier-smoke.mjs [name of a check]
import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { Worker as Thread, isMainThread, parentPort, workerData } from "node:worker_threads";

if (!isMainThread) {
  // a browser worker's globals, around the worker the page asked for
  globalThis.self = globalThis;
  globalThis.WorkerGlobalScope = class { static [Symbol.hasInstance]() { return true; } };
  globalThis.postMessage = (m, t) => parentPort.postMessage(m, t);
  globalThis.fetch = async (u) => new Response(readFileSync(fileURLToPath(String(u))), { headers: { "content-type": "application/wasm" } });
  const early = [];
  parentPort.on("message", (data) => (self.onmessage ? self.onmessage({ data }) : early.push(data)));
  await import(workerData.url);
  for (const data of early) self.onmessage({ data });
} else {
  await main();
}

async function main() {
  let made = [];
  globalThis.Worker = class {
    constructor(url) {
      made.push(this);
      this.url = String(url);
      this.thread = new Thread(new URL(import.meta.url), { workerData: { url: this.url } });
      this.thread.on("message", (data) => this.onmessage?.({ data }));
      this.thread.on("error", (e) => this.onerror?.(e));
    }
    postMessage(m, t) { this.thread.postMessage(m, t); }
    terminate() { this.thread.terminate(); }
  };
  const { Facetful } = await import("./index.js");
  const { instantiate } = await import("./core.js");

  const engine = await instantiate(readFileSync(new URL("./facetful_wasm.wasm", import.meta.url)));
  const image = (columns) => {
    const names = Object.keys(columns), rows = columns[names[0]].length;
    const img = engine.compileTable(rows, names.map((name) => ({ name, kind: "num", data: Float64Array.from(columns[name]), isInt: true })));
    return engine.imageBytes(img).slice().buffer;
  };
  const file = () => { const b = readFileSync(new URL("./duckdb/smoke.duckdb", import.meta.url)); return b.buffer.slice(b.byteOffset, b.byteOffset + b.length); };
  const rows = (r) => [...r.rows()].map((o) => Object.values(o));
  const up = { engine: "duckdb" };
  const soon = (p, what, ms = 10_000) => {
    let timer;
    return Promise.race([p, new Promise((_, no) => (timer = setTimeout(() => no(new Error(`${what}: still waiting after ${ms} ms`)), ms)))]).finally(() => clearTimeout(timer));
  };
  const rejects = (p, pattern, what) => assert.rejects(soon(p, what), (e) => (assert.match(e.message, pattern, what), true), what);
  /** `duckdb` with copies: Node's workers cannot read a Blob at once. */
  const open = async (tables = { one: { x: [1, 2] } }, { build = "full", ...duckdb } = {}) => {
    const db = await Facetful.open({ build, duckdb: { copy: true, ...duckdb } });
    for (const [name, columns] of Object.entries(tables)) await db.load(name, image(columns));
    return db;
  };

  const checks = {
    "a name that stands for the queried table, in either case": async () => {
      const db = await open({ foo: { x: [1] }, bar: { x: [2] } });
      for (const [name, table, want] of [["t", "foo", 1], ["T", "bar", 2], ["t", "foo", 1], ["bar", "foo", 2], ["BAR", "foo", 2]]) {
        assert.deepEqual(rows(await db.query(`select x from ${name}`, { table, ...up })), [[want]], `${name} over ${table}`);
      }
      return db;
    },
    "a table named in two cases": async () => {
      const db = await open({ Wide: { k: [1], g: [2], z: [3] } });
      for (const [sql, want] of [["select k from Wide", 1], ["select g from wide", 2], ["select k from Wide", 1], ["select z from WIDE", 3], ["select a.k from Wide a join wide b on a.g = b.g", 1]]) {
        assert.deepEqual(rows(await db.query(sql, up)), [[want]], sql);
      }
      return db;
    },
    "a file's table, after its name stood for another": async () => {
      const db = await open();
      assert.deepEqual(rows(await db.query("select count(*) from owners", up)), [[2]]);
      assert.deepEqual(rows(await db.query("select count(x) from one", up)), [[2]]);
      const { tables } = await db.openDuckDB("f", file());
      assert.equal(tables.find((t) => t.name === "owners").error, undefined);
      assert.deepEqual(rows(await db.query("select count(*) from owners", up)), [[500]], "held to DuckDB");
      assert.deepEqual(rows(await db.query("select count(*) from Owners")), [[500]], "either");
      assert.deepEqual(rows(await db.query("select (select count(region) from owners), (select sum(x) from one)", up)), [[500, 3]], "with a table of facetful's");
      // a second file does not take the names of the first
      const again = await db.openDuckDB("g", file());
      assert.match(again.tables.find((t) => t.name === "owners").error, /open file/);
      await (await db.duckdb()).closeFile("g");
      assert.deepEqual(rows(await db.query("select count(*) from owners")), [[500]], "after the second closed");
      await rejects(db.openDuckDB("bad", new ArrayBuffer(5000)), /./, "not a database");
      assert.deepEqual(rows(await db.query("select count(*) from owners")), [[500]], "after a file that is none");
      await (await db.duckdb()).closeFile("f");
      assert.deepEqual(rows(await db.query("select count(*) from owners", up)), [[2]], "closed: the queried table again");
      return db;
    },
    "only queries that read a file's table go up for it": async () => {
      const db = await open({ one: { x: [1, 2] }, Tags: { x: [7] } });
      await db.openDuckDB("f", file());
      for (const sql of ["select 'owners' as s from one limit 1", "select x -- owners\n from one", "select x /* owners */ from one", "select x as my_owners from one", "select x from tags"]) {
        assert.equal((await db.query(sql, { table: "one" })).engine, "facetful", sql);
      }
      assert.equal((await db.query('select count(*) from "owners"')).engine, "duckdb");
      await rejects(db.prepare("select count(*) as n from owners"), /DuckDB file/, "prepare");
      await rejects(db.searchSuggest("a", { columns: ["x"], where: "x in (select n from owners)" }), /DuckDB file/, "searchSuggest");
      const h = await db.prepare("select x from one", { table: "one" });
      assert.equal(h.rows, 2);
      await h.close();
      return db;
    },
    "parameters on the way up": async () => {
      const db = await open();
      assert.deepEqual(rows(await db.query("select ? as b", { params: [true] })), [[true]]);
      assert.deepEqual(rows(await db.query("select [x, ?] as v from one", { params: [3] })), [["[1, 3]"], ["[2, 3]"]]);
      assert.deepEqual(rows(await db.query("select list_filter([x, 5], y -> y > $a) as v from one", { params: { a: 1 } })), [["[5]"], ["[2, 5]"]]);
      return db;
    },
    "a batch runs each statement once": async () => {
      for (const build of ["full", "auto"]) {
        const db = await open(undefined, { build });
        await db.registerFunction("tick", { params: ["int"], returns: "int", perRow: true }, "(() => { let n = 0; return () => ++n; })()");
        const [a, b, c] = await db.query(["select max(tick(x)) as z from one", "select [x] as l from one", "select count(*) as n from one"]);
        assert.deepEqual([a.engine, b.engine, c.engine], ["facetful", "duckdb", "facetful"]);
        assert.deepEqual(rows(a), [[2]], "calls for the batch");
        assert.deepEqual(rows(await db.query("select max(tick(x)) as z from one")), [[4]], "calls after it");
        await rejects(db.query(["select [x] as l from one", "select nope from one"]), /nope/, "a mistake is the batch's");
        await rejects(db.query(["select [x] as l from one"], { engine: "facetful" }), /./, "held to facetful");
        db.close();
      }
    },
    "booleans and dates in a table made from DuckDB's answer": async () => {
      const db = await open();
      const m = await db.materialize("m", "select x, x > 1 as big, [x] as l from one");
      assert.equal(m.engine, "duckdb");
      assert.deepEqual(rows(await db.query("select big, typeof(big) from m where not big or big order by x", { table: "m", engine: "facetful" })), [[false, "BOOLEAN"], [true, "BOOLEAN"]]);
      assert.deepEqual(rows(await db.query("select x from m where big", { table: "m", ...up })), [[2]]);
      const own = await db.materialize("own", "select x, x > 1 as big from one", { table: "one" });
      assert.equal(own.engine, undefined);
      assert.deepEqual(rows(await db.query("select big from own order by x", { table: "own" })), [[false], [true]]);
      await rejects(db.materialize("inf", "select date 'infinity' as d, [1] as l"), /infinit/, "an infinite date");
      return db;
    },
    "dates JavaScript has no text for": async () => {
      const db = await open();
      const r = await db.query("select date 'infinity' as a, date '-infinity' as b, timestamp 'infinity' as c, timestamp '-infinity' as d, date '0044-03-15 (BC)' as e, date '12345-01-02' as f, timestamp '290000-01-01 01:02:03' as g, date '5000000-12-31' as h, date '0099-01-01' as i, timestamp '2020-01-02 03:04:05.678' as j", up);
      assert.deepEqual(rows(r)[0], ["infinity", "-infinity", "infinity", "-infinity", "0044-03-15 (BC)", "12345-01-02", "290000-01-01 01:02:03", "5000000-12-31", "0099-01-01", "2020-01-02 03:04:05"]);
      return db;
    },
    "queries only": async () => {
      const db = await open();
      for (const sql of ["explain analyze delete from one", "explain delete from one", "explain analyze create table z as select 1", "delete from one"]) {
        await db.query("select sum(x) from one", up);
        await rejects(db.query(sql, up), /only queries/, sql);
      }
      assert.deepEqual(rows(await db.query("select count(*) from one", up)), [[2]]);
      assert.equal((await db.query("explain analyze select count(*) from one", up)).rowCount, 1);
      return db;
    },
    "tables made in SQL": async () => {
      for (const build of ["full", "auto"]) {
        const db = await open({ one: { x: [1, 2, 3] } }, { build });
        const made = await db.query("-- big ones\ncreate table Big as select x, x * 10 as y from one where x > ? order by x;", { params: [1] });
        assert.deepEqual([rows(made), made.engine, made.columns[0].name], [[[2]], "facetful", "Count"]);
        const r = await db.query("select sum(y) as s from big", { engine: "facetful" });
        assert.deepEqual(rows(r), [[50]], "in the other case, asked of the first table");
        assert.deepEqual(rows(await db.query("select sum(y) from big", up)), [[50]], "read by DuckDB");
        // one facetful cannot work out, from one that was made
        const w = await db.query('create table "a b" as(select x, row_number() over (order by x desc) as rn, x, [x] as l from big)');
        assert.equal(w.engine, "duckdb");
        assert.match(w.reason, /./);
        assert.deepEqual(rows(await db.query('select x, rn, x_1, l from "a b" order by x', { engine: "facetful" })), [[2, 2, 2, "[2]"], [3, 1, 3, "[3]"]]);
        // what there is, and where it came from
        const list = await db.tables();
        assert.deepEqual(list.map((t) => [t.name, t.rows, t.engine]), [["one", 3, undefined], ["Big", 2, "facetful"], ["a b", 2, "duckdb"]]);
        assert.equal(list[1].sql, "select x, x * 10 as y from one where x > 1 order by x;");
        // replaced in another case, out of itself, with DuckDB's image of it
        await rejects(db.query("create table BIG as select 1 as z"), /already.*REPLACE/, "a second of the name");
        assert.equal((await db.query("create table if not exists big as select 1 as z")).rowCount, 0);
        await db.query("create or replace temp table BIG as select y + 1 as y from big");
        assert.deepEqual(rows(await db.query("select sum(y) from big")), [[52]]);
        assert.deepEqual(rows(await db.query("select sum(y) from big", up)), [[52]]);
        assert.deepEqual((await db.tables()).map((t) => t.name).sort(), ["BIG", "a b", "one"]);
        // held to an engine
        assert.equal((await db.query("create table d as select x from one", up)).engine, "duckdb");
        await rejects(db.query("create table e as select [x] as l from one", { engine: "facetful" }), /./, "held to facetful");
        await rejects(db.query("create table e as select 9007199254740993::hugeint as big"), /past 2\^53/, "one it would have to round");
        await rejects(db.query("create table e as select nope from one"), /nope/, "a mistake");
        assert.ok(!(await db.tables()).some((t) => t.name === "e"));
        db.close();
      }
    },
    "a table dropped is no name for another": async () => {
      for (const strictTables of [false, true]) {
        const db = await Facetful.open({ duckdb: { copy: true }, strictTables });
        await db.load("one", image({ x: [1, 2, 3] }));
        await db.query("create table Gone as select x from one where x = 1");
        assert.deepEqual(rows(await db.query("select count(x) from gone", up)), [[1]]);
        const h = await db.prepare("select x from gone", { table: "Gone" });
        await db.query("drop table gone");
        await rejects(db.query("select count(x) from gone"), /gone/, "facetful");
        await rejects(db.query("select count(*) from one join GONE using (x)"), /gone/i, "a join");
        await rejects(db.query("select count(x) from gone", up), /gone/, "DuckDB");
        await rejects(db.query("select [x] from Gone"), /gone/i, "either");
        await rejects(h.page(0, 1), /stale/, "a prepared result over it");
        await h.close();
        assert.equal((await db.query("select x as gone from one")).engine, "facetful", "a column of the name");
        await rejects(db.query("drop table gone"), /no table/, "twice");
        await db.query("drop table if exists gone; -- twice");
        await db.query("create table GONE as select x from one where x > 1");
        for (const engine of ["facetful", "duckdb"]) assert.deepEqual(rows(await db.query("select count(x) from Gone", { engine })), [[2]], "made again");
        db.close();
      }
    },
    "what SQL may not change": async () => {
      const db = await open({ One: { x: [1, 2] } });
      await db.openDuckDB("f", file());
      for (const engine of [undefined, "duckdb"]) {
        await rejects(db.query("create table one as select 1 as z", { engine }), /already/, "the page's");
        await rejects(db.query("create or replace table one as select 1 as z", { engine }), /loaded by the page/, "the page's, replaced");
        await rejects(db.query("create table t as select 1 as z", { engine }), /stands for/, "t");
        await rejects(db.query("create table owners as select 1 as z", { engine }), /file/, "a file's");
      }
      await rejects(db.query("drop table one"), /loaded by the page/, "the page's, dropped");
      await rejects(db.query("drop table owners"), /read only/, "a file's, dropped");
      for (const sql of ["create table z (a int)", "create view v as select 1", "drop view v", "create or replace table if not exists z as select 1", "drop table a, b", "create table m.z as select 1", "drop table one cascade"]) {
        await rejects(db.query(sql), /these run here/, sql);
      }
      await rejects(db.query("create table z as delete from one", up), /only queries/, "a write inside");
      await rejects(db.query("create table z as select 1; drop table one", up), /one statement|single/i, "two at once");
      assert.deepEqual(rows(await db.query("select count(x) from one")), [[2]]);
      // the page may, and then it is a table a query made
      await db.materialize("One", "select x from one where x = 1");
      assert.deepEqual(rows(await db.query("select count(x) from one", { table: "One" })), [[1]]);
      await db.load("One", image({ x: [7] }));
      await rejects(db.query("drop table one"), /loaded by the page/, "loaded again");
      assert.deepEqual(rows(await db.query("select x from one")), [[7]]);
      return db;
    },
    "in order, in a batch and without waiting": async () => {
      const db = await open({ one: { x: [1, 2, 3] } });
      const [, , a, , b] = await db.query(["create table s as select x from one where x > 1", "create table s2 as select [x] as l from s", "select count(*) from s2", "create or replace table s as select x from s where x > 2", "select count(x) from s"]);
      assert.deepEqual([rows(a), rows(b)], [[[2]], [[1]]]);
      const all = [db.query("create table late as select [x] as l, x from one"), db.query("select count(x) from late where x > 2"), db.query("create table never as select nope from one").catch(() => "failed"), db.query("drop table late"), db.query("select count(x) from late").catch((e) => e.message)];
      const [, n, failed, , gone] = await Promise.all(all);
      assert.deepEqual([rows(n), failed], [[[1]], "failed"]);
      assert.match(gone, /late/);
      return db;
    },
    "memory of tables replaced and dropped": async () => {
      const db = await open({ one: { x: Array.from({ length: 200_000 }, (_, i) => i * 7919 % 1000003) } });
      const sql = "create or replace table r as select x, x + 1 as y, x + 2 as z from one";
      for (let i = 0; i < 5; i++) await db.query(sql);
      const { wasmBytes } = await db.memoryStats();
      for (let i = 0; i < 40; i++) await db.query(i % 5 ? sql : "drop table r");
      assert.equal((await db.memoryStats()).wasmBytes, wasmBytes);
      assert.deepEqual(rows(await db.query("select count(y) from r")), [[200000]]);
      return db;
    },
    "exports": async () => {
      const db = await open({ one: { x: [1, 2] } });
      const text = async (blob) => blob.text();
      const odd = `select * from (values (1, 'a,b', 1.5::double, date '2020-01-02', timestamp '2020-01-02 03:04:05.678', true), (2, 'say "hi"' || chr(10) || 'é', 'nan', null, timestamp '1969-12-31 23:59:59.5', false), (null, '', 1e300, date '0044-03-15 (BC)', null, null), (4, null, -0.1, null, timestamp '2020-01-01', null)) v(n, "t ""x"", y", f, d, ts, b)`;
      assert.equal(await text(await db.export(odd)), 'n,"t ""x"", y",f,d,ts,b\n1,"a,b",1.5,2020-01-02,2020-01-02 03:04:05.678,true\n2,"say ""hi""\né",NaN,,1969-12-31 23:59:59.500,false\n,"",1e+300,0044-03-15 (BC),,\n4,,-0.1,,2020-01-01 00:00:00,\n');
      // DuckDB reads it as it was
      await db.addFile("odd.csv", await (await db.export(odd)).arrayBuffer());
      assert.deepEqual(rows(await db.query("from read_csv('odd.csv', allow_quoted_nulls = false)")), rows(await db.query(odd)));
      await rejects(db.export("select 9007199254740993::hugeint as big", { format: "csv" }), /cast it to text/, "rounded");
      const alone = await Facetful.open({ build: "lite" });
      await alone.load("one", image({ x: [1, 2] }));
      assert.equal(await text(await alone.export("select x from one where x > $n", { params: { n: 1 } })), "x\n2\n", "without DuckDB");
      await rejects(alone.export("from one", { format: "json" }), /needs the DuckDB tier/, "json without it");
      alone.close();

      const nested = "select x, [x, 2] as l, {'a': x} as s, '{\"k\": [1]}'::json as j, null as n from one order by x";
      assert.deepEqual(JSON.parse(await text(await db.export(nested, { format: "json" })))[1], { x: 2, l: [2, 2], s: { a: 2 }, j: { k: [1] }, n: null });
      assert.equal((await text(await db.export(nested, { format: "ndjson" }))).trim().split("\n").length, 2);
      assert.equal(await text(await db.export("select 1 as a where false", { format: "json" })).then((t) => JSON.parse(t).length), 0);
      for (const sql of ["select 1) to '/x'; select (1", "drop table one", "select 1; select 2"]) await rejects(db.export(sql, { format: "json" }), /./, sql);
      await rejects(db.export("from one", { format: "xlsx" }), /format/, "a format there is not");

      // a .duckdb file, opened again beside what it came from
      await db.query("create table \"it's\" as select x, x > 1 as big, 'it''s' as s from one");
      await db.query("create table l as select [x] as l from one");
      const all = await db.exportDuckDB();
      const bytes = await all.arrayBuffer();
      if (process.env.FACETFUL_KEEP) writeFileSync(process.env.FACETFUL_KEEP, new Uint8Array(bytes));
      const { tables } = await db.openDuckDB("out", bytes);
      assert.deepEqual(tables.map((t) => t.name).sort(), ["it's", "l", "one"]);
      assert.deepEqual(rows(await db.query(`select * from out.main."it's" order by x`)), [[1, false, "it's"], [2, true, "it's"]]);
      assert.deepEqual(rows(await db.query("select table_name, comment from duckdb_tables() where database_name = 'out' order by all", up)), [["it's", "select x, x > 1 as big, 'it''s' as s from one"], ["l", "select [x] as l from one"], ["one", null]]);
      await (await db.duckdb()).closeFile("out");
      assert.equal((await db.openDuckDB("few", await (await db.exportDuckDB({ tables: ["ONE"] })).arrayBuffer())).tables.length, 1);
      await rejects(db.exportDuckDB({ tables: ["nope"] }), /no table called 'nope'/, "a name there is not");
      return db;
    },
    "files of other kinds": async () => {
      const db = await open({ one: { x: [1, 2] } });
      const bytes = (s) => new TextEncoder().encode(s).buffer;
      await db.addFile("sales.csv", bytes("region,n\nnorth,1\nsouth,2\nnorth,5\n"));
      await db.addFile("x.json", bytes('[{"a": 1, "b": {"c": [1, 2]}}, {"a": 2}]'));
      assert.deepEqual(rows(await db.query("select region, sum(n) from 'sales.csv' group by all order by all")), [["north", 6], ["south", 2]]);
      const made = await db.query("create table sales as from 'sales.csv'");
      assert.deepEqual([rows(made), made.engine], [[[3]], "duckdb"]);
      assert.equal((await db.query("select region, count(*) as n from sales group by region", { table: "sales" })).engine, "facetful");
      assert.deepEqual(rows(await db.query("select a, b.c[2], b->>'$.c[0]' from read_json('x.json') order by a")), [[1, 2, "1"], [2, null, null]]);
      assert.deepEqual((await (await db.duckdb()).status()).files, ["sales.csv", "x.json"]);
      await db.addFile("sales.csv", bytes("region,n\neast,1\n"));
      assert.equal((await db.query("from 'sales.csv'")).rowCount, 1, "given again");
      await (await db.duckdb()).closeFile("sales.csv");
      await rejects(db.query("from read_csv('sales.csv')"), /sales.csv/, "taken away");
      await rejects(db.addFile("../x", bytes("a")), /name/, "a path");
      // the first thing there is
      const empty = await open({});
      await empty.addFile("n.csv", bytes("v\n3\n4\n"));
      await empty.query("create table n as from 'n.csv'");
      assert.deepEqual(rows(await empty.query("select sum(v) from n")), [[7]]);
      empty.close();
      return db;
    },
    "the worker dies": async () => {
      const db = await open();
      await db.openDuckDB("f", file());
      await db.query("select [x] from one", { table: "one" });
      const tier = await db.duckdb();
      const last = made.at(-1);
      const caught = soon(db.query("select count(*) from range(100000000000) t(i) where i % 7 = 1", up), "a query it was running").catch((e) => e);
      await new Promise((r) => setTimeout(r, 50));
      last.terminate();
      last.onerror({ message: "died" });
      assert.match((await caught).message, /worker failed: died/);
      assert.equal((await tier.status()).started, false);
      assert.deepEqual(rows(await soon(db.query("select [x] from one", { table: "one" }), "the next query")), [["[1]"], ["[2]"]]);
      await rejects(db.query("select count(*) from owners"), /open f again/, "a file that was open");
      await db.openDuckDB("f", file());
      assert.deepEqual(rows(await db.query("select count(*) from owners")), [[500]]);
      return db;
    },
    "DuckDB fails inside": async () => {
      const db = await open({ one: { a: [1], b: [0] } });
      // a bug of DuckDB's (1.5.5 has it too), after which it answers nothing
      await rejects(db.query("select (0, 0) < any(select a, b from one)", up), /INTERNAL/, "its bug");
      assert.deepEqual(rows(await db.query("select [a] from one")), [["[1]"]], "the next query");
      return db;
    },
    "a worker that does not start, then one that does": async () => {
      let n = 0;
      const real = new URL("./duckdb/worker.js", import.meta.url);
      const db = await open(undefined, { worker: () => { if (!n++) throw new Error("blocked"); return new Worker(real); } });
      await rejects(db.query("select [x] from one"), /blocked/, "the first");
      assert.equal((await db.query("select [x] from one")).rowCount, 2);
      return db;
    },
    "closing": async () => {
      let db = await open();
      const tier = await db.duckdb();
      await tier.closeFile("never opened");
      await tier.start();
      const [status, query, own] = [tier.status(), db.query("select [x] from one"), db.query("select x from one")];
      const all = Promise.all([status, query, own].map((p, i) => rejects(p, /closed/, `call ${i}, under way`)));
      db.close();
      await all;
      await rejects(db.query("select x from one"), /closed/, "a query after");
      await rejects(tier.start(), /closed/, "a start after");
      // asked for permission, closed, then permitted
      let yes;
      db = await open(undefined, { confirm: () => new Promise((r) => (yes = r)) });
      const waiting = db.query("select [x] from one");
      const refused = rejects(waiting, /closed/, "confirmed after the close");
      while (!yes) await new Promise((r) => setTimeout(r, 5));
      db.close();
      const before = made.length;
      yes(true);
      await refused;
      assert.equal(made.length, before, "a worker was made after the close");
    },
  };

  const only = process.argv[2];
  let failed = 0;
  for (const [name, check] of Object.entries(checks)) {
    if (only && !name.includes(only)) continue;
    made = [];
    try {
      const db = await soon(check(), name, 60_000);
      db?.close();
    } catch (e) {
      failed++;
      console.log(`FAIL ${name}\n  ${String(e?.message ?? e).split("\n").slice(0, 8).join("\n  ")}`);
    }
    for (const w of made) w.terminate();
  }
  console.log(failed ? `tiers in Node: ${failed} of ${Object.keys(checks).length} FAILED` : "tiers in Node: OK");
  process.exit(failed ? 1 : 0);
}
