import { CanvasRenderingContext2D, Path2D, setCanvasHost } from 'threejsc:/platform/canvas2d.js';

const ops = Deno.core.ops;
setCanvasHost({
  fillRect: ops.op_canvas2d_fill_rect,
  clearRect: ops.op_canvas2d_clear_rect,
  fillPath: ops.op_canvas2d_fill_path,
  strokePath: ops.op_canvas2d_stroke_path,
  pointInPath: ops.op_canvas2d_point_in_path,
  pointInStroke: ops.op_canvas2d_point_in_stroke,
  drawImage: ops.op_canvas2d_draw_image,
  unpremultiply: ops.op_canvas2d_unpremultiply,
});

const size = 32;
const ctx = new CanvasRenderingContext2D({ width: size, height: size });
const alpha = (x, y) => ctx.premultipliedPixels().data[(y * size + x) * 4 + 3];
function equal(actual, expected, label) {
  if (actual !== expected) throw new Error(`${label}: expected ${expected}, got ${actual}`);
}

ctx.translate(2, 2);
ctx.moveTo(1, 1);
ctx.lineTo(18, 1);
ctx.lineTo(1, 18);
ctx.resetTransform();
ctx.fill();
equal(alpha(5, 5), 255, 'open triangle interior');
equal(alpha(18, 18), 0, 'triangle exterior');
equal(alpha(1, 1), 0, 'CTM was baked into the triangle');
equal(ctx.isPointInPath(5, 5), true, 'hit inside an open triangle');
equal(ctx.isPointInPath(18, 18), false, 'miss outside an open triangle');
equal(ctx.isPointInPath(3, 8), true, 'hit on the implied closing edge');

const nested = new Path2D('M2 2H20V20H2Z M6 6H16V16H6Z');
for (const [rule, center] of [['nonzero', 255], ['evenodd', 0]]) {
  ctx.reset();
  ctx.fill(nested, rule);
  equal(alpha(9, 9), center, rule + ' center');
  equal(alpha(3, 3), 255, rule + ' outer ring');
}
ctx.translate(4, 0);
equal(ctx.isPointInPath(nested, 12, 9), true, 'nonzero includes the nested center');
equal(ctx.isPointInPath(nested, 12, 9, 'evenodd'), false, 'evenodd excludes the nested center');
equal(ctx.isPointInPath(nested, 7, 9, 'evenodd'), true, 'transformed Path2D outer ring');
equal(ctx.isPointInPath(nested, 3, 9), false, 'untransformed Path2D was not tested');
equal(ctx.isPointInStroke(nested, 6, 9), true, 'Path2D stroke uses the current transform');
equal(ctx.isPointInStroke(nested, 14, 11), false, 'stroke excludes the interior');

ctx.reset();
ctx.moveTo(4, 10);
ctx.lineTo(24, 10);
ctx.scale(2, 2);
ctx.lineWidth = 2;
ctx.stroke();
equal(alpha(12, 8), 255, 'current scale doubled the stroke width');
equal(alpha(12, 11), 255, 'centerline stayed in device space');
equal(alpha(12, 12), 0, 'stroke ends below the scaled width');
equal(alpha(12, 20), 0, 'current path position was not scaled again');
equal(ctx.isPointInStroke(12, 8.5), true, 'current path stroke uses the scaled width');
equal(ctx.isPointInStroke(12, 8), true, 'hit on the stroke outline');
equal(ctx.isPointInStroke(12, 7.5), false, 'miss beyond the scaled width');
ctx.lineWidth = 1;
equal(ctx.isPointInStroke(12, 8.5), false, 'reducing lineWidth changes the hit');
ctx.setLineDash([4, 4]);
equal(ctx.isPointInStroke(7, 10), true, 'hit a stroke dash');
equal(ctx.isPointInStroke(14, 10), false, 'miss in a stroke dash gap');
ctx.lineDashOffset = 4;
equal(ctx.isPointInStroke(14, 10), true, 'dash offset shifts the hit');
ctx.clearRect(0, 0, 16, 16);
ctx.scale(0, 1);
ctx.stroke();
equal(alpha(12, 10), 0, 'singular stroke transform');
equal(ctx.isPointInStroke(12, 10), false, 'singular stroke hits nothing');
equal(ctx.isPointInPath(nested, 8, 8), false, 'singular path hits nothing');

const line = new Path2D('M10 12H22');
for (const [cap, end, corner] of [['butt', 0, 0], ['round', 255, 0], ['square', 255, 255]]) {
  ctx.reset();
  ctx.lineCap = cap;
  ctx.lineWidth = 8;
  ctx.stroke(line);
  equal(alpha(7, 11), end, cap + ' cap extent');
  equal(alpha(6, 8), corner, cap + ' cap corner');
}

