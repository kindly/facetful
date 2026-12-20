# Load Search into a running Facetful worker

This experiment starts with the SQL engine, including joins and paging. It
downloads Search on the first SQL call to `search` or `search_rank`, on
an index request or when streaming with `searchColumns`. It uses the
existing `workerUrl` and `wasmUrl` options. The three published browser builds
and the CLI keep their current defaults.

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
200,000-row image. The timings are single local smoke runs with uncompressed
responses. They cannot establish a startup speedup.

All outputs go to `target/runtime-modules/`. For a browser page served from
the checkout after building:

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

## What this tests

- The split comes from a linked Full build. The script walks direct calls,
  retains all function table targets and checks eight guarded calls into
  Search. `boundary.txt` lists those calls and `search.list` lists the moved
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

## How to interpret the sizes

On the development machine, the unsplit reference was 259,353 bytes Brotli.
Core was 225,276 and Search was 39,674. This saves 34,077 bytes on first
load against Full and costs 5,597 bytes extra once both pieces load. Core
is still larger than today's SQL build. The loader JS is outside these sizes.

The build also runs two **size-only** splits of Lite. Both keep all indirect
targets, UDF registration and the other non-paging exports. Deferring
prepared results and `execute_general` leaves 143,672 bytes Brotli. Also
deferring `eval_vec` leaves 125,730. These outputs cannot serve as a working
Base. Filter fallbacks still need the evaluator and unfiltered totals can
enter the general executor. Neither cut includes their replacements.

The next decision is whether the extra work to shrink Base pays off on
real connections. The 100 KB figure in the [proposal](../../docs/runtime-modules.sv)
remains a target. This spike has no npm packaging, public preload API,
cross-browser performance results or production guarantee for new Rust
or Binaryen versions. Review changed calls before updating the build checks.
