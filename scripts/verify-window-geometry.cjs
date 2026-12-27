const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const {test} = require('node:test');
const ts = require('typescript');
const root = path.resolve(__dirname,'..');
function compile(source,globals={}) {
  const exports={};
  vm.runInNewContext(ts.transpileModule(source,{
    compilerOptions:{module:ts.ModuleKind.CommonJS,target:ts.ScriptTarget.ES2021}
  }).outputText,{exports,Math,...globals});
  return exports;
}
const geometry=compile(fs.readFileSync(path.join(root,'src/services/windowGeometry.ts'),'utf8'));
const plain=value=>JSON.parse(JSON.stringify(value));

test('pet chat opens on its right when there is space, otherwise left, and clamps vertically',()=>{
  const area={x:0,y:0,width:1920,height:1040};
  assert.deepEqual(plain(geometry.panelBesidePet({x:200,y:100,width:120,height:140},{width:340,height:400},8,area)),{x:328,y:100});
  assert.deepEqual(plain(geometry.panelBesidePet({x:1800,y:900,width:120,height:140},{width:340,height:400},8,area)),{x:1452,y:640});
});
test('right-click menu stays inside a work area with a negative monitor origin',()=>{
  const area={x:-1920,y:-200,width:1920,height:1040};
  assert.deepEqual(plain(geometry.clampPanel({x:-20,y:830},{width:255,height:480},area)),{x:-255,y:360});
});
test('reset position includes the selected display offset and work area',()=>{
  const monitor={position:{x:1920,y:-100},size:{width:2560,height:1440},
    workArea:{position:{x:1920,y:-60},size:{width:2560,height:1380}}};
  const area=geometry.monitorWorkArea(monitor);
  assert.deepEqual(plain(geometry.centerWindow({width:180,height:210},area)),{x:3110,y:525});
  assert.deepEqual(plain(geometry.monitorWorkArea({...monitor,workArea:undefined})),{x:1920,y:-100,width:2560,height:1440});
});
test('oversized panels retain an accessible top-left corner and absent monitor preserves fallback',()=>{
  const area={x:-500,y:0,width:300,height:200};
  assert.deepEqual(plain(geometry.clampPanel({x:-400,y:100},{width:400,height:500},area)),{x:-500,y:0});
  assert.deepEqual(plain(geometry.clampPanel({x:12.4,y:30.6},{width:100,height:100})),{x:12,y:31});
  assert.equal(geometry.safeScale(0),1);
  assert.equal(geometry.safeScale(1.5),1.5);
});
function vueFunction(file,name,globals) {
  const source=ts.createSourceFile('component.ts',fs.readFileSync(path.join(root,file),'utf8').match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1],ts.ScriptTarget.Latest,true);
  const node=source.statements.find(n=>ts.isFunctionDeclaration(n)&&n.name?.text===name);
  assert.ok(node,name);
  return compile(node.getText(source)+'\nexports.run='+name,globals).run;
}
test('pet double-click reset sends physical coordinates to the native window',async()=>{
  const moves=[];
  const reset=vueFunction('src/components/PetCanvas.vue','resetPosition',{
    getCurrentWindow:()=>({outerSize:async()=>({width:180,height:210}),setPosition:async p=>moves.push([p.x,p.y])}),
    currentMonitor:async()=>({position:{x:-2560,y:0},size:{width:2560,height:1440},
      workArea:{position:{x:-2560,y:0},size:{width:2560,height:1400}}}),
    monitorWorkArea:geometry.monitorWorkArea,centerWindow:geometry.centerWindow,
    PhysicalPosition:class{constructor(x,y){this.x=x;this.y=y;}}
  });
  await reset();
  assert.deepEqual(moves,[[-1370,595]]);
});
test('native placement uses matching physical positions and panel dimensions at high DPI',async()=>{
  const moves=[];
  const position=vueFunction('src/App.vue','positionPanel',{
    PANEL_SPECS:{chat:{width:340,height:400}},
    PhysicalPosition:class{constructor(x,y){this.x=x;this.y=y;}},
    PhysicalSize:class{constructor(width,height){this.width=width;this.height=height;}}
  });
  await position({setPosition:async p=>moves.push(['position',p.x,p.y]),
    setSize:async p=>moves.push(['size',p.width,p.height])},'chat',{point:{x:-800,y:270},scale:1.5});
  assert.deepEqual(moves,[['position',-800,270],['size',510,600]]);
});
