const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const ts = require('typescript');
const root = path.resolve(__dirname, '..');
const flush = () => new Promise(setImmediate);

function fixture(options = {}) {
  const handlers = new Map();
  const calls = [];
  let next = 1;
  const exports = {};
  const code = ts.transpileModule(fs.readFileSync(path.join(root, 'src/services/tts.ts'), 'utf8'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText;
  function emit(event, playback_id) {
    for (const handler of handlers.get(event) ?? []) handler({payload:{playback_id,text:''}});
  }
  const mocks = {
    '@tauri-apps/api/core': {invoke:async (cmd,args)=>{
      calls.push({cmd,args});
      if(cmd==='tts_list_voices' && options.voices) return options.voices();
      if(cmd!=='tts_play') return null;
      const id=next++;
      if(options.play) return options.play(id,args,emit);
      emit('tts-playback-started',id);
      return id;
    }},
    '@tauri-apps/api/event': {listen:async (event,handler)=>{
      if(options.onListen) options.onListen(event);
      if(!handlers.has(event)) handlers.set(event,new Set());
      handlers.get(event).add(handler);
      return ()=>handlers.get(event).delete(handler);
    }},
  };
  vm.runInNewContext(code,{exports,TextEncoder,DOMException,console,require:id=>mocks[id]||require(id)});
  return {player:new exports.TtsPlayer(),settings:exports.DEFAULT_TTS_SETTINGS,calls,handlers,emit,api:exports};
}
const playCalls = f => f.calls.filter(c=>c.cmd==='tts_play');

test('long Edge speech waits for each chunk to finish before starting the next one',async()=>{
  const f=fixture();
  const task=f.player.speak('你好！'.repeat(800),f.settings);
  let finished=false;task.then(()=>{finished=true;},()=>{});
  await flush();
  assert.equal(playCalls(f).length,1);
  assert.equal(finished,false);
  f.emit('tts-playback-ended',1);
  await flush();
  assert.equal(playCalls(f).length,2);
  assert.equal(finished,false);
  f.emit('tts-playback-ended',2);
  await task;
  assert.equal(f.player.isPlaying,false);
});

test('synthesis failure rejects instead of being reported as completed, then permits retry',async()=>{
  const f=fixture({play:async(id,args,emit)=>{
    if(id===1) throw Error('synthesis failed');
    emit('tts-playback-started',id);
    return id;
  }});
  await assert.rejects(f.player.speak('你好',f.settings),/synthesis failed/);
  assert.equal(f.player.isPlaying,false);
  const next=f.player.speak('再试一次',f.settings);
  await flush();f.emit('tts-playback-ended',2);await next;
});

test('an end event before native IPC returns is not lost',async()=>{
  const f=fixture({play:async(id,args,emit)=>{
    emit('tts-playback-started',id);
    emit('tts-playback-ended',id);
    return id;
  }});
  const task=f.player.speak('短句',f.settings);
  let done=false;task.then(()=>{done=true;},()=>{});
  await flush();
  assert.equal(done,true);
});

test('stop aborts the sequence and cannot enqueue a later chunk',async()=>{
  const f=fixture();
  const task=f.player.speak('你好！'.repeat(800),f.settings);
  const rejected=assert.rejects(task,/Aborted/);
  await flush();
  f.player.stop();
  await rejected;
  f.emit('tts-playback-ended',1);
  await flush();
  assert.equal(playCalls(f).length,1);
  assert.equal(f.player.isPlaying,false);
});

test('playback is canceled when another native player replaces its id',async()=>{
  const f=fixture();
  const task=f.player.speak('你好！'.repeat(800),f.settings);
  const rejected=assert.rejects(task,/Aborted/);
  await flush();
  f.emit('tts-playback-started',2);
  await rejected;
  assert.equal(playCalls(f).length,1);
  assert.equal(f.player.isPlaying,false);
});

test('failed listener registration releases partial listeners and can retry',async()=>{
  let fail=true;
  const f=fixture({onListen:event=>{
    if(fail&&event==='tts-playback-started'){fail=false;throw Error('listen failed');}
  }});
  await assert.rejects(f.player.speak('你好',f.settings),/listen failed/);
  assert.equal(f.player.isPlaying,false);
  assert.equal(f.handlers.get('tts-playback-ended')?.size,0);
  const task=f.player.speak('重新试',f.settings);
  await flush();
  f.emit('tts-playback-ended',1);
  await task;
  f.player.dispose();
  assert.equal(f.handlers.get('tts-playback-ended').size,0);
  assert.equal(f.handlers.get('tts-playback-started').size,0);
});

test('UTF-8 splitting preserves consecutive punctuation and every Unicode code point',()=>{
  const f=fixture();
  const text='哈！！？；😀'.repeat(1500);
  const chunks=f.api.splitTextForEdgeTts(text);
  assert.ok(chunks.length>1);
  assert.equal(Array.from(chunks).join(''),text);
  for(const chunk of chunks) assert.ok(Buffer.byteLength(chunk,'utf8')<=3600);
});

test('stale end events do not finish a newer chunk',async()=>{
  const f=fixture();
  const task=f.player.speak('你好！'.repeat(800),f.settings);
  let done=false;task.then(()=>{done=true;},()=>{});
  await flush();f.emit('tts-playback-ended',1);
  await flush();assert.equal(playCalls(f).length,2);
  f.emit('tts-playback-ended',1);
  await flush();assert.equal(done,false);
  f.emit('tts-playback-ended',2);await task;
});

const voiceRow = id => ({ id, name: id, language: 'zh-CN', gender: 'Female' });

test('concurrent voice catalog reads share one IPC and cache a valid result', async () => {
  let finish;
  const f = fixture({ voices: () => new Promise(resolve => { finish = resolve; }) });
  const a = f.api.listEdgeVoices();
  const b = f.api.listEdgeVoices();
  assert.equal(f.calls.filter(c => c.cmd === 'tts_list_voices').length, 1);
  finish([voiceRow('custom')]);
  assert.equal((await a)[0].id, 'custom');
  assert.equal((await b)[0].id, 'custom');
  assert.equal((await f.api.listEdgeVoices())[0].id, 'custom');
  assert.equal(f.calls.filter(c => c.cmd === 'tts_list_voices').length, 1);
});

test('offline or empty voice list uses temporary fallback and retries next time', async () => {
  let call = 0;
  const f = fixture({ voices: async () => {
    switch (++call) {
      case 1: throw Error('offline');
      case 2: return [];
      case 3: return null;
      case 4: return [{ id: 'broken' }];
      default: return [voiceRow('recovered')];
    }
  } });
  for (let i = 0; i < 4; i++) assert.equal((await f.api.listEdgeVoices())[0].id, 'zh-CN-XiaoxiaoNeural');
  assert.equal((await f.api.listEdgeVoices())[0].id, 'recovered');
  assert.equal(call, 5);
});

test('clearing catalog cache prevents an earlier in-flight response overwriting the new list', async () => {
  const complete = [];
  const f = fixture({ voices: () => new Promise(resolve => complete.push(resolve)) });
  const old = f.api.listEdgeVoices();
  f.api.clearVoicesCache();
  const fresh = f.api.listEdgeVoices();
  complete[1]([voiceRow('new')]);
  await fresh;
  complete[0]([voiceRow('old')]);
  await old;
  assert.equal((await f.api.listEdgeVoices())[0].id, 'new');
});

test('settings windows never persist a replacement voice just because a catalog is missing it', () => {
  for (const component of ['Settings.vue', 'Dashboard.vue']) {
    const text = fs.readFileSync(path.join(root, 'src/components', component), 'utf8');
    const script = text.match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1];
    const parsed = ts.createSourceFile(component + '.ts', script, ts.ScriptTarget.Latest, true);
    const loader = parsed.statements.find(node => ts.isFunctionDeclaration(node) && node.name?.text === 'loadVoiceSettings').getText(parsed);
    assert.doesNotMatch(loader, /updateTtsSettings\(/, component);
    assert.match(text, /当前保存：\{\{ ttsSettings.voice \}\}/, component);
  }
});
