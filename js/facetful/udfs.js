// Ready-made user-defined functions (design.sv d49/d51): things the browser
// does natively that would cost the wasm engine tens or hundreds of KB —
// JSON, the Intl tables (timezones, country names, number formats), Unicode
// normalization, URL parsing — plus the temporal long tail over Date.UTC.
//
// Registered by default by Facetful.open() and the `facetful` command
// (`open({ udfs: false })` opts out). The list is exported for callers that
// drive core.js directly or want a subset.
//
// Each entry is { name, signature, fn }. Functions are self-contained (they run
// in the worker from their source), vectorized where it pays, per-row where it
// reads better. Dates are days since 1970-01-01, timestamps ms since the epoch.

const DAY = 86400000;

/** An argument's value in row `i`. */
const at = (lane, i) => lane.values[lane.broadcast ? 0 : i];

/** An argument that is one value for every row: a literal. */
const literal = (lane) => {
  if (!lane.broadcast && lane.values.some((v) => v !== lane.values[0])) throw new Error("takes a literal here, not a column");
  return lane.values[0];
};

const patterns = new Map();
/** A pattern of DuckDB's (RE2 syntax) and its options, as a RegExp. */
function duckRegExp(pattern, options, global = false) {
  const key = `${options}\0${global}\0${pattern}`;
  let re = patterns.get(key);
  if (re) return re;
  const pass = (what) => { throw Object.assign(new Error(`${what} in the pattern '${pattern}' is not supported`), { unsupported: true }); };
  let flags = "u";
  let dot = "[^\\n]";
  for (const o of options) {
    if (o === "i") flags = flags.replace("i", "") + "i";
    else if (o === "c") flags = flags.replace("i", ""); // of the two the last holds
    else if (o === "s") dot = "[^]";
    else if (o === "g" && global) flags += "g";
    else pass(`the option '${o}'`);
  }
  let out = "";
  let inClass = false;
  for (let i = 0; i < pattern.length; i++) {
    const c = pattern[i];
    if (c === "\\") {
      const e = pattern[++i];
      if (e === "x" && pattern[i + 1] === "{") out += "\\u"; // \x{1F986}
      else if (e === "s") out += inClass ? "\\t\\n\\f\\r " : "[\\t\\n\\f\\r ]"; // RE2's are ASCII
      else if (e === "S" && !inClass) out += "[^\\t\\n\\f\\r ]";
      else if (e === undefined || /[SpPAzQECaGkuc1-9]/.test(e)) pass(`\\${e ?? ""}`);
      else if (/[a-zA-Z0-9]/.test(e)) out += c + e;
      else out += /[\^$\\.*+?()[\]{}|/-]/.test(e) && (e !== "-" || inClass) ? c + e : e;
    } else if (inClass) {
      if (c === "[" && pattern[i + 1] === ":") pass("[:");
      if (c === "]") inClass = false;
      out += c === "[" ? "\\[" : c;
    } else if (c === "[") {
      inClass = true;
      out += c;
      if (pattern[i + 1] === "^") out += pattern[++i];
      if (pattern[i + 1] === "]") { out += "\\]"; i++; } // the first ] is itself
    } else if (c === ".") out += dot;
    else if (c === "(" && pattern[i + 1] === "?" && pattern[i + 2] !== ":") pass("(?");
    else out += c;
  }
  try { re = new RegExp(out, flags); } catch { pass("something"); }
  if (patterns.size > 500) patterns.clear();
  patterns.set(key, re);
  return re;
}

const jsonPaths = new Map();
/** The keys and indexes of a JSON path; what else DuckDB's may hold is left to it. */
function jsonPath(path) {
  let keys = jsonPaths.get(path);
  if (!keys) {
    if (!/^(\$(\.[\w-]+|\[\d+\])*|[\p{L}_][\p{L}\p{N}_]*)$/u.test(path)) throw Object.assign(new Error(`the JSON path '${path}' is not supported`), { unsupported: true });
    keys = path[0] === "$" ? [...path.matchAll(/\.([\w-]+)|\[(\d+)\]/g)].map((m) => m[1] ?? Number(m[2])) : [path];
    jsonPaths.set(path, keys);
  }
  return keys;
}
/** What is at `keys` in the JSON `text`; undefined when nothing is. A number, or
 *  what may hold one, only if it is written as JavaScript writes it: DuckDB
 *  keeps 1.50 and 3.0 as they are, and JSON.parse does not. */
