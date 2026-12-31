// @ts-check
import { decodeBase64 } from "./protocol.js";

export class Decoder {
  /** @type {VideoDecoder|null} */ decoder = null;
  /** @type {VideoDecoderConfig|null} */ config = null;
  /** @type {VideoFrame|null} */ pending = null;
  /** @type {bigint|null} */ lastSubmitted = null;
  // WebCodecs requires a key chunk after configure/flush.
  awaitingKeyFrame = true;
  raf = 0;
  metrics = {
    framesReceived: 0, framesDecoded: 0, framesRendered: 0, framesClosed: 0,
    framesOverwritten: 0, decodeErrors: 0, outstandingFrames: 0, resizes: 0,
    displayWidth: 0, displayHeight: 0, codedWidth: 0, codedHeight: 0, keys: 0, flushes: 0
  };

  /** @param {HTMLCanvasElement} canvas @param {(seq:bigint|null)=>void} requestRecovery @param {(error:string)=>void} reportError */
  constructor(canvas, requestRecovery, reportError) {
    this.canvas = canvas;
    this.requestRecovery = requestRecovery;
    this.reportError = reportError;
    const ctx = canvas.getContext("2d", {alpha: false});
    if (!ctx) throw new Error("Canvas 2D unavailable");
    this.ctx = ctx;
  }

  /** @param {import("./protocol.js").VideoConfig} config */
  configure(config) {
    this.reset();
    this.config = {codec: config.codec, optimizeForLatency: true};
    if (config.encapsulation === "avcc") {
      if (!config.description_b64) throw new Error("Missing avcC");
      this.config.description = decodeBase64(config.description_b64);
    }
    this.open();
  }

  open() {
    if (!this.config) return;
    const decoder = new VideoDecoder({
      output: frame => {
        if (this.decoder === decoder) this.output(frame);
        else frame.close();
      },
      error: error => {
        if (this.decoder === decoder) this.recover(error);
      }
    });
    this.decoder = decoder;
    decoder.configure(this.config);
  }

  /** @param {unknown} error */
  recover(error) {
    this.metrics.decodeErrors++;
    this.reportError(String(error));
    const seq = this.lastSubmitted;
    this.reset();
    try { this.open(); }
    finally { this.requestRecovery(seq); }
  }

  /** @param {import("./protocol.js").WireHeader} header @param {Uint8Array} payload */
  decode(header, payload) {
    this.metrics.framesReceived++;
    if (!this.decoder || (this.awaitingKeyFrame && !header.isKeyframe)) return;
    this.lastSubmitted = header.seq;
    try {
      if (header.isAvcc !== !!this.config?.description) throw new Error("Framing mismatch");
      this.decoder.decode(new EncodedVideoChunk({
        type: header.isKeyframe ? "key" : "delta", timestamp: Number(header.captureUs), data: payload
      }));
      if (header.isKeyframe) this.metrics.keys++;
      this.awaitingKeyFrame = false;
    } catch (error) { this.recover(error); }
  }

  /** @param {VideoFrame} frame */
  closeFrame(frame) {
    frame.close();
    this.metrics.framesClosed++;
    this.metrics.outstandingFrames--;
  }

  /** @param {VideoFrame} frame */
  output(frame) {
    this.metrics.framesDecoded++;
    this.metrics.outstandingFrames++;
    if (this.pending) {
      this.closeFrame(this.pending);
      this.metrics.framesOverwritten++;
    }
    this.pending = frame;
    if (!this.raf) this.raf = requestAnimationFrame(() => this.render());
  }

  render() {
    this.raf = 0;
    const frame = this.pending;
    this.pending = null;
    if (!frame) return;
    try {
      const {displayWidth, displayHeight, codedWidth, codedHeight} = frame;
      Object.assign(this.metrics, {displayWidth, displayHeight, codedWidth, codedHeight});
      if (this.canvas.width !== displayWidth || this.canvas.height !== displayHeight) {
        if (this.canvas.width !== displayWidth) this.canvas.width = displayWidth;
        if (this.canvas.height !== displayHeight) this.canvas.height = displayHeight;
        this.metrics.resizes++;
        this.canvas.dispatchEvent(new Event("localdesk-canvas-resize"));
      }
      this.ctx.drawImage(frame, 0, 0, displayWidth, displayHeight);
      this.metrics.framesRendered++;
    } finally { this.closeFrame(frame); }
  }

  async flush() {
    const decoder = this.decoder;
    if (!decoder || decoder.state !== "configured") throw new Error("Decoder unavailable");
    this.awaitingKeyFrame = true;
    await decoder.flush();
    this.metrics.flushes++;
    await new Promise(resolve => requestAnimationFrame(resolve));
    if (this.awaitingKeyFrame && this.decoder === decoder) this.requestRecovery(this.lastSubmitted);
  }

  reset() {
    this.lastSubmitted = null;
    this.awaitingKeyFrame = true;
    cancelAnimationFrame(this.raf);
    this.raf = 0;
    if (this.pending) this.closeFrame(this.pending);
    this.pending = null;
    if (this.decoder && this.decoder.state !== "closed") this.decoder.close();
    this.decoder = null;
  }

  snapshot() {
    return {...this.metrics, canvasWidth: this.canvas.width, canvasHeight: this.canvas.height};
  }
}
