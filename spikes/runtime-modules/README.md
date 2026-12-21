# Load code into a running Facetful worker

The combined prototype compiles Full once and splits the linked WASM
into Base, Search and General. A facet page can add Search without
downloading General. Pages that already loaded General can add Search
while keeping a prepared result open. General includes joins, image
writing and materialization. The worker installs each expansion once in
the running instance. Published browser builds and the CLI keep their
current defaults.

## Reproduce

From the repository root, with Node 24+, Chromium, the Rust toolchain below
and Binaryen 130 (`wasm-dis`, `wasm-split` and `wasm-opt` on PATH):

```sh
rustup toolchain install nightly-2026-12-05 --profile minimal -c rust-src
# Build only the three files for the combined worker
spikes/runtime-modules/build.sh --combined-only

# To run comparisons, include the reference builds and earlier experiments
spikes/runtime-modules/build.sh
node spikes/runtime-modules/test.mjs
```

Set `FACETFUL_BROWSER` to the Chrome executable if it isn't named `chromium`.
The test starts a loopback fixture server, runs the same scenario in Node
worker threads and headless Chromium, then closes both. It uses the tracked
200,000-row image. The smoke timings use uncompressed responses. Use the benchmarks
for the startup comparison.

## Combined build

All outputs go to `target/runtime-modules/`. To try the combined build on a
page served from the checkout, pass both expansion URLs to the same worker.

```js
import { Facetful } from "/js/facetful/index.js";

const workerUrl = new URL("/spikes/runtime-modules/worker.mjs", location.href);
const wasm = new URL("/target/runtime-modules/", location.href);
workerUrl.searchParams.set("search", new URL("auto-search.wasm", wasm));
workerUrl.searchParams.set("general", new URL("auto-general.wasm", wasm));
const db = Facetful.start({
  wasmUrl: new URL("auto.wasm", wasm),
  workerUrl,
  prefetch: ["search"] // optional, starts after the first successful query
});
await db.loadUrl("t", "/spikes/facet-spike/data-200000.facetful");
await db.query("select country, count(*) from t group by country"); // Base
await db.query("select status, count(*) from t where search('country', country) group by status"); // adds Search
await db.query("select id from t limit 10"); // adds General
```

| Artifact | Brotli bytes | First use |
| --- | ---: | --- |
| `auto.wasm` | 111,558 | Table loading, SQL parsing and binding, facet queries |
| `auto-search.wasm` | 41,852 | Word scans, indexing, search suggestions |
| `auto-general.wasm` | 123,124 | Other SQL, prepared results, joins, materialization, Parquet compilation |

Base is 12,919 bytes smaller than at `1f5c904` (10.4%). Base plus
Search is 153,410 bytes, 29,101 below Lite. All three total 276,534 bytes,
6.7% above Full. These figures exclude the bundled worker (16,485 bytes
Brotli) and the data. Base remains above the proposal's 100 KB target.

### Background prefetch

The default is on-demand loading. With the split worker, `Facetful.start`
and `Facetful.open` also accept a `prefetch` option.

| Option | After the first successful query, batch or prepare |
| --- | --- |
| Omitted, `false` or `[]` | No background requests |
| `["search"]` | Fetch and compile Search |
| `["general"]` | Fetch and compile General, including relational queries |
| `true` or `["search", "general"]` | Fetch and compile both in parallel on the combined build |

The main thread schedules the hint in a later task after delivering that
result. No speculative work runs during startup or table loading. If the
first query itself needs an expansion, that download is still required.
`searchColumns` also requests Search as part of loading a table.

Prefetch has a low fetch priority hint and runs outside the command queue.
It holds a compiled module until first use. It neither builds an index nor
switches a facet query to General. A query that needs a pending module
shares its download and waits for the remainder. An unrelated facet can
still run. Prefetching both spends the full download budget even if the
user never needs either feature.

To start immediately on intent, such as opening a search panel, call
`db.prefetch(["search"])`. Its promise resolves after compilation or
rejects on failure. `db.prefetch()` covers all configured expansions.
Repeated calls reuse the same work. Automatic failures are silent and a
subsequent request retries. Single-file builds ignore the option.

### What moves out of Base

A literal `search` in an AND filter uses a packed mask in the facet kernel
for both scans and indexed queries. Bound parameters work too. Ranking,
search in an arbitrary expression, and suggestions with a WHERE filter
need both expansions. A first ranked query can incur two sequential downloads.
Explicit index requests and `searchColumns` load Search directly.

