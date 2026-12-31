#![cfg(all(test, not(windows)))]

use rquickjs::{
    loader::{FileResolver, ScriptLoader},
    CatchResultExt, Context, Module, Runtime,
};

// A fresh browser per test. Cargo runs the binary in the package directory.
fn browser(test: &str) -> Result<(), String> {
    let rt = Runtime::new().map_err(|e| format!("QuickJS runtime: {e}"))?;
    rt.set_loader(FileResolver::default(), ScriptLoader::default());
    Context::full(&rt)
        .map_err(|e| format!("QuickJS context: {e}"))?
        .with(|ctx| -> Result<(), String> {
            ctx.eval::<(), _>(BROWSER)
                .catch(&ctx)
                .map_err(|e| format!("browser stubs: {e}"))?;
            Module::evaluate(ctx.clone(), "assets/test.js", format!("{IMPORTS}\n{test}"))
                .catch(&ctx)
                .map_err(|e| format!("module load: {e}"))?
                .finish::<()>()
                .catch(&ctx)
                .map_err(|e| format!("module execution: {e}"))?;
            Ok(())
        })
}

const BROWSER: &str = r#"
globalThis.__raf = [];
globalThis.atob = value => {
  const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let bits = 0, count = 0, out = "";
  for (const ch of value.replace(/=/g, "")) {
    bits = (bits << 6) | alphabet.indexOf(ch); count += 6;
    if (count >= 8) { count -= 8; out += String.fromCharCode((bits >> count) & 255); }
  }
  return out;
};
globalThis.requestAnimationFrame = callback => { __raf.push(callback); return __raf.length; };
globalThis.cancelAnimationFrame = id => { if (id > 0) __raf[id - 1] = null; };
globalThis.VideoFrame = class {
  constructor() { this.displayWidth = 2; this.displayHeight = 2; this.codedWidth = 2; this.codedHeight = 2; this.closed = false; }
  close() { this.closed = true; }
};
globalThis.EncodedVideoChunk = class { constructor(value) { Object.assign(this, value); } };
globalThis.VideoDecoder = class {
  static instances = [];
  constructor(callbacks) { this.callbacks = callbacks; this.state = "unconfigured"; this.decoded = []; VideoDecoder.instances.push(this); }
  configure(config) { this.config = config; this.state = "configured"; }
  decode(chunk) {
    if (globalThis.__throwDecode) throw new Error("synthetic decode failure");
    this.decoded.push(chunk); if (globalThis.__emitFrame) this.callbacks.output(new VideoFrame());
  }
  flush() { return Promise.resolve(); }
  close() { this.state = "closed"; }
};
globalThis.window = globalThis;
globalThis.isSecureContext = true;
globalThis.addEventListener = globalThis.setInterval = () => {};
globalThis.location = {protocol:"http:", host:"localhost", hash:""};
globalThis.ResizeObserver = class { observe() {} };
globalThis.AbortController = class { abort() {} };
globalThis.Event = class { constructor(type){ this.type=type; } };
globalThis.nodes = {};
globalThis.document = {
  addEventListener, querySelectorAll: () => [],
  querySelector: () => ({content:"loopback",remove(){}}),
  getElementById: id => nodes[id] ??= {
    addEventListener, dispatchEvent(){}, classList:{toggle(){}}, removeAttribute(){},
    getContext: () => ({drawImage(){},clearRect(){}})
  }
};
globalThis.sent = [];
globalThis.WebSocket = class {
  static OPEN = 1;
  readyState = 1;
  constructor(){ globalThis.socket = this; }
  send(message){ sent.push(JSON.parse(message)); }
};
"#;

