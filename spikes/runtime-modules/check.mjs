// Same public API scenario in a real module worker and Node worker_threads.
import { Facetful } from "../../js/facetful/index.js";

function equal(a, b, label) {
  if (JSON.stringify(a) !== JSON.stringify(b)) throw Error(label + ": " + JSON.stringify(a).slice(0, 200));
}
const rows = (result) => [...result.rows()];
const facet =
  "select country, count(*) as n from t where status in ('status_0','status_1') group by country order by n desc, country";
const scan = "select count(*) as n from t where SeArCh ('country owner_1', country, owner)";
const typo = "select count(*) as n from t where search('countr owner_1', country, owner)";
const ranked = "select id, search_rank('owner_1',owner) as score from t order by score,id limit 10";
const cols = ["country", "owner"];

export async function check(origin) {
  const asset = (part) => origin + "/spikes/facet-spike/data-200000" + part + ".facetful";
  const wasm = (name) => origin + "/target/runtime-modules/" + name + ".wasm";
  const split = (mode) => {
    const workerUrl = new URL("./worker.mjs", import.meta.url);
    workerUrl.searchParams.set("search", wasm("search") + "?mode=" + mode);
    return Facetful.start({ wasmUrl: wasm("core"), workerUrl });
  };
  const requests = async (mode) => (await fetch(origin + "/count?mode=" + mode)).json();
  const out = {};
  for (const mode of ["full", "split"]) {
    const t0 = performance.now();
    const db = mode === "full" ? Facetful.start({ wasmUrl: wasm("full") }) : split(mode);
    try {
      await db.loadUrl("t", asset(".part1"));
      await db.attach(asset(".part2"), { table: "t" });
      const counts = rows(await db.query(facet));
      const first = performance.now();
      const h = await db.prepare("select id,country,capacity from t where capacity > 3");
      const page = rows(await h.page(70000, 70512));
      equal(page.length, 512, "retained page length");
      await db.query("select 'search( … )' as example from t limit 1");
      equal(await requests(mode), 0, "premature Search download");
      const start = performance.now();
      const [batch, rank] = await Promise.all([db.query([facet, scan, typo]), db.query(ranked)]);
      const searched = performance.now();
      equal(await requests(mode), mode === "full" ? 0 : 1, "one shared request");
      equal(rows(await h.page(70000, 70512)), page, "page after install");
      await db.buildSearchIndex(cols);
      await h.sort("capacity desc, id");
      const sorted = rows(await h.page(0, 32));
      const indexed = (await db.query([scan, typo, ranked])).map(rows);
      const suggestions = await db.searchSuggest("coun", { columns: cols });
      equal(suggestions.indexed, true, "index active");
      await h.close();
      const answers = { counts, page, sorted, batch: batch.map(rows), rank: rows(rank), indexed, suggestions };
      if (mode === "full") out.reference = answers;
      else equal(answers, out.reference, "Full vs split");
      out[mode] = { firstFacetMs: Math.round(first - t0), firstSearchBatchMs: Math.round(searched - start) };
    } finally {
      db.close();
    }
  }
  delete out.reference;
  const db = split("retry");
  try {
    await db.loadUrl("t", asset(""));
    for (const reason of ["503", "mismatch"]) {
      const error = await db.query(scan).then(
        () => "",
        (e) => e.message,
      );
      if (!error.includes(reason)) throw Error("expected " + reason + ", got " + error);
      equal(rows(await db.query("select count(*) as n from t")), [{ n: 200000 }], "core after failed install");
    }
    const part = await (await fetch(asset(".part1"))).arrayBuffer();
    const sig = { params: ["int"], returns: "int", perRow: true };
    await db.registerFunction("marker", sig, (x) => 7);
    const before = db.query("select marker(id) as v from t where search('country',country,owner) limit 1", {
      table: "t",
    });
    const registration = db.registerFunction("marker", sig, (x) => 9);
    const replacement = db.load("t", part);
    const [old] = await Promise.all([before, registration, replacement]);
    equal(rows(old), [{ v: 7 }], "pending query sees old function and table");
    equal(rows(await db.query("select marker(1) as v from t limit 1")), [{ v: 9 }], "replacement function");
    equal(await requests("retry"), 3, "retry count");
  } finally {
    db.close();
  }
  const streaming = split("stream");
  try {
    await streaming.loadUrl("t", asset(""), { searchColumns: cols });
    await streaming.searchReady({ table: "t" });
    equal((await streaming.searchSuggest("coun", { columns: cols })).indexed, true, "streamed index");
    equal(await requests("stream"), 1, "streamed search request");
  } finally {
    streaming.close();
  }
  const preload = split("preload");
  try {
    await preload._call({ cmd: "loadSearch" });
    await preload.loadUrl("t", asset(""));
    await preload.query(scan);
    equal(await requests("preload"), 1, "preloaded module reused");
  } finally {
    preload.close();
  }
  await checkBase(origin, asset, requests);
  out.facets = "matched Lite";
  return out;
}

