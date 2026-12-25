// The portal ships no Node types, so the tests declare the few Node APIs they use.

// brand-assets.test.tsx reads PNG headers.
declare module "node:fs" {
  export function readFileSync(path: string): Uint8Array
}

// setup.ts tells a timed-out test from the one now running.
declare module "node:async_hooks" {
  export class AsyncLocalStorage<T> {
    getStore(): T | undefined
    run<R>(store: T, callback: () => R): R
  }
}
