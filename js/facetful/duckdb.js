// The tier above facetful: DuckDB in a worker of its own, for SQL facetful
// passes on. index.js imports this file the first time a page needs it.
//
// facetful's tables stay the one source. DuckDB reads a table's columns from
// its image, which facetful's worker shares as a Blob or an OPFS file.
//
// Where that cannot be (a table in parts, or with `copy`), it plans the query over
// empty tables of the same shapes and says which columns it reads; those not
// there yet are copied from facetful's worker, and the SQL runs as written.

const CLOSED = "facetful was closed";
// names are the same in any case, as DuckDB folds them
const fold = (name) => name.replace(/[A-Z]/g, (c) => c.toLowerCase());

export class DuckDBTier {
  /** `options`: a function returning the worker, its URL, or
   *  { worker: either, wasmUrl, confirm, copy, keep, preload }. `copy` sends DuckDB copies of
   *  the columns rather than let it read them where they are; of what it
   *  reads, the last `keep` bytes (96 MB) of each table stay in its memory. `confirm({ sql, reason, started })`
   *  may resolve to false to leave a query refused (3 MB is much on a phone).
   *  `preload` is for index.js, which calls `start`. */
  constructor(db, options) {
    const o = typeof options === "object" && !(options instanceof URL) ? options : { worker: options };
    this._db = db;
    this._make = o.worker === true || o.worker === undefined ? () => new Worker(new URL("./duckdb/worker.js", import.meta.url), { type: "module" })
      : typeof o.worker === "function" ? o.worker
      : () => new Worker(o.worker, { type: "module" });
    this._wasmUrl = o.wasmUrl && String(new URL(o.wasmUrl, globalThis.location?.href));
    this._confirm = o.confirm;
    this._copyAll = !!o.copy;
    this._keep = o.keep;
    this._pending = new Map();
    this._nextId = 1;
    // by table name, folded:
    this._images = new Map(); // read from its image -> its version
    this._copies = new Map(); // copied -> { serial, version, columns: Set }
    this._aliases = new Set(); // of those, names that only stand for the queried table
    this._files = new Map(); // files: name -> { tables, lost, plain: not a .duckdb one }
    this._queue = Promise.resolve();
    this.started = false;
  }

  /** Load DuckDB now rather than on the first query that needs it. */
  start() {
    if (this._closed) return Promise.reject(new Error(CLOSED));
    this._starting ??= this._start();
    return this._starting;
  }

  async _start() {
    await null; // `_starting` is set before anything here can fail
    if (this._closed) throw new Error(CLOSED);
    let worker;
    try {
      worker = this._worker = this._make();
      worker.onmessage = ({ data: { id, ...msg } }) => {
        const p = this._pending.get(id);
        this._pending.delete(id);
        if (!msg.error) return p?.resolve(msg);
        const err = Object.assign(new Error(msg.error), { isQueryError: msg.isQueryError });
        p?.reject(err);
        // the engine itself broke off: nothing it holds can be relied on
        if (msg.fatal && this._worker === worker) this._stop(err);
      };
      worker.onerror = (e) => {
        if (this._worker === worker) this._stop(new Error(`the DuckDB worker failed: ${e.message ?? "it did not load"}`));
      };
      const { startMs } = await this._send({ cmd: "init", wasmUrl: this._wasmUrl });
      this.started = true;
      this.startMs = startMs;
    } catch (e) {
      if (!worker || this._worker === worker) this._stop(e);
      throw e;
    }
  }

  // The worker is gone, and what it held; a later query starts another.
  _stop(err) {
    this._worker?.terminate();
    this._worker = this._starting = null;
    this.started = false;
    this._images.clear();
    this._copies.clear();
    this._aliases.clear();
    for (const f of this._files.values()) f.lost = true;
    const pending = [...this._pending.values()];
    this._pending.clear();
    for (const p of pending) p.reject(err);
  }

  _send(msg, transfer = []) {
    if (!this._worker) return Promise.reject(new Error(this._closed ? CLOSED : "the DuckDB worker stopped"));
    const id = this._nextId++;
    return new Promise((resolve, reject) => {
      this._pending.set(id, { resolve, reject });
      this._worker.postMessage({ id, ...msg }, transfer);
    });
  }

