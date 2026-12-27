const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const ts = require('typescript');
const root = path.resolve(__dirname, '..');

function compile(source, globals = {}) {
  const exports = {};
  vm.runInNewContext(ts.transpileModule(source,{
    compilerOptions:{module:ts.ModuleKind.CommonJS,target:ts.ScriptTarget.ES2021}
  }).outputText,{exports,...globals});
  return exports;
}
const {createFramePacer}=compile(fs.readFileSync(path.join(root,'src/services/framePacer.ts'),'utf8'));
test('60 Hz and high refresh rate displays produce the same number of paint steps',()=>{
  for (const hz of [60,75,90,120,144,165,240]) {
    const pacer=createFramePacer(60);
    const drawn=Array.from({length:hz*10},(_,i)=>i*1000/hz).filter(t=>pacer.shouldDraw(t));
    assert.ok(drawn.length>=599&&drawn.length<=601,hz+'Hz produced '+drawn.length+' paints in ten seconds');
  }
});
test('frame clock does not replay missed frames after hiding or suspension',()=>{
  const pacer=createFramePacer(60);
  assert.equal(pacer.shouldDraw(0),true);
  assert.equal(pacer.shouldDraw(10000),true);
  assert.equal(pacer.shouldDraw(10000.01),false);
  assert.equal(pacer.shouldDraw(10008),false);
  assert.equal(pacer.shouldDraw(10017),true);
  pacer.reset();
  assert.equal(pacer.shouldDraw(10018),true);
  assert.equal(pacer.shouldDraw(NaN),false);
});
test('slow displays still draw every available frame',()=>{
  const pacer=createFramePacer(60);
  for (let i=0;i<30;i++) assert.equal(pacer.shouldDraw(i*1000/30),true);
});

function bgFunction(name, globals, prefix, exports) {
  const vue=fs.readFileSync(path.join(root,'src/components/BgCanvas.vue'),'utf8');
  const script=ts.createSourceFile('BgCanvas.ts',vue.match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1],ts.ScriptTarget.Latest,true);
  const fn=script.statements.find(node=>ts.isFunctionDeclaration(node)&&node.name?.text===name);
  assert.ok(fn,name);
  return compile(prefix+'\n'+fn.getText(script)+'\n'+exports,globals);
}
test('a stale custom background image cannot overwrite a later selection or reappear after removal',()=>{
  const images=[];
  const api=bgFunction('loadCustomImage',{Image:class{constructor(){images.push(this);}}},
    'let imageVersion=0,pendingImage=null,customImg=null,disposed=false;',
    'Object.assign(exports,{loadCustomImage,current:()=>customImg});');
  api.loadCustomImage('a');
  const old=images[0].onload;
  api.loadCustomImage('b');
  images[1].onload();
  old();
  assert.equal(api.current().src,'b');
  api.loadCustomImage('c');
  const pending=images[2].onload;
  api.loadCustomImage(undefined);
  pending();
  assert.equal(api.current(),null);
});
test('identical canvas geometry is not reallocated and a DPI change still recalculates it',()=>{
  let resizeCount=0,transformCount=0;
  const canvas={parentElement:{clientWidth:120,clientHeight:200},style:{},getContext:()=>({setTransform(){transformCount++;}})};
  const win={devicePixelRatio:1};
  const api=bgFunction('resize',{canvasRef:{value:canvas},window:win,initParticles:()=>resizeCount++},
    'let W=0,H=0,lastDpr=0,ctx=null;',
    'exports.resize=resize;');
  api.resize();api.resize();
  assert.equal(resizeCount,1);
  win.devicePixelRatio=2;api.resize();
  assert.equal(resizeCount,2);
  assert.equal(canvas.width,240);
  assert.equal(canvas.height,400);
  canvas.parentElement.clientWidth=0;api.resize();
  assert.equal(resizeCount,2);
  assert.equal(transformCount,2);
});
