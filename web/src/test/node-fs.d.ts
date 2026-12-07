// The portal ships no Node types; brand-assets.test.tsx only needs this to read PNG headers.
declare module "node:fs" {
  export function readFileSync(path: string): Uint8Array
}
