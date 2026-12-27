// Validate the production import graph, not merely the source-level imports.
// First run npm run build -- --manifest.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const dist = path.resolve(__dirname, '../dist');
const manifestPath = path.join(dist, '.vite/manifest.json');
assert.ok(fs.existsSync(manifestPath), 'Run npm run build -- --manifest first');
const manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
const entry = 'index.html';
const routes = new Map((manifest[entry].dynamicImports || []).map(key => [manifest[key].name, key]));
function collect(key, seen = new Set()) {
  if (seen.has(key)) return seen;
  seen.add(key);
  for (const dependency of manifest[key].imports || []) collect(dependency, seen);
  return seen;
}
function measure(key) {
  const graph = collect(entry);
  collect(key, graph);
  const js = new Set([...graph].map(key => manifest[key].file).filter(file => file.endsWith('.js')));
  const css = new Set([...graph].flatMap(key => manifest[key].css || []));
  const size = files => [...files].reduce((sum, file) => sum + fs.statSync(path.join(dist, file)).size, 0);
  return { graph, js: size(js), css: size(css) };
}
const views = ['Dashboard', 'PetCanvas', 'ChatBubble', 'ContextMenu', 'Settings', 'VoicePanel', 'ToolConfirmPanel'];
for (const view of views) assert.ok(routes.has(view), 'Missing lazy window entry: ' + view);
const common = collect(entry);
for (const view of views) assert.ok(!common.has(routes.get(view)), 'Eager window entry: ' + view);

const pet = measure(routes.get('PetCanvas'));
for (const view of views.filter(view => view !== 'PetCanvas')) {
  assert.ok(!pet.graph.has(routes.get(view)), 'Pet loads unrelated window: ' + view);
}
// Keep the always-on pet independent of large dashboard/chat bundles.
assert.ok(pet.js < 250_000, 'Pet JavaScript startup bundle exceeds 250 KB');
assert.ok(pet.css < 20_000, 'Pet styles unexpectedly include heavy chat/dashboard CSS');
console.log('Window import graph verified; estimated uncompressed startup assets:');
for (const view of views) {
  const result = measure(routes.get(view));
  console.log(view + ': JS ' + (result.js / 1000).toFixed(1) + ' KB, CSS ' + (result.css / 1000).toFixed(1) + ' KB');
}
