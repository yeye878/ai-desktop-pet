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
function petFunctions(names, sourcePrefix, exports, globals = {}) {
  const vue = fs.readFileSync(path.join(root,'src/components/PetCanvas.vue'),'utf8');
  const source = ts.createSourceFile('PetCanvas.ts', vue.match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1], ts.ScriptTarget.Latest,true);
  const functions = names.map(name => {
    const node = source.statements.find(n => ts.isFunctionDeclaration(n) && n.name?.text === name);
    assert.ok(node,name);
    return node.getText(source);
  }).join('\n');
  return compile(sourcePrefix+'\n'+functions+'\n'+exports,globals);
}

test('optimized white-edge processing is pixel-identical to the original rule', () => {
  const { clearNearWhiteEdges } = compile(fs.readFileSync(path.join(root,'src/services/petVideoPixels.ts'),'utf8'));
  for (const [w,h] of [[1,1],[41,41],[160,180],[20,50],[50,20]]) {
    const pixels = Uint8ClampedArray.from({length:w*h*4},(_,i)=> i%4===3 ? 255 : 235+(i*17)%21);
    const before = pixels.slice();
    for (let i=0;i<before.length;i+=4) {
      const x=(i/4)%w,y=Math.floor(i/4/w);
      if (x>=20 && x<w-20 && y>=20 && y<h-20) continue;
      const distance=Math.sqrt((255-before[i])**2+(255-before[i+1])**2+(255-before[i+2])**2);
      if(distance<15) before[i+3]=0;
    }
    clearNearWhiteEdges(pixels,w,h);
    assert.deepEqual(pixels,before);
  }
});

test('daimao images are created lazily and only once per active instance', () => {
  let creates=0;
  const media=petFunctions(['ensureDaimaoMedia','pickDaimaoMedia'],
    'let daimaoStillImages=[], daimaoMedia=[], frameCount=0, daimaoMediaIndex=0, daimaoNextSwitchFrame=0;',
    'exports.pick=pickDaimaoMedia;',
    { DAIMAO_BATIAO_STILLS:['a','b','c'], Image:class{constructor(){creates++;}} });
  assert.equal(creates,0);
  media.pick();
  assert.equal(creates,3);
  media.pick();
  assert.equal(creates,3);
});

test('video play requests are deduplicated, suspended and released', async () => {
  let plays=0, pauses=0, releases=0, resolvePlay;
  const video={paused:true, play(){plays++;return new Promise(resolve=>resolvePlay=resolve);},
    pause(){pauses++;this.paused=true;}, removeAttribute(name){assert.equal(name,'src');releases++;},load(){releases++;}};
  const document={hidden:false};
  const media=petFunctions(['playDaimaoVideo','pauseDaimaoVideo','onMediaVisibilityChange'],
    'let daimaoVideo=video, daimaoVideoCanvas={}, daimaoPlayVersion=0, daimaoPlayPending=false, daimaoPlayFailed=false, disposed=false;',
    'Object.assign(exports,{playDaimaoVideo,pauseDaimaoVideo,onMediaVisibilityChange});',
    {video,document,framePacer:{reset(){}}});
  media.playDaimaoVideo(video);
  media.playDaimaoVideo(video);
  assert.equal(plays,1);
  document.hidden=true;
  media.onMediaVisibilityChange();
  assert.equal(pauses,1);
  resolvePlay();
  await flush();
  media.playDaimaoVideo(video);
  assert.equal(plays,1);
  document.hidden=false;
  media.playDaimaoVideo(video);
  assert.equal(plays,2);
  media.pauseDaimaoVideo(true);
  resolvePlay();
  await flush();
  assert.equal(releases,2);
});

test('late image callbacks cannot set readiness for a different custom sprite', () => {
  const images=[];
  const pet={customPixelPetAsset:{id:'a',sprite_path:'a.png'}};
  const media=petFunctions(['resetCustomSprite','ensureCustomSprite'],
    'let customSpriteImage=null, customSpriteAssetId="", customSpriteReady=false, customSpriteFailed=false, disposed=false;',
    'Object.assign(exports,{ensureCustomSprite,ready:()=>customSpriteReady,failed:()=>customSpriteFailed,resetCustomSprite});',
    {pet,Image:class{constructor(){images.push(this);}},resolveSpritePath:p=>p});
  media.ensureCustomSprite();
  const lateLoad=images[0].onload;
  const lateError=images[0].onerror;
  pet.customPixelPetAsset={id:'b',sprite_path:'b.png'};
  media.ensureCustomSprite();
  lateLoad(); lateError();
  assert.equal(media.ready(),false);
  assert.equal(media.failed(),false);
  images[1].onload();
  assert.equal(media.ready(),true);
  media.resetCustomSprite();
  assert.equal(media.ready(),false);
});

test('pet video reuses its processing canvas rather than resizing it each frame', () => {
  let creates=0, sizes=0, reads=0;
  const data = {data:new Uint8ClampedArray(160*180*4)};
  const videoCtx={clearRect(){},drawImage(){},getImageData(){reads++;return data;},putImageData(){}};
  const canvas={_w:0,_h:0,get width(){return this._w;},get height(){return this._h;},
    set width(v){sizes++;this._w=v;},set height(v){sizes++;this._h=v;},
    getContext(){return videoCtx;}};
  const {drawDaimaoVideo}=petFunctions(['drawDaimaoVideo'],'let daimaoVideoCanvas=null;',
    'exports.drawDaimaoVideo=drawDaimaoVideo;', {document:{createElement(){creates++;return canvas;}},clearNearWhiteEdges(){}});
  const video={readyState:2,videoWidth:160,videoHeight:180};
  const ctx={drawImage(){}};
  assert.equal(drawDaimaoVideo(ctx,video,0,0,112,126),true);
  assert.equal(drawDaimaoVideo(ctx,video,0,0,112,126),true);
  assert.equal(creates,1);
  assert.equal(sizes,2);
  assert.equal(reads,2);
});

test('late backend state updates are ignored after a pet preview is disposed', async () => {
  let complete;
  const pet={state:'idle',happiness:1,energy:1,setState(state){this.state=state;}};
  const {syncState,dispose}=petFunctions(['syncState'],'let disposed=false;',
    'Object.assign(exports,{syncState,dispose:()=>{disposed=true;}});',
    {props:{preview:true},pet,invoke:()=>new Promise(resolve=>{complete=resolve;})});
  const task=syncState();
  dispose();
  complete({state:'working',happiness:99,energy:99});
  await task;
  assert.equal(pet.state,'idle');
  assert.equal(pet.energy,1);
});
