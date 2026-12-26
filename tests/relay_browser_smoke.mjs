// Real Chromium/Edge client test for the unchanged relay.html.
// All HTTP/WS traffic is disposable loopback text fixtures, not video,
// no credentials or existing browser profile, and no Rust server assertions.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync } from 'node:fs';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { createServer } from 'node:http';
import { once } from 'node:events';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const token = 'relay-browser-fixture-token';
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
async function until(label, predicate, timeout = 8000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const result = await predicate();
    if (result) return result;
    await sleep(40);
  }
  throw new Error('Timed out: ' + label);
}

function frame(opcode, bytes) {
  if (bytes.length < 126) return Buffer.concat([Buffer.from([0x80 | opcode, bytes.length]), bytes]);
  assert(bytes.length <= 65535);
  const h = Buffer.alloc(4); h[0] = 0x80 | opcode; h[1] = 126; h.writeUInt16BE(bytes.length, 2);
  return Buffer.concat([h, bytes]);
}
// Tiny test-only server: browser sends short, masked, unfragmented text
// messages. Unexpected frames fail instead of being accepted as evidence.
function peerFor(socket, head, errors) {
  const peer = { socket, messages: [], closed: false, send(value) {
    assert(!this.closed); socket.write(frame(1, Buffer.from(JSON.stringify(value))));
  } };
  let buffer = Buffer.alloc(0);
  function receive(chunk) {
    buffer = Buffer.concat([buffer, chunk]);
    try {
      while (buffer.length >= 2) {
        const first = buffer[0], second = buffer[1];
        assert(first & 0x80, 'fragmented test client frame');
        assert(second & 0x80, 'unmasked client frame');
        let n = second & 0x7f, offset = 2;
        if (n === 126) {
          if (buffer.length < 4) return;
          n = buffer.readUInt16BE(2); offset = 4;
        }
        assert(n !== 127, 'oversize test client frame');
        if (buffer.length < offset + 4 + n) return;
        const mask = buffer.subarray(offset, offset + 4);
        const payload = Buffer.from(buffer.subarray(offset + 4, offset + 4 + n));
        for (let i = 0; i < n; i++) payload[i] ^= mask[i % 4];
        buffer = buffer.subarray(offset + 4 + n);
        const op = first & 15;
        if (op === 1) peer.messages.push(JSON.parse(payload.toString('utf8')));
        else if (op === 8) { socket.end(frame(8, payload)); return; }
        else if (op === 9) socket.write(frame(10, payload));
        else if (op !== 10) throw new Error('Unexpected client opcode ' + op);
      }
    } catch (err) { errors.push(String(err)); socket.destroy(); }
  }
  socket.on('data', receive);
  socket.on('close', () => { peer.closed = true; });
  socket.on('error', err => { if (!peer.closed && err.code !== 'ECONNRESET') errors.push(String(err)); });
  if (head.length) receive(head);
  return peer;
}

