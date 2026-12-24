# The auto build: notes and measurements

This began as an experiment and now ships as `build: "auto"`. The package
README covers how to use it. These are the notes for changing it.

| What | Where |
| --- | --- |
| Loader in the worker | `js/facetful/modules.js` |
| Build | `scripts/build-modules.sh` |
| Which function goes where | `scripts/split-modules.mjs` |
| Tests, Node and Chromium | `js/facetful/modules-smoke.mjs` |
| Benchmark | `bench.mjs`, `bench-page.mjs` and `network.mjs` here |

| Artifact | Brotli bytes | Gzip bytes |
| --- | ---: | ---: |
| `facetful_base.wasm` | 111,558 | 133,912 |
| `facetful_search.wasm` | 41,852 | 49,196 |
| `facetful_general.wasm` | 123,124 | 147,783 |

## What moves out of Base

A literal `search` in an AND filter uses a packed mask in the facet kernel
for both scans and indexed queries. Bound parameters work too. Ranking,
search in an arbitrary expression, and suggestions with a WHERE filter
need both expansions. A first ranked query can incur two sequential downloads.
Explicit index requests and `searchColumns` load Search directly.

The facet binder accepts simple aggregate calls and typed filters. It
hands mixed-type comparisons, long IN lists and function rewrites to
General before executing any rows. The regular binder handles diagnostics.

The splitter retains shared functions and unclassified function pointers.
It moves 20 private callbacks and shims to General
and 24 to Search. Binaryen leaves forwarding stubs in the original table.
These assignments depend on Rust symbol names and the enclosing functions
only running with their expansion installed. The script checks each group's
size and all direct calls across the boundary. Review `facetful_base.manifest`,
`facetful_*-callbacks.txt` and `facetful_*-boundary.txt` in `target/modules/` after changing the toolchain
or these call sites. The counts alone cannot prove indirect-call safety.

Binaryen optimizes each part separately. The build checks that installations
patch disjoint table slots. The loader checks the build namespace and
a custom section identifying each expansion before installing it.
Deploy matching files and retain those sections.

## Benchmark

After `scripts/build-package.sh`. The harness projects and packs five
dictionary columns from the tracked 200,000-row image, or with `--gem`
eight GEM dimensions plus capacity from `data/units-2026-08.facetful`,
which is outside the checkout. It bundles the worker with `npx
esbuild@0.28.2`, precompresses everything with Brotli and serves it over a
simulated link.

```sh
node spikes/runtime-modules/bench.mjs
node spikes/runtime-modules/bench.mjs --gem
```

Median / p95 milliseconds on Chromium 156 for Linux, with 32 fresh workers
per variant in rotating order. The server simulates a shared 20 Mbps link
and a 60 ms delay per request. First facets include startup through JS rows.
Immediately after the first result the client starts `attach` on a second
packed image. That part adds `Unit / Phase name` for GEM or `year` and `id`
for the five-facet fixture. Each trial schedules 20 filter changes at
12 ms intervals, with the first offset varied from 0 to 11 ms across
trials. The client waits for each query result before sending the next.
Click timing excludes the deliberate gaps. Attach timing includes download
and merge.

Auto loads expansions on demand. Prefetch uses the same build with
`prefetch: true`. A benchmark-only script in both split variants records
worker Resource Timing intervals from response start to end and measures
each `WebAssembly.compile` call through resolution. The harness compares
these intervals with the page's query intervals using their respective
time origins. It checks identical answers, request counts and the final
column count. After the clicks and attach, the prefetch variant waits for
both modules to finish compiling before timing first use. Lite skips
search. All variants execute a plain SELECT last.

| Workload | Build | First facets | Filter click | Attach | First search | First plain SELECT |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Eight facets and sums | Lite | 331.85 / 334.5 | 5.75 / 8.6 | 93.35 / 96 | — | 1 / 1.1 |
| Eight facets and sums | Full | 377.35 / 380 | 6.8 / 9.2 | 93.75 / 96.7 | 3.6 / 3.7 | 0.9 / 1.1 |
| Eight facets and sums | Auto | 302.45 / 304.8 | 6.35 / 8.3 | 93.35 / 96.8 | 85.5 / 87.4 | 122.95 / 124.5 |
| Eight facets and sums | Prefetch | 302.55 / 305.2 | 6.1 / 8.5 | 139.15 / 142.2 | 3.9 / 4.2 | 7 / 7.4 |
| Five facets | Lite | 487.85 / 491.4 | 2.2 / 3.9 | 108.5 / 110.8 | — | 1.1 / 1.3 |
| Five facets | Full | 520.95 / 523.9 | 2.6 / 4 | 108.4 / 109.8 | 4.7 / 5 | 1 / 1.3 |
| Five facets | Auto | 455.25 / 457.8 | 2.6 / 4.3 | 108.05 / 109 | 86.2 / 87.8 | 123.1 / 125 |
| Five facets | Prefetch | 455.45 / 457.8 | 2.4 / 4.3 | 168.7 / 170.6 | 5 / 5.3 | 7.3 / 8 |

Of 640 clicks with prefetch in each workload, 270 overlapped an expansion
transfer on the eight-facet page and 302 on the five-facet page. Six in
each workload overlapped a compile call. That sample is too small to draw
a conclusion about compilation on slower devices.

Auto saved 29–33 ms against Lite at startup. Enabling both prefetches
changed median first-result time by at most 0.2 ms. The median click with
prefetch was within 0.25 ms of Auto in both workloads. Both split variants
exceeded the proposed 5% median click budget relative to Lite.

Prefetching both modules competed for bandwidth with the second image.
It increased median attach time by 45.8 ms for eight facets and 60.65 ms
for five. Keep it opt-in. If the second image is important, wait for
`attach` and then call `db.prefetch(["search"])` when search is likely.
This simulation shares bandwidth evenly. Actual priority handling,
mobile devices and other browsers still need testing.

## Earlier experiments

Two smaller splits came first, Core with Search and Lite cut into Base with
General. Their code and results are in this directory at commit `4e8c3ef`.
