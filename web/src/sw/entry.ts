import { registerWorker, type WorkerScope } from "./worker"

declare const __SW_PRECACHE__: string[]

// The build swaps these placeholders for the bundle's hash and file list (see vite.config.ts).
// The list is spliced in as a bare JSON array, so no string escaping sits between it and the worker.
const version: string = "__SW_VERSION__"
const precache: string[] = __SW_PRECACHE__

registerWorker(self as unknown as WorkerScope, { version, precache })
