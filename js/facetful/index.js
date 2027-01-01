// facetful — main-thread API. The engine runs in a dedicated worker; results
// arrive as transferable column buffers and are wrapped for convenience here.
//
//   const db = await Facetful.open({ wasmUrl });
//   await db.load("plants", await (await fetch("plants.facetful")).arrayBuffer());
//   const r = await db.query("select country, count(*) n from t group by country order by n desc");
//   r.column("country")        // Array<string|null> (materialized on demand)
//   r.columnRaw("n")           // { values: Float64Array, validity } — near-zero copy
//   [...r.rows()]              // row objects, materialized lazily

function prefetchSelection(value) {
  if (typeof value === "boolean") return value;
  if (!Array.isArray(value) || value.some((name) => name !== "search" && name !== "general")) {
    throw new TypeError('prefetch expects true, false, or an array of "search" and "general"');
  }
  return value.length ? [...new Set(value)] : false;
}

const CLOSED = "facetful was closed";

export class Facetful {
  /** Start the engine and wait for it: `start(options)` then `ready`. */
  static async open(options) {
    return Facetful.start(options).ready;
  }

  /**
   * Start the engine without waiting for it. Returns at once; `db.ready`
   * resolves (to `db`) when the engine is up, and sets `db.build`. Calls
   * made meanwhile wait for the engine in the worker, except that
   * `loadUrl` and `attach` start their download straight away, so the
   * image arrives while the wasm is still being fetched and compiled.
   *
   * `build: "auto"` starts with a small base engine and adds the search and
   * general modules when a call needs them. With `prefetch` (true, or a list
   * of names) they download in the background after the first successful
   * query or prepare. `duckdb: { preload: true }` then does the same for DuckDB,
   * with any build.
   */
  static start({
    build = "full", wasmUrl, moduleUrls, moduleTimeoutMs, workerUrl, hyparquetUrl,
    udfs = true, maxHandles, strictTables = false, prefetch = false, duckdb = false,
  } = {}) {
    const selection = prefetchSelection(prefetch);
    // each file a literal `new URL(...)`, so bundlers copy them all and a
    // page downloads only what it asks for
    let modules;
    if (build === "auto") {
      wasmUrl ??= new URL("./facetful_base.wasm", import.meta.url);
      const search = moduleUrls?.search ?? new URL("./facetful_search.wasm", import.meta.url);
      const general = moduleUrls?.general ?? new URL("./facetful_general.wasm", import.meta.url);
      modules = { urls: { search: String(search), general: String(general) }, timeoutMs: moduleTimeoutMs };
    }
    if (!wasmUrl) {
      if (build === "full") wasmUrl = new URL("./facetful_wasm.wasm", import.meta.url);
      else if (build === "sql") wasmUrl = new URL("./facetful_sql.wasm", import.meta.url);
      else if (build === "lite") wasmUrl = new URL("./facetful_lite.wasm", import.meta.url);
      else throw new Error(`build: "full", "sql", "lite" or "auto", not ${JSON.stringify(build)}`);
    }
    // the no-argument form must stay a literal `new Worker(new URL(...))`
    // expression: bundlers (Vite, webpack) statically analyze exactly that
    // pattern to compile the worker graph
    const worker = workerUrl
      ? new Worker(workerUrl, { type: "module" })
      : new Worker(new URL("./worker.js", import.meta.url), { type: "module" });
    const db = new Facetful(worker);
    db._duckdbOptions = duckdb;
    /** undefined until `ready` */
    db.build = undefined;
    db.ready = db
      ._call({ cmd: "init", wasmUrl: String(wasmUrl), modules, hyparquetUrl, udfs, maxHandles, strictTables })
      .then(({ build: loaded }) => {
        db.build = loaded;
        const modules = loaded === "auto" && selection;
        const preload = !!duckdb?.preload;
        if (modules || preload) db._afterFirstQuery = { modules, preload };
        return db;
      });
    // a page that never awaits ready hears of a failed start from its
    // other calls, which fail with the same error
    db.ready.catch(() => {});
    return db;
  }