The facet binder accepts simple aggregate calls and typed filters. It
hands mixed-type comparisons, long IN lists and function rewrites to
General before executing any rows. The regular binder handles diagnostics.

The splitter retains shared functions and unclassified function pointers.
On the combined build it moves 20 private callbacks and shims to General
and 24 to Search. Binaryen leaves forwarding stubs in the original table.
These assignments depend on Rust symbol names and the enclosing functions
only running with their expansion installed. The script checks each group's
size and all direct calls across the boundary. Review `auto.manifest`,
`auto-*-callbacks.txt` and `auto-*-boundary.txt` after changing the toolchain
or these call sites. The counts alone cannot prove indirect-call safety.

Binaryen optimizes each part separately. The build checks that installations
patch disjoint table slots. The loader checks the build namespace and
a custom section identifying each expansion before installing it.
Deploy matching files and retain those sections.

Node and Chromium compare both installation orders against unsplit Full.
Tests count downloads, keep a prepared page across Search installation,
check that a live index survives General installation, and cover concurrent
queries, streamed indexing, a swapped module, cold prepared ranking and
joins on a materialized table. The server also holds both prefetched
responses open until a second Base query completes, then checks that
each expansion was requested once. Separate tests cover selective
prefetch, failed downloads, retry and SQL coercions.

## Combined benchmark

After the full comparison build, use the [benchmark setup](#startup-benchmark)
below. The second command requires the local GEM dataset.

```sh
node spikes/runtime-modules/test.mjs --bench --combined
node spikes/runtime-modules/test.mjs --bench --combined --gem
```

Median / p95 milliseconds on Chromium 156 for Linux, with 32 fresh workers
per variant in rotating order. The server simulates a shared 20 Mbps link
and a 60 ms delay per request. First facets include startup through JS rows.
Each trial then runs ten immediate filter clicks, a grouped search (except
Lite) and a plain SELECT.

Auto loads expansions on demand. Prefetch uses the same build with
`prefetch: true`. For this variant only, the harness calls
`await db.prefetch()` after the clicks to measure the remaining wait for
both modules. Its search and SELECT times therefore include installation
and execution with the modules already compiled. Applications can leave
the downloads running until they need a particular feature.

| Workload | Build | First facets | Filter click | Remaining wait | First search | First plain SELECT |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Eight facets and sums | Lite | 331.25 / 334.4 | 6.1 / 12.9 | — | — | 0.8 / 1.0 |
| Eight facets and sums | Full | 375.75 / 377.7 | 6.6 / 13.1 | — | 3.7 / 5.1 | 0.9 / 1.7 |
| Eight facets and sums | Auto | 301.4 / 303.5 | 6.3 / 12.4 | — | 85.15 / 87.1 | 122.7 / 124.1 |
| Eight facets and sums | Prefetch | 301.15 / 303.7 | 6.15 / 12.3 | 83.6 / 85.5 | 4.95 / 5.2 | 8.1 / 8.5 |
| Five facets | Lite | 489.45 / 499.3 | 1.8 / 5.2 | — | — | 0.9 / 1.1 |
| Five facets | Full | 520.6 / 523.8 | 2.0 / 5.3 | — | 3.95 / 4.5 | 1.0 / 1.2 |
| Five facets | Auto | 455.6 / 457.3 | 2.0 / 4.5 | — | 85.6 / 87.8 | 123.0 / 124.4 |
| Five facets | Prefetch | 455.35 / 457.0 | 2.45 / 4.5 | 110.2 / 112.8 | 5.3 / 5.6 | 7.9 / 8.4 |

Auto saved 30–34 ms against Lite and 65–74 ms against Full at startup.
The median first result changed by 0.25 ms with prefetch in both workloads.
Five-facet median clicks took 0.2 ms longer than Lite on demand and 0.65 ms
longer with prefetch, exceeding the proposed 5% limit. Eight-facet clicks
stayed within that limit. Keep this opt-in pending broader browser and
phone tests. A page expecting just search can prefetch Search alone and
avoid the 123 KB General download.

## Earlier two-module experiments

The following results are from the earlier prototypes at `da4eb91`.
The default build script still generates both pairs for comparison.
For Core and Search, pass `core.wasm` and only the `search` worker
parameter pointing at `search.wasm`.

### Core and Search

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

### Base and General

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
session. Each starts three requests for worker JS, WASM and data.
Each expansion adds one request. The harness checks results, including
totals, and counts expansion requests.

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
