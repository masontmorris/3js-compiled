import { fontState, parseColor } from './canvas2d.js';
import { cssImageURL, splitCssList } from './css-values.js';
import { hasScrollOffset, overlayScrollLayout, scrollAxes } from './overlay-scroll.js';
import { overlayRevision, overlayStyleResolver } from './dom.js';

export const OVERLAY_MEASURE = Symbol('overlayMeasure');
const SKIP = new Set(['head', 'link', 'meta', 'script', 'style', 'template', 'title']);
const INITIAL_TEXT = { fontSize: 16, fontFamily: 'sans-serif', fontStyle: 'normal', fontWeight: 'normal', color: 'black' };
const rect = (x, y, width, height) => ({ x, y, width, height });
const positioned = style => style.position === 'absolute' || style.position === 'fixed';
const relative = style => style.position === 'relative';
const flex = style => style.display === 'flex' || style.display === 'inline-flex';
const grid = style => style.display === 'grid' || style.display === 'inline-grid';
const viewportCanvas = (element, style) => element.localName === 'canvas' && !positioned(style) && !style.width && !style.height;
const nonnegative = value => Math.max(0, value ?? 0);

export function viewport(document) {
  return rect(0, 0, document.defaultView?.innerWidth ?? 0, document.defaultView?.innerHeight ?? 0);
}

export function length(value, basis, view) {
  value = value?.trim() ?? '';
  const scaled = /^calc\((.*)\)$/is.exec(value);
  if (scaled) {
    const parts = splitCssList(scaled[1], /\*/);
    if (parts.length === 1) return length(parts[0], basis, view);
    if (parts.length !== 2) return null;
    const scalar = /^-?\d*\.?\d+$/;
    if (scalar.test(parts[0])) parts.reverse();
    if (!scalar.test(parts[1])) return null;
    const extent = length(parts[0], basis, view);
    return extent === null ? null : extent * Number(parts[1]);
  }
  const expression = /^(min|max|clamp)\((.*)\)$/is.exec(value);
  if (expression) {
    const values = splitCssList(expression[2], /,/).map(part => length(part, basis, view));
    if (!values.length || values.includes(null)) return null;
    switch (expression[1].toLowerCase()) {
      case 'min': return Math.min(...values);
      case 'max': return Math.max(...values);
      case 'clamp': return values.length === 3 ? Math.max(values[0], Math.min(values[1], values[2])) : null;
    }
  }
  const match = /^(-?\d*\.?\d+)(px|%|vw|vh|vmin|vmax)?$/.exec(value);
  if (!match) return null;
  const number = Number(match[1]);
  if (!Number.isFinite(number)) return null;
  switch (match[2]) {
    case 'px': return number;
    case '%': return number * basis / 100;
    case 'vw': return number * view.width / 100;
    case 'vh': return number * view.height / 100;
    case 'vmin': return number * Math.min(view.width, view.height) / 100;
    case 'vmax': return number * Math.max(view.width, view.height) / 100;
    default: return number === 0 ? 0 : null;
  }
}

function tracks(value, width, gap, view) {
  const sizes = [];
  for (const track of splitCssList(value, /\s/)) {
    const repeat = /^repeat\(\s*(\d+)\s*,\s*(.+)\)$/s.exec(track);
    const count = repeat ? Number(repeat[1]) : 1;
    const parts = splitCssList(repeat?.[2] ?? track, /\s/);
    if (!count || !parts.length || sizes.length + count * parts.length > 1000) return [];
    const group = [];
    for (const part of parts) {
      const fr = /^(\d*\.?\d+)fr$/.exec(part) ?? /^minmax\(\s*0(?:px)?\s*,\s*(\d*\.?\d+)fr\s*\)$/.exec(part);
      const fixed = length(part, width, view);
      if (!fr && (fixed === null || fixed < 0)) return [];
      group.push({ fixed: fixed ?? 0, fr: Number(fr?.[1] ?? 0) });
    }
    for (let i = 0; i < count; i++) sizes.push(...group);
  }
  const fixed = sizes.reduce((sum, size) => sum + size.fixed, 0);
  const fractions = sizes.reduce((sum, size) => sum + size.fr, 0);
  const unit = Math.max(0, width - fixed - gap * Math.max(0, sizes.length - 1)) / Math.max(1, fractions);
  return sizes.map(size => size.fixed + size.fr * unit);
}

function aspectRatio(value) {
  const match = /^(?:auto\s+)?(\d*\.?\d+)(?:\s*\/\s*(\d*\.?\d+))?$/.exec(value);
  if (!match) return 0;
  const ratio = Number(match[1]) / Number(match[2] ?? 1);
  return Number.isFinite(ratio) && ratio > 0 ? ratio : 0;
}