const angle = new Path2D('M8 24V10H24');
for (const [join, corner] of [['miter', 255], ['bevel', 0]]) {
  ctx.reset();
  ctx.lineJoin = join;
  ctx.lineWidth = 8;
  ctx.stroke(angle);
  equal(alpha(4, 6), corner, join + ' join corner');
  equal(alpha(8, 10), 255, join + ' join interior');
}

ctx.reset();
ctx.arc(16, 16, 10, 0, 2 * Math.PI);
ctx.fill();
const pixels = ctx.premultipliedPixels().data;
const area = pixels.reduce((sum, value, i) => sum + (i % 4 === 3 ? value / 255 : 0), 0);
if (Math.abs(area - Math.PI * 100) > 2) throw new Error('circle area: ' + area);

ctx.reset();
ctx.translate(4, 0);
ctx.clip(nested, 'evenodd');
ctx.resetTransform();
ctx.rect(0, 0, 12, 12);
ctx.clip();
ctx.fillRect(0, 0, 32, 32);
equal(alpha(7, 4), 255, 'inside intersected clips');
equal(alpha(3, 4), 0, 'outside translated clip');
equal(alpha(11, 8), 0, 'inside evenodd hole');
equal(alpha(16, 4), 0, 'outside second clip');
ctx.clearRect(1, 1, 24, 24);
equal(alpha(7, 4), 0, 'clipped clear used device coordinates');
const image = { [Symbol.for('threejsc.pixels')]: { width: 1, height: 1, data: new Uint8Array([0, 255, 0, 255]) } };
ctx.drawImage(image, 0, 0, 32, 32);
equal(ctx.premultipliedPixels().data[(4 * size + 7) * 4 + 1], 255, 'clipped image color');
equal(alpha(3, 4), 0, 'image did not escape clip');
ctx.reset();
ctx.fillRect(0, 0, 32, 32);
ctx.clip(nested, 'evenodd');
ctx.clearRect(0, 0, 32, 32);
equal(alpha(3, 4), 0, 'clear inside a clip');
equal(alpha(9, 9), 255, 'clear preserves pixels in a clip hole');

ctx.reset();
ctx.clip(new Path2D());
ctx.fillRect(0, 0, 32, 32);
equal(alpha(8, 8), 0, 'empty clip prevents drawing');

ctx.reset();
ctx.rect(4, 4, 20, 8);
ctx.translate(4, 0);
const gradient = ctx.createLinearGradient(0, 0, 20, 0);
gradient.addColorStop(0, 'red');
gradient.addColorStop(1, 'blue');
ctx.fillStyle = gradient;
ctx.fill();
const colors = ctx.premultipliedPixels().data;
const pixel = x => colors.subarray((6 * size + x) * 4, (6 * size + x) * 4 + 4);
if (!(pixel(5)[0] > 225 && pixel(22)[2] > 225)) throw new Error('gradient did not use current CTM');
equal(alpha(3, 6), 0, 'gradient did not move the current path');

ctx.reset();
const strokeGradient = ctx.createLinearGradient(4, 8, 24, 8);
ctx.strokeStyle = strokeGradient;
ctx.lineWidth = 4;
ctx.moveTo(4, 8);
ctx.lineTo(24, 8);
ctx.stroke();
equal(alpha(5, 8), 0, 'a gradient with no stops is transparent');
strokeGradient.addColorStop(1, 'blue');
strokeGradient.addColorStop(0, 'red');
ctx.stroke();
const strokePixels = ctx.premultipliedPixels().data;
if (!(strokePixels[(8 * size + 5) * 4] > 225 && strokePixels[(8 * size + 22) * 4 + 2] > 225)) {
  throw new Error('stroke did not use the gradient stops');
}
equal(alpha(5, 8), 255, 'gradient stroke covers the centerline');
equal(alpha(5, 5), 0, 'gradient stroke does not paint outside its outline');

const style = { paint: { kind: 'color', rgba: [0, 0, 0, 1] }, alpha: 1, transform: [1, 0, 0, 1, 0, 0] };
const data = new Uint8Array(4);
const draw = { path: [], pathTransform: style.transform, fillRule: 'nonzero', style };
ops.op_canvas2d_fill_path(data, 1, 1, draw);
equal(data[3], 0, 'empty op draw');
let rejected = false;
try {
  ops.op_canvas2d_fill_path(data, 1, 1, { ...draw, path: [[1, 0, 0]] });
} catch {
  rejected = true;
}
equal(rejected, true, 'malformed host path');
