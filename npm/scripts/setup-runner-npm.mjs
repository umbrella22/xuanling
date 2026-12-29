// npm pack in these jobs must use the same CLI as the release verifier.
// A global npm upgrade on Windows need not replace the copy beside node.exe.
import assert from "node:assert/strict";
import { appendFile, mkdtemp } from "node:fs/promises";
import path from "node:path";
import { NPM_ROOT, readJson, run } from "./shared.mjs";

const { RUNNER_TEMP, GITHUB_ENV, GITHUB_PATH } = process.env;
assert.ok(RUNNER_TEMP && GITHUB_ENV && GITHUB_PATH, "Run only in a GitHub Actions job");
const { packageManager } = await readJson(path.join(NPM_ROOT, "package.json"));
assert.match(packageManager, /^npm@\d+\.\d+\.\d+$/);
const prefix = await mkdtemp(path.join(RUNNER_TEMP, "xuanling-npm-"));
await run("npm", [
  "install", "--prefix", prefix, "--ignore-scripts", "--no-save",
  "--no-audit", "--no-fund", "--package-lock=false", packageManager,
], { cwd: prefix });

const modules = path.join(prefix, "node_modules");
const cli = path.join(modules, "npm", "bin", "npm-cli.js");
const { stdout } = await run(process.execPath, [cli, "--version"]);
assert.equal(`npm@${stdout.trim()}`, packageManager);
// shared.mjs uses npm_execpath for direct Node execution on Windows.
await appendFile(GITHUB_ENV, `npm_execpath=${cli}\n`);
await appendFile(GITHUB_PATH, `${path.join(modules, ".bin")}\n`);
console.log(`Selected ${packageManager} for native packaging`);
