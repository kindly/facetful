// The engine's dedicated worker: owns the wasm instance, all tables, and the
// OPFS sync access handles (createSyncAccessHandle only exists in workers).
// Protocol: {id, cmd, ...} in, {id, ok|error, ...} out; query column buffers
// are transferred, not cloned.

import { instantiate, transferables, QueryError } from "./core.js";
import { parquetToColumns, zstdCompressors } from "./parquet.js";
import { udfs as builtinUdfs } from "./udfs.js";
import { moduleRouter } from "./modules.js";

let engine = null;
// The engine as `init` leaves it. Messages are handled as they come, so a
// page may send a load or a query before init has finished (Facetful.start):
// each waits here, and loadUrl and attach start their download first.
let engineSettle;
const engineReady = new Promise((resolve, reject) => (engineSettle = { resolve, reject }));
engineReady.catch(() => {}); // a failed init is reported to each waiting command
let initSent = false;
const tables = new Map(); // name -> handle
// loads under way (loadUrl, by name): attach to a table waits for its load
const loading = new Map();
// register under a name for FROM / JOIN from other tables' queries
const setTable = (name, handle, origin) => {
  const old = loadedName(name);
  if (made.delete(old)) {
    retire(tables.get(old), handle);
    // one made in another case is the same table
    if (old !== name) tables.delete(old), engine.catalogRegister(old, 0);
  }
  dropped.delete(fold(name));
  tables.set(name, handle);
  serials.set(handle, ++lastSerial);
  engine.catalogRegister(name, handle);
  if (origin) made.set(name, origin);
};
// A handle is an address, and another table may have it later: what the DuckDB
// tier keeps hold of is a table's serial.
const serials = new Map(); // handle -> serial
let lastSerial = 0;
const bySerial = (serial) => [...tables].find(([, h]) => serials.get(h) === serial);
// tables that are the answer of a query (materialize, CREATE TABLE … AS), by
// name: { sql, engine }. These SQL may replace and drop; the page's
// own it may not.
const made = new Map();
// Names whose table was dropped: not another spelling of the queried table.
const dropped = new Set();
// Dropped and replaced tables, freed once no call is under way that may hold
// the handle.
const retired = [];
let active = 0;
function retire(handle, by = null) {
  if (lastTable === handle) lastTable = by;
  builds.delete(handle);
  serials.delete(handle);
  retired.push(handle);
}
/** The name a table has here, whatever case it is asked for in. */
const loadedName = (name) => (tables.has(name) ? name : [...tables.keys()].find((t) => fold(t) === fold(name)));
/** Whether SQL may make a table called `name`; false when there is one and
 *  that is fine (IF NOT EXISTS). `create`: "new", "replace" or "if". */
