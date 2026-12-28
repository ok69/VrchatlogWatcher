/* Local-only OVR Toolkit client. The MIT helper is pinned in README. */
(function(){
'use strict';
const el=id=>document.getElementById(id);
const roles=['management','video'];
const names={management:'管理画面',video:'視聴窓'};
const globalApi=new OVRT();
const overlay=uid=>new OVRTOverlay(uid);
let ready=false, working=false, available=[];
const withTimeout=(p,label,ms=3000)=>new Promise((resolve,reject)=>{
 const timer=setTimeout(()=>reject(Error(label+'が応答しません')),ms);
 Promise.resolve(p).then(v=>{clearTimeout(timer);resolve(v);},e=>{clearTimeout(timer);reject(e);});
});
const requireNative=(name)=>{if(!ready || typeof window[name]!=='function') throw Error('OVR Toolkit API未接続: '+name);};
const api={
 titles:()=>{requireNative('GetWindowTitles');return withTimeout(globalApi.getWindowTitles(),'ウィンドウ一覧');},
 overlays:()=>{requireNative('GetOverlays');return withTimeout(globalApi.getOverlays(),'オーバーレイ一覧');},
 spawn:async t=>{requireNative('SpawnOverlay'); const o=await withTimeout(globalApi.spawnOverlay(t),'オーバーレイ作成');return o.id;},
 capture:async(uid,handle)=>{requireNative('SetContents');overlay(uid).setContent(2,handle);},
 type:async uid=>{requireNative('GetOverlayType');
   // Allow the native capture change to settle, without retrying creation.
   let type; for(let i=0;i<5;i++){type=await withTimeout(overlay(uid).getType(),'捕捉種類');if(Number(type)===2)return type;if(i<4)await new Promise(r=>setTimeout(r,120));}return type;},
 bring:async uid=>{requireNative('BringToMe');overlay(uid).bringToMe();}
};
const controller=new WatcherRecall.Recall(api);
const notice=message=>{el('notice').textContent=message;};
function update(){
 const disabled=!ready||working;
 el('refresh').disabled=disabled;
 for(const role of roles){
   const s=controller.state(role);
   el('recall-'+role).disabled=disabled||s?.status!=='ready';
   el('select-'+role).disabled=disabled||Boolean(s)||!available.length;
   el('bind-'+role).disabled=disabled||Boolean(s)||!el('confirm-capture').checked||!el('select-'+role).value;
   el('state-'+role).textContent=!s?'未割当':s.status==='ready'?'割当済み：'+s.title:'要再確認：'+s.title;
 }
}
function options(){
 for(const role of roles){
  const select=el('select-'+role), previous=select.value;
  select.replaceChildren(new Option('選択してください',''));
  for(const w of available) select.add(new Option(w.title+' ['+w.handle+']',String(w.handle)));
  if(available.some(w=>String(w.handle)===previous))select.value=previous;
 }
}
async function run(fn){
 if(!ready||working)return;
 working=true;update();
 try{await fn();}catch(e){notice(e.message||'処理に失敗しました');}
 finally{working=false;update();}
}
el('refresh').addEventListener('click',()=>run(async()=>{
 available=[];options();
 await controller.reconcile();
 available=await controller.windows();options();
 notice(available.length?'対象のウィンドウを選択してください':'対象がありません。OVR Toolkitのウィンドウ一覧権限とブラウザを確認してください');
}));
for(const role of roles){
 el('select-'+role).addEventListener('change',update);
 el('bind-'+role).addEventListener('click',()=>run(async()=>{
  if(!el('confirm-capture').checked)throw Error('既存オーバーレイを確認してください');
  const handle=Number(el('select-'+role).value);
  const selected=available.find(w=>w.handle===handle);
  const s=await controller.bind(role,selected);
  notice(names[role]+'の捕捉・呼び出しを要求しました：'+s.title);
  if(roles.every(r=>controller.state(r)?.status==='ready'))el('setup').open=false;
 }));
 el('recall-'+role).addEventListener('click',()=>run(async()=>{
  const s=await controller.recall(role);
  notice(names[role]+'の呼び出しを要求しました：'+s.title);
 }));
}
el('confirm-capture').addEventListener('change',update);
window.addEventListener('overlay-closed',e=>{
 const assigned=roles.filter(role=>controller.state(role));
 controller.overlayClosed(e.detail?.uid);
 const closed=assigned.filter(role=>!controller.state(role));
 if(closed.length){
  el('setup').open=true;
  notice(closed.map(role=>names[role]).join('・')+'のオーバーレイが閉じました。一覧を更新して再割当してください。');
 }
 update();
});
function onReady(){
 if(ready)return;
 ready=true; update();
 try {globalApi.setCurrentBrowserTitle('VrchatlogWatcher Window Recall');} catch(e){}
 notice('接続しました。初回はウィンドウ一覧を更新してください。');
 if(document.activeElement===document.body)el('refresh').focus();
}
window.addEventListener('api-ready',onReady);
window.addEventListener('app-opened',onReady);
if(window.GLOBAL_API_READY)onReady();
setTimeout(()=>{if(!ready)notice('OVR Toolkit API未接続。Custom App内で開いてください。');},4000);
// Simulator Mode forwards directional keys rather than Tab. Retain native
// select Up/Down, use horizontal arrows for progression between controls.
document.addEventListener('keydown',e=>{
 if(!['ArrowLeft','ArrowRight','ArrowUp','ArrowDown'].includes(e.key))return;
 const active=document.activeElement;
 if((e.key==='ArrowUp'||e.key==='ArrowDown')&&active?.tagName==='SELECT')return;
 const items=[...document.querySelectorAll('button:not(:disabled),select:not(:disabled),summary,input:not(:disabled)')].filter(x=>x.getClientRects().length);
 if(!items.length)return;
 const i=items.indexOf(active), delta=(e.key==='ArrowLeft'||e.key==='ArrowUp')?-1:1;
 items[i<0?0:(i+delta+items.length)%items.length].focus();e.preventDefault();
});
update();
})();
