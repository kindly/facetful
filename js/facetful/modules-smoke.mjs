// The auto build's gate: a local server that counts the module downloads, and
// holds or fails chosen ones, with the same checks (modules-smoke-page.mjs)
// run in Node worker threads and in headless Chromium. Run after
// build-package.sh has copied the wasm files here.
import { createServer } from "node:http";
import { Worker } from "node:worker_threads";
import { readFileSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { check } from "./modules-smoke-page.mjs";
import { findBrowser, browserArgs, browserEnv } from "./smoke-browser.mjs";

globalThis.Worker = class extends Worker {
  constructor(url) {
    super(new URL("./modules-smoke-worker.mjs", import.meta.url), { workerData: String(url) });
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
import { check } from "/js/facetful/modules-smoke-page.mjs";
check(location.origin).then(data=>({data}), e=>({error:e.stack || String(e)}))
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
  if (mode && path.endsWith(".facetful")) {
    gate(mode).started.resolve();
    if (mode === "part1") await gate(mode).release.promise;
  }
  if (/_(search|general)\.wasm$/.test(path)) {
    counts.set(mode, (counts.get(mode) ?? 0) + 1);
    gate(mode).started.resolve();
    if (mode === "held" || mode === "held-sql") await gate("held").release.promise;
    if (counts.get(mode) === 1) {
      if (mode === "deadline-sql") {
        res.write("partial response");
        return; // never finish the body
      }
      if (["blocked-sql", "joined-sql", "udf-order"].includes(mode)) await gate(mode).release.promise;
      if (["hint-error", "joined-sql", "index-error", "attach-error", "general-retry-sql"].includes(mode))
        return res.writeHead(503).end();
    }
  }
  res.setHeader(
    "Content-Type",
    path.endsWith(".wasm") ? "application/wasm" : path.endsWith("js") ? "text/javascript" : "application/octet-stream",
  );
  res.setHeader("Cache-Control", "no-store");
  if (!/^\/(js\/facetful\/[\w-]+\.(m?js|wasm)|spikes\/facet-spike\/data-200000(\.part[12])?\.facetful)$/.test(path)) {
    res.writeHead(404).end();
    return;
  }
  const swapped = (mode === "swap" || mode === "wrong-index") && counts.get(mode) === 1;
  const bytes = readFileSync(new URL(swapped ? "js/facetful/facetful_general.wasm" : path.slice(1), root));
  if (mode === "retry") {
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
const profile = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), "facetful-modules-"));
let browser;
const timeout = setTimeout(
  () => {
    console.error("modules smoke: timed out");
    browser?.kill();
    process.exit(1);
  },
  180000,
);
try {
  console.log("Node", await check(origin));
  counts.clear();
  gates.clear();
  browser = spawn(findBrowser(), [...browserArgs(profile), origin], { stdio: "ignore", env: browserEnv(profile) });
  browser.on("error", result.reject);
  browser.on("exit", (code) => result.reject(Error("Chromium exited " + code)));
  const { data, error } = await result.promise;
  if (error) throw Error(error);
  console.log("Chromium", data);
  console.log("modules smoke: OK");
} finally {
  clearTimeout(timeout);
  if (browser?.pid && browser.exitCode === null) {
    browser.kill();
    await once(browser, "exit");
  }
  server.close();
  rmSync(profile, { recursive: true, force: true, maxRetries: 3 });
}
