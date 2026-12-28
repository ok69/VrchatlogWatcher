const test = require('node:test');
const assert = require('node:assert/strict');
const { Recall, windowsFrom } = require('../app/html/recall.js');

function fixture() {
  const f = {windows:[{Key:101,Value:'Watcher'},{Key:202,Value:'Video A'}], overlays:[], types:{}, calls:[], fail:false};
  const api = {
    titles: async () => f.windows,
    overlays: async () => [...f.overlays],
    spawn: async transform => { f.calls.push(['spawn',transform]); if(f.fail) throw Error('timeout'); const id=f.overlays.length+10; f.overlays.push(id); return id; },
    capture: async(id,handle) => {f.calls.push(['capture',id,handle]);f.types[id]=2;},
    type: async id => f.types[id],
    bring: async id => {f.calls.push(['bring',id]);},
  };
  return {f, api, r:new Recall(api)};
}
test('normalizes window return values without inventing handles',()=>{
 assert.deepEqual(windowsFrom([{Key:101,Value:'A'}, {key:'202',value:'B'}, [303,'C'], {Key:0,Value:'zero'}]),[{handle:101,title:'A'},{handle:202,title:'B'},{handle:303,title:'C'}]);
 assert.deepEqual(windowsFrom({'101':'A','202':'B'}),[{handle:101,title:'A'},{handle:202,title:'B'}]);
 assert.throws(()=>windowsFrom(null),/一覧/);
});
test('initial bind creates only capture, later recall reuses one overlay and handles video title change', async()=>{
 const {f,r}=fixture();
 await r.bind('video',{handle:202,title:'Video A'});
 f.windows[1].Value='Video B';
 await r.recall('video');
 await r.recall('video');
 assert.deepEqual(f.calls.map(c=>c[0]),['spawn','capture','bring','bring','bring']);
 assert.deepEqual(f.calls[1],['capture',10,202]);
 assert.equal(f.calls[0][1].shouldSave,false);
 assert.equal(f.calls[0][1].ecoMode,false);
});
test('manages two roles separately; refuses duplicate HWND and duplicate bind',async()=>{
 const {f,r}=fixture();
 await r.bind('management',{handle:101,title:'Watcher'});
 await assert.rejects(r.bind('video',{handle:101,title:'Watcher'}),/割当済/);
 await r.bind('video',{handle:202,title:'Video A'});
 await assert.rejects(r.bind('video',{handle:202,title:'Video A'}),/割当済/);
 assert.equal(f.calls.filter(c=>c[0]==='spawn').length,2);
 assert.equal(f.calls[0][1].ecoMode,true);
 await r.recall('management'); assert.deepEqual(f.calls.at(-1),['bring',10]);
});
test('title changed before bind aborts before creating an overlay',async()=>{
 const {f,r}=fixture(); f.windows[1].Value='Video B';
 await assert.rejects(r.bind('video',{handle:202,title:'Video A'}),/一覧を更新/);
 assert.deepEqual(f.calls,[]);
});
test('vanished HWND stops recall without creating another overlay',async()=>{
 const {f,r}=fixture(); await r.bind('video',{handle:202,title:'Video A'});
 f.windows.splice(1,1);
 await assert.rejects(r.recall('video'),/見つかりません/);
 f.windows.push({Key:202,Value:'Different window'});
 await assert.rejects(r.recall('video'),/再確認/);
 assert.equal(f.calls.filter(c=>c[0]==='spawn').length,1);
});
test('closed or wrong-type overlay is never brought or recreated silently',async()=>{
 const {f,r}=fixture();
 await r.bind('video',{handle:202,title:'Video A'}); f.types[10]=0;
 await assert.rejects(r.recall('video'),/種類/);
 assert.equal(f.calls.filter(c=>c[0]==='bring').length,1);
 f.types[10]=2; f.overlays=[];
 await assert.rejects(r.recall('video'),/再確認/);
 assert.equal(f.calls.filter(c=>c[0]==='spawn').length,1);
});
test('ambiguous create response blocks repeat creation',async()=>{
 const {f,r}=fixture(); f.fail=true;
 await assert.rejects(r.bind('video',{handle:202,title:'Video A'}),/作成結果不明/);
 f.fail=false;
 await assert.rejects(r.bind('video',{handle:202,title:'Video A'}),/再確認/);
 assert.equal(f.calls.filter(c=>c[0]==='spawn').length,1);
});
test('simultaneous binds do not race on the same HWND',async()=>{
 const {f,r}=fixture();
 const first=r.bind('management',{handle:101,title:'Watcher'});
 await assert.rejects(r.bind('video',{handle:101,title:'Watcher'}),/処理中/);
 await first;
 assert.equal(f.calls.filter(c=>c[0]==='spawn').length,1);
});
test('no selection or unbound recall has no side effect',async()=>{
 const {f,r}=fixture();
 await assert.rejects(r.recall('video'),/未割当/);
 await assert.rejects(r.bind('video',null),/選択/);
 assert.deepEqual(f.calls,[]);
});
test('preflight read failure does not consume the capture permission or spawn',async()=>{
 const {f,api,r}=fixture();
 const list=api.overlays; api.overlays=async()=>{throw Error('list unavailable');};
 await assert.rejects(r.bind('video',{handle:202,title:'Video A'}),/list unavailable/);
 assert.equal(r.state('video'),null);
 api.overlays=list;
 await r.bind('video',{handle:202,title:'Video A'});
 assert.equal(f.calls.filter(c=>c[0]==='spawn').length,1);
});
test('a returned UID already present before spawn is not changed or brought',async()=>{
 const {f,api,r}=fixture(); f.overlays=[10];
 api.spawn=async()=>10;
 await assert.rejects(r.bind('video',{handle:202,title:'Video A'}),/作成結果不明/);
 assert.deepEqual(f.calls,[]);
});
test('verified close releases its role but never recreates automatically',async()=>{
 const {f,r}=fixture(); await r.bind('video',{handle:202,title:'Video A'});
 f.overlays=[]; await r.reconcile();
 assert.equal(r.state('video'),null); assert.equal(f.calls.filter(c=>c[0]==='spawn').length,1);
 await r.bind('video',{handle:202,title:'Video A'}); r.overlayClosed(10);
 assert.equal(r.state('video'),null); assert.equal(f.calls.filter(c=>c[0]==='spawn').length,2);
});
test('a new role must not inherit an existing role whose overlay disappeared and UID was reused',async()=>{
 const {f,r}=fixture();
 await r.bind('management',{handle:101,title:'Watcher'});
 // A close event can be missed; the fresh native list proves the old UID
 // is absent. Simulate a new overlay reusing the same UID.
 f.overlays=[];
 await r.bind('video',{handle:202,title:'Video A'});
 assert.equal(r.state('video').uid,10);
 assert.equal(r.state('management'),null);
 await assert.rejects(r.recall('management'),/未割当/);
 assert.deepEqual(f.calls.filter(c=>c[0]==='bring'),[['bring',10],['bring',10]]);
});