function mayCreate(name, create) {
  const no = (why) => { throw new QueryError(why); };
  const key = fold(name), own = loadedName(name);
  if (own === undefined && !loading.has(name)) {
    if (onlyDuckDB.has(key)) no(`'${name}' is in a file DuckDB has open: give the new table another name`);
    // FROM t is how any query may name the table it is asked of
    if (key === "t") no("'t' stands for the table a query is asked of: give the new table another name");
    return true;
  }
  if (create === "if") return false;
  if (create === "new") no(`there is a table called '${own ?? name}' already${made.has(own) ? " (CREATE OR REPLACE TABLE replaces it)" : ""}`);
  if (!made.has(own)) no(`'${own ?? name}' was loaded by the page, and a query cannot replace it: give the new table another name`);
  return true;
}
/** An image as the table `name`, in place of any made before. */
function makeTable({ name, create }, img, origin) {
  // (looked at again: a load may have taken the name meanwhile)
  if (create && !mayCreate(name, create)) throw new QueryError(`there is a table called '${name}' already`);
  const { handle, rows } = engine.openImage(img);
  setTable(name, handle, origin);
  lastTable ??= handle;
  return rows;
}
function dropTable(name) {
  const handle = tables.get(name);
  tables.delete(name);
  made.delete(name);
  dropped.add(fold(name));
  engine.catalogRegister(name, 0);
  retire(handle);
}
let lastTable = null;
// names are the same in any case, as DuckDB folds them
const fold = (name) => name.replace(/[A-Z]/g, (c) => c.toLowerCase());
// tables only DuckDB has (of an open .duckdb file), folded: a query that
// names one goes up before a FROM here can take it for the loaded table
let onlyDuckDB = new Set();
const TOKENS = /\be'(?:[^'\\]|\\.|'')*'|'(?:[^']|'')*'|--[^\n]*|\/\*[^]*?\*\/|"((?:[^"]|"")*)"|[\p{L}_][\p{L}\p{M}\p{N}_$]*/giu;
function notOnlyDuckDB(sql, table) {
  if (!onlyDuckDB.size) return;
  const own = new Set([...tables.keys()].map(fold));
  const names = (text) => {
    for (const [word, quoted] of text.matchAll(TOKENS)) {
      if (/^(e?'|--|\/\*)/i.test(word)) continue;
      const name = fold(quoted?.replaceAll('""', '"') ?? word);
      if (onlyDuckDB.has(name) && !own.has(name)) return true;
    }
    return false;
  };
  if (!table || names(sql)) {
    throw Object.assign(new QueryError("this query reads a table that is in a DuckDB file"), { unsupported: true });
  }
}
// DuckDB's infinity in a lane of days or ms (index.js has it too: that file
// loads nothing else)
const infinite = (kind, v) => Math.abs(v) >= (kind === "date" ? 2 ** 31 - 1 : 9.2233720368547e15);
/** A result's columns as compileTable takes them. */
const compilable = (rows, columns) => {
  // two of one name: a, a_1, as DuckDB names them in a table
  const names = new Set();
  return columns.map((c) => {
    if (c.inexact) throw new QueryError(`column '${c.name}' has whole numbers past 2^53, which a facetful table does not hold: cast it to text or double in the query`);
    let name = c.name;
    for (let n = 1; names.has(fold(name)); n++) name = `${c.name}_${n}`;
    names.add(fold(name));
    return { ...c, name };
  }).map((c) => {
    const validity = Uint8Array.from({ length: rows }, (_, i) => (c.validity[i >> 3] >> (i & 7)) & 1);
    if (c.kind === "text") return { name: c.name, kind: "text", offsets: c.offsets, bytes: c.bytes, validity };
    const temporal = c.kind === "date" || c.kind === "timestamp" ? c.kind : undefined;
    if (temporal && c.values.some((v, i) => validity[i] && infinite(c.kind, v))) throw new Error(`column '${c.name}' has an infinite ${c.kind}, which a facetful table does not hold`);
    return { name: c.name, kind: "num", data: Float64Array.from(c.values), isInt: c.kind === "int", isBool: c.kind === "bool", temporal, validity };
  });
};

// Retained results (prepare): id -> { h, sql }. A pool of maxHandles (set at
// init): when it is full prepare is refused, naming the open statements, so
// a page that forgets close() finds out at once and no handle in use is
// taken away. Each holds row ids (4 bytes a row) or a kept result.
const handles = new Map();
let nextHandle = 1;
let maxHandles = 5;
let strictTables = false;
function useHandle(id) {
  const e = handles.get(id);
  if (!e) throw new Error(`result handle ${id} is closed`);
  return e;
}
const brief = (sql) => { const s = sql.replace(/\s+/g, " ").trim(); return s.length > 80 ? s.slice(0, 77) + "..." : s; };

// OPFS file registry: the wasm's opfs_read import addresses files by these ids.
const opfsFiles = new Map(); // fileId -> { handle: FileSystemSyncAccessHandle, path }
let nextFileId = 1;

function opfsRead(fileId, offset, dest) {
  const e = opfsFiles.get(fileId);
  if (!e) return -1;
  return e.handle.read(dest, { at: offset });
}

// Sync access handles are exclusive locks; deleting or rewriting a path
// requires closing ours first. Any table still reading through a closed
// handle gets clean read errors rather than corrupt data.
function closeHandlesFor(path) {
  for (const [id, e] of opfsFiles) {
    if (e.path === path) {
      try { e.handle.close(); } catch { /* already closed */ }
      opfsFiles.delete(id);
    }
  }
}

async function opfsDir(path, create) {
  let dir = await navigator.storage.getDirectory();
  const parts = path.split("/").filter(Boolean);
  const file = parts.pop();
  for (const p of parts) dir = await dir.getDirectoryHandle(p, { create });
  return { dir, file };
}

async function opfsWrite(path, bytes) {
  closeHandlesFor(path);
  const { dir, file } = await opfsDir(path, true);
  const fh = await dir.getFileHandle(file, { create: true });
  const h = await fh.createSyncAccessHandle();
  try {
    h.truncate(0);
    h.write(bytes, { at: 0 });
    h.flush();
  } finally {
    h.close();
  }
}

/** Search index builds, one controller per table: each request to build,
 *  load or drop a table's index takes a new generation, and a build steps
 *  only while its generation is the table's latest. A request a newer one
 *  superseded replies with an error, never with the newer index's stats,
 *  and never saves. `done` resolves when the table's latest build settles. */
const builds = new Map(); // handle -> { gen, done }
let buildGen = 0;
const supersede = (handle) => {
  const gen = ++buildGen;
  builds.set(handle, { gen, done: null });
  return gen;
};
const isLatest = (handle, gen) => builds.get(handle)?.gen === gen;
const SUPERSEDED = "search index: superseded by a later request for this table";

/** Index the build under way on `handle` to the end, a row group at a
 *  time, yielding between groups so queries run meanwhile (search() scans
 *  until the index is in use). Resolves false when a newer request took
 *  over the table's index first. */
function stepToEnd(handle, gen) {
  const done = (async () => {
    while (isLatest(handle, gen) && engine.stepSearchIndex(handle, 1) > 0) {
      await new Promise((r) => setTimeout(r, 0));
    }
    return isLatest(handle, gen);
  })();
  if (isLatest(handle, gen)) builds.get(handle).done = done;
  return done;
}

/** Wait until the table's builds have settled (the latest one finished). */
async function settled(handle) {
  for (let b = builds.get(handle); b?.done; b = builds.get(handle)) {
    await b.done;
    if (builds.get(handle) === b) return;
  }
}

/** A fetch body as an async iterable (not every browser iterates streams). */
async function* bodyChunks(body) {
  const reader = body.getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) return;
    yield value;
  }
}

