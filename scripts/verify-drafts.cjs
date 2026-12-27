const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const ts = require('typescript');
const { createPinia } = require('pinia');
const { computed, effect } = require('vue');
const root = path.resolve(__dirname, '..');

function fixture() {
  const exports = {};
  const compiled = ts.transpileModule(fs.readFileSync(path.join(root, 'src/stores/drafts.ts'), 'utf8'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText;
  vm.runInNewContext(compiled, { exports, require });
  return exports.useDraftStore(createPinia());
}

test('草稿超过容量时保留最近查看或编辑的会话，不删除正在使用的旧草稿', () => {
  const store = fixture();
  for (let i = 0; i < 50; i++) store.set('session:' + i, 'draft-' + i);
  assert.equal(store.get('session:0'), 'draft-0');
  store.set('session:1', 'edited');
  store.set('session:50', 'new');
  assert.equal(store.get('session:0'), 'draft-0');
  assert.equal(store.get('session:1'), 'edited');
  assert.equal(store.get('session:2'), '');
  assert.equal(store.get('session:50'), 'new');
});

test('特殊键不会读取对象原型属性，删除和空白清空保持隔离', () => {
  const store = fixture();
  for (const key of ['__proto__', 'constructor', 'toString']) {
    assert.equal(store.get(key), '');
    store.set(key, 'draft');
    assert.equal(store.get(key), 'draft');
    store.remove(key);
    assert.equal(store.get(key), '');
  }
  store.set('a', 'a');
  store.set('b', 'b');
  store.set('a', '');
  assert.equal(store.get('a'), '');
  assert.equal(store.get('b'), 'b');
});

test('多个视图使用同一草稿，读取不会重复触发响应式更新', () => {
  const store = fixture();
  const a = computed(() => store.get('session:same'));
  const b = computed(() => store.get('session:same'));
  const observed = [];
  const runner = effect(() => observed.push(a.value));
  store.set('session:same', '你好');
  assert.equal(a.value, b.value);
  assert.equal(a.value, '你好');
  store.get('session:same');
  store.remove('session:same');
  assert.deepEqual(observed, ['', '你好', '']);
  runner.effect.stop();
});

test('确认删除会话时一并移除该会话的文本和附件草稿，不影响其他会话', () => {
  const component = fs.readFileSync(path.join(root, 'src/components/Dashboard.vue'), 'utf8');
  const source = component.match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1];
  const parsed = ts.createSourceFile('Dashboard.ts', source, ts.ScriptTarget.Latest, true);
  const declaration = parsed.statements.find(node => ts.isFunctionDeclaration(node) && node.name?.text === 'clearAgentSessionState');
  const store = fixture();
  store.set('session:removed', 'to remove');
  store.set('session:other', 'to keep');
  const cleared = [];
  const exports = {};
  vm.runInNewContext(ts.transpileModule(declaration.getText(parsed) + '\nexports.clear = clearAgentSessionState;', {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText, {
    exports, draftStore: store, attachments: { clear: key => cleared.push(key) },
    sessionRuntime: { remove() {} }, mainTurns: {},
  });
  exports.clear('removed');
  assert.equal(store.get('session:removed'), '');
  assert.equal(store.get('session:other'), 'to keep');
  assert.deepEqual(cleared, ['removed']);
});