// What one element's layout reads from its style. It depends on the style and the viewport alone, so it is parsed
// once per style object, except for a percentage padding or gap, which resolves against the size of its box.
const computedCache = new WeakMap();
const PADDING = ['paddingTop', 'paddingRight', 'paddingBottom', 'paddingLeft'];
function computed(style, relativeTo, view) {
  let cached = computedCache.get(style);
  if (!cached || cached.view.width !== view.width || cached.view.height !== view.height) {
    const visibility = style.visibility || 'visible';
    const pointerEvents = style.pointerEvents || 'auto';
    const text = {
      fontSize: length(style.fontSize, INITIAL_TEXT.fontSize, view) ?? INITIAL_TEXT.fontSize,
      fontFamily: style.fontFamily || INITIAL_TEXT.fontFamily,
      fontStyle: style.fontStyle || INITIAL_TEXT.fontStyle,
      fontWeight: style.fontWeight || INITIAL_TEXT.fontWeight,
      color: parseColor(style.color) && style.color !== 'currentcolor' ? style.color : INITIAL_TEXT.color,
    };
    const fontStyle = /^oblique\s/i.test(text.fontStyle) ? 'oblique' : text.fontStyle;
    const font = `${fontStyle} ${text.fontWeight} ${text.fontSize}px ${text.fontFamily}`;
    const lineHeight = /^\d*\.?\d+$/.test(style.lineHeight) ? Number(style.lineHeight) * text.fontSize
      : length(style.lineHeight, text.fontSize, view) ?? text.fontSize * 1.2;
    const borderStyle = style.borderStyle.toLowerCase();
    const color = value => value.toLowerCase() === 'currentcolor' ? text.color : value;
    const borderColor = color(style.borderColor) || text.color;
    const borders = [style.borderTopWidth, style.borderRightWidth, style.borderBottomWidth, style.borderLeftWidth]
      .map(value => borderStyle && borderStyle !== 'none' && borderStyle !== 'hidden' ? nonnegative(length(value, 0, view)) : 0);
    const background = color(style.backgroundColor);
    const sources = [PADDING.map(name => style[name]), style.rowGap, style.columnGap];
    cached = {
      view, sources, style, visibility, pointerEvents, text, font, lineHeight, borders,
      percentages: sources.flat().some(value => value.includes('%')),
      background: parseColor(background)?.[3] ? background : null,
      backgroundImage: cssImageURL(style.backgroundImage),
      borderColor: parseColor(borderColor)?.[3] ? borderColor : null,
    };
    if (!cached.percentages) Object.assign(cached, insets(sources, 0, 0, view));
    computedCache.set(style, cached);
  }
  return cached.percentages ? { ...cached, ...insets(cached.sources, relativeTo.width, relativeTo.height, view) } : cached;
}

