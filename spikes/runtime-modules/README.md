# Load code into a running Facetful worker

The Search experiment starts with the SQL engine, including joins and paging. It
downloads Search on the first SQL call to `search` or `search_rank`, on
an index request or when streaming with `searchColumns`. It uses the
existing `workerUrl` and `wasmUrl` options. The three published browser builds
and the CLI keep their current defaults.

The Base experiment splits Lite separately to measure how quickly a facet
page can open. It installs General on the first query outside the facet
subset or on `prepare`. It has the same SQL scope as Lite. These are two
independent experiments. Loading Search into Base still needs a combined
build.

## Reproduce

From the repository root, with Node 24+, Chromium, the Rust toolchain below
and Binaryen 130 (`wasm-dis`, `wasm-split` and `wasm-opt` on PATH):

```sh
rustup toolchain install nightly-2026-12-05 --profile minimal -c rust-src
spikes/runtime-modules/build.sh
node spikes/runtime-modules/test.mjs
```

Set `FACETFUL_BROWSER` to the Chrome executable if it isn't named `chromium`.
The test starts a loopback fixture server, runs the same scenario in Node
worker threads and headless Chromium, then closes both. It uses the tracked
200,000-row image. The smoke timings use uncompressed responses. Use the benchmark below
for the startup comparison.

All outputs go to `target/runtime-modules/`. This example runs Search on
a browser page served from the checkout after building.

```js
import { Facetful } from "/js/facetful/index.js";

const workerUrl = new URL("/spikes/runtime-modules/worker.mjs", location.href);
workerUrl.searchParams.set("search", new URL("/target/runtime-modules/search.wasm", location.href));
const db = Facetful.start({
  wasmUrl: new URL("/target/runtime-modules/core.wasm", location.href),
  workerUrl
});
await db.loadUrl("t", "/spikes/facet-spike/data-200000.facetful");
await db.query("select country, count(*) from t group by country");
await db.query("select count(*) from t where search('country', country)");
```

## Core and Search

- The split comes from a linked Full build. The script walks direct calls,
  retains all function table targets and checks eight guarded calls into
  Search. `search-boundary.txt` lists those calls and `search.list` lists the moved
  functions. Binaryen runs the optimizer separately on each part. The build
  verifies the import namespace, exports and number of replaced table slots.
- The versioned namespace ties the two modules together. Deploy matching
  artifacts. A mismatched Search file fails before it can change the table.
- The experimental worker checks SQL with the Rust lexer. Bound parameters
  only become literals. It shares a pending install across callers and
  preserves the order of commands waiting for it. Search code and the
  requested index have separate lifetimes. Search code stays loaded.
- The test compares facets, a 512-row page across installation, scans,
  ranking, sorted pages, indexed searches and suggestions with unsplit Full.
  It checks request counts, explicit preloading, streamed indexing, a failed
  request, a mismatched build, retry, and a delayed search followed by UDF
  and table replacement.

The unsplit reference measured 259,123 bytes Brotli, Core 225,156 and
Search 39,671. Initial WASM saves 33,967 bytes against Full. Both parts
together add 5,704 bytes. Core is still larger than today's SQL build.

## Base and General

To run the Base experiment, use the same worker with the General URL.

```js
import { Facetful } from "/js/facetful/index.js";

const workerUrl = new URL("/spikes/runtime-modules/worker.mjs", location.href);
workerUrl.searchParams.set("general", new URL("/target/runtime-modules/general.wasm", location.href));
const db = Facetful.start({
  wasmUrl: new URL("/target/runtime-modules/base.wasm", location.href),
  workerUrl
});
await db.loadUrl("t", "/spikes/facet-spike/data-200000.facetful");
await db.query([
  "select country, count(*) from t group by country",
  "select status, sum(capacity) from t group by status"
]);
await db.query("select id from t limit 10"); // loads General
```

The Rust feature `facet-base` adds a query entry
point that parses and binds the whole request before running any rows.

- For a batch, each statement must fit the fused facet kernel. Base also
  handles unfiltered count and sum totals. Single grouped counts use the
  existing discovery order for ties and windows. Single grouped sums go
  to General. Batching those sums keeps them in Base.
