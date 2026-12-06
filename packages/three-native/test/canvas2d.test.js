import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { CanvasGradient, FontFace, FontFaceSet, FontFaceSetLoadEvent, ImageData, OffscreenCanvas, OVERLAY_TEXT_WIDTH, Path2D, parseColor, parseFont, serializeColor, serializeFont, setCanvasHost } from '../src/platform/canvas2d.js';
import { Document } from '../src/platform/dom.js';
import { DOMMatrix } from '../src/platform/geometry.js';
import { createOverlayPainter } from '../src/platform/overlay-paint.js';

const edge = JSON.parse(readFileSync(new URL('./fixtures/canvas2d-edge.json', import.meta.url), 'utf8'));
const cases = kind => edge.lines.filter(line => line.kind === kind);

// A host that records each draw and fills whole-pixel rectangles with the fill color, enough to see what the
// context sends and what its pixels hold.
const calls = [];
const canvasHost = {
  encodePNG: (width, height, data) => {
    calls.push(['encodePNG', { width, height, data }]);
    return Uint8Array.of(137, 80, 78, 71);
  },
  fontLoad: () => 1,
  fillRect: (pixels, width, height, draw) => {
    calls.push(['fillRect', draw]);
    const [x, y, w, h] = draw.rect;
    const rgba = draw.style.paint.rgba.map(v => Math.round(v * 255));
    for (let row = Math.max(0, y); row < Math.min(height, y + h); row++) {
      for (let column = Math.max(0, x); column < Math.min(width, x + w); column++) pixels.set(rgba, (row * width + column) * 4);
    }
  },
  clearRect: (...args) => calls.push(['clearRect', args[3]]),
  fillPath: (...args) => calls.push(['fillPath', args[3]]),
  strokePath: (...args) => calls.push(['strokePath', args[3]]),
  pointInPath: query => { calls.push(['pointInPath', query]); return true; },
  pointInStroke: query => { calls.push(['pointInStroke', query]); return true; },
  drawImage: (...args) => calls.push(['drawImage', args[4]]),
  text: (...args) => calls.push(['text', args[3]]),
  measure: request => ({ width: request.text.length }),
  unpremultiply: (from, to) => to.set(from),
};
setCanvasHost(canvasHost);
const context = () => new Document({}).createElement('canvas').getContext('2d');
const lastDraw = () => calls.at(-1)[1];

test('overlay layout reuses text widths until font inputs change', () => {
  const document = new Document({ innerWidth: 32, innerHeight: 24 });
  const requests = [];
  setCanvasHost({ ...canvasHost, measure: request => { requests.push(request.text); return canvasHost.measure(request); } });
  try {
    document.body.innerHTML = '<span style="position:fixed;left:0;top:0">speed</span>';
    const label = document.body.firstElementChild;
    const render = createOverlayPainter(document, () => {});
    render();
    label.textContent = 'lap';
    render();
    label.textContent = 'speed';
    render();
    assert.deepEqual(requests, ['speed', 'lap']);
    label.textContent = ' ';
    render();
    assert.equal(requests.length, 2);
    label.textContent = 'speed';
    label.style.fontSize = '20px';
    render();
    document.fonts.add(new FontFace('Overlay Face', new Uint8Array(4)));
    render();
    assert.deepEqual(requests, ['speed', 'lap', 'speed', 'speed']);
  } finally {
    setCanvasHost(canvasHost);
  }
});

test('overlay measurement bounds its cache and does not cache invalid fonts', () => {
  const ctx = context(), cache = new Map();
  const measure = (font, text) => ctx[OVERLAY_TEXT_WIDTH](font, text, cache);
  assert.equal(measure('invalid font', 'fallback'), 8);
  assert.equal(cache.size, 0);
  for (let i = 0; i <= 256; i++) {
    const label = String(i);
    assert.equal(measure('12px sans-serif', label), label.length);
  }
  assert.equal(cache.size, 256);
  assert.equal(cache.has('15:12px sans-serif0'), false);
  assert.equal(cache.has('15:12px sans-serif256'), true);
});

test('the overlay painter submits identical pixels for stylesheet and inline boxes', () => {
  function render(sheet, markup) {
    const document = new Document({ innerWidth: 32, innerHeight: 24 });
    document.head.innerHTML = sheet;
    document.body.innerHTML = markup;
    let frame;
    createOverlayPainter(document, (width, height, pixels) => { frame = { width, height, pixels }; })();
    return frame;
  }
  const sheet = render(`<style>
    #hud { position: fixed; inset: 3px auto auto 5px; width: 12px; height: 8px; background: #246; border: 1px solid red; }
    #hud > .badge { width: 4px; height: 3px; background: lime; }
  </style>`, '<section id="hud"><div class="badge"></div></section>');
  const inline = render('', '<section style="position:fixed;inset:3px auto auto 5px;width:12px;height:8px;background:#246;border:1px solid red"><div style="width:4px;height:3px;background:lime"></div></section>');
  assert.deepEqual(sheet, inline);
  assert.deepEqual([sheet.width, sheet.height], [32, 24]);
  const pixel = (x, y) => [...sheet.pixels.subarray((y * sheet.width + x) * 4, (y * sheet.width + x + 1) * 4)];
  assert.deepEqual(pixel(4, 3), [0, 0, 0, 0]);
  assert.deepEqual(pixel(5, 3), [255, 0, 0, 255]);
  assert.deepEqual(pixel(6, 4), [0, 255, 0, 255]);
  assert.deepEqual(pixel(10, 4), [34, 68, 102, 255]);
});

test('an opacity-zero overlay and its descendants do not paint over the scene', () => {
  const document = new Document({ innerWidth: 32, innerHeight: 24 });
  document.head.innerHTML = '<style>#fade { position: fixed; inset: 0; background: black; z-index: 10; }</style>';
  document.body.innerHTML = '<div id="fade"><div style="position:fixed;inset:0;background:red;opacity:1">Hidden text</div></div>' +
    '<div style="position:fixed;left:0;top:0;width:2px;height:2px;background:lime"></div>';
  const fade = document.querySelector('#fade');
  let pixels;
  const paint = createOverlayPainter(document, (_width, _height, data) => { pixels = data; });
  const center = () => [...pixels.subarray((12 * 32 + 16) * 4, (12 * 32 + 17) * 4)];
  fade.style.opacity = '1';
  paint();
  assert.deepEqual(center(), [255, 0, 0, 255]);

  const start = calls.length;
  fade.style.opacity = '0';
  paint();
  assert.deepEqual(center(), [0, 0, 0, 0]);
  assert.deepEqual([...pixels.subarray(0, 4)], [0, 255, 0, 255]);
  assert.equal(calls.slice(start).some(([operation]) => operation === 'text'), false);
  assert.equal(fade.getClientRects().length, 1);
});