  constructor(worker) {
    this._worker = worker;
    this._pending = new Map();
    this._nextId = 1;
    worker.onmessage = (e) => {
      const { id, ...msg } = e.data;
      const p = this._pending.get(id);
      if (!p) return;
      this._pending.delete(id);
      if (msg.error) {
        const err = new Error(msg.error);
        if (msg.unsupported) Object.assign(err, { unsupported: true, sql: msg.sql });
        return p.reject(err);
      }
      p.resolve(msg);
      // Send the hint in a later task, after the result has reached the
      // caller. Never compete with the initial worker, image or query.
      if (this._afterFirstQuery && (p.cmd === "query" || p.cmd === "queryBatch" || p.cmd === "prepare")) {
        const { modules, preload } = this._afterFirstQuery;
        this._afterFirstQuery = null;
        this._prefetchTimer = setTimeout(async () => {
          // a later use can retry either
          if (modules) await this.prefetch(modules).catch(() => {});
          if (preload) await this._preloadDuckDB().catch(() => {});
        }, 0);
      }
    };
  }

  _call(msg, transfer = []) {
    if (this._closed) return Promise.reject(new Error(CLOSED));
    const id = this._nextId++;
    return new Promise((resolve, reject) => {
      this._pending.set(id, { resolve, reject, cmd: msg.cmd });
      this._worker.postMessage({ id, ...msg }, transfer);
    });
  }

  /** With the auto build, fetch and compile its modules now. Only a query that needs one waits
   * for it. Unlike automatic prefetch, this promise reports download errors. */
  async prefetch(modules = true) {
    const selection = prefetchSelection(modules);
    await this.ready;
    if (selection && this.build === "auto") await this._call({ cmd: "prefetch", modules: selection });
  }

  /** Load a .facetful image (ArrayBuffer). Registered under `name`. */
  async load(name, buffer) {
    const { rows } = await this._call({ cmd: "load", name, buffer }, [buffer]);
    return { name, rows };
  }

  /**
   * Fetch a .facetful image and open it as it arrives. With `searchColumns`
   * the search index is built a row group at a time during the download and
   * is ready with the table (`indexedWhileLoading` row groups were done
   * before the last byte). When the download outruns indexing the table
   * opens anyway (`searchReady: false`): the rest is indexed in the
   * background, search() scans meanwhile (words as typed, without the
   * index's corrections and word forms), and `searchReady()` resolves when
   * the index is in use. If the auto build cannot download Search, the
   * table opens with searchIndexError. Retry with buildSearchIndex().
   * `persist` (an OPFS path) writes the image there
   * as it arrives, for `loadOpfs` on a later visit; without OPFS it is
   * skipped (`persisted: false`). `expectedBytes` sizes the buffer once when
   * the server compresses the response (otherwise Content-Length does).
   */
  async loadUrl(name, url, { searchColumns, persist, expectedBytes } = {}) {
    const { rows, indexedWhileLoading, searchReady, persisted, elapsedMs, searchIndexError } = await this._call({
      cmd: "loadUrl",
      name,
      url: String(new URL(url, globalThis.location?.href)),
      searchColumns,
      persist,
      expectedBytes,
    });
    return { name, rows, indexedWhileLoading, searchReady, persisted, elapsedMs, ...(searchIndexError && { searchIndexError }) };
  }

  /**
   * Fetch the other part of a table's split image (`facetful split`) and
   * append its columns to the table as one: same rows, and queries over
   * columns of both parts. With `searchColumns` (of this part) it is indexed
   * as it arrives, and the table's index and its become one over both, so
   * search() then takes the columns of both. `persist` writes it to OPFS
   * as it arrives (`attachOpfs` on a later visit). The auto build can
   * return searchIndexError as in loadUrl().
   */
  async attach(url, { table, searchColumns, persist, expectedBytes } = {}) {
    const { columns, persisted, elapsedMs, searchIndexError } = await this._call({
      cmd: "attach",
      table,
      url: String(new URL(url, globalThis.location?.href)),
      searchColumns,
      persist,
      expectedBytes,
    });
    return { columns, persisted, elapsedMs, ...(searchIndexError && { searchIndexError }) };
  }

  /** `attach` from a part stored in OPFS (opened lazily, like `loadOpfs`). */
  async attachOpfs(path, { table, cacheBytes } = {}) {
    const budget = cacheBytes ?? defaultCacheBudget();
    const { columns, elapsedMs } = await this._call({ cmd: "attachOpfs", table, path, cacheBytes: budget });
    return { columns, elapsedMs };
  }

  /** Resolves when indexing finishes. Rejects if the auto build could
   * not download Search for the most recent indexing request. */
  async searchReady({ table } = {}) {
    await this._call({ cmd: "searchReady", table });
  }

