// The two workers together in Node, through the public API: where a query
// goes when it moves between facetful and DuckDB, and what is left when one
// of them stops. The browser (browser-duckdb-smoke.mjs) covers reading images.
//
//   node js/facetful/tier-smoke.mjs [name of a check]
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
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
