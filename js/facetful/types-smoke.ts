// Compiled, not run, against the installed package (scripts/package-smoke.mjs):
// what a page in TypeScript writes must pass, and what is wrong must not.
import { Facetful, type DuckDBOptions, type DuckDBTable, type DuckDBTier, type QueryError, type Result } from "facetful";
import { udfs } from "facetful/udfs";

export async function facets(): Promise<number> {
  const db = await Facetful.open({ build: "auto", prefetch: ["general"], strictTables: true });
  const { rows } = await db.loadUrl("t", new URL("https://example.org/t.facetful"), { persist: "t.facetful" });
  const one: Result = await db.query("select count(*) as n from t where a = :a", { params: { a: 1 }, dictText: "all" });
  const many: Result[] = await db.query(["select 1", "select 2"], { table: "t" });
  for (const row of one.rows()) { const n: number | string | boolean | null = row.n; void n; }
  const page = await (await db.prepare("select * from t")).page(0, 100);
  await db.registerFunction("twice", { params: ["float"], returns: "float", perRow: true }, (x) => (x as number) * 2);
  await db.registerFunction("half", { params: ["float"], returns: "float" }, ([x], len, out) => {
    for (let i = 0; i < len; i++) out.values[i] = (x!.values[x!.broadcast ? 0 : i] as number) / 2;
  });
  void udfs;
  return rows + many.length + page.rowCount;
}

export async function duckdb(file: ArrayBuffer): Promise<void> {
  Facetful.start({ duckdb: true });
  Facetful.start({ duckdb: "/duckdb/worker.js" });
  Facetful.start({ duckdb: new URL("https://example.org/worker.js") });
  Facetful.start({ duckdb: () => new Worker("/w.js", { type: "module" }) });
  const options: DuckDBOptions = {
    worker: true, wasmUrl: "/duckdb.wasm", copy: false, keep: 1 << 20, preload: true,
    confirm: ({ sql, reason, started }) => started || (sql.length > 0 && reason !== undefined),
  };
  const db = Facetful.start({ duckdb: options });

  const r = await db.query("select any_value(a) from t", { engine: "duckdb" });
  const which: "facetful" | "duckdb" = r.engine;
  const why: string | undefined = r.reason;
  const copied: string[] | undefined = r.copied?.t;
  const groups: number | undefined = r.stats?.scannedGroups;
  const types: (string | undefined)[] = r.columns.map((c) => c.type);
  void [which, why, copied, groups, types];

  const tier: DuckDBTier | null = await db.duckdb();
  await tier?.start();
  const status = await tier?.status();
  const bytes: number | undefined = status?.wasmBytes;
  void bytes;
  const opened: { name: string; tables: DuckDBTable[] } = await db.openDuckDB("reg", file);
  const problem: string | undefined = opened.tables[0]?.error;
  void problem;
  await tier?.closeFile("reg");
  const made = await db.materialize("own", "from owners", { params: [1, "two", null, new Date()] });
  if (made.engine === "duckdb") return;
  await db.addFile("sales.csv", file);
  const source: string | undefined = (await db.tables())[0]?.sql;
  const files: Blob[] = [await db.export("from own"), await db.export("from own", { format: "ndjson", params: [1] }), await db.exportDuckDB({ tables: ["own"] })];
  void [source, files];
  // @ts-expect-error not a format
  await db.export("from own", { format: "xlsx" });
  try {
    await db.query("select 1");
  } catch (e) {
    if ((e as QueryError).unsupported) return;
  }

  // @ts-expect-error there is no such engine
  await db.query("select 1", { engine: "sqlite" });
  // @ts-expect-error nor such an option
  Facetful.start({ duckdb: { preloads: true } });
  // @ts-expect-error the tier is null without the option
  (await db.duckdb()).start();
  // @ts-expect-error DuckDB gives no stats
  r.stats.scannedGroups;
}
