const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const ts = require('typescript');
const root = path.resolve(__dirname, '..');

function loadViewModule() {
  const imports = [];
  const exports = {};
  const compiled = ts.transpileModule(fs.readFileSync(path.join(root, 'src/services/windowView.ts'), 'utf8'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText;
  vm.runInNewContext(compiled, {
    exports,
    require: id => { imports.push(id); return { default: { name: id } }; },
  });
  return { ...exports, imports };
}

test('window resolution prefers a valid URL label, then native label, then main', () => {
  const { resolveWindowLabel } = loadViewModule();
  assert.equal(resolveWindowLabel('chat', 'pet'), 'chat');
  assert.equal(resolveWindowLabel('x', 'voice'), 'voice');
  assert.equal(resolveWindowLabel(null, 'tool-confirm'), 'tool-confirm');
  assert.equal(resolveWindowLabel(undefined, undefined), 'main');
  assert.equal(resolveWindowLabel('__proto__', 'invalid'), 'main');
});

test('the bootstrap loads exactly one selected window view', async () => {
  const routes = {
    main: 'Dashboard', pet: 'PetCanvas', chat: 'ChatBubble', 'context-menu': 'ContextMenu',
    settings: 'Settings', voice: 'VoicePanel', 'tool-confirm': 'ToolConfirmPanel',
  };
  for (const [label, component] of Object.entries(routes)) {
    const { loadWindowView, imports } = loadViewModule();
    assert.deepEqual(imports, []);
    const view = await loadWindowView(label);
    const moduleId = '../components/' + component + '.vue';
    assert.equal(view.name, moduleId);
    assert.deepEqual(imports, [moduleId]);
  }
});