function jsonAt(text, keys) {
  let v;
  try { v = JSON.parse(text); } catch { throw new Error("malformed JSON"); }
  const all = v;
  for (const k of keys) {
    const there = v !== null && typeof v === "object" && Array.isArray(v) === (typeof k === "number") && Object.hasOwn(v, k);
    if (!there) return undefined;
    v = v[k];
  }
  if (v !== null && (typeof v === "object" || (typeof v === "number" && keys.length)) && JSON.stringify(all) !== text && JSON.stringify(all) !== text.replace(/("(?:[^"\\]|\\.)*")|\s+/g, "$1")) {
    throw Object.assign(new Error("JSON with numbers, keys or escapes written otherwise than JavaScript writes them is not supported"), { unsupported: true });
  }
  return v;
}

export const udfs = [
  // --- regular expressions ---------------------------------------------------
  // regexp(s, pattern[, flags]) -> bool, the browser's RegExp (JIT-compiled, cached per
  // pattern); the native CLI answers the same SQL through the `regex` crate
  {
    name: "regexp",
    signature: { params: ["text", "text", "text"], returns: "bool", optional: 1 },
    fn: (() => {
      const cache = new Map();
      return (args, len, out) => {
        const [s, p, f] = args;
        for (let i = 0; i < len; i++) {
          const flags = f ? at(f, i) : "";
          const key = at(p, i) + "\u0000" + flags;
          let re = cache.get(key);
          if (!re) cache.set(key, (re = new RegExp(at(p, i), flags)));
          re.lastIndex = 0;
          out.values[i] = re.test(at(s, i)) ? 1 : 0;
        }
      };
    })(),
  },
  // DuckDB's own three. Patterns are RE2's there: `duckRegExp` writes one for
  // the browser, or throws an error marked `unsupported` (the query is then
  // passed on) where the two would read it differently.
  {
    name: "regexp_matches",
    signature: { params: ["text", "text", "text"], returns: "bool", optional: 1 },
    fn: (args, len, out) => {
      const [s, p, f] = args;
      for (let i = 0; i < len; i++) out.values[i] = duckRegExp(at(p, i), f ? at(f, i) : "").test(at(s, i)) ? 1 : 0;
    },
  },
  // regexp_extract(s, pattern[, group]) -> text: the match, or a group by
  // number; '' when nothing matches
  {
    name: "regexp_extract",
    signature: { params: ["text", "text", "int"], returns: "text", optional: 1 },
    fn: (args, len, out) => {
      const [s, p, g] = args;
      for (let i = 0; i < len; i++) out.values[i] = duckRegExp(at(p, i), "").exec(at(s, i))?.[g ? at(g, i) : 0] ?? "";
    },
  },
  // regexp_replace(s, pattern, replacement[, flags]) -> text: the first match, or
  // with the flag 'g' every one, replaced; \\1 refers to a group
  {
    name: "regexp_replace",
    signature: { params: ["text", "text", "text", "text"], returns: "text", optional: 1 },
    fn: (args, len, out) => {
      const [s, p, r, f] = args;
      for (let i = 0; i < len; i++) {
        const repl = at(r, i);
        // (RE2 stops at such a one, with what it had until there)
        if (/\\([^\d\\]|$)/.test(repl.replaceAll("\\\\", ""))) throw Object.assign(new Error(`the replacement '${repl}' is not supported`), { unsupported: true });
        const refs = [...repl.replaceAll("\\\\", "").matchAll(/\\(\d)/g)].map((m) => +m[1]);
        let end = -1; // of the last match: RE2 takes no empty one right after it
        out.values[i] = at(s, i).replace(duckRegExp(at(p, i), f ? at(f, i) : "", true), (m, ...rest) => {
          const start = rest.at(-2), groups = rest.slice(0, -2); // then the whole text
          if (refs.some((k) => k > groups.length)) return m; // no such group: nothing is replaced
          if (m === "" && start === end) return "";
          end = start + m.length;
          return repl.replace(/\\(\d|\\)/g, (_, d) => (d === "\\" ? d : d === "0" ? m : (groups[d - 1] ?? "")));
        });
      }
    },
  },
  // --- JSON ---------------------------------------------------------------
  // json_extract_string(doc, '$.a.b[0]') -> text (numbers/bools stringified, null for missing)
  {
    name: "json_extract_string",
    signature: { params: ["text", "text"], returns: "text" },
    fn: (args, len, out) => {
      const [doc, path] = args;
      for (let i = 0; i < len; i++) {
        const v = jsonAt(at(doc, i), jsonPath(at(path, i)));
        out.values[i] = v == null ? null : typeof v === "object" ? JSON.stringify(v) : String(v);
      }
    },
  },
  // json_type(x[, path]) -> text, DuckDB's: 'NULL' 'BOOLEAN' 'UBIGINT' 'BIGINT' (below 0)
  // 'DOUBLE' 'VARCHAR' 'ARRAY' 'OBJECT'; NULL where the path is not there. Malformed JSON is
  // an error.
  {
    name: "json_type",
    signature: { params: ["any", "text"], returns: "text", optional: 1 },
    fn: (() => {
      const whole = (v) => (v < 0 ? "BIGINT" : "UBIGINT");
      const typeOf = (v, raw) =>
        v === null ? "NULL"
        : typeof v === "boolean" ? "BOOLEAN"
        : Array.isArray(v) ? "ARRAY"
        : typeof v === "object" ? "OBJECT"
        : typeof v === "string" ? "VARCHAR"
        : /^\s*-?\d+\s*$/.test(raw) ? whole(v)
        : "DOUBLE";
      return (args, len, out) => {
        const [x, path] = args;
        const keys = path ? jsonPath(literal(path)) : [];
        for (let i = 0; i < len; i++) {
          const j = x.broadcast ? 0 : i;
          if (x.valid && !((x.valid[j >> 3] >> (j & 7)) & 1)) { out.values[i] = null; continue; }
          const s = x.values[j];
          if (x.kind === "int" || x.kind === "bool" || x.kind === "float") {
            out.values[i] = keys.length ? null : x.kind === "float" ? "DOUBLE" : x.kind === "bool" ? "BOOLEAN" : whole(s);
            continue;
          }
          if (x.kind !== "text") throw new Error("malformed JSON");
          const v = jsonAt(s, keys);
          out.values[i] = v === undefined ? null : typeOf(v, keys.length ? String(v) : s);
        }
      };
    })(),
  },
  // --- time zones and the temporal long tail -------------------------------
  // to_tz(ts, 'America/New_York') -> text "YYYY-MM-DD HH:MM:SS" in that zone (Intl's IANA tables)
  {
    name: "to_tz",
    signature: { params: ["timestamp", "text"], returns: "text" },
    fn: (() => {
      const fmts = new Map();
      return (args, len, out) => {
        const [ts, tz] = args;
        const zone = literal(tz);
        let f = fmts.get(zone);
        if (!f) fmts.set(zone, (f = new Intl.DateTimeFormat("sv-SE", { timeZone: zone, year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", second: "2-digit", hour12: false })));
        for (let i = 0; i < len; i++) out.values[i] = f.format(at(ts, i));
      };
    })(),
  },
  // date_add(d, n, 'month') -> date; units: day week month year (month arithmetic clamps to the month's end)
  {
    name: "date_add",
    signature: { params: ["date", "int", "text"], returns: "date", perRow: true },
    fn: (d, n, unit) => {
      const t = new Date(d * DAY);
      switch (unit) {
        case "day": return d + n;
        case "week": return d + 7 * n;
        case "month": case "year": {
          const months = unit === "year" ? 12 * n : n;
          const y = t.getUTCFullYear(), m = t.getUTCMonth() + months, day = t.getUTCDate();
          const last = new Date(Date.UTC(y, m + 1, 0)).getUTCDate();
          return Date.UTC(y, m, Math.min(day, last)) / DAY;
        }
        default: throw new Error(`date_add: unknown unit '${unit}'`);
      }
    },
  },
  // --- Intl tables -----------------------------------------------------------
  // country_name('DE') -> 'Germany' (ISO 3166 alpha-2; optional locale second arg)
  {
    name: "country_name",
    signature: { params: ["text", "text"], returns: "text", optional: 1 },
    fn: (() => {
      const names = new Map();
      return (args, len, out) => {
        const locale = args.length > 1 ? literal(args[1]) : "en";
        let dn = names.get(locale);
        if (!dn) names.set(locale, (dn = new Intl.DisplayNames([locale], { type: "region" })));
        for (let i = 0; i < len; i++) {
          const code = at(args[0], i).toUpperCase();
          try { out.values[i] = /^[A-Z]{2}$/.test(code) ? dn.of(code) : null; } catch { out.values[i] = null; }
        }
      };
    })(),
  },
  // format_number(x, 'en-US') -> '1,234,567.9' ; compact form via 'en-US:compact' -> '1.2M'
  {
    name: "format_number",
    signature: { params: ["float", "text"], returns: "text" },
    fn: (() => {
      const fmts = new Map();
      return (args, len, out) => {
        const spec = literal(args[1]);
        let f = fmts.get(spec);
        if (!f) {
          const [locale, style] = spec.split(":");
          fmts.set(spec, (f = new Intl.NumberFormat(locale, style === "compact" ? { notation: "compact", maximumFractionDigits: 1 } : { maximumFractionDigits: 1 })));
        }
        for (let i = 0; i < len; i++) out.values[i] = f.format(at(args[0], i));
      };
    })(),
  },
  // --- Unicode and URLs -------------------------------------------------------
  // unaccent('Zürich') -> 'Zurich' : NFD then strip combining marks (\p{M} — the regex class wasm can't afford)
  { name: "unaccent", signature: { params: ["text"], returns: "text" }, fn: (args, len, out) => { for (let i = 0; i < len; i++) out.values[i] = at(args[0], i).normalize("NFD").replace(/\p{M}+/gu, ""); } },
  // url_host('https://www.eia.gov/x?y') -> 'www.eia.gov' (null when not a URL)
  { name: "url_host", signature: { params: ["text"], returns: "text", perRow: true }, fn: (s) => { try { return new URL(s).hostname; } catch { return null; } } },
  // --- geography ---------------------------------------------------------------
  // geo_distance(lat1, lon1, lat2, lon2) -> metres: haversine on the 6,371,008.8 m mean-radius
  // sphere (within ~0.5% of the ellipsoid). Fused on purpose: V8's inline Math beats libm in
  // wasm, and one call per lane beats trig composed in SQL (spikes/geo-bench)
  {
    name: "geo_distance",
    signature: { params: ["float", "float", "float", "float"], returns: "float" },
    fn: (args, len, out) => {
      const K = Math.PI / 180, D = 2 * 6371008.8;
      const o = out.values;
      const [la, lo, la2, lo2] = args;
      if (!la.broadcast && !lo.broadcast && la2.broadcast && lo2.broadcast) {
        // column points vs one fixed point (the search-radius shape): its trig hoists
        const lat = la.values, lon = lo.values, lon0 = literal(lo2);
        const p2 = literal(la2) * K, cp2 = Math.cos(p2);
        for (let i = 0; i < len; i++) {
          const p1 = lat[i] * K;
          const dp = Math.sin((p2 - p1) * 0.5), dl = Math.sin((lon0 - lon[i]) * K * 0.5);
          o[i] = D * Math.asin(Math.min(1, Math.sqrt(dp * dp + Math.cos(p1) * cp2 * dl * dl)));
        }
        return;
      }
      const at = (a, i) => a.values[a.broadcast ? 0 : i];
      for (let i = 0; i < len; i++) {
        const p1 = at(la, i) * K, p2 = at(la2, i) * K;
        const dp = Math.sin((p2 - p1) * 0.5), dl = Math.sin((at(lo2, i) - at(lo, i)) * K * 0.5);
        o[i] = D * Math.asin(Math.min(1, Math.sqrt(dp * dp + Math.cos(p1) * Math.cos(p2) * dl * dl)));
      }
    },
  },
];

export default udfs;
