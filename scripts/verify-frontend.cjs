// One portable entry point for the frontend checks that do not need
// Chromium, Tauri, native CLIs, or account credentials.
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { scripts } = require('../package.json');
const root = path.resolve(__dirname, '..');
const unitFiles = [...new Set(Object.values(scripts)
  .map(command => /^node --test (scripts\/verify-[\w-]+\.cjs)$/.exec(command)?.[1])
  .filter(Boolean))];
if (!unitFiles.length) throw new Error('No frontend unit suites configured');
function run(args) {
  const result = spawnSync(process.execPath, args, { cwd: root, stdio: 'inherit' });
  if (result.error) throw result.error;
  if (result.status !== 0) process.exit(result.status ?? 1);
}
run(['--test', ...unitFiles]);
run(['scripts/verify-custom-pixel-background.cjs']);
