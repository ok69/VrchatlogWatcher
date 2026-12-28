const test = require('node:test');
const assert = require('node:assert/strict');
const { mkdtempSync, cpSync, readFileSync, writeFileSync, rmSync } = require('node:fs');
const { tmpdir } = require('node:os');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { spawnSync } = require('node:child_process');

const chrome=process.env.CHROME_BIN||'C:/Program Files (x86)/Google/Chrome/Application/chrome.exe';
const app=path.resolve(__dirname,'../app/html');
const fixture = `
<script defer src="fixture.js"></script>`;
const script=`
(async()=>{
const calls=[], windows=[{Key:101,Value:'Watcher management'},{Key:202,Value:'Video A <test>'}];
const ids=[], types={};
window.SetBrowserTitle=()=>{};
window.GetWindowTitles=(cb,id)=>window[cb](JSON.stringify(windows),id);
window.GetOverlays=(cb,id)=>window[cb](JSON.stringify(ids),id);
window.SpawnOverlay=(transform,cb,id)=>{const uid=ids.length+10;ids.push(uid);calls.push(['spawn',JSON.parse(transform)]);window[cb](uid,id);};
window.SetContents=(uid,type,hwnd)=>{types[uid]=type;calls.push(['capture',uid,type,hwnd]);};
window.GetOverlayType=(uid,cb,id)=>window[cb](types[uid],id);
window.BringToMe=uid=>calls.push(['bring',uid]);
const $=id=>document.getElementById(id);
const require=(condition,desc)=>{if(!condition)throw Error(desc)};
async function until(condition,description){for(let i=0;i<100;i++){if(condition())return;await new Promise(r=>setTimeout(r,20));}throw Error(description);}
try {
  require($('recall-video').disabled,'initial disabled');
  window.APIInit();
  await until(() => !$('refresh').disabled,'api-ready');
  $('refresh').click();
  await until(() => $('select-management').options.length===3,'window list');
  $('refresh').focus();
  document.dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowRight',bubbles:true,cancelable:true}));
  require(document.activeElement===$('confirm-capture'),'simulator horizontal focus');
  $('select-management').value='101';$('select-management').dispatchEvent(new Event('change'));
  require($('bind-management').disabled,'confirmation needed');
  $('confirm-capture').click();
  $('bind-management').click();
  await until(()=>!$('recall-management').disabled,'management bound');
  $('select-video').value='202';$('select-video').dispatchEvent(new Event('change'));
  $('bind-video').click();
  await until(()=>!$('recall-video').disabled,'video bound');
  require(!$('setup').open,'setup collapses');
  require(calls.filter(c=>c[0]==='spawn').length===2,'exactly two capture overlays');
  require(calls.filter(c=>c[0]==='capture').every(c=>c[2]===2),'no webpage/player creation');
  require(calls.find(c=>c[0]==='capture'&&c[3]===202),'video HWND');
  windows[1].Value='Video B';
  $('recall-video').click();
  await until(() => $('state-video').textContent.includes('Video B'),'updated title on recall');
  $('recall-management').click();
  await until(()=>calls.filter(c=>c[0]==='bring').length===4,'reuse both');
  require(calls.filter(c=>c[0]==='spawn').length===2,'no extra spawn');
  require(document.documentElement.scrollWidth<=innerWidth,'no horizontal overflow');
  require($('recall-management').getBoundingClientRect().height>=48,'large action');
  // Closing an unrelated native overlay must not interrupt the two-role UI.
  const previousNotice=$('notice').textContent;
  window.OverlayClosed(999);
  require(!$('setup').open,'unrelated close does not expand setup');
  require($('notice').textContent===previousNotice,'unrelated close preserves notice');
  // Native close of the assigned video overlay makes recovery visible.
  ids.splice(ids.indexOf(11),1); delete types[11];
  window.OverlayClosed(11); await until(()=>$('recall-video').disabled,'closed video');
  require(!$('recall-management').disabled,'management unaffected');
  require(calls.filter(c=>c[0]==='spawn').length===2,'no replacement on close');
  require($('setup').open,'closed role recovery setup visible');
  require($('notice').textContent.includes('視聴窓')&&$('notice').textContent.includes('閉じ'),'closed video recovery notice');
  // Refresh after the title changed, then explicitly reselect and rebind.
  $('refresh').click();
  await until(() => [...$('select-video').options].some(o=>o.textContent.includes('Video B'))&&!$('refresh').disabled,'updated list after close');
  $('select-video').value='202';$('select-video').dispatchEvent(new Event('change'));
  require(!$('bind-video').disabled,'explicit video rebind enabled');
  $('bind-video').click();
  await until(()=>!$('recall-video').disabled,'explicit video rebind');
  require(!$('recall-management').disabled,'management retained after rebind');
  require(!$('setup').open,'setup collapses after restored assignment');
  require(calls.filter(c=>c[0]==='spawn').length===3,'exactly one explicit replacement');
  require(calls.filter(c=>c[0]==='capture').at(-1)[3]===202,'video HWND retained');
  // A separate native close notification can precede the spawn callback.
  // An API response for that UID no longer proves it is our new overlay.
  ids.splice(ids.indexOf(11),1); delete types[11]; window.OverlayClosed(11);
  await until(()=>$('recall-video').disabled&&!$('refresh').disabled,'second video close');
  $('refresh').click();
  await until(() => [...$('select-video').options].some(o=>o.textContent.includes('Video B'))&&!$('refresh').disabled,'list updated before pending close');
  $('select-video').value='202';$('select-video').dispatchEvent(new Event('change'));
  const captureBefore=calls.filter(c=>c[0]==='capture').length, bringBefore=calls.filter(c=>c[0]==='bring').length;
  window.SpawnOverlay=(transform,cb,id)=>{
    const uid=12;
    ids.push(uid); calls.push(['spawn',JSON.parse(transform)]);
    ids.splice(ids.indexOf(uid),1); window.OverlayClosed(uid);
    ids.push(uid); types[uid]=2; // simulated reuse by a different native overlay
    window[cb](uid,id);
  };
  $('bind-video').click();
  await until(()=>!$('refresh').disabled,'pending close creation returns');
  require(calls.filter(c=>c[0]==='capture').length===captureBefore,'no capture of UID closed before spawn callback');
  require(calls.filter(c=>c[0]==='bring').length===bringBefore,'no bring of UID closed before spawn callback');
  require($('state-video').textContent.includes('要再確認')&&$('bind-video').disabled&&$('recall-video').disabled,'uncertain role blocks duplicate capture');
  require($('notice').textContent.includes('作成結果不明'),'uncertain creation notice');
  require($('setup').open&&!$('recall-management').disabled,'other role usable during recovery');
  require(calls.filter(c=>c[0]==='spawn').length===4,'no automatic replacement');
  $('recall-management').click();
  await until(()=>calls.filter(c=>c[0]==='bring').length===bringBefore+1&&!$('refresh').disabled,'management recall after uncertain video');
  require(calls.filter(c=>c[0]==='spawn').length===4,'management recall does not create an overlay');
  parent.document.body.dataset.viewport=String(innerWidth); parent.document.body.dataset.fixtureResult='PASS';
} catch(e) { parent.document.body.dataset.fixtureResult='FAIL:'+e.message; }
})();
`;
for(const width of [360,720]){
 test('actual panel in Chromium '+width+' CSS px recalls two roles, explicitly rebinds, and rejects a UID closed before acknowledgement',()=>{
  const temp=mkdtempSync(path.join(tmpdir(),'watcher-ovrt-panel-'));
  try{
   cpSync(app,temp,{recursive:true});
   const html=path.join(temp,'index.html');
   const markup=readFileSync(html,'utf8').replace('</head>',fixture+'</head>'); const host=path.join(temp,'host.html'); writeFileSync(host,'<!doctype html><body style="margin:0"><iframe id="test" style="border:0;width:'+width+'px;height:1200px"></iframe><script>document.querySelector("iframe").srcdoc='+JSON.stringify(markup).replaceAll('<','\\u003c')+';<\/script>');
   writeFileSync(path.join(temp,'fixture.js'),script);
   const result=spawnSync(chrome,['--headless','--disable-gpu','--no-first-run','--no-default-browser-check','--disable-background-networking','--disable-features=Translate','--user-data-dir='+path.join(temp,'profile'),'--window-size=1100,1400','--virtual-time-budget=8000','--dump-dom',pathToFileURL(host).href],{encoding:'utf8',timeout:35000,windowsHide:true});
   assert.equal(result.status,0,result.stderr);
   assert.match(result.stdout,/data-fixture-result="PASS"/,result.stdout); assert.equal(Number(result.stdout.match(/data-viewport="(\d+)"/)?.[1]),width,'actual CSS viewport');
  }finally{rmSync(temp,{recursive:true,force:true});}
 });
}
test('ordinary Chromium without OVR injection cannot start or capture windows',()=>{
 const temp=mkdtempSync(path.join(tmpdir(),'watcher-ovrt-disconnected-'));
 try{
  cpSync(app,temp,{recursive:true});
  const result=spawnSync(chrome,['--headless','--disable-gpu','--no-first-run','--disable-background-networking','--user-data-dir='+path.join(temp,'profile'),'--virtual-time-budget=6000','--dump-dom',pathToFileURL(path.join(temp,'index.html')).href],{encoding:'utf8',timeout:35000,windowsHide:true});
  assert.equal(result.status,0,result.stderr);
  assert.match(result.stdout,/OVR Toolkit API未接続/);
  for(const id of ['refresh','recall-management','recall-video','bind-management','bind-video']) assert.match(result.stdout,new RegExp('id="'+id+'"[^>]*disabled'));
 } finally {rmSync(temp,{recursive:true,force:true});}
});
