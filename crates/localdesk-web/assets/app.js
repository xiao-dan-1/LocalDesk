// @ts-check
import { parseWireFrame, detectClientProfile, decodeBase64 } from "./protocol.js";
import { Decoder } from "./decoder.js";
import { attachInput } from "./input.js";
import { createCursor } from "./cursor.js";

/** @typedef {import("./protocol.js").Control} Control */
/** @param {string} id */
function element(id) {
  const node = document.getElementById(id);
  if (!node) throw new Error("Missing " + id);
  return node;
}
const canvas = /** @type {HTMLCanvasElement} */ (element("screen"));
const phase = element("phase"), overlay = element("overlay"), osd = element("osd");
const monitors = /** @type {HTMLSelectElement} */ (element("monitors"));
const clipboard = /** @type {HTMLTextAreaElement} */ (element("clipboard"));
const preview = /** @type {HTMLImageElement} */ (element("preview"));
const cursor = createCursor(element("stage"), canvas, /** @type {HTMLImageElement} */ (element("remote-cursor")));
const meta = /** @type {HTMLMetaElement} */ (document.querySelector('meta[name="localdesk-ws-token"]'));
const token = meta.content;
meta.remove();

/** @type {WebSocket|null} */ let socket = null;
/** @type {Extract<Control,{type:"welcome"}>|null} */ let welcome = null;
/** @type {Extract<Control,{type:"session_ended"}>|null} */ let ended = null;
/** @type {Extract<Control,{type:"stats"}>|null} */ let stats = null;
/** @type {import("./protocol.js").VideoConfig|null} */ let videoConfig = null;
/** @type {()=>void} */ let detach = () => {};
let paused = false, lastError = "", rtt = 0;
let decoder = new Decoder(canvas, requestKeyframe, report);

/** @param {import("./protocol.js").Command} command */
function send(command) {
  if (socket?.readyState === WebSocket.OPEN) socket.send(JSON.stringify(command));
}
function requestKeyframe() { if (!paused) send({type: "request_keyframe"}); }
/** @param {string} message */
function report(message) {
  lastError = message;
  element("notice").textContent = message;
}
function updateOsd() {
  const d = decoder.snapshot();
  osd.textContent = [
    d.displayWidth + "×" + d.displayHeight, videoConfig?.codec, videoConfig?.encapsulation,
    welcome?.intra_refresh ? "IR on" : "IR off", "QUIC " + (stats?.quic_rtt_ms ?? 0).toFixed(1) + " ms",
    "WS " + rtt.toFixed(1) + " ms", "RX " + (stats?.frames_received ?? 0),
    "IDR " + d.keys, "Decoded " + d.framesDecoded, "Drawn " + d.framesRendered,
    "Replaced " + d.framesOverwritten, "Errors " + d.decodeErrors
  ].filter(Boolean).join("  ·  ");
}

/** @param {string} reason */
function disconnected(reason) {
  decoder.reset();
  cursor.reset();
  detach();
  phase.textContent = "Disconnected";
  element("reason").textContent = reason;
  overlay.hidden = false;
}

/** @param {Control} msg */
function control(msg) {
  switch (msg.type) {
    case "welcome":
      welcome = msg;
      videoConfig = null;
      paused = false;
      element("pause").textContent = "Pause";
      phase.textContent = msg.host_name;
      overlay.hidden = true;
      decoder.reset();
      cursor.reset();
      break;
    case "video_config":
      if (msg.generation !== welcome?.generation) return;
      videoConfig = msg;
      decoder.configure(msg);
      break;
    case "monitors":
      monitors.replaceChildren(...msg.monitors.map(m =>
        new Option(m.name + " · " + m.width + "×" + m.height, String(m.index))));
      monitors.value = String(msg.active_index);
      monitors.disabled = msg.monitors.length < 2;
      break;
    case "host_status":
      element("notice").textContent = msg.input_block_reason ||
        (msg.locked ? (msg.can_unlock ? "Locked · use LocalDesk unlock" : "Host locked") : "");
      break;
    case "cursor_shape": case "cursor_pos": cursor.update(msg); break;
    case "clipboard_text":
      clipboard.value = msg.text;
      preview.hidden = true;
      element("notice").textContent = "Remote text received";
      break;
    case "clipboard_png":
      preview.src = "data:image/png;base64," + msg.png_b64;
      preview.hidden = false;
      clipboard.value = "";
      element("notice").textContent = "Remote image received";
      break;
    case "stats": stats = msg; break;
    case "status":
      phase.textContent = msg.banner;
      decoder.reset();
      cursor.reset();
      break;
    case "pong": rtt = performance.now() - msg.client_ms; break;
    case "session_ended": ended = msg; disconnected(msg.message); break;
    case "error": report(msg.message); break;
  }
}

