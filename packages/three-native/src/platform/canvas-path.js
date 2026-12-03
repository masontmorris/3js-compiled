export const IDENTITY = [1, 0, 0, 1, 0, 0];
const TAU = 2 * Math.PI;
const finite = values => values.every(Number.isFinite);

export function isInvertibleTransform(matrix) {
  const [a, b, c, d] = matrix;
  const determinant = a * d - b * c;
  return determinant !== 0 && Number.isFinite(determinant) && finite(matrix);
}

function mapPoints([a, b, c, d, e, f], points) {
  const result = [];
  for (let i = 0; i < points.length; i += 2) {
    const [x, y] = [points[i], points[i + 1]];
    result.push(a * x + c * y + e, b * x + d * y + f);
  }
  return result;
}

export function transformPath(commands, matrix) {
  return commands.map(([verb, ...points]) => [verb, ...mapPoints(matrix, points)]);
}

const MOVE = 0, LINE = 1, QUAD = 2, CUBIC = 3, CLOSE = 4;
export const hasSegments = commands => commands.some(([verb]) => verb !== MOVE && verb !== CLOSE);

export class CanvasPath {
  commands = [];
  transform = IDENTITY;
  #current = null;
  #start = null;

  append(commands) {
    for (const [verb, ...points] of commands) this.#append(verb, points);
  }

  #append(verb, points) {
    if (!finite(points)) return;
    if (verb === CLOSE) {
      if (!this.#current || this.commands.at(-1)[0] === CLOSE || this.commands.at(-1)[0] === MOVE) return;
      this.#current = this.#start;
    } else {
      if (verb !== MOVE) {
        if (!this.#current || this.commands.at(-1)[0] === CLOSE) {
          this.#append(MOVE, this.#current ?? points.slice(0, 2));
          if (verb === LINE && this.commands.at(-1)[1] === points[0] && this.commands.at(-1)[2] === points[1]) return;
        }
      }
      this.#current = points.slice(-2);
      if (verb === MOVE) this.#start = this.#current;
    }
    this.commands.push([verb, ...points]);
  }