  /**
   * Open a Parquet file (ArrayBuffer) — the headline path. The image compiled
   * from it is cached in OPFS keyed by content hash + format version, so a
   * repeat visit with the same file reopens zero-decode without transcoding.
   * Returns { rows, source: "cache" | "transcode", ... timings }.
   */
  async openParquet(name, buffer, { cacheBytes } = {}) {
    return this._call(
      { cmd: "openParquet", name, buffer, cacheBytes: cacheBytes ?? defaultCacheBudget() },
      [buffer],
    );
  }

  /** Transcode-only variant: Parquet -> in-memory table, no OPFS involved. */
  async loadParquet(name, buffer) {
    return this._call({ cmd: "loadParquet", name, buffer }, [buffer]);
  }

  /**
   * Materialize a query's result as a new table named `name`: a derived,
   * immutable table you then query like any other (`{ table: name }`).
   * Runs against `table` (default: the last loaded). With `persist`, the
   * compiled image is also written to OPFS at that path, so a later visit
   * can `loadOpfs(name, path)` instead of recomputing. Returns { rows, bytes }.
   *
   * The SQL may name other loaded tables in FROM and JOIN, so a joined,
   * persisted table is `materialize("x", "select … from t join dims d using (k)")`.
   */
  async materialize(name, sql, { table, persist, params } = {}) {
    if (this._changes) await this._changes;
    const { reason, ...made } = await this._make(name, sql, { table, persist, params });
    return made;
  }

  // `create`: for SQL, which may not take just any name ("new", "replace" or "if")
  async _make(name, sql, { table, persist, params, create, engine }) {
    let r;
    if (engine === "duckdb") {
      if ((await this._call({ cmd: "mayCreate", name, create })).exists) return { exists: true };
      sql = await this._bind(sql, params);
      r = await (await this._tier('engine: "duckdb"')).run(sql, { table });
    } else {
      try {
        return await this._call({ cmd: "materialize", name, sql, table, persist, params, create });
      } catch (e) {
        if (!e.unsupported || engine) throw e;
        sql = e.sql ?? sql;
        r = await this._up(e, sql, { table, params });
      }
    }
    const { rows, bytes } = await this._call({ cmd: "compile", name, sql, persist, create, rows: r.rowCount, columns: r.columns });
    return { rows, bytes, elapsedMs: r.elapsedMs, engine: "duckdb", ...(r.reason && { reason: r.reason }) };
  }

  // CREATE TABLE … AS and DROP TABLE (`change`, from tableChange). Later calls
  // wait for it, since what a name means depends on it.
  _change(change, options) {
    const p = (this._changes ?? Promise.resolve()).then(async () => {
      const t0 = performance.now();
      if (change.drop) {
        await this._call({ cmd: "drop", ...change });
        await (await this._duckdb?.catch(() => null))?.forget(change.name);
        return new Result({ columns: [], rowCount: 0, stats: null, elapsedMs: performance.now() - t0 });
      }
      const { rows, exists, engine, reason } = await this._make(change.name, change.sql, { ...options, create: change.create });
      const count = { name: "Count", kind: "int", values: Float64Array.of(rows ?? 0), validity: Uint8Array.of(1) };
      return new Result({ columns: [count], rowCount: exists ? 0 : 1, stats: null, engine, reason, elapsedMs: performance.now() - t0 });
    });
    const settled = p.then(() => {}, () => {}).then(() => {
      if (this._changes === settled) this._changes = null;
    });
    this._changes = settled;
    return p;
  }

  /** The tables there are: [{ name, rows, columns: [{ name, kind }] }], and of
   *  those a query made (materialize, CREATE TABLE … AS) its `sql`, with the
   *  parameters in it, and the `engine` that answered. */
  async tables() {
    await this._changes;
    return (await this._call({ cmd: "tables" })).tables;
  }

  /**
   * The answer of a query as a file, in a Blob: `format` "csv" (no DuckDB
   * needed), "json" (an array of objects) or "ndjson" (an object a line), which
   * DuckDB writes. The other options are `query`'s.
   */
  async export(sql, { format = "csv", table, params, engine } = {}) {
    await this._changes;
    if (format === "csv") return (await import("./export.js")).csv(await this.query(sql, { table, params, engine }));
    if (format !== "json" && format !== "ndjson") throw new TypeError(`format: "csv", "json" or "ndjson", not ${JSON.stringify(format)}`);
    const duckdb = await this._tier(`an export as ${format}`);
    const bytes = await duckdb.exportJson(await this._bind(sql, params), { table, lines: format === "ndjson" });
    return new Blob([bytes], { type: format === "json" ? "application/json" : "application/x-ndjson" });
  }

