// The benchmark's page side: times the public API returning first results,
// filter clicks and each module's first use. bench.mjs serves it.
import { Facetful } from "/js/facetful/index.js";

function equal(a, b, label) {
  if (JSON.stringify(a) !== JSON.stringify(b)) throw Error(label + ": " + JSON.stringify(a).slice(0, 200));
}
const rows = (result) => [...result.rows()];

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
  const modes = ["lite", "full", "auto", "prefetch"];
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
      const moduleUrls = {
        general: origin + "/facetful_general.wasm?mode=" + key,
        search: origin + "/facetful_search.wasm?mode=" + key + "-search",
      };
      const start = performance.now();
      const db = Facetful.start({ build: mode, wasmUrl: origin + "/" + mode + ".wasm", moduleUrls, workerUrl, prefetch });
      try {
        await db.loadUrl("t", origin + "/bench.ff");
        const run = async (batch) => (await db.query(batch, { dictText: true })).map(rows);
        const first = await run(batches[0]);
        const firstMs = performance.now() - start;
        const clicks = [];
        const answers = [first];
        const begin = performance.now();
        const attach = db
          .attach(origin + "/part.ff", { table: "t" }).then(({ columns: count }) => {
            equal(count, columns.length + 2, "attached column count");
            return performance.now() - begin;
          });
        const intervals = [];
        // Vary the phase across trials so fixed network delays cannot put
        // compilation in the same gap between clicks every time.
        const phase = (i * 5) % 12;
        for (let j = 0; j < (20); j++) {
          const delay = begin + phase + 12 * j - performance.now();
          if (delay > 0) await new Promise((resolve) => setTimeout(resolve, delay));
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
        if (mode !== "lite") {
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
        equal(await requests(), mode === "auto" ? 1 : 0, "General after first unsupported query");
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
        attachMs: summary(runs.map((r) => r.attachMs)),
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
