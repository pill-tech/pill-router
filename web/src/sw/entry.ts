import { registerWorker, type WorkerScope } from "./worker"

// The build swaps these placeholders for the bundle's hash and file list (see vite.config.ts).
const version: string = "__SW_VERSION__"
const precache = JSON.parse("__SW_PRECACHE__") as string[]

registerWorker(self as unknown as WorkerScope, { version, precache })