- WHERE accepts AND combinations of dictionary equality, short literal
  text IN lists and supported integer comparisons or ranges. These work
  on decoded columns even if the raw segment is unavailable. Masks use
  the same validity bits and cache as the regular executor.
- A miss returns zero. The worker releases the SQL buffer, loads General
  and retries the whole request through Lite's ordinary entry point.
  General owns prepared results, diagnostics for unsupported SQL and the
  remaining filters. The build checks the one internal call from the
  shared family kernel to the general filter in `general-boundary.txt`.
  `general.list` names the deferred functions. Both experiments retain
  every indirect target in the primary.
- Tests check that facets need no General request, compare results and
  ordering with Lite, exercise a mixed batch during UDF replacement and
  count UDF calls across a failed download and retry. The Rust test in
  `crates/facetful-engine/tests/batch.rs` also covers NULLs and rejections.

| Brotli bytes | Initial WASM | Deferred WASM | Total WASM | Bundled worker JS |
| --- | ---: | ---: | ---: | ---: |
| Lite | 182,693 | 0 | 182,693 | 15,495 |
| Base and General | 115,945 | 76,152 | 192,097 | 16,206 |

Base cuts the initial WASM by 36.5%. A page using both pieces downloads
5.1% more WASM than Lite. This measures the reachable code of a working
build with default UDF registration. The [proposal](../../docs/runtime-modules.sv)
sets a provisional target of 100 KB.

## Startup benchmark

Run after the build. This also needs the local Facetful CLI WASM and npm
for `npx esbuild@0.28.2`. The second command needs the local GEM image
`data/units-2026-08.facetful`, which is outside the checkout.

```sh
node spikes/runtime-modules/test.mjs --bench
node spikes/runtime-modules/test.mjs --bench --gem
```

The harness projects and packs five dictionary columns from the tracked
200,000-row image or eight GEM dimensions plus capacity. It bundles both
workers, precompresses the assets with Brotli and serves them with
`no-store`, a simulated 60 ms delay per request and a shared 20 Mbps
downlink. Each variant has a fresh worker per trial in one Chromium
session. Each starts three requests for worker JS, WASM and data. Only
Base needs a fourth request for the first plain SELECT. The harness
checks results, including totals, and counts General requests.

First facets run from `Facetful.start` through decoding the first batch
into JS rows. The main page is already loaded and no DOM rendering is
timed. Each click alternates between multi-select and multi-select plus
equality, excluding each facet's own filter. The first plain SELECT
returns ten rows. Timings below are median / p95 milliseconds over 32
alternating pairs on Chromium 156 for Linux, with ten clicks per worker.

| Workload | Engine | First facets | Filter click | First plain SELECT | Median WASM memory before SELECT |
| --- | --- | ---: | ---: | ---: | ---: |
| Eight facets and sums | Lite | 332.55 / 336.4 | 6.2 / 13.2 | 0.9 / 1.0 | 7,929,856 B |
| Eight facets and sums | Base | 303.55 / 306.1 | 6.2 / 12.0 | 102.95 / 104.4 | 6,619,136 B |
| Five facets | Lite | 489.75 / 492.4 | 1.8 / 5.1 | 0.9 / 1.1 | 3,997,696 B |
| Five facets | Base | 456.6 / 460.1 | 2.0 / 4.4 | 103.0 / 104.6 | 3,670,016 B |

Base saved 29–33 ms up front. The first plain SELECT cost about 102 ms
extra. The five-facet median click increased by 0.2 ms (11%), above
the proposal's provisional 5% limit. The eight-facet median was unchanged.
In an earlier 16-pair run the slowest Base startup reached 560 ms on
eight facets and 717 ms on five. Those outliers did not recur in the
32-pair run (maxima 306 and 461 ms). The harness approximates network
transfer on loopback. It does not simulate DNS, TLS, CPU throttling or
real mobile networks.

Keep Base experimental for pages that start and stay on facets. Profile
five-facet clicks before considering a default change. A page that opens
a grid immediately is better served by Lite in this comparison. The next
integration test is whether a grouped search facet can add Search to Base
without pulling in General or the image writer. The measured sizes here
do not cover that combined build, other browsers or a phone.
