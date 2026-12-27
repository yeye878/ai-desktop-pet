const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const ts = require('typescript');
const root = path.resolve(__dirname, '..');
const flush = () => new Promise(setImmediate);
function load() {
  const exports = {};
  const source = ts.transpileModule(fs.readFileSync(path.join(root, 'src/services/settingWriter.ts'), 'utf8'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText;
  vm.runInNewContext(source, { exports });
  return exports.createSettingWriter;
}

test('滑块连续更新合并为正在写入值与最新值，确保最终保存不回退', async () => {
  const writes = [], finishes = [], notices = [];
  const writer = load()(value => new Promise(resolve => { writes.push(value); finishes.push(resolve); }), () => notices.push('saved'));
  const first = writer.save('1');
  await flush();
  const middle = writer.save('2');
  const last = writer.save('3');
  assert.equal(writer.pending, true);
  assert.deepEqual(writes, ['1']);
  finishes[0](); await flush();
  assert.deepEqual(writes, ['1', '3']);
  finishes[1]();
  await Promise.all([first, middle, last]);
  assert.equal(writer.pending, false);
  assert.equal(writer.revision, 3);
  assert.equal(notices.length, 2);
});

test('一次写入失败不阻塞后续最新设置，失败值不会触发已保存通知', async () => {
  const writes = [], notices = [];
  const writer = load()(async value => { writes.push(value); if (value === 'bad') throw Error('失败'); }, () => notices.push('saved'));
  await assert.rejects(writer.save('bad'), /失败/);
  await writer.save('good');
  assert.deepEqual(writes, ['bad', 'good']);
  assert.equal(notices.length, 1);
  assert.equal(writer.pending, false);
});

test('尚未开始写入的一批设置可以合并为单次完整快照', async () => {
  const writes = [];
  const writer = load()(async value => writes.push(value));
  await Promise.all([writer.save('a'), writer.save('b'), writer.save('c')]);
  assert.deepEqual(writes, ['c']);
});

test('两种设置界面异步加载时不会覆盖刚刚修改的语音设置', async () => {
  for (const component of ['Settings.vue', 'Dashboard.vue']) {
    const source = fs.readFileSync(path.join(root, 'src/components', component), 'utf8').match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1];
    const parsed = ts.createSourceFile(component + '.ts', source, ts.ScriptTarget.Latest, true);
    const decl = parsed.statements.find(node => ts.isFunctionDeclaration(node) && node.name?.text === 'loadVoiceSettings');
    const exports = {}, pending = [];
    const voiceSettings = { value: { rate: 1 } }, ttsSettings = { value: { rate: 0 } };
    const voiceSettingsWriter = { revision: 0, pending: false }, ttsSettingsWriter = { revision: 0, pending: false };
    vm.runInNewContext(ts.transpileModule(decl.getText(parsed) + '\nexports.run = loadVoiceSettings;', {
      compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
    }).outputText, {
      exports, console, voiceSettings, ttsSettings, voiceSettingsWriter, ttsSettingsWriter,
      voiceSettingsLoadRevision: 0, VOICE_SETTINGS_KEY: 'voice', TTS_SETTINGS_KEY: 'tts',
      DEFAULT_VOICE_SETTINGS: { rate: 1 }, DEFAULT_TTS_SETTINGS: { rate: 0 },
      availableVoices: { value: [] }, edgeVoices: { value: [] },
      getAvailableVoices: async () => [], listEdgeVoices: async () => [], parseVoiceSettings: JSON.parse,
      invoke: (cmd, args) => new Promise(resolve => pending.push({ key: args.key, resolve })),
    });
    const loading = exports.run();
    voiceSettings.value = { rate: 1.4 }; voiceSettingsWriter.revision++;
    ttsSettings.value = { rate: 40 }; ttsSettingsWriter.revision++;
    pending.find(p => p.key === 'voice').resolve('{"rate":1}');
    await flush();
    pending.find(p => p.key === 'tts').resolve('{"rate":0}');
    await loading;
    assert.equal(voiceSettings.value.rate, 1.4, component);
    assert.equal(ttsSettings.value.rate, 40, component);
  }
});