/** An OPFS file written chunk by chunk as an image arrives, or null when
 *  OPFS is unavailable. A file cut short does not open (no footer). */
async function opfsAppender(path) {
  try {
    closeHandlesFor(path);
    const { dir, file } = await opfsDir(path, true);
    const h = await (await dir.getFileHandle(file, { create: true })).createSyncAccessHandle();
    h.truncate(0);
    let at = 0;
    return {
      write(bytes) {
        h.write(bytes, { at });
        at += bytes.byteLength;
      },
      close() {
        h.flush();
        h.close();
      },
      async abort() {
        try { h.close(); } catch { /* closed */ }
        try { await dir.removeEntry(file); } catch { /* gone */ }
      },
    };
  } catch {
    return null; // non-secure context, no OPFS, or quota: load without persisting
  }
}

/** A response body as image bytes: a gzip file (`facetful publish`'s
 *  `.gz`, for hosts like GitHub Pages that can't send `Content-Encoding`)
 *  is decompressed here as it streams; anything else passes through (a
 *  host's own `Content-Encoding` is already undone by fetch). `gzip` is
 *  true when this page decompressed it. */
async function imageBody(body) {
  const reader = body.getReader();
  const head = [];
  let have = 0;
  while (have < 2) {
    const { done, value } = await reader.read();
    if (done) break;
    head.push(value);
    have += value.byteLength;
  }
  const first = head[0];
  const b1 = first?.byteLength > 1 ? first[1] : head[1]?.[0];
  const gzip = first?.[0] === 0x1f && b1 === 0x8b;
  // the bytes already read, then the rest of the body
  let stream = new ReadableStream({
    start(c) {
      for (const h of head) c.enqueue(h);
    },
    async pull(c) {
      const { done, value } = await reader.read();
      if (done) c.close();
      else c.enqueue(value);
    },
    cancel(why) {
      return reader.cancel(why);
    },
  });
  if (gzip) stream = stream.pipeThrough(new DecompressionStream("gzip"));
  return { stream, gzip };
}

/** Fetch an image and open it as it arrives (`openStream`): indexed as it
 *  comes with `searchColumns`, written to OPFS with `persist`. */
async function streamImage({ url, searchColumns, persist, expectedBytes }, indexReady) {
  const r = await fetch(url);
  if (!r.ok || !r.body) throw new Error(`fetch ${url}: HTTP ${r.status}`);
  const { stream, gzip } = await imageBody(r.body);
  // Content-Length is the image's size only when nothing was compressed
  // (images also say their size in their header)
  expectedBytes ??= r.headers.get("content-encoding") || gzip ? 0 : Number(r.headers.get("content-length")) || 0;
  const out = persist ? await opfsAppender(persist) : null;
  let loaded, searchIndexError;
  try {
    // the download has begun: until the engine is up its bytes wait in the
    // response stream
    await engineReady;
    if (indexReady) searchIndexError = await indexReady;
    loaded = await engine.openStream(bodyChunks(stream), {
      expectedBytes,
      searchColumns: searchIndexError ? undefined : searchColumns,
      onChunk: out ? (c) => out.write(c) : undefined,
    });
  } catch (err) {
    await out?.abort();
    throw err;
  }
  out?.close();
  return { ...loaded, persisted: !!out, searchIndexError };
}

/** Index the groups a download outran, in the background. */
function finishIndexLater(handle) {
  stepToEnd(handle, supersede(handle));
}

/** Use the search index kept in OPFS at `path` when there is one and it
 *  fits (this build, this table, these columns, whole); true when in use.
 *  It is read straight into wasm memory. */