  /**
   * Tables as a .duckdb file, in a Blob, for DuckDB anywhere else to open:
   * all there are, or those named. A table a query made has its SQL as its
   * comment.
   */
  async exportDuckDB({ tables } = {}) {
    const duckdb = await this._tier("exportDuckDB");
    const all = await this.tables();
    const which = tables ? tables.map((name) => all.find((t) => t.name === name) ?? all.find((t) => t.name.toLowerCase() === name.toLowerCase()) ?? name) : all;
    const missing = which.find((t) => typeof t === "string");
    if (missing !== undefined) throw new Error(`exportDuckDB: there is no table called '${missing}'`);
    if (!which.length) throw new Error("exportDuckDB: there are no tables");
    return new Blob([await duckdb.exportFile(which.map(({ name, sql }) => ({ name, sql })))], { type: "application/vnd.duckdb" });
  }

  /**
   * Give DuckDB a CSV, Parquet or JSON file (ArrayBuffer), to read by its name:
   * `create table sales as from 'sales.csv'`, `from read_json('x.json')`.
   * `(await db.duckdb()).closeFile(name)` takes it away.
   */
  async addFile(name, buffer) {
    return (await this._tier("addFile")).addFile(name, buffer);
  }

  async _tier(what) {
    const duckdb = await this.duckdb();
    if (!duckdb) throw new Error(`${what} needs the DuckDB tier: Facetful.start({ duckdb: … })`);
    return duckdb;
  }

  /**
   * The DuckDB tier, or null when the page did not ask for it (`duckdb` in
   * start's options). Its worker, and the 3 MB engine in it, load the first
   * time something needs them: a query facetful passes on, `openDuckDB`, or
   * `(await db.duckdb()).start()` to have it ready.
   */
  async duckdb() {
    if (!this._duckdbOptions) return null;
    this._duckdb ??= import("./duckdb.js").then(({ DuckDBTier }) => {
      const duckdb = new DuckDBTier(this, this._duckdbOptions);
      if (this._closed) duckdb.close();
      return duckdb;
    }).catch((e) => {
      this._duckdb = null; // a later use can try again
      throw e;
    });
    return this._duckdb;
  }

  // What facetful refused (`e`, its error), answered by DuckDB when the page
  // has that tier. The worker says how the SQL reads with its parameters in,
  // unless it was putting them in that failed.
  async _up(e, sql, { table, params }) {
    const duckdb = await this.duckdb();
    if (!duckdb) throw e;
    return duckdb.run(e.sql ?? (await this._bind(sql, params)), { table, refusal: e });
  }

  // `duckdb: { preload }`: once the page is idle, and not for a visitor who
  // asked their browser to save data
  async _preloadDuckDB() {
    if (globalThis.navigator?.connection?.saveData) return;
    await new Promise((resolve) => (globalThis.requestIdleCallback ? requestIdleCallback(resolve, { timeout: 2000 }) : setTimeout(resolve, 200)));
    if (this._closed) return;
    const duckdb = await this.duckdb();
    if (!this._closed) await duckdb.start();
  }

  /**
   * Open a .duckdb file (ArrayBuffer) as `name`, as it is. Its tables are
   * queried like any others, by DuckDB; `materialize("plants", "from
   * file_table")` makes one a facetful table, for facets and search.
   */
  async openDuckDB(name, buffer) {
    return (await this._tier("openDuckDB")).openFile(name, buffer);
  }

  async _bind(sql, params) {
    return params == null ? sql : (await this._call({ cmd: "bind", sql, params })).sql;
  }

  /**
   * Register a user-defined scalar function, callable from any query.
   * `signature` = { params: kind[], returns: kind, strict?, variadic?, perRow? }
   * with kinds "int" | "float" | "bool" | "text" | "date" | "timestamp".
   * `fn` runs in the worker, so pass a self-contained function (its source is
   * sent — no closures over your variables) or `{ moduleUrl }` whose default
   * export is the function. Vectorized by default: fn(args, len, out) is
   * called once per lane (see core.js Engine.registerFunction); with
   * `perRow: true` it is called per row with plain values and returns one.
   */
  async registerFunction(name, signature, fn) {
    const msg = { cmd: "registerFunction", name, signature };
    if (typeof fn === "function") msg.source = fn.toString();
    else if (fn && fn.moduleUrl) msg.moduleUrl = fn.moduleUrl;
    else if (typeof fn === "string") msg.source = fn;
    else throw new Error("registerFunction: pass a function, its source text, or { moduleUrl }");
    return this._call(msg);
  }

