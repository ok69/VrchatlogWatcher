/* Session-only ownership of OVR window-capture overlays; never opens media. */
(function(root) {
  'use strict';
  function number(value) {
    if (typeof value !== 'number' && !(typeof value === 'string' && /^-?\d+$/.test(value))) return NaN;
    const n = Number(value);
    return Number.isSafeInteger(n) ? n : NaN;
  }
  function windowsFrom(raw) {
    if (!raw || typeof raw !== 'object') throw Error('ウィンドウ一覧を取得できません');
    const rows = Array.isArray(raw) ? raw : Object.entries(raw);
    const windows = new Map(), ambiguous=new Set();
    for (const row of rows) {
      if (!row || typeof row !== 'object') continue;
      const handle = number(Array.isArray(row)?row[0]:row.Key ?? row.key);
      const title = Array.isArray(row)?row[1]:row.Value ?? row.value;
      if (!Number.isSafeInteger(handle) || handle===0 || typeof title!=='string' || !title.trim()) continue;
      if (windows.has(handle) && windows.get(handle)!==title) ambiguous.add(handle);
      windows.set(handle,title);
    }
    return [...windows].filter(([h])=>!ambiguous.has(h)).map(([handle,title])=>({handle,title}));
  }
  function ids(raw) {
    if (!Array.isArray(raw)) throw Error('オーバーレイ一覧を取得できません');
    const result = new Set();
    for (const value of raw) {
      const n = number(value);
      if (!Number.isSafeInteger(n) || n<0) throw Error('オーバーレイ一覧を取得できません');
      result.add(n);
    }
    return result;
  }
  const transform = role => ({
    posX:0,posY:1.4,posZ:1.0,rotX:0,rotY:0,rotZ:0,size:role==='video'?1.2:0.85,
    opacity:1,curvature:0,framerate:role==='video'?30:15,ecoMode:role==='management',
    lookHiding:false,attachedDevice:0,shouldSave:false
  });
  class Recall {
    constructor(api) {
      this.api=api; this.slots={management:null,video:null}; this.busy=false;
      this.closedWhileSpawning=null;
    }
    state(role) { return this.slots[role] && {...this.slots[role]}; }
    async exclusive(role,fn) {
      if (!Object.prototype.hasOwnProperty.call(this.slots,role)) throw Error('不明な役割');
      if (this.busy) throw Error('処理中です');
      this.busy=true;
      try {return await fn();} finally {this.busy=false;}
    }
    async windows() {return windowsFrom(await this.api.titles());}
    async bind(role,selection) {
      return this.exclusive(role,async()=>{
        if (this.slots[role]) throw Error(this.slots[role].status==='ready'?'割当済みです':'旧オーバーレイを閉じたことを再確認してください');
        if (!selection || !Number.isSafeInteger(selection.handle) || !selection.handle || typeof selection.title!=='string') throw Error('対象を選択してください');
        const found=(await this.windows()).find(w=>w.handle===selection.handle&&w.title===selection.title);
        if (!found) throw Error('対象が変わりました。一覧を更新してください');
        if (Object.values(this.slots).some(slot=>slot?.handle===found.handle)) throw Error('同じウィンドウは割当済みです');
        const before=ids(await this.api.overlays());
        // A close event may be missed. Release only slots whose known UID
        // is absent from this fresh list, before native spawn can reuse it.
        this.clearMissing(before);
        // Before the first mutating API call, record ownership uncertainty.
        const slot={handle:found.handle,title:found.title,uid:null,status:'uncertain'};
        this.slots[role]=slot;
        try {
          // Native close events and the spawn callback are independent.
          // UID is unknown until the callback: remember intervening closes
          // and never capture/bring a UID already reported closed.
          this.closedWhileSpawning=new Set();
          const uid=number(await this.api.spawn(transform(role)));
          if (this.closedWhileSpawning.has(uid)) throw Error('作成中にオーバーレイが閉じた可能性があります');
          this.closedWhileSpawning=null;
          if (!Number.isSafeInteger(uid)||uid<0||before.has(uid)) throw Error('新規UIDを確認できません');
          slot.uid=uid;
          await this.api.capture(uid,found.handle);
          // SetContents has no documented acknowledgement. Type readback
          // proves a capture-type overlay, not the HWND or visible pixels.
          if (number(await this.api.type(uid))!==2) throw Error('捕捉種類を確認できません');
          if (this.slots[role]!==slot) throw Error('作成中にオーバーレイが閉じました');
          await this.api.bring(uid);
          if (this.slots[role]!==slot) throw Error('呼び出し中にオーバーレイが閉じました');
          slot.status='ready'; return {...slot};
        } catch(e) {throw Error('作成結果不明。Window Listで旧オーバーレイを再確認してください: '+e.message);}
        finally {this.closedWhileSpawning=null;}
      });
    }
    async recall(role) {
      return this.exclusive(role,async()=>{
        const slot=this.slots[role];
        if (!slot) throw Error('未割当です');
        if (slot.status!=='ready') throw Error('旧オーバーレイを再確認してください');
        const current=(await this.windows()).find(w=>w.handle===slot.handle);
        if (!current) {slot.status='lost';throw Error('対象ウィンドウが見つかりません');}
        if (!ids(await this.api.overlays()).has(slot.uid)) {slot.status='lost';throw Error('オーバーレイが閉じています。再確認してください');}
        if (number(await this.api.type(slot.uid))!==2) {slot.status='lost';throw Error('オーバーレイの種類が変わりました');}
        if (this.slots[role]!==slot) throw Error('オーバーレイを再確認してください');
        slot.title=current.title;
        await this.api.bring(slot.uid);
        if (this.slots[role]!==slot) throw Error('オーバーレイを再確認してください');
        return {...slot};
      });
    }
    overlayClosed(uid) {
      const closed=number(uid);
      if (!Number.isSafeInteger(closed)||closed<0) return;
      this.closedWhileSpawning?.add(closed);
      for(const role of Object.keys(this.slots)) if(this.slots[role]?.uid===closed) this.slots[role]=null;
    }
    clearMissing(existing) {
      for(const role of Object.keys(this.slots)){
        const slot=this.slots[role];
        if(slot && slot.uid!==null && !existing.has(slot.uid)) this.slots[role]=null;
      }
    }
    async reconcile() {
      if(this.busy) throw Error('処理中です');
      this.busy=true;
      try {
        const existing=ids(await this.api.overlays());
        this.clearMissing(existing);
      } finally {this.busy=false;}
    }
  }
  if (typeof module!=='undefined' && module.exports) module.exports={Recall,windowsFrom};
  else root.WatcherRecall={Recall,windowsFrom};
})(typeof window==='undefined'?null:window);
