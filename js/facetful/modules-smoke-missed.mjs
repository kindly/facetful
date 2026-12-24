// Test-only worker. Force a false negative in the SQL preflight so the
// unmodified WASM calls a real missing Search import. No production hooks.
const instantiate = WebAssembly.instantiate;
WebAssembly.instantiate = async (module, imports) => {
  const instance = await instantiate(module, imports);
  return { exports: { ...instance.exports, sql_needs_search: () => 0 } };
};
const queued = [];
self.onmessage = (event) => queued.push(event);
await import("./worker.js");
for (const event of queued) self.onmessage(event);