test('overlay reuses unchanged pixels and clears them when content disappears', () => {
  const view = { innerWidth: 32, innerHeight: 24 };
  const document = new Document(view);
  document.body.innerHTML = '<div style="position:fixed;inset:0;background:red">HUD</div>';
  let frames = 0, clears = 0;
  const paint = createOverlayPainter(document, () => { frames++; }, () => { clears++; });
  paint();
  paint();
  assert.equal(frames, 1);
  document.body.firstChild.firstChild.data = 'New HUD';
  paint();
  view.devicePixelRatio = 2;
  paint();
  assert.equal(frames, 3);
  document.body.replaceChildren();
  paint();
  paint();
  assert.equal(clears, 1);
});

test('scrolling invalidates the overlay and clips descendants to the scrollport', () => {
  const document = new Document({ innerWidth: 60, innerHeight: 60 });
  document.body.innerHTML = `<div id="port" style="position:fixed;left:5px;top:5px;width:20px;height:20px;overflow:auto">
    <div style="width:60px;height:70px"></div>
    <div id="target" style="position:absolute;left:10px;top:35px;width:20px;height:10px;background:red"></div>
  </div>`;
  let frames = 0;
  const paint = createOverlayPainter(document, () => { frames++; });
  const before = calls.length;
  paint();
  assert.equal(calls.length, before, 'content outside the scrollport is not painted at zero scroll');
  document.getElementById('target').scrollIntoView();
  document.getElementById('port').scrollLeft = 4;
  paint();
  assert.deepEqual(lastDraw().rect, [11, 5, 20, 10]);
  assert.equal(lastDraw().style.clips.length, 1);
  paint();
  assert.equal(frames, 2);
});

test('an overlay with a CSS animation submits no frame while nothing changes', () => {
  // The host applies no keyframes, so a declared animation moves no pixel between two frames.
  const document = new Document({ innerWidth: 32, innerHeight: 24 });
  document.body.innerHTML = '<div style="position:fixed;inset:0;background:red;animation:pulse 1s infinite"></div>';
  let frames = 0;
  const paint = createOverlayPainter(document, () => { frames++; });
  paint();
  paint();
  assert.equal(frames, 1);
});

test('a failed overlay submission is retried on the next frame', () => {
  const document = new Document({ innerWidth: 32, innerHeight: 24 });
  document.body.innerHTML = '<div style="position:fixed;inset:0;background:red"></div>';
  let attempts = 0;
  const paint = createOverlayPainter(document, () => { if (++attempts === 1) throw Error('submission failed'); });
  assert.throws(paint, /submission failed/);
  paint();
  paint();
  assert.equal(attempts, 2);
});

test('the current path records each segment in device space, independently of save and restore', () => {
  const ctx = context();
  const initial = calls.length;
  ctx.lineTo(1, 2);
  ctx.closePath();
  ctx.fill();
  assert.equal(calls.length, initial);
  ctx.save();
  ctx.translate(3, 4);
  ctx.quadraticCurveTo(1, 1, 2, 2);
  ctx.restore();
  ctx.bezierCurveTo(4, 5, 6, 7, 8, 9);
  ctx.lineTo(NaN, 0);
  ctx.closePath();
  ctx.lineTo(3, 8);
  ctx.scale(2, 3);
  ctx.lineWidth = 4;
  ctx.lineCap = 'square';
  ctx.lineJoin = 'bevel';
  ctx.stroke();
  const draw = lastDraw();
  assert.deepEqual(draw.path, [[0, 1, 2], [2, 4, 5, 5, 6], [3, 4, 5, 6, 7, 8, 9], [4], [0, 1, 2], [1, 3, 8]]);
  assert.deepEqual(draw.pathTransform, [1, 0, 0, 1, 0, 0]);
  assert.deepEqual(draw.style.transform, [2, 0, 0, 3, 0, 0]);
  assert.deepEqual(draw.stroke, { width: 4, cap: 'square', join: 'bevel', miterLimit: 10, dash: [], dashOffset: 0 });
  ctx.strokeRect(2, 3, 0, 5);
  assert.deepEqual(lastDraw().path, [[0, 2, 3], [1, 2, 8]]);
  ctx.stroke();
  assert.deepEqual(lastDraw().path, draw.path);
  ctx.canvas.width = 0;
  const afterResize = calls.length;
  ctx.rect(0, 0, 2, 2);
  ctx.fill();
  assert.equal(calls.length, afterResize);
});

test('line dashes normalize odd iterable sequences and are saved with the offset', () => {
  const ctx = context();
  assert.deepEqual(ctx.getLineDash(), []);
  assert.equal(ctx.lineDashOffset, 0);
  const pattern = new Uint8Array([3, 1, 2]);
  ctx.setLineDash(pattern);
  pattern[0] = 8;
  ctx.getLineDash()[0] = 9;
  ctx.lineDashOffset = '-2';
  ctx.save();
  ctx.setLineDash([]);
  ctx.lineDashOffset = 5;
  assert.deepEqual(ctx.getLineDash(), []);
  ctx.restore();
  for (const invalid of [[-1, 4], [Infinity], [NaN]]) ctx.setLineDash(invalid);
  ctx.lineDashOffset = NaN;
  assert.throws(() => ctx.setLineDash({ length: 0 }), TypeError);
  assert.deepEqual(ctx.getLineDash(), [3, 1, 2, 3, 1, 2]);
  assert.equal(ctx.lineDashOffset, -2);
  ctx.strokeRect(0, 0, 10, 10);
  assert.deepEqual(lastDraw().stroke.dash, [3, 1, 2, 3, 1, 2]);
  assert.equal(lastDraw().stroke.dashOffset, -2);
  ctx.reset();
  assert.deepEqual(ctx.getLineDash(), []);
  assert.equal(ctx.lineDashOffset, 0);
});

test('hit tests keep the query point in device space and select the requested path', () => {
  const ctx = context();
  assert.equal(ctx.isPointInPath(4, 5), false);
  assert.equal(ctx.isPointInStroke(new Path2D(), 4, 5), false);
  ctx.translate(3, 4);
  ctx.rect(0, 0, 10, 10);
  const path = new Path2D();
  path.rect(1, 2, 3, 4);
  ctx.scale(2, 3);
  assert.equal(ctx.isPointInPath('4', 5, 'evenodd'), true);
  assert.deepEqual(lastDraw().path[0], [0, 3, 4]);
  assert.deepEqual(lastDraw().pathTransform, [1, 0, 0, 1, 0, 0]);
  assert.deepEqual([lastDraw().x, lastDraw().y, lastDraw().fillRule], [4, 5, 'evenodd']);
  assert.equal(ctx.isPointInStroke(path, 5, 10), true);
  assert.deepEqual(lastDraw().path[0], [0, 1, 2]);
  assert.deepEqual(lastDraw().pathTransform, [2, 0, 0, 3, 3, 4]);
  const count = calls.length;
  assert.equal(ctx.isPointInPath(path, Infinity, 5), false);
  assert.equal(ctx.isPointInStroke(4, NaN), false);
  assert.throws(() => ctx.isPointInPath(path, 4, 5, 'unknown'), TypeError);
  assert.throws(() => ctx.isPointInStroke(path, 4), TypeError);
  assert.equal(calls.length, count);
});

