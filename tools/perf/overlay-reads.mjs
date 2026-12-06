// How much work one changing HUD frame costs the DOM stand-in before the host draws anything. A timer label
// changes, the game reads a dozen rectangles, a few client sizes and one scroll offset, then the overlay paints.
// Runs on Node without a window or a GPU. The host is a stub that counts its calls.
//
//   node tools/perf/overlay-reads.mjs

import { setCanvasHost } from '../../packages/three-native/src/platform/canvas2d.js';
import { Document, getComputedStyle } from '../../packages/three-native/src/platform/dom.js';
import { createOverlayPainter } from '../../packages/three-native/src/platform/overlay-paint.js';

const calls = { measure: 0, text: 0, fillRect: 0 };
setCanvasHost({
  measure: request => { calls.measure++; return { width: request.text.length * 6 }; },
  text: () => { calls.text++; },
  fillRect: () => { calls.fillRect++; },
  drawImage() {},
  unpremultiply: (from, to) => to.set(from),
  fontLoad: () => 1,
});

const window = { innerWidth: 2560, innerHeight: 1440, devicePixelRatio: 1 };
const document = new Document(window);
window.document = document;
document.head.innerHTML = `<style>
  #hud { position: fixed; left: 40px; top: 30px; width: 420px; padding: 12px; display: flex; gap: 8px; }
  .panel { position: relative; width: 190px; padding: 8px 4px; border: 1px solid #fff; }
  .row { display: flex; justify-content: space-between; font: 15px sans-serif; color: white; }
  .value { font: bold 18px sans-serif; }
</style>`;
const labels = ['SPEED', 'LAP 1/3', 'BEST', 'CHECKPOINT 2/6', 'DRIFT', 'POSITION 4/8', 'TIME OF DAY', 'GEAR', 'NGINE', 'WEATHER'];
const row = (name, value) => `<div class="row"><span>${name}</span><span class="${name}-value">123</span></div>`;
const panel = side => `<div class="panel"><div class="row"><span class="value" id="${side}-timer">00:14.832</span></div>${
  labels.map(label => row(label, side)).join('')}</div>`;
document.body.innerHTML = `<div id="hud">${panel('left')}${panel('right')}</div>`;
const paint = createOverlayPainter(document, () => {});
const rows = [...document.querySelectorAll('#hud .row')];
const panels = [...document.querySelectorAll('.panel')];

function frame(index) {
  document.getElementById('left-timer').textContent = `00:14.${String(832 + index % 100).padStart(3, '0')}`;
  document.getElementById('right-timer').firstChild.data = `00:${index % 60}.${String(index % 1000).padStart(3, '0')}`;
  for (const panel of panels) {
    panel.getBoundingClientRect();
    panel.clientWidth;
    panel.offsetHeight;
    getComputedStyle(panel).display;
  }
  for (const row of rows) row.getBoundingClientRect();
  for (let i = 0; i < 12; i++) getComputedStyle(rows[i].firstElementChild).color;
  document.documentElement.scrollTop;
  paint();
}

const frames = Number(process.argv[2] ?? 200);
for (let i = 0; i < frames / 10; i++) frame(i);
const before = { ...calls };
const started = performance.now();
for (let i = 0; i < frames; i++) frame(i + frames / 10);
const perFrame = (performance.now() - started) / frames;
const perFrameCalls = name => (calls[name] - before[name]) / frames;
console.log(JSON.stringify({
  frames,
  jsMsPerFrame: Number(perFrame.toFixed(4)),
  hostMeasurePerFrame: perFrameCalls('measure'),
  hostTextPerFrame: perFrameCalls('text'),
  hostFillRectPerFrame: perFrameCalls('fillRect'),
}));