function baseOptions(origin, mode) {
  const wasm = origin + "/target/runtime-modules/";
  const workerUrl = new URL("./worker.mjs", import.meta.url);
  workerUrl.searchParams.set("general", wasm + "general.wasm?mode=" + mode);
  return { wasmUrl: wasm + "base.wasm", workerUrl };
}

const dims = ["status", "fuel", "region", "country", "owner"];
function refresh(filters, columns = dims, measure = "capacity") {
  const sql = (key) => {
    const conditions = filters.filter(([d]) => d !== key).map(([, clause]) => clause);
    const where = conditions.length ? " where " + conditions.join(" and ") : "";
    const group = key ? ' group by "' + key + '" order by n desc, k limit 20' : "";
    const select = key ? '"' + key + '" as k, ' : "";
    const sum = measure ? ', sum("' + measure + '") as mw' : "";
    return "select " + select + "count(*) as n" + sum + " from t" + where + group;
  };
  return [...columns.map(sql), sql(null)];
}

async function checkBase(origin, asset, requests) {
  // Force a miss after a facet. The first fetch fails, then the same
  // statements retry. Count every UDF call inside the dedicated worker.
  const retry = Facetful.start(baseOptions(origin, "general-retry"));
  try {
    await retry.loadUrl("t", asset(""));
    const sig = { params: ["int"], returns: "int", perRow: true };
    await retry.registerFunction("visit", sig, (x) => {
      globalThis.visits = (globalThis.visits ?? 0) + 1;
      return 1;
    });
    const mixed = [facet, "select sum(visit(id)) as n from t"];
    const error = await retry.query(mixed).then(
      () => "",
      (e) => e.message,
    );
    if (!error.includes("503")) throw Error("expected General fetch failure, got " + error);
    equal(rows(await retry.query("select count(*) as n from t")), [{ n: 200000 }], "Base after failed install");
    equal(await requests("general-retry"), 1, "no retry on facet");
    equal(rows((await retry.query(mixed))[1]), [{ n: 200000 }], "UDF result on retry");
    await retry.registerFunction("visits_so_far", sig, (x) => globalThis.visits);
    equal(rows(await retry.query("select visits_so_far(id) as n from t limit 1")), [{ n: 200000 }], "one call per row");
    equal(await requests("general-retry"), 2, "General retry count");
  } finally {
    retry.close();
  }
  const errors = Facetful.start(baseOptions(origin, "errors"));
  try {
    await errors.loadUrl("t", asset(""));
    const failure = await errors.query([facet, "select missing from t"]).then(
      () => "",
      (e) => e.message,
    );
    if (!/statement 1:.*missing/s.test(failure)) throw Error("lost diagnostic: " + failure);
    equal(await requests("errors"), 1, "General for diagnostics");
  } finally {
    errors.close();
  }
  const reference = Facetful.start({ wasmUrl: origin + "/target/runtime-modules/lite.wasm" });
  const db = Facetful.start(baseOptions(origin, "facets"));
  const both = [reference, db];
  const compare = async (sql, options) => {
    const answers = await Promise.all(both.map(async (engine) => (await engine.query(sql, options)).map(rows)));
    equal(answers[1], answers[0], "Base vs Lite " + sql.at(-1));
    return answers[1];
  };
  try {
    await Promise.all(both.map((engine) => engine.loadUrl("t", asset(""))));
    const multi = ["status", "status in ('status_0','status_1','absent','status_1')"];
    const eq = ["country", "country = :country"];
    const range = ["id", "id between 12 and 170001"];
    for (const filters of [
      [],
      [multi],
      [multi, eq],
      [multi, eq, range],
      [range],
      [["country", "country = 'absent'"]],
    ]) {
      await compare(refresh(filters), { dictText: true, params: { country: "country_0" } });
    }
    await compare([facet, "select count(*) as n from t where 10 < id and id <> 100"]);
    for (const sql of [
      facet,
      "select country, count(*) as n from t group by country limit 5",
      "select count(*) as n, sum(capacity) as mw from t where status = 'status_1'",
    ]) {
      const singles = await Promise.all(both.map(async (engine) => rows(await engine.query(sql))));
      equal(singles[1], singles[0], "single " + sql);
    }
    equal(await requests("facets"), 0, "premature General download");
    const sig = { params: ["int"], returns: "int", perRow: true };
    await Promise.all(both.map((engine) => engine.registerFunction("marker", sig, (x) => 7)));
    const mixed = [facet, "select marker(id) as v from t limit 1", "select count(*) as n from t where capacity > 0.25"];
    const before = compare(mixed);
    const replacement = db.registerFunction("marker", sig, (x) => 9);
    equal((await before)[1], [{ v: 7 }], "UDF before deferred install");
    await replacement;
    equal(rows(await db.query("select marker(id) as v from t limit 1")), [{ v: 9 }], "UDF after install");
    await compare(refresh([multi, range]));
    const page = async (engine) => {
      const h = await engine.prepare("select id,country from t where id > 71");
      try {
        return rows(await h.page(11, 33));
      } finally {
        await h.close();
      }
    };
    equal(await page(db), await page(reference), "prepared after General");
    equal(await requests("facets"), 1, "one General request");
  } finally {
    both.forEach((engine) => engine.close());
  }
}