test('a singular transform suppresses path building, drawing and clipping without changing Path2D', () => {
  const ctx = context();
  ctx.moveTo(1, 2);
  ctx.lineTo(9, 2);
  ctx.lineTo(9, 8);
  ctx.clip();
  ctx.setTransform(2, 3, 4, 6, 0, 0);
  ctx.moveTo(3, 3);
  ctx.lineTo(4, 4);
  ctx.quadraticCurveTo(4, 4, 5, 5);
  ctx.bezierCurveTo(4, 4, 5, 5, 6, 6);
  ctx.arc(4, 4, 2, 0, Math.PI);
  ctx.arcTo(4, 4, 5, 5, 2);
  ctx.ellipse(4, 4, 2, 1, 0, 0, Math.PI);
  ctx.rect(4, 4, 5, 5);
  ctx.roundRect(4, 4, 5, 5, 1);
  ctx.closePath();
  const path = new Path2D();
  path.moveTo(3, 4);
  path.lineTo(8, 5);
  const before = calls.length;
  ctx.fill();
  ctx.fill(path, 'evenodd');
  ctx.stroke();
  ctx.stroke(path);
  ctx.strokeRect(4, 4, 5, 5);
  ctx.clip();
  ctx.clip(path, 'evenodd');
  assert.equal(calls.length, before);
  assert.throws(() => ctx.arc(0, 0, -1, 0, 1), { name: 'IndexSizeError' });
  assert.throws(() => ctx.clip(path, 'invalid'), TypeError);
  ctx.resetTransform();
  ctx.fill();
  assert.deepEqual(lastDraw().path, [[0, 1, 2], [1, 9, 2], [1, 9, 8], [4]]);
  assert.deepEqual(lastDraw().style.clips, [{ path: [[0, 1, 2], [1, 9, 2], [1, 9, 8]], fillRule: 'nonzero' }]);
  ctx.stroke(path);
  assert.deepEqual(lastDraw().path, [[0, 3, 4], [1, 8, 5]]);
});

test('arcs and ellipses connect to the current subpath and sweep in the requested direction', () => {
  const ctx = context();
  ctx.moveTo(0, 0);
  ctx.arc(5, 5, 4, 0, Math.PI / 2);
  ctx.fill();
  const path = lastDraw().path;
  assert.deepEqual(path.slice(0, 2), [[0, 0, 0], [1, 9, 5]]);
  assert.deepEqual(path[2].slice(-2), [5, 9]);
  ctx.beginPath();
  ctx.setTransform(2, 0, 1, 3, 1, 2);
  ctx.ellipse(0, 0, 4, 2, Math.PI / 2, 0, -3 * Math.PI, true);
  ctx.fill();
  const ellipse = lastDraw().path;
  assert.equal(ellipse.filter(([verb]) => verb === 3).length, 4);
  const near = (actual, expected) => assert.ok(actual.every((v, i) => Math.abs(v - expected[i]) < 1e-10), actual);
  near(ellipse[0].slice(1), [5, 14]);
  near(ellipse[1].slice(-2), [5, 2]);
  assert.deepEqual(ellipse.at(-1).slice(-2), ellipse[0].slice(1));
  ctx.beginPath();
  ctx.arc(5, 5, 4, 0, -2 * Math.PI);
  ctx.fill();
  assert.equal(lastDraw().path.filter(([verb]) => verb === 3).length, 4);
  assert.throws(() => ctx.arc(0, 0, -1, 0, 1), { name: 'IndexSizeError' });
  assert.throws(() => ctx.ellipse(0, 0, 2, -1, 0, 0, 1), { name: 'IndexSizeError' });
});

test('arcTo uses tangent points under the current transform and handles degenerate corners', () => {
  const ctx = context();
  ctx.moveTo(0, 0);
  ctx.scale(2, 3);
  ctx.arcTo(10, 0, 10, 10, 2);
  ctx.arcTo(10, 10, 10, 20, 3);
  ctx.arcTo(12, 10, 13, 10, 0);
  ctx.stroke();
  const [, tangent, curve, straight, zero] = lastDraw().path;
  assert.deepEqual(tangent, [1, 16, 0]);
  assert.ok(Math.abs(curve.at(-1) - 6) < 1e-10);
  assert.equal(curve.at(-2), 20);
  assert.deepEqual(straight, [1, 20, 30]);
  assert.deepEqual(zero, [1, 24, 30]);
  assert.throws(() => ctx.arcTo(0, 0, 1, 1, -1), { name: 'IndexSizeError' });
});

test('arcTo treats collinear points as a line even after rotation', () => {
  const ctx = context();
  const angle = 0.3;
  ctx.rotate(angle);
  ctx.moveTo(1, 2);
  ctx.arcTo(17, 24, 9, 13, 4);
  ctx.stroke();
  const c = Math.cos(angle), s = Math.sin(angle);
  assert.deepEqual(lastDraw().path, [[0, c - 2 * s, s + 2 * c], [1, 17 * c - 24 * s, 17 * s + 24 * c]]);
});

test('roundRect scales oversized radii and reflects rounded corners with negative dimensions', () => {
  const ctx = context();
  ctx.roundRect(10, 5, -8, 4, [{ x: 6, y: 3 }, 6]);
  ctx.fill();
  const path = lastDraw().path;
  assert.equal(path[0][0], 0);
  assert.ok(Math.abs(path[0][1] - 22 / 3) < 1e-10);
  assert.equal(path[0][2], 5);
  assert.equal(path.filter(([verb]) => verb === 3).length, 4);
  assert.deepEqual(path.slice(-2), [[4], [0, 10, 5]]);
  assert.throws(() => ctx.roundRect(0, 0, 10, 10, []), RangeError);
  assert.throws(() => ctx.roundRect(0, 0, 10, 10, { x: -1, y: 0 }), RangeError);
  ctx.beginPath();
  const before = calls.length;
  ctx.roundRect(0, 0, 10, 10, Infinity);
  ctx.fill();
  assert.equal(calls.length, before);
});

