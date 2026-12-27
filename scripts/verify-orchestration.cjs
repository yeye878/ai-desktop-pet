const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const ts = require('typescript');
const { createPinia, setActivePinia } = require('pinia');
const root = path.resolve(__dirname, '..');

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

const terminal = ['succeeded', 'failed', 'review_failed', 'cancelled'];

function snapshot(overrides = {}) {
  return {
    task_id: 'task-1', session_id: 'session-main', original_request: '修复记忆库 bug',
    task_revision: 1, run_id: 'run-1', state: 'executing', state_revision: 3,
    policy: { difficulty: 'L2', risk: 'R1', force_review: true, max_rework: 2, max_agent_invocations: 20, rule_hits: [], policy_version: 1 },
    usage_stats: { agent_invocations: 2, tool_calls: 1 },
    final_artifact_set_id: null, status_message: '',
    nodes: [
      { node_id: 'assess', kind: 'assess', state: 'completed' },
      { node_id: 'work-1', kind: 'work', state: 'running', rework_round: 0 },
      { node_id: 'review-final', kind: 'review', state: 'pending' },
    ],
    artifacts: [], reviews: [], latest_seq: 5,
    ...overrides,
  };
}

function textApproval() {
  const manifest = { artifact_set_id: 'art-1', task_revision: 1, revision: 2, content_hash: 'hash-2' };
  const run = snapshot({
    state: 'waiting_input', reason_code: 'user_confirmation_required', artifacts: [manifest],
    reviews: [{ task_revision: 1, artifact_set_id: 'art-1', artifact_hash: 'hash-2', verdict: 'pass', issues: [] }],
  });
  const event = {
    type: 'run.waiting_input', event_id: 'ev-5', seq: 5, state_revision: 3,
    run_id: run.run_id, task_id: run.task_id, session_id: run.session_id,
    payload: {
      reason_code: run.reason_code, text_only: true, criteria: ['approval'], requirements: ['确认文案'],
      task_revision: 1, artifact_set_id: 'art-1', artifact_revision: 2, artifact_hash: 'hash-2',
    },
  };
  return { manifest, run, event };
}

test('只有同一任务当前版本的待验收事件可以确认，过期审核和有改动的草稿不能代签', () => {
  const { pendingTextApproval } = load('src/services/orchestration.ts', { '@tauri-apps/api/core': {} });
  const { manifest, run, event } = textApproval();
  assert.equal(pendingTextApproval(run, [event]).requirements[0], '确认文案');
  for (const patch of [
    { state: 'cancelled' }, { state_revision: 4 }, { task_revision: 2 }, { latest_seq: 6 },
    { run_id: 'other' }, { task_id: 'other' }, { session_id: 'other' }, { reviews: [] },
    { reviews: [{ ...run.reviews[0], verdict: 'rework' }] },
    { reviews: [{ ...run.reviews[0], artifact_hash: 'stale' }] },
    { artifacts: [{ ...manifest, revision: 3 }] },
    { artifacts: [...run.artifacts, { ...manifest, revision: 3 }] },
  ]) assert.equal(pendingTextApproval({ ...run, ...patch }, [event]), null, JSON.stringify(patch));
  for (const patch of [
    { text_only: false }, { requirements: [] }, { criteria: [null] }, { artifact_hash: 'stale' },
    { artifact_revision: 1 }, { artifact_set_id: 'other' }, { reason_code: 'other' },
  ]) assert.equal(pendingTextApproval(run, [{ ...event, payload: { ...event.payload, ...patch } }]), null, JSON.stringify(patch));
  for (const type of ['workspace.merged', 'workspace.drafts_retained']) {
    assert.equal(pendingTextApproval(run, [{ run_id: run.run_id, type }, event]), null);
  }
  assert.ok(pendingTextApproval({ ...run, policy: { force_review: false }, reviews: [] }, [event]));
});

test('预览绑定交付清单，只有主动确认才发送原版本、哈希与验收请求', async () => {
  const { manifest, run, event } = textApproval();
  const calls = [];
  let preview = { manifest, delivery_text: '最终文案', items: [{ id: 'reply', content: '内部封套' }] };
  const service = load('src/services/orchestration.ts', { '@tauri-apps/api/core': {
    invoke: async (cmd, args) => { calls.push({ cmd, ...args }); return preview; },
  } });
  const approval = service.pendingTextApproval(run, [event]);
  assert.equal(await service.previewOrchestrationText(approval), '最终文案');
  for (const patch of [{ content_hash: 'other' }, { revision: 1 }, { task_revision: 2 }, { artifact_set_id: 'other' }]) {
    preview.manifest = { ...manifest, ...patch };
    await assert.rejects(service.previewOrchestrationText(approval));
  }
  preview = { manifest, delivery_text: null, items: [{ id: 'reply', content: '仅供诊断' }] };
  await assert.rejects(service.previewOrchestrationText(approval));
  assert.ok(calls.every(c => c.cmd === 'get_orchestration_artifact'));
  await service.confirmOrchestrationText(approval);
  assert.deepEqual(calls.at(-1), {
    cmd: 'confirm_orchestration_text', runId: 'run-1', expectedRevision: 3,
    artifactSetId: 'art-1', artifactRevision: 2, artifactHash: 'hash-2',
  });
});

test('只展示当前任务保留的草稿，忽略无效路径和其它运行的迟到事件', () => {
  const service = load('src/services/orchestration.ts', { '@tauri-apps/api/core': {} });
  const row = { node_id: 'work-1', path: 'D:/draft' };
  const event = { type: 'workspace.drafts_retained', run_id: 'run-1', payload: { draft_paths: [row, null, {}] } };
  const paths = service.retainedDrafts('run-1', [{ ...event, run_id: 'run-2' }, event]);
  assert.deepEqual(JSON.parse(JSON.stringify(paths)), [row]);
  assert.ok(service.REASON_CODE_MESSAGES.workspace_snapshot_changed.includes('未回写'));
  assert.ok(service.REASON_CODE_MESSAGES.workspace_base_changed.includes('未回写'));
  assert.equal(service.ROLE_KIND_LABELS.validate, '只读补证');
});

