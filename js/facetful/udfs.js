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
        const [s, p] = args;
        const key = p.values[0] + "\u0000" + (args[2] ? args[2].values[0] : "");
        let re = cache.get(key);
        if (!re) cache.set(key, (re = new RegExp(p.values[0], args[2] ? args[2].values[0] : "")));
        for (let i = 0; i < len; i++) out.values[i] = re.test(s.values[i]) ? 1 : 0;
      };
    })(),
  },
  // regexp_extract(s, pattern[, group]) -> text: the match, or group n (number) / a
  // named group (text); NULL when nothing matches
  {
    name: "regexp_extract",
    signature: { params: ["text", "text", "any"], returns: "text", optional: 1 },
    fn: (() => {
      const cache = new Map();
      return (args, len, out) => {
        const [s, p] = args;
        const pat = p.values[0];
        let re = cache.get(pat);
        if (!re) cache.set(pat, (re = new RegExp(pat, "u")));
        const g = args[2] ? args[2].values[0] : 0;
        for (let i = 0; i < len; i++) {
          const m = re.exec(s.values[i]);
          if (!m) { out.values[i] = null; continue; }
          const v = typeof g === "number" ? m[g] : m.groups ? m.groups[g] : undefined;
          out.values[i] = v === undefined ? null : v;
        }
      };
    })(),
  },
  // regexp_replace(s, pattern, replacement[, flags]) -> text: every match replaced;
  // $1 and $<name> refer to groups (the native CLI accepts the same spelling)
  {
    name: "regexp_replace",
    signature: { params: ["text", "text", "text", "text"], returns: "text", optional: 1 },
    fn: (() => {
      const cache = new Map();
      return (args, len, out) => {
        const [s, p, r] = args;
        const flags = args[3] ? args[3].values[0] : "";
        const key = p.values[0] + "\u0000" + flags;
        let re = cache.get(key);
        if (!re) cache.set(key, (re = new RegExp(p.values[0], flags.includes("g") ? flags : flags + "g")));
        const repl = r.values[0];
        for (let i = 0; i < len; i++) out.values[i] = s.values[i].replace(re, repl);
      };
    })(),
  },
  // --- JSON ---------------------------------------------------------------
  // json_extract(doc, '$.a.b[0]') -> text (numbers/bools stringified, null for missing)
  {
    name: "json_extract",
    signature: { params: ["text", "text"], returns: "text" },
    fn: (() => {
      const paths = new Map();
      const parsePath = (p) => {
        let keys = paths.get(p);
        if (!keys) {
          keys = [];
          for (const m of p.replace(/^\$\.?/, "").matchAll(/([^.[\]]+)|\[(\d+)\]/g)) keys.push(m[2] !== undefined ? Number(m[2]) : m[1]);
          paths.set(p, keys);
        }
        return keys;
      };
      return (args, len, out) => {
        const [doc, path] = args;
        const keys = parsePath(path.values[0]);
        for (let i = 0; i < len; i++) {
          let v;
          try { v = JSON.parse(doc.values[i]); } catch { out.values[i] = null; continue; }
          for (const k of keys) { if (v == null) break; v = v[k]; }
          out.values[i] = v == null ? null : typeof v === "object" ? JSON.stringify(v) : String(v);
        }
      };
    })(),
  },
  // json_type(x[, path]) -> text, SQLite's: 'null' 'true' 'false' 'integer' 'real' 'text'
  // 'array' 'object'; NULL where the path is not there. Malformed JSON is an error, as in
  // SQLite (a date is text there, so it is malformed too). A nested number is 'integer'
  // when it is whole: JSON.parse does not keep '1.0' apart from '1'.
  {
    name: "json_type",
    signature: { params: ["any", "text"], returns: "text", optional: 1 },
    fn: (() => {
      const paths = new Map();
      const parsePath = (p) => {
        let keys = paths.get(p);
        if (!keys) {
          if (!/^\$/.test(p)) throw new Error(`bad JSON path: ${p}`);
          keys = [];
          for (const m of p.replace(/^\$\.?/, "").matchAll(/([^.[\]]+)|\[(\d+)\]/g)) keys.push(m[2] !== undefined ? Number(m[2]) : m[1]);
          paths.set(p, keys);
        }
        return keys;
      };
      const typeOf = (v, raw) =>
        v === null ? "null"
        : v === true ? "true"
        : v === false ? "false"
        : Array.isArray(v) ? "array"
        : typeof v === "object" ? "object"
        : typeof v === "string" ? "text"
        : (raw !== undefined ? /^\s*-?\d+\s*$/.test(raw) : Number.isInteger(v)) ? "integer"
        : "real";
      return (args, len, out) => {
        const [x, path] = args;
        const keys = path ? parsePath(path.values[0]) : [];
        for (let i = 0; i < len; i++) {
          const j = x.broadcast ? 0 : i;
          if (x.valid && !((x.valid[j >> 3] >> (j & 7)) & 1)) { out.values[i] = null; continue; }
          const s = x.values[j];
          if (x.kind === "int" || x.kind === "bool" || x.kind === "float") {
            out.values[i] = keys.length ? null : x.kind === "float" ? "real" : "integer";
            continue;
          }
          if (x.kind !== "text") throw new Error("malformed JSON");
          let v;
          try { v = JSON.parse(s); } catch { throw new Error("malformed JSON"); }
          for (const k of keys) { v = v !== null && typeof v === "object" && Object.hasOwn(v, k) ? v[k] : undefined; if (v === undefined) break; }
          out.values[i] = v === undefined ? null : typeOf(v, keys.length ? undefined : s);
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
        const zone = tz.values[0];
        let f = fmts.get(zone);
        if (!f) fmts.set(zone, (f = new Intl.DateTimeFormat("sv-SE", { timeZone: zone, year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", second: "2-digit", hour12: false })));
        for (let i = 0; i < len; i++) out.values[i] = f.format(ts.values[i]);
      };
    })(),
  },
  // date_trunc('month', ts) -> timestamp at the start of the unit (UTC); units: year quarter month week day hour
  {
    name: "date_trunc",
    signature: { params: ["text", "timestamp"], returns: "timestamp" },
    fn: (args, len, out) => {
      const [unit, ts] = args;
      const u = unit.values[0];
      for (let i = 0; i < len; i++) {
        const d = new Date(ts.values[i]);
        let r;
        switch (u) {
          case "year": r = Date.UTC(d.getUTCFullYear(), 0, 1); break;
          case "quarter": r = Date.UTC(d.getUTCFullYear(), d.getUTCMonth() - (d.getUTCMonth() % 3), 1); break;
          case "month": r = Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), 1); break;
          case "week": { const dow = (d.getUTCDay() + 6) % 7; r = Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), d.getUTCDate() - dow); break; } // Monday
          case "day": r = Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), d.getUTCDate()); break;
          case "hour": r = ts.values[i] - (ts.values[i] % 3600000); break;
          default: throw new Error(`date_trunc: unknown unit '${u}'`);
        }
        out.values[i] = r;
      }
    },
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
  // weekday(d) -> int, 0 = Monday … 6 = Sunday; quarter(d) -> 1..4
  { name: "weekday", signature: { params: ["date"], returns: "int" }, fn: (args, len, out) => { for (let i = 0; i < len; i++) out.values[i] = (new Date(args[0].values[i] * DAY).getUTCDay() + 6) % 7; } },
  { name: "quarter", signature: { params: ["date"], returns: "int" }, fn: (args, len, out) => { for (let i = 0; i < len; i++) out.values[i] = Math.floor(new Date(args[0].values[i] * DAY).getUTCMonth() / 3) + 1; } },
  // --- Intl tables -----------------------------------------------------------
  // country_name('DE') -> 'Germany' (ISO 3166 alpha-2; optional locale second arg)
  {
    name: "country_name",
    signature: { params: ["text", "text"], returns: "text", optional: 1 },
    fn: (() => {
      const names = new Map();
      return (args, len, out) => {
        const locale = args.length > 1 ? args[1].values[0] : "en";
        let dn = names.get(locale);
        if (!dn) names.set(locale, (dn = new Intl.DisplayNames([locale], { type: "region" })));
        for (let i = 0; i < len; i++) {
          const code = args[0].values[i].toUpperCase();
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
        const spec = args[1].values[0];
        let f = fmts.get(spec);
        if (!f) {
          const [locale, style] = spec.split(":");
          fmts.set(spec, (f = new Intl.NumberFormat(locale, style === "compact" ? { notation: "compact", maximumFractionDigits: 1 } : { maximumFractionDigits: 1 })));
        }
        for (let i = 0; i < len; i++) out.values[i] = f.format(args[0].values[i]);
      };
    })(),
  },
  // --- Unicode and URLs -------------------------------------------------------
  // unaccent('Zürich') -> 'Zurich' : NFD then strip combining marks (\p{M} — the regex class wasm can't afford)
  { name: "unaccent", signature: { params: ["text"], returns: "text" }, fn: (args, len, out) => { for (let i = 0; i < len; i++) out.values[i] = args[0].values[i].normalize("NFD").replace(/\p{M}+/gu, ""); } },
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
        const lat = la.values, lon = lo.values, lon0 = lo2.values[0];
        const p2 = la2.values[0] * K, cp2 = Math.cos(p2);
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
