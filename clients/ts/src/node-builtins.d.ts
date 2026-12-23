// Minimal ambient declarations for the Node.js built-ins used by this package.
// The package keeps "typescript" as its only devDependency, so @types/node is
// intentionally not required. Only the APIs used by src/index.ts are declared.

interface Buffer extends Uint8Array {
  toString(encoding?: string): string;
}

declare const Buffer: {
  from(value: string, encoding?: string): Buffer;
  from(value: ArrayBufferLike, byteOffset?: number, length?: number): Buffer;
  from(value: Uint8Array): Buffer;
};

declare const process: {
  env: Record<string, string | undefined>;
};

declare module "node:fs" {
  export function readFileSync(path: string, encoding: "utf8"): string;
}

declare module "node:os" {
  export function homedir(): string;
}

declare module "node:path" {
  export function join(...paths: string[]): string;
}