  async unregisterFunction(name) {
    return this._call({ cmd: "unregisterFunction", name });
  }

  /** Persist a .facetful image into OPFS at `path` (e.g. "facetful/plants.facetful"). */
  async storeOpfs(path, buffer) {
    return this._call({ cmd: "storeOpfs", path, buffer }, [buffer]);
  }

  /**
   * Open a table over an OPFS file — the spill-over path. Only metadata is
   * read up front; column segments load on demand into an LRU cache bounded
   * by `cacheBytes` (default: min(deviceMemory/4, 1GB)).
   */
  async loadOpfs(name, path, { cacheBytes } = {}) {
    const budget = cacheBytes ?? defaultCacheBudget();
    const { rows, fileLen } = await this._call({ cmd: "loadOpfs", name, path, cacheBytes: budget });
    return { name, rows, fileLen, cacheBytes: budget };
  }

  async removeOpfs(path) {
    return this._call({ cmd: "removeOpfs", path });
  }

  /**
   * Build the word index search() uses over these text columns, in the
   * background: a row group at a time, with queries answered in between
   * (search() scans until the index is finished). Resolves when it is in
   * use. Needs a build with search (not the lite build). With `cache` (an
   * OPFS path) an index kept there is read back instead when it fits this
   * table and these columns (`cached: true`); otherwise the index is built
   * and kept there for next time. Key the path by the data's version.
   */
  async buildSearchIndex(columns, { table, cache } = {}) {
    const { pairs, bytes, elapsedMs, cached, savedBytes } = await this._call({ cmd: "buildSearchIndex", columns, table, cache });
    return { pairs, bytes, elapsedMs, cached: !!cached, savedBytes: savedBytes ?? 0 };
  }

  /**
   * Keep the table's search index in OPFS at `path` (after `loadUrl` or
   * `attach` built it), for `buildSearchIndex(columns, { cache: path })` to
   * read back on a later visit. Resolves with the bytes written (0 without
   * an index, or without OPFS).
   */
  async saveSearchIndex(path, { table } = {}) {
    const { bytes } = await this._call({ cmd: "saveSearchIndex", path, table });
    return { bytes };
  }

  /**
   * What to offer for a search query typed so far over these columns:
   * completions of the word being typed, most common first, each found in
   * some row the other words and `where` (the app's facets, as a SQL
   * condition) leave; the words search() corrected by itself; and with
   * `didYouMean` a better query when there is one. No counts: run the query. Completions and corrections need the search
   * index over exactly these columns (`indexed` says whether it answered).
   */
  async searchSuggest(q, { columns, where = "", limit = 8, didYouMean = false, table } = {}) {
    const { suggestions } = await this._call({ cmd: "searchSuggest", q, columns, where, limit, didYouMean, table });
    return suggestions;
  }

  /** Drop a table's search index (search() scans again). */
  async dropSearchIndex({ table } = {}) {
    await this._call({ cmd: "dropSearchIndex", table });
  }

  /** Pre-touch columns into the cache (background; queries interleave). */
  async warm(cols, { table } = {}) {
    const { bytes } = await this._call({ cmd: "warm", cols, table });
    return { bytes };
  }

  /** { segments, bytes } currently held by a table's segment cache. */
  /** A loaded table's catalog: rows, row groups, sort keys, and per column its
   *  kind, on-disk bytes, null count, min/max and dictionary size. */
  async describe({ table } = {}) {
    const { info } = await this._call({ cmd: "describe", table });
    return info;
  }

  /** The worker's wasm memory size in bytes (its high-water: wasm memory never
   *  shrinks) and how many tables it holds. For reporting a page's memory
   *  split between the worker and the page's own result buffers. */
  async memoryStats() {
    const { wasmBytes, tables } = await this._call({ cmd: "memoryStats" });
    return { wasmBytes, tables };
  }

  async cacheStats({ table } = {}) {
    const { segments, bytes } = await this._call({ cmd: "cacheStats", table });
    return { segments, bytes };
  }

  /** Filter-mask cache byte budget for a table (default 16 MB); 0 disables it. */
  async setMaskBudget(bytes, { table } = {}) {
    await this._call({ cmd: "setMaskBudget", bytes, table });
  }

