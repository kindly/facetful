// The packed package as a user gets it: installed into an empty project, its
// types compiled against js/facetful/types-smoke.ts, every file its exports
// name there, the small DuckDB started from it in Node, and the two tiers run
// from it in the browser.
//
//   node scripts/package-smoke.mjs dist/facetful-X.Y.Z.tgz
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const TYPESCRIPT = "7.1.2";
const root = fileURLToPath(new URL("../", import.meta.url));
const tgz = resolve(process.argv[2]);
const dir = join(root, "target/package-smoke");
rmSync(dir, { recursive: true, force: true });
mkdirSync(dir, { recursive: true });
const run = (command, args, env = {}) => execFileSync(command, args, { cwd: dir, stdio: "inherit", env: { ...process.env, ...env } });

writeFileSync(join(dir, "package.json"), JSON.stringify({ name: "package-smoke", private: true, type: "module" }));
run("npm", ["install", "--no-audit", "--no-fund", "--loglevel=error", "--cache", join(process.env.TMPDIR ?? "/tmp", "npm-cache"), tgz, `typescript@${TYPESCRIPT}`]);
const installed = join(dir, "node_modules/facetful");

const { exports, files } = JSON.parse(readFileSync(join(installed, "package.json"), "utf8"));
for (const f of [...files, ...Object.values(exports).flatMap((e) => (typeof e === "string" ? e : Object.values(e)))]) {
  assert(existsSync(join(installed, f)), `not in the package: ${f}`);
}

copyFileSync(join(root, "js/facetful/types-smoke.ts"), join(dir, "types-smoke.ts"));
for (const [module, moduleResolution] of [["esnext", "bundler"], ["nodenext", "nodenext"]]) {
  run("node", [join(dir, "node_modules/typescript/bin/tsc"), "--noEmit", "--strict", "--exactOptionalPropertyTypes", "--skipLibCheck", "false", "--target", "es2022", "--lib", "es2022,dom,dom.iterable", "--types", "", "--module", module, "--moduleResolution", moduleResolution, "types-smoke.ts"]);
}
console.log("types: OK");

writeFileSync(join(dir, "duckdb.mjs"), `
import { DuckDB } from "facetful/duckdb/worker";
const db = await DuckDB.start();
const r = db.query("select sum(x)::bigint as n from (select x, row_number() over (order by x) as rn from range(10) t(x)) where rn > 5");
if (r.columns[0].values[0] !== 35) throw new Error("DuckDB from the package: " + r.columns[0].values[0]);
`);
run("node", ["duckdb.mjs"]);
run("node", [join(root, "js/facetful/browser-duckdb-smoke.mjs"), "auto"], { FACETFUL_PACKAGE: installed });
console.log(`package smoke: OK (${pathToFileURL(tgz).pathname.split("/").pop()})`);