// Padding and gaps against the width of a box's basis, except the row gap, against its height.
function insets([padding, rowGap, columnGap], width, height, view) {
  return {
    padding: padding.map(value => nonnegative(length(value, width, view))),
    rowGap: nonnegative(length(rowGap, height, view)),
    columnGap: nonnegative(length(columnGap, width, view)),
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

export function layoutOverlay(document, styleFor, measureText = document[OVERLAY_MEASURE]) {
  const view = viewport(document);
  const boxes = new Map();
  const canvases = new Set();
  const paintOrder = [];
  const layers = [];
  let hasScrollports = false;
  const skip = element => SKIP.has(element.localName) || element.hidden || styleFor(element).display === 'none';
  function rememberCanvas(element, style) {
    if ((!style.visibility || style.visibility === 'visible') && style.pointerEvents !== 'none') canvases.add(element);
  }
  const textBox = (node, style) => {
    const text = node.data.replace(/[\t\n\r\f ]+/g, ' ').trim();
    if (!text) return null;
    const width = measureText?.(style.font, text) ?? text.length * style.text.fontSize * 0.6;
    return { text, rect: rect(0, 0, width, style.lineHeight) };
  };

  function size(element, basis, fill = {}) {
    const computedStyle = computed(styleFor(element), basis, view);
    const { style, padding, borders } = computedStyle;
    const [top, right, bottom, left] = padding.map((value, i) => value + borders[i]);
    const horizontal = left + right, vertical = top + bottom;
    const { top: t, right: r, bottom: b, left: l } = style;
    const borderBox = style.boxSizing === 'border-box';
    const outOfFlow = positioned(style);
    const x = axis(outOfFlow ? l : null, outOfFlow ? r : null, style.width, basis.width, horizontal, view, borderBox);
    const y = axis(outOfFlow ? t : null, outOfFlow ? b : null, style.height, basis.height, vertical, view, borderBox);
    const shiftX = relative(style) ? length(l, basis.width, view) ?? -(length(r, basis.width, view) ?? 0) : 0;
    const shiftY = relative(style) ? length(t, basis.height, view) ?? -(length(b, basis.height, view) ?? 0) : 0;
    const image = element.localName === 'img';
    const attributeSize = name => /^\d+$/.test(element.getAttribute(name)?.trim()) ? Number(element.getAttribute(name)) : null;
    let width = x.extent ?? (image ? attributeSize('width') : fill.width ? nonnegative(basis.width - horizontal) : null);
    let height = y.extent ?? (image ? attributeSize('height') : fill.height ? nonnegative(basis.height - vertical) : null);
    const intrinsicRatio = image && element.naturalWidth > 0 && element.naturalHeight > 0
      ? element.naturalWidth / element.naturalHeight : null;
    const specifiedRatio = aspectRatio(style.aspectRatio);
    const ratio = specifiedRatio || intrinsicRatio;
    if (ratio) {
      const extraWidth = borderBox && specifiedRatio ? horizontal : 0, extraHeight = borderBox && specifiedRatio ? vertical : 0;
      if (width !== null && height === null) height = nonnegative((width + extraWidth) / ratio - extraHeight);
      else if (height !== null && width === null) width = nonnegative((height + extraHeight) * ratio - extraWidth);
    }
    if (image) {
      width ??= element.naturalWidth || 0;
      height ??= element.naturalHeight || 0;
    }
    const available = rect(0, 0, width ?? nonnegative(basis.width - horizontal), height ?? 0);
    const maxHeight = style.maxHeight && (style.overflow || style.overflowX || style.overflowY) && scrollAxes(style).y
      ? length(style.maxHeight, basis.height, view) : null;
    const isFlex = flex(style);
    const columns = grid(style) ? tracks(style.gridTemplateColumns, available.width, computedStyle.columnGap, view) : [];
    const column = !isFlex || style.flexDirection.startsWith('column');
    const main = column ? 'height' : 'width', cross = column ? 'width' : 'height';
    const gap = isFlex ? computedStyle[column ? 'rowGap' : 'columnGap'] : 0;
    const children = [], floating = [];
    for (const child of element.childNodes) {
      if (child.nodeType === 3) {
        const run = textBox(child, computedStyle);
        if (run) children.push(run);
      } else if (child.nodeType === 1 && !skip(child)) {
        const childStyle = styleFor(child);
        if (positioned(childStyle)) floating.push(child);
        else if (viewportCanvas(child, childStyle)) rememberCanvas(child, childStyle);
        else {
          if (columns.length) {
            const track = columns[children.length % columns.length];
            children.push(size(child, rect(0, 0, track, available.height), { width: true }));
            continue;
          }
          const align = alignment(childStyle.alignSelf, style.alignItems);
          const stretch = align === 'normal' || align === 'stretch';
          children.push(size(child, available, {
            width: width !== null && (!isFlex || (column && stretch)),
            height: height !== null && isFlex && !column && stretch,
          }));
        }
      }
    }
    if (columns.length) {
      let cy = top, cx = left, rowHeight = 0;
      for (const [i, child] of children.entries()) {
        const index = i % columns.length;
        if (i > 0 && index === 0) {
          cy += rowHeight + computedStyle.rowGap;
          cx = left;
          rowHeight = 0;
        }
        child.rect.x = cx;
        child.rect.y = cy;
        cx += columns[index] + computedStyle.columnGap;
        rowHeight = Math.max(rowHeight, child.rect.height);
      }
      const contentWidth = width ?? columns.reduce((sum, track) => sum + track, computedStyle.columnGap * (columns.length - 1));
      const contentHeight = height ?? cy - top + rowHeight;
      return box(contentWidth, contentHeight);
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
      const mode = isFlex ? align : child.text ? style.textAlign === 'right' ? 'end' : style.textAlign : '';
      const [offset] = spacing(mode, content[cross] - child.rect[cross], 1);
      child.rect.x = left + (column ? offset : cursor);
      child.rect.y = top + (column ? cursor : offset);
      cursor += reversed ? -gap - between : child.rect[main] + gap + between;
    }
    return box(contentWidth, contentHeight);

    function box(contentWidth, contentHeight) {
      if (maxHeight !== null) contentHeight = Math.min(contentHeight, nonnegative(maxHeight - (borderBox ? vertical : 0)));
      const outerWidth = contentWidth + horizontal, outerHeight = contentHeight + vertical;
      return { element, computed: computedStyle, rect: rect(x.offset(outerWidth), y.offset(outerHeight), outerWidth, outerHeight),
        children, floating, shiftX, shiftY, containing: rect(borders[3], borders[0], outerWidth - borders[1] - borders[3], outerHeight - borders[0] - borders[2]) };
    }
  }

  function place(box, origin, containing, layer, flexItem = false) {
    box.rect.x += origin.x + box.shiftX;
    box.rect.y += origin.y + box.shiftY;
    boxes.set(box.element, box.rect);
    const style = box.computed.style;
    if (!hasScrollports && (style.overflow || style.overflowX || style.overflowY)) {
      const { x, y } = scrollAxes(style);
      hasScrollports = x || y;
    }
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
      const basis = styleFor(child).position === 'fixed' ? view : containing;
      children.push({ child: size(child, basis), origin: basis });
    }
    for (const { child, origin } of children) {
      if (child.element) place(child, origin, containing, layer, flex(style) && !positioned(child.computed.style));
      else {
        child.rect.x += origin.x;
        child.rect.y += origin.y;
        layer.push({ box: { ...child, parent: box.element, computed: box.computed }, z: 0 });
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

  function discover(element, y) {
    if (!element || skip(element)) return 0;
    const style = styleFor(element);
    if (viewportCanvas(element, style)) {
      rememberCanvas(element, style);
      return 0;
    }
    const floating = positioned(style);
    let boxed = floating || relative(style) || flex(style) || grid(style)
      || element.localName === 'img' || cssImageURL(style.backgroundImage);
    if (!boxed && element !== document.documentElement && element !== document.body
        && (style.overflow || style.overflowX || style.overflowY)) {
      const { x, y } = scrollAxes(style);
      boxed = x || y;
    }
    if (boxed) {
      const box = size(element, view, { width: !floating && style.display !== 'inline-flex' && style.display !== 'inline-grid' });
      place(box, floating ? view : rect(view.x, y, view.width, view.height), view, layers);
      return floating ? 0 : box.rect.height;
    }
    if (element.localName === 'canvas') rememberCanvas(element, style);
    let height = 0;
    for (const child of element.children) height += discover(child, y + height);
    return height;
  }
  discover(document.documentElement, view.y);
  flatten(layers);
  const scrollports = hasScrollports || hasScrollOffset(document.documentElement)
    ? overlayScrollLayout(document, view, paintOrder, styleFor) : null;
  return { boxes, paintOrder, canvases, scrollports };
}

// The document's layout, computed once for each state of the DOM, the viewport and the fonts, and shared by
// rectangle reads, scroll reads, hit testing and the overlay painter. A layout without scroll ports gets them
// when a read first asks for them, which moves no box.
const layouts = new WeakMap();
export function overlayLayout(document, scroll = false) {
  const view = viewport(document);
  const revision = overlayRevision(document), ratio = document.defaultView?.devicePixelRatio;
  const fonts = fontState(document.fonts);
  let entry = layouts.get(document);
  if (!entry || entry.revision !== revision || entry.width !== view.width || entry.height !== view.height
      || entry.ratio !== ratio || entry.fonts !== fonts) {
    const layout = layoutOverlay(document, overlayStyleResolver(document));
    entry = { revision, width: view.width, height: view.height, ratio, fonts, layout };
    layouts.set(document, entry);
  }
  const { layout } = entry;
  if (scroll && !layout.scrollports) {
    layout.scrollports = overlayScrollLayout(document, view, layout.paintOrder, overlayStyleResolver(document));
  }
  return layout;
}

export function overlayHit(document, x, y) {
  const view = viewport(document);
  if (!(x >= 0 && x < view.width && y >= 0 && y < view.height)) return null;
  const { paintOrder, canvases } = overlayLayout(document);
  for (let i = paintOrder.length - 1; i >= 0; i--) {
    const { element, computed, rect, clip } = paintOrder[i];
    if (element && computed.pointerEvents !== 'none' && computed.visibility === 'visible'
        && (!clip || (x >= clip.left && x < clip.right && y >= clip.top && y < clip.bottom))
        && x >= rect.x && y >= rect.y && x < rect.x + rect.width && y < rect.y + rect.height) return element;
  }
  return canvases.size ? document.querySelectorAll('canvas').findLast(canvas => canvases.has(canvas)) ?? null : null;
}
