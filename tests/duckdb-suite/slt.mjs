// DuckDB's test files (sqllogictest), as the records the harness runs.
const INTEGRAL = ["tinyint", "smallint", "integer", "bigint", "hugeint", "utinyint", "usmallint", "uinteger", "ubigint", "uhugeint"];
const SETS = {
  "<integral>": INTEGRAL,
  "<signed>": INTEGRAL.slice(0, 5),
  "<unsigned>": INTEGRAL.slice(5),
  "<numeric>": [...INTEGRAL, "float", "double"],
  "<alltypes>": [...INTEGRAL, "float", "double", "bool", "interval", "varchar"],
};
// what the small build has, and conditions that hold here
const HAVE = /^(parquet|core_functions|skip_reload|notwindows|notmingw|notmusl|64bit|no_\w+|noforcestorage|vector_size|vacuum_rebuild_indexes|block_size|exact_vector_size)\b/;

export class Skip extends Error {}

/** Records of one file: { kind: "ok" | "error" | "maybe" | "query", sql,
 *  line, types, sort, label, expected } or { kind: "sleep", ms }. Throws Skip
 *  for a file that needs what is not here. */
export function parse(text) {
  const lines = text.split(/\r?\n/);
  const out = [];
  const block = (from, to, vars) => {
    const sub = (s) => vars.reduce((t, [k, v]) => t.replaceAll(`\${${k}}`, v), s);
    let i = from, skipping = false, conditional = false;
    while (i < to) {
      const line = lines[i];
      if (!line.trim() || line.startsWith("#")) { i++; continue; }
      const w = sub(line).trim().split(/\s+/);
      const at = i++;
      if (w[0] === "loop" || w[0] === "foreach" || w[0] === "concurrentloop" || w[0] === "concurrentforeach") {
        let depth = 1, end = i;
        while (end < to && depth) { if (/^(concurrent)?(loop|foreach)\b/.test(lines[end])) depth++; if (/^endloop/.test(lines[end])) depth--; end++; }
        let values;
        if (/loop$/.test(w[0])) values = Array.from({ length: Math.max(0, Math.min(+w[3] - +w[2], 40)) }, (_, k) => String(+w[2] + k));
        else {
          values = w.slice(2).flatMap((v) => (v.startsWith("!") ? [] : SETS[v.toLowerCase()] ?? [v]));
          if (values.some((v) => /^<.*>$/.test(v))) throw new Skip(`foreach ${w[2]}`);
        }
        if (!skipping) for (const v of values) block(i, end - 1, [...vars, ...(w[1].includes(",") ? w[1].split(",").map((n, k) => [n, v.split(",")[k] ?? v]) : [[w[1], v]])]);
        i = end;
      } else if (w[0] === "require") {
        if (!HAVE.test(w.slice(1).join(" ")) && !skipping) throw new Skip(`require ${w[1]}`);
      } else if (w[0] === "require-env" || w[0] === "load" || w[0] === "restart" || w[0] === "unzip") {
        if (w[0] === "load" && /memory|^$/.test(w[1] ?? "")) continue;
        throw new Skip(w[0]);
      } else if (w[0] === "mode") {
        if (w[1] === "skip") skipping = true;
        else if (w[1] === "unskip") skipping = false;
      } else if (w[0] === "sleep") {
        const ms = +w[1] * { second: 1000, millisecond: 1, microsecond: 1e-3, nanosecond: 1e-6 }[(w[2] ?? "").replace(/s$/, "")];
        if (!(ms >= 0)) throw new Error(`line ${at + 1}: ${line}`);
        if (!skipping) out.push({ kind: "sleep", ms: Math.ceil(ms), line: at + 1 });
      } else if (w[0] === "halt") {
        i = to;
      } else if (w[0] === "skipif" || w[0] === "onlyif") {
        conditional = true;
      } else if (w[0] === "statement" || w[0] === "query") {
        const sql = [];
        while (i < to && lines[i].trim() !== "" && lines[i] !== "----") sql.push(sub(lines[i++]));
        const expected = [];
        if (lines[i] === "----" && i < to) { i++; while (i < to && lines[i] !== "") expected.push(sub(lines[i++])); }
        const other = w[0] === "statement" ? w[2] : w.slice(3).find((x) => /^con\d/.test(x));
        if (!skipping && !conditional) {
          out.push({
            kind: w[0] === "query" ? "query" : w[1], sql: sql.join("\n").replace(/;\s*$/, ""), line: at + 1, connection: other,
            types: w[0] === "query" ? w[1] : undefined, sort: w.find((x) => x === "rowsort" || x === "valuesort" || x === "sort"), expected,
            label: w[0] === "query" ? w.slice(2).find((x) => !/^(no|row|value)?sort$/.test(x) && !/^con\d/.test(x)) : undefined,
          });
        }
        conditional = false;
      }
    }
  };
  block(0, lines.length, []);
  return out;
}
