const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const ts = require('typescript');
const root = path.resolve(__dirname, '..');
const flush = () => new Promise(setImmediate);

function compile(source, globals = {}) {
  const exports = {};
  vm.runInNewContext(ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText, { exports, console, ...globals });
  return exports;
}

function dragFixture() {
  const vue = fs.readFileSync(path.join(root, 'src/components/PetCanvas.vue'), 'utf8');
  const source = ts.createSourceFile('PetCanvas.ts', vue.match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1], ts.ScriptTarget.Latest, true);
  const names = ['onMouseDown', 'onMouseMove', 'onMouseUp', 'applyDragPosition'];
  const fns = names.map(name => {
    const node = source.statements.find(n => ts.isFunctionDeclaration(n) && n.name?.text === name);
    assert.ok(node, name);
    return node.getText(source);
  }).join('\n');
  const pending = [], events = [], positions = [], states = [];
  const handlers = compile(`
    let dragFromCanvas=false, dragStarted=false, previewPressed=false, dragVersion=0;
    let mouseDownScreen={x:0,y:0}, winPosAtDown=null, lastDragDelta={x:0,y:0};
    let longPressTimer=null, squashAmt=1, bounceVy=0, bounceOffset=0;
    let petMx=0, petMy=0, isHovering=false;
    ${fns}
    Object.assign(exports, {onMouseDown,onMouseMove,onMouseUp});
  `, {
    props: { preview: false }, isPetHit: () => true, pointerToCanvas: () => null,
    emit: (...args) => events.push(args), setDraggingState: v => states.push(v),
    setTimeout: () => 1, clearTimeout: () => {}, spawnParticles: () => {},
    pet: { position: {x:60,y:60} }, window: {devicePixelRatio: 2},
    getCurrentWindow: () => ({
      outerPosition: () => new Promise(resolve => pending.push(resolve)),
      setPosition: async ({x,y}) => { positions.push([x,y]); }
    }),
    LogicalPosition: class { constructor(x,y){this.x=x;this.y=y;} },
  });
  const event = (x,y) => ({ screenX:x, screenY:y, button:0, buttons:1 });
  return { handlers, pending, states, events, positions, event };
}

test('drag waits for the native origin and does not toggle chat on release', async () => {
  const { handlers, pending, states, events, positions, event } = dragFixture();
  const down = handlers.onMouseDown(event(100, 50));
  handlers.onMouseMove(event(120, 60));
  assert.deepEqual(positions, []);
  pending[0]({x:400,y:200});
  await down;
  assert.deepEqual(positions, [[220,110]]);
  handlers.onMouseUp(event(120,60));
  assert.deepEqual(states,[true,false]);
  assert.deepEqual(events, [['dragging',true],['dragging',false]]);
});

test('click still toggles chat; old native origin cannot reposition a new drag', async () => {
  const { handlers, pending, events, positions, event } = dragFixture();
  const old = handlers.onMouseDown(event(100,50));
  handlers.onMouseUp(event(100,50));
  assert.ok(events.some(event => event[0] === 'click'));
  const next = handlers.onMouseDown(event(200,100));
  handlers.onMouseMove(event(210,120));
  pending[0]({x:100,y:100});
  await old;
  assert.deepEqual(positions, []);
  pending[1]({x:800,y:400});
  await next;
  assert.deepEqual(positions, [[410,220]]);
  handlers.onMouseUp(event(210,120));
  assert.equal(events.filter(e=>e[0]==='click').length,1);
});

test('rapid polling coalesces work and stop drains the in-flight operation', async () => {
  const { createCoalescedTask } = compile(fs.readFileSync(path.join(root, 'src/services/coalescedTask.ts'), 'utf8'));
  let active = 0, max = 0, total = 0;
  const release = [];
  const task = createCoalescedTask(async () => {
    total++; max = Math.max(max, ++active);
    await new Promise(resolve => release.push(resolve));
    active--;
  });
  task.request();
  await flush();
  for (let i=0; i<100; i++) task.request();
  assert.equal(total,1);
  release[0]();
  await flush();
  assert.equal(total,2);
  assert.equal(max,1);
  task.request();
  const stopped = task.stop();
  release[1]();
  await stopped;
  task.request();
  await flush();
  assert.equal(total,2);
});

test('coalesced polling recovers when native IPC fails', async () => {
  const { createCoalescedTask } = compile(fs.readFileSync(path.join(root, 'src/services/coalescedTask.ts'), 'utf8'));
  let calls = 0;
  const task = createCoalescedTask(async () => { if (++calls === 1) throw Error('native busy'); });
  task.request();
  await flush();
  task.request();
  await flush();
  assert.equal(calls,2);
  await task.stop();
});
