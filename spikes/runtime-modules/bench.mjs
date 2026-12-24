// Serve the benchmark over a simulated network and run it in Chromium.
//   node spikes/runtime-modules/bench.mjs [--gem]
// Run after build-package.sh: it measures the wasm files in js/facetful.
import { createServer } from "node:http";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { network } from "./network.mjs";
import { findBrowser, browserArgs, browserEnv } from "../../js/facetful/smoke-browser.mjs";

const gem = process.argv.includes("--gem");
const serve = network(gem);
const root = new URL("../../", import.meta.url);
const counts = new Map();
const result = Promise.withResolvers();
const page = `<script type=module>
import { benchmark } from "/spikes/runtime-modules/bench-page.mjs";
benchmark(location.origin,${gem}).then(data=>({data}), e=>({error:e.stack || String(e)}))
.then(r=>fetch("/done",{method:"POST",body:JSON.stringify(r)}));
</script>`;
const server = createServer(async (req, res) => {
  const { pathname: path, searchParams } = new URL(req.url, "http://localhost");
  const mode = searchParams.get("mode");
  if (path === "/") return res.end(page);
  if (path === "/count") return res.end(String(counts.get(mode) ?? 0));
  if (path === "/done") {
    let text = "";
    for await (const chunk of req) text += chunk;
    res.end();
    return result.resolve(JSON.parse(text));
  }
  if (mode) counts.set(mode, (counts.get(mode) ?? 0) + 1);
  const type = path.endsWith(".wasm") ? "application/wasm" : /js$/.test(path) ? "text/javascript" : "application/octet-stream";
  res.setHeader("Content-Type", type);
  res.setHeader("Cache-Control", "no-store");
  if (serve(path, res)) return;
  if (!/^\/(js\/facetful\/index\.js|spikes\/runtime-modules\/bench-page\.mjs)$/.test(path)) return res.writeHead(404).end();
  res.end(readFileSync(new URL(path.slice(1), root)));
});
server.listen(0, "127.0.0.1");
await once(server, "listening");
const profile = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), "facetful-bench-"));
const origin = "http://127.0.0.1:" + server.address().port;
const browser = spawn(findBrowser(), [...browserArgs(profile), origin], { stdio: "ignore", env: browserEnv(profile) });
browser.on("error", result.reject);
browser.on("exit", (code) => result.reject(Error("Chromium exited " + code)));
const timeout = setTimeout(() => result.reject(Error("benchmark timed out")), 600000);
try {
  const { data, error } = await result.promise;
  if (error) throw Error(error);
  console.log(JSON.stringify(data, null, 1));
} finally {
  clearTimeout(timeout);
  if (browser.exitCode === null) {
    browser.kill();
    await once(browser, "exit");
  }
  server.close();
  rmSync(profile, { recursive: true, force: true, maxRetries: 3 });
}
