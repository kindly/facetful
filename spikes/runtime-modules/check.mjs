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
  return out;
}
