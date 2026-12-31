// DuckDB's own tests, run against facetful: every query in them, over the
// same tables in both engines, must be answered alike or refused.
//
//   node tests/duckdb-suite/run.mjs <duckdb source>/test [options] [folder or file …]
//     --small      the small DuckDB against the answers in the files instead
//     --out FILE   every result, a JSON line each
//     --update     rewrite known.txt (or known-small.txt) from this run
//
// Exits 1 for a wrong answer or a stopped file that is not in known.txt, and
// when far fewer queries match than should: a run that tested nothing is no pass.
import { fork } from "node:child_process";
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { availableParallelism } from "node:os";
import { createHash } from "node:crypto";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const args = process.argv.slice(2);
const flag = (n) => { const i = args.indexOf(n); return i >= 0 && !!args.splice(i, 1); };
const option = (n) => { const i = args.indexOf(n); return i >= 0 ? args.splice(i, 2)[1] : undefined; };
const small = flag("--small"), update = flag("--update"), out = option("--out");
const [root, ...given] = args;
if (!root || !existsSync(join(root, "sql"))) { console.error("usage: node tests/duckdb-suite/run.mjs <duckdb source>/test [--small] [--out file] [--update] [folder …]"); process.exit(2); }
const RELEVANT = ["aggregate", "binder", "cast", "conjunction", "constraints", "cte", "error", "filter", "function", "generated_columns", "join", "limit", "order", "optimizer", "parser", "pivot", "projection", "select", "setops", "subquery", "topn", "types", "variables", "window"].map((d) => `sql/${d}`).concat(["issues", "optimizer", "fuzzer"]);
const walk = (p) => (statSync(p).isDirectory() ? readdirSync(p).sort().flatMap((f) => walk(join(p, f))) : /\.test$/.test(p) ? [p] : []);
const files = (given.length ? given : RELEVANT).map((d) => join(root, d)).filter(existsSync).flatMap(walk);

const results = [], skipped = [], broken = [];
let next = 0;
const LIMIT = 60_000;
const LEAST = small ? 20000 : 2800; // queries that match, over the default folders
await Promise.all(Array.from({ length: Math.min(12, availableParallelism(), files.length) }, async () => {
  while (next < files.length) {
    const child = fork(fileURLToPath(new URL("./worker.mjs", import.meta.url)), [small ? "small" : "facetful"], { stdio: ["ignore", "ignore", "ignore", "ipc"], execArgv: ["--max-old-space-size=4096"] });
    await new Promise((resolve) => {
      let file, timer, n = 0;
      const stop = (why) => { clearTimeout(timer); if (file) broken.push({ path: relative(root, file), why }); file = null; child.kill("SIGKILL"); resolve(); };
      const give = () => {
        // a new process now and then: neither engine gives memory back
        if (next >= files.length || n++ > 40) { file = null; child.kill(); return resolve(); }
        file = files[next++];
        timer = setTimeout(() => stop("took over a minute"), LIMIT);
        child.send(file);
      };
      child.on("message", (m) => {
        if (m.ready) return give();
        const path = relative(root, m.path);
        if (!m.done) return results.push({ ...m, path });
        clearTimeout(timer);
        if (m.skip) skipped.push({ path, why: m.skip });
        if (m.crash) broken.push({ path, why: m.crash });
        give();
      });
      child.on("exit", () => { if (file) stop("the process died"); });
    });
  }
}));

const id = (r) => `${r.path}\t${createHash("sha1").update(r.sql).digest("hex").slice(0, 10)}`;
const knownFile = fileURLToPath(new URL(small ? "./known-small.txt" : "./known.txt", import.meta.url));
const known = new Map((existsSync(knownFile) ? readFileSync(knownFile, "utf8") : "").split("\n").filter((l) => l && !l.startsWith("#")).map((l) => { const [a, b, ...c] = l.split("\t"); return [`${a}\t${b}`, c.join("\t")]; }));
const count = (xs, f) => [...xs.reduce((m, x) => m.set(f(x), (m.get(f(x)) ?? 0) + 1), new Map())].sort((a, b) => b[1] - a[1]);
results.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : a.line - b.line));
if (out) writeFileSync(out, results.map((r) => JSON.stringify(r)).join("\n") + "\n");
console.log(`${files.length} files (${skipped.length} need what is not here, ${broken.length} stopped), ${results.length} queries`);
for (const [k, n] of count(results, (r) => r.result)) console.log(`${String(n).padStart(7)}  ${k}`);
const wrong = results.filter((r) => r.result === "wrong");
const fresh = wrong.filter((r) => !known.has(id(r)));
const stopped = (b) => `${b.path}\tstopped`;
const freshBroken = broken.filter((b) => !known.has(stopped(b)));
const matched = results.filter((r) => r.result === "match").length;
const few = !given.length && matched < LEAST;
if (update) {
  writeFileSync(knownFile, "# Wrong answers known and accepted: file, hash of the query, why\n" + [...new Map([...wrong.map(id), ...broken.map(stopped)].map((k) => [k, `${k}\t${known.get(k) || "?"}`])).values()].join("\n") + "\n");
}
for (const b of broken.slice(0, 15)) console.log(`stopped: ${b.path}: ${b.why.split("\n")[0]}`);
if (!update) for (const r of fresh.slice(0, 40)) console.log(`\n${r.path}:${r.line} ${r.why}\n  ${r.sql.replace(/\s+/g, " ").slice(0, 300)}\n  got  ${r.got ?? ""}\n  want ${r.want ?? ""}`);
console.log(`\n${wrong.length} wrong, ${wrong.length - fresh.length} of them known`);
if (freshBroken.length) console.log(`${freshBroken.length} files stopped that did not before`);
if (few) console.log(`only ${matched} match, of ${LEAST} or more`);
process.exit((!update && (fresh.length || freshBroken.length)) || few ? 1 : 0);
