const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { test } = require("node:test");
const ts = require("typescript");

function load(listen) {
  const exports = {};
  const code = ts.transpileModule(fs.readFileSync(path.join(__dirname, "../src/services/ttsPlaybackState.ts"), "utf8"), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText;
  vm.runInNewContext(code, {
    exports, console,
    require: name => name === "@tauri-apps/api/event" ? { listen } : require(name),
  });
  return exports;
}

test("结束事件注册失败时清理已注册的监听并允许重试", async () => {
  let calls = 0, removed = 0;
  const state = load(async () => {
    if (++calls === 2) throw new Error("temporary failure");
    return () => removed++;
  });
  await assert.rejects(state.ensurePlaybackSubscription(), /temporary failure/);
  assert.equal(removed, 1);
  await state.ensurePlaybackSubscription();
  assert.equal(calls, 4);
  state.disposePlaybackSubscription();
  assert.equal(removed, 3);
});

test("并发订阅等待同一注册完成，不重复监听", async () => {
  let release, calls = 0, ready = false;
  const state = load(() => {
    calls++;
    return calls === 1 ? new Promise(resolve => { release = resolve; }) : Promise.resolve(() => {});
  });
  const first = state.ensurePlaybackSubscription();
  const second = state.ensurePlaybackSubscription().then(() => { ready = true; });
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(ready, false);
  release(() => {});
  await Promise.all([first, second]);
  assert.equal(calls, 2);
});

test("释放中途注册的监听，拒绝旧回调污染新的播放状态", async () => {
  let release, removed = 0, calls = 0;
  const handlers = [];
  const state = load((event, callback) => {
    handlers.push(callback);
    calls++;
    if (calls === 1) return new Promise(resolve => { release = resolve; });
    return Promise.resolve(() => { removed++; });
  });
  const first = state.ensurePlaybackSubscription();
  state.disposePlaybackSubscription();
  release(() => { removed++; });
  await first;
  assert.equal(calls, 1);
  assert.equal(removed, 1);
  handlers[0]({ payload: { playback_id: 1, text: "old" } });
  assert.equal(state.isSpeaking.value, false);
  await state.ensurePlaybackSubscription();
  assert.equal(calls, 3);
  handlers[1]({ payload: { playback_id: 2, text: "new" } });
  handlers[2]({ payload: { playback_id: 1, text: "" } });
  assert.equal(state.speakingText.value, "new");
  handlers[2]({ payload: { playback_id: 2, text: "" } });
  assert.equal(state.isSpeaking.value, false);
  state.disposePlaybackSubscription();
});