async function fixture(onlyTarget = false) {
  const peers = [], errors = [], visits = [], configWrites = [];
  let generation = 1;
  let config = onlyTarget ? null : JSON.parse(await readFile(path.join(root, 'config.example.json'), 'utf8'));
  if (config) {
    // The server fixture intentionally starts with a pre-OVR config.
    delete config.notifications.ovr_toolkit_playback_failed;
    config.notifications.monitoring_error = true;
  }
  const html = onlyTarget ? '' : (await readFile(path.join(root, 'src', 'relay.html'), 'utf8')).replaceAll('__CSRF_TOKEN__', token);
  const server = createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    const json = payload => { res.setHeader('Content-Type', 'application/json'); res.end(JSON.stringify(payload)); };
    if (url.pathname.startsWith('/view/')) {
      visits.push(url.pathname);
      if (url.pathname === '/view/isolated') res.setHeader('Cross-Origin-Opener-Policy', 'same-origin');
      res.setHeader('Content-Type', 'text/plain; charset=utf-8');
      res.end('Inert local target: ' + url.pathname);
    } else if (!onlyTarget && url.pathname === '/relay') {
      res.setHeader('Content-Type', 'text/html; charset=utf-8'); res.end(html);
    } else if (!onlyTarget && url.pathname === '/api/history') json({entries:[], detailed_log_mode:false});
    else if (!onlyTarget && url.pathname === '/api/config') {
      if (req.method === 'PUT') {
        let body = '';
        req.on('data', chunk => body += chunk);
        req.on('end', () => {
          try {
            const saved = JSON.parse(body);
            assert.equal(saved.generation, generation);
            assert.equal(typeof saved.notifications.ovr_toolkit_playback_failed, 'boolean');
            configWrites.push(saved);
            delete saved.generation;
            config = saved;
            json({config,generation:++generation,restart_required:false});
          } catch (err) {
            errors.push(String(err)); res.statusCode=400; json({error:{message:String(err)}});
          }
        });
      } else json({config,generation});
    }
    else if (!onlyTarget && url.pathname === '/api/status') json({});
    else if (!onlyTarget && url.pathname === '/api/autostart') json({supported:false,enabled:false});
    else if (!onlyTarget && url.pathname === '/api/rejected-domains') json({events:[]});
    else { res.statusCode = 404; res.end('No fixture route'); }
  });
  server.on('upgrade', (req, socket, head) => {
    if (onlyTarget || req.url !== '/ws' || !req.headers['sec-websocket-key']) { socket.destroy(); return; }
    const accept = createHash('sha1').update(req.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
    socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ' + accept + '\r\n\r\n');
    peers.push(peerFor(socket, head, errors));
  });
  server.listen(0, '127.0.0.1'); await once(server, 'listening');
  const origin = 'http://127.0.0.1:' + server.address().port;
  return {origin, peers, errors, visits, configWrites, async close() {
    for (const peer of peers) peer.socket.destroy();
    server.closeAllConnections();
    await new Promise(resolve => server.close(resolve));
  }};
}

