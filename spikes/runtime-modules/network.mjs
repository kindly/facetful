// A single simulated downlink shared by the worker, WASM and image.
// Prepare everything before launching Chromium so compression and bundling
// never run during a sample.
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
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
      .filter((entry) => /\/auto-(search|general)\.wasm/.test(entry.name))
      .map((entry) => [performance.timeOrigin + entry.responseStart, performance.timeOrigin + entry.responseEnd]);
    postMessage({ id: event.data.id, transfers, compiles: spans.slice(1) }); // omit Base
  });
}

export function network(gem, combined) {
  const cwd = fileURLToPath(new URL("../../", import.meta.url));
  const dir = "target/runtime-modules/";
  const run = (cmd, ...args) => execFileSync(cmd, args, { cwd });
  const cli = (...args) => run(process.execPath, "js/facetful/bin/facetful.mjs", ...args);
  const source = gem ? "data/units-2026-08" : "spikes/facet-spike/data-200000";
  const columns = gem
    ? "Status,Type,Region,Country/area,Technology,Subregion,Fuel (combustion only),CHP,Capacity (MW)"
    : "status,fuel,region,country,owner";
  let input = source + ".facetful";
  if (combined) {
    // Project the working set before splitting so both parts share a split ID.
    const extra = gem ? "Unit / Phase name" : "year,id";
    cli("split", input, dir + "working.facetful", dir + "unused.facetful", "--first-columns", columns + "," + extra);
    input = dir + "working.facetful";
  }
  cli("split", input, dir + "projection.facetful", dir + "rest.facetful", "--first-columns", columns);
  cli("pack", dir + "projection.facetful", dir + "bench.ff");
  if (combined) cli("pack", dir + "rest.facetful", dir + "part.ff");
  const assets = new Map();
  function add(path, bytes) {
    const br = brotliCompressSync(bytes);
    console.log(path, br.length, "bytes Brotli");
    assets.set(path, br);
  }
  for (const [mode, entry] of [
    ["lite", "js/facetful/worker.js"],
    [combined ? "auto" : "base", "spikes/runtime-modules/worker.mjs"],
  ]) {
    const worker = run(
      "npx",
      "--yes",
      "esbuild@0.28.2",
      entry,
      "--bundle",
      "--external:hyparquet",
      "--format=esm",
      "--minify",
    );
    add("/" + mode + ".js", worker);
    if (mode === "auto") assets.set("/auto.js", brotliCompressSync("(" + instrument + ")();\n" + worker));
  }
  if (combined) assets.set("/full.js", assets.get("/lite.js"));
  const files = combined
    ? ["full.wasm", "auto.wasm", "auto-search.wasm", "auto-general.wasm", "part.ff"]
    : ["base.wasm", "general.wasm"];
  for (const file of ["lite.wasm", ...files, "bench.ff"]) {
    add("/" + file, readFileSync(cwd + dir + file));
  }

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
