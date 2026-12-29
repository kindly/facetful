<sv-page label="Facetful on demand">

<sv-prose id="modules-decision">
# One browser engine with three optional modules

Proposal · 20 December 2026 · Baseline v0.9.0, commit `956546d`

**Status, 29 December 2026.** Shipped in 0.10.0 as an opt-in, `build: "auto"`, with Base, Search and General (General includes the relational work). The other builds and the default are unchanged. The option is called `prefetch` rather than `preload` and there is no `loadFeature`; the package README describes the API. CI runs the browser tests in Chromium, Firefox and WebKit, and a dashboard using it (gem-explorer) ran without errors in Safari on an iPhone. Still open: making it the default. The rest of this page is the proposal as written.

**Decision requested.** Prototype one browser build with on-demand search. Measure the smallest safe facet engine before committing to the other two splits. Keep the current builds available during the trial. The Node command stays separate.

**After the Fable 5.2 review.** Start with Full split into a SQL-capable core and Search. That core includes joins and general execution, so compare its size with today's 210 KB SQL build. This first experiment tests adding search to a live session. The longer-term target below is a **100 KB Brotli Base** with three optional modules. The prototype must earn each additional split through measurements.

Today the page author picks Lite, SQL or Full before opening a table. A Lite page cannot add search to an open table. The longer-term use case is a page that draws eight facets, lets someone filter them, then adds a search box without downloading the general query executor or reopening the data.

## What a page would do

```js
const db = Facetful.start({ build: "auto" })
await db.loadUrl("plants", "plants.facetful")

await db.query([
  'select Region, count(*) as n from t group by Region',
  'select Status, sum("Capacity (MW)") as mw from t group by Status'
])

// Optional. Warm the code when the user opens the search panel.
await db.loadFeature("search")
await db.buildSearchIndex(["Technology"])
await db.query("select Region, count(*) from t where search('solar', Technology) group by Region")
```

A page that knows it will use search immediately can start with `Facetful.start({ build: "auto", preload: ["search"] })`. The proposed `loadFeature` call resolves when the code is ready. The same SQL must work without it. Fetching Search enables the operator. The application still chooses whether and when to build an index, and which columns it covers.

## Candidate boundaries if the smaller Base proves practical

| Module | Intended responsibilities | Working estimate, KB Brotli |
|---|---|---:|
| Base | Stream plain and packed images, own tables and caches, parse SQL, check simple queries, run dictionary facets with equality and IN filters, counts, sums and filtered totals, return column buffers | 100 |
| General | Other single-table queries, expression evaluation beyond the base subset, general aggregation, sorting, prepared results and paging | 85 |
| Relational | Image writing, materialize, joins, CTEs, subqueries, compilation of Parquet input | 30 |
| Search | Tokenization, word index, scanning, ranking, suggestions and index persistence | 50 |

Base is always present. Target **Base + Search** for a grouped search facet. A ranked table with arbitrary sorting can also need General. Expect joins and materialization to need General. Check whether Parquet conversion can use Relational alone. Keep the existing JS Parquet reader lazy. Dependencies must be explicit and acyclic. Code shared by two expansions either stays in Base or has one owner with a declared dependency. Start with General and Relational together when testing a smaller Base. Separate Relational only if enough pages use General alone to justify another artifact. At 20 Mbps, the 27 KB difference between Lite and SQL represents about 11 ms of transfer. A dependent fetch discovered late can cost a full 60 ms round trip on our benchmark network.

The estimates divide today's compressed binaries. Their sum is not a measurement of the proposed build. The extra calls, imports, tables, shared helpers and separate compression all have a cost.
</sv-prose>

<sv-prose id="modules-evidence">
## What we actually measured

Local Node experiments with Binaryen 130 and the v0.9.0 browser binaries. KB means 1,000 bytes. Figures exclude JS, data and network latency. These workloads exercised selected functions. **A function that a profile missed can still be essential on another input.**

| Workload | Initial WASM, KB Brotli |
|---|---:|
| Existing Lite / SQL / Full | 183 / 210 / 260 |
| Five dictionary facets, grouped counts, one selection | 82 |
| Eight batched facets, multi-select, per-group counts and sums, filtered totals | 98 |
| Also request a separate unfiltered count and sum | 124 |
| Broader filtering, individual queries and a sortable paged table | 147 |

The five-facet run used projected images of 183,125 and 1,000,000 rows. The eight-facet run used the packed 183,125-row image. Each facet omits its own filter. Result columns matched Lite. The 98 KB primary plus its deferred Lite code was 191 KB altogether. Loading that code returned the same unfiltered total over the existing table. In a separate Full experiment, a prepared page survived loading search code. **Neither experiment tested all three expansions together or measured browser startup.**

Two findings affect the design.

- `sql/exec/batch.rs::shape_of` deliberately sends unfiltered totals to the ordinary executor because it was faster. Test a small single-pass totals routine in Base. Compare it with fetching General and with reading a precomputed total. Do not make the first dashboard load wait for General by accident.
- A dedicated `facet_refresh` API reached 19 KB standalone or 38 KB with SQL deferred. It was slower on repeated clicks and needs a second way to express filters. Keep the SQL interface.

The 98 KB profile used batched queries and dictionary results. It excludes some ordinary worker startup paths such as registering the default JS functions. Reproduce it through the public API with default settings before setting a release budget.
</sv-prose>

<sv-prose id="modules-design">
## Loading the right code before execution

Build the full browser engine once. The primary module owns the memory, allocator, globals and function table. Installing a secondary adds functions to that engine. Table handles, prepared results, OPFS files, registered functions and masks remain live. A worker keeps loaded modules until it closes.

