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
/** @param {string} name */
function takeMeta(name) {
  const meta = /** @type {HTMLMetaElement} */ (document.querySelector('meta[name="' + name + '"]'));
  const value = meta.content;
  meta.remove();
  return value;
}
const authMode = takeMeta("localdesk-auth-mode");
const token = takeMeta("localdesk-ws-token");
const cookieMode = authMode !== "loopback";
const protocol = location.protocol === "https:" ? "wss:" : "ws:";
const authOverlay = element("auth-overlay"), authError = element("auth-error");
const accessToken = /** @type {HTMLInputElement} */ (element("access-token"));
const authSubmit = /** @type {HTMLButtonElement} */ (element("auth-submit"));
const lockWeb = /** @type {HTMLButtonElement} */ (element("lock-web"));

/** @type {WebSocket|null} */ let socket = null;
/** @type {Extract<Control,{type:"welcome"}>|null} */ let welcome = null;
/** @type {Extract<Control,{type:"session_ended"}>|null} */ let ended = null;
/** @type {Extract<Control,{type:"stats"}>|null} */ let stats = null;
/** @type {import("./protocol.js").VideoConfig|null} */ let videoConfig = null;
/** @type {()=>void} */ let detach = () => {};
let resumeRecovery = false;
let paused = false, lastError = "", rtt = 0;
let decoder = new Decoder(canvas, requestRecovery, report);

/** @param {import("./protocol.js").Command} command */
function send(command) {
  if (socket?.readyState === WebSocket.OPEN) socket.send(JSON.stringify(command));
}
/** @param {bigint|null} seq */
function requestRecovery(seq) {
  if (!paused) send({type: "request_recovery", after_seq: seq?.toString() ?? null});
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
      resumeRecovery = false;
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

/** @param {boolean} locked */
function setLocked(locked) {
  resumeRecovery = false;
  paused = false;
  element("pause").textContent = "Pause";
  authOverlay.hidden = !locked;
  lockWeb.hidden = !cookieMode || locked;
  for (const node of document.querySelectorAll("header, main, footer")) {
    if (node instanceof HTMLElement) node.inert = locked;
  }
  authError.textContent = "";
  accessToken.value = "";
  if (!locked) return;
  send({type: "release_all"});
  detach();
  socket?.close();
  socket = null;
  decoder.reset();
  decoder = new Decoder(canvas, requestRecovery, report);
  cursor.reset();
  welcome = ended = stats = videoConfig = null;
  canvas.getContext("2d")?.clearRect(0, 0, canvas.width, canvas.height);
  clipboard.value = "";
  preview.removeAttribute("src");
  preview.hidden = true;
  overlay.hidden = true;
  phase.textContent = "Locked";
  report("");
  accessToken.focus();
}

/** @param {string} token */
async function unlock(token, fromFragment = false) {
  if (authSubmit.disabled) return;
  authSubmit.disabled = true;
  authError.textContent = "";
  accessToken.value = "";
  try {
    const response = await fetch("/auth", {
      method: "POST", credentials: "same-origin",
      headers: {"Content-Type": "application/json"}, body: JSON.stringify({token})
    });
    if (response.status === 200) {
      if (fromFragment) return;
      setLocked(false);
      connect();
      return;
    }
    authError.textContent = response.status === 429 ? "Too many attempts. Try again in a minute."
      : response.status === 403 ? "Invalid web access token." : "Could not unlock. Try again.";
  } catch {
    authError.textContent = "Gateway unavailable. Check your connection.";
  } finally {
    authSubmit.disabled = false;
    if (fromFragment) {
      replaceFragment();
    } else if (!authOverlay.hidden) {
      accessToken.focus();
    }
  }
}
element("auth-form").onsubmit = event => {
  event.preventDefault();
  void unlock(accessToken.value);
};
lockWeb.onclick = async () => {
  lockWeb.disabled = true;
  try {
    const response = await fetch("/logout", {method: "POST", credentials: "same-origin"});
    if (!response.ok) throw new Error();
    setLocked(true);
  } catch {
    report("Could not revoke the session. Try locking again.");
  } finally {
    lockWeb.disabled = false;
  }
};

function connect() {
  if (!authOverlay.hidden) return;
  detach();
  socket?.close();
  decoder.reset();
  decoder = new Decoder(canvas, requestRecovery, report);
  resumeRecovery = false;
  paused = false;
  element("pause").textContent = "Pause";
  ended = null;
  welcome = null;
  stats = null;
  videoConfig = null;
  report("");
  overlay.hidden = true;
  phase.textContent = "Connecting";
  if (!window.isSecureContext) {
    disconnected("A secure context is required. Open the gateway over HTTPS.");
    return;
  }
  if (typeof VideoDecoder === "undefined") {
    disconnected("WebCodecs unavailable in this browser");
    return;
  }
  const path = cookieMode ? "/ws" : "/ws?token=" + encodeURIComponent(token);
  const ws = new WebSocket(protocol + "//" + location.host + path);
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
      resumeRecovery = paused && !!videoConfig;
      requestRecovery(null);
    }
  };
  ws.onclose = async event => {
    if (ws !== socket || ended) return;
    disconnected(event.code === 4001 ? "Connected in another tab" : "Connection lost");
    if (cookieMode && !welcome) {
      try {
        const response = await fetch("/auth/status", {credentials: "same-origin"});
        if (response.ok && !(await response.json()).authenticated && ws === socket) setLocked(true);
      } catch {
        // The gateway may still be restarting. Keep Reconnect available.
      }
    }
  };
}

element("pause").onclick = () => {
  paused = !paused;
  if (!paused && resumeRecovery && videoConfig) {
    try {
      decoder.configure(videoConfig);
      resumeRecovery = false;
    } catch (error) { report(String(error)); }
  }
  send({type: "set_streaming", paused});
  element("pause").textContent = paused ? "Resume" : "Pause";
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
        file.onerror = () => report("Could not read clipboard image.");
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
    decoder: decoder.snapshot(), paused, rtt, lastError,
    transport: location.protocol === "https:" ? "wss" : "ws", authRequired: !authOverlay.hidden}),
  flush: () => decoder.flush(),
  detectClientProfile
})});

// Chrome retains the original typed URL after replaceState. Replace the
// navigation entry too, carrying over only a fixed, non-secret error message.
const errorKey = "localdesk-auth-error";
function replaceFragment() {
  try {
    if (authError.textContent) sessionStorage.setItem(errorKey, authError.textContent);
  } catch { /* Storage can be disabled. */ }
  location.replace(location.pathname + location.search);
}

function start() {
  const fragment = location.hash;
  const hasToken = cookieMode && fragment.startsWith("#token=");
  if (hasToken) history.replaceState(null, "", location.pathname + location.search);
  if (authMode === "cookie_required") {
    setLocked(true);
    if (hasToken) {
      try {
        void unlock(decodeURIComponent(fragment.slice(7)), true);
      } catch {
        authError.textContent = "Invalid web access token.";
        replaceFragment();
      }
    } else {
      try {
        authError.textContent = sessionStorage.getItem(errorKey) ?? "";
        sessionStorage.removeItem(errorKey);
      } catch { /* Storage can be disabled. */ }
    }
  } else if (hasToken) {
    replaceFragment();
  } else {
    setLocked(false);
    connect();
  }
}
start();