  // Copy, then read what was copied: one query at a time.
  _next(f) {
    const p = this._queue.then(f);
    this._queue = p.catch(() => {});
    return p;
  }

  /** Run `sql` (its parameters bound). `refusal`: facetful's error, when it
   *  is why the query is here. Resolves to a result as facetful's worker
   *  gives one, with `engine`, `reason` and `copied`. */
  run(sql, { table, refusal } = {}) {
    return this._run(sql, { table, refusal }, { cmd: "query", sql }, ({ result }, { reason, copied, elapsedMs }) => {
      return { ...result, stats: null, elapsedMs, engine: "duckdb", ...(reason && { reason }), ...(copied && { copied }) };
    });
  }

  /** The answer of `sql` as JSON, in bytes: an array, or with `lines` an
   *  object a line. */
  exportJson(sql, { table, lines }) {
    return this._run(sql, { table }, { cmd: "exportJson", sql, lines }, ({ bytes }) => bytes);
  }

  /** Tables of facetful's as a .duckdb file, in bytes; those a query made
   *  have it as their comment. `tables`: [{ name, sql }]. */
  exportFile(tables) {
    return this._next(async () => {
      await this._ask({ reason: "a .duckdb file is DuckDB's to write" });
      for (const t of tables) await this._copy(`from "${t.name.replaceAll('"', '""')}"`);
      return (await this._send({ cmd: "exportFile", tables })).bytes;
    });
  }

  async _ask({ sql, reason, refusal }) {
    if (this._confirm && !this._starting && !(await this._confirm({ sql, reason, started: this.started }))) throw refusal ?? new Error("DuckDB was declined");
    await this.start();
  }

  _run(sql, { table, refusal }, command, done) {
    return this._next(async () => {
      const t0 = performance.now();
      const reason = refusal && refusal.message.split("\n")[0].replace(/^error: /, "");
      await this._ask({ sql, reason, refusal });
      try {
        const copied = await this._copy(sql, table);
        const answer = await this._send(command);
        return done(answer, { reason, copied, elapsedMs: performance.now() - t0 });
      } catch (e) {
        // the dialect is DuckDB's, so its message is the one to act on
        if (e.isQueryError && reason) e.message += `\n(facetful: ${reason})`;
        const lost = [...this._files].filter(([, f]) => f.lost).map(([name]) => name);
        if (e.isQueryError && lost.length) e.message += `\n(the DuckDB worker failed and was started again: open ${lost.join(", ")} again)`;
        throw e;
      }
    });
  }

  /** Have DuckDB read table `s` from its image; false when it cannot. */
  async _image(s) {
    if (this._images.get(s.key) === s.version) return true;
    if (this._copies.get(s.key)?.version === s.version) return false;
    const { image } = await this._db._call({ cmd: "image", serial: s.serial });
    this._images.delete(s.key);
    if (!image) return false;
    await this._send({ cmd: "openImage", name: s.name, source: image, options: { keep: this._keep } });
    this._images.set(s.key, s.version);
    this._copies.delete(s.key);
    return true;
  }

