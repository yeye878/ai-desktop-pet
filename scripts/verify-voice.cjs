const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const ts = require('typescript');
const root = path.resolve(__dirname, '..');

function fixture() {
  const instances = [];
  const timers = new Map();
  let nextTimer = 0;
  class Recognition {
    constructor() { instances.push(this); }
    start() {}
    stop() { this.stops = (this.stops || 0) + 1; }
    abort() { this.aborts = (this.aborts || 0) + 1; this.onend?.(); }
  }
  const exports = {};
  const code = ts.transpileModule(fs.readFileSync(path.join(root, 'src/services/voice.ts'), 'utf8'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText;
  vm.runInNewContext(code, {
    exports, console, window: { SpeechRecognition: Recognition },
    setTimeout: (callback, delay) => { timers.set(++nextTimer, { callback, delay }); return nextTimer; },
    clearTimeout: id => timers.delete(id),
  });
  return {
    voice: new exports.VoiceController(), settings: exports.DEFAULT_VOICE_SETTINGS, instances, timers,
    advance: delay => {
      const entry = [...timers].find(([, value]) => value.delay === delay);
      assert.ok(entry, 'expected timer ' + delay);
      timers.delete(entry[0]);
      entry[1].callback();
    },
  };
}
const result = (transcript, isFinal = false) => ({ 0: { transcript }, isFinal });

test('取消识别立即拒绝且清理所有计时器，不会以已识别文本完成', async () => {
  const { voice, settings, instances, timers } = fixture();
  const text = voice.listen(settings);
  const recognition = instances[0];
  recognition.onresult({ resultIndex: 0, results: [result('不应发送', true)] });
  const rejected = assert.rejects(text, /取消/);
  voice.abortListening();
  await rejected;
  assert.equal(recognition.aborts, 1);
  assert.equal(timers.size, 0);
  assert.equal(recognition.onresult, null);
});

test('主动结束识别等待最终结果，也能在 WebView 不发 end 时及时完成', async () => {
  const { voice, settings, instances, timers, advance } = fixture();
  const text = voice.listen(settings);
  const recognition = instances[0];
  recognition.onresult({ resultIndex: 0, results: [result('你好')] });
  voice.stopListening();
  voice.stopListening();
  assert.equal(recognition.stops, 1);
  advance(1500);
  assert.equal(await text, '你好');
  assert.equal(timers.size, 0);
  assert.equal(recognition.aborts, 1);
});

test('启动新识别会拒绝旧识别，旧回调不得修改新的语音文本', async () => {
  const { voice, settings, instances, timers } = fixture();
  const seen = [];
  const first = voice.listen(settings, text => seen.push(text));
  const stale = instances[0].onresult;
  const rejected = assert.rejects(first, /取消/);
  const second = voice.listen(settings, text => seen.push(text));
  await rejected;
  stale({ resultIndex: 0, results: [result('过时')] });
  instances[1].onresult({ resultIndex: 0, results: [result('新文本', true)] });
  instances[1].onend();
  assert.equal(await second, '新文本');
  assert.deepEqual(seen, ['新文本']);
  assert.equal(timers.size, 0);
});

test('语音错误先于同步 abort/end 收尾，返回真正的错误', async () => {
  const { voice, settings, instances, timers } = fixture();
  const text = voice.listen(settings);
  const rejected = assert.rejects(text, /麦克风权限/);
  instances[0].onerror({ error: 'not-allowed' });
  await rejected;
  assert.equal(timers.size, 0);
});

test('重复返回已经确认的语音片段时不会重复拼接', async () => {
  const { voice, settings, instances } = fixture();
  const text = voice.listen(settings);
  instances[0].onresult({ resultIndex: 0, results: [result('你好', true), result('世')] });
  instances[0].onresult({ resultIndex: 0, results: [result('你好', true), result('世界', true)] });
  instances[0].onend();
  assert.equal(await text, '你好世界');
});

test('WebView 同步触发 end 时，不会留下停止兜底计时器', async () => {
  const { voice, settings, instances, timers } = fixture();
  const text = voice.listen(settings);
  instances[0].stop = () => instances[0].onend();
  voice.stopListening();
  assert.equal(await text, '');
  assert.equal(timers.size, 0);
});

test('关闭语音面板后，旧识别即使正常返回或失败也不会自动发送或改写状态', async () => {
  const source = fs.readFileSync(path.join(root, 'src/components/VoicePanel.vue'), 'utf8');
  const script = source.match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1];
  const parsed = ts.createSourceFile('VoicePanel.ts', script, ts.ScriptTarget.Latest, true);
  const declarations = parsed.statements.filter(node => ts.isFunctionDeclaration(node) && ['beginListening', 'cancelVoice'].includes(node.name?.text));
  const code = ts.transpileModule(declarations.map(n => n.getText(parsed)).join('\n') +
    '\nexports.begin = beginListening; exports.cancel = cancelVoice;', {
      compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
    }).outputText;
  for (const rejectOld of [false, true]) {
    const exports = {};
    const ref = value => ({ value });
    const status = ref('idle'), transcript = ref(''), interimText = ref(''), errorText = ref('');
    let resolveListen, rejectListen, interim, sends = 0, cleared = 0;
    vm.runInNewContext(code, {
      exports, listeningGeneration: 0, status, transcript, interimText, errorText,
      canListen: ref(true), settings: ref({ enabled: true, autoSend: true }),
      isSending: ref(false), isGenerating: ref(false), chat: { isLoading: false },
      voice: {
        listen: (settings, handler) => {
          interim = handler;
          return new Promise((resolve, reject) => { resolveListen = resolve; rejectListen = reject; });
        },
        abortListening() {},
      },
      ttsPlayer: { stop() {} }, clearAutoListenTimer: () => cleared++, clearSendTimeout() {},
      syncPetState() {}, emit() {}, sendTranscript: async () => sends++,
    });
    const listening = exports.begin();
    interim('旧内容');
    exports.cancel();
    interim('迟到内容');
    if (rejectOld) rejectListen(new Error('旧错误'));
    else resolveListen('旧内容');
    await listening;
    assert.equal(sends, 0);
    assert.equal(cleared, 1);
    assert.equal(status.value, 'idle');
    assert.equal(transcript.value, '');
    assert.equal(interimText.value, '');
    assert.equal(errorText.value, '');
  }
});
