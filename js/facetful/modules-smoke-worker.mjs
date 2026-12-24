// Runs worker.js in a Node worker thread as a browser would run it.
import { parentPort, workerData } from "node:worker_threads";
import { readFileSync } from "node:fs";
globalThis.self = globalThis;
globalThis.postMessage = (msg, transfer) => parentPort.postMessage(msg, transfer);
// Node does not fetch file: URLs, which the package's own wasm files have here
const { fetch } = globalThis;
globalThis.fetch = async (url, init) =>
  String(url).startsWith("file:") ? new Response(readFileSync(new URL(url))) : fetch(url, init);
await import(workerData);
parentPort.on("message", (data) => self.onmessage({ data }));