async function loadSavedIndex(handle, columns, path, latest = () => true) {
  let h;
  try {
    closeHandlesFor(path);
    const { dir, file } = await opfsDir(path, false);
    h = await (await dir.getFileHandle(file)).createSyncAccessHandle();
  } catch {
    return false; // none kept, or no OPFS
  }
  try {
    const n = h.getSize();
    // a newer request may have come while the file opened: it wins
    return n > 0 && latest() && engine.loadSearchIndex(handle, columns, n, (view) => h.read(view, { at: 0 }));
  } finally {
    h.close();
  }
}

/** Keep the table's search index in OPFS at `path`, written straight from
 *  wasm memory; returns the bytes written (0 without an index or OPFS). */
async function saveIndex(handle, path, latest = () => true) {
  await settled(handle);
  const out = await opfsAppender(path);
  if (!out) return 0;
  if (!latest()) {
    await out.abort(); // superseded while the file opened: not this index
    return 0;
  }
  const n = engine.withSavedSearchIndex(handle, (view) => (out.write(view), view.byteLength));
  out.close();
  return n ?? 0;
}

/** Open an OPFS-backed table lazily (metadata now, segments on demand). */
async function opfsOpenTable(name, path, cacheBytes) {
  const { handle, rows, fileLen } = await opfsOpenHandle(path, cacheBytes);
  setTable(name, handle);
  lastTable = handle;
  return { rows, fileLen };
}

/** `opfsOpenTable` without registering the table: its handle. */
async function opfsOpenHandle(path, cacheBytes) {
  // sync access handles are exclusive — reuse ours if this path is already
  // open (positional reads are stateless, so tables can share a handle)
  let fileId = null;
  let h = null;
  for (const [id, e] of opfsFiles) {
    if (e.path === path) {
      fileId = id;
      h = e.handle;
      break;
    }
  }
  const opened = fileId === null;
  if (opened) {
    const { dir, file } = await opfsDir(path, false);
    const fh = await dir.getFileHandle(file);
    h = await fh.createSyncAccessHandle();
    fileId = nextFileId++;
    opfsFiles.set(fileId, { handle: h, path });
  }
  try {
    const { handle, rows } = engine.openOpfsTable(fileId, h.getSize(), cacheBytes);
    return { handle, rows, fileLen: h.getSize() };
  } catch (err) {
    if (opened) {
      opfsFiles.delete(fileId);
      h.close();
    }
    throw err;
  }
}

// ---------------- Parquet transcode (baseline browser compiler) ------------

let hyparquetUrl = "hyparquet"; // bare specifier for bundlers; override in init
let hp = null;

async function loadHyparquet() {
  if (hp) return hp;
  // literal specifier when unconfigured, so bundlers resolve + code-split the
  // loaded only when Parquet is opened; explicit URLs bypass the bundler entirely
  hp =
    hyparquetUrl === "hyparquet"
      ? await import("hyparquet")
      : await import(/* @vite-ignore */ hyparquetUrl);
  return hp;
}

// ZSTD pages need fzstd (vendored, ~3 KB gz), loaded only for a file that uses it
async function compressorsFor(codecs) {
  return codecs.has("ZSTD") ? zstdCompressors(await import("./fzstd.js")) : {};
}

/** Transcode Parquet -> image handle (in wasm memory). */
async function transcodeParquet(buffer) {
  const { rows, columns } = await parquetToColumns(await loadHyparquet(), buffer, { compressorsFor });
  return { rows, img: engine.compileTable(rows, columns) };
}