const IMPORTS: &str = r#"
import "./app.js";
import {parseWireFrame, detectClientProfile, decodeBase64} from "./protocol.js";
function check(ok, message){ if (!ok) throw Error(message); }
function packet(seq, flags=1) {
  const b = new ArrayBuffer(33), v = new DataView(b);
  v.setUint16(0,0x4c44); v.setUint8(2,1); v.setUint8(5,flags);
  v.setBigUint64(8,seq,true); v.setUint32(16,640,true); v.setUint32(20,480,true);
  v.setBigUint64(24,123n,true); v.setUint8(32,42);
  return b;
}
function deliver(data){ socket.onmessage({data}); }
function configure(){
  deliver(JSON.stringify({type:"video_config",generation:1,codec:"avc1",encapsulation:"annexb"}));
}
function current(){return VideoDecoder.instances.at(-1);}
function tick(){for(const callback of __raf.splice(0)) callback?.();}
function expect(...numbers){
  const expected=numbers.map(after_seq=>({type:"request_recovery",after_seq}));
  check(JSON.stringify(sent)===JSON.stringify(expected),"unexpected commands "+JSON.stringify(sent));
}
deliver(JSON.stringify({type:"welcome",generation:1}));
configure();
"#;

#[test]
fn js_protocol() {
    assert!(browser(
        r#"
    const {header:h,payload}=parseWireFrame(packet(9007199254740993n,3));
    check(h.isKeyframe && h.isAvcc && h.seq===9007199254740993n && h.captureUs===123n &&
          h.width===640 && h.height===480 && payload.length===1 && payload[0]===42,"wire");
    for(const invalid of [new ArrayBuffer(32),packet(1n,4)]){
      let failed=false;
      try{parseWireFrame(invalid)} catch {failed=true}
      check(failed,"invalid header");
    }
    check(detectClientProfile("Chrome Safari").allow_intra_refresh,"Chrome");
    check(detectClientProfile("Safari").encapsulation==="avcc","Safari");
    check(decodeBase64("AP8=").join()==="0,255","base64");
    "#,
    ).is_ok());
}

#[test]
fn js_configure_requires_key() {
    assert!(browser(
        r#"
    deliver(packet(1n,0));
    check(current().decoded.length===0,"delta before IDR");
    deliver(packet(2n)); deliver(packet(3n,0));
    check(current().decoded.map(x=>x.type).join()==="key,delta","chunk type");
    configure(); deliver(packet(4n,0));
    check(current().decoded.length===0,"delta after configure");
    expect();
    "#,
    ).is_ok());
}

#[test]
fn js_decoder_errors_and_explicit_refresh() {
    assert!(browser(
        r#"
    const old=current();
    globalThis.__throwDecode=true;
    deliver(packet(9007199254740993n));
    globalThis.__throwDecode=false;
    check(old.state==="closed" && current()!==old,"sync rebuild");
    expect("9007199254740993");
    const next=current();
    deliver(packet(5n)); deliver(packet(6n,0));
    await Promise.resolve().then(()=>next.callbacks.error(Error("async")));
    check(next.state==="closed" && current()!==next,"async rebuild");
    const stale=new VideoFrame();
    next.callbacks.output(stale); next.callbacks.error(Error("stale"));
    check(stale.closed,"stale output");
    expect("9007199254740993","6");
    current().callbacks.error(Error("before IDR"));
    expect("9007199254740993","6",null);
    nodes.pause.onclick(); sent.length=0;
    current().callbacks.error(Error("paused")); nodes.keyframe.onclick();
    expect();
    nodes.pause.onclick(); sent.length=0; nodes.keyframe.onclick();
    check(JSON.stringify(sent)==='[{"type":"request_keyframe"}]',"explicit refresh");
    "#,
    ).is_ok());
}

#[test]
fn js_flush_and_frame_ownership() {
    assert!(browser(
        r#"
    globalThis.structuredClone=x=>x;
    deliver(packet(7n));
    const frames=[new VideoFrame(),new VideoFrame(),new VideoFrame()];
    current().callbacks.output(frames[0]); current().callbacks.output(frames[1]); tick();
    const flush=__localdeskDebug.flush();
    await Promise.resolve(); tick(); await flush;
    expect("7");
    deliver(packet(8n,0));
    check(current().decoded.length===1,"delta after flush");
    const other=__localdeskDebug.flush();
    deliver(packet(9n)); await Promise.resolve(); tick(); await other;
    expect("7");
    current().callbacks.output(frames[2]); configure();
    const m=__localdeskDebug.snapshot().decoder;
    check(frames.every(f=>f.closed) && m.outstandingFrames===0 && m.framesClosed===3 &&
          m.framesOverwritten===1 && m.framesRendered===1,"frame lifetime");
    "#,
    ).is_ok());
}
