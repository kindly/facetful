// Opt-in worker for the spike. Keep the shipping Worker and Facetful API as
// the reference. Only module selection and loading happen here.
import { instantiate } from "../../js/facetful/core.js";
import { handleMessage } from "../../js/facetful/worker.js";

let engine,
  namespace,
  init,
  pending,
  installed = false,
  fault;
const params = new URL(import.meta.url).searchParams;
const general = params.has("general");
const label = general ? "General" : "Search";
const moduleUrl = params.get(label.toLowerCase());
async function start(bytes, opfsRead) {
  const core = await WebAssembly.compile(bytes);
  const missing = Object.create(null);
  for (const entry of WebAssembly.Module.imports(core)) {
    if (entry.module === "env") continue;
    const match = /^(facetful-[a-f0-9]+)\.deferred$/.exec(entry.module);
    if (!match || (namespace && namespace !== match[1])) throw Error("invalid split core");
    namespace = match[1];
    missing[entry.name] = () => {
      fault = Error("unloaded " + label + " call at slot " + entry.name);
      throw fault;
    };
  }
  if (!namespace) throw Error("expected a split core");
  engine = await instantiate(core, opfsRead, { [namespace + ".deferred"]: missing });
  engine.build = "auto";
  return engine;
}

async function install() {
  const response = await fetch(moduleUrl);
  if (!response.ok) throw Error(label + " request failed: HTTP " + response.status);
  const module = await WebAssembly.compile(await response.arrayBuffer());
  await init;
  if (!engine) throw Error("split core failed to initialize");
  const imports = WebAssembly.Module.imports(module);
  if (!imports.length || imports.some((x) => x.module !== namespace)) throw Error(label + " build mismatch");
  // Active element segments replace the stubs synchronously. Never reuse a
  // worker after an error once table writes may have started.
  try {
    new WebAssembly.Instance(module, { [namespace]: engine.w });
    installed = true;
  } catch (err) {
    fault = err;
    throw err;
  }
}

function usesSearch(sql) {
  if (!sql || !/search/i.test(sql)) return false;
  const [ptr, len] = engine._put(sql);
  try {
    return engine.w.sql_needs_search(ptr, len);
  } finally {
    engine.w.dealloc(ptr, len);
  }
}

const explicit = new Set(["loadSearch", "buildSearchIndex", "saveSearchIndex", "dropSearchIndex", "searchSuggest"]);
// A module miss introduces a new await into otherwise synchronous queries.
// Drain messages that arrived during it in order, including the worker's
// own wait for a named table. Waiting on the fetch alone lets a later load
// replace that table before a waiting query gets to use it.
let queue;
self.onmessage = (event) => {
  const { data } = event;
  if (data.cmd === "init") {
    init = handleMessage(event, { startEngine: start });
    return init;
  }
  const direct = general ? data.cmd === "prepare" : explicit.has(data.cmd) || data.searchColumns;
  const statements = data.sqls ?? [data.sql, data.orderBy];
  const candidate =
    direct ||
    (general ? data.cmd === "queryBatch" || data.cmd === "query" : statements.some((s) => s && /search/i.test(s)));
  const fail = (err) => postMessage({ id: data.id, error: err.message });
  if (fault) return fail(fault);
  if (!queue && (installed || !candidate)) {
    if (data.cmd === "loadSearch") return postMessage({ id: data.id, ok: true });
    return handleMessage(event);
  }

  const previous = queue;
  const dispatch = async () => {
    // For Base, only Rust can recognize a facet batch. Hold subsequent
    // messages until the probe and any General retry have both finished.
    if (general) {
      if (previous) await previous;
      if (fault) throw fault;
      if (!installed && direct) await install();
      return handleMessage(event, { loadGeneral: installed ? undefined : install });
    }
    // Explicit calls can start the module download before core init completes.
    // Queries need the Rust lexer first. Multiple callers share one install.
    if (!direct && !engine && candidate) {
      await init;
      if (!engine) throw Error("split core failed to initialize");
    }
    const needs = !installed && (direct || statements.some(usesSearch));
    if (needs && !pending) {
      pending = install().finally(() => {
        pending = null;
      });
      pending.catch(() => {}); // streaming may reach the barrier after a rejection
    }
    const ready = needs && pending;
    if (previous) await previous;
    if (fault) throw fault;
    if (data.searchColumns && (data.cmd === "loadUrl" || data.cmd === "attach")) {
      return handleMessage(event, { indexReady: ready });
    }
    if (ready) await ready;
    if (data.cmd === "loadSearch") return postMessage({ id: data.id, ok: true });
    return handleMessage(event);
  };
  const current = dispatch().catch(fail);
  queue = current;
  current.then(() => {
    if (queue === current) queue = null;
  });
  return current;
};