async function sha256hex(buffer) {
  const d = await crypto.subtle.digest("SHA-256", buffer);
  return [...new Uint8Array(d)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

// The second argument is how the auto build's router (modules.js) steps in:
// its way to start the engine, and what a load or a query has to wait for.
async function handleMessage(e, { startEngine = instantiate, indexReady, loadGeneral } = {}) {
  const { id, cmd } = e.data;
  const reply = (msg, transfer = []) => postMessage({ id, ...msg }, transfer);
  let bound; // the SQL with its parameters in it, for DuckDB
  active++;
  try {
    if (cmd === "init") {
      if (initSent) throw new Error("the engine is already started: one init per worker");
      initSent = true;
      try {
        if (e.data.maxHandles != null && (!Number.isInteger(e.data.maxHandles) || e.data.maxHandles < 1)) {
          throw new Error(`maxHandles must be a whole number of 1 or more, not ${e.data.maxHandles}`);
        }
        if (e.data.maxHandles != null) maxHandles = e.data.maxHandles;
        if (e.data.hyparquetUrl) hyparquetUrl = e.data.hyparquetUrl;
        const r = await fetch(e.data.wasmUrl);
        if (!r.ok) throw new Error(`fetch ${e.data.wasmUrl}: HTTP ${r.status}`);
        const started = await startEngine(await r.arrayBuffer(), opfsRead);
        // the ready-made functions (udfs.js) are on by default: they cost
        // nothing until a query calls one, and agents expect date_trunc to exist
        if (e.data.udfs !== false) for (const u of builtinUdfs) started.registerFunction(u.name, u.signature, u.fn);
        strictTables = !!e.data.strictTables;
        if (strictTables) started.setStrictTables(true);
        engine = started;
        engineSettle.resolve(engine);
      } catch (err) {
        const msg = String(err && err.message ? err.message : err);
        engineSettle.reject(new Error(`engine failed to start: ${msg}`));
        throw err;
      }
      reply({ ok: true, build: engine.build });
      return;
    }
    // loadUrl and attach wait inside streamImage, after their fetch starts
    if (cmd !== "loadUrl" && cmd !== "attach") await engineReady;
    // a call naming a table that is still loading (its loadUrl sent just
    // before) waits for it; attach waits inside, after its fetch starts
    if (cmd !== "loadUrl" && cmd !== "attach" && e.data.table) await loading.get(e.data.table);
    if (cmd === "load") {
      const { handle, rows } = engine.openTable(e.data.buffer);
      setTable(e.data.name, handle);
      lastTable = handle;
      reply({ ok: true, rows });
    } else if (cmd === "loadUrl") {
      // stream an image in: the table opens as it arrives, its word index is
      // built a row group at a time meanwhile, and with `persist` the bytes
      // go to OPFS as they come
      const t0 = performance.now();
      const load = streamImage(e.data, indexReady);
      const mine = load.catch(() => {});
      loading.set(e.data.name, mine);
      let loaded;
      try {
        loaded = await load;
      } finally {
        if (loading.get(e.data.name) === mine) loading.delete(e.data.name);
      }
      setTable(e.data.name, loaded.handle);
      lastTable = loaded.handle;
      if (loaded.searchIndexError) builds.set(loaded.handle, { error: loaded.searchIndexError });
      reply({
        ok: true,
        rows: loaded.rows,
        indexedWhileLoading: loaded.indexedWhileLoading,
        searchReady: !loaded.searchIndexError && loaded.indexLeft === 0,
        ...(loaded.searchIndexError && { searchIndexError: loaded.searchIndexError }),
        persisted: loaded.persisted,
        elapsedMs: performance.now() - t0,
      });
      if (loaded.indexLeft > 0) finishIndexLater(loaded.handle);
    } else if (cmd === "attach" || cmd === "attachOpfs") {
      // the other part of a split image, streamed in (indexed as it comes)
      // or reopened from OPFS, appended to the table's columns. The part's
      // download starts at once; the table it joins may still be loading
      // (its loadUrl sent just before) and is waited for.
      const t0 = performance.now();
      const part = cmd === "attach" ? streamImage(e.data, indexReady) : opfsOpenHandle(e.data.path, e.data.cacheBytes);
      part.catch(() => {});
      await (e.data.table ? loading.get(e.data.table) : Promise.all(loading.values()));
      const handle = e.data.table ? tables.get(e.data.table) : lastTable;
      if (!handle) throw new Error(e.data.table ? `no table '${e.data.table}' loaded to attach to` : "no table loaded to attach to");
      const p = await part;
      // finishes any index build under way on either part, then merges them
      engine.attach(handle, p.handle);
      if (p.searchIndexError) builds.set(handle, { error: p.searchIndexError });
      reply({
        ...(p.searchIndexError && { searchIndexError: p.searchIndexError }),
        ok: true,
        columns: engine.describe(handle).columns.length,
        persisted: !!p.persisted,
        elapsedMs: performance.now() - t0,
      });
    } else if (cmd === "searchReady") {
      const handle = e.data.table ? tables.get(e.data.table) : lastTable;
      if (!handle) throw new Error("no table loaded");
      await settled(handle);
      const error = builds.get(handle)?.error;
      if (error) throw new Error(error);
      reply({ ok: true });
    } else if (cmd === "loadParquet") {
      // transcode-only path: parquet buffer -> in-memory table
      const t0 = performance.now();
      const { rows, img } = await transcodeParquet(e.data.buffer);
      const { handle } = engine.openImage(img);
      setTable(e.data.name, handle);
      lastTable = handle;
      reply({ ok: true, rows, transcodeMs: performance.now() - t0 });
    } else if (cmd === "openParquet") {
      // cached path: reopen the compiled image from OPFS when the same source
      // (by content hash) was seen before; otherwise transcode + persist
      const t0 = performance.now();
      const hash = await sha256hex(e.data.buffer);
      const path = `facetful-cache/${hash}-v${engine.w.format_version()}.facetful`;
      try {
        const { rows } = await opfsOpenTable(e.data.name, path, e.data.cacheBytes);
        reply({ ok: true, rows, source: "cache", openMs: performance.now() - t0 });
        return;
      } catch {
        // cache miss (or OPFS unavailable) — fall through to transcode
      }
      const { rows, img } = await transcodeParquet(e.data.buffer);
      const transcodeMs = performance.now() - t0;
      let cached = false;
      let imageBytes = null;
      try {
        imageBytes = engine.imageBytes(img);
      } catch { /* copy-out failed: open uncached */ }
      const { handle } = engine.openImage(img);
      setTable(e.data.name, handle);
      lastTable = handle;
      if (imageBytes) {
        try {
          await opfsWrite(path, imageBytes);
          cached = true;
        } catch { /* non-secure context or quota: stay memory-only */ }
      }
      reply({ ok: true, rows, source: "transcode", cached, transcodeMs });
    } else if (cmd === "materialize") {
      // derived table: run the query on the source table, compile its result
      // into a new in-memory table under `name`; optionally persist the image
      if (e.data.create && !mayCreate(e.data.name, e.data.create)) return reply({ ok: true, exists: true });
      const src = e.data.table ? tables.get(e.data.table) : lastTable;
      notOnlyDuckDB(e.data.sql, src);
      if (!src) throw new Error(`no table loaded${e.data.table ? `: '${e.data.table}'` : ""}`);
      const t0 = performance.now();
      const img = engine.materialize(src, (bound = engine.bind(e.data.sql, e.data.params)));
      let bytes = 0;
      if (e.data.persist) {
        const image = engine.imageBytes(img);
        bytes = image.byteLength;
        await opfsWrite(e.data.persist, image);
      }
      const rows = makeTable(e.data, img, { sql: bound, engine: "facetful" });
      reply({ ok: true, rows, bytes, elapsedMs: performance.now() - t0 });
    } else if (cmd === "compile") {
      // a result from elsewhere (DuckDB) as a table here
      const img = engine.compileTable(e.data.rows, compilable(e.data.rows, e.data.columns));
      let bytes = 0;
      if (e.data.persist) {
        const image = engine.imageBytes(img);
        bytes = image.byteLength;
        await opfsWrite(e.data.persist, image);
      }
      reply({ ok: true, rows: makeTable(e.data, img, { sql: e.data.sql, engine: "duckdb" }), bytes });
    } else if (cmd === "mayCreate") {
      reply({ ok: true, exists: !mayCreate(e.data.name, e.data.create) });
    } else if (cmd === "drop") {
      const { name, ifExists } = e.data, own = loadedName(name);
      if (own === undefined) {
        if (!ifExists) throw new QueryError(onlyDuckDB.has(fold(name)) ? `'${name}' is in a file DuckDB has open, which is read only` : `there is no table called '${name}'`);
      } else if (!made.has(own)) throw new QueryError(`'${own}' was loaded by the page, and a query cannot drop it`);
      else dropTable(own);
      reply({ ok: true });
    } else if (cmd === "tables") {
      const list = [...tables].map(([name, handle]) => ({ name, rows: engine.describe(handle).rows, columns: engine.schema(handle).map(({ name, kind }) => ({ name, kind })), ...made.get(name) }));
      reply({ ok: true, tables: list });
    } else if (cmd === "bind") {
      reply({ ok: true, sql: engine.bind(e.data.sql, e.data.params) });
    } else if (cmd === "onlyDuckDB") {
      onlyDuckDB = new Set(e.data.names.map(fold));
      reply({ ok: true, taken: [...tables.keys()].map(fold).filter((n) => onlyDuckDB.has(n)) });
    } else if (cmd === "schemas") {
      // what the names in a FROM are here: a loaded table's, or (as a query
      // reads them) any other name for the queried table
      const queried = e.data.table ? tables.get(e.data.table) : lastTable;
      const schemas = [];
      for (const name of e.data.names) {
        const own = loadedName(name);
        if (own === undefined && (dropped.has(fold(name)) || onlyDuckDB.has(fold(name)) || strictTables || !queried)) continue;
        const handle = own === undefined ? queried : tables.get(own);
        const columns = engine.schema(handle);
        schemas.push({ name, serial: serials.get(handle), alias: own === undefined, version: `${serials.get(handle)}:${columns.length}`, columns });
      }
      reply({ ok: true, schemas });
    } else if (cmd === "image") {
      // a table's image as a Blob or File, which another worker can read
      // without a copy; none when it is in parts, or its file cannot be had
      const handle = bySerial(e.data.serial)?.[1];
      if (handle === undefined) throw new Error("the table was replaced while DuckDB was opening it");
      const at = engine.tableImage(handle);
      let image = null;
      if (at?.bytes) image = new Blob([at.bytes]);
      else if (at && opfsFiles.has(at.fileId)) {
        try {
          const { dir, file } = await opfsDir(opfsFiles.get(at.fileId).path, false);
          image = await (await dir.getFileHandle(file)).getFile();
        } catch { /* DuckDB is sent the columns instead */ }
      }
      reply({ ok: true, image });
    } else if (cmd === "exportColumns") {
      const list = e.data.columns.map((n) => `"${n.replaceAll('"', '""')}"`).join(", ");
      // by its own name: any other could be some other loaded table's
      const [name, handle] = bySerial(e.data.serial) ?? [];
      if (name === undefined) throw new Error("the table was replaced while DuckDB was copying it");
      const result = engine.query(handle, `select ${list} from "${name.replaceAll('"', '""')}"`, { dictText: true });
      reply({ ok: true, result }, transferables(result));
    } else if (cmd === "registerFunction") {
      // functions don't cross postMessage: `source` is the function's text (an
      // expression — an arrow function, or an IIFE returning one for state)
      const fn = e.data.moduleUrl
        ? (await import(e.data.moduleUrl)).default
        : new Function(`return (${e.data.source});`)();
      if (typeof fn !== "function") throw new Error(`registerFunction('${e.data.name}'): source is not a function`);
      engine.registerFunction(e.data.name, e.data.signature, fn);
      reply({ ok: true });
    } else if (cmd === "unregisterFunction") {
      reply({ ok: engine.unregisterFunction(e.data.name) });
    } else if (cmd === "storeOpfs") {
      await opfsWrite(e.data.path, new Uint8Array(e.data.buffer));
      reply({ ok: true, bytes: e.data.buffer.byteLength });
    } else if (cmd === "loadOpfs") {
      const { rows, fileLen } = await opfsOpenTable(e.data.name, e.data.path, e.data.cacheBytes);
      reply({ ok: true, rows, fileLen });
    } else if (cmd === "removeOpfs") {
      closeHandlesFor(e.data.path);
      const { dir, file } = await opfsDir(e.data.path, false);
      await dir.removeEntry(file);
      reply({ ok: true });
    } else if (cmd === "warm") {
      const handle = e.data.table ? tables.get(e.data.table) : lastTable;
      if (!handle) throw new Error("no table loaded");
      let bytes = 0;
      for (const name of e.data.cols) {
        const idx = engine.colByName(handle, name);
        if (idx < 0) throw new Error(`no column '${name}'`);
        bytes += engine.warmColumn(handle, idx);
        // yield between columns so queued queries interleave with warming
        await new Promise((r) => setTimeout(r, 0));
      }
      reply({ ok: true, bytes });
    } else if (cmd === "buildSearchIndex") {
      const handle = e.data.table ? tables.get(e.data.table) : lastTable;
      if (!handle) throw new Error("no table loaded");
      const t0 = performance.now();
      // a request the engine refuses (a column that is not text) changes
      // nothing: it is checked before it takes over the table's index
      engine.checkSearchIndex(handle, e.data.columns);
      const gen = supersede(handle);
      const latest = () => isLatest(handle, gen);
      // searchReady() waits for this request from now on, through the read
      // of a kept index as well as a build
      let settle;
      builds.get(handle).done = new Promise((r) => (settle = r));
      try {
        // a kept index read back instead of building, when it fits
        if (e.data.cache && (await loadSavedIndex(handle, e.data.columns, e.data.cache, latest))) {
          reply({ ok: true, ...engine.searchIndexStats(handle), cached: true, elapsedMs: performance.now() - t0 });
          return;
        }
        if (!latest()) throw new Error(SUPERSEDED);
        engine.beginSearchIndex(handle, e.data.columns);
        if (!(await stepToEnd(handle, gen))) throw new Error(SUPERSEDED);
        const elapsedMs = performance.now() - t0;
        const savedBytes = e.data.cache ? await saveIndex(handle, e.data.cache, latest) : 0;
        // superseded while saving: the index in use is another request's
        if (!latest()) throw new Error(SUPERSEDED);
        reply({ ok: true, ...engine.searchIndexStats(handle), cached: false, savedBytes, elapsedMs });
      } finally {
        settle();
      }
    } else if (cmd === "saveSearchIndex") {
      const handle = e.data.table ? tables.get(e.data.table) : lastTable;
      if (!handle) throw new Error("no table loaded");
      reply({ ok: true, bytes: await saveIndex(handle, e.data.path) });
    } else if (cmd === "searchSuggest") {
      const handle = e.data.table ? tables.get(e.data.table) : lastTable;
      if (!handle) throw new Error("no table loaded");
      const { columns, q, where, limit, didYouMean } = e.data;
      if (where) notOnlyDuckDB(where, handle);
      reply({ ok: true, suggestions: engine.searchSuggest(handle, columns, q, { where, limit, didYouMean }) });
    } else if (cmd === "dropSearchIndex") {
      const handle = e.data.table ? tables.get(e.data.table) : lastTable;
      if (!handle) throw new Error("no table loaded");
      supersede(handle); // a build under way stops, and says so
      engine.dropSearchIndex(handle);
      reply({ ok: true });
    } else if (cmd === "setMaskBudget") {
      const handle = e.data.table ? tables.get(e.data.table) : lastTable;
      if (!handle) throw new Error("no table loaded");
      engine.setMaskBudget(handle, e.data.bytes);
      reply({ ok: true });
    } else if (cmd === "describe") {
      const handle = e.data.table ? tables.get(e.data.table) : lastTable;
      if (!handle) throw new Error(`no table loaded${e.data.table ? `: '${e.data.table}'` : ""}`);
      reply({ ok: true, info: engine.describe(handle) });
    } else if (cmd === "memoryStats") {
      // the worker's whole footprint in one number: wasm linear memory never
      // shrinks, so this is its high-water (image copies, caches, results)
      reply({ ok: true, wasmBytes: engine.mem().byteLength, tables: tables.size });
    } else if (cmd === "cacheStats") {
      const handle = e.data.table ? tables.get(e.data.table) : lastTable;
      if (!handle) throw new Error("no table loaded");
      reply({ ok: true, ...engine.cacheStats(handle) });
    } else if (cmd === "prepare") {
      const table = e.data.table ? tables.get(e.data.table) : lastTable;
      if (!table) throw new Error(`no table loaded${e.data.table ? `: '${e.data.table}'` : ""}`);
      if (handles.size >= maxHandles) {
        const open = [...handles.values()].map((o) => `\n  ${brief(o.sql)}`).join("");
        throw new Error(`${handles.size} result handles are open and maxHandles is ${maxHandles}: close() one before preparing another. Open:${open}`);
      }
      const t0 = performance.now();
      const sql = engine.bind(e.data.sql, e.data.params);
      notOnlyDuckDB(sql, table);
      const { handle: h, rows, columns, kind } = engine.prepare(table, sql);
      const elapsedMs = performance.now() - t0;
      const handle = nextHandle++;
      handles.set(handle, { h, sql });
      reply({ ok: true, handle, rows, columns, kind, elapsedMs });
    } else if (cmd === "page") {
      const { h } = useHandle(e.data.handle);
      const t0 = performance.now();
      const result = engine.preparedPage(h, e.data.start, e.data.end, { columns: e.data.columns, dictText: e.data.dictText ?? false });
      result.elapsedMs = performance.now() - t0;
      reply({ ok: true, result }, transferables(result));
    } else if (cmd === "sortHandle") {
      const { h } = useHandle(e.data.handle);
      const t0 = performance.now();
      const rows = engine.preparedSort(h, e.data.orderBy);
      reply({ ok: true, rows, elapsedMs: performance.now() - t0 });
    } else if (cmd === "closeHandle") {
      const entry = handles.get(e.data.handle);
      if (entry) {
        engine.preparedFree(entry.h);
        handles.delete(e.data.handle);
      }
      reply({ ok: true });
    } else if (cmd === "queryBatch" || cmd === "query") {
      const handle = e.data.table ? tables.get(e.data.table) : lastTable;
      const batch = cmd === "queryBatch";
      const sqls = (batch ? e.data.sqls : [e.data.sql]).map((s) => engine.bind(s, e.data.params));
      if (!batch) bound = sqls[0];
      for (const s of sqls) notOnlyDuckDB(s, handle);
      if (!handle) throw new Error(`no table loaded${e.data.table ? `: '${e.data.table}'` : ""}`);
      const t0 = performance.now();
      const opts = { dictText: e.data.dictText ?? false, partial: batch && !!e.data.partial };
      let results;
      if (loadGeneral) {
        results = engine.queryBatch(handle, sqls, opts, cmd);
        if (results === null) await loadGeneral();
      }
      results ??= batch ? engine.queryBatch(handle, sqls, opts) : [engine.query(handle, sqls[0], opts)];
      // The batch runs interleaved. Report its time on every result.
      const elapsedMs = performance.now() - t0;
      results.forEach((r, i) => (r.unsupported ? (r.sql = sqls[i]) : (r.elapsedMs = elapsedMs)));
      if (batch) reply({ ok: true, results }, results.flatMap((r) => (r.unsupported ? [] : transferables(r))));
      else reply({ ok: true, result: results[0] }, transferables(results[0]));
    } else {
      throw new Error(`unknown command '${cmd}'`);
    }
  } catch (err) {
    reply({
      error: String(err && err.message ? err.message : err),
      isQueryError: err instanceof QueryError,
      ...(err?.unsupported && { unsupported: true, sql: bound }),
    });
  } finally {
    if (!--active) for (const handle of retired.splice(0)) engine.freeTable(handle);
  }
}
let route;
self.onmessage = (e) => {
  if (e.data.cmd === "init") route ??= e.data.modules ? moduleRouter(e.data.modules, handleMessage) : handleMessage;
  return (route ?? handleMessage)(e);
};
