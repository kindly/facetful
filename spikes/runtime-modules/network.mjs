// A single simulated downlink shared by the worker, WASM and image.
// Prepare everything before launching Chromium so compression and bundling
// never run during a sample.
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { brotliCompressSync } from "node:zlib";
import { fileURLToPath } from "node:url";

export function network(gem, combined) {
  const cwd = fileURLToPath(new URL("../../", import.meta.url));
  const dir = "target/runtime-modules/";
  const run = (cmd, ...args) => execFileSync(cmd, args, { cwd });
  const cli = (...args) => run(process.execPath, "js/facetful/bin/facetful.mjs", ...args);
  const source = gem ? "data/units-2026-08" : "spikes/facet-spike/data-200000";
  const columns = gem
    ? "Status,Type,Region,Country/area,Technology,Subregion,Fuel (combustion only),CHP,Capacity (MW)"
    : "status,fuel,region,country,owner";
  cli("split", source + ".facetful", dir + "projection.facetful", dir + "rest.facetful", "--first-columns", columns);
  cli("pack", dir + "projection.facetful", dir + "bench.ff");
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
    add(
      "/" + mode + ".js",
      run("npx", "--yes", "esbuild@0.28.2", entry, "--bundle", "--external:hyparquet", "--format=esm", "--minify"),
    );
  }
  if (combined) assets.set("/full.js", assets.get("/lite.js"));
  const files = combined
    ? ["full.wasm", "auto.wasm", "auto-search.wasm", "auto-general.wasm"]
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
