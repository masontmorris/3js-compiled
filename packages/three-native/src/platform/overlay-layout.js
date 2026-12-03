import { parseColor, parseFont } from './canvas2d.js';

export const OVERLAY_MEASURE = Symbol('overlayMeasure');
const SKIP = new Set(['head', 'link', 'meta', 'script', 'style', 'template', 'title']);
const INITIAL_TEXT = { fontSize: 16, fontFamily: 'sans-serif', fontStyle: 'normal', fontWeight: 'normal', color: 'black' };
const rect = (x, y, width, height) => ({ x, y, width, height });
const positioned = style => style.position === 'absolute' || style.position === 'fixed';
const relative = style => style.position === 'relative';
const flex = style => style.display === 'flex' || style.display === 'inline-flex';
const viewportCanvas = element => element.localName === 'canvas' && !positioned(element.style)
  && !element.style.width && !element.style.height;
const nonnegative = value => Math.max(0, value ?? 0);

export function viewport(document) {
  return rect(0, 0, document.defaultView?.innerWidth ?? 0, document.defaultView?.innerHeight ?? 0);
}

function length(value, basis, view) {
  const match = /^(-?\d*\.?\d+)(px|%|vw|vh)?$/.exec(value ?? '');
  if (!match) return null;
  const number = Number(match[1]);
  if (!Number.isFinite(number)) return null;
  switch (match[2]) {
    case 'px': return number;
    case '%': return number * basis / 100;
    case 'vw': return number * view.width / 100;
    case 'vh': return number * view.height / 100;
    default: return number === 0 ? 0 : null;
  }
}

function sides(shorthand, ...longhands) {
  const [t, r = t, b = t, l = r] = shorthand.trim().split(/\s+/);
  return [t, r, b, l].map((value, i) => longhands[i] || value);
}

function computed(element, parent, relativeTo, view) {
  const style = element.style;
  const visibility = style.visibility || parent.visibility;
  const pointerEvents = style.pointerEvents || parent.pointerEvents;
  const shorthand = style.font && parseFont(style.font);
  const text = {
    fontSize: length(style.fontSize, parent.text.fontSize, view) || shorthand?.size || parent.text.fontSize,
    fontFamily: style.fontFamily || (shorthand
      ? shorthand.families.map(({ name, quoted }) => quoted ? JSON.stringify(name) : name).join(', ')
      : parent.text.fontFamily),
    fontStyle: style.fontStyle || shorthand?.style || parent.text.fontStyle,
    fontWeight: style.fontWeight || shorthand?.weight || parent.text.fontWeight,
    color: parseColor(style.color) && style.color !== 'currentcolor' ? style.color : parent.text.color,
  };
  const font = `${text.fontStyle} ${text.fontWeight} ${text.fontSize}px ${text.fontFamily}`;
  const lineHeight = /^\d*\.?\d+$/.test(style.lineHeight) ? Number(style.lineHeight) * text.fontSize
    : length(style.lineHeight, text.fontSize, view) ?? text.fontSize * 1.2;
  const border = style.border.match(/(?:\([^)]*\)|[^\s(])+/g) ?? [];
  const borderWidth = style.borderWidth || border.find(token => length(token, 0, view) !== null);
  const borderStyle = style.borderStyle || border.find(token => token === 'none' || token === 'hidden' || token === 'solid');
  const borderColor = style.borderColor || border.find(token => parseColor(token)) || text.color;
  const padding = sides(style.padding, style.paddingTop, style.paddingRight, style.paddingBottom, style.paddingLeft)
    .map(value => nonnegative(length(value, relativeTo.width, view)));
  const borders = sides(borderWidth ?? '', style.borderTopWidth, style.borderRightWidth, style.borderBottomWidth, style.borderLeftWidth)
    .map(value => borderStyle && borderStyle !== 'none' && borderStyle !== 'hidden' ? nonnegative(length(value, 0, view)) : 0);
  const background = style.backgroundColor || style.background;
  const gap = style.gap.trim().split(/\s+/);
  return {
    style, visibility, pointerEvents, text, font, lineHeight, padding, borders,
    background: parseColor(background)?.[3] ? background : null,
    borderColor: parseColor(borderColor)?.[3] ? borderColor : null,
    rowGap: nonnegative(length(style.rowGap || gap[0], relativeTo.height, view)),
    columnGap: nonnegative(length(style.columnGap || gap[1] || gap[0], relativeTo.width, view)),
  };
}