test('Path2D parses SVG commands, copies independently and appends under a matrix', () => {
  const ctx = context();
  const original = new Path2D('m1 2 3 4H8v2 c1 2 3 4 5 6 s2 3 4 5 q1 2 3 4 t5 6 S1 2 3 4 a4 4 0 0110 4z M2 3L4 5 nonsense');
  const copy = new Path2D(original);
  original.lineTo(40, 50);
  ctx.translate(2, 1);
  ctx.fill(copy, 'evenodd');
  assert.equal(lastDraw().fillRule, 'evenodd');
  assert.deepEqual(lastDraw().pathTransform, [1, 0, 0, 1, 2, 1]);
  const commands = lastDraw().path;
  assert.deepEqual(commands.slice(0, 9), [[0, 1, 2], [1, 4, 6], [1, 8, 6], [1, 8, 8],
    [3, 9, 10, 11, 12, 13, 14], [3, 15, 16, 15, 17, 17, 19], [2, 18, 21, 20, 23], [2, 22, 25, 25, 29],
    [3, 25, 29, 1, 2, 3, 4]]);
  assert.deepEqual(commands.at(-4).slice(-2), [13, 8]);
  assert.deepEqual(commands.slice(-3), [[4], [0, 2, 3], [1, 4, 5]]);
  const combined = new Path2D();
  combined.addPath(copy, { m11: 2, e: 10, f: 7 });
  combined.addPath(combined);
  ctx.stroke(combined);
  const appended = lastDraw().path;
  assert.equal(appended.length, commands.length * 2);
  assert.deepEqual(appended[0], [0, 12, 9]);
  assert.throws(() => combined.addPath(copy, { a: 2, m11: 3 }), TypeError);
  assert.throws(() => ctx.fill(copy, 'invalid'), TypeError);
});

test('clip snapshots geometry, intersects while saved, and resets on resize', () => {
  const ctx = context();
  ctx.rect(0, 0, 30, 30);
  ctx.clip();
  ctx.lineTo(200, 200);
  ctx.save();
  const path = new Path2D('M0 0H10V10Z');
  ctx.translate(3, 4);
  ctx.clip(path, 'evenodd');
  path.lineTo(100, 200);
  ctx.beginPath();
  ctx.fillRect(0, 0, 10, 10);
  const clips = lastDraw().style.clips;
  assert.deepEqual(clips, [
    { path: [[0, 0, 0], [1, 30, 0], [1, 30, 30], [1, 0, 30], [4], [0, 0, 0]], fillRule: 'nonzero' },
    { path: [[0, 3, 4], [1, 13, 4], [1, 13, 14], [4]], fillRule: 'evenodd' },
  ]);
  ctx.restore();
  ctx.clearRect(0, 0, 10, 10);
  assert.deepEqual(lastDraw().style.clips, clips.slice(0, 1));
  ctx.clip(new Path2D());
  ctx.fillRect(0, 0, 10, 10);
  assert.deepEqual(lastDraw().style.clips.at(-1).path, []);
  ctx.canvas.width = ctx.canvas.width;
  ctx.fillRect(0, 0, 10, 10);
  assert.deepEqual(lastDraw().style.clips, []);
});

test('fillStyle keeps and serializes colors as Edge does', () => {
  const ctx = context();
  for (const { input, value } of cases('fillStyle')) {
    ctx.fillStyle = '#123456';
    ctx.fillStyle = input;
    assert.equal(ctx.fillStyle, value, input);
  }
  assert.deepEqual(parseColor('rgb(10 20 30 / 25%)'), [10, 20, 30, 64]);
  assert.equal(serializeColor([255, 0, 0, 128]), 'rgba(255, 0, 0, 0.5)');
});

test('font keeps and serializes values as Edge does', () => {
  const ctx = context();
  for (const { input, value } of cases('font')) {
    ctx.font = '10px sans-serif';
    ctx.font = input;
    assert.equal(ctx.font, value, input);
  }
  assert.equal(serializeFont(parseFont('700 36.571428px Nunito')), 'bold 36.5714px Nunito');
});

test('setting the canvas size clears its pixels and resets the state, even to the same size', () => {
  const canvas = new Document({}).createElement('canvas');
  canvas.width = 4;
  canvas.height = 2;
  const ctx = canvas.getContext('2d');
  ctx.fillStyle = '#ff0000';
  ctx.font = '700 20px Nunito';
  ctx.fillRect(0, 0, 4, 2);
  assert.deepEqual([...ctx.getImageData(0, 0, 1, 1).data], [255, 0, 0, 255]);
  canvas.width = 4;
  assert.deepEqual([...ctx.getImageData(0, 0, 1, 1).data], [0, 0, 0, 0]);
  assert.equal(ctx.fillStyle, '#000000');
  assert.equal(ctx.font, '10px sans-serif');
  canvas.height = 3;
  const pixels = canvas[Symbol.for('threejsc.pixels')];
  assert.deepEqual([pixels.width, pixels.height, pixels.data.length], [4, 3, 48]);
});

test('OffscreenCanvas exports its resized 2D bitmap', async () => {
  const canvas = new OffscreenCanvas(2, 2);
  const ctx = canvas.getContext('2d');
  ctx.fillStyle = 'red';
  ctx.fillRect(0, 0, 2, 2);
  canvas.width = 5;
  canvas.height = 3;
  assert.equal(ctx.fillStyle, '#000000');
  ctx.fillStyle = 'blue';
  ctx.fillRect(4, 2, 1, 1);
  const exported = canvas.convertToBlob();
  const { width, height, data } = lastDraw();
  assert.deepEqual([width, height, data.length], [5, 3, 60]);
  assert.deepEqual([...data.subarray(0, -4)], Array(56).fill(0));
  assert.deepEqual([...data.subarray(-4)], [0, 0, 255, 255]);
  assert.equal((await exported).type, 'image/png');
});

test('drawImage draws only the part of the source rectangle inside the image, into the matching destination', () => {
  const ctx = context();
  const image = { localName: 'img', [Symbol.for('threejsc.pixels')]: { width: 10, height: 10, data: new Uint8Array(400), premultiplied: false } };
  calls.length = 0;
  ctx.drawImage(image, -5, 0, 10, 10, 100, 0, 20, 20);
  assert.deepEqual(calls[0][1].source, [0, 0, 5, 10]);
  assert.deepEqual(calls[0][1].dest, [110, 0, 10, 20]);
  assert.throws(() => ctx.drawImage(image, 0), TypeError);
});

