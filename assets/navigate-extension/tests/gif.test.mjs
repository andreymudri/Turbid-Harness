import assert from 'node:assert/strict';
import test from 'node:test';
import { Gif } from '../gif.js';

/** A small GIF reader, written from the format's description. */
function decode(b) {
  const word = (i) => b[i] | (b[i + 1] << 8);
  assert.equal(Buffer.from(b.subarray(0, 6)).toString(), 'GIF89a');
  const [W, H] = [word(6), word(8)];
  const screen = new Uint8Array(W * H * 3);
  const frames = [];
  let i = 13; let delay = 0;
  for (;;) {
    if (b[i] === 0x3b) { assert.equal(i, b.length - 1); return { W, H, frames }; }
    if (b[i] === 0x21) {
      if (b[i + 1] === 0xf9) delay = word(i + 4);
      i += 2;
      while (b[i]) i += b[i] + 1;
      i++;
      continue;
    }
    assert.equal(b[i], 0x2c);
    const [x, y, w, h] = [word(i + 1), word(i + 3), word(i + 5), word(i + 7)];
    const colors = b.subarray(i + 10, i + 778);
    i += 778;
    assert.equal(b[i++], 8);
    const data = [];
    while (b[i]) { data.push(...b.subarray(i + 1, i + 1 + b[i])); i += b[i] + 1; }
    i++;
    const pixels = [];
    let table; let size; let prev = null; let bit = 0;
    const reset = () => { table = Array.from({ length: 258 }, (_, n) => [n]); size = 9; prev = null; };
    reset();
    for (;;) {
      let code = 0;
      for (let k = 0; k < size; k++, bit++) code |= ((data[bit >> 3] >> (bit & 7)) & 1) << k;
      assert.ok(bit <= data.length * 8, 'the data ended early');
      if (code === 256) { reset(); continue; }
      if (code === 257) break;
      const s = table[code] ?? [...prev, prev[0]];
      if (!table[code]) assert.equal(code, table.length);
      if (prev && table.length < 4096) table.push([...prev, s[0]]);
      if (table.length === 1 << size && size < 12) size++;
      for (const p of s) pixels.push(p);
      prev = s;
    }
    assert.equal(pixels.length, w * h);
    pixels.forEach((p, n) => {
      const at = ((y + Math.floor(n / w)) * W + x + (n % w)) * 3;
      screen.set(colors.subarray(p * 3, p * 3 + 3), at);
    });
    frames.push({ x, y, w, h, delay, screen: screen.slice() });
  }
}
const image = (w, h, at) => {
  const d = new Uint8ClampedArray(w * h * 4);
  for (let i = 0; i < w * h; i++) d.set([...at(i % w, Math.floor(i / w)), 255], i * 4);
  return d;
};
const off = (screen, d) => {
  let worst = 0;
  for (let i = 0; i < d.length / 4; i++) for (let k = 0; k < 3; k++) worst = Math.max(worst, Math.abs(screen[i * 3 + k] - d[i * 4 + k]));
  return worst;
};

test('few colors come back exactly, and later frames hold only the change', () => {
  const a = image(300, 200, (x, y) => ((x >> 4) + (y >> 4)) % 2 ? [255, 255, 255] : [20, 60, 200]);
  const b = a.slice();
  for (let y = 50; y < 60; y++) for (let x = 100; x < 140; x++) b.set([255, 0, 0, 255], (y * 300 + x) * 4);
  const g = new Gif(300, 200);
  g.add(a, 700); g.add(a.slice(), 300); g.add(b, 1200);
  const { frames, W, H } = decode(g.end());
  assert.deepEqual([W, H, frames.length], [300, 200, 2]);
  assert.equal(frames[0].delay, 100);
  assert.equal(off(frames[0].screen, a), 0); assert.equal(off(frames[1].screen, b), 0);
  const { x, y, w, h } = frames[1];
  assert.deepEqual([x, y, w, h], [100, 50, 40, 10]);
});

test('noise fills the code table many times and still comes back', () => {
  let seed = 7;
  const rnd = () => (seed = (seed * 1103515245 + 12345) & 0x7fffffff) >> 16 & 255;
  const d = image(200, 150, () => { const v = rnd() & 0xf0; return [v, v, v]; });
  const g = new Gif(200, 150);
  g.add(d, 100);
  assert.equal(off(decode(g.end()).frames[0].screen, d), 0);
});

test('every length ends well', () => {
  let seed = 3;
  const rnd = () => (seed = (seed * 1103515245 + 12345) & 0x7fffffff) >> 16 & 255;
  for (let w = 1; w < 900; w += 7) {
    const d = image(w, 1, () => [rnd() & 0xf8, 0, 0]);
    const g = new Gif(w, 1);
    g.add(d, 100);
    assert.equal(off(decode(g.end()).frames[0].screen, d), 0, String(w));
  }
});

test('many colors stay close', () => {
  const d = image(256, 128, (x, y) => [x, y * 2, 128]);
  const g = new Gif(256, 128);
  g.add(d, 100);
  const worst = off(decode(g.end()).frames[0].screen, d);
  assert.ok(worst <= 24, String(worst));
});