function connect() {
  detach();
  socket?.close();
  decoder.reset();
  decoder = new Decoder(canvas, requestKeyframe, report);
  ended = null;
  welcome = null;
  stats = null;
  videoConfig = null;
  report("");
  overlay.hidden = true;
  phase.textContent = "Connecting";
  if (!window.isSecureContext || typeof VideoDecoder === "undefined") {
    disconnected("WebCodecs unavailable in this browser");
    return;
  }
  const ws = new WebSocket("ws://" + location.host + "/ws?token=" + encodeURIComponent(token));
  socket = ws;
  ws.binaryType = "arraybuffer";
  detach = attachInput(canvas, send);
  ws.onopen = () => {
    if (ws === socket) send({type: "client_hello", codecs: ["h264"], ...detectClientProfile(navigator.userAgent)});
  };
  ws.onmessage = event => {
    if (ws !== socket || ended) return;
    try {
      if (typeof event.data === "string") control(JSON.parse(event.data));
      else {
        const {header, payload} = parseWireFrame(event.data);
        decoder.decode(header, payload);
      }
    } catch (error) {
      report(String(error));
      decoder.reset();
      requestKeyframe();
    }
  };
  ws.onclose = event => {
    if (ws === socket && !ended) disconnected(event.code === 4001 ? "Connected in another tab" : "Connection lost");
  };
}

element("pause").onclick = () => {
  paused = !paused;
  send({type: "set_streaming", paused});
  element("pause").textContent = paused ? "Resume" : "Pause";
  requestKeyframe();
};
element("keyframe").onclick = requestKeyframe;
element("reconnect").onclick = connect;
element("osd-toggle").onclick = () => {
  osd.hidden = !osd.hidden;
  element("osd-toggle").setAttribute("aria-pressed", String(!osd.hidden));
};
element("fullscreen").onclick = () => {
  const action = document.fullscreenElement ? document.exitFullscreen() : document.documentElement.requestFullscreen();
  action.catch(error => report(String(error)));
};
monitors.onchange = () => send({type: "switch_monitor", index: Number(monitors.value)});
clipboard.oninput = () => { preview.hidden = true; };
element("send").onclick = () => send({type: "clipboard_text", text: clipboard.value});
element("read").onclick = async () => {
  try {
    const items = await navigator.clipboard.read();
    for (const item of items) {
      if (item.types.includes("image/png")) {
        const file = new FileReader();
        const owner = socket;
        file.onload = () => {
          if (owner === socket) send({type: "clipboard_png", png_b64: String(file.result).split(",")[1]});
        };
        file.readAsDataURL(await item.getType("image/png"));
        return;
      }
    }
    clipboard.value = await navigator.clipboard.readText();
    preview.hidden = true;
    send({type: "clipboard_text", text: clipboard.value});
  } catch (error) { report(String(error)); }
};
element("copy").onclick = async () => {
  try {
    if (preview.hidden) await navigator.clipboard.writeText(clipboard.value);
    else {
      const png = new Blob([decodeBase64(preview.src.split(",")[1])], {type: "image/png"});
      await navigator.clipboard.write([new ClipboardItem({"image/png": png})]);
    }
  } catch (error) { report(String(error)); }
};

setInterval(() => {
  if (welcome && !ended) send({type: "ping", client_ms: performance.now()});
  updateOsd();
}, 1000);
window.addEventListener("pagehide", () => {
  send({type: "release_all"});
  detach();
  socket?.close();
  decoder.reset();
});
window.addEventListener("pageshow", event => { if (event.persisted) connect(); });
Object.defineProperty(window, "__localdeskDebug", {value: Object.freeze({
  snapshot: () => structuredClone({phase: phase.textContent, welcome, videoConfig, stats, ended,
    decoder: decoder.snapshot(), paused, rtt, lastError}),
  flush: () => decoder.flush(),
  detectClientProfile
})});
connect();