test('text draws send the resolved font list, alignment and baseline', () => {
  const doc = new Document({});
  const ctx = doc.createElement('canvas').getContext('2d');
  const face = new FontFace('Amatic SC', new Uint8Array(4), { weight: '700' });
  doc.fonts.add(face);
  return face.loaded.then(() => {
    calls.length = 0;
    ctx.font = '700 64px "Amatic SC", Arial, sans-serif';
    ctx.textAlign = 'center';
    ctx.textBaseline = 'middle';
    ctx.fillText('a\tb', 10, 20, 50);
    const draw = calls[0][1];
    assert.deepEqual(draw.font, { families: [{ face: { id: 1, weight: [700, 700] } }, { system: 'arial' }, { generic: 'sans-serif' }], size: 64, weight: 700, italic: false });
    assert.deepEqual([draw.text, draw.align, draw.baseline, draw.maxWidth, draw.stroke], ['a b', 'center', 'middle', 50, null]);
    ctx.fillText('skipped', 0, 0, 0);
    assert.equal(calls.length, 1);
  });
});

test('font matching picks the face CSS picks for a weight', () => {
  const set = new FontFaceSet();
  const faces = Object.fromEntries(['300', '400', '600', '700', '200 1000'].map(weight => [weight, new FontFace('F', 'url(x)', { weight })]));
  for (const weight of ['300', '400', '600', '700']) set.add(faces[weight]);
  const pick = weight => set.matching('f', { style: 'normal', weight })[0].weight;
  assert.equal(pick(450), '400');
  assert.equal(pick(500), '400');
  assert.equal(pick(650), '700');
  assert.equal(pick(200), '300');
  assert.equal(pick(350), '300');
  set.add(faces['200 1000']);
  set.delete(faces['400']);
  assert.equal(pick(450), '200 1000');
});

test('a FontFace from bytes is loaded and draws on the same tick', () => {
  const doc = new Document({});
  const ctx = doc.createElement('canvas').getContext('2d');
  const face = new FontFace('Bytes', new Uint8Array(4), { weight: '700' });
  assert.equal(face.status, 'loaded');
  doc.fonts.add(face);
  assert.equal(doc.fonts.check('700 64px Bytes'), true);
  calls.length = 0;
  ctx.font = '700 64px Bytes';
  ctx.fillText('a', 0, 0);
  assert.deepEqual(calls[0][1].font.families, [{ face: { id: 1, weight: [700, 700] } }]);
});

test('document.fonts.ready resolves with an unloaded URL face and stays one promise until the set changes', async () => {
  const set = new FontFaceSet();
  set.add(new FontFace('Lazy', 'url(missing.ttf)'));
  const first = set.ready;
  assert.equal(set.ready, first);
  await first;
  set.add(new FontFace('Other', 'url(other.ttf)'));
  assert.notEqual(set.ready, first);
});

test('canvas state saves, restores and resets as Edge does, and ignores a bad composite operation', () => {
  const ctx = context();
  ctx.save();
  ctx.shadowBlur = 5;
  ctx.letterSpacing = '3px';
  ctx.restore();
  assert.equal(ctx.shadowBlur, 0);
  assert.equal(ctx.letterSpacing, '0px');
  ctx.shadowBlur = 7;
  ctx.canvas.width = 10;
  assert.equal(ctx.shadowBlur, 0);
  ctx.globalCompositeOperation = 'bogus';
  assert.equal(ctx.globalCompositeOperation, 'source-over');
  ctx.globalCompositeOperation = 'multiply';
  assert.equal(ctx.globalCompositeOperation, 'multiply');
});

test('setAttribute width resizes and resets the canvas as the property does', () => {
  const canvas = new Document({}).createElement('canvas');
  const ctx = canvas.getContext('2d');
  ctx.font = '700 20px Nunito';
  canvas.setAttribute('width', '12');
  assert.equal(canvas.width, 12);
  assert.equal(ctx.font, '10px sans-serif');
  ctx.fillStyle = '#ff0000';
  ctx.fillRect(0, 0, 12, 10);
  assert.deepEqual([...ctx.getImageData(11, 0, 1, 1).data], [255, 0, 0, 255]);
});

test('the out-of-scope canvas calls return inert values instead of throwing', () => {
  const ctx = context();
  const gradient = ctx.createConicGradient(0, 5, 5);
  gradient.addColorStop(0, 'red');
  assert.equal(typeof gradient, 'object');
  assert.deepEqual(ctx.getContextAttributes(), { alpha: true, colorSpace: 'srgb', colorType: 'unorm8', desynchronized: false, toneMapping: { mode: 'standard' }, willReadFrequently: false });
  assert.equal(ctx.isContextLost(), false);
  assert.equal(typeof new Path2D(), 'object');
  assert.equal(typeof new OffscreenCanvas(4, 4).getContext('2d').fillRect, 'function');
  assert.ok(ctx.canvas.toDataURL().startsWith('data:image/png;base64,'));
});

test('gradients reject offsets outside 0 to 1 and colors that do not parse', () => {
  const gradient = context().createLinearGradient(0, 0, 1, 0);
  assert.ok(gradient instanceof CanvasGradient);
  assert.throws(() => gradient.addColorStop(1.5, 'red'), { name: 'IndexSizeError' });
  assert.throws(() => gradient.addColorStop(0.5, 'nope'), { name: 'SyntaxError' });
  gradient.addColorStop(0.5, 'blue');
  gradient.addColorStop(0.5, 'red');
  assert.deepEqual(gradient.stops.map(stop => stop.rgba), [[0, 0, 1, 1], [1, 0, 0, 1]]);
});

test('radial gradients reject negative radii and sort stops without reordering equal offsets', () => {
  const ctx = context();
  assert.throws(() => ctx.createRadialGradient(0, 0, -1, 0, 0, 5), { name: 'IndexSizeError' });
  assert.throws(() => ctx.createRadialGradient(0, 0, 0, 0, 0, -5), { name: 'IndexSizeError' });
  assert.throws(() => ctx.createRadialGradient(0, 0, 0, 0, 0, Infinity), TypeError);
  const gradient = ctx.createRadialGradient(2, 3, 0, 5, 6, 8);
  assert.ok(gradient instanceof CanvasGradient);
  assert.throws(() => gradient.addColorStop(NaN, 'red'), TypeError);
  gradient.addColorStop(0.75, 'blue');
  gradient.addColorStop(0.25, 'red');
  gradient.addColorStop(0.75, 'white');
  ctx.strokeStyle = gradient;
  ctx.strokeRect(0, 0, 10, 10);
  assert.deepEqual(lastDraw().style.paint, {
    kind: 'radial', from: [2, 3, 0], to: [5, 6, 8],
    stops: [
      { offset: 0.25, rgba: [1, 0, 0, 1] },
      { offset: 0.75, rgba: [0, 0, 1, 1] },
      { offset: 0.75, rgba: [1, 1, 1, 1] },
    ],
  });
});

