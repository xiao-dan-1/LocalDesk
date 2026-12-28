// @ts-check
/** @param {HTMLCanvasElement} canvas @param {(msg:import("./protocol.js").Command)=>void} send */
export function attachInput(canvas, send) {
  const controller = new AbortController();
  const {signal} = controller;
  const release = () => send({type: "release_all"});
  window.addEventListener("blur", release, {signal});
  canvas.addEventListener("blur", release, {signal});
  document.addEventListener("visibilitychange", () => { if (document.hidden) release(); }, {signal});
  /** @param {KeyboardEvent} e */
  function key(e) {
    if (e.isComposing || !e.code) return;
    e.preventDefault();
    send({type: "key", code: e.code, pressed: e.type === "keydown"});
  }
  canvas.addEventListener("keydown", key, {signal});
  canvas.addEventListener("keyup", key, {signal});

  /** @param {MouseEvent} e */
  function position(e) {
    const rect = canvas.getBoundingClientRect();
    if (!(rect.width > 0 && rect.height > 0)) return null;
    const x = (e.clientX - rect.left) / rect.width;
    const y = (e.clientY - rect.top) / rect.height;
    if (!Number.isFinite(x) || !Number.isFinite(y)) return null;
    return {x: Math.max(0, Math.min(1, x)), y: Math.max(0, Math.min(1, y))};
  }
  canvas.addEventListener("pointermove", e => {
    const pos = position(e);
    if (pos) send({type: "mouse_move", ...pos});
  }, {signal});
  /** @param {PointerEvent} e */
  function action(e) {
    const pos = position(e);
    const button = ["left", "middle", "right", "x1", "x2"][e.button];
    if (!button || !pos) return;
    e.preventDefault();
    const pressed = e.type === "pointerdown";
    if (pressed) {
      canvas.focus({preventScroll: true});
      canvas.setPointerCapture(e.pointerId);
    }
    send({type: "mouse_button", button, pressed, ...pos});
  }
  canvas.addEventListener("pointerdown", action, {signal});
  canvas.addEventListener("pointerup", action, {signal});
  canvas.addEventListener("pointercancel", release, {signal});
  canvas.addEventListener("contextmenu", e => e.preventDefault(), {signal});
  canvas.addEventListener("wheel", e => {
    const pos = position(e);
    if (!pos) return;
    e.preventDefault();
    send({type: "mouse_wheel", dx: Math.sign(e.deltaX), dy: -Math.sign(e.deltaY), ...pos});
  }, {signal, passive: false});
  return function detach() { controller.abort(); };
}
