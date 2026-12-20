import { parentPort, workerData } from "node:worker_threads";
globalThis.self = globalThis;
globalThis.postMessage = (msg, transfer) => parentPort.postMessage(msg, transfer);
await import(workerData);
parentPort.on("message", (data) => self.onmessage({ data }));
