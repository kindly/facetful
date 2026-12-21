// Custom entry for all three experiments. URL parameters select the
// expansions. The primary's actual imports must agree with that selection.
import { instantiate } from "../../js/facetful/core.js";
import { handleMessage } from "../../js/facetful/worker.js";

const params = new URL(import.meta.url).searchParams;
const parts = new Map();
for (const name of ["search", "general"]) {
  if (params.has(name)) parts.set(name, { url: params.get(name), installed: false });
}
let engine, namespace, init, fault, queue, mutation;
const timeoutMs = Number(params.get("moduleTimeoutMs") ?? 15000);
class DownloadError extends Error {}

async function start(bytes, opfsRead) {
  const core = await WebAssembly.compile(bytes);
  const missing = Object.create(null);
  for (const entry of WebAssembly.Module.imports(core)) {
    if (entry.module === "env") continue;
    const match = /^(facetful-[a-f0-9]+)\.(search|general)$/.exec(entry.module);
    if (!match || !parts.has(match[2]) || (namespace && namespace !== match[1])) throw Error("invalid split core");
    namespace = match[1];
    (missing[entry.module] ??= {})[entry.name] = () => {
      fault = Error("unloaded " + match[2] + " call at slot " + entry.name);
      throw fault;
    };
  }
  if (!namespace || Object.keys(missing).length !== parts.size) throw Error("wrong expansion set for split core");
  engine = await instantiate(core, opfsRead, missing);
  engine.build = "auto";
  return engine;
}

async function compile(name, part) {
  // Demand can join a prefetch. Use normal priority and bound both the
  // response headers and body, including when a server stops mid-transfer.
  const signal = AbortSignal.timeout(timeoutMs);
  let bytes;
  try {
    const response = await fetch(part.url, { signal });
    if (!response.ok) throw Error("HTTP " + response.status);
    bytes = await response.arrayBuffer();
  } catch (err) {
    throw new DownloadError(name + " request failed: " + (signal.aborted ? "timed out" : err.message));
  }
  const module = await WebAssembly.compile(bytes);
  await init;
  if (fault) throw fault;
  if (!engine) throw Error("split core failed to initialize");
  const imports = WebAssembly.Module.imports(module);
  if (
    !imports.length ||
    imports.some((x) => x.module !== namespace) ||
    WebAssembly.Module.customSections(module, "facetful." + name).length !== 1
  )
    throw Error(name + " build mismatch");
  return module;
}

// Share a download and compilation across hints and real calls. Prefetch
// never mutates the table or changes the facet dispatch path.
function compiled(name, part, background) {
  if (!part.compiled) {
    part.background = background;
    part.compiled = compile(name, part).catch((err) => {
      part.compiled = null;
      throw err;
    });
  }
  return part.compiled;
}

async function prefetch(selection) {
  const names = selection === true ? [...parts.keys()] : selection;
  for (const name of names) if (!parts.has(name)) throw Error("unavailable module " + name);
  await Promise.all(
    names.map((name) => {
      const part = parts.get(name);
      if (!part.installed) return compiled(name, part, true);
    }),
  );
}

async function install(name, part) {
  // The hint still reports its own failure. All real callers share the
  // single foreground retry. Never retry a build mismatch or a link error.
  const joinedHint = part.compiled && part.background;
  let module;
  try {
    module = await compiled(name, part, false);
  } catch (err) {
    if (!joinedHint || !(err instanceof DownloadError)) throw err;
    module = await compiled(name, part, false);
  }
  if (fault) throw fault;
  // Active element segments replace the stubs synchronously. Never reuse a
  // worker after an error once table writes may have started.
  try {
    new WebAssembly.Instance(module, { [namespace]: engine.w });
    part.installed = true;
    part.compiled = null;
  } catch (err) {
    fault = err;
    throw err;
  }
}

function unloaded(name) {
  return parts.get(name)?.installed === false;
}

