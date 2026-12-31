// @ts-check
import { decodeBase64 } from "./protocol.js";

/** @param {HTMLElement} stage @param {HTMLCanvasElement} canvas @param {HTMLImageElement} icon */
export function createCursor(stage, canvas, icon) {
  /** @type {Map<string,string>} */
  const cache = new Map();
  /** @type {import("./protocol.js").Shape|null} */
  let shape = null;
  /** @type {import("./protocol.js").Position|null} */
  let pos = null;
  let visible = false;

  function layout() {
    icon.hidden = !(visible && shape && pos);
    canvas.classList.toggle("remote", !icon.hidden);
    if (!shape || !pos || icon.hidden) return;
    if (!(canvas.width > 0 && canvas.height > 0)) {
      icon.hidden = true;
      canvas.classList.remove("remote");
      return;
    }
    const c = canvas.getBoundingClientRect(), s = stage.getBoundingClientRect();
    const sx = c.width / canvas.width, sy = c.height / canvas.height;
    const x = c.left - s.left + pos.x * c.width - shape.hotspot_x * sx;
    const y = c.top - s.top + pos.y * c.height - shape.hotspot_y * sy;
    icon.style.transform = "translate(" + x + "px," + y + "px) scale(" + sx + "," + sy + ")";
  }
  const observer = new ResizeObserver(layout);
  observer.observe(canvas);
  observer.observe(stage);
  canvas.addEventListener("localdesk-canvas-resize", layout);
  return {
    /** @param {import("./protocol.js").Shape | import("./protocol.js").Position} msg */
    update(msg) {
      if (msg.type === "cursor_pos") pos = msg;
      else {
        shape = msg;
        let url = cache.get(msg.shape_hash);
        if (!url) {
          const bitmap = document.createElement("canvas");
          bitmap.width = msg.width;
          bitmap.height = msg.height;
          const bytes = new Uint8ClampedArray(decodeBase64(msg.rgba_b64));
          bitmap.getContext("2d")?.putImageData(new ImageData(bytes, msg.width, msg.height), 0, 0);
          url = bitmap.toDataURL();
          if (cache.size >= 64) cache.delete(cache.keys().next().value ?? "");
          cache.set(msg.shape_hash, url);
        }
        icon.src = url;
      }
      visible = msg.visible;
      layout();
    },
    reset() { shape = null; pos = null; visible = false; layout(); }
  };
}