// Time through the public API returning all first results. Do the correctness
// checks and server request accounting outside the timed intervals.
export async function benchmark(origin, gem) {
  const columns = gem
    ? ["Status", "Type", "Region", "Country/area", "Technology", "Subregion", "Fuel (combustion only)", "CHP"]
    : dims;
  const filters = gem
    ? [
        ["Region", "Region='Asia'"],
        ["Status", "Status in ('operating','construction')"],
      ]
    : [
        ["country", "country='country_0'"],
        ["status", "status in ('status_0','status_1')"],
      ];
  const batches = [[], filters.slice(1), filters].map((f) => refresh(f, columns, gem ? "Capacity (MW)" : null));
  const query = 'select "' + columns[0] + '" as k from t limit 10';
  const samples = { lite: [], base: [] };
  let expected;
  for (let i = 0; i < 32; i++) {
    for (const mode of i % 2 ? ["base", "lite"] : ["lite", "base"]) {
      const key = mode + i;
      const requests = async () => (await fetch(origin + "/count?mode=" + key)).json();
      const workerUrl = new URL("/" + mode + ".js", origin);
      if (mode === "base") workerUrl.searchParams.set("general", origin + "/general.wasm?mode=" + key);
      const start = performance.now();
      const db = Facetful.start({ wasmUrl: origin + "/" + mode + ".wasm", workerUrl });
      try {
        await db.loadUrl("t", origin + "/bench.ff");
        const run = async (batch) => (await db.query(batch, { dictText: true })).map(rows);
        const first = await run(batches[0]);
        const firstMs = performance.now() - start;
        const clicks = [];
        const answers = [first];
        for (let j = 0; j < 10; j++) {
          const t = performance.now();
          const result = await run(batches[1 + (j % 2)]);
          clicks.push(performance.now() - t);
          answers.push(result);
        }
        equal(await requests(), 0, "General before first unsupported query");
        const { wasmBytes } = await db.memoryStats();
        const t = performance.now();
        const other = rows(await db.query(query));
        const generalMs = performance.now() - t;
        equal(await requests(), mode === "base" ? 1 : 0, "General after first unsupported query");
        answers.push(other);
        expected ??= answers;
        equal(answers, expected, "benchmark answers");
        samples[mode].push({ firstMs, clicks, generalMs, wasmBytes });
      } finally {
        db.close();
      }
    }
  }
  function summary(values) {
    const sorted = values.sort((a, b) => a - b);
    const n = sorted.length;
    const round = (x) => Math.round(x * 100) / 100;
    return {
      median: round((sorted[n / 2 - 1] + sorted[n / 2]) / 2),
      p95: round(sorted[Math.ceil(0.95 * n) - 1]),
      max: round(sorted[n - 1]),
    };
  }
  return Object.fromEntries(
    Object.entries(samples).map(([mode, runs]) => [
      mode,
      {
        samples: runs.length,
        firstMs: summary(runs.map((r) => r.firstMs)),
        clickMs: summary(runs.flatMap((r) => r.clicks)),
        generalMs: summary(runs.map((r) => r.generalMs)),
        wasmBytes: summary(runs.map((r) => r.wasmBytes)),
      },
    ]),
  );
}
