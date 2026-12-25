// A GIF from RGBA frames, for `record save`. Each frame gets its own 256 colors and holds only
// what changed since the one before. No browser API here, so it can be tested without one.

const bin = (d, i) => ((d[i] & 248) << 7) | ((d[i + 1] & 248) << 2) | (d[i + 2] >> 3);

/** The rectangle where `data` differs from `before`, or null when it does not. */
function changed(data, before, width, height) {
  if (!before) return { x: 0, y: 0, w: width, h: height };
  const a = new Uint32Array(data.buffer, data.byteOffset, width * height);
  const b = new Uint32Array(before.buffer, before.byteOffset, width * height);
  let [left, right, top, bottom] = [width, -1, -1, -1];
  for (let y = 0, i = 0; y < height; y++) {
    for (let x = 0; x < width; x++, i++) {
      if (a[i] === b[i]) continue;
      if (top < 0) top = y;
      bottom = y;
      if (x < left) left = x;
      if (x > right) right = x;
    }
  }
  return top < 0 ? null : { x: left, y: top, w: right - left + 1, h: bottom - top + 1 };
}

/** 256 colors by median cut over 15-bit color bins, and each bin's place among them. */
function palette(data, width, r) {
  const n = new Uint32Array(32768);
  const sums = [new Float64Array(32768), new Float64Array(32768), new Float64Array(32768)];
  for (let y = r.y; y < r.y + r.h; y++) {
    for (let x = r.x, i = (y * width + x) * 4; x < r.x + r.w; x++, i += 4) {
      const c = bin(data, i);
      n[c]++;
      for (let k = 0; k < 3; k++) sums[k][c] += data[i + k];
    }
  }
  const used = [];
  for (let c = 0; c < 32768; c++) if (n[c]) used.push(c);
  const part = (c, k) => (c >> (10 - 5 * k)) & 31;
  const box = (bins) => {
    let axis = 0; let span = -1; let count = 0;
    for (let k = 0; k < 3; k++) {
      let lo = 31; let hi = 0;
      for (const c of bins) { const v = part(c, k); if (v < lo) lo = v; if (v > hi) hi = v; }
      if (hi - lo > span) { span = hi - lo; axis = k; }
    }
    for (const c of bins) count += n[c];
    return { bins, axis, weight: bins.length > 1 ? span * Math.sqrt(count) : -1, count };
  };
  const boxes = [box(used)];
  while (boxes.length < 256) {
    let at = 0;
    for (let i = 1; i < boxes.length; i++) if (boxes[i].weight > boxes[at].weight) at = i;
    const b = boxes[at];
    if (b.weight < 0) break;
    b.bins.sort((p, q) => part(p, b.axis) - part(q, b.axis));
    let cut = 0;
    for (let sum = 0; cut < b.bins.length - 1; ) { sum += n[b.bins[cut++]]; if (sum * 2 >= b.count) break; }
    boxes.splice(at, 1, box(b.bins.slice(0, cut)), box(b.bins.slice(cut)));
  }
  const colors = new Uint8Array(768);
  const place = new Uint8Array(32768);
  boxes.forEach((b, i) => {
    for (let k = 0; k < 3; k++) colors[i * 3 + k] = Math.round(b.bins.reduce((s, c) => s + sums[k][c], 0) / b.count);
    for (const c of b.bins) place[c] = i;
  });
  return { colors, place };
}

class Bytes {
  constructor() { this.data = new Uint8Array(1 << 16); this.length = 0; }
  push(...bytes) { this.add(bytes); }
  add(bytes) {
    if (this.length + bytes.length > this.data.length) {
      const more = new Uint8Array(Math.max(this.data.length * 2, this.length + bytes.length));
      more.set(this.data);
      this.data = more;
    }
    this.data.set(bytes, this.length);
    this.length += bytes.length;
  }
  word(n) { this.push(n & 255, n >> 8); }
  done() { return this.data.slice(0, this.length); }
}

/** `pixels` (color numbers) in GIF's LZW, in blocks of up to 255 bytes. */
function compress(pixels, out) {
  const CLEAR = 256;
  const next = new Uint16Array(4096 * 256);
  const block = new Uint8Array(255);
  let [held, bits, filled] = [0, 0, 0];
  const flush = () => { if (filled) { out.push(filled); out.add(block.subarray(0, filled)); filled = 0; } };
  const put = (code, size) => {
    held |= code << bits;
    bits += size;
    while (bits >= 8) {
      block[filled++] = held & 255;
      if (filled === 255) flush();
      held >>>= 8;
      bits -= 8;
    }
  };
  out.push(8);
  let size = 9; let last = 257; let code = pixels[0];
  put(CLEAR, size);
  for (let i = 1; i < pixels.length; i++) {
    const p = pixels[i];
    const known = next[code * 256 + p];
    if (known) { code = known; continue; }
    put(code, size);
    if (last === 4095) {
      put(CLEAR, size);
      next.fill(0);
      size = 9;
      last = 257;
    } else {
      next[code * 256 + p] = ++last;
      if (last === 1 << size) size++;
    }
    code = p;
  }
  put(code, size);
  // The reader adds an entry for the code above before it reads the end.
  if (last + 1 === 1 << size && size < 12) size++;
  put(257, size);
  if (bits) { block[filled++] = held & 255; if (filled === 255) flush(); }
  flush();
  out.push(0);
}

/** Takes the frames one by one, so that only one is held as pixels. */
export class Gif {
  constructor(width, height) {
    Object.assign(this, { width, height, before: null, out: new Bytes(), delayAt: 0 });
    this.out.add(new TextEncoder().encode('GIF89a'));
    this.out.word(width); this.out.word(height);
    this.out.push(0x70, 0, 0);
    // Again and again.
    this.out.push(0x21, 0xff, 11); this.out.add(new TextEncoder().encode('NETSCAPE2.0')); this.out.push(3, 1, 0, 0, 0);
  }

  /** `data`: width × height RGBA, shown for `ms`. */
  add(data, ms) {
    const { out, width } = this;
    const r = changed(data, this.before, width, this.height);
    const delay = Math.round(ms / 10);
    if (!r) {
      const d = this.out.data;
      const sum = Math.min(65535, d[this.delayAt] + d[this.delayAt + 1] * 256 + delay);
      d[this.delayAt] = sum & 255; d[this.delayAt + 1] = sum >> 8;
      return;
    }
    this.before = data;
    const { colors, place } = palette(data, width, r);
    const pixels = new Uint8Array(r.w * r.h);
    for (let y = 0, o = 0; y < r.h; y++) {
      for (let x = 0, i = ((r.y + y) * width + r.x) * 4; x < r.w; x++, i += 4) pixels[o++] = place[bin(data, i)];
    }
    out.push(0x21, 0xf9, 4, 4);
    this.delayAt = out.length;
    out.word(delay); out.push(0, 0);
    out.push(0x2c); out.word(r.x); out.word(r.y); out.word(r.w); out.word(r.h); out.push(0x87);
    out.add(colors);
    compress(pixels, out);
  }

  end() {
    this.out.push(0x3b);
    return this.out.done();
  }
}