function axis(start, end, size, basis, inset, view, borderBox) {
  const before = length(start, basis, view);
  const after = length(end, basis, view);
  const specified = length(size, basis, view);
  const extent = specified === null
    ? before !== null && after !== null ? nonnegative(basis - before - after - inset) : null
    : nonnegative(specified - (borderBox ? inset : 0));
  return { extent, offset: outer => before ?? (after === null ? 0 : basis - after - outer) };
}

function spacing(mode, free, count) {
  if (mode === 'center') return [free / 2, 0];
  if (mode === 'end' || mode === 'flex-end') return [free, 0];
  free = Math.max(0, free);
  if (mode === 'space-between' && count > 1) return [0, free / (count - 1)];
  if (mode === 'space-around' && count) return [free / (count * 2), free / count];
  if (mode === 'space-evenly') return [free / (count + 1), free / (count + 1)];
  return [0, 0];
}

function alignment(self, items) {
  return self && self !== 'auto' ? self : items || 'normal';
}

export function layoutOverlay(document) {
  const view = viewport(document);
  const boxes = new Map();
  const canvases = new Set();
  const paintOrder = [];
  const layers = [];
  const initial = { text: INITIAL_TEXT, visibility: 'visible', pointerEvents: 'auto' };
  const skip = element => SKIP.has(element.localName) || element.hidden || element.style.display === 'none';
  function rememberCanvas(element, parent) {
    const { visibility, pointerEvents } = element.style;
    if ((visibility || parent.visibility) === 'visible' && (pointerEvents || parent.pointerEvents) !== 'none') canvases.add(element);
  }
  const textBox = (node, style) => {
    const text = node.data.replace(/[\t\n\r\f ]+/g, ' ').trim();
    if (!text) return null;
    const width = document[OVERLAY_MEASURE]?.(style.font, text) ?? text.length * style.text.fontSize * 0.6;
    return { text, rect: rect(0, 0, width, style.lineHeight) };
  };

  function size(element, parentStyle, basis, fill = {}) {
    const computedStyle = computed(element, parentStyle, basis, view);
    const { style, padding, borders } = computedStyle;
    const [top, right, bottom, left] = padding.map((value, i) => value + borders[i]);
    const horizontal = left + right, vertical = top + bottom;
    const [t, r, b, l] = sides(style.inset, style.top, style.right, style.bottom, style.left);
    const borderBox = style.boxSizing === 'border-box';
    const outOfFlow = positioned(style);
    const x = axis(outOfFlow ? l : null, outOfFlow ? r : null, style.width, basis.width, horizontal, view, borderBox);
    const y = axis(outOfFlow ? t : null, outOfFlow ? b : null, style.height, basis.height, vertical, view, borderBox);
    const shiftX = relative(style) ? length(l, basis.width, view) ?? -(length(r, basis.width, view) ?? 0) : 0;
    const shiftY = relative(style) ? length(t, basis.height, view) ?? -(length(b, basis.height, view) ?? 0) : 0;
    const width = x.extent ?? (fill.width ? nonnegative(basis.width - horizontal) : null);
    const height = y.extent ?? (fill.height ? nonnegative(basis.height - vertical) : null);
    const available = rect(0, 0, width ?? nonnegative(basis.width - horizontal), height ?? 0);
    const isFlex = flex(style);
    const column = !isFlex || style.flexDirection.startsWith('column');
    const main = column ? 'height' : 'width', cross = column ? 'width' : 'height';
    const gap = isFlex ? computedStyle[column ? 'rowGap' : 'columnGap'] : 0;
    const children = [], floating = [];
    for (const child of element.childNodes) {
      if (child.nodeType === 3) {
        const run = textBox(child, computedStyle);
        if (run) children.push(run);
      } else if (child.nodeType === 1 && !skip(child)) {
        if (positioned(child.style)) floating.push(child);
        else if (viewportCanvas(child)) rememberCanvas(child, computedStyle);
        else {
          const align = alignment(child.style.alignSelf, style.alignItems);
          const stretch = align === 'normal' || align === 'stretch';
          children.push(size(child, computedStyle, available, {
            width: width !== null && (!isFlex || (column && stretch)),
            height: height !== null && isFlex && !column && stretch,
          }));
        }
      }
    }
    const occupied = children.reduce((total, child) => total + child.rect[main], gap * Math.max(0, children.length - 1));
    const widest = children.reduce((max, child) => Math.max(max, child.rect[cross]), 0);
    const contentWidth = width ?? (column ? widest : occupied);
    const contentHeight = height ?? (column ? occupied : widest);
    const content = rect(left, top, contentWidth, contentHeight);
    const [start, between] = spacing(style.justifyContent, content[main] - occupied, children.length);
    const reversed = isFlex && style.flexDirection.endsWith('-reverse');
    let cursor = reversed ? content[main] - start : isFlex ? start : 0;
    for (const child of children) {
      if (reversed) cursor -= child.rect[main];
      const align = alignment(child.computed?.style.alignSelf, style.alignItems);
      const [offset] = isFlex ? spacing(align, content[cross] - child.rect[cross], 1) : [0];
      child.rect.x = left + (column ? offset : cursor);
      child.rect.y = top + (column ? cursor : offset);
      cursor += reversed ? -gap - between : child.rect[main] + gap + between;
    }
    const outerWidth = contentWidth + horizontal, outerHeight = contentHeight + vertical;
    return { element, computed: computedStyle, rect: rect(x.offset(outerWidth), y.offset(outerHeight), outerWidth, outerHeight),
      children, floating, shiftX, shiftY, containing: rect(borders[3], borders[0], outerWidth - borders[1] - borders[3], outerHeight - borders[0] - borders[2]) };
  }

  function place(box, origin, containing, layer, flexItem = false) {
    box.rect.x += origin.x + box.shiftX;
    box.rect.y += origin.y + box.shiftY;
    boxes.set(box.element, box.rect);
    const style = box.computed.style;
    const numbered = (positioned(style) || relative(style) || flexItem) && /^[-+]?\d+$/.test(style.zIndex);
    const context = numbered || style.position === 'fixed' ? [] : null;
    layer.push({ box, z: numbered ? Number(style.zIndex) : 0, context });
    if (context) layer = context;
    if (positioned(style) || relative(style)) {
      const { x, y, width, height } = box.containing;
      containing = rect(box.rect.x + x, box.rect.y + y, width, height);
    }
    const children = box.children.map(child => ({ child, origin: box.rect }));
    for (const child of box.floating) {
      const basis = child.style.position === 'fixed' ? view : containing;
      children.push({ child: size(child, box.computed, basis), origin: basis });
    }
    for (const { child, origin } of children) {
      if (child.element) place(child, origin, containing, layer, flex(style) && !positioned(child.computed.style));
      else {
        child.rect.x += origin.x;
        child.rect.y += origin.y;
        layer.push({ box: { ...child, computed: box.computed }, z: 0 });
      }
    }
  }

  function flatten(layer) {
    layer.sort((a, b) => a.z - b.z);
    for (const { box, context } of layer) {
      paintOrder.push(box);
      if (context) flatten(context);
    }
  }

  function discover(element, parent, y) {
    if (!element || skip(element)) return 0;
    if (viewportCanvas(element)) {
      rememberCanvas(element, parent);
      return 0;
    }
    const style = element.style;
    const floating = positioned(style);
    if (floating || relative(style) || flex(style)) {
      const box = size(element, parent, view, { width: !floating && style.display !== 'inline-flex' });
      place(box, floating ? view : rect(view.x, y, view.width, view.height), view, layers);
      return floating ? 0 : box.rect.height;
    }
    const inherited = computed(element, parent, view, view);
    if (element.localName === 'canvas') rememberCanvas(element, parent);
    let height = 0;
    for (const child of element.children) height += discover(child, inherited, y + height);
    return height;
  }
  discover(document.documentElement, initial, view.y);
  flatten(layers);
  return { boxes, paintOrder, canvases };
}

export function overlayHit(document, x, y) {
  const view = viewport(document);
  if (!(x >= 0 && x < view.width && y >= 0 && y < view.height)) return null;
  const { paintOrder, canvases } = layoutOverlay(document);
  for (let i = paintOrder.length - 1; i >= 0; i--) {
    const { element, computed, rect } = paintOrder[i];
    if (element && computed.pointerEvents !== 'none' && computed.visibility === 'visible'
        && x >= rect.x && y >= rect.y && x < rect.x + rect.width && y < rect.y + rect.height) return element;
  }
  return canvases.size ? document.querySelectorAll('canvas').findLast(canvas => canvases.has(canvas)) ?? null : null;
}
