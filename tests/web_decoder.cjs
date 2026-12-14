// Run with: node tests/web_decoder.cjs
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const html = fs.readFileSync('src/server/view.html', 'utf8');
const source = html.slice(html.indexOf('function drawPatch(data){'), html.indexOf('\nfunction connect(){'));
assert.ok(source.startsWith('function drawPatch(data){'));
let drawn;
const canvas = {width: 0, height: 0};
const ctx = {
  createImageData: (width, height) => ({width, height, data: new Uint8ClampedArray(width * height * 4)}),
  putImageData: (image, x, y) => { drawn = {image, x, y}; },
};
const context = vm.createContext({canvas, ctx, ready: false, fitView() {}});
vm.runInContext(source + '\nglobalThis.decode = drawPatch;', context);

function frame(c0, c1, indices, override) {
  const bytes = new Uint8Array(24 + 8 + 4 + (override ? 52 : 0));
  const view = new DataView(bytes.buffer);
  [4, 4, 0, 0, 4, 4].forEach((n, i) => view.setUint32(i * 4, n));
  view.setUint16(24, c0, true);
  view.setUint16(26, c1, true);
  view.setUint32(28, indices, true);
  view.setUint32(32, override ? 1 : 0);
  if (override) {
    view.setUint32(36, 0);
    bytes.set(override, 40);
  }
  return bytes.buffer;
}

// Four-color mode: red, black, 2/3 red, 1/3 red.
context.decode(frame(0xf800, 0, 0xe4, null));
assert.deepEqual(Array.from(drawn.image.data.slice(0, 16)),
  [255,0,0,255, 0,0,0,255, 170,0,0,255, 85,0,0,255]);
// Three-color mode's transparent selector is displayed as black.
context.decode(frame(0, 0xffff, 0xffffffff, null));
assert.deepEqual(Array.from(drawn.image.data.slice(0, 4)), [0,0,0,255]);
// RGB override takes precedence and preserves arbitrary exact colors.
const rgb = new Uint8Array(48);
rgb.set([0x12, 0x34, 0x56], 45);
context.decode(frame(0, 0xffff, 0, rgb));
assert.deepEqual(Array.from(drawn.image.data.slice(60, 64)), [0x12,0x34,0x56,255]);
assert.throws(() => context.decode(new ArrayBuffer(5)), /Incomplete/);
console.log('Web BC1 decoder tests passed');
