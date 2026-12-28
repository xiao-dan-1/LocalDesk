// @ts-check
/** @typedef {{isKeyframe:boolean,isAvcc:boolean,seq:bigint,width:number,height:number,captureUs:bigint}} WireHeader */
/** @typedef {{type:"video_config",generation:number,codec:string,width:number,height:number,intra_refresh:boolean,encapsulation:"annexb"|"avcc",description_b64?:string}} VideoConfig */
/** @typedef {{type:"cursor_shape",shape_hash:string,width:number,height:number,hotspot_x:number,hotspot_y:number,rgba_b64:string,visible:boolean}} Shape */
/** @typedef {{type:"cursor_pos",x:number,y:number,visible:boolean}} Position */
/** @typedef {{type:string,[key:string]:unknown}} Command */
/** @typedef {{type:"welcome",generation:number,host_name:string,encoder:string,intra_refresh:boolean,encapsulation:string}|VideoConfig|Shape|Position|
 * {type:"monitors",monitors:{index:number,name:string,width:number,height:number}[],active_index:number}|
 * {type:"host_status",locked:boolean,can_unlock:boolean,input_block_reason:string|null}|
 * {type:"clipboard_text",text:string}|{type:"clipboard_png",png_b64:string}|
 * {type:"stats",frames_received:number,idr_frames:number,pli_user:number,pli_network:number,pli_consumer:number,video_bytes:number,clock_offset_us:number,quic_rtt_ms:number}|
 * {type:"status",phase:string,banner:string}|{type:"pong",client_ms:number,gateway_us:number}|
 * {type:"session_ended",reason:string,retryable:boolean,message:string}|{type:"error",message:string}} Control */

/** @param {ArrayBuffer} buffer */
export function parseWireFrame(buffer) {
  if (buffer.byteLength <= 32) throw new Error("Truncated video packet");
  const v = new DataView(buffer);
  const flags = v.getUint8(5);
  if (v.getUint16(0) !== 0x4c44 || v.getUint8(2) !== 1 ||
      v.getUint16(3) !== 0 || flags & ~3 || v.getUint16(6) !== 0) {
    throw new Error("Invalid H.264 4:2:0 header");
  }
  /** @type {WireHeader} */
  const header = {
    isKeyframe: !!(flags & 1), isAvcc: !!(flags & 2), seq: v.getBigUint64(8, true),
    width: v.getUint32(16, true), height: v.getUint32(20, true),
    captureUs: v.getBigUint64(24, true)
  };
  return { header, payload: new Uint8Array(buffer, 32) };
}

/** @param {string} userAgent */
export function detectClientProfile(userAgent) {
  const chrome = /Chrome|Chromium|Edg\//i.test(userAgent);
  const safari = !chrome && /Safari/i.test(userAgent) && !/Android|CriOS|FxiOS|EdgiOS/i.test(userAgent);
  return { allow_intra_refresh: chrome, encapsulation: safari ? "avcc" : "annexb" };
}

/** @param {string} value */
export function decodeBase64(value) {
  return Uint8Array.from(atob(value), ch => ch.charCodeAt(0));
}