test('任务卡显示纯集成返工的轮次，区分只读补证、质量返工与复核', t => {
  const vue = require('vue');
  const { parse, compileScript } = require('vue/compiler-sfc');
  const { descriptor } = parse(fs.readFileSync(path.join(root, 'src/components/OrchestrationTaskCard.vue'), 'utf8'));
  const code = ts.transpileModule(compileScript(descriptor, { id: 'test' }).content, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText;
  const run = vue.reactive(snapshot({ state: 'integrating' }));
  run.nodes.push({ kind: 'integrate', rework_round: 1 });
  const streams = vue.reactive([]);
  const store = { activeRun: () => run, streams: () => streams };
  const modules = {
    vue, '../services/orchestration': load('src/services/orchestration.ts', { '@tauri-apps/api/core': {} }),
    '../stores/orchestration': { useOrchestrationStore: () => store },
  };
  const exports = {};
  vm.runInNewContext(code, { exports, require: name => modules[name] ?? {} });
  const scope = vue.effectScope();
  t.after(() => scope.stop());
  const card = scope.run(() => exports.default.setup({ sessionId: run.session_id }, { expose() {} }));
  assert.ok(card.reworkHint.value.includes('1/2'));
  assert.doesNotMatch(card.reworkHint.value, /0 项/);
  run.reviews.push({ verdict: 'rework', issues: [{ severity: 'major' }, { severity: 'minor' }] });
  assert.match(card.reworkHint.value, /1 项/);
  run.state = 'executing';
  streams.push({ roleKind: 'validate', status: 'running' });
  assert.match(card.stageHint.value, /只读/);
  assert.match(card.streamPlaceholder('validate'), /只读/);
  assert.equal(card.reworkHint.value, '');
  streams[0].status = 'completed';
  run.invocations = [{ role_kind: 'validate', finished_at_ms: null }];
  assert.match(card.stageHint.value, /只读/);
  run.invocations[0].finished_at_ms = 321;
  assert.doesNotMatch(card.stageHint.value, /只读/);
  run.state = 'reviewing';
  assert.equal(card.reworkHint.value, '');
});

test('详情切换后忽略旧预览与旧事件，双击只确认一次，失败时脱敏并要求刷新', async t => {
  const vue = require('vue');
  const { parse, compileScript } = require('vue/compiler-sfc');
  const { descriptor } = parse(fs.readFileSync(path.join(root, 'src/components/OrchestrationDetailPanel.vue'), 'utf8'));
  const code = ts.transpileModule(compileScript(descriptor, { id: 'test' }).content, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText;
  const { manifest, run, event } = textApproval();
  const store = vue.reactive({
    runs: { 'run-1': run, 'run-2': { ...run, run_id: 'run-2' } },
    detailRunId: 'run-1', refresh: async () => {},
  });
  const requests = [];
  const service = load('src/services/orchestration.ts', { '@tauri-apps/api/core': {
    invoke: (cmd, args) => new Promise((resolve, reject) => requests.push({ cmd, args, resolve, reject })),
  } });
  const modules = {
    vue, '../services/orchestration': service, '../stores/orchestration': { useOrchestrationStore: () => store },
  };
  const exports = {};
  vm.runInNewContext(code, { exports, require: name => modules[name] ?? {} });
  const scope = vue.effectScope();
  t.after(() => scope.stop());
  const panel = scope.run(() => exports.default.setup({}, { expose() {} }));
  const settle = () => new Promise(resolve => setImmediate(resolve));
  requests.shift().resolve([event]);
  await settle();
  const oldPreview = requests.shift();
  store.detailRunId = 'run-2';
  await settle();
  const staleEvents = requests.shift();
  store.detailRunId = 'run-1';
  await settle();
  requests.shift().resolve([event]);
  await settle();
  requests.shift().resolve({ manifest, delivery_text: '当前文本' });
  await settle();
  oldPreview.resolve({ manifest, delivery_text: '旧文本' });
  staleEvents.resolve([{ ...event, run_id: 'run-2' }]);
  await settle();
  assert.equal(panel.preview.value, '当前文本');
  assert.equal(panel.events.value.length, 1);
  const action = panel.acceptText();
  await panel.acceptText();
  assert.equal(requests.length, 1);
  assert.equal(requests[0].cmd, 'confirm_orchestration_text');
  requests.shift().reject('token=FAKE_ONLY');
  await action;
  assert.ok(panel.confirmError.value.includes('[已脱敏]'));
  await panel.acceptText();
  assert.equal(requests.length, 0);
});

function fixture(commands = {}) {
  const handlers = new Map();
  const calls = [];
  let mode = 'direct';
  let current = snapshot();
  const mocks = {
    '@tauri-apps/api/core': { invoke: async (cmd, args) => {
      calls.push({ cmd, args });
      if (commands[cmd]) return commands[cmd](args);
      if (cmd === 'get_orchestration_mode') return mode;
      if (cmd === 'set_orchestration_mode') { mode = args.mode; return mode; }
      if (cmd === 'get_orchestrated_run') return current;
      if (cmd === 'list_orchestrated_runs') return [{ run_id: current.run_id, task_id: current.task_id, state: current.state, state_revision: current.state_revision, status_message: '', created_at: 1, updated_at: 2, request: current.original_request }];
      if (cmd === 'cancel_orchestrated_run') { current = { ...current, state: 'cancelling' }; return true; }
      if (cmd === 'get_orchestration_events') return [];
      return null;
    } },
    '@tauri-apps/api/event': { listen: async (event, handler) => {
      handlers.set(event, handler);
      return () => handlers.delete(event);
    } },
  };
  const pinia = createPinia();
  setActivePinia(pinia);
  const store = load('src/stores/orchestration.ts', mocks).useOrchestrationStore(pinia);
  const emit = (event, payload) => { assert.ok(handlers.has(event), event); handlers.get(event)({ payload }); };
  const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
  return { store, emit, calls, wait, setSnapshot: next => { current = next; }, getMode: () => mode };
}

test('模式默认 direct，可切换 adaptive 并持久化', async () => {
  const { store, calls } = fixture();
  await store.start();
  assert.equal(store.mode, 'direct');
  await store.setMode('adaptive');
  assert.equal(store.mode, 'adaptive');
  assert.ok(calls.some(c => c.cmd === 'set_orchestration_mode' && c.args.mode === 'adaptive'));
});

test('run-started 与事件驱动快照刷新，终态后 isRunning=false', async () => {
  const { store, emit, wait, setSnapshot } = fixture();
  await store.start();
  await store.setMode('adaptive');
  emit('orchestration-run-started', { session_id: 'session-main', task_id: 'task-1', run_id: 'run-1' });
  await wait(350);
  assert.equal(store.activeRun('session-main')?.run_id, 'run-1');
  assert.equal(store.isRunning('session-main'), true);
  setSnapshot(snapshot({ state: 'succeeded', state_revision: 9, final_artifact_set_id: 'art-1' }));
  emit('orchestration-run-finished', { run_id: 'run-1' });
  await wait(350);
  assert.equal(store.isRunning('session-main'), false);
  assert.equal(store.activeRun('session-main')?.state, 'succeeded');
});

test('取消携带当前 state_revision（幂等取消协议）', async () => {
  const { store, emit, wait, calls } = fixture();
  await store.start();
  emit('orchestration-run-started', { session_id: 'session-main', task_id: 'task-1', run_id: 'run-1' });
  await wait(350);
  await store.cancel('run-1');
  const cancel = calls.find(c => c.cmd === 'cancel_orchestrated_run');
  assert.equal(cancel.args.runId, 'run-1');
  assert.equal(cancel.args.expectedRevision, 3);
});

test('重新执行遇到过期版本时刷新受阻任务并保留错误，不能自动按新版本再执行', async () => {
  const { store, setSnapshot, calls } = fixture({
    resume_orchestrated_run: () => { throw new Error('版本过期'); },
  });
  setSnapshot(snapshot({ state: 'blocked', state_revision: 7 }));
  await store.bindSession('session-main');
  setSnapshot(snapshot({ state: 'blocked', state_revision: 8, status_message: '请重新核对' }));
  await assert.rejects(store.resume('run-1'), /版本过期/);
  assert.equal(store.activeRun('session-main').state_revision, 8);
  assert.equal(store.activeRun('session-main').status_message, '请重新核对');
  const attempts = calls.filter(c => c.cmd === 'resume_orchestrated_run');
  assert.deepEqual(attempts.map(c => [c.args.runId, c.args.expectedRevision]), [['run-1', 7]]);
});

test('待用户确认、执行中、已结束或未加载的任务不能通过重新执行绕过状态检查', async () => {
  const { store, setSnapshot, calls } = fixture();
  for (const state of ['waiting_input', 'executing', ...terminal]) {
    setSnapshot(snapshot({ state }));
    await store.bindSession('session-main');
    await assert.rejects(store.resume('run-1'), /仅受阻或中断/);
  }
  await assert.rejects(store.resume('missing'), /仅受阻或中断/);
  assert.equal(calls.some(c => c.cmd === 'resume_orchestrated_run'), false);
});

test('另一窗口已重新执行时，过期请求刷新原任务并绑定到已有的新运行', async () => {
  let original = snapshot({ state: 'interrupted', state_revision: 6 });
  const next = snapshot({ task_id: 'task-2', run_id: 'run-2' });
  const { store, calls } = fixture({
    list_orchestrated_runs: () => original.state === 'cancelled' ? [next, original] : [original],
    get_orchestrated_run: ({ runId }) => runId === original.run_id ? original : next,
    resume_orchestrated_run: () => {
      original = { ...original, state: 'cancelled', state_revision: 7 };
      throw new Error('已有更新的任务');
    },
  });
  await store.bindSession('session-main');
  await assert.rejects(store.resume(original.run_id), /已有更新的任务/);
  assert.equal(store.runs[original.run_id].state, 'cancelled');
  assert.equal(store.activeRun('session-main').run_id, next.run_id);
  assert.equal(calls.filter(c => c.cmd === 'resume_orchestrated_run').length, 1);
});

test('受阻和中断任务重新执行后更新当前会话、新旧快照，保留其他会话', async () => {
  for (const state of ['blocked', 'interrupted']) {
    const original = snapshot({ state, state_revision: 9 });
    const next = snapshot({ task_id: 'task-2', run_id: 'run-2', state: 'queued', state_revision: 1 });
    const other = snapshot({ task_id: 'task-3', run_id: 'run-3', session_id: 'session-other' });
    const runs = { 'run-1': original, 'run-2': next, 'run-3': other };
    const { store, calls } = fixture({
      list_orchestrated_runs: ({ sessionId }) => [sessionId === 'session-main' ? original : other],
      get_orchestrated_run: ({ runId }) => runs[runId],
      resume_orchestrated_run: ({ runId }) => {
        runs[runId] = { ...original, state: 'cancelled', state_revision: 10 };
        return { previous_run_id: runId, task_id: next.task_id, run_id: next.run_id };
      },
    });
    await store.bindSession('session-main');
    await store.bindSession('session-other');
    const result = await store.resume('run-1');
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(result.previous_run_id, original.run_id);
    assert.equal(store.activeRun('session-main').run_id, next.run_id);
    assert.equal(store.activeRun('session-main').state, 'queued');
    assert.equal(store.isRunning('session-main'), true);
    assert.equal(store.runs['run-1'].state, 'cancelled');
    assert.equal(store.activeRun('session-other').run_id, other.run_id);
    assert.equal(calls.find(c => c.cmd === 'resume_orchestrated_run').args.expectedRevision, 9);
  }
});

test('重新执行返回前会话被清空或已切换运行时，迟到结果不能覆盖当前绑定', async () => {
  for (const clear of [false, true]) {
    let resolveResume;
    const { store, setSnapshot } = fixture({
      resume_orchestrated_run: () => new Promise(resolve => { resolveResume = resolve; }),
    });
    setSnapshot(snapshot({ state: 'blocked' }));
    await store.bindSession('session-main');
    const pending = store.resume('run-1');
    if (clear) store.clearSessions();
    else {
      setSnapshot(snapshot({ task_id: 'task-3', run_id: 'run-3' }));
      await store.bindSession('session-main');
    }
    resolveResume({ previous_run_id: 'run-1', task_id: 'task-2', run_id: 'run-2' });
    await pending;
    assert.equal(store.activeBySession['session-main'], clear ? undefined : 'run-3');
    if (clear) assert.deepEqual(Object.keys(store.runs), []);
  }
});

test('bindSession 用列表+快照补齐（窗口重载不丢任务）', async () => {
  const { store } = fixture();
  await store.start();
  await store.bindSession('session-main');
  assert.equal(store.activeRun('session-main')?.run_id, 'run-1');
  assert.equal(store.activeRun('session-main')?.state, 'executing');
});

test('终态集合与后端合同一致', () => {
  const service = load('src/services/orchestration.ts', { '@tauri-apps/api/core': { invoke: async () => null } });
  assert.deepEqual(JSON.parse(JSON.stringify(service.TERMINAL_STATES)), terminal);
  assert.equal(service.STATE_LABELS.review_failed, '审核未通过');
});

test('跨窗口模式变更广播与 clearSessions 生效', async () => {
  const { store, emit } = fixture();
  await store.start();
  emit('orchestration-mode-changed', 'adaptive');
  assert.equal(store.mode, 'adaptive');
  await store.bindSession('session-main');
  assert.ok(store.activeRun('session-main'));
  store.clearSessions();
  assert.equal(store.activeRun('session-main'), undefined);
});

test('实时收集节点过程流与派工结论并在完成后汇总挂载且剥离内部封套', async () => {
  const { store, emit } = fixture();
  await store.start();
  emit('orchestration-event', {
    run_id: 'run-live',
    type: 'assessment.completed',
    payload: {
      difficulty: 'L2',
      risk: 'R1',
      recommended_agent_id: 'builtin-codex',
      recommended_agent_name: 'codex',
      recommended_agent_avatar: '⌘',
      recommended_backend: 'codex',
      recommended_reason: '工程实现交由 Codex',
    },
  });
  assert.equal(store.handoff('run-live')?.recommendedAgentName, 'codex');

  emit('orchestration-activity', {
    session_id: 'session-main',
    run_id: 'run-live',
    node_id: 'work-1',
    role_kind: 'work',
    invocation_id: 'inv-work-1',
    attempt: 1,
    agent_id: 'builtin-codex',
    agent_name: 'codex',
    agent_avatar: '⌘',
    backend: 'codex',
    kind: 'started',
  });
  emit('orchestration-activity', {
    session_id: 'session-main',
    run_id: 'run-live',
    node_id: 'work-1',
    role_kind: 'work',
    invocation_id: 'inv-work-1',
    attempt: 1,
    agent_id: 'builtin-codex',
    agent_name: 'codex',
    agent_avatar: '⌘',
    backend: 'codex',
    kind: 'thinking',
    text: '先检查代码位置',
  });
  emit('orchestration-activity', {
    session_id: 'session-main',
    run_id: 'run-live',
    node_id: 'work-1',
    role_kind: 'work',
    invocation_id: 'inv-work-1',
    attempt: 1,
    agent_id: 'builtin-codex',
    agent_name: 'codex',
    agent_avatar: '⌘',
    backend: 'codex',
    kind: 'tool',
    tool: { id: 't1', tool_name: 'read_file', status: 'completed', summary: '读取文件', path: 'src/main.rs' },
  });
  emit('orchestration-activity', {
    session_id: 'session-main',
    run_id: 'run-live',
    node_id: 'work-1',
    role_kind: 'work',
    invocation_id: 'inv-work-1',
    attempt: 1,
    agent_id: 'builtin-codex',
    agent_name: 'codex',
    agent_avatar: '⌘',
    backend: 'codex',
    kind: 'text',
    text: '已完成修复。\n\n```json\n{"summary":"修复完成","artifacts":[]}\n```',
  });
  emit('orchestration-activity', {
    session_id: 'session-main',
    run_id: 'run-live',
    node_id: 'work-1',
    role_kind: 'work',
    invocation_id: 'inv-work-1',
    attempt: 1,
    agent_id: 'builtin-codex',
    agent_name: 'codex',
    agent_avatar: '⌘',
    backend: 'codex',
    kind: 'completed',
  });

  const streams = store.streams('run-live');
  assert.equal(streams.length, 1);
  assert.equal(streams[0].status, 'completed');
  assert.equal(streams[0].items.at(-1).text, '已完成修复。');
  const combined = store.buildRunActivity('run-live', '已完成修复。');
  assert.ok(combined.some(item => item.kind === 'tool' && item.tool.tool_name === 'read_file'));
  assert.ok(!combined.some(item => item.kind === 'text' && item.text.includes('"artifacts"')));
});

test('取消遇到过期 state_revision 返回 false 时自动刷新并用最新 revision 重试', async () => {
  const handlers = new Map();
  const cancelRevs = [];
  let current = snapshot({ state: 'executing', state_revision: 3 });
  const mocks = {
    '@tauri-apps/api/core': { invoke: async (cmd, args) => {
      if (cmd === 'get_orchestration_mode') return 'adaptive';
      if (cmd === 'get_orchestrated_run') return current;
      if (cmd === 'cancel_orchestrated_run') {
        cancelRevs.push(args.expectedRevision);
        if (args.expectedRevision < current.state_revision) return false;
        current = { ...current, state: 'cancelling', state_revision: current.state_revision + 1 };
        return true;
      }
      return null;
    } },
    '@tauri-apps/api/event': { listen: async (event, handler) => {
      handlers.set(event, handler);
      return () => handlers.delete(event);
    } },
  };
  const pinia = createPinia();
  setActivePinia(pinia);
  const store = load('src/stores/orchestration.ts', mocks).useOrchestrationStore(pinia);
  await store.start();
  await store.refresh('run-1');
  // 后端已推进到 revision=5，前端本地仍停在 revision=3
  current = snapshot({ state: 'validating', state_revision: 5 });
  const ok = await store.cancel('run-1');
  assert.equal(ok, true);
  assert.deepEqual(cancelRevs, [3, 5]);
  assert.equal(store.runs['run-1'].state, 'cancelling');
});

test('blocked / waiting_input / interrupted 态下 isRunning 返回 false，不锁死输入框', async () => {
  const { store, emit, wait, setSnapshot } = fixture();
  await store.start();
  emit('orchestration-run-started', { session_id: 'session-main', task_id: 'task-1', run_id: 'run-1' });
  await wait(350);
  assert.equal(store.isRunning('session-main'), true);

  for (const state of ['blocked', 'waiting_input', 'interrupted']) {
    setSnapshot(snapshot({ state, state_revision: 6, status_message: '等待补充' }));
    await store.refresh('run-1');
    assert.equal(store.isRunning('session-main'), false, `${state} 不应锁死输入`);
  }
});

const diagnostics = {
  plan: {
    planned: false,
    nodes: ['work-1'],
    decision: 'fallback_single',
    reason_code: 'unknown_dependency',
    invalid_fields: ['nodes[1].dependencies[0]'],
    repair_attempts: 1,
    plan_version: 1,
    force_review: true,
    remaining_invocations: 29,
  },
  reason_code: 'unknown_dependency',
  remaining_invocations: 29,
  invocations: [
    {
      invocation_id: 'inv-assess', node_id: 'assess', attempt: 1, role_kind: 'assess', backend: 'direct_api',
      started_at_ms: 1700000000000, finished_at_ms: 1700000002500, duration_ms: 2500,
      error_kind: null, status_code: null, error: null, attempts_used: 1, tool_execution_started: false, retry_after_ms: null,
    },
    {
      invocation_id: 'inv-work-1', node_id: 'work-1', attempt: 1, role_kind: 'work', backend: 'codex',
      started_at_ms: 1700000003000, finished_at_ms: null, duration_ms: null,
      error_kind: 'rate_limited', status_code: 429, error: 'upstream 429', attempts_used: 2, tool_execution_started: true, retry_after_ms: 1500,
    },
  ],
};

test('新快照诊断字段经 refresh/事件/终态刷新后保留，且不破坏 isRunning', async () => {
  const { store, emit, wait, setSnapshot } = fixture();
  await store.start();

  // 1) run-started 触发的 refresh 保留 plan/reason_code/remaining_invocations/invocations。
  setSnapshot(snapshot({ ...diagnostics, state: 'executing', state_revision: 5, latest_seq: 8 }));
  emit('orchestration-run-started', { session_id: 'session-main', task_id: 'task-1', run_id: 'run-1' });
  await wait(350);
  let run = store.activeRun('session-main');
  assert.equal(run.plan.decision, 'fallback_single');
  assert.equal(run.plan.reason_code, 'unknown_dependency');
  assert.deepEqual(JSON.parse(JSON.stringify(run.plan.nodes)), ['work-1']);
  assert.equal(run.reason_code, 'unknown_dependency');
  assert.equal(run.remaining_invocations, 29);
  assert.equal(run.invocations.length, 2);
  assert.equal(run.invocations[0].duration_ms, 2500);
  assert.equal(run.invocations[1].error_kind, 'rate_limited');
  assert.equal(run.invocations[1].status_code, 429);
  assert.equal(run.invocations[1].tool_execution_started, true);
  assert.equal(run.invocations[1].retry_after_ms, 1500);
  assert.equal(store.isRunning('session-main'), true);

  // 2) 生命周期事件触发的 scheduleRefresh 后仍保留（后端推进 reason_code / 预算）。
  setSnapshot(snapshot({ ...diagnostics, reason_code: 'budget_exhausted', remaining_invocations: 4, state: 'validating', state_revision: 6, latest_seq: 9 }));
  emit('orchestration-event', {
    event_id: 'evt-plan', session_id: 'session-main', task_id: 'task-1', run_id: 'run-1', node_id: 'plan', invocation_id: 'inv-plan',
    attempt: 1, seq: 9, state_revision: 6, type: 'plan.completed',
    payload: { decision: 'fallback_single', reason_code: 'budget_exhausted' }, created_at: 1,
  });
  await wait(350);
  run = store.activeRun('session-main');
  assert.equal(run.plan.decision, 'fallback_single');
  assert.equal(run.reason_code, 'budget_exhausted');
  assert.equal(run.remaining_invocations, 4);
  assert.equal(run.invocations.length, 2);
  assert.equal(run.state, 'validating');
  assert.equal(store.isRunning('session-main'), true);

  // 3) 终态与新字段并存：isRunning=false，但诊断字段不丢。
  setSnapshot(snapshot({
    ...diagnostics, state: 'succeeded', state_revision: 12, latest_seq: 20,
    final_artifact_set_id: 'art-1', reason_code: 'unknown_dependency', remaining_invocations: 27,
  }));
  emit('orchestration-run-finished', { run_id: 'run-1', session_id: 'session-main' });
  await wait(400);
  run = store.activeRun('session-main');
  assert.equal(store.isRunning('session-main'), false);
  assert.equal(run.state, 'succeeded');
  assert.equal(run.plan.decision, 'fallback_single');
  assert.equal(run.reason_code, 'unknown_dependency');
  assert.equal(run.remaining_invocations, 27);
  assert.equal(run.invocations.length, 2);
  assert.equal(run.invocations[1].attempts_used, 2);

  // 4) 终态之后再有事件刷新：不倒退状态，新字段依旧保留。
  emit('orchestration-event', { event_id: 'evt-late', run_id: 'run-1', type: 'run.succeeded', payload: {}, seq: 21 });
  await wait(350);
  run = store.activeRun('session-main');
  assert.equal(run.plan.decision, 'fallback_single');
  assert.equal(run.remaining_invocations, 27);
  assert.equal(run.invocations.length, 2);
  assert.equal(store.isRunning('session-main'), false);
});

test('旧快照缺少新字段时 store 仍可刷新，随后可接收带诊断字段的快照', async () => {
  const { store, setSnapshot } = fixture();
  await store.start();
  // 旧后端/旧任务：snapshot 没有 plan/reason_code/remaining_invocations/invocations。
  await store.refresh('run-1');
  const legacy = store.runs['run-1'];
  assert.equal(legacy.state, 'executing');
  assert.equal(legacy.plan, undefined);
  assert.equal(legacy.reason_code, undefined);
  assert.equal(legacy.remaining_invocations, undefined);
  assert.equal(legacy.invocations, undefined);
  assert.equal(store.isRunning('session-main'), false); // 未绑定会话，不误报运行

  setSnapshot(snapshot({
    plan: { decision: 'fallback_single', reason_code: 'unknown_dependency' },
    reason_code: 'unknown_dependency', remaining_invocations: 29, invocations: [],
  }));
  await store.refresh('run-1');
  assert.equal(store.runs['run-1'].plan.decision, 'fallback_single');
  assert.equal(store.runs['run-1'].remaining_invocations, 29);
  assert.deepEqual(JSON.parse(JSON.stringify(store.runs['run-1'].invocations)), []);
});

test('任务卡/详情的原因与计时文案映射齐全，回退优先级与脱敏正确，并实际读取新诊断字段', () => {
  const service = load('src/services/orchestration.ts', { '@tauri-apps/api/core': { invoke: async () => null } });
  assert.equal(service.PLAN_REASON_LABELS.unknown_dependency, '计划中有一个未定义的依赖');
  const expected = {
    review_invalid: '审核报告无效，成果已保存',
    delivery_text_missing: '交付正文缺失，已保留现有成果，请查看详情',
    rework_unchanged: '连续两次审核发现相同的重大问题，产物和证据均未变化，已停止返工',
    read_only_backend_unavailable: '当前没有可用的只读评估服务，请求已保存，尚未执行',
    external_action_requires_review: '高影响外部操作需要预审，当前尚未执行',
    draft_only_not_applied: '已生成候选草稿，尚未应用到工作区',
    budget_exhausted: '剩余调用额度不足，已保留现有成果',
    assessment_invalid: '评估输出无效，已停止',
    assessment_failed: '评估服务不可用，请求已保存',
    review_unavailable: '审核服务不可用，成果已保存',
  };
  for (const [code, text] of Object.entries(expected)) {
    assert.equal(service.REASON_CODE_MESSAGES[code], text, code);
  }
  assert.ok(service.REASON_CODE_MESSAGES.workspace_isolation_failed.includes('工作区隔离失败'));
  assert.ok(service.REASON_CODE_MESSAGES.workspace_merge_failed.includes('工作区合并'));
  assert.equal(service.ERROR_KIND_LABELS.rate_limited, '服务限流');
  // 详情展示前再做一次脱敏：Bearer / token / api_key 样式文本不原样出现。
  const redacted = service.redactSensitiveText('failed: Bearer abc.def.ghi token=sk-secret123456 api_key: zzz');
  assert.ok(!redacted.includes('abc.def.ghi'));
  assert.ok(!redacted.includes('sk-secret123456'));
  assert.ok(!redacted.includes('zzz'));
  assert.ok(redacted.includes('[已脱敏]'));

  // 计划回退：固定提示 + 原因中文解释；即使后续事件给出另一原因（如预算不足）也保留回退说明。
  const fallbackPlan = { planned: false, nodes: ['work-1'], decision: 'fallback_single', reason_code: 'unknown_dependency', repair_attempts: 1, plan_version: 1 };
  const fallback = service.resolveRunFeedback({ status_message: '', plan: fallbackPlan, reason_code: 'unknown_dependency' });
  assert.equal(fallback.tone, 'warn');
  assert.equal(fallback.text, '计划未通过校验，已改为单执行者完成，完成后仍会独立审核');
  assert.ok(fallback.detail.includes('计划中有一个未定义的依赖'));
  assert.ok(!fallback.extra);
  const fallbackThenBlocked = service.resolveRunFeedback({ status_message: '额度不足', plan: fallbackPlan, reason_code: 'budget_exhausted' });
  assert.equal(fallbackThenBlocked.text, '计划未通过校验，已改为单执行者完成，完成后仍会独立审核');
  assert.ok(fallbackThenBlocked.detail.includes('计划中有一个未定义的依赖'));
  assert.equal(fallbackThenBlocked.extra, '剩余调用额度不足，已保留现有成果');

  // 每个可操作原因码直接映射到约定文案（优先级高于 status_message）。
  for (const [code, text] of Object.entries(expected)) {
    const fb = service.resolveRunFeedback({ status_message: '不应显示的兜底摘要', plan: null, reason_code: code });
    assert.equal(fb.text, text, `reason ${code}`);
    assert.equal(fb.tone, 'warn');
  }
  assert.ok(service.resolveRunFeedback({ plan: null, reason_code: 'workspace_isolation_failed' }).text.includes('工作区隔离失败'));
  assert.ok(service.resolveRunFeedback({ plan: null, reason_code: 'workspace_merge_failed' }).text.includes('工作区合并'));

  // 无映射的原因码回退 run.status_message；没有摘要时用中性原始原因码；旧任务（无 plan/reason）返回 null。
  const unknownCode = service.resolveRunFeedback({ status_message: '后端补充的状态说明', plan: null, reason_code: 'some_new_code' });
  assert.equal(unknownCode.text, '后端补充的状态说明');
  assert.equal(service.resolveRunFeedback({ status_message: '旧状态说明', plan: null, reason_code: null }), null);
  assert.equal(service.resolveRunFeedback({ status_message: '', plan: null }), null);
  const blockedUnknown = service.resolveRunFeedback({ status_message: '', plan: { decision: 'blocked', reason_code: 'mystery' }, reason_code: 'mystery' });
  assert.equal(blockedUnknown.text, '计划未能继续（mystery）');
  // 计划采纳 / 策略单节点给出阶段说明。
  const accepted = service.resolveRunFeedback({ status_message: '', plan: { decision: 'accepted', nodes: ['work-1', 'work-2'] }, reason_code: null });
  assert.equal(accepted.tone, 'info');
  assert.ok(accepted.detail.includes('2 个执行节点'));
  // 已采纳的计划：更早回退事件遗留的计划校验原因码不应再被误报为回退。
  const staleAccepted = service.resolveRunFeedback({ status_message: '', plan: { decision: 'accepted', nodes: ['work-1', 'work-2'] }, reason_code: 'unknown_dependency' });
  assert.equal(staleAccepted.tone, 'info');
  assert.equal(staleAccepted.text, '已采纳执行计划');
  assert.ok(staleAccepted.detail.includes('2 个执行节点'));
  // 采纳计划自身带未映射原因码时回退 status_message；带 plan_repaired 时显示修正说明。
  assert.equal(service.resolveRunFeedback({ status_message: '已修正后采纳', plan: { decision: 'accepted', reason_code: 'custom_code' }, reason_code: 'custom_code' }).text, '已修正后采纳');
  assert.equal(service.resolveRunFeedback({ status_message: '', plan: { decision: 'accepted', reason_code: 'plan_repaired' }, reason_code: 'plan_repaired' }).text, '计划经一次修正后通过校验');
  // 规划器 single_by_policy 会把决定名写进 reason_code，不应被当成失败原因。
  assert.equal(service.resolveRunFeedback({ plan: { decision: 'single_by_policy', nodes: ['work-1'] } }).text, '按任务分级采用单执行者完成');
  assert.equal(
    service.resolveRunFeedback({ status_message: '不应使用', plan: { decision: 'single_by_policy', nodes: ['work-1'], reason_code: 'single_by_policy' }, reason_code: 'single_by_policy' }).text,
    '按任务分级采用单执行者完成',
  );
  // 与 planner.rs 的 PlanIssue 原因码对齐，fallback_single 能给出对应中文解释。
  for (const code of [
    'invalid_json', 'invalid_schema', 'invalid_node_count', 'non_work_node', 'invalid_node_id', 'duplicate_id', 'forbidden_field',
    'unknown_dependency', 'cycle', 'unknown_criterion', 'missing_criteria_coverage', 'invalid_scope_path', 'plan_invalid',
    'multi_role_mentioned', 'mentioned_agent_unavailable', 'no_available_candidate', 'no_single_capable_candidate', 'budget_insufficient',
  ]) {
    assert.ok(service.PLAN_REASON_LABELS[code], `计划原因码应有中文解释：${code}`);
  }
  const fallbackInvalid = service.resolveRunFeedback({ status_message: '', plan: { decision: 'fallback_single', nodes: ['work-1'], reason_code: 'non_work_node' }, reason_code: 'non_work_node' });
  assert.ok(fallbackInvalid.detail.includes('非执行节点'));
  const fallbackDefault = service.resolveRunFeedback({ status_message: '', plan: { decision: 'fallback_single', nodes: ['work-1'], reason_code: 'plan_invalid' }, reason_code: 'plan_invalid' });
  assert.ok(fallbackDefault.detail.includes('计划未通过校验'));
  const blockedPlan = service.resolveRunFeedback({ status_message: '', plan: { decision: 'blocked', reason_code: 'no_single_capable_candidate' }, reason_code: 'no_single_capable_candidate' });
  assert.equal(blockedPlan.tone, 'warn');
  assert.ok(blockedPlan.text.includes('没有单个执行者能覆盖全部必需能力'));
  // status_message 回退时同样脱敏。
  const secretFallback = service.resolveRunFeedback({ status_message: 'failed token=sk-secret123456', plan: null, reason_code: 'new_code' });
  assert.ok(!secretFallback.text.includes('sk-secret123456'));
  assert.ok(secretFallback.text.includes('[已脱敏]'));

  const card = fs.readFileSync(path.join(root, 'src/components/OrchestrationTaskCard.vue'), 'utf8');
  for (const needle of [
    'run.value?.plan', 'remaining_invocations', 'remainingInvocations', 'fallback_single',
    'resolveRunFeedback', 'statusMessage', '计划回退', 'stageHint',
    '剩余调用 {{ remainingInvocations }} 次',
  ]) {
    assert.ok(card.includes(needle), `任务卡应读取/展示 ${needle}`);
  }
  const detail = fs.readFileSync(path.join(root, 'src/components/OrchestrationDetailPanel.vue'), 'utf8');
  for (const needle of [
    'invocations', 'duration_ms', 'error_kind', 'status_code', 'attempts_used', 'tool_execution_started',
    'retry_after_ms', 'remaining_invocations', 'planDecision', '阶段耗时与调用记录', '错误分类', '重试等待',
    '旧任务没有计划诊断', 'redactSensitiveText',
  ]) {
    assert.ok(detail.includes(needle), `详情面板应展示 ${needle}`);
  }
});


function listenerFixture(register, commands = {}) {
  const registered = new Map();
  const mocks = {
    '@tauri-apps/api/core': { invoke: async (cmd, args) => commands[cmd] ? commands[cmd](args) : 'direct' },
    '@tauri-apps/api/event': { listen: async (event, handler) => {
      const unlisten = () => { if (registered.get(event) === handler) registered.delete(event); };
      registered.set(event, handler);
      return register ? register(event, unlisten, handler) : unlisten;
    } },
  };
  const pinia = createPinia();
  setActivePinia(pinia);
  return { store: load('src/stores/orchestration.ts', mocks).useOrchestrationStore(pinia), registered };
}

test('并发启动必须等待完整监听注册，避免窗口绑定时漏掉调度事件', async () => {
  let release;
  const { store, registered } = listenerFixture((event, done) => event === 'orchestration-run-started' ? new Promise(resolve => { release = () => resolve(done); }) : done);
  const first = store.start();
  let secondReady = false;
  const second = store.start().then(() => { secondReady = true; });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(secondReady, false);
  release();
  await Promise.all([first, second]);
  assert.equal(registered.size, 5);
  store.stop();
  assert.equal(registered.size, 0);
});

test('部分监听注册失败会释放旧监听并允许再次启动', async () => {
  let fail = true;
  const { store, registered } = listenerFixture((event, done) => {
    if (event === 'orchestration-activity' && fail) {
      done();
      throw new Error('监听失败');
    }
    return done;
  });
  await assert.rejects(store.start(), /监听失败/);
  assert.equal(registered.size, 0);
  fail = false;
  await store.start();
  assert.equal(registered.size, 5);
  store.stop();
});

test('启动过程中停止，迟到的注册和事件都不得污染已停止的 store', async () => {
  let release;
  let stale;
  const { store, registered } = listenerFixture((event, done, handler) => {
    if (event === 'orchestration-run-started') {
      stale = handler;
      return new Promise(resolve => { release = () => resolve(done); });
    }
    return done;
  });
  const starting = store.start();
  await new Promise(resolve => setImmediate(resolve));
  store.stop();
  stale({ payload: { session_id: 'session-main', run_id: 'old' } });
  release();
  await starting;
  assert.equal(registered.size, 0);
  assert.equal(store.activeBySession['session-main'], undefined);
});

test('清空会话后，不会再尝试取消旧任务或恢复旧快照', async () => {
  let finish;
  const { store, calls } = fixture({
    get_orchestrated_run: () => snapshot(),
    cancel_orchestrated_run: () => finish ? false : new Promise(resolve => { finish = resolve; }),
  });
  await store.refresh('run-1');
  const cancelling = store.cancel('run-1');
  store.clearSessions();
  finish(false);
  assert.equal(await cancelling, false);
  assert.deepEqual(Object.keys(store.runs), []);
  assert.equal(calls.filter(c => c.cmd === 'cancel_orchestrated_run').length, 1);
});


test('清空会话会取消正在等待的批量刷新中剩余的旧任务', async () => {
  let finish;
  const { store, emit, wait, calls } = fixture({
    get_orchestrated_run: ({ runId }) => runId === 'old-1' ? new Promise(resolve => { finish = resolve; }) : snapshot({ run_id: runId }),
  });
  await store.start();
  for (const run_id of ['old-1', 'old-2']) emit('orchestration-event', { run_id, seq: 1, type: 'run.progress' });
  await wait(300);
  assert.equal(typeof finish, 'function');
  store.clearSessions();
  finish(snapshot({ run_id: 'old-1' }));
  await wait(30);
  assert.deepEqual(Object.keys(store.runs), []);
  assert.equal(calls.filter(c => c.cmd === 'get_orchestrated_run').length, 1);
  store.stop();
});

test('终态事件的旧刷新失败后，不会再次调度并复活已清空任务', async () => {
  let fail;
  const { store, emit, wait, calls } = fixture({
    get_orchestrated_run: () => fail ? snapshot() : new Promise((resolve, reject) => { fail = reject; }),
  });
  await store.start();
  emit('orchestration-run-finished', { run_id: 'run-1', session_id: 'session-main' });
  store.clearSessions();
  fail(new Error('旧任务已删除'));
  await wait(300);
  assert.deepEqual(Object.keys(store.runs), []);
  assert.equal(calls.filter(c => c.cmd === 'get_orchestrated_run').length, 1);
  store.stop();
});