test('malformed overlay IDs abort bind before spawning',async()=>{
 for(const invalid of [null,true,false,'',' ','1.5',1.5,-1,'-1',{},Number.MAX_SAFE_INTEGER+1]){
   const {f,api,r}=fixture();
   api.overlays=async()=>[99,invalid];
   await assert.rejects(r.bind('video',{handle:202,title:'Video A'}),/オーバーレイ一覧/);
   assert.equal(r.state('video'),null);
   assert.deepEqual(f.calls,[]);
 }
});
test('malformed reconciliation retains known ownership and blocks a duplicate bind',async()=>{
 const {f,api,r}=fixture();
 await r.bind('video',{handle:202,title:'Video A'});
 api.overlays=async()=>[null];
 await assert.rejects(r.reconcile(),/オーバーレイ一覧/);
 assert.equal(r.state('video').uid,10);
 api.overlays=async()=>['10'];
 await r.reconcile();
 await assert.rejects(r.bind('video',{handle:202,title:'Video A'}),/割当済/);
 assert.equal(f.calls.filter(c=>c[0]==='spawn').length,1);
});
test('zero and decimal-string overlay IDs remain valid',async()=>{
 const {f,api,r}=fixture();
 api.spawn=async()=>{f.overlays.push(0);return 0;};
 await r.bind('video',{handle:202,title:'Video A'});
 api.overlays=async()=>['0'];
 await r.reconcile();
 assert.equal(r.state('video').uid,0);
 await r.recall('video');
 assert.deepEqual(f.calls.at(-1),['bring',0]);
});

