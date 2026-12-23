// Cross-platform clean build for @agentcache/client.
// Removes dist/ synchronously, then runs TypeScript synchronously so prepack
// and npm run build never race an asynchronous directory deletion.

import { rmSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import path from "node:path";

const pkgRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const distDir = path.join(pkgRoot, "dist");
const tscScript = path.join(pkgRoot, "node_modules", "typescript", "bin", "tsc");

rmSync(distDir, { recursive: true, force: true });
execFileSync(process.execPath, [tscScript, "-p", path.join(pkgRoot, "tsconfig.json")], {
  cwd: pkgRoot,
  stdio: "inherit",
});
