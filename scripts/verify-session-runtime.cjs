const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const ts = require('typescript');
const { createPinia, setActivePinia } = require('pinia');
const root = path.resolve(__dirname, '..');
const plain = value => JSON.parse(JSON.stringify(value));

function load(file, mocks = {}, cache = new Map()) {
  if (cache.has(file)) return cache.get(file);
  const exports = {};
  cache.set(file, exports);
  const source = ts.transpileModule(fs.readFileSync(path.join(root, file), 'utf8'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText;
  vm.runInNewContext(source, { exports, console, setTimeout, clearTimeout, require: name => {
    if (mocks[name]) return mocks[name];
    if (name.startsWith('.')) return load(path.relative(root, path.resolve(root, path.dirname(file), name + '.ts')), mocks, cache);
    return require(name);
  } });
  return exports;
}

function fixture(options = {}) {
  const handlers = new Map();
  const calls = [];
  const mocks = {
    '@tauri-apps/api/core': { invoke: async (cmd, args) => {
      calls.push({ cmd, args });
      if (cmd === 'get_chat_session_messages') return options.history ? options.history(args) : [];
      if (cmd === 'get_active_chat') return options.active ? options.active(args) : null;
      if (cmd === 'send_to_ai' && options.send) return options.send(args);
    } },
    '@tauri-apps/api/event': { listen: async (event, handler) => {
      if (options.listen) await options.listen(event);
      handlers.set(event, handler);
      return () => { if (handlers.get(event) === handler) handlers.delete(event); };
    } },
    './sessions': {
      SLOT_DEFAULT_AGENT: { claude: 'builtin-claude', codex: 'builtin-codex', dsh: 'builtin-dsh' },
      useSessionsStore: () => ({
        activeMainId: options.activeMainId || '',
        find: options.find || (id => ({ id, slot: id.startsWith('main') ? 'main' : 'claude', agent_id: 'builtin-claude', model: 'sonnet' })),
        scheduleReload() {},
      }),
    },
  };
  const pinia = createPinia();
  setActivePinia(pinia);
  const store = load('src/stores/sessionRuntime.ts', mocks).useSessionRuntimeStore(pinia);
  const emit = (event, payload) => { assert.ok(handlers.has(event), event); handlers.get(event)({ payload }); };
  return { store, emit, calls, handlers };
}

const thinking = (emit, id, text = '定位代码入口') => emit('ai-thinking', { session_id: id, text });
const text = (emit, id, text = '我继续检查生成智能体链路。') => emit('ai-answer-delta', { session_id: id, text });
const tool = (emit, id) => emit('ai-tool-event', { session_id: id, id: 'tool-1', tool_name: 'read_file', status: 'completed', summary: '读取生成入口', path: 'D:/ai-desktop-pet/src/main.ts', output: 'entry' });
const user = (emit, id, content = '继续') => emit('sync-chat-message', { session_id: id, role: 'user', content });

test('中断回复和思考工具记录保留在会话运行时，历史重载不会覆盖', async () => {
  const { store, emit } = fixture({ history: async () => [{ id: 1, role: 'user', content: '继续', created_at: 100 }] });
  await store.start();
  user(emit, 'claude'); thinking(emit, 'claude'); text(emit, 'claude'); tool(emit, 'claude');
  emit('ai-error', { session_id: 'claude', message: '已中断', aborted: true });
  const runtime = store.peek('claude');
  assert.equal(runtime.messages.length, 2);
  assert.equal(runtime.messages[1].content, '已中止');
  const activity = plain(runtime.messages[1].activity);
  await store.load('claude');
  await store.load('claude', true);
  assert.equal(store.peek('claude'), runtime);
  assert.equal(runtime.messages.length, 2);
  assert.deepEqual(plain(runtime.messages[1].activity), activity);
  assert.equal(runtime.messages[1].thinking, '定位代码入口');
  assert.equal(runtime.turn.loading, false);
});

test('历史获取期间收到最终回复，迟到的历史不会抹掉新回复', async () => {
  let complete;
  const { store, emit } = fixture({ history: () => new Promise(resolve => { complete = resolve; }) });
  await store.start();
  const loading = store.load('claude');
  user(emit, 'claude'); thinking(emit, 'claude'); tool(emit, 'claude');
  emit('ai-finished', { session_id: 'claude', text: '已修复生成入口', thinking: '定位代码入口' });
  complete([{ id: 4, role: 'user', content: '继续', created_at: 100 }]);
  await loading;
  const runtime = store.peek('claude');
  assert.equal(runtime.messages.length, 2);
  assert.equal(runtime.messages[1].content, '已修复生成入口');
  assert.equal(runtime.messages[1].toolEvents[0].output, 'entry');
  assert.equal(runtime.turn.loading, false);
});

test('历史已包含回复时只保留一条，同时保留本地工具轨迹与毫秒时间', async () => {
  const now = Date.now();
  const { store, emit } = fixture({ history: async () => [
    { id: 1, role: 'user', content: '继续', created_at: Math.floor(now / 1000) },
    { id: 2, role: 'assistant', content: '完成', thinking: '定位代码入口', created_at: Math.floor(now / 1000) },
  ] });
  await store.start();
  user(emit, 'claude'); thinking(emit, 'claude'); tool(emit, 'claude');
  emit('ai-finished', { session_id: 'claude', text: '完成', thinking: '定位代码入口' });
  await store.load('claude');
  const messages = store.peek('claude').messages;
  assert.equal(messages.length, 2);
  assert.equal(messages[1].id, 2);
  assert.equal(messages[1].activity.length, 2);
  assert.ok(messages[1].timestamp >= now);
});

test('运行中重载不会清空思考、流式回复和工具记录，同会话并发加载共用请求', async () => {
  const { store, emit, calls } = fixture({ active: async () => ({ session_id: 'claude', thinking: '旧快照' }) });
  await store.start();
  user(emit, 'claude'); thinking(emit, 'claude'); text(emit, 'claude'); tool(emit, 'claude');
  const turn = store.peek('claude').turn;
  const activity = plain(turn.activity.items);
  await Promise.all([store.load('claude'), store.load('claude')]);
  assert.equal(calls.filter(c => c.cmd === 'get_chat_session_messages').length, 1);
  assert.equal(turn.thinking, '定位代码入口');
  assert.equal(turn.streamingAnswer, '我继续检查生成智能体链路。');
  assert.deepEqual(plain(turn.activity.items), activity);
});

test('迟到的 active 快照不能把已完成的回合恢复成运行中', async () => {
  let complete;
  const { store, emit } = fixture({ active: () => new Promise(resolve => { complete = resolve; }) });
  await store.start();
  const loading = store.load('claude');
  await new Promise(resolve => setImmediate(resolve));
  user(emit, 'claude'); thinking(emit, 'claude');
  emit('ai-finished', { session_id: 'claude', text: '完成' });
  complete({ session_id: 'claude', thinking: '旧的思考快照' });
  await loading;
  assert.equal(store.peek('claude').turn.loading, false);
  assert.equal(store.peek('claude').turn.thinking, '');
});

test('删除会话后旧历史响应不得复活会话', async () => {
  let complete;
  const { store } = fixture({ history: () => new Promise(resolve => { complete = resolve; }) });
  const loading = store.load('claude');
  store.remove('claude');
  complete([{ id: 1, role: 'assistant', content: '旧回复', created_at: 100 }]);
  await loading;
  assert.equal(store.peek('claude'), undefined);
});

test('历史加载失败仍可重试，不留下已加载假状态', async () => {
  let failed = true;
  const { store } = fixture({ history: async () => {
    if (failed) { failed = false; throw new Error('测试历史请求失败'); }
    return [{ id: 1, role: 'assistant', content: '重试恢复', created_at: 100 }];
  } });
  await store.load('claude');
  assert.equal(store.peek('claude').loaded, false);
  await store.load('claude');
  assert.equal(store.peek('claude').messages[0].content, '重试恢复');
});

test('相同正文的连续回合不会被全局去重，中断记录保持原顺序', () => {
  const { mergeSessionHistory } = load('src/services/sessionHistory.ts');
  const message = (id, role, content) => ({ id, role, content, timestamp: id });
  const history = [message(1, 'user', '继续'), message(2, 'user', '继续'), message(3, 'assistant', '完成')];
  const local = [message(-100, 'user', '继续'), message(-101, 'assistant', '已中止'), message(-102, 'user', '继续'), message(-103, 'assistant', '完成')];
  assert.deepEqual(plain(mergeSessionHistory(history, local).map(m => m.content)), ['继续', '已中止', '继续', '完成']);
});

test('正文与附件提示的后端广播不会重复用户消息，也不会抹掉已到达轨迹', async () => {
  const { store, emit } = fixture();
  await store.start();
  const files = [{ id: 'a', name: 'a.pdf', path: 'C:/a.pdf', size: 100, isImage: false, isDir: false, extension: 'pdf', previewUrl: '', status: 'ready' }];
  await store.send('claude', '检查附件', files, { role: 'assistant', content: '前文' });
  thinking(emit, 'claude');
  user(emit, 'claude', '检查附件\n\n---\n[用户附加了以下本地文件]\na.pdf');
  const runtime = store.peek('claude');
  assert.equal(runtime.messages.length, 1);
  assert.equal(runtime.messages[0].files[0].name, 'a.pdf');
  assert.equal(runtime.messages[0].quote.content, '前文');
  assert.equal(runtime.turn.thinking, '定位代码入口');
});

test('主会话与 agent 会话共享同样的视图状态机制，实时事件不会串会话', async () => {
  const { store, emit } = fixture();
  await store.start();
  user(emit, 'main-a'); thinking(emit, 'main-a', '主思考'); text(emit, 'main-a', '主输出');
  user(emit, 'claude'); thinking(emit, 'claude', 'agent 思考');
  emit('ai-finished', { session_id: 'claude', text: 'agent 完成' });
  assert.equal(store.peek('main-a').turn.loading, true);
  assert.equal(store.peek('main-a').turn.streamingAnswer, '主输出');
  assert.equal(store.peek('claude').turn.loading, false);
  assert.equal(store.peek('claude').messages.at(-1).content, 'agent 完成');
  tool(emit, 'tool-only');
  assert.equal(store.peek('tool-only').turn.loading, true);
});

test('旧版无 session_id 的事件回退到活跃主对话，同屏和单窗格仍可显示', async () => {
  const { store, emit } = fixture({ activeMainId: 'main-a' });
  await store.start();
  emit('sync-chat-message', { role: 'user', content: '兼容旧事件' });
  emit('ai-thinking', '旧版思考');
  emit('ai-answer-delta', { text: '旧版增量回复' });
  assert.equal(store.peek('main-a').turn.thinking, '旧版思考');
  emit('ai-finished', { text: '旧版最终回复' });
  assert.equal(store.peek('main-a').messages.at(-1).content, '旧版最终回复');
  assert.equal(store.peek('main-a').messages.at(-1).session_id, 'main-a');
  assert.equal(store.peek('main-a').turn.loading, false);
});

test('独立窗口发送消息按槽位锁定内置智能体，不受历史串台 agent_id 影响', async () => {
  const { store, calls } = fixture({
    find: id => ({ id, slot: 'claude', agent_id: 'builtin-dsh', model: 'sonnet' }),
  });
  await store.send('claude-polluted', '你好');
  const sendCall = calls.find(c => c.cmd === 'send_to_ai');
  assert.ok(sendCall, '必须触发 send_to_ai');
  assert.equal(sendCall.args.targetAgentId, 'builtin-claude');
  assert.equal(sendCall.args.collaborationEnabled, false);
});

test('旧发送请求在下一回合开始后失败，不能覆盖新的运行状态', async () => {
  const pending=[];
  const {store,emit}=fixture({send:()=>new Promise((resolve,reject)=>pending.push({resolve,reject}))});
  await store.start();
  const old=store.send('claude','first');
  emit('ai-finished',{session_id:'claude',text:'first completed'});
  const next=store.send('claude','second');
  thinking(emit,'claude','second thinking');
  pending[0].reject(Error('old failure'));
  await old;
  const runtime=store.peek('claude');
  assert.equal(runtime.turn.loading,true);
  assert.equal(runtime.turn.thinking,'second thinking');
  assert.ok(!runtime.messages.some(m=>m.content.includes('old failure')));
  pending[1].resolve();
  await next;
});

test('迟到的 orchestrated 返回不清空下一回合轨迹', async () => {
  const pending=[];
  const {store,emit}=fixture({send:()=>new Promise(resolve=>pending.push(resolve))});
  await store.start();
  const old=store.send('main-a','first');
  emit('ai-finished',{session_id:'main-a',text:'done'});
  const next=store.send('main-a','second');
  thinking(emit,'main-a','second thinking');
  pending[0]({orchestrated:true});
  await old;
  assert.equal(store.peek('main-a').turn.loading,true);
  assert.equal(store.peek('main-a').turn.thinking,'second thinking');
  pending[1]();
  await next;
});

test('删除会话后迟到的发送失败、最终回复与授权事件都不能复活它',async()=>{
  let reject;
  const {store,emit}=fixture({send:()=>new Promise((_,r)=>{reject=r;})});
  await store.start();
  const sending=store.send('claude','old');
  store.remove('claude');
  reject(Error('late')); await sending;
  emit('ai-finished',{session_id:'claude',text:'late'});
  emit('ai-tool-confirm',{session_id:'claude',id:'late-confirm'});
  assert.equal(store.peek('claude'),undefined);
});

test('会话运行时并发 start 等待完整监听注册，stop 释放迟到监听',async()=>{
  let unblock;
  const {store,handlers}=fixture({listen:event=>event==='ai-started'
    ? new Promise(resolve=>{unblock=resolve;}) : Promise.resolve()});
  const a=store.start();
  let ready=false;
  const b=store.start().then(()=>{ready=true;});
  await new Promise(setImmediate);
  assert.equal(ready,false);
  store.stop();
  unblock();
  await Promise.all([a,b]);
  assert.equal(handlers.size,0);
});

test('监听注册失败时释放已注册的部分，后续可以重试',async()=>{
  let fail=true;
  const {store,handlers}=fixture({listen:async event=>{
    if(fail&&event==='ai-thinking'){fail=false;throw Error('listen failed');}
  }});
  await assert.rejects(store.start(),/listen failed/);
  assert.equal(handlers.size,0);
  await store.start();
  assert.ok(handlers.has('ai-finished'));
  store.stop();
  assert.equal(handlers.size,0);
});

test('迟到工具更新不会让会话原始工具记录回退，最终回复的两种轨迹一致', async () => {
  const { store, emit } = fixture();
  await store.start();
  user(emit, 'claude');
  const base = { session_id: 'claude', id: 'one', tool_name: 'run_command', summary: '执行' };
  emit('ai-tool-event', { ...base, status: 'completed', output: 'finished', exit_code: 0, approved: false });
  emit('ai-tool-event', { ...base, status: 'running', output: 'partial', exit_code: 1, approved: true, path: 'file' });
  const runtime = store.peek('claude');
  const event = runtime.turn.toolEvents[0];
  assert.equal(event.status, 'completed');
  assert.equal(event.output, 'finished');
  assert.equal(event.exit_code, 0);
  assert.equal(event.approved, false);
  assert.equal(event.path, 'file');
  emit('ai-finished', { session_id: 'claude', text: '完成' });
  assert.equal(runtime.messages[1].toolEvents[0].status, 'completed');
  assert.equal(runtime.messages[1].activity[0].tool.output, runtime.messages[1].toolEvents[0].output);
});

test('中止时会话消息的兼容工具快照和活动轨迹均标记未结束的工具为中断', async () => {
  const { store, emit } = fixture();
  await store.start();
  user(emit, 'claude');
  emit('ai-tool-event', { session_id: 'claude', id: 'running', tool_name: 'read_file', status: 'running', summary: '读取' });
  tool(emit, 'claude');
  emit('ai-error', { session_id: 'claude', aborted: true, message: '已取消' });
  const message = store.peek('claude').messages[1];
  assert.deepEqual(plain(message.toolEvents.map(item => item.status)), ['interrupted', 'completed']);
  assert.deepEqual(plain(message.activity.map(item => item.tool.status)), ['interrupted', 'completed']);
});

test('主聊天捕获中断轨迹时兼容工具快照同步终态', () => {
  const pinia = createPinia();
  const chat = load('src/stores/chat.ts').useChatStore(pinia);
  const tool = { id: 'run', tool_name: 'run_command', status: 'running', summary: '进行中' };
  chat.activity.upsertTool(tool);
  const reply = chat.addMessage('assistant', '已中止', undefined, undefined, [tool]);
  chat.captureActivity(reply, 'aborted');
  assert.equal(reply.toolEvents[0].status, 'interrupted');
  assert.equal(reply.activity[0].tool.status, 'interrupted');
});

test('Dashboard 活跃主会话与后台主会话统一使用不回退的工具事件合并', () => {
  const component = fs.readFileSync(path.join(root, 'src/components/Dashboard.vue'), 'utf8');
  const script = component.match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1];
  const parsed = ts.createSourceFile('Dashboard.ts', script, ts.ScriptTarget.Latest, true);
  const declaration = parsed.statements.find(node => ts.isFunctionDeclaration(node) && node.name?.text === 'upsertToolEvent');
  const exports = {};
  const activity = load('src/services/agentActivity.ts');
  const toolEvents = { value: [] };
  const chat = { activity: activity.createAgentActivity() };
  vm.runInNewContext(ts.transpileModule(declaration.getText(parsed) + '\nexports.upsert = upsertToolEvent;', {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText, { exports, toolEvents, chat, upsertToolSnapshot: activity.upsertToolSnapshot });
  const base = { id: 'x', tool_name: 'read_file', summary: '读取' };
  exports.upsert({ ...base, status: 'completed', output: 'done' });
  exports.upsert({ ...base, status: 'waiting', output: 'old' });
  assert.equal(toolEvents.value[0].status, 'completed');
  assert.equal(toolEvents.value[0].output, 'done');
  assert.match(script, /upsertToolSnapshot\(turn.toolEvents, payload\)/);
});

test('后端只返回最近历史时，相同文字的旧回合和新回合按数据库 ID 对齐', () => {
  const { mergeSessionHistory } = load('src/services/sessionHistory.ts');
  const base = Date.now() - 10000;
  const make = (id, role, content, trace) => ({ id, role, content, timestamp: base + id * 1000, thinking: trace });
  const local = [make(1, 'user', '继续'), make(2, 'assistant', '完成', '旧轨迹'),
    make(3, 'user', '继续'), make(4, 'assistant', '完成', '新轨迹')];
  const recentHistory = [make(3, 'user', '继续'), make(4, 'assistant', '完成')];
  const merged = mergeSessionHistory(recentHistory, local);
  assert.deepEqual(plain(merged.map(m => m.id)), [1, 2, 3, 4]);
  assert.equal(merged[1].thinking, '旧轨迹');
  assert.equal(merged[3].thinking, '新轨迹');
});

test('不重叠的历史分页仍按持久化 ID 排列，不将更早的本地消息放到末尾', () => {
  const { mergeSessionHistory } = load('src/services/sessionHistory.ts');
  const make = (id, content) => ({ id, role: 'assistant', content, timestamp: id });
  const merged = mergeSessionHistory([make(100, '最近')], [make(1, '之前')]);
  assert.deepEqual(plain(merged.map(m => m.id)), [1, 100]);
});

test('几小时前的相同回复不能吞掉新产生的本地消息', () => {
  const { mergeSessionHistory } = load('src/services/sessionHistory.ts');
  const now = Date.now();
  const saved = { id: 20, role: 'assistant', content: '完成', timestamp: now - 3600_000 };
  const live = { id: -1, role: 'assistant', content: '完成', timestamp: now, thinking: '新轨迹' };
  const merged = mergeSessionHistory([saved], [live]);
  assert.deepEqual(plain(merged.map(m => m.id)), [20, -1]);
  assert.equal(merged[1].thinking, '新轨迹');
});

test('临时消息使用独立负 ID，和后端大量历史产生的正 ID 不冲突', async () => {
  const { store, emit } = fixture({ history: async () => [{ id: 1000000, role: 'assistant', content: '旧回复', created_at: 100 }] });
  await store.start();
  await store.load('claude');
  user(emit, 'claude', '新请求');
  emit('ai-finished', { session_id: 'claude', text: '新回复' });
  const ids = store.peek('claude').messages.map(m => m.id);
  assert.equal(ids[0], 1000000);
  assert.ok(ids.slice(1).every(id => id < 0));
  assert.equal(new Set(ids).size, ids.length);
});

test('相同正文的本地临时消息不能抢占后面已知数据库 ID 的精确匹配', () => {
  const { mergeSessionHistory } = load('src/services/sessionHistory.ts');
  const now = Date.now();
  const temporary = { id: -1, role: 'assistant', content: '完成', timestamp: now - 1000, thinking: '本地独有' };
  const saved = { id: 22, role: 'assistant', content: '完成', timestamp: now };
  const localSaved = { ...saved, thinking: '已保存轨迹' };
  const merged = mergeSessionHistory([saved], [temporary, localSaved]);
  assert.deepEqual(plain(merged.map(m => m.id)), [-1, 22]);
  assert.equal(merged[0].thinking, '本地独有');
  assert.equal(merged[1].thinking, '已保存轨迹');
});