  async _copy(sql, table) {
    const { tables: names } = await this._send({ cmd: "tables", sql });
    if (!names.length) return null;
    const known = await this._db._call({ cmd: "schemas", names, table });
    let schemas = [...new Map(known.schemas.map((s) => [fold(s.name), { ...s, key: fold(s.name) }])).values()];
    for (const s of schemas) this._aliases[s.alias ? "add" : "delete"](s.key);
    if (!this._copyAll) {
      const parts = [];
      for (const s of schemas) if (!(await this._image(s))) parts.push(s);
      schemas = parts;
    }
    if (!schemas.length) return null;
    const { read } = await this._send({ cmd: "columns", sql, schemas });
    const copied = {};
    for (const s of schemas) {
      const held = this._copies.get(s.key);
      // the same table: with more columns (attach), or as it was
      const have = held?.serial === s.serial ? held.columns : new Set();
      const want = new Set([...have, ...(read[s.key] ?? [])]);
      // only its rows are counted: the smallest column stands for them
      if (!want.size) want.add(s.columns.reduce((a, b) => (b.bytes < a.bytes ? b : a)).name);
      if (want.size === have.size && held.version === s.version) continue;
      // in the table's own order, for a star
      const columns = s.columns.map((c) => c.name).filter((n) => want.has(n));
      const { result } = await this._db._call({ cmd: "exportColumns", serial: s.serial, columns });
      const buffers = result.columns.flatMap((c) => [c.validity, c.values, c.offsets, c.bytes, c.codes, c.dict?.offsets, c.dict?.bytes].filter(Boolean).map((v) => v.buffer));
      await this._send({ cmd: "createTable", name: s.name, rows: result.rowCount, columns: result.columns, schema: s.columns }, buffers);
      this._images.delete(s.key);
      this._copies.set(s.key, { serial: s.serial, version: s.version, columns: want });
      copied[s.name] = columns.filter((c) => !have.has(c));
    }
    return Object.keys(copied).length ? copied : null;
  }

  openFile(name, buffer) {
    return this._next(async () => {
      if (this._files.get(name)?.plain) throw new Error(`there is a file called '${name}' already`);
      await this.start();
      // a name that stood for the queried table may be one of the file's
      for (const key of this._aliases) {
        await this._send({ cmd: "dropTable", name: key });
        this._images.delete(key);
        this._copies.delete(key);
      }
      this._aliases.clear();
      let tables;
      try {
        ({ tables } = await this._send({ cmd: "openFile", name, buffer }, [buffer]));
      } catch (e) {
        // the one that was open under the name is closed by now
        if (this._files.delete(name)) await this._names();
        throw e;
      }
      this._files.set(name, { tables });
      // DuckDB knows only the tables of facetful's that it has read
      const { taken } = await this._names();
      for (const t of tables) if (taken.includes(t.name.toLowerCase())) t.error ??= `facetful has a table called ${t.name}`;
      return { name, tables };
    });
  }

  /** A CSV, Parquet or JSON file, for a query to read by its name. */
  addFile(name, buffer) {
    if (!/^[^/\0]+$/.test(name) || /^\.\.?$/.test(name)) throw new TypeError(`addFile: a name without "/", not ${JSON.stringify(name)}`);
    return this._next(async () => {
      if (this._files.has(name) && !this._files.get(name).plain) throw new Error(`a .duckdb file is open as '${name}'`);
      await this.start();
      await this._send({ cmd: "addFile", name, buffer }, [buffer]);
      // FROM 'name' is a name like any other, and no spelling of the queried table
      this._files.set(name, { tables: [{ name }], plain: true });
      await this._names();
    });
  }

  /** Facetful's table `name` was dropped. */
  forget(name) {
    return this._next(async () => {
      const key = fold(name);
      if (this._images.delete(key) | this._copies.delete(key)) await this._send({ cmd: "dropTable", name });
    });
  }

  /** Close a file `openFile` opened or `addFile` added; nothing when none is open as `name`. */
  closeFile(name) {
    return this._next(async () => {
      const file = this._files.get(name);
      if (!file) return;
      if (!file.lost) await this._send({ cmd: file.plain ? "removeFile" : "closeFile", name });
      this._files.delete(name);
      await this._names();
    });
  }

  // facetful must not take a name in a file for its own queried table
  _names() {
    return this._db._call({ cmd: "onlyDuckDB", names: [...this._files.values()].flatMap((f) => f.tables.map((t) => t.name)) });
  }

  /** What is there: the engine, the columns copied so far, its memory. */
  async status() {
    const copies = Object.fromEntries([...this._copies].map(([t, c]) => [t, [...c.columns]]));
    return { started: this.started, startMs: this.startMs, copies, images: [...this._images.keys()], files: [...this._files].filter(([, f]) => !f.lost).map(([name]) => name), wasmBytes: this.started ? (await this._send({ cmd: "memory" })).wasmBytes : 0 };
  }

  close() {
    this._closed = true;
    this._stop(new Error(CLOSED));
  }
}