  #pointCommand(verb, points) {
    points = points.map(Number);
    if (finite(points) && isInvertibleTransform(this.transform)) this.#append(verb, mapPoints(this.transform, points));
  }

  moveTo(x, y) { this.#pointCommand(MOVE, [x, y]); }
  lineTo(x, y) { this.#pointCommand(LINE, [x, y]); }
  quadraticCurveTo(cx, cy, x, y) { this.#pointCommand(QUAD, [cx, cy, x, y]); }
  bezierCurveTo(c1x, c1y, c2x, c2y, x, y) { this.#pointCommand(CUBIC, [c1x, c1y, c2x, c2y, x, y]); }
  closePath() { this.#append(CLOSE, []); }

  arc(x, y, radius, startAngle, endAngle, counterclockwise) {
    this.ellipse(x, y, radius, radius, 0, startAngle, endAngle, counterclockwise);
  }

  ellipse(x, y, rx, ry, rotation, startAngle, endAngle, counterclockwise = false) {
    [x, y, rx, ry, rotation, startAngle, endAngle] = [x, y, rx, ry, rotation, startAngle, endAngle].map(Number);
    if (!finite([x, y, rx, ry, rotation, startAngle, endAngle])) return;
    if (rx < 0 || ry < 0) throw new DOMException('The radius must not be negative.', 'IndexSizeError');
    if (!isInvertibleTransform(this.transform)) return;
    const direction = counterclockwise ? -1 : 1;
    const delta = direction * (endAngle - startAngle);
    const wrapped = Number.isFinite(delta) ? delta % TAU : (endAngle % TAU - startAngle % TAU) * direction % TAU;
    const full = delta >= TAU || (delta <= -TAU && wrapped === 0);
    const sweep = direction * (full ? TAU : wrapped < 0 ? wrapped + TAU : wrapped);
    const start = startAngle % TAU;
    const point = ellipsePoint(x, y, rx, ry, rotation);
    const first = point(Math.cos(start), Math.sin(start));
    const mapped = mapPoints(this.transform, first);
    if (!this.#current || mapped.some((value, i) => value !== this.#current[i])) this.lineTo(...first);
    ellipseCurves(this, point, start, sweep, Math.abs(sweep) === TAU ? first : undefined);
  }

  arcTo(x1, y1, x2, y2, radius) {
    [x1, y1, x2, y2, radius] = [x1, y1, x2, y2, radius].map(Number);
    if (!finite([x1, y1, x2, y2, radius])) return;
    if (radius < 0) throw new DOMException('The radius must not be negative.', 'IndexSizeError');
    if (!isInvertibleTransform(this.transform)) return;
    if (!this.#current) { this.moveTo(x1, y1); return; }
    const [a, b, c, d] = this.transform;
    const det = a * d - b * c;
    const [x, y] = mapPoints(this.transform, [x1, y1]);
    const dx = this.#current[0] - x, dy = this.#current[1] - y;
    const u = [(d * dx - c * dy) / det, (a * dy - b * dx) / det];
    const v = [x2 - x1, y2 - y1];
    const ul = Math.hypot(...u), vl = Math.hypot(...v);
    if (!radius || !ul || !vl || !finite([ul, vl])) { this.lineTo(x1, y1); return; }
    const [ux, uy] = u.map(value => value / ul);
    const [vx, vy] = v.map(value => value / vl);
    const cross = ux * vy - uy * vx;
    if (Math.abs(cross) <= 1e-9) { this.lineTo(x1, y1); return; }
    const angle = Math.atan2(Math.abs(cross), ux * vx + uy * vy);
    const distance = radius / Math.tan(angle / 2);
    const tx = x1 + ux * distance, ty = y1 + uy * distance;
    const sign = Math.sign(cross);
    const nx = -sign * uy, ny = sign * ux;
    const point = ellipsePoint(tx + radius * nx, ty + radius * ny, radius, radius, 0);
    this.lineTo(tx, ty);
    ellipseCurves(this, point, Math.atan2(-ny, -nx), -sign * (Math.PI - angle), [x1 + vx * distance, y1 + vy * distance]);
  }

  rect(x, y, width, height) {
    [x, y, width, height] = [x, y, width, height].map(Number);
    if (!finite([x, y, width, height, x + width, y + height]) || !isInvertibleTransform(this.transform)) return;
    this.moveTo(x, y);
    if (!width && !height) return;
    this.lineTo(x + width, y);
    this.lineTo(x + width, y + height);
    this.lineTo(x, y + height);
    this.closePath();
    this.moveTo(x, y);
  }

  roundRect(x, y, width, height, radii = 0) {
    [x, y, width, height] = [x, y, width, height].map(Number);
    if (!finite([x, y, width, height, x + width, y + height]) || !isInvertibleTransform(this.transform)) return;
    const list = radii != null && typeof radii !== 'string' && typeof radii[Symbol.iterator] === 'function' ? [...radii] : [radii];
    if (list.length < 1 || list.length > 4) throw new RangeError('Expected one to four radii.');
    const pairs = list.map(value => {
      if (value !== null && typeof value === 'object') return [Number(value.x ?? 0), Number(value.y ?? 0)];
      const radius = Number(value);
      return [radius, radius];
    });
    if (pairs.some(pair => !finite(pair))) return;
    if (pairs.some(([rx, ry]) => rx < 0 || ry < 0)) throw new RangeError('The radius must not be negative.');
    const [a, b = a, c = a, d = b] = pairs;
    const w = Math.abs(width), h = Math.abs(height);
    const ratio = (side, sum) => sum ? side / sum : 1;
    const scale = Math.min(1, ratio(w, a[0] + b[0]), ratio(w, c[0] + d[0]),
      ratio(h, a[1] + d[1]), ratio(h, b[1] + c[1]));
    const sx = width < 0 ? -1 : 1, sy = height < 0 ? -1 : 1;
    const corners = [[a, 0, 0], [b, w, 0], [c, w, h], [d, 0, h]];
    this.moveTo(x + sx * a[0] * scale, y);
    for (const i of [1, 2, 3, 0]) {
      const [[rx, ry], cx, cy] = corners[i];
      const start = (i - 2) * Math.PI / 2;
      const point = (u, v) => [
        x + sx * (cx + ((cx ? -1 : 1) + u) * rx * scale),
        y + sy * (cy + ((cy ? -1 : 1) + v) * ry * scale),
      ];
      this.lineTo(...point(Math.cos(start), Math.sin(start)));
      if (rx && ry && scale) ellipseCurves(this, point, start, Math.PI / 2);
      else this.lineTo(...point(-Math.sin(start), Math.cos(start)));
    }
    this.closePath();
    this.moveTo(x, y);
  }
}

function ellipsePoint(x, y, rx, ry, rotation) {
  const c = Math.cos(rotation), s = Math.sin(rotation);
  return (u, v) => [x + c * rx * u - s * ry * v, y + s * rx * u + c * ry * v];
}

function ellipseCurves(path, point, start, sweep, end) {
  const count = Math.ceil(Math.abs(sweep) / (Math.PI / 2));
  const step = sweep / count;
  const k = (4 / 3) * Math.tan(step / 4);
  for (let i = 0; i < count; i++) {
    const a = start + i * step, b = start + (i + 1) * step;
    const ca = Math.cos(a), sa = Math.sin(a), cb = Math.cos(b), sb = Math.sin(b);
    path.bezierCurveTo(...point(ca - k * sa, sa + k * ca), ...point(cb + k * sb, sb - k * cb),
      ...(i === count - 1 && end ? end : point(cb, sb)));
  }
}

function svgArc(path, x, y, rx, ry, rotation, large, sweep, ex, ey) {
  if (x === ex && y === ey) return;
  if (!rx || !ry) { path.lineTo(ex, ey); return; }
  const angle = (rotation % 360) * Math.PI / 180;
  const c = Math.cos(angle), s = Math.sin(angle);
  const dx = (x - ex) / 2, dy = (y - ey) / 2;
  const u = c * dx + s * dy, v = -s * dx + c * dy;
  rx = Math.abs(rx); ry = Math.abs(ry);
  const scale = Math.max(1, Math.hypot(u / rx, v / ry));
  rx *= scale; ry *= scale;
  const j = u / rx, k = v / ry;
  const length = Math.hypot(j, k);
  const offset = (large === sweep ? -1 : 1) * Math.sqrt(Math.max(0, 1 - length * length));
  const a = offset * (k / length), b = -offset * (j / length);
  const cx = a * rx, cy = b * ry;
  const point = ellipsePoint(c * cx - s * cy + (x + ex) / 2, s * cx + c * cy + (y + ey) / 2, rx, ry, angle);
  const start = Math.atan2(k - b, j - a);
  const end = Math.atan2(-k - b, -j - a);
  const delta = end - start;
  ellipseCurves(path, point, start, sweep && delta < 0 ? delta + TAU : !sweep && delta > 0 ? delta - TAU : delta, [ex, ey]);
}

function parseSVG(path, data) {
  const whitespace = /[\t\n\r ]*/y;
  const number = /[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?/y;
  const flag = /[01]/y;
  const command = /[MmLlHhVvCcSsQqTtAaZz]/y;
  const counts = { M: 2, L: 2, H: 1, V: 1, C: 6, S: 4, Q: 4, T: 2, A: 7, Z: 0 };
  let i = 0, verb, prev, ctrl, x = 0, y = 0, startX = 0, startY = 0;
  const read = re => {
    re.lastIndex = i;
    const match = re.exec(data);
    if (match) i = re.lastIndex;
    return match?.[0];
  };
  while (true) {
    read(whitespace);
    const next = read(command);
    if (next) verb = next;
    if (!verb || (!prev && verb.toUpperCase() !== 'M')) return;
    const upper = verb.toUpperCase();
    const relative = upper !== verb;
    const values = [];
    for (let n = 0; n < counts[upper]; n++) {
      read(whitespace);
      if ((n || !next) && data[i] === ',') { i++; read(whitespace); }
      const value = Number(read(upper === 'A' && (n === 3 || n === 4) ? flag : number));
      if (!Number.isFinite(value)) return;
      values.push(value);
    }
    const px = n => values[n] + (relative ? x : 0);
    const py = n => values[n] + (relative ? y : 0);
    const reflect = (prev === 'C' || prev === 'S') && upper === 'S' || (prev === 'Q' || prev === 'T') && upper === 'T';
    const [cx, cy] = reflect ? [2 * x - ctrl[0], 2 * y - ctrl[1]] : [x, y];
    switch (upper) {
      case 'M': path.moveTo(x = startX = px(0), y = startY = py(1)); verb = relative ? 'l' : 'L'; break;
      case 'L': path.lineTo(x = px(0), y = py(1)); break;
      case 'H': path.lineTo(x = px(0), y); break;
      case 'V': path.lineTo(x, y = py(0)); break;
      case 'C': path.bezierCurveTo(px(0), py(1), ...(ctrl = [px(2), py(3)]), x = px(4), y = py(5)); break;
      case 'S': path.bezierCurveTo(cx, cy, ...(ctrl = [px(0), py(1)]), x = px(2), y = py(3)); break;
      case 'Q': path.quadraticCurveTo(...(ctrl = [px(0), py(1)]), x = px(2), y = py(3)); break;
      case 'T': path.quadraticCurveTo(...(ctrl = [cx, cy]), x = px(0), y = py(1)); break;
      case 'A': svgArc(path, x, y, ...values.slice(0, 5), x = px(5), y = py(6)); break;
      case 'Z': path.closePath(); x = startX; y = startY; verb = undefined; break;
    }
    prev = upper;
  }
}

const paths = new WeakMap();
export const pathCommands = path => paths.get(path)?.commands;

function matrix2d(value) {
  return ['a', 'b', 'c', 'd', 'e', 'f'].map((name, i) => {
    const [primary, alias] = [value?.[name], value?.[['m11', 'm12', 'm21', 'm22', 'm41', 'm42'][i]]].map(v => v === undefined ? v : Number(v));
    if (primary !== undefined && alias !== undefined && !Object.is(primary, alias) && primary !== alias) throw new TypeError('Conflicting matrix values.');
    return primary ?? alias ?? IDENTITY[i];
  });
}

export class Path2D {
  constructor(path) {
    const builder = new CanvasPath();
    paths.set(this, builder);
    if (paths.has(path)) builder.append(pathCommands(path));
    else if (path !== undefined) parseSVG(builder, String(path));
  }
  addPath(path, transform) {
    if (!paths.has(path)) throw new TypeError('Expected a Path2D.');
    const matrix = matrix2d(transform);
    if (finite(matrix)) paths.get(this).append(transformPath(pathCommands(path), matrix));
  }
  moveTo(...args) { paths.get(this).moveTo(...args); }
  lineTo(...args) { paths.get(this).lineTo(...args); }
  quadraticCurveTo(...args) { paths.get(this).quadraticCurveTo(...args); }
  bezierCurveTo(...args) { paths.get(this).bezierCurveTo(...args); }
  closePath() { paths.get(this).closePath(); }
  arc(...args) { paths.get(this).arc(...args); }
  arcTo(...args) { paths.get(this).arcTo(...args); }
  ellipse(...args) { paths.get(this).ellipse(...args); }
  rect(...args) { paths.get(this).rect(...args); }
  roundRect(...args) { paths.get(this).roundRect(...args); }
}
