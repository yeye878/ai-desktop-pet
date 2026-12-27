const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const ts = require('typescript');
const { createPinia, setActivePinia } = require('pinia');
const root = path.resolve(__dirname, '..');
const flush = () => new Promise(setImmediate);
const deferred = () => {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
};
const skill = id => ({ id, name: id, is_active: true });
function fixture(invoke) {
  const exports = {};
  const compiled = ts.transpileModule(fs.readFileSync(path.join(root, 'src/stores/skills.ts'), 'utf8'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText;
  vm.runInNewContext(compiled, { exports, require: id => id === '@tauri-apps/api/core' ? { invoke } : require(id) });
  const pinia = createPinia();
  setActivePinia(pinia);
  return exports.useSkillsStore(pinia);
}

test('并发加载新列表后，旧列表迟到不能恢复旧技能；加载状态不提前结束', async () => {
  const old = deferred(), fresh = deferred();
  let count = 0;
  const store = fixture(cmd => cmd === 'list_skills' ? (++count === 1 ? old.promise : fresh.promise) : Promise.resolve(''));
  const a = store.load();
  const b = store.load();
  fresh.resolve([skill('new')]);
  await b;
  assert.equal(store.loading, true);
  assert.equal(store.activeSkill.id, 'new');
  old.resolve([skill('old')]);
  await a;
  assert.equal(store.loading, false);
  assert.equal(store.activeSkill.id, 'new');
});

test('旧提示词查询迟到后不得覆盖刚刚保存的提示词', async () => {
  const stale = deferred();
  const store = fixture(cmd => cmd === 'list_skills' ? Promise.resolve([]) :
    cmd === 'get_custom_system_prompt' ? stale.promise : Promise.resolve());
  const loading = store.load();
  await flush();
  await store.saveCustomPrompt('新的提示词');
  stale.resolve('旧的提示词');
  await loading;
  assert.equal(store.customPrompt, '新的提示词');
});

test('快速连续保存的提示词按用户提交顺序写入，前一次失败不阻塞后一次', async () => {
  const first = deferred();
  const writes = [];
  const store = fixture((cmd, args) => {
    assert.equal(cmd, 'set_custom_system_prompt');
    writes.push(args.text);
    return writes.length === 1 ? first.promise : Promise.resolve();
  });
  const one = store.saveCustomPrompt('first');
  const rejected = assert.rejects(one, /failed/);
  const two = store.saveCustomPrompt('  second  ');
  await flush();
  assert.deepEqual(writes, ['first']);
  first.reject(new Error('failed'));
  await rejected; await two;
  assert.deepEqual(writes, ['first', '  second  ']);
  assert.equal(store.customPrompt, 'second');
});

test('技能修改按顺序提交，并且激活技能不因无关的提示词加载失败而误报失败', async () => {
  const first = deferred();
  const writes = [];
  let active = '';
  const store = fixture(async (cmd, args) => {
    if (cmd === 'set_active_skill') {
      writes.push(args.id);
      if (args.id === 'one') await first.promise;
      active = args.id;
    } else if (cmd === 'list_skills') return active ? [skill(active)] : [];
    else if (cmd === 'get_custom_system_prompt') throw Error('提示词暂不可用');
  });
  const one = store.setActive('one'), two = store.setActive('two');
  await flush();
  assert.deepEqual(writes, ['one']);
  first.resolve();
  await Promise.all([one, two]);
  assert.equal(store.activeSkill.id, 'two');
  assert.deepEqual(writes, ['one', 'two']);
});

test('技能删除后，删除前开始的列表查询不得恢复已删除技能', async () => {
  const stale = deferred();
  let reads = 0;
  const store = fixture(async cmd => {
    if (cmd === 'list_skills') return ++reads === 1 ? stale.promise : [];
    if (cmd === 'get_custom_system_prompt') return '';
  });
  const old = store.load();
  await store.remove('deleted');
  stale.resolve([skill('deleted')]);
  await old;
  assert.equal(store.skills.length, 0);
});

test('系统设置和 Dashboard 的后台提示词刷新保留未保存的编辑', async () => {
  for (const file of ['Settings.vue', 'Dashboard.vue']) {
    const component = fs.readFileSync(path.join(root, 'src/components', file), 'utf8');
    const source = component.match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1];
    const parsed = ts.createSourceFile(file + '.ts', source, ts.ScriptTarget.Latest, true);
    const watch = parsed.statements.find(node => ts.isExpressionStatement(node) &&
      node.getText(parsed).startsWith('watch(') && node.getText(parsed).includes('skillsStore.customPrompt'));
    const save = parsed.statements.find(node => ts.isFunctionDeclaration(node) && node.name?.text === 'saveCustomPrompt');
    const exports = {};
    const customPromptDraft = { value: '' }, customPromptSaved = { value: false };
    let onPrompt;
    const pending = deferred();
    const skillsStore = { customPrompt: 'stored', saveCustomPrompt: async () => { await pending.promise; skillsStore.customPrompt = 'saved'; } };
    const code = ts.transpileModule(watch.getText(parsed) + '\n' + save.getText(parsed) + '\nexports.save = saveCustomPrompt;', {
      compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
    }).outputText;
    vm.runInNewContext(code, {
      exports, customPromptDraft, customPromptSaved, skillsStore, setTimeout() {},
      watch: (getter, callback) => { onPrompt = callback; callback(getter(), undefined); },
    });
    assert.equal(customPromptDraft.value, 'stored', file);
    onPrompt('refreshed', 'stored');
    assert.equal(customPromptDraft.value, 'refreshed', file);
    customPromptDraft.value = 'unsaved';
    onPrompt('server new', 'refreshed');
    assert.equal(customPromptDraft.value, 'unsaved', file);
    const saved = exports.save();
    customPromptDraft.value = 'typing while saving';
    pending.resolve();
    await saved;
    assert.equal(customPromptDraft.value, 'typing while saving', file);
  }
});