// measureText runs in the host, whose ops shape and measure the text, headless so it needs no GPU. Set
// THREEJSC_HOST to the host executable; the test is skipped when none is built.
const root = fileURLToPath(new URL('../../../', import.meta.url));
// A THREEJSC_HOST that is set is used even when it names no file, so a wrong setting fails instead of skipping.
const hostPath = process.env.THREEJSC_HOST ? resolve(root, process.env.THREEJSC_HOST) : [join(root, 'target/release/host.exe')].find(path => existsSync(path));

test('measureText matches Edge for folio\'s fonts, Windows fonts and every alignment and baseline', { skip: !hostPath && 'no host executable; set THREEJSC_HOST' }, () => {
  const dir = mkdtempSync(join(tmpdir(), 'threejsc-canvas2d-'));
  try {
    const run = spawnSync(hostPath, ['--headless', '3', '--content-root', root, '--log', 'host.log', '--entry', fileURLToPath(new URL('./canvas2d-measure.js', import.meta.url))], { cwd: dir, encoding: 'utf8', timeout: 60_000 });
    assert.equal(run.status, 0, run.stderr);
    const ours = readFileSync(join(dir, 'host.log'), 'utf8').split(/\r?\n/).filter(line => line.startsWith('M ')).map(line => JSON.parse(line.slice(2)));
    assert.equal(ours.length, edge.lines.length);
    const failures = [];
    ours.forEach((line, i) => {
      const expected = edge.lines[i];
      if (expected.kind === 'context') {
        for (const key of Object.keys(expected)) {
          if (key === 'kind') continue;
          if (JSON.stringify(line[key]) !== JSON.stringify(expected[key])) failures.push(`context ${key}: ${JSON.stringify(line[key])} != Edge ${JSON.stringify(expected[key])}`);
        }
        return;
      }
      const label = `${expected.font} ${JSON.stringify(expected.text ?? expected.input)} ${expected.align ?? ''} ${expected.baseline ?? ''}`;
      if (expected.kind === 'fillStyle' || expected.kind === 'font') {
        if (line.value !== expected.value) failures.push(`${expected.kind} ${label}: ${line.value} != ${expected.value}`);
        return;
      }
      const near = (key, tolerance) => {
        if (!(Math.abs(line[key] - expected[key]) <= tolerance)) failures.push(`${label} ${key}: ${line[key]} != Edge ${expected[key]}`);
      };
      near('width', 0.01);
      for (const key of ['fontBoundingBoxAscent', 'fontBoundingBoxDescent', 'hangingBaseline', 'alphabeticBaseline', 'ideographicBaseline']) near(key, 0.01);
      // Ink boxes come from the outlines. Characters in a script the web font lacks draw from a Windows fallback,
      // whose ink Edge measures through DirectWrite's hinted outlines, and a synthetic-bold face extends Edge's ink
      // past the plain outline, so those rows are checked on width and font boxes only.
      const latin = [...(expected.text ?? '')].every(c => c.codePointAt(0) < 0x0250);
      const syntheticBold = expected.font.includes('Nunito Plain') && /^(700|900|bold) /.test(expected.font);
      if (/Amatic SC|Nunito/.test(expected.font) && latin && !syntheticBold) for (const key of ['actualBoundingBoxLeft', 'actualBoundingBoxRight', 'actualBoundingBoxAscent', 'actualBoundingBoxDescent']) near(key, 1.001);
    });
    assert.deepEqual(failures, []);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// The pixel records that differ from Edge or lack a measurement: no size or another size, coverage more than 2% off,
// or a mean difference over 2%.
const pixelFailures = lines => lines.filter(line => !/^[1-9]\d*x[1-9]\d*$/.test(line.size) || line.size !== line.edgeSize
  || !Number.isFinite(line.coverage) || !Number.isFinite(line.mean) || Math.abs(line.coverage - 1) > 0.02 || Math.abs(line.mean) > 0.02)
  .map(line => `${line.name}: ${line.size} vs Edge ${line.edgeSize}, coverage ${Number(line.coverage).toFixed(4)} of Edge's, mean difference ${(Number(line.mean) * 100).toFixed(3)}%`);

test('the pixel check fails records that lack a size, coverage or mean', () => {
  const good = { name: 'a', size: '2x2', edgeSize: '2x2', coverage: 1, mean: 0 };
  assert.deepEqual(pixelFailures([good]), []);
  for (const missing of ['size', 'edgeSize', 'coverage', 'mean']) {
    const { [missing]: _, ...line } = good;
    assert.equal(pixelFailures([line]).length, 1, missing);
  }
  assert.equal(pixelFailures([{ ...good, size: '0x2', edgeSize: '0x2' }]).length, 1);
  assert.equal(pixelFailures([{ ...good, mean: -0.5 }]).length, 1);
});

test('canvases match Edge\'s pixels: folio\'s labels, scripts no requested font covers, named Windows fonts', { skip: !hostPath && 'no host executable; set THREEJSC_HOST' }, () => {
  const dir = mkdtempSync(join(tmpdir(), 'threejsc-canvas2d-'));
  try {
    const run = spawnSync(hostPath, ['--headless', '1', '--content-root', root, '--log', 'host.log', '--entry', fileURLToPath(new URL('./canvas2d-pixels.js', import.meta.url))], { cwd: dir, encoding: 'utf8', timeout: 120_000 });
    assert.equal(run.status, 0, run.stderr);
    const lines = readFileSync(join(dir, 'host.log'), 'utf8').split(/\r?\n/).filter(line => line.startsWith('P ')).map(line => JSON.parse(line.slice(2)));
    assert.equal(lines.length, 25);
    assert.deepEqual(pixelFailures(lines), []);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('ImageData rejects empty and inconsistent pixel arrays', () => {
  assert.throws(() => new ImageData(new Uint8ClampedArray(0), 1), { name: 'IndexSizeError' });
  assert.throws(() => new ImageData(new Uint8ClampedArray(8), 1, 1), { name: 'IndexSizeError' });
  assert.equal(new ImageData(new Uint8ClampedArray(8), 1).height, 2);
});

test('removing or setting a canvas dimension via namespace resets its context', () => {
  const canvas = new Document({}).createElement('canvas');
  const ctx = canvas.getContext('2d');
  canvas.width = 12;
  ctx.font = '20px serif';
  canvas.removeAttribute('width');
  assert.equal(canvas.width, 300);
  assert.equal(ctx.font, '10px sans-serif');
  ctx.font = '20px serif';
  canvas.setAttributeNS(null, 'height', '20');
  assert.equal(canvas.height, 20);
  assert.equal(ctx.font, '10px sans-serif');
});

test('a pending fonts.ready waits for faces that begin loading later', async () => {
  const originalFetch = globalThis.fetch;
  const pending = new Map();
  globalThis.fetch = url => new Promise(resolve => pending.set(url, resolve));
  try {
    const first = new FontFace('First', 'url(https://example.test/first)');
    const second = new FontFace('Second', 'url(https://example.test/second)');
    const set = new FontFaceSet();
    set.add(first); set.add(second);
    first.load();
    let resolved = false;
    const ready = set.ready.then(() => { resolved = true; });
    second.load();
    pending.get('https://example.test/first')({ ok: true, arrayBuffer: async () => new ArrayBuffer(4) });
    await first.loaded;
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(resolved, false);
    pending.get('https://example.test/second')({ ok: true, arrayBuffer: async () => new ArrayBuffer(4) });
    await ready;
    assert.equal(second.status, 'loaded');
  } finally { globalThis.fetch = originalFetch; }
});

test('a face that failed to load makes fonts.load reject and fonts.check return false', async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async () => ({ ok: false, status: 404 });
  try {
    const set = new FontFaceSet();
    const face = new FontFace('Gone', 'url(https://example.test/gone)');
    set.add(face);
    await assert.rejects(face.load(), { name: 'NetworkError' });
    await assert.rejects(set.load('16px Gone'), { name: 'NetworkError' });
    assert.equal(set.check('16px Gone'), false);
  } finally { globalThis.fetch = originalFetch; }
});

test('a failed face beside a loaded face with the same descriptors makes fonts.check false and fonts.load reject in either order, as in Edge', async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async url => (url.includes('gone') ? { ok: false, status: 404 } : { ok: true, arrayBuffer: async () => new ArrayBuffer(4) });
  try {
    for (const order of ['failed first', 'loaded first']) {
      const set = new FontFaceSet();
      const bad = new FontFace('Twin', 'url(https://example.test/gone)');
      const good = new FontFace('Twin', 'url(https://example.test/twin)');
      for (const face of order === 'failed first' ? [bad, good] : [good, bad]) set.add(face);
      await Promise.allSettled([bad.load(), good.load()]);
      assert.deepEqual([bad.status, good.status], ['error', 'loaded'], order);
      assert.equal(set.check('16px Twin', 'a'), false, order);
      await assert.rejects(set.load('16px Twin', 'a'), { name: 'NetworkError' }, order);
    }
  } finally { globalThis.fetch = originalFetch; }
});

test('getTransform returns a DOMMatrix of the current transform', () => {
  const ctx = context();
  ctx.setTransform(2, 0, 0, 4, 10, 20);
  const matrix = ctx.getTransform();
  assert.ok(matrix instanceof DOMMatrix);
  assert.equal(String(matrix), 'matrix(2, 0, 0, 4, 10, 20)');
  const point = matrix.inverse().transformPoint({ x: 12, y: 24 });
  assert.deepEqual([point.x, point.y], [1, 1]);
  matrix.a = 5;
  assert.equal(ctx.getTransform().a, 2);
});

test('getImageData and putImageData truncate their arguments toward zero', () => {
  const canvas = new Document({}).createElement('canvas');
  canvas.width = 2;
  canvas.height = 1;
  const ctx = canvas.getContext('2d');
  ctx.fillStyle = '#ff0000';
  ctx.fillRect(0, 0, 1, 1);
  assert.deepEqual([...ctx.getImageData(-0.5, 0, 1, 1).data], [255, 0, 0, 255]);
  assert.throws(() => ctx.getImageData(0, 0, 0.5, 1), { name: 'IndexSizeError' });
  assert.throws(() => ctx.getImageData(0, 0, 1, -0.5), { name: 'IndexSizeError' });
  const blue = new ImageData(new Uint8ClampedArray([0, 0, 255, 255]), 1);
  ctx.putImageData(blue, 1.5, -0.5);
  assert.deepEqual([...ctx.getImageData(0, 0, 2, 1).data], [255, 0, 0, 255, 0, 0, 255, 255]);
  ctx.putImageData(blue, -0.5, 0, -0.5, 0, 1.5, 1);
  assert.deepEqual([...ctx.getImageData(0, 0, 1, 1).data], [0, 0, 255, 255]);
});

test('drawImage keeps a fractional source rectangle', () => {
  const ctx = context();
  const image = { localName: 'img', [Symbol.for('threejsc.pixels')]: { width: 10, height: 10, data: new Uint8Array(400), premultiplied: false } };
  calls.length = 0;
  ctx.drawImage(image, 0.5, 0.25, 1, 2, 0, 0, 4, 4);
  assert.deepEqual(calls[0][1].source, [0.5, 0.25, 1, 2]);
  assert.deepEqual(calls[0][1].dest, [0, 0, 4, 4]);
  ctx.drawImage(image, -0.5, 9.5, 2, 2, 0, 0, 4, 4);
  assert.deepEqual(calls[1][1].source, [0, 9.5, 1.5, 0.5]);
  assert.deepEqual(calls[1][1].dest, [1, 0, 3, 1]);
});

test('fonts.load and fonts.check pick the unicode-range subsets the text needs', async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async () => ({ ok: true, arrayBuffer: async () => new ArrayBuffer(4) });
  try {
    const set = new FontFaceSet();
    const latin = new FontFace('Game', 'url(https://example.test/latin)', { unicodeRange: 'U+0-FF' });
    const cyrillic = new FontFace('Game', 'url(https://example.test/cyrillic)', { unicodeRange: 'U+400-4FF' });
    set.add(latin);
    set.add(cyrillic);
    assert.equal(set.check('16px Game', 'Ж'), false);
    assert.deepEqual(await set.load('16px Game', 'Ж'), [cyrillic]);
    assert.equal(latin.status, 'unloaded');
    assert.equal(set.check('16px Game', 'Ж'), true);
    assert.equal(set.check('16px Game', 'a'), false);
    assert.deepEqual(await set.load('16px Game'), [latin]);
    assert.equal(set.check('16px Game', 'aЖ'), true);
    assert.deepEqual(await set.load('16px Game', '一'), []);
  } finally { globalThis.fetch = originalFetch; }
});

test('text draws send every unicode-range subset with its ranges, and load only the subsets the text needs', () => {
  const doc = new Document({});
  const ctx = doc.createElement('canvas').getContext('2d');
  const latin = new FontFace('Game', new Uint8Array(4), { unicodeRange: 'U+0-FF, U+2000-206F' });
  const greek = new FontFace('Game', 'url(https://example.test/greek)', { unicodeRange: 'U+37?' });
  const cyrillic = new FontFace('Game', 'url(https://example.test/cyrillic)', { unicodeRange: 'U+400-4FF' });
  for (const face of [latin, greek, cyrillic]) doc.fonts.add(face);
  calls.length = 0;
  ctx.font = '16px Game';
  ctx.fillText('aЖ', 0, 0);
  assert.equal(greek.status, 'unloaded');
  assert.equal(cyrillic.status, 'loading');
  assert.deepEqual(calls[0][1].font.families, [
    { face: { id: 1, weight: [400, 400], ranges: [[0, 0xff], [0x2000, 0x206f]] } },
    { system: 'game' },
  ]);
});

test('unicode-range takes wildcards with or without leading digits and rejects malformed ranges', async () => {
  // The characters of `text` a face with `value` as its range would load for.
  const covered = async (value, text) => {
    const set = new FontFaceSet();
    set.add(new FontFace('W', new Uint8Array(4), { unicodeRange: value }));
    const hits = [];
    for (const c of text) if ((await set.load('16px W', c)).length) hits.push(c);
    return hits.join('');
  };
  assert.equal(await covered('U+???', 'AΩЖ࿿က'), 'AΩЖ࿿');
  assert.equal(await covered('u+4??, U+0-7f', 'AΩЖԀ'), 'AЖ');
  for (const bad of ['U+', 'U+-41', 'U+1234567', 'U+41-', 'U+4?1', 'U+???????', 'U+110000']) {
    assert.throws(() => new FontFace('W', 'url(x)', { unicodeRange: bad }), { name: 'SyntaxError' }, bad);
  }
});

test('assigning unicodeRange changes which text a face matches', async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async () => ({ ok: true, arrayBuffer: async () => new ArrayBuffer(4) });
  try {
    const set = new FontFaceSet();
    const face = new FontFace('Moved', 'url(https://example.test/moved)', { unicodeRange: 'U+0-FF' });
    set.add(face);
    face.unicodeRange = 'U+400-4FF';
    assert.equal(face.unicodeRange, 'U+400-4FF');
    assert.deepEqual(await set.load('16px Moved', 'a'), []);
    assert.deepEqual(await set.load('16px Moved', 'Ж'), [face]);
    assert.throws(() => { face.unicodeRange = 'nonsense'; }, { name: 'SyntaxError' });
    assert.equal(face.unicodeRange, 'U+400-4FF');
  } finally { globalThis.fetch = originalFetch; }
});

test('font sets report a loading cycle across shared and newly added faces', async () => {
  const first = new FontFace('One', 'url(data:application/octet-stream;base64,AA==)');
  const second = new FontFace('Two', 'url(data:application/octet-stream;base64,AA==)');
  const a = new FontFaceSet();
  const b = new FontFaceSet();
  const events = [];
  for (const [name, set] of [['a', a], ['b', b]]) {
    set.onloading = event => events.push([name, event.type]);
    set.onloadingdone = event => events.push([name, event.type, [...event.fontfaces]]);
  }
  a.add(first); b.add(first);
  const p = first.load();
  a.add(second);
  const q = second.load();
  await Promise.all([p, q]);
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.deepEqual(events.filter(e => e[1] === 'loading').map(e => e[0]).sort(), ['a', 'b']);
  assert.deepEqual(events.find(e => e[0] === 'a' && e[1] === 'loadingdone')[2], [first, second]);
  assert.deepEqual(events.find(e => e[0] === 'b' && e[1] === 'loadingdone')[2], [first]);
});

test('font sets report failed faces after a load settles', async () => {
  const set = new FontFaceSet();
  const face = new FontFace('Bad', 'url(data:application/octet-stream;base64,AA==)');
  set.add(face);
  const events = [];
  set.onloadingdone = e => events.push([e.type, [...e.fontfaces]]);
  set.onloadingerror = e => events.push([e.type, [...e.fontfaces]]);
  setCanvasHost({ fontLoad: () => { throw new Error('bad font'); } });
  try {
    await assert.rejects(face.load());
    await new Promise(resolve => setTimeout(resolve, 0));
    assert.deepEqual(events, [['loadingdone', []], ['loadingerror', [face]]]);
  } finally { setCanvasHost(canvasHost); }
});

test('document.fonts reports one loading cycle for a face added mid-load and none for a face it lacks, as in Edge', async () => {
  const fonts = new Document({}).fonts;
  for (const type of ['loading', 'loadingdone', 'loadingerror']) assert.ok(`on${type}` in fonts, type);
  const events = [];
  for (const type of ['loading', 'loadingdone', 'loadingerror']) {
    fonts.addEventListener(type, event => events.push([type, event instanceof FontFaceSetLoadEvent, event.fontfaces.map(face => face.family)]));
  }
  const source = 'url(data:application/octet-stream;base64,AA==)';
  await new FontFace('Loose', source).load();
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.deepEqual(events, []);
  const first = new FontFace('Mid1', source);
  fonts.add(first);
  const p = first.load();
  const second = new FontFace('Mid2', source);
  fonts.add(second);
  await Promise.all([p, second.load()]);
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.deepEqual(events, [['loading', true, []], ['loadingdone', true, ['Mid1', 'Mid2']]]);
});

test('a face deleted while it loads leaves the cycle without failing it', async () => {
  const set = new FontFaceSet();
  const kept = new FontFace('Kept', 'url(data:application/octet-stream;base64,AA==)');
  const dropped = new FontFace('Dropped', 'url(data:application/octet-stream;base64,AA==)');
  set.add(kept); set.add(dropped);
  const events = [];
  set.onloadingdone = event => events.push([event.type, [...event.fontfaces]]);
  set.onloadingerror = event => events.push([event.type, [...event.fontfaces]]);
  const loads = [kept.load(), dropped.load()];
  set.delete(dropped);
  await Promise.all(loads);
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.deepEqual(events, [['loadingdone', [kept]]]);
});

test('a failed face the page deletes before its cycle reports leaves no empty loadingerror', async () => {
  const originalFetch = globalThis.fetch;
  try {
    for (const when of ['while another face loads', 'after the cycle ends']) {
      let release;
      const slow = new Promise(resolve => { release = resolve; });
      globalThis.fetch = async url => {
        if (url.includes('gone')) return { ok: false, status: 404 };
        await slow;
        return { ok: true, arrayBuffer: async () => new ArrayBuffer(4) };
      };
      const set = new FontFaceSet();
      const bad = new FontFace('Bad', 'url(https://example.test/gone)');
      const good = new FontFace('Good', 'url(https://example.test/good)');
      set.add(bad); set.add(good);
      const events = [];
      set.onloadingdone = event => events.push([event.type, [...event.fontfaces]]);
      set.onloadingerror = event => events.push([event.type, [...event.fontfaces]]);
      const loads = [bad.load(), good.load()];
      if (when === 'while another face loads') {
        await assert.rejects(loads[0]);
        set.delete(bad);
        release();
        await Promise.allSettled(loads);
      } else {
        release();
        await Promise.allSettled(loads);
        set.delete(bad);
      }
      await new Promise(resolve => setTimeout(resolve, 0));
      assert.deepEqual(events, [['loadingdone', [good]]], when);
    }
  } finally { globalThis.fetch = originalFetch; }
});
