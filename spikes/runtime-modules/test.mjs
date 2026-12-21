// Local server for worker fetches. Hold or fail selected requests and count
// them independently of the loader.
import { createServer } from "node:http";
import { Worker } from "node:worker_threads";
import { readFileSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { check } from "./check.mjs";

const bench = process.argv.includes("--bench");
const gem = process.argv.includes("--gem");
const combined = process.argv.includes("--combined");
const serve = bench && (await import("./network.mjs")).network(gem, combined);

globalThis.Worker = class extends Worker {
  constructor(url) {
    super(new URL("./node-worker.mjs", import.meta.url), { workerData: String(url) });
    this.on("message", (data) => this.onmessage({ data }));
  }
};
const root = new URL("../../", import.meta.url);
const counts = new Map();
// Tests release held responses only after observing the intervening commands.
const gates = new Map();
function gate(mode) {
  if (!gates.has(mode)) gates.set(mode, { started: Promise.withResolvers(), release: Promise.withResolvers() });
  return gates.get(mode);
}
const result = Promise.withResolvers();
const page = `<script type=module>
import { check, benchmark } from "/spikes/runtime-modules/check.mjs";
(${bench} ? benchmark(location.origin,${gem},${combined}) : check(location.origin)).then(data=>({data}), e=>({error:e.stack || String(e)}))
.then(r=>fetch("/done",{method:"POST",body:JSON.stringify(r)}));
</script>`;
const server = createServer(async (req, res) => {
  const u = new URL(req.url, "http://localhost");
  const path = u.pathname,
    mode = u.searchParams.get("mode");
  if (path === "/") return res.end(page);
  if (path === "/count") return res.end(String(counts.get(mode) ?? 0));
  if (path === "/started") {
    await gate(mode).started.promise;
    return res.end("ok");
  }
  if (path === "/release") {
    gate(mode ?? "held").release.resolve();
    return res.end("ok");
  }
  if (path === "/done") {
    let text = "";
    for await (const chunk of req) text += chunk;
    res.end();
    result.resolve(JSON.parse(text));
    return;
  }
  if (!bench && mode && path.endsWith(".facetful")) {
    gate(mode).started.resolve();
    if (mode === "part1") await gate(mode).release.promise;
  }
  if (/\/(auto-)?(search|general)\.wasm$/.test(path)) {
    counts.set(mode, (counts.get(mode) ?? 0) + 1);
    if (!bench) {
      gate(mode).started.resolve();
      if (mode === "held" || mode === "held-sql") await gate("held").release.promise;
      if (counts.get(mode) === 1) {
        if (mode === "deadline-sql") {
          res.write("partial response");
          return; // never finish the body
        }
        if (["blocked-sql", "joined-sql", "udf-order"].includes(mode)) await gate(mode).release.promise;
        if (["hint-error", "joined-sql", "index-error", "attach-error"].includes(mode)) return res.writeHead(503).end();
      }
    }
  }
  res.setHeader(
    "Content-Type",
    path.endsWith(".wasm") ? "application/wasm" : path.endsWith("js") ? "text/javascript" : "application/octet-stream",
  );
  res.setHeader("Cache-Control", "no-store");
  if (bench && serve(path, res)) return;
  if (
    !/^\/(js\/facetful\/[\w-]+\.js|spikes\/runtime-modules\/(worker|check|missed-search)\.mjs|spikes\/facet-spike\/data-200000(\.part[12])?\.facetful|target\/runtime-modules\/(core|full|search|base|lite|general|auto|auto-search|auto-general)\.wasm)$/.test(
      path,
    )
  ) {
    res.writeHead(404).end();
    return;
  }
  const swapped = (mode === "swap" || mode === "wrong-index") && counts.get(mode) === 1;
  const bytes = readFileSync(new URL(swapped ? "target/runtime-modules/auto-general.wasm" : path.slice(1), root));
  if (mode === "general-retry" && path.endsWith("/general.wasm") && counts.get(mode) === 1)
    return res.writeHead(503).end();
  if (mode === "retry" && path.endsWith("/search.wasm")) {
    const n = counts.get(mode);
    if (n === 1) return res.writeHead(503).end();
    if (n === 2) bytes[bytes.indexOf("facetful-") + 10] ^= 1;
    if (n === 3) await new Promise((r) => setTimeout(r, 100));
  }
  res.end(bytes);
});
server.listen(0, "127.0.0.1");
await once(server, "listening");
const origin = "http://127.0.0.1:" + server.address().port;
const profile = mkdtempSync(join(tmpdir(), "facetful-split-"));
let browser;
const timeout = setTimeout(
  () => {
    console.error("Worker test timed out");
    browser?.kill();
    process.exit(1);
  },
  bench ? 300000 : 60000,
);
try {
  if (!bench) console.log("Node", await check(origin));
  counts.clear();
  gates.clear();
  browser = spawn(
    process.env.FACETFUL_BROWSER || "chromium",
    ["--headless", "--disable-gpu", "--no-first-run", "--no-proxy-server", "--user-data-dir=" + profile, origin],
    { stdio: "ignore" },
  );
  browser.on("error", result.reject);
  browser.on("exit", (code) => result.reject(Error("Chromium exited " + code)));
  const { data, error } = await result.promise;
  if (error) throw Error(error);
  console.log("Chromium", data);
} finally {
  clearTimeout(timeout);
  if (browser?.pid && browser.exitCode === null) {
    browser.kill();
    await once(browser, "exit");
  }
  server.close();
  rmSync(profile, { recursive: true, force: true, maxRetries: 3 });
}