test('malformed list retains assignment; valid absence permits safe reuse by another role',async()=>{
 const {f,api,r}=fixture();
 await r.bind('management',{handle:101,title:'Watcher'});
 const normalList=api.overlays;
 api.overlays=async()=>[null];
 await assert.rejects(r.bind('video',{handle:202,title:'Video A'}),/オーバーレイ一覧/);
 assert.equal(r.state('management').uid,10);
 assert.equal(r.state('video'),null);
 assert.equal(f.calls.filter(c=>c[0]==='spawn').length,1);
 api.overlays=normalList;
 f.overlays=[];
 await r.bind('video',{handle:202,title:'Video A'});
 assert.equal(r.state('video').uid,10);
 assert.equal(r.state('management'),null);
 await assert.rejects(r.recall('management'),/未割当/);
 assert.deepEqual(f.calls.filter(c=>c[0]==='bring'),[['bring',10],['bring',10]]);
});

test('close before spawn acknowledgement must not capture or bring the returned UID',async()=>{
 const {f,api,r}=fixture();
 // The native API can emit a close event independently of its deferred
 // creation callback. The old UID may now belong to another overlay.
 api.spawn=async()=>{f.calls.push(['spawn']); f.overlays=[10]; r.overlayClosed(10); f.overlays=[10]; f.types[10]=2; return '10';};
 let result;
 try { await r.bind('video',{handle:202,title:'Video A'}); result='resolved'; }
 catch(e) { result=e.message; }
 assert.deepEqual(f.calls,[['spawn']], 'UID reported closed before acknowledgement must receive no mutating API calls');
 assert.match(result,/作成結果不明/);
 assert.equal(r.state('video').status,'uncertain');
 await assert.rejects(r.bind('video',{handle:202,title:'Video A'}),/再確認/);
 assert.deepEqual(f.calls,[['spawn']], 'uncertain ownership must block duplicate creation');
});

test('unrelated close before acknowledgement does not spoil a distinct returned UID',async()=>{
 const {f,api,r}=fixture(); f.overlays=[99];
 api.spawn=async()=>{f.calls.push(['spawn']); r.overlayClosed('99'); f.overlays=[10]; return 10;};
 await r.bind('video',{handle:202,title:'Video A'});
 assert.deepEqual(f.calls,[['spawn'],['capture',10,202],['bring',10]]);
 assert.equal(r.state('video').status,'ready');
});

test('close after acknowledgement during capture still suppresses bring and releases only that role',async()=>{
 const {f,api,r}=fixture();
 await r.bind('management',{handle:101,title:'Watcher'});
 const originalCapture=api.capture;
 api.capture=async(id,handle)=>{
   await originalCapture(id,handle);
   f.overlays=f.overlays.filter(uid=>uid!==id);
   r.overlayClosed(id);
 };
 await assert.rejects(r.bind('video',{handle:202,title:'Video A'}),/作成中にオーバーレイが閉じました/);
 assert.equal(r.state('video'),null);
 assert.equal(r.state('management').status,'ready');
 assert.deepEqual(f.calls.filter(c=>c[0]==='bring'),[['bring',10]]);
 api.capture=originalCapture;
 await r.bind('video',{handle:202,title:'Video A'});
 await r.recall('management');
 assert.equal(r.state('video').status,'ready');
 assert.deepEqual(f.calls.filter(c=>c[0]==='bring'),[['bring',10],['bring',11],['bring',10]]);
});