function ensure(name) {
  const part = parts.get(name);
  if (!part) throw Error("unavailable module " + name);
  if (!part.installed && !part.pending) {
    part.pending = install(name, part).finally(() => {
      part.pending = null;
    });
    // A prior message or streaming may reach the barrier after a rejection.
    part.pending.catch(() => {});
  }
  return part.pending;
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

const searchCommands = new Set([
  "loadSearch",
  "buildSearchIndex",
  "saveSearchIndex",
  "dropSearchIndex",
  "searchSuggest",
]);
const generalCommands = new Set(["prepare", "materialize", "loadParquet", "openParquet"]);
// Only the facet probe is guaranteed free of UDF side effects. It and
// metadata reads can pass a waiting query, never an intervening mutation.
// A declined probe joins the original order before executing General.
const metadata = new Set(["describe", "memoryStats", "cacheStats"]);
self.onmessage = (event) => {
  const { data } = event;
  if (data.cmd === "init") {
    init = handleMessage(event, { startEngine: start });
    return init;
  }
  const fail = (err) => postMessage({ id: data.id, error: err.message });
  if (fault) return fail(fault);
  const { cmd } = data;
  // Background work never enters the ordered command queue.
  if (cmd === "prefetch") {
    return prefetch(data.modules).then(() => postMessage({ id: data.id, ok: true }), fail);
  }
  const statements = data.sqls ?? [data.sql, data.orderBy];
  const direct = searchCommands.has(cmd) || data.searchColumns;
  const search = unloaded("search") && (direct || statements.some((s) => s && /search/i.test(s)));
  const general = unloaded("general") && (generalCommands.has(cmd) || (cmd === "searchSuggest" && data.where));
  const query = cmd === "query" || cmd === "queryBatch";
  const stream = cmd === "loadUrl" || cmd === "attach";
  const previous = queue;
  const barrier = mutation;
  const probe = query && (unloaded("general") || (previous && parts.has("general")));
  const independent = probe || metadata.has(cmd);
  if (!previous && !search && !general && !probe && cmd !== "loadSearch") return handleMessage(event);

  const dispatch = async () => {
    if (search && !direct && !engine) {
      await init;
      if (!engine) throw Error("split core failed to initialize");
    }
    const indexReady = search && (direct || statements.some(usesSearch)) ? ensure("search") : undefined;
    const sqlReady = general ? ensure("general") : undefined;
    const wait = independent ? barrier : previous;
    if (wait) await wait;
    if (fault) throw fault;
    if (stream) {
      // Register the load before releasing the barrier. The ordinary
      // per-table loading map orders readers and attach, while both images
      // can stream at once. Only network failures permit an unindexed load.
      const optionalIndex = indexReady?.catch((err) => {
        if (err instanceof DownloadError) return err.message;
        throw err;
      });
      optionalIndex?.catch(() => {}); // image fetch may fail first
      handleMessage(event, { indexReady: optionalIndex }).catch(fail);
      return;
    }
    if (indexReady) await indexReady;
    if (sqlReady) await sqlReady;
    if (fault) throw fault;
    if (cmd === "loadSearch") {
      if (!parts.has("search")) throw Error("unavailable module search");
      return postMessage({ id: data.id, ok: true });
    }
    if (probe && (previous || unloaded("general"))) {
      return handleMessage(event, {
        loadGeneral: async () => {
          const ready = ensure("general");
          if (previous) await previous;
          if (ready) await ready;
          if (fault) throw fault;
        },
      });
    }
    return handleMessage(event);
  };
  const current = dispatch().catch(fail);
  // Even a fast reply must not release a later write past a slower read.
  const tail = independent && previous ? Promise.all([previous, current]) : current;
  queue = tail;
  if (!independent && !query && cmd !== "prepare" && cmd !== "loadSearch" && cmd !== "searchSuggest") mutation = tail;
  tail.then(() => {
    if (queue === tail) queue = null;
    if (mutation === tail) mutation = null;
  });
  return current;
};
