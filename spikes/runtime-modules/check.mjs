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
  function auto(mode, prefetch = false, timeoutMs) {
    const workerUrl = new URL(mode === "missed" ? "./missed-search.mjs" : "./worker.mjs", import.meta.url);
    if (timeoutMs) workerUrl.searchParams.set("moduleTimeoutMs", timeoutMs);
    workerUrl.searchParams.set("search", wasm("auto-search") + "?mode=" + mode);
    workerUrl.searchParams.set("general", wasm("auto-general") + "?mode=" + mode + "-sql");
    return Facetful.start({ wasmUrl: wasm("auto"), workerUrl, prefetch });
  }
  const out = {};
  for (const mode of ["full", "split", "auto"]) {
    const t0 = performance.now();
    const db = mode === "full" ? Facetful.start({ wasmUrl: wasm("full") }) : mode === "auto" ? auto(mode) : split(mode);
    try {
      await db.loadUrl("t", asset(".part1"));
      await db.attach(asset(".part2"), { table: "t" });
      const counts = rows(await db.query(facet));
      const first = performance.now();
      if (mode === "auto") equal(await requests("auto-sql"), 0, "plain facet in Base");
      const h = await db.prepare("select id,country,capacity from t where capacity > 3");
      if (mode === "auto") equal(await requests("auto-sql"), 1, "General for prepare");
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
  await checkCombined(auto, wasm, asset, requests);
  await checkPrefetch(origin, auto, asset, requests);
  await checkRecovery(origin, auto, asset, requests);
  out.recovery = "timeout, ordering, concurrent attach, index fallback and foreground retry";
  out.prefetch = "nonblocking, shared and retryable";
  out.combined = "both install orders matched Full";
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

async function checkPrefetch(origin, auto, asset, requests) {
  const started = (mode) => fetch(origin + "/started?mode=" + mode, { signal: AbortSignal.timeout(5000) });
  const held = auto("held", true);
  try {
    const firstError = await held.query(facet).then(
      () => "",
      (e) => e.message,
    );
    if (!firstError.includes("no table loaded")) throw Error("expected missing table error");
    await held.loadUrl("t", asset(""));
    equal(await requests("held"), 0, "no speculative Search during load");
    equal(await requests("held-sql"), 0, "no speculative General during load");
    const expected = rows((await held.query([facet]))[0]);
    await Promise.all([started("held"), started("held-sql")]);
    const warm = held.prefetch(); // shares the two blocked automatic requests
    equal(rows(await held.query(facet)), expected, "Base passes both held responses");
    const search = held.query(scan);
    equal(rows(await held.query(facet)), expected, "Base after Search joins held prefetch");
    await fetch(origin + "/release");
    await Promise.all([warm, search]);
    await held.query(ranked);
    await held.prefetch();
    equal(await requests("held"), 1, "Search fetch reused");
    equal(await requests("held-sql"), 1, "General fetch reused");
  } finally {
    await fetch(origin + "/release");
    held.close();
  }

  const selective = auto("selective", ["search", "search"]);
  try {
    await selective.loadUrl("t", asset(""));
    await selective.query(facet);
    await started("selective");
    await selective.prefetch(["search"]);
    await selective.query(scan);
    equal(await requests("selective"), 1, "one prefetched Search");
    equal(await requests("selective-sql"), 0, "no unrequested General");
  } finally {
    selective.close();
  }

  const retry = auto("hint-error");
  try {
    await retry.loadUrl("t", asset(""));
    const error = await retry.prefetch(["search"]).then(
      () => "",
      (e) => e.message,
    );
    if (!error.includes("503")) throw Error("missing prefetch error: " + error);
    await retry.query(facet);
    await retry.query(scan);
    equal(await requests("hint-error"), 2, "failed prefetch retried on demand");
    equal(await requests("hint-error-sql"), 0, "no collateral download");
  } finally {
    retry.close();
  }
}

async function checkRecovery(origin, auto, asset, requests) {
  const started = (mode) => fetch(origin + "/started?mode=" + mode, { signal: AbortSignal.timeout(5000) });
  const release = (mode) => fetch(origin + "/release?mode=" + mode);
  const count = "select count(*) as n from t";
  const plain = "select id from t limit 1";
  const message = (promise) =>
    promise.then(
      () => "",
      (e) => e.message,
    );
  const expect = (actual, reason) => {
    if (!actual?.includes(reason)) throw Error("expected " + reason + ", got " + actual);
  };
  const missed = auto("missed");
  try {
    await missed.loadUrl("t", asset(""));
    const fault = await message(missed.query(scan));
    expect(fault, "unloaded search call at slot");
    equal(await message(missed.query(count)), fault, "worker stays stopped after a missing import");
    equal(await requests("missed"), 0, "no late install after a trap");
  } finally {
    missed.close();
  }

  const blocked = auto("blocked");
  try {
    await blocked.loadUrl("t", asset(""));
    const sig = { params: ["int"], returns: "int", perRow: true };
    await blocked.registerFunction("marker", sig, () => 7);
    const marker = "select marker(id) as v from t limit 1";
    const part = await (await fetch(asset(".part1"))).arrayBuffer();
    const pending = blocked.query(marker);
    await started("blocked-sql");
    equal(rows((await blocked.query([count]))[0]), [{ n: 200000 }], "batch during General");
    equal((await blocked.describe()).columns.length, 8, "describe during General");
    const write = blocked.registerFunction("marker", sig, () => 9);
    const after = blocked.query(marker);
    const load = blocked.load("new_table", part);
    const later = blocked.query("select count(*) as n from new_table", { table: "new_table" });
    await release("blocked-sql");
    equal(rows(await pending), [{ v: 7 }], "metadata read did not release write");
    await write;
    equal(rows(await after), [{ v: 9 }], "later query saw write");
    await load;
    equal(rows(await later), [{ n: 200000 }], "a facet cannot pass a queued table change");
  } finally {
    await release("blocked-sql");
    blocked.close();
  }

  // Let General arrive while the first query still needs Search. Only
  // the facet may pass it. Even an already loaded General must wait.
  const ordered = auto("udf-order");
  try {
    await ordered.loadUrl("t", asset(""));
    await ordered.registerFunction("first_seen", { params: ["int"], returns: "int", perRow: true }, (n) => {
      globalThis.firstSeen ??= n;
      return globalThis.firstSeen;
    });
    const first = ordered.query("select first_seen(1) as v from t where search('country', country) limit 1");
    await started("udf-order");
    const second = ordered.query("select first_seen(2) as v from t limit 1");
    await ordered.prefetch(["general"]);
    equal(rows(await ordered.query(count)), [{ n: 200000 }], "Base passes queued UDFs");
    await release("udf-order");
    equal(rows(await first), [{ v: 1 }], "first UDF");
    equal(rows(await second), [{ v: 1 }], "General kept UDF order");
  } finally {
    await release("udf-order");
    ordered.close();
  }

  const timed = auto("deadline", false, 500);
  try {
    await timed.loadUrl("t", asset(""));
    const timeout = message(timed.query(plain));
    const write = timed.setMaskBudget(0);
    expect(await timeout, "timed out");
    await write;
    equal((await timed.query(plain)).rowCount, 1, "retry after stalled response body");
    equal(await requests("deadline-sql"), 2, "timed out download discarded");
  } finally {
    timed.close();
  }

  const joined = auto("joined");
  try {
    await joined.loadUrl("t", asset(""));
    const hint = message(joined.prefetch(["general"]));
    await started("joined-sql");
    const one = joined.query(plain),
      two = joined.query(plain);
    await joined.describe(); // both requests reached the worker before the 503
    await release("joined-sql");
    expect(await hint, "503");
    equal(
      (await Promise.all([one, two])).map((r) => r.rowCount),
      [1, 1],
      "foreground recovery",
    );
    equal(await requests("joined-sql"), 2, "one shared foreground retry");
  } finally {
    await release("joined-sql");
    joined.close();
  }

  const incompatible = auto("wrong-index");
  try {
    expect(await message(incompatible.loadUrl("t", asset(""), { searchColumns: cols })), "mismatch");
    equal(await requests("wrong-index"), 1, "no automatic retry of incompatible code");
    expect(await message(incompatible.loadUrl("t", asset(""), { searchColumns: ["id"] })), "text column");
  } finally {
    incompatible.close();
  }

  const split = auto("parallel");
  try {
    await split.loadUrl("existing", asset(""));
    const first = split.loadUrl("t", asset(".part1") + "?mode=part1", { searchColumns: ["country"] });
    const second = split.attach(asset(".part2") + "?mode=part2", { table: "t", searchColumns: ["owner"] });
    await Promise.all([started("part1"), started("part2")]);
    equal(
      rows(await split.query("select count(*) as n from existing", { table: "existing" })),
      [{ n: 200000 }],
      "unrelated table during load",
    );
    await release("part1");
    await Promise.all([first, second]);
    equal((await split.searchSuggest("coun", { columns: cols, table: "t" })).indexed, true, "merged index");
    equal(await requests("parallel"), 1, "one Search for both parts");
  } finally {
    await release("part1");
    split.close();
  }

  for (const attach of [false, true]) {
    const mode = attach ? "attach-error" : "index-error";
    const db = auto(mode);
    try {
      if (attach) await db.loadUrl("t", asset(".part1"));
      const result = attach
        ? await db.attach(asset(".part2"), { table: "t", searchColumns: ["owner"] })
        : await db.loadUrl("t", asset(""), { searchColumns: cols });
      expect(result.searchIndexError, "503");
      if (!attach) equal(result.searchReady, false, "failed index not ready");
      expect(await message(db.searchReady()), "503");
      equal(rows(await db.query(count)), [{ n: 200000 }], "table survives missing index");
      equal((await db.describe()).columns.length, 8, "all columns available");
      await db.buildSearchIndex(cols);
      await db.searchReady();
      equal((await db.searchSuggest("coun", { columns: cols })).indexed, true, "index recovered");
      equal(await requests(mode), 2, "explicit index rebuild retried Search");
    } finally {
      db.close();
    }
  }
}

async function checkCombined(auto, wasm, asset, requests) {
  const grouped =
    "select status, count(*) as n from t where search('country owner_1', country, owner) group by status order by status";
  const filtered =
    "select region, count(*) as n, sum(capacity) as mw from t where search(:q, country, owner) and status in ('status_0','status_1') and id > 100 group by region order by region";
  const params = { q: "country owner_1" };
  const reference = Facetful.start({ wasmUrl: wasm("full") });
  const db = auto("first");
  const both = [reference, db];
  async function compare(label, run) {
    const [expected, actual] = await Promise.all(both.map(run));
    equal(actual, expected, label);
    return actual;
  }
  async function counts(mode, search, general) {
    equal(await Promise.all([requests(mode), requests(mode + "-sql")]), [search, general], mode + " requests");
  }
  try {
    await Promise.all(both.map((engine) => engine.loadUrl("t", asset(""))));
    await compare("Base alone", async (engine) => (await engine.query(refresh([]))).map(rows));
    await counts("first", 0, 0);
    const scanned = await compare("grouped scan", async (engine) => rows(await engine.query(grouped)));
    if (!scanned.length || !scanned.some((r) => r.n > 0)) throw Error("empty search fixture");
    await counts("first", 1, 0);
    const batch = async (engine) =>
      (await engine.query([facet, filtered, scan, typo], { params, dictText: true })).map(rows);
    await compare("filtered scan", batch);
    await Promise.all(both.map((engine) => engine.buildSearchIndex(cols)));
    await compare("indexed facets", batch);
    await compare("completions", (engine) => engine.searchSuggest("coun", { columns: cols }));
    await counts("first", 1, 0);
    await compare("filtered completions", (engine) =>
      engine.searchSuggest("coun", { columns: cols, where: "id > 100" }),
    );
    await counts("first", 1, 1);
    await compare("rank after General", async (engine) => rows(await engine.query(ranked)));
    await compare("index after General", batch);
    await compare("general scalar", async (engine) =>
      rows(await engine.query("select upper(country) as k from t limit 3")),
    );
    await counts("first", 1, 1);
  } finally {
    both.forEach((engine) => engine.close());
  }

  const conversions = auto("coercion");
  try {
    await conversions.loadUrl("t", asset(""));
    const ordinary = rows(await conversions.query("select count(*) as n from t where id = 200"));
    await counts("coercion", 0, 0);
    equal(rows(await conversions.query("select count(*) as n from t where id = '200'")), ordinary, "coercion retry");
    await counts("coercion", 0, 1);
  } finally {
    conversions.close();
  }

  const relational = auto("join");
  try {
    await relational.loadUrl("t", asset(""));
    const m = await relational.materialize("m", "select country, count(*) as n from t group by country");
    equal(m.rows, 200, "materialized rows");
    equal(
      rows(await relational.query("select count(*) as n from t join m on t.country = m.country", { table: "t" })),
      [{ n: 200000 }],
      "join",
    );
    await counts("join", 0, 1);
  } finally {
    relational.close();
  }

  const swapped = auto("swap");
  try {
    await swapped.loadUrl("t", asset(""));
    const error = await swapped.query(grouped).then(
      () => "",
      (e) => e.message,
    );
    if (!error.includes("mismatch")) throw Error("wrong module accepted: " + error);
    await swapped.query(facet);
    await swapped.query(grouped);
    await counts("swap", 2, 0);
  } finally {
    swapped.close();
  }

  const stream = auto("indexed");
  try {
    await stream.loadUrl("t", asset(""), { searchColumns: cols });
    await stream.searchReady({ table: "t" });
    await stream.query(grouped);
    equal((await stream.searchSuggest("coun", { columns: cols })).indexed, true, "auto streamed index");
    await counts("indexed", 1, 0);
  } finally {
    stream.close();
  }

  // A single request can require both expansions, even from a cold start.
  const cold = auto("cold");
  try {
    const load = cold.loadUrl("t", asset(""));
    const prepared = cold.prepare(ranked, { table: "t" });
    const [, h] = await Promise.all([load, prepared]);
    equal((await h.page(0, 10)).rowCount, 10, "cold prepared rank");
    await h.close();
    await counts("cold", 1, 1);
  } finally {
    cold.close();
  }

  const concurrent = auto("concurrent");
  try {
    await concurrent.loadUrl("t", asset(""));
    const [a, b, c] = await Promise.all([
      concurrent.query(grouped),
      concurrent.query(ranked),
      concurrent.query(grouped),
    ]);
    equal(rows(a), rows(c), "concurrent queries");
    equal(b.rowCount, 10, "concurrent rank");
    await counts("concurrent", 1, 1);
  } finally {
    concurrent.close();
  }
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
export async function benchmark(origin, gem, combined) {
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
  const modes = combined ? ["lite", "full", "auto", "prefetch"] : ["lite", "base"];
  const samples = Object.fromEntries(modes.map((mode) => [mode, []]));
  const searchFacet = gem
    ? "select Region, count(*) as n from t where search('operating',Status) group by Region order by Region"
    : "select country, count(*) as n from t where search('status',status) group by country order by country";
  let expected, expectedSearch;
  for (let i = 0; i < 32; i++) {
    for (const variant of modes) {
      const prefetch = variant === "prefetch";
      const mode = prefetch ? "auto" : variant;
      const key = variant + i;
      const requests = async (suffix = "") => (await fetch(origin + "/count?mode=" + key + suffix)).json();
      const workerUrl = new URL("/" + mode + ".js", origin);
      if (mode === "base") workerUrl.searchParams.set("general", origin + "/general.wasm?mode=" + key);
      if (mode === "auto") {
        workerUrl.searchParams.set("general", origin + "/auto-general.wasm?mode=" + key);
        workerUrl.searchParams.set("search", origin + "/auto-search.wasm?mode=" + key + "-search");
      }
      const start = performance.now();
      const db = Facetful.start({ wasmUrl: origin + "/" + mode + ".wasm", workerUrl, prefetch });
      try {
        await db.loadUrl("t", origin + "/bench.ff");
        const run = async (batch) => (await db.query(batch, { dictText: true })).map(rows);
        const first = await run(batches[0]);
        const firstMs = performance.now() - start;
        const clicks = [];
        const answers = [first];
        const begin = performance.now();
        const attach =
          combined &&
          db.attach(origin + "/part.ff", { table: "t" }).then(({ columns: count }) => {
            equal(count, columns.length + 2, "attached column count");
            return performance.now() - begin;
          });
        const intervals = [];
        // Vary the phase across trials so fixed network delays cannot put
        // compilation in the same gap between clicks every time.
        const phase = (i * 5) % 12;
        for (let j = 0; j < (combined ? 20 : 10); j++) {
          if (combined) {
            const delay = begin + phase + 12 * j - performance.now();
            if (delay > 0) await new Promise((resolve) => setTimeout(resolve, delay));
          }
          const t = performance.now();
          const result = await run(batches[1 + (j % 2)]);
          const end = performance.now();
          clicks.push(end - t);
          intervals.push([performance.timeOrigin + t, performance.timeOrigin + end]);
          answers.push(result);
        }
        const attachMs = await attach;
        let transferClicks, compileClicks;
        if (prefetch) {
          await db.prefetch();
          const { transfers, compiles } = await db._call({ cmd: "timings" });
          equal([transfers.length, compiles.length], [2, 2], "prefetch spans");
          const overlaps = (spans) =>
            intervals.filter(([a, b]) => spans.some(([start, end]) => a < end && b > start)).length;
          transferClicks = overlaps(transfers);
          compileClicks = overlaps(compiles);
          if (!transferClicks) throw Error("no clicks during module transfer");
        }
        equal(await requests(), Number(prefetch), "General before first unsupported query");
        const { wasmBytes } = await db.memoryStats();
        let searchMs;
        if (combined && mode !== "lite") {
          equal(await requests("-search"), Number(prefetch), "Search before first use");
          const started = performance.now();
          const result = rows(await db.query(searchFacet));
          searchMs = performance.now() - started;
          if (!result.length) throw Error("empty grouped search");
          expectedSearch ??= result;
          equal(result, expectedSearch, "grouped search");
          equal(await requests("-search"), mode === "auto" ? 1 : 0, "Search request");
          equal(await requests(), Number(prefetch), "General during grouped search");
        }
        const t = performance.now();
        const other = rows(await db.query(query));
        const generalMs = performance.now() - t;
        equal(await requests(), mode === "base" || mode === "auto" ? 1 : 0, "General after first unsupported query");
        answers.push(other);
        expected ??= answers;
        equal(answers, expected, "benchmark answers");
        samples[variant].push({
          firstMs,
          clicks,
          attachMs,
          transferClicks,
          compileClicks,
          searchMs,
          generalMs,
          wasmBytes,
        });
      } finally {
        db.close();
      }
    }
    modes.push(modes.shift());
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
        ...(combined ? { attachMs: summary(runs.map((r) => r.attachMs)) } : {}),
        ...(runs[0].transferClicks !== undefined
          ? {
              transferClicks: runs.reduce((sum, r) => sum + r.transferClicks, 0),
              compileClicks: runs.reduce((sum, r) => sum + r.compileClicks, 0),
            }
          : {}),
        ...(runs[0].searchMs !== undefined ? { searchMs: summary(runs.map((r) => r.searchMs)) } : {}),
        generalMs: summary(runs.map((r) => r.generalMs)),
        wasmBytes: summary(runs.map((r) => r.wasmBytes)),
      },
    ]),
  );
}
