// A single simulated downlink shared by the worker, WASM and image.
// Prepare everything before launching Chromium so compression and bundling
// never run during a sample.
import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync } from "node:fs";
import { brotliCompressSync } from "node:zlib";
import { fileURLToPath } from "node:url";

// Only the benchmark bundle records these times. Worker and page use
// different time origins, so compare absolute high-resolution timestamps.
function instrument() {
  const spans = [];
  const compile = WebAssembly.compile;
  WebAssembly.compile = async (bytes) => {
    const start = performance.timeOrigin + performance.now();
    const module = await compile(bytes);
    spans.push([start, performance.timeOrigin + performance.now()]);
    return module;
  };
  self.addEventListener("message", (event) => {
    if (event.data.cmd !== "timings") return;
    event.stopImmediatePropagation();
    const transfers = performance
      .getEntriesByType("resource")
      .filter((entry) => /_(search|general)\.wasm/.test(entry.name))
      .map((entry) => [performance.timeOrigin + entry.responseStart, performance.timeOrigin + entry.responseEnd]);
    postMessage({ id: event.data.id, transfers, compiles: spans.slice(1) }); // omit Base
  });
}

export function network(gem) {
  const cwd = fileURLToPath(new URL("../../", import.meta.url));
  const dir = "target/modules/bench/";
  mkdirSync(cwd + dir, { recursive: true });
  const run = (cmd, ...args) => execFileSync(cmd, args, { cwd });
  const cli = (...args) => run(process.execPath, "js/facetful/bin/facetful.mjs", ...args);
  const source = gem ? "data/units-2026-08" : "spikes/facet-spike/data-200000";
  const columns = gem
    ? "Status,Type,Region,Country/area,Technology,Subregion,Fuel (combustion only),CHP,Capacity (MW)"
    : "status,fuel,region,country,owner";
  let input = source + ".facetful";
  // Project the working set before splitting so both parts share a split ID.
  const extra = gem ? "Unit / Phase name" : "year,id";
  cli("split", input, dir + "working.facetful", dir + "unused.facetful", "--first-columns", columns + "," + extra);
  input = dir + "working.facetful";
  cli("split", input, dir + "projection.facetful", dir + "rest.facetful", "--first-columns", columns);
  cli("pack", dir + "projection.facetful", dir + "bench.ff");
  cli("pack", dir + "rest.facetful", dir + "part.ff");
  const assets = new Map();
  function add(path, bytes) {
    const br = brotliCompressSync(bytes);
    console.log(path, br.length, "bytes Brotli");
    assets.set(path, br);
  }
  // one worker serves every build; auto's also records the module timings
  const bundle = ["--bundle", "--external:hyparquet", "--format=esm", "--minify"];
  const worker = run("npx", "--yes", "esbuild@0.28.2", "js/facetful/worker.js", ...bundle);
  add("/lite.js", worker);
  assets.set("/full.js", assets.get("/lite.js"));
  assets.set("/auto.js", brotliCompressSync("(" + instrument + ")();\n" + worker));
  for (const [path, file] of [
    ["/lite.wasm", "facetful_lite.wasm"],
    ["/full.wasm", "facetful_wasm.wasm"],
    ["/auto.wasm", "facetful_base.wasm"],
    ["/facetful_search.wasm", "facetful_search.wasm"],
    ["/facetful_general.wasm", "facetful_general.wasm"],
  ])
    add(path, readFileSync(cwd + "js/facetful/" + file));
  for (const file of ["bench.ff", "part.ff"]) add("/" + file, readFileSync(cwd + dir + file));

  const active = new Set();
  let last;
  const tick = setInterval(() => {
    if (!active.size) return;
    const now = performance.now();
    const share = Math.floor(((now - last) * 2500) / active.size);
    if (!share) return;
    last = now;
    for (const stream of active) {
      const { res, bytes } = stream;
      if (bytes.length <= share || res.destroyed) {
        active.delete(stream);
        res.end(bytes);
      } else {
        res.write(bytes.subarray(0, share));
        stream.bytes = bytes.subarray(share);
      }
    }
  }, 2);
  tick.unref();
  return function serve(path, res) {
    const bytes = assets.get(path);
    if (!bytes) return false;
    res.setHeader("Content-Encoding", "br");
    res.setHeader("Content-Length", bytes.length);
    setTimeout(() => {
      if (!active.size) last = performance.now();
      active.add({ res, bytes });
    }, 60);
    return true;
  };
}