  /** Run SQL — one statement, or an array of statements in one call (the
   *  facet-shaped ones share masks and lanes and run fused; see index.d.ts).
   *  `table` selects a loaded table (defaults to the last loaded).
   *  `dictText` (true | "all"): text columns come back as codes + a dictionary
   *  on `columnRaw` — true for the image's dictionary columns (free), "all"
   *  for any text column where that pays (a hash pass); rows()/column() still
   *  return strings. A query past facetful goes to DuckDB when the page
   *  has that tier (`duckdb` in start's options); `engine` holds it to one of
   *  the two, and `result.engine` says which answered.
   *
   *  `create [or replace] table [if not exists] name as select …` makes a
   *  table of the answer, as `materialize` does, and `drop table [if exists]
   *  name` takes it away. Neither touches a table the page loaded. */
  async query(sql, { table, dictText, params, engine } = {}) {
    if (engine && engine !== "facetful" && engine !== "duckdb") throw new TypeError(`engine: "facetful" or "duckdb", not ${JSON.stringify(engine)}`);
    const batch = Array.isArray(sql);
    if (batch ? sql.some(tableChange) : tableChange(sql)) {
      if (!batch) return this._change(tableChange(sql), { table, params, engine });
      // in order, as each may read what one before it made
      const results = [];
      for (const q of sql) results.push(await this.query(q, { table, dictText, params, engine }));
      return results;
    }
    if (this._changes) await this._changes;
    if (batch) {
      // a batch: one message, one engine call; facet-shaped statements fuse.
      // Of its statements only those facetful refuses go up; it is refused
      // whole only before any of it has run.
      if (engine !== "duckdb") {
        const partial = !engine && !!this._duckdbOptions;
        let results;
        try {
          ({ results } = await this._call({ cmd: "queryBatch", sqls: sql, table, dictText, params, partial }));
        } catch (e) {
          if (!e.unsupported || !partial) throw e;
        }
        if (results) {
          return Promise.all(results.map(async (r, i) => new Result(r.unsupported ? await this._up(Object.assign(new Error(r.message), { unsupported: true, sql: r.sql }), sql[i], { table, params }) : r)));
        }
      }
      return Promise.all(sql.map((q) => this.query(q, { table, dictText, params, engine })));
    }
    if (engine === "duckdb") {
      const duckdb = await this._tier('engine: "duckdb"');
      return new Result(await duckdb.run(await this._bind(sql, params), { table }));
    }
    try {
      const { result } = await this._call({ cmd: "query", sql, table, dictText, params });
      return new Result(result);
    } catch (e) {
      if (!e.unsupported || engine) throw e;
      return new Result(await this._up(e, sql, { table, params }));
    }
  }

  /**
   * Run SQL and keep its result in the worker, for a grid that shows a few
   * hundred rows of a result of millions: `page(start, end)` gives any block
   * of rows, `sort(orderBy)` re-orders it, and nothing else crosses to this
   * thread. For a plain SELECT over the table the worker keeps only the row
   * ids (4 bytes a row; nothing for an unfiltered, unsorted SELECT) and
   * gathers each page from the table; a grouped or joined result is kept
   * whole. `dictText` is the default for its pages. See ResultHandle.
   */
  async prepare(sql, { table, dictText, params } = {}) {
    if (this._changes) await this._changes;
    const { handle, rows, columns, kind, elapsedMs } = await this._call({ cmd: "prepare", sql, table, params });
    const h = new ResultHandle(this, { handle, rows, columns, kind, elapsedMs, dictText });
    forgotten?.register(h, { db: this, handle, sql }, h);
    return h;
  }

  /** Stop the engine, and DuckDB. Calls still under way reject. */
  close() {
    this._closed = true;
    clearTimeout(this._prefetchTimer);
    this._worker.terminate();
    this._duckdb?.then((d) => d.close(), () => {});
    const pending = [...this._pending.values()];
    this._pending.clear();
    for (const p of pending) p.reject(new Error(CLOSED));
  }
}

// A ResultHandle collected without close(): free its place in the worker's
// pool and say so. Collection can come late or never, so this is a net
// under close(), not a replacement for it.
const forgotten =
  typeof FinalizationRegistry === "undefined"
    ? null
    : new FinalizationRegistry(({ db, handle, sql }) => {
        console.warn(`facetful: a result handle was dropped without close(): ${sql.replace(/\s+/g, " ").trim().slice(0, 80)}`);
        db._call({ cmd: "closeHandle", handle }).catch(() => {});
      });

