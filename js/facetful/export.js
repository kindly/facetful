// Query results as files. index.js imports this the first time a page
// exports something.

const INFINITE = 9.2233720368547e15; // DuckDB's infinity, in ms
const LINES = 20_000; // joined at a time, so no one string holds it all

const quoted = (s) => (s === "" || /[",\r\n]/.test(s) ? `"${s.replaceAll('"', '""')}"` : s);

/** A result as CSV, in a Blob: a header, "," between, a line feed after each
 *  row. NULL is nothing at all and empty text is "", as DuckDB has them. */
export function csv(result) {
  const columns = result.columns.map(({ name, kind, inexact }) => {
    if (inexact) throw new Error(`column '${name}' has whole numbers past 2^53, which were rounded: cast it to text in the query to export them exactly`);
    const values = result.column(name), raw = result.columnRaw(name).values;
    if (kind === "text") return (i) => (values[i] === null ? "" : quoted(values[i]));
    if (kind === "timestamp") {
      // with its milliseconds, which the text of a cell leaves out
      return (i) => {
        if (values[i] === null) return "";
        const ms = Math.abs(raw[i]) < INFINITE ? ((raw[i] % 1000) + 1000) % 1000 : 0;
        return ms ? `${values[i]}.${String(ms).padStart(3, "0")}` : values[i];
      };
    }
    return (i) => (values[i] === null ? "" : String(values[i]));
  });
  const parts = [`${result.columns.map((c) => quoted(c.name)).join(",")}\n`];
  for (let from = 0; from < result.rowCount; from += LINES) {
    let text = "";
    for (let i = from; i < Math.min(from + LINES, result.rowCount); i++) text += `${columns.map((cell) => cell(i)).join(",")}\n`;
    parts.push(text);
  }
  return new Blob(parts, { type: "text/csv" });
}