class CDP {
  constructor(ws) {
    this.ws = ws; this.next = 0; this.pending = new Map(); this.exceptions = [];
    ws.addEventListener('message', event => {
      const msg = JSON.parse(event.data);
      if (msg.id) {
        const entry = this.pending.get(msg.id);
        if (!entry) return;
        this.pending.delete(msg.id); clearTimeout(entry.timer);
        if (msg.error) entry.reject(new Error(entry.method + ': ' + JSON.stringify(msg.error)));
        else entry.resolve(msg.result);
      } else if (msg.method === 'Runtime.exceptionThrown') {
        this.exceptions.push(msg.params.exceptionDetails.text + ' ' + (msg.params.exceptionDetails.exception?.description || ''));
      }
    });
    ws.addEventListener('close', () => {
      for (const p of this.pending.values()) { clearTimeout(p.timer); p.reject(new Error('CDP closed')); }
      this.pending.clear();
    });
  }
  command(method, params = {}, sessionId) {
    const id = ++this.next;
    return new Promise((resolve,reject) => {
      const timer = setTimeout(() => { this.pending.delete(id); reject(new Error('CDP timeout: ' + method)); },8000);
      this.pending.set(id,{method,resolve,reject,timer});
      this.ws.send(JSON.stringify({id,method,params,...(sessionId ? {sessionId} : {})}));
    });
  }
  async page() {
    const {targetId} = await this.command('Target.createTarget',{url:'about:blank'});
    const {sessionId} = await this.command('Target.attachToTarget',{targetId,flatten:true});
    await this.command('Page.enable',{},sessionId);
    await this.command('Runtime.enable',{},sessionId);
    return {targetId,sessionId};
  }
  async eval(page, expression) {
    const result = await this.command('Runtime.evaluate',{expression,returnByValue:true,awaitPromise:true},page.sessionId);
    if (result.exceptionDetails) throw new Error('JS evaluation failed: '+JSON.stringify(result.exceptionDetails));
    return result.result.value;
  }
  async click(page, id) {
    await this.command('Target.activateTarget',{targetId:page.targetId});
    const xy = await this.eval(page, `(() => { const el=document.getElementById(${JSON.stringify(id)}); if(!el || el.disabled)return null; el.scrollIntoView({block:'center'}); const r=el.getBoundingClientRect(); return {x:r.x+r.width/2,y:r.y+r.height/2}; })()`);
    assert(xy, 'button must be enabled');
    await this.command('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...xy},page.sessionId);
    await this.command('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...xy},page.sessionId);
  }
  async targets() { return (await this.command('Target.getTargets')).targetInfos.filter(t=>t.type==='page'); }
}

function browserPath() {
  const candidates = [
    process.env.RELAY_TEST_BROWSER,
    process.env['PROGRAMFILES(X86)'] && path.join(process.env['PROGRAMFILES(X86)'],'Microsoft','Edge','Application','msedge.exe'),
    process.env.ProgramFiles && path.join(process.env.ProgramFiles,'Google','Chrome','Application','chrome.exe'),
    '/usr/bin/google-chrome','/usr/bin/chromium'
  ];
  return candidates.find(p=>p && existsSync(p));
}

async function startBrowser(profile) {
  const executable=browserPath();
  assert(executable,'No Chromium/Edge executable; set RELAY_TEST_BROWSER to an installed browser');
  const child=spawn(executable,[
    '--headless=new','--disable-gpu','--no-first-run','--no-default-browser-check',
    '--disable-background-networking','--disable-sync','--disable-component-update',
    '--no-proxy-server','--window-size=1280,900','--remote-debugging-port=0',
    '--remote-debugging-address=127.0.0.1','--user-data-dir='+profile,'about:blank'
  ],{stdio:['ignore','ignore','pipe'],windowsHide:true});
  let stderr='',failure;
  child.on('error',err=>failure=err);
  child.stderr.on('data',b=>stderr=(stderr+b).slice(-3000));
  const stop=async()=>{
    if(child.exitCode===null) {
      child.kill(); await Promise.race([once(child,'exit'),sleep(3000)]);
    }
  };
  try {
    const portFile=await until('isolated DevToolsActivePort',async()=>{
      if(failure) throw failure;
      if(child.exitCode!==null) throw new Error('Browser exited: '+stderr);
      try { return await readFile(path.join(profile,'DevToolsActivePort'),'utf8'); } catch { return false; }
    },15000);
    const [port,endpoint]=portFile.trim().split(/\r?\n/);
    assert(/^\d+$/.test(port) && endpoint.startsWith('/devtools/browser/'));
    const ws=new WebSocket('ws://127.0.0.1:'+port+endpoint);
    await new Promise((resolve,reject)=>{ws.addEventListener('open',resolve,{once:true});ws.addEventListener('error',()=>reject(new Error('CDP connection failed')),{once:true})});
    return {cdp:new CDP(ws),stop};
  } catch(err){await stop();throw err;}
}

const ready = (peer, target, manual) => peer.messages.find(m=>m.kind==='driver_ready' && m.has_target===target && m.manual===manual && m.csrf===token);
const outcome = (peer, eventId) => peer.messages.find(m=>m.kind==='playback_result' && m.event_id===eventId);
const snapshot = (revision,id,url)=>({kind:'snapshot',revision,current:{event_id:id,url},event_id:id});
const fallback = (id,url,allow_new=false)=>({kind:'playback_fallback',event:{event_id:id,url},allow_new});

async function transportSelfTest() {
  const test=await fixture();
  try {
    const client=new WebSocket(test.origin.replace('http:','ws:')+'/ws');
    await new Promise((resolve,reject)=>{client.addEventListener('open',resolve,{once:true});client.addEventListener('error',reject,{once:true})});
    client.send(JSON.stringify({kind:'driver_ready',has_target:false,manual:false,csrf:token}));
    const peer=await until('test WS ready',()=>test.peers[0] && ready(test.peers[0],false,false) && test.peers[0]);
    const received=new Promise(resolve=>client.addEventListener('message',e=>resolve(JSON.parse(e.data)),{once:true}));
    peer.send(snapshot(1,'attempt-1',test.origin+'/view/one'));
    assert.equal((await received).current.event_id,'attempt-1');
    client.close();
    assert.deepEqual(test.errors,[]);
    console.log('PASS: loopback fixture transport only (not a browser test)');
  } finally {await test.close();}
}

async function main() {
  const ui=await fixture(), media=await fixture(true);
  const profile=await mkdtemp(path.join(tmpdir(),'vrchat-relay-browser-'));
  let browser;
  try {
    browser=await startBrowser(profile);
    const c=browser.cdp;
    console.log('Browser:',(await c.command('Browser.getVersion')).product);
    const one=media.origin+'/view/one',two=media.origin+'/view/two',isolated=media.origin+'/view/isolated',three=media.origin+'/view/three';
    const a=await c.page();
    await c.command('Page.navigate',{url:ui.origin+'/relay?window=A'},a.sessionId);
    const pa=await until('A driver ready without target',()=>ui.peers[0] && ready(ui.peers[0],false,false) && ui.peers[0]);
    // Real management-page settings: an older config defaults OFF,
    // Save/Reload carries the opt-in ON, and a second Save turns it OFF.
    await c.click(a,'tab-btn-settings');
    await until('old settings loaded',()=>c.eval(a,"document.getElementById('settings-generation').textContent.includes('1')"));
    const ovrtChecked=()=>c.eval(a,"document.getElementById('set-notif-ovr-toolkit').checked");
    assert.equal(await ovrtChecked(),false);
    await c.click(a,'set-notif-ovr-toolkit');
    assert.equal(await ovrtChecked(),true);
    await c.click(a,'settings-save-btn');
    await until('OVRT option saved ON',()=>ui.configWrites.length===1 && ui.configWrites[0].notifications.ovr_toolkit_playback_failed===true);
    await until('new generation loaded',()=>c.eval(a,"document.getElementById('settings-generation').textContent.includes('2')"));
    await c.click(a,'set-notif-ovr-toolkit');
    assert.equal(await ovrtChecked(),false);
    await c.click(a,'settings-reload-btn');
    await until('OVRT option read back ON',()=>ovrtChecked());
    await c.click(a,'set-notif-ovr-toolkit');
    await c.click(a,'settings-save-btn');
    await until('OVRT option saved OFF',()=>ui.configWrites.length===2 && ui.configWrites[1].notifications.ovr_toolkit_playback_failed===false);
    await until('second generation loaded',()=>c.eval(a,"document.getElementById('settings-generation').textContent.includes('3')"));
    await c.click(a,'tab-btn-playback');
    console.log('PASS: OVR Toolkit setting defaults OFF and saves ON/OFF through real page');
    pa.send(snapshot(1,'a1',one));
    await until('A manual button',()=>c.eval(a,"!document.getElementById('manual-open-btn').disabled"));
    // Simulated audio scan receipts prove the real page renders the latest
    // state without claiming that this fixture has any WASAPI audio.
    const audioSnapshot=(revision,audio,muted)=>({...snapshot(revision,'a1',one),audio,
      playback:{kind:'playback_status',status:'playing',browser_muted:muted}});
    const receipt=()=>c.eval(a,"[document.getElementById('relay-result').textContent,document.getElementById('playback-status').textContent]");
    for(const [revision,audio,muted,message] of [
      [2,'no_session',false,'音声: 対象セッションなし'],
      [3,'unknown',false,'音声: ミュート状態を確認できません'],
      [4,'mute_applied',true,''],
      [5,'not_muted',false,'音声: ミュートされていない対象セッションがあります']
    ]){
      pa.send(audioSnapshot(revision,audio,muted));
      await until('audio receipt '+audio,async()=>{
        const [detail,playback]=await receipt();
        return detail===message && playback.includes('VRChat 側で再生中') &&
          playback.includes('ブラウザはミュート中')===muted;
      });
    }
    await c.click(a,'manual-open-btn');
    await until('A manual owns actual target',()=>ready(pa,true,true));
    const first=await until('first target browser page',async()=>(await c.targets()).find(t=>t.url===one));
    const b=await c.page();
    await c.command('Page.navigate',{url:ui.origin+'/relay?window=B'},b.sessionId);
    const pb=await until('B ready without reference',()=>ui.peers[1] && ready(ui.peers[1],false,false) && ui.peers[1]);
    pb.send(fallback('forbidden-new',two,false));
    assert.equal((await until('B missing target result',()=>outcome(pb,'forbidden-new'))).result,'target_lost');
    assert.equal((await c.targets()).filter(t=>t.url.startsWith(media.origin)).length,1);
    // Disconnect A without destroying its document or the actual video target.
    pa.socket.destroy();
    const reconnect=await until('A reconnect retained WindowProxy',()=>ui.peers[2] && ready(ui.peers[2],true,false) && ui.peers[2],12000);
    reconnect.send(snapshot(6,'a2',two));
    reconnect.send(snapshot(1,'stale',one));
    reconnect.send(audioSnapshot(5,'unknown',false));
    await until('new snapshot text',()=>c.eval(a,`document.getElementById("current-url").textContent===${JSON.stringify(two)}`));
    reconnect.send(fallback('a2',two,false));
    assert.equal((await until('existing target navigation result',()=>outcome(reconnect,'a2'))).result,'navigation_requested');
    // Receiving this fallback result is a barrier after both ordered snapshots.
    assert.equal(await c.eval(a,'document.getElementById("current-url").textContent'),two);
    assert(!(await receipt())[0].includes('ミュート状態を確認できません'));
    const second=await until('same target actually navigated',async()=>(await c.targets()).find(t=>t.url===two));
    assert.equal(second.targetId,first.targetId);
    assert.equal((await c.targets()).filter(t=>t.url.startsWith(media.origin)).length,1);
    // COOP same-origin on a different origin isolates the opener WindowProxy.
    reconnect.send(fallback('coop',isolated,false));
    assert.equal((await until('COOP navigation issued',()=>outcome(reconnect,'coop'))).result,'navigation_requested');
    await until('COOP page loaded',async()=>(await c.targets()).some(t=>t.url===isolated));
    await until('COOP severed opener relationship',async()=>{
      const target=(await c.targets()).find(t=>t.url===isolated);
      if(!target)return false;
      // Browser target metadata can retain an opener id; the actual document's
      // window.opener must be null before testing automatic navigation again.
      let sessionId;
      try {
        ({sessionId}=await c.command('Target.attachToTarget',{targetId:target.targetId,flatten:true}));
        return await c.eval({sessionId},`location.href===${JSON.stringify(isolated)} && document.readyState==="complete" && window.opener===null`);
      } catch (_) { return false; } // transient context replacement during navigation
      finally { if(sessionId) await c.command('Target.detachFromTarget',{sessionId}).catch(()=>{}); }
    });
    reconnect.send(fallback('lost',three,true));
    assert.equal((await until('isolated target not replaced',()=>outcome(reconnect,'lost'))).result,'target_lost');
    assert.equal((await c.targets()).filter(t=>t.url.startsWith(media.origin)).length,1);
    // User manual recovery, then full management-page reload: no auto replay.
    reconnect.send(snapshot(7,'a3',three));
    await until('manual recovery URL',()=>c.eval(a,`document.getElementById("current-url").textContent===${JSON.stringify(three)}`));
    await c.click(a,'manual-open-btn');
    await until('manual recovery page',async()=>(await c.targets()).some(t=>t.url===three));
    const priorIds=new Set((await c.targets()).filter(t=>t.url.startsWith(media.origin)).map(t=>t.targetId));
    await c.command('Page.reload',{},a.sessionId);
    const reloaded=await until('reload has no WindowProxy',()=>ui.peers[3] && ready(ui.peers[3],false,false) && ui.peers[3]);
    reloaded.send(fallback('after-reload',two,true));
    assert.equal((await until('reload no auto replacement',()=>outcome(reloaded,'after-reload'))).result,'target_lost');
    assert((await c.targets()).filter(t=>t.url.startsWith(media.origin)).every(t=>priorIds.has(t.targetId)),
           'reload auto-created an unexpected target');
    assert.deepEqual(ui.errors,[]); assert.deepEqual(media.errors,[]); assert.deepEqual(c.exceptions,[]);
    console.log('PASS: actual browser simulated audio receipt transitions, manual target, two management pages, reconnection retained WindowProxy, same target navigation, COOP loss, manual recovery, reload no automatic replacement; loopback fixtures only');
  } finally {
    if(browser){
      try {await browser.cdp.command('Browser.close');}catch{}
      await browser.stop();
    }
    await ui.close(); await media.close();
    await rm(profile,{recursive:true,force:true,maxRetries:5,retryDelay:200});
  }
}

if(process.argv.includes('--transport-only')) await transportSelfTest();
else await main();
