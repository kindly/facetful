// DuckDB, for the queries facetful passes on: a worker of its own, started
// the first time one comes. It holds copies of the columns those queries
// read (js/facetful sends them; nothing is downloaded again) and .duckdb
// files opened as they are.
//
//   { id, cmd, … } in, { id, ok | error, … } out, like facetful's worker.
import createDuckDB from "./duckdb.mjs";

const STEP = 8; // u32 words per column: struct In in duckdb-small/bridge.cpp
const KIND = { int: 1, float: 2, bool: 3, text: 4, date: 5, timestamp: 6 };
const KINDS = Object.keys(KIND);
const TYPES = { int: "BIGINT", float: "DOUBLE", bool: "BOOLEAN", text: "VARCHAR", date: "DATE", timestamp: "TIMESTAMP" };
const quote = (name) => `"${String(name).replaceAll('"', '""')}"`;

const declare = (c) => `${quote(c.name)} ${TYPES[c.kind]}`;
const NOT_COPIED = "facetful: not copied:";

export class DuckDBError extends Error {}

/** The binding, away from the worker so that Node can drive it too. */
export class DuckDB {
  static async start(options) {
    return new DuckDB(await createDuckDB(options));
  }

  constructor(m) {
    this.m = m;
    this.files = new Map(); // attached name -> its tables
    this.views = new Set(); // the names of their tables on their own
    this.shapes = new Map(); // table -> the version of its empty twin
  }

  _text(p) {
    return this.m.UTF8ToString(p);
  }

  _call(f, sql) {
    const p = this.m.stringToNewUTF8(sql);
    try {
      if (f(p)) throw new DuckDBError(this._text(this.m._fd_text()));
    } finally {
      this.m._free(p);
    }
  }

  exec(sql) {
    this._call((p) => this.m._fd_exec(p), sql);
  }

  /** The names of the tables a query reads (its CTEs are not). */
  tables(sql) {
    this._call((p) => this.m._fd_tables(p), sql);
    return this._text(this.m._fd_text()).split("\n").filter(Boolean);
  }

  /** Which columns a query reads: { table: [column, …] } over `schemas`
   *  ([{ name, version, columns: [{ name, kind }] }]). DuckDB plans it over
   *  empty tables of those shapes, so the names, stars, USING and all are
   *  resolved by what will run it. */
  columns(sql, schemas) {
    for (const s of schemas) {
      if (this.shapes.get(s.name) === s.version) continue;
      this.exec("create schema if not exists shadow");
      this.exec(`create or replace table shadow.${quote(s.name)} (${s.columns.map(declare).join(", ")})`);
      this.shapes.set(s.name, s.version);
    }
    if (!schemas.length) return {};
    this.exec("set search_path = 'shadow,main'");
    try {
      this._call((p) => this.m._fd_columns(p), sql);
    } catch (e) {
      // PIVOT is several statements inside, which have no one plan
      if (!/single statement/.test(e.message)) throw e;
      return Object.fromEntries(schemas.map((s) => [s.name, s.columns.map((c) => c.name)]));
    } finally {
      this.exec("set search_path = 'main'");
    }
    const read = {};
    for (const line of this._text(this.m._fd_text()).split("\n")) {
      const [table, column] = line.split("\t");
      if (!table) continue;
      const cols = (read[table] ??= []);
      if (column && !cols.includes(column)) cols.push(column);
    }
    return read;
  }

  _put(view) {
    const p = this.m._malloc(Math.max(view.byteLength, 1));
    if (!p) throw new DuckDBError("DuckDB is out of memory");
    this.m.HEAPU8.set(new Uint8Array(view.buffer, view.byteOffset, view.byteLength), p);
    return p;
  }

  /** Table `name` holding these columns ({ name, kind, … } as in a facetful
   *  result), in place of any it had. `schema` is all it has in facetful:
   *  the others are there by name, take no room, and fail a query that
   *  reads one after all rather than give it NULLs. */
  createTable(name, rows, columns, schema = columns) {
    const given = new Set(columns.map((c) => c.name));
    this._dropView(name);
    const text = (s) => `'${s.replaceAll("'", "''")}'`;
    this.exec(`create or replace table ${quote(name)} (${schema
      .map((c) => (given.has(c.name) ? declare(c) : `${declare(c)} generated always as (cast(if(getvariable('facetful_copying'), null, error(${text(`${NOT_COPIED} ${c.name}`)})) as ${TYPES[c.kind]})) virtual`))
      .join(", ")})`);
    const held = [];
    const put = (view) => (held.push(this._put(view)), held.at(-1));
    try {
      const words = new Uint32Array(columns.length * STEP);
      columns.forEach((c, i) => {
        const text = c.kind === "text" ? (c.dict ?? c) : null;
        words.set([
          KIND[c.kind],
          text ? 0 : put(c.values),
          put(c.validity),
          text ? put(text.offsets) : 0,
          text ? put(text.bytes) : 0,
          c.codes ? put(c.codes) : 0,
          c.codes?.BYTES_PER_ELEMENT ?? 0,
          c.codes ? c.dict.offsets.length - 1 : 0,
        ], i * STEP);
      });
      const desc = put(words);
      // DuckDB works the others out once, on the way in
      this.exec("set variable facetful_copying = true");
      this._call((p) => this.m._fd_append(p, rows, columns.length, desc), name);
    } finally {
      this.exec("reset variable facetful_copying");
      for (const p of held) this.m._free(p);
    }
  }