/** A result kept in the worker (`Facetful.prepare`). */
export class ResultHandle {
  constructor(db, { handle, rows, columns, kind, elapsedMs, dictText }) {
    this._db = db;
    this._handle = handle;
    this._dictText = dictText;
    this.rows = rows;
    this.columns = columns;
    this.kind = kind;
    this.elapsedMs = elapsedMs;
    this.generation = 0;
    this.closed = false;
  }

  /** Rows start..end (end exclusive; clamped to the result) as a Result,
   *  with `start` and the handle's `generation` when it was asked for: a
   *  page that comes back with an older generation than the handle's was
   *  asked for before a `sort()` and shows the old order. `columns` picks
   *  result columns by name, in that order (default all). */
  async page(start, end, { columns, dictText = this._dictText } = {}) {
    const generation = this.generation;
    const { result } = await this._db._call({ cmd: "page", handle: this._handle, start, end, columns, dictText });
    const r = new Result(result);
    r.start = start;
    r.generation = generation;
    return r;
  }

  /** Re-order the result by `orderBy`, the text after ORDER BY ("" for the
   *  statement without one): what the statement would give with that ORDER
   *  BY in place of its own, under the same LIMIT/OFFSET. `generation`
   *  moves on at once; pages asked for from now on have the new order. When
   *  it is refused (a name that is no column) the order stays as it was. */
  async sort(orderBy) {
    const generation = ++this.generation;
    const { rows, elapsedMs } = await this._db._call({ cmd: "sortHandle", handle: this._handle, orderBy: orderBy ?? "" });
    this.rows = rows;
    return { rows, generation, elapsedMs };
  }

  /** Free the result in the worker. `page` and `sort` reject afterwards. */
  async close() {
    if (this.closed) return;
    this.closed = true;
    forgotten?.unregister(this);
    await this._db._call({ cmd: "closeHandle", handle: this._handle });
  }
}

// Cache budget when the caller doesn't set one: a quarter of device memory,
// capped at 1GB. navigator.deviceMemory is Chromium-only; assume 4GB elsewhere.
function defaultCacheBudget() {
  const gb = (typeof navigator !== "undefined" && navigator.deviceMemory) || 4;
  return Math.min((gb / 4) * 1024 ** 3, 1024 ** 3);
}

const GAP = String.raw`(?:\s|--[^\n]*(?:\n|$)|/\*[^]*?\*/)`;
const NAME = String.raw`("(?:[^"]|"")+"|[\p{L}_][\p{L}\p{M}\p{N}_$]*)`;
const words = (s) => s.replaceAll(" ", `${GAP}+`);
const CHANGE = new RegExp(`^${GAP}*(create|drop)\\b`, "i");
const CREATE = new RegExp(`^${GAP}*${words("create ")}(${words("or replace ")})?(?:temp(?:orary)?${GAP}+)?${words("table ")}(${words("if not exists ")})?${NAME}${GAP}*\\bas\\b`, "iu");
const DROP = new RegExp(`^${GAP}*${words("drop table ")}(${words("if exists ")})?${NAME}${GAP}*;?${GAP}*$`, "iu");
/** What CREATE TABLE … AS or DROP TABLE asks for; null for any other SQL. */
function tableChange(sql) {
  if (!CHANGE.test(sql)) return null;
  const named = (s) => (s[0] === '"' ? s.slice(1, -1).replaceAll('""', '"') : s);
  const c = CREATE.exec(sql);
  if (c && !(c[1] && c[2])) return { name: named(c[3]), create: c[1] ? "replace" : c[2] ? "if" : "new", sql: sql.slice(c[0].length).trim() };
  const d = DROP.exec(sql);
  if (d) return { drop: true, name: named(d[2]), ifExists: !!d[1] };
  throw new Error("of CREATE and DROP, these run here: create [or replace] table name as select …; create table if not exists name as select …; drop table [if exists] name");
}

const dec = new TextDecoder();

export class Result {
  constructor(r) {
    // from DuckDB: also its type, and `inexact` where a whole number was
    // past 2^53 and rounded
    this.columns = r.columns.map((c) => ({ name: c.name, kind: c.kind, ...(c.type && { type: c.type }), ...(c.inexact && { inexact: true }) }));
    /** which engine answered: "facetful" or "duckdb" */
    this.engine = r.engine ?? "facetful";
    /** why it went to DuckDB, and what was copied there for it */
    if (r.reason) this.reason = r.reason;
    if (r.copied) this.copied = r.copied;
    this.rowCount = r.rowCount;
    this.stats = r.stats;
    this.elapsedMs = r.elapsedMs;
    this._cols = r.columns;
  }

