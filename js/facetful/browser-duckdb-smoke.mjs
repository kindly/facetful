// The two tiers together in a headless browser (smoke-browser.mjs), through
// the public API: SQL facetful passes on is answered by DuckDB, which reads
// the tables' images or, with "copy", is sent the columns.
//
//   node js/facetful/browser-duckdb-smoke.mjs [build] [copy]
//
// FACETFUL_PACKAGE: the folder of an installed package to test, in place of
// this one (scripts/package-smoke.mjs).
import { createServer } from "node:http";
import { readFileSync, existsSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { openBrowser } from "./smoke-browser.mjs";

const root = fileURLToPath(new URL("../../", import.meta.url));
const build = process.argv[2] ?? "auto";
const copy = process.argv[3] === "copy";

async function page(build, copy) {
  const { Facetful } = await import("/js/facetful/index.js");
  const log = [];
  let at = "";
  const step = async (name, f) => {
    at = name;
    const t0 = performance.now();
    const v = await f();
    log.push(`${name}: ${(performance.now() - t0).toFixed(1)} ms`);
    return v;
  };
  const eq = (a, b, what) => {
    if (JSON.stringify(a) !== JSON.stringify(b)) throw new Error(`${at}, ${what}: ${JSON.stringify(a)} != ${JSON.stringify(b)}`);
  };
  const fails = async (f, pattern, what) => {
    let e;
    try { await f(); } catch (err) { e = err; }
    if (!e || !pattern.test(e.message)) throw new Error(`${what}: ${e ? e.message : "no error"}`);
    return e;
  };
  const rows = (r) => [...r.rows()];
  const url = "/spikes/facet-spike/data-200000.facetful";
  const fetched = () => performance.getEntriesByType("resource").map((e) => new URL(e.name).pathname);
  try {
    // without the tier: facetful refuses, and says DuckDB could
    const alone = await Facetful.open({ build });
    await alone.loadUrl("t", url);
    const top = "select country, capacity, row_number() over (partition by country order by capacity desc, id) as rn from t qualify rn <= 2 order by country, rn limit 6";
    const refused = await fails(() => alone.query(top), /window functions/, "no tier");
    eq(refused.unsupported, true, "unsupported");
    alone.close();

    // preload: not before the first answer, then without being asked; and
    // not for a page that has closed
    at = "preload";
    const up = async (db) => (await (await db.duckdb()).status()).started;
    const early = await Facetful.open({ build, duckdb: { copy, preload: true, confirm: () => { throw new Error("confirm was asked"); } } });
    await early.loadUrl("t", url);
    await new Promise((r) => setTimeout(r, 300));
    if (fetched().some((p) => /duckdb/.test(p))) throw new Error("before the first query");
    await early.query("select count(*) as n from t");
    for (let i = 0; !(await up(early)); i++) {
      if (i > 100) throw new Error("DuckDB did not load");
      await new Promise((r) => setTimeout(r, 50));
    }
    await step("window query, preloaded", () => early.query(top));
    early.close();
    let made = 0;
    const gone = await Facetful.open({ build, duckdb: { preload: true, worker: () => { made++; throw new Error("made"); } } });
    await gone.loadUrl("t", url);
    await gone.query("select count(*) as n from t");
    gone.close();
    await new Promise((r) => setTimeout(r, 400));
    eq(made, 0, "loaded after close");
    performance.clearResourceTimings();

    const asked = [];
    let answer = false;
    const db = await Facetful.open({ build, duckdb: { copy, confirm: (q) => (asked.push(q), answer) } });
    await db.loadUrl("t", url);
    const facet = "select fuel, count(*) as n, from t where capacity > 3 group by all order by all";
    const f = await step("facet, facetful", () => db.query(facet));
    eq(f.engine, "facetful", "engine");
    if (fetched().some((p) => /duckdb/.test(p))) throw new Error("DuckDB was fetched before it was needed");
    await fails(() => db.query(top), /window functions/, "declined");
    eq(asked.length, 1, "asked once");
    if (!asked[0].reason) throw new Error("confirm was given no reason");
    answer = true;

    const w = await step("window query, first (DuckDB starts)", () => db.query(top));
    eq(w.engine, "duckdb", "engine");
    if (copy) eq([...w.copied.t].sort(), ["capacity", "country", "id"], "copied");
    else eq(w.copied, undefined, "copied, though it can be read");
    eq(w.rowCount, 6, "rows");
    const best = (await db.query("select max(capacity) as m from t where country = 'country_0'")).column("m")[0];
    eq(rows(w)[0], { country: "country_0", capacity: best, rn: 1 }, "the largest first");
    const w2 = await step("window query, again", () => db.query(top));
    eq(w2.copied, undefined, "copied again");
    eq(rows(w2), rows(w), "the same again");
    eq(asked.length, 2, "not asked once DuckDB is up");
    const q = await step("p90 by fuel (1 more column)", () => db.query("select fuel, quantile_cont(capacity, 0.9) as p90 from t group by all order by all"));
    eq([q.engine, q.copied], ["duckdb", copy ? { t: ["fuel"] } : undefined], "only the new column");

    // the two agree where both can answer
    for (const sql of [
      facet,
      "select country, round(sum(capacity), 3) as mw from t where fuel = 'fuel_1' or capacity > 100 group by country order by mw desc, country limit 20",
      "select count(*) as n, min(id) as a, max(id) as b from t",
      "select * from t order by id limit 3",
    ]) {
      const [a, b] = [await db.query(sql, { engine: "facetful" }), await db.query(sql, { engine: "duckdb" })];
      eq([a.engine, b.engine], ["facetful", "duckdb"], sql);
      eq(rows(b), rows(a), sql);
    }

    // parameters, a batch with one statement of each, a mistake
    at = "parameters";
    const p = await db.query("select country, list(distinct fuel order by fuel) as fuels from t where country = $c group by all", { params: { c: "country_3" } });
    eq([p.engine, p.rowCount], ["duckdb", 1], "parameters");
    const batch = await db.query(["select count(*) as n from t", "select median(capacity) as m from t", "select mode(fuel) as f from t"]);
    eq(batch[0].column("n"), [200000], "batch");
    eq(batch[2].engine, "duckdb", "batch");
    const wrong = await fails(() => db.query("select contry from t"), /unknown column 'contry'/, "a typo");
    eq(wrong.unsupported, undefined, "a typo is final");
    await fails(() => db.query(top, { engine: "facetful" }), /window functions/, "held to facetful");
    await fails(() => db.query("delete from t", { engine: "duckdb" }), /./, "a write");
    eq((await db.query("select count(*) as n from t", { engine: "duckdb" })).column("n"), [200000], "after a write was refused");

    let otherRows = 200000;
    if (build === "lite") { // which has no materialize
      await fails(() => db.materialize("other", "select 1"), /sql or full/, "materialize");
      await db.loadUrl("other", url);
    } else {
      // an answer from DuckDB as a facetful table
      const m = await step("materialize a window query", () => db.materialize("ranked", "select id, country, capacity, rank() over (partition by country order by capacity desc) as r from t", { table: "t" }));
      eq([m.rows, m.engine], [200000, "duckdb"], "materialize");
      const back = await step("facet on it, facetful", () => db.query("select r, count(*) as n from ranked group by r order by r limit 1", { table: "ranked" }));
      eq(back.engine, "facetful", "engine");
      // the table replaced: the copy follows it
      at = "replace";
      await db.query("select median(capacity) from ranked", { table: "ranked" });
      await db.materialize("ranked", "select id, country, capacity from t limit 10", { table: "t" });
      eq((await db.query("select count(*) as n from ranked", { table: "ranked", engine: "duckdb" })).column("n"), [10], "a replaced table");

      // each copy holds its own table's values, though one is called t
      at = "two tables";
      await db.materialize("other", "select id + 1000000 as id, 'x' as country from t limit 5", { table: "t" });
      const two = "select (select min(id) from other) as a, (select count(*) from other) as b, (select median(id) from t) as c";
      eq(rows(await db.query(two, { table: "other", engine: "duckdb" }))[0].b, 5, "the other table's rows");
      if (!(rows(await db.query("select min(id) as a, median(id) from other", { table: "other" }))[0].a >= 1000000)) throw new Error("the other table's values");
      otherRows = 5;
    }

    // a table kept in OPFS, open in facetful at the same time; and one in two
    // parts, which has no one image to read
    at = "OPFS";
    const med = "select median(capacity) as m, count(distinct owner) as o from saved";
    const want = rows(await db.query(med.replace("saved", "t"), { table: "t" }));
    await db.storeOpfs("smoke/t.facetful", await (await fetch(url)).arrayBuffer());
    await db.loadOpfs("saved", "smoke/t.facetful");
    const kept = await db.query(med, { table: "saved", engine: "duckdb" });
    eq(rows(kept), want, "a table in OPFS");
    if (!copy) eq(kept.copied, undefined, "a table in OPFS was copied");
    eq((await db.query("select count(*) as n from saved where capacity > 3", { table: "saved", engine: "facetful" })).rowCount, 1, "facetful still reads it");
    at = "parts";
    const part = (n) => url.replace(".facetful", `.part${n}.facetful`);
    await db.loadUrl("split", part(1));
    const first = await db.query("select count(*) as n from split", { table: "split", engine: "duckdb" });
    eq(first.column("n"), [200000], "one part");
    await db.attach(part(2), { table: "split" });
    const whole = await db.query(med.replace("saved", "split"), { table: "split", engine: "duckdb" });
    eq(rows(whole), want, "both parts");
    if (!whole.copied?.split) throw new Error("a table in parts must be copied");

    // a name that only stands for the queried table, in either case, and then
    // for a file's
    at = "names";
    for (const [name, table, n] of [["x", "t", 200000], ["X", "other", otherRows], ["x", "t", 200000], ["owners", "t", 200000]]) {
      eq((await db.query(`select count(id) as n from ${name}`, { table, engine: "duckdb" })).column("n"), [n], `${name} for ${table}`);
    }

    // a .duckdb file as it is
    const file = await (await fetch("/js/facetful/duckdb/smoke.duckdb")).arrayBuffer();
    const opened = await step("open a .duckdb file", () => db.openDuckDB("reg", file));
    eq(opened.tables.map((t) => t.name).sort(), ["big_regions", "elsewhere", "other", "owners", "tags"], "its tables");
    eq(opened.tables.filter((t) => t.error).map((t) => t.name).sort(), ["elsewhere", "other"], "a view that cannot work, and a name facetful has");
    eq((await db.query("select count(*) as n from other", { table: "other", engine: "duckdb" })).column("n"), [otherRows], "facetful's own table keeps its name");
    eq((await db.query("select count(*) as n from reg.other")).column("n"), [3], "the file's by its full name");
    eq((await db.query("select sum(n) as n from big_regions")).column("n"), [500], "a view in the file");
    const o = await step("query it", () => db.query("from owners select count(*) as n"));
    eq([o.engine, o.column("n")], ["duckdb", [500]], "a table in the file");
    eq((await db.query("select count(*) as n from reg.owners")).column("n"), [500], "by its full name");
    const j = await step("join it to a facetful table", () => db.query("select owners.region, count(*) as n from t join owners using (owner) group by all order by all"));
    eq(j.engine, "duckdb", "a join across");
    if (!(j.rowCount > 0)) throw new Error("the join found nothing");
    if (build !== "lite") {
      const mo = await db.materialize("own", "from owners");
      eq(mo.rows, 500, "materialize from the file");
      eq((await db.query("select region, count(*) as n from own group by all order by all", { table: "own" })).engine, "facetful", "then facetful's");
    }
    if (build !== "lite") {
      // tables made in SQL, one in each engine and read by both, and files of them
      await step("create table, facetful", () => db.query("create table by_fuel as select fuel, count(*) as n from t group by fuel", { table: "t" }));
      const made = await step("create table, DuckDB", () => db.query("create table top as select fuel, n, rank() over (order by n desc) as r from by_fuel"));
      eq(made.engine, "duckdb", "made by");
      const top3 = rows(await db.query("select fuel from top where r <= 3 order by r", { engine: "facetful" }));
      eq(rows(await db.query("select fuel from top where r <= 3 order by r", { engine: "duckdb" })), top3, "the two read it alike");
      await db.query("create or replace table top as select fuel from top where r <= 3 order by r");
      eq(rows(await db.query("from top", { engine: "duckdb" })), top3, "replaced, out of itself");
      const csv = await step("export csv", () => db.export("from t", { table: "t" }));
      eq((await csv.text()).split("\n").length, 200002, "csv lines");
      eq(JSON.parse(await (await db.export("from top", { format: "json" })).text()), top3, "json");
      const out = await step("export .duckdb", () => db.exportDuckDB({ tables: ["t", "top"] }));
      await db.openDuckDB("out", await out.arrayBuffer());
      const sum = "select count(*) as n, round(sum(capacity), 3) as mw, count(distinct owner) as o from ";
      eq(rows(await db.query(`${sum} out.main.t`, { engine: "duckdb" })), rows(await db.query(`${sum} t`, { table: "t" })), "the file's rows");
      await (await db.duckdb()).closeFile("out");
      await db.query("drop table top");
      await fails(() => db.query("from top"), /top/, "dropped");
      await db.addFile("s.csv", csv.size && (await csv.arrayBuffer()));
      eq((await step("create table from a csv", () => db.query("create table s as from 's.csv'"))).column("Count"), [200000], "from a csv");
    }
    eq((await db.query("select 'owners' as s from t limit 1", { table: "t" })).engine, "facetful", "a word that is no table");
    await fails(() => db.prepare("select count(*) as n from owners"), /DuckDB file/, "prepare over a file's table");
    const nested = await db.query("select id, tags, pt, price from tags order by id limit 1");
    eq(nested.rowCount, 1, "nested types");
    const nestedRow = rows(nested)[0];
    const status = await (await db.duckdb()).status();
    await (await db.duckdb()).closeFile("reg");
    db.close();
    return { ok: true, log, nestedRow, status, startMs: status.startMs };
  } catch (e) {
    return { ok: false, error: String((e && e.stack) || e), at, log };
  }
}

const TYPES = { ".js": "text/javascript", ".mjs": "text/javascript", ".wasm": "application/wasm" };
const done = Promise.withResolvers();
const server = createServer(async (req, res) => {
  if (req.method === "POST") {
    let body = "";
    for await (const chunk of req) body += chunk;
    res.end();
    return done.resolve(JSON.parse(body));
  }
  const path = decodeURIComponent(new URL(req.url, "http://x").pathname);
  if (path === "/smoke.html") {
    res.writeHead(200, { "content-type": "text/html" });
    return res.end(`<!doctype html><meta charset="utf-8"><script type="module">(${page})(${JSON.stringify(build)}, ${copy}).then((r) => fetch("/done", { method: "POST", body: JSON.stringify(r) }))</script>`);
  }
  const installed = process.env.FACETFUL_PACKAGE && path.startsWith("/js/facetful/") && !path.endsWith(".duckdb");
  const base = installed ? join(process.env.FACETFUL_PACKAGE, "/") : root;
  const file = join(base, installed ? path.slice("/js/facetful".length) : path);
  if (!file.startsWith(base) || !existsSync(file)) { res.writeHead(404); return res.end(); }
  res.writeHead(200, { "content-type": TYPES[path.slice(path.lastIndexOf("."))] ?? "application/octet-stream" });
  res.end(readFileSync(file));
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const browser = await openBrowser(`http://127.0.0.1:${server.address().port}/smoke.html`);
const fail = (why) => { console.error(`browser DuckDB smoke: FAIL (${build}, ${browser.engine}): ${why}`); process.exit(1); };
const watchdog = setTimeout(() => fail(`timed out after 120 s\n${browser.stderr()}`), 120_000);
const out = await Promise.race([done.promise, browser.exited]).catch((e) => fail(e.message));
clearTimeout(watchdog);
console.log(out.log.join("\n"));
if (!out.ok) fail(`at "${out.at}": ${out.error}`);
console.log(JSON.stringify({ nested: out.nestedRow, status: out.status }));
console.log(`browser DuckDB smoke: OK (${build}, ${browser.engine})`);
await browser.close();
process.exit(0);
