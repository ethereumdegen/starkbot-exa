// Bundles each `test/*.test.ts` with esbuild (already a Vite dependency) and runs it with
// `node --test`. No browser: `test/setup.ts` provides fake WebSocket and fetch globals.
import { build } from 'esbuild';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawnSync } from 'node:child_process';

const root = new URL('.', import.meta.url).pathname;
const tests = (await readdir(root)).filter(name => name.endsWith('.test.ts'));
const out = await mkdtemp(join(tmpdir(), 'starkbot-web-test-'));
try {
  await build({ entryPoints: tests.map(name => join(root, name)), outdir: out, bundle: true, platform: 'node', format: 'esm', target: 'node20', outExtension: { '.js': '.mjs' }, logLevel: 'warning' });
  const result = spawnSync(process.execPath, ['--test', ...tests.map(name => join(out, name.replace(/\.ts$/, '.mjs')))], { stdio: 'inherit' });
  process.exitCode = result.status ?? 1;
} finally {
  await rm(out, { recursive: true, force: true });
}