  _find(name) {
    const c = this._cols.find((c) => c.name === name);
    if (!c) throw new Error(`no result column '${name}'`);
    return c;
  }

  /** Raw buffers: { kind, values | offsets+bytes | codes+dict, validity }. */
  columnRaw(name) {
    return this._find(name);
  }

  /** The whole decoded dictionary of a `dictText` column (index by a row's
   *  code), or null when the column came as per-row text. Decodes every value
   *  on first call — fine for hundreds or thousands of values; for a
   *  dictionary of a million (a `"all"`-encoded title column) use
   *  `dictValue`, which decodes one code at a time and caches it. */
  dictionary(name) {
    const c = this._find(name);
    return c.codes ? dictStrings(c) : null;
  }

  /** One dictionary value of a `dictText` column by code, decoded on first
   *  use and cached — the fast path for a reader that touches a few rows of
   *  a result with a big dictionary. Null when the column came as per-row
   *  text or the code is out of range. */
  dictValue(name, code) {
    const c = this._find(name);
    if (!c.codes || code < 0 || code >= c.dict.offsets.length - 1) return null;
    return dictValueAt(c, code);
  }

  /** Materialized values with nulls, in row order. */
  column(name) {
    const c = this._find(name);
    const out = new Array(this.rowCount);
    for (let i = 0; i < this.rowCount; i++) {
      out[i] = cellValue(c, i);
    }
    return out;
  }

  *rows() {
    for (let i = 0; i < this.rowCount; i++) {
      const o = {};
      for (const c of this._cols) o[c.name] = cellValue(c, i);
      yield o;
    }
  }
}

// per column: its decoded dictionary values, filled lazily by code so that
// touching one row of a million-value dictionary decodes one string, not all
const dictCache = new WeakMap();
function dictSlots(c) {
  let strs = dictCache.get(c);
  if (!strs) {
    strs = new Array(c.dict.offsets.length - 1);
    dictCache.set(c, strs);
  }
  return strs;
}
function dictValueAt(c, k) {
  const strs = dictSlots(c);
  let s = strs[k];
  if (s === undefined) {
    s = dec.decode(c.dict.bytes.subarray(c.dict.offsets[k], c.dict.offsets[k + 1]));
    strs[k] = s;
  }
  return s;
}
function dictStrings(c) {
  const strs = dictSlots(c);
  for (let k = 0; k < strs.length; k++) if (strs[k] === undefined) strs[k] = dec.decode(c.dict.bytes.subarray(c.dict.offsets[k], c.dict.offsets[k + 1]));
  return strs;
}

// DuckDB's infinity in a lane of days or ms
const infinite = (kind, v) => Math.abs(v) >= (kind === "date" ? 2 ** 31 - 1 : 9.2233720368547e15);
const DAY = 86400000;
const ERA = 146097; // the days in 400 years, after which the calendar repeats
/** The day as DuckDB writes it, for those outside what a Date holds too. */
function dateText(kind, value, day, time) {
  if (infinite(kind, value)) return value < 0 ? "-infinity" : "infinity";
  const eras = Math.floor(day / ERA);
  const d = new Date((day - eras * ERA) * DAY);
  const year = d.getUTCFullYear() + eras * 400;
  const text = `${String(year > 0 ? year : 1 - year).padStart(4, "0")}${d.toISOString().slice(4, 10)}`;
  return `${text}${year > 0 ? "" : " (BC)"}${time ? time(value - day * DAY) : ""}`;
}

function cellValue(c, i) {
  if ((c.validity[i >> 3] & (1 << (i & 7))) === 0) return null;
  switch (c.kind) {
    case "int":
      return c.values[i];
    case "float":
      return c.values[i];
    case "bool":
      return c.values[i] !== 0;
    case "date": // days since epoch -> "YYYY-MM-DD"
      return dateText(c.kind, c.values[i], c.values[i]);
    case "timestamp": // ms since epoch -> ISO, UTC
      return dateText(c.kind, c.values[i], Math.floor(c.values[i] / DAY), (ms) => ` ${new Date(ms).toISOString().slice(11, 19)}`);
    default:
      if (c.codes) return dictValueAt(c, c.codes[i]);
      return dec.decode(c.bytes.subarray(c.offsets[i], c.offsets[i + 1]));
  }
}