  /** One read-only statement: { columns, rowCount }, laid out as facetful's. */
  query(sql) {
    const { m } = this;
    this._call((p) => m._fd_query(p), sql);
    try {
      const rowCount = m._fd_rows() >>> 0;
      const copy = (Type, p, n) => {
        const at = p >>> 0;
        return new Type(m.HEAPU8.slice(at, at + n * Type.BYTES_PER_ELEMENT).buffer);
      };
      const columns = [];
      for (let c = 0; c < m._fd_cols(); c++) {
        const kind = KINDS[m._fd_col_kind(c) - 1];
        const col = { name: this._text(m._fd_col_name(c)), kind, type: this._text(m._fd_col_type(c)) };
        col.validity = copy(Uint8Array, m._fd_col_validity(c), Math.ceil(rowCount / 8));
        if (kind === "text") {
          col.offsets = copy(Uint32Array, m._fd_col_offsets(c), rowCount + 1);
          col.bytes = copy(Uint8Array, m._fd_col_bytes(c), m._fd_col_bytes_len(c) >>> 0);
        } else {
          col.values = copy(kind === "bool" ? Uint8Array : Float64Array, m._fd_col_values(c), rowCount);
        }
        // whole numbers past 2^53 (a HUGEINT sum) are rounded: say so
        if (m._fd_col_inexact(c)) col.inexact = true;
        columns.push(col);
      }
      return { columns, rowCount };
    } finally {
      m._fd_free();
    }
  }

  /** A .duckdb file as catalog `name`, and its tables by their own names
   *  too. Returns [{ name, columns }]. */
  openFile(name, bytes) {
    const path = `/${encodeURIComponent(name)}.duckdb`;
    if (this.files.has(name)) this.closeFile(name);
    this.m.FS.writeFile(path, bytes);
    this.exec(`attach '${path.replaceAll("'", "''")}' as ${quote(name)} (read_only)`);
    const r = this.query(
      `select schema_name, table_name, string_agg(column_name, chr(10) order by column_index) from duckdb_columns() where database_name = '${name.replaceAll("'", "''")}' and not internal group by all order by all`,
    );
    const dec = new TextDecoder();
    const cell = (c, i) => dec.decode(r.columns[c].bytes.subarray(r.columns[c].offsets[i], r.columns[c].offsets[i + 1]));
    const tables = Array.from({ length: r.rowCount }, (_, i) => ({ schema: cell(0, i), name: cell(1, i), columns: cell(2, i).split("\n") }));
    for (const t of tables) {
      try {
        this.exec(`create or replace view ${quote(t.name)} as select * from ${quote(name)}.${quote(t.schema)}.${quote(t.name)}`);
        this.views.add(t.name);
      } catch (e) {
        // facetful has a table of that name, which stays what it means; or
        // it is a view that does not work here. By its full name it is still
        // there, with DuckDB's own error for the second.
        if (!(e instanceof DuckDBError)) throw e;
        t.error = e.message;
      }
    }
    this.files.set(name, tables);
    return tables;
  }

  _dropView(name) {
    if (this.views.delete(name)) this.exec(`drop view ${quote(name)}`);
  }

  closeFile(name) {
    for (const t of this.files.get(name) ?? []) this._dropView(t.name);
    this.exec(`detach ${quote(name)}`);
    this.m.FS.unlink(`/${encodeURIComponent(name)}.duckdb`);
    this.files.delete(name);
  }
}

if (typeof WorkerGlobalScope !== "undefined" && self instanceof WorkerGlobalScope) {
  const t0 = performance.now();
  let started;
  const start = (wasmUrl) =>
    (started ??= DuckDB.start(wasmUrl ? { locateFile: () => wasmUrl } : {}).then((db) => {
      db.startMs = performance.now() - t0;
      return db;
    }));
  // one at a time, in the order they came
  let last = Promise.resolve();
  self.onmessage = ({ data }) => {
    last = last.then(async () => {
      const { id, cmd } = data;
      try {
        const db = await start(data.wasmUrl);
        const t = performance.now();
        let out = {};
        const transfer = [];
        if (cmd === "init") out = { startMs: db.startMs };
        else if (cmd === "tables") out = { tables: db.tables(data.sql) };
        else if (cmd === "columns") out = { read: db.columns(data.sql, data.schemas) };
        else if (cmd === "createTable") db.createTable(data.name, data.rows, data.columns, data.schema);
        else if (cmd === "openFile") out = { tables: db.openFile(data.name, new Uint8Array(data.buffer)) };
        else if (cmd === "closeFile") db.closeFile(data.name);
        else if (cmd === "memory") out = { wasmBytes: db.m.HEAPU8.byteLength };
        else if (cmd === "query") {
          out = { result: db.query(data.sql) };
          for (const c of out.result.columns) for (const v of [c.validity, c.values, c.offsets, c.bytes]) if (v) transfer.push(v.buffer);
        } else throw new Error(`unknown command '${cmd}'`);
        postMessage({ id, ok: true, elapsedMs: performance.now() - t, ...out }, transfer);
      } catch (e) {
        postMessage({ id, error: String(e?.message ?? e), isQueryError: e instanceof DuckDBError });
      }
    });
  };
}