### Build and measure the boundary

1. Produce an unstripped linked WASM for this experiment. The current release profile strips names. Check the intended Rust entry points still exist after LTO. Split before `wasm-opt -O3`, optimize each piece separately, strip names and verify the final imports, table slots and exports. Fail the build if a required boundary disappears.
2. From each public Base operation, list every reachable function until an explicit optional entry point. Include default UDF registration, generated cleanup, diagnostics, indirect calls and fallbacks. Keep ambiguous callees in the primary or refactor the call. Measure the compressed primary and report which functions pull in the most code. The first profile-only split trapped on ordinary SQL because a shared helper had moved.
3. Inspect both `execute_general` and `eval_vec`. In `sql/exec/filter.rs`, `keep_words` handles dictionary equality directly. Other pending predicates can reach `eval_vec` from `evaluate_pending`. Even a fixed-width comparison can lose its fast path if a segment is no longer resident. For each filter admitted to Base, provide a complete implementation across row groups, NULLs, encodings and cache states. Start with dictionary equality and literal IN. Request General up front for any unsupported filter.
4. Check `Table::attach` and `TableLoad` as well as SQL. Today attaching two images calls into index completion even when neither has an index. Put completion and merging behind an explicit Search entry point guarded by index or build state. Verify that loading and attaching ordinary images never requests Search.

### Worker protocol

- **Operations with known requirements.** Fetch the required modules immediately. For `loadUrl(name, url, { searchColumns })` and indexed `attach`, start fetching data and Search together. Initially wait for Search before indexing. Also measure letting the table open first and explicitly starting the index later. The existing `finishIndexLater` only continues a build already started. A late start must preserve column validation, readiness and failure reporting.
- **SQL.** Use the parsed syntax tree after parameter binding to detect search calls and relational constructs, including nested queries. Use the executor's own eligibility checks for General at dispatch. Plan the entire batch before executing any member, expanding a subquery into a table or invoking a UDF. A single count and a batch of one can take different paths today. Route uncertain cases to General.
- **On a miss.** Return a typed set of missing capabilities before any execution. Fetch the dependency closure in parallel with one pending promise per module. Reparse only after a miss. Preserve diagnostics, statement order and exactly-once execution. A trap inside a row loop cannot be retried safely. Use test placeholders that report any unexpected call. Keep synchronous network requests out of the proposed production path.
- **While waiting.** Serialize engine access across a module miss. Queue later engine commands and background index steps in order until the waiting command resumes or fails. Let network downloads proceed. Keep the install operation outside that queue and never hold the queue while awaiting a queued prerequisite such as a pending table load. Do not retain a Rust borrow or JS memory view across an await. Test both a later table replacement and a UDF registration arriving during the wait.

## Packaging and failure behaviour

Ship the pieces as a matched set with a generated dependency manifest and immutable versioned URLs. Include the build ID in a required import namespace. Supply only the matching namespace so a stale secondary fails to link before it can mutate the live function table. Keep static URL references for bundlers and permit explicit URL overrides for self-hosted deployments.

An optional download failure rejects the affected call with the module name and cause. Clear failed pending requests for retry. Unrelated Base queries keep working. An unexpected trap or partially installed module is a correctness failure. Stop that worker and report it. Never silently reopen data or rerun a query after a trap.

Start with opt-in `build: "auto"`. In that mode `db.build` stays `"auto"`, and `ready` waits for requested preloads. Existing build names, `wasmUrl` and synchronous `facetful/core` callers retain their current behaviour. Decide the migration and default only after browser measurements.
</sv-prose>

<sv-prose id="modules-validation">
## How to decide whether to ship

1. **Prove the boundary.** Split Search from Full with explicit entry points. In Node and Chromium, keep a prepared result open, add Search, verify the same page, sort it and compare indexed and scan results with Full in the corresponding index state. If the build cannot rule out missing calls, keep the current builds.
2. **Decide whether to pursue Base.** Measure the conservative set of reachable functions before building a General loader. Near 100 KB Brotli, prototype Base plus combined General/Relational and separate Search. Above roughly 130 KB, retain the two-piece prototype and revisit the split only with new evidence. Between those figures, use measured time to first facets to decide. These thresholds are provisional. Verify the example above can run without General in the smaller design.
3. **Measure the real default.** Recreate the five- and eight-facet workloads in a checked-in harness. Run single and batched SQL, dictionary and ordinary output, plain and packed images, unfiltered totals, empty results, NULLs, high cardinality and malformed input. Run SQLite differentials and the existing build, worker and browser tests against automatic loading. Compare values, ordering and diagnostics with Full.
4. **Exercise the loader.** Test every permitted load order, simultaneous first calls, mixed batches, table replacement, UDF calls counted for exactly-once execution, OPFS reopen, streaming search, stale assets, failed fetch and retry. Assert which files each scenario requests. Include an offline repeat visit.
5. **Make the release decision on user-visible performance.** Compare first facets, the first use of each expansion and subsequent filter clicks against the best current build in Chromium, Firefox and WebKit, including a phone. Use cold and warm caches and the existing 20 Mbps / 60 ms benchmark. Include an unsplit streaming-compilation baseline so improvements from changing the loader can be isolated. Record JS and WASM bytes, requests, memory, median and p95. Aim for about 100 KB Brotli on the eight-facet path, at most 10% extra compressed WASM when fully loaded, and no repeatable warm-query slowdown above 5%. These are proposed gates. Keep the existing gzip checks during the trial.

The first deliverable is a repeatable split and a browser comparison. Changing the default package, removing builds and adding SQL features are separate decisions.
</sv-prose>

</sv-page>
