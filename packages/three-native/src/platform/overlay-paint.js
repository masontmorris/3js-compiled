import { length, OVERLAY_MEASURE, overlayLayout, viewport } from './overlay-layout.js';
import { declarationBase, invalidateOverlay, overlayRevision, overlayStyleResolver } from './dom.js';
import { CLEAR_DEVICE_RECT, DRAW_IMAGE_PATTERN, OVERLAY_TEXT_WIDTH, REPAINT_RECT, fontState } from './canvas2d.js';
import { decodeURL, PIXELS, resolveContentUrl } from './images.js';
import { splitCssList } from './css-values.js';

const MAX_DIMENSION = 8192;

const inset = ([x, y, width, height], [top, right, bottom, left]) =>
  [x + left, y + top, width - left - right, height - top - bottom];

function imageSize(pixels, width, height, value, view, background) {
  const { width: w, height: h } = pixels;
  if (value === 'cover' || value === 'contain' || value === 'scale-down') {
    const fit = (value === 'cover' ? Math.max : Math.min)(width / w, height / h);
    const scale = value === 'scale-down' ? Math.min(1, fit) : fit;
    return [w * scale, h * scale];
  }
  if (!background) return value === 'none' ? [w, h] : [width, height];
  const [x, y] = splitCssList(value, /\s/);
  const dw = length(x, width, view), dh = length(y, height, view);
  return [dw ?? (dh === null ? w : dh * w / h), dh ?? (dw === null ? h : dw * h / w)];
}

function imagePosition(value, freeWidth, freeHeight, view, background) {
  let [x, y] = splitCssList(value.toLowerCase(), /\s/);
  if (x === 'top' || x === 'bottom' || y === 'left' || y === 'right') [x, y] = [y, x];
  const offset = (part, free) => {
    if (part === 'center') return free / 2;
    if (part === 'right' || part === 'bottom') return free;
    if (part === 'left' || part === 'top') return 0;
    return length(part, free, view) ?? (value || !background ? free / 2 : 0);
  };
  return [offset(x, freeWidth), offset(y, freeHeight)];
}

function drawImage(ctx, pixels, origin, clip, style, view, background = false) {
  const [x, y, width, height] = origin;
  if (!pixels?.width || !pixels.height || pixels.width > 65535 || pixels.height > 65535 || width <= 0 || height <= 0) return;
  const size = background ? style.backgroundSize : style.objectFit;
  const position = background ? style.backgroundPosition : style.objectPosition;
  const [dw, dh] = imageSize(pixels, width, height, size.toLowerCase(), view, background);
  if (!(dw > 0 && dh > 0)) return;
  const [ox, oy] = imagePosition(position, width - dw, height - dh, view, background);
  const dx = x + ox, dy = y + oy;
  const [clipX, clipY, clipW, clipH] = clip;
  const [horizontal, vertical = horizontal] = style.backgroundRepeat.toLowerCase().split(/\s+/);
  const repeatX = background && horizontal !== 'no-repeat' && horizontal !== 'repeat-y';
  const repeatY = background && vertical !== 'no-repeat' && vertical !== 'repeat-x';
  const left = repeatX ? clipX : Math.max(clipX, dx);
  const top = repeatY ? clipY : Math.max(clipY, dy);
  const right = repeatX ? clipX + clipW : Math.min(clipX + clipW, dx + dw);
  const bottom = repeatY ? clipY + clipH : Math.min(clipY + clipH, dy + dh);
  ctx[DRAW_IMAGE_PATTERN](pixels, [dx, dy, dw, dh], [left, top, right - left, bottom - top], [repeatX, repeatY]);
}

// A dirty rectangle absorbs another this many device pixels away, so an item touching both draws once.
const DIRTY_GAP = 8;
const DIRTY_RECTS = 8;
// Dirty area past this share of the surface repaints in full, which moves fewer bytes than its patches would.
const DIRTY_SHARE = 0.4;

const same = (a, b) => !!a && !!b && a.marks.length === b.marks.length && a.marks.every((value, i) => value === b.marks[i]);

// The ink of `text` around where the overlay paints it (its left edge and the middle of its line), in CSS
// pixels: left, top, right, bottom, then the margin the host's rasterizers leave around the outlines. Glyphs
// paint outside their line box, so a text item's box has to cover the ink, not only its rectangle.
function textInk(ctx, font, text, cache) {
  const key = font.length + text.length <= 4096 ? `${font.length}:${font}${text}` : null;
  let metrics = key === null ? undefined : cache.get(key)?.metrics;
  if (!metrics) {
    ctx.font = font;
    ctx.textBaseline = 'middle';
    metrics = ctx.measureText(text);
  }
  const box = value => (Number.isFinite(value) ? value : 0);
  const ascent = box(metrics.fontBoundingBoxAscent);
  const descent = box(metrics.fontBoundingBoxDescent);
  // Layout caches measureText at alphabetic baseline, while overlay paint draws at middle baseline; shift by
  // half the em/font height so the bounds generously cover both baselines without a second host call.
  const pad = 2 + Math.max(ascent, descent) + (ascent + descent) * 0.5;
  return [-box(metrics.actualBoundingBoxLeft), -Math.max(box(metrics.actualBoundingBoxAscent), ascent),
    Math.max(box(metrics.actualBoundingBoxRight), box(metrics.width)), Math.max(box(metrics.actualBoundingBoxDescent), descent), pad];
}

// The disjoint device rectangles, as [x, y, width, height], that cover `boxes`, or null when they cover too
// much of the surface to be worth patching.
export function dirtyRects(boxes, width, height) {
  if (boxes.length > 64) return null;
  const absorb = (rects, box) => {
    let [x0, y0, x1, y1] = box;
    for (let i = rects.length - 1; i >= 0; i--) {
      const other = rects[i];
      if (x0 > other[2] + DIRTY_GAP || x1 < other[0] - DIRTY_GAP || y0 > other[3] + DIRTY_GAP || y1 < other[1] - DIRTY_GAP) continue;
      [x0, y0, x1, y1] = [Math.min(x0, other[0]), Math.min(y0, other[1]), Math.max(x1, other[2]), Math.max(y1, other[3])];
      rects.splice(i, 1);
    }
    rects.push([x0, y0, x1, y1]);
  };
  let rects = [];
  for (const box of boxes) if (box) absorb(rects, box);
  // Too many patches cost more than the pixels they save, so neighbors merge until few remain.
  while (rects.length > DIRTY_RECTS) {
    const merged = [];
    for (let i = 0; i < rects.length; i += 2) {
      const [a, b] = [rects[i], rects[i + 1] ?? rects[i]];
      absorb(merged, [Math.min(a[0], b[0]), Math.min(a[1], b[1]), Math.max(a[2], b[2]), Math.max(a[3], b[3])]);
    }
    rects = merged;
  }
  let area = 0;
  for (const [x0, y0, x1, y1] of rects) area += (x1 - x0) * (y1 - y0);
  return area <= DIRTY_SHARE * width * height ? rects.map(([x0, y0, x1, y1]) => [x0, y0, x1 - x0, y1 - y0]) : null;
}

export function createOverlayPainter(document, submit, clear = () => {}, patch = null) {
  let canvas, context;
  let backgrounds = new Map();
  let previous, animated = false, transitionUntil = 0, transitionDuration = 0;
  const textWidths = new Map();
  let measuredFonts;
  function drawingContext() {
    if (!context) {
      canvas = document.createElement('canvas');
      canvas.width = canvas.height = 1;
      context = canvas.getContext('2d');
    }
    return context;
  }

  // The width of `text` in `font`, for layout through the DOM and for painting. Each font and text measures
  // once until the document's fonts change.
  document[OVERLAY_MEASURE] = (font, text) => {
    const fonts = fontState(document.fonts);
    if (fonts !== measuredFonts) {
      measuredFonts = fonts;
      textWidths.clear();
    }
    return drawingContext()[OVERLAY_TEXT_WIDTH](font, text, textWidths);
  };

  return (mark) => {
    const view = viewport(document);
    const ratio = document.defaultView?.devicePixelRatio || 1;
    const fonts = fontState(document.fonts);
    const revision = overlayRevision(document);
    const changed = !previous || previous.revision !== revision || previous.width !== view.width
      || previous.height !== view.height || previous.ratio !== ratio || previous.fonts !== fonts;
    const now = performance.now();
    if (!changed && !animated && now >= transitionUntil) return previous.pending;
    const current = { revision, width: view.width, height: view.height, ratio, fonts };
    if (!(view.width > 0 && view.height > 0)) { clear(); previous = current; return; }
    const styleFor = overlayStyleResolver(document);
    const { paintOrder } = overlayLayout(document);
    if (changed) {
      let duration = 0;
      animated = false;
      for (const { element, computed: { style } } of paintOrder) {
        if (!element) continue;
        animated ||= [style.animation, style.animationName].some(value => value && value !== 'none');
        const times = [style.transition, style.transitionDuration, style.transitionDelay]
          .flatMap(value => [...(value ?? '').matchAll(/(\d*\.?\d+)(ms|s)\b/g)]);
        duration = Math.max(duration, times.reduce((total, [, time, unit]) => total + Number(time) * (unit === 's' ? 1000 : 1), 0));
      }
      transitionUntil = now + Math.max(duration, transitionDuration);
      transitionDuration = duration;
    }
    const transparent = new Map();
    function isTransparent(element) {
      if (!element) return false;
      if (!transparent.has(element)) {
        const opacity = styleFor(element).opacity;
        transparent.set(element, (/^[+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?%?$/i.test(opacity)
          && Number.parseFloat(opacity) <= 0) || isTransparent(element.parentElement));
      }
      return transparent.get(element);
    }
    const pending = new Set();
    const visible = paintOrder.filter(({ element, parent, text, computed, rect }) => {
      if (computed.visibility !== 'visible' || isTransparent(element ?? parent)) return false;
      const image = element?.localName === 'img' && element;
      if (image?.loaded && !image.complete) pending.add(image.loaded);
      return (text || image?.[PIXELS] || computed.background || computed.backgroundImage
        || (computed.borderColor && computed.borders.some(Boolean)))
        && rect.width > 0 && rect.height > 0 && rect.x < view.width && rect.y < view.height
        && rect.x + rect.width > 0 && rect.y + rect.height > 0;
    });
    const previousBackgrounds = backgrounds;
    backgrounds = new Map();
    if (!visible.length) { clear(); previous = { ...current, pending }; return pending; }
    mark?.();

    function backgroundPixels(computed) {
      if (!computed.backgroundImage) return null;
      let url;
      try {
        url = resolveContentUrl(computed.backgroundImage, declarationBase(computed.style, 'background-image') ?? document.URL).href;
      } catch { return null; }
      let entry = backgrounds.get(url) ?? previousBackgrounds.get(url);
      if (!entry) {
        entry = { pixels: null, pending: null };
        entry.pending = decodeURL(url).then(pixels => { entry.pixels = pixels; }, () => {})
          .then(() => { if (backgrounds.get(url) === entry) invalidateOverlay(document); })
          .finally(() => { entry.pending = null; });
      }
      backgrounds.set(url, entry);
      if (entry.pending) pending.add(entry.pending);
      return entry.pixels;
    }

    const scale = Math.min(ratio, MAX_DIMENSION / Math.max(view.width, view.height));
    const width = Math.max(1, Math.round(view.width * scale)), height = Math.max(1, Math.round(view.height * scale));
    const ctx = drawingContext();
    // The canvas keeps its pixels when its size, fonts, and animation state are unchanged and a patch
    // callback exists, so only what changed repaints. Any other frame starts from a cleared canvas.
    const kept = !!patch && !animated && now >= transitionUntil
      && !!previous?.items && previous.width === view.width && previous.height === view.height
      && previous.fonts === fonts && canvas.width === width && canvas.height === height;
    if (canvas.width !== width) canvas.width = width;
    if (canvas.height !== height) canvas.height = height;
    const scaleX = width / view.width, scaleY = height / view.height;
    // A frame that repaints in full reads no item descriptions. It records them only when the frame before
    // left none, which is what lets the next change be a patch. A full frame that follows a patch records
    // nothing, so the first change after it repaints in full as well.
    const items = kept || !previous?.items ? visible.map(describe) : null;

    // Whether a scrollport's clip leaves any of an item on screen.
    function shows({ rect: { x, y, width, height }, clip }) {
      return !clip || (Math.max(x, clip.left) < Math.min(x + width, clip.right) && Math.max(y, clip.top) < Math.min(y + height, clip.bottom));
    }

    // One paint item with the device rectangle its pixels can reach, or null when a scrollport clips all of it,
    // and the values its pixels depend on. Equal `marks` between frames mean the item's pixels did not move.
    function describe(entry) {
      const { element, text, computed, rect: { x, y, width: w, height: h }, clip } = entry;
      const bounds = ([left, top, right, bottom], margin) => {
        const x0 = Math.max(0, Math.floor(left * scaleX) - margin), y0 = Math.max(0, Math.floor(top * scaleY) - margin);
        const x1 = Math.min(width, Math.ceil(right * scaleX) + margin), y1 = Math.min(height, Math.ceil(bottom * scaleY) + margin);
        return x1 > x0 && y1 > y0 ? [x0, y0, x1, y1] : null;
      };
      // The pixels the item can paint, in CSS pixels, and the margin the host's rasterizers add around glyphs.
      let reach = [x, y, x + w, y + h], margin = 0;
      if (text) {
        const [left, top, right, bottom, spread] = textInk(ctx, computed.font, text, textWidths);
        const middle = y + h / 2;
        reach = [Math.min(x, x + left), Math.min(y, middle + top), Math.max(x + w, x + right), Math.max(y + h, middle + bottom)];
        margin = Math.ceil(spread * scaleX);
      }
      if (clip && shows(entry)) {
        reach = [Math.max(reach[0], clip.left), Math.max(reach[1], clip.top), Math.min(reach[2], clip.right), Math.min(reach[3], clip.bottom)];
      }
      const marks = clip ? [clip.left, clip.top, clip.right, clip.bottom] : [null];
      const box = shows(entry) ? bounds(reach, margin) : null;
      if (text) return { ...entry, box, marks: [text, x, y, w, h, ...marks, computed.text.color, computed.font] };
      const background = backgroundPixels(computed);
      const image = element.localName === 'img' && element[PIXELS];
      const { style, background: color, borderColor, borders, padding } = computed;
      return { ...entry, background, box, marks: [element, x, y, w, h, ...marks, color, borderColor, ...borders, ...padding,
        background, style.backgroundSize, style.backgroundPosition, style.backgroundRepeat, image, style.objectFit, style.objectPosition] };
    }
    // The dirty rectangles: none when every item kept its pixels, null when the canvas repaints in full.
    let rects = null;
    if (kept) {
      const boxes = [];
      const count = Math.max(items.length, previous.items.length);
      for (let i = 0; i < count; i++) {
        if (!same(items[i], previous.items[i])) boxes.push(previous.items[i]?.box, items[i]?.box);
      }
      rects = boxes.length ? dirtyRects(boxes, width, height) : [];
    }

    // Paints one item. `dirty` clips it to the rectangle being repainted when its box reaches past that
    // rectangle, so the pixels outside it, which an earlier frame painted, blend only once.
    function draw(item, dirty) {
      const { element, text, computed, clip, rect: { x, y, width, height } } = item;
      let restores = 0;
      if (clip && (x < clip.left || y < clip.top || x + width > clip.right || y + height > clip.bottom)) {
        const left = Math.max(0, clip.left), top = Math.max(0, clip.top);
        const right = Math.min(view.width, clip.right), bottom = Math.min(view.height, clip.bottom);
        ctx.save();
        ctx.beginPath();
        ctx.rect(left, top, right - left, bottom - top);
        ctx.clip();
        restores++;
      }
      if (dirty) {
        ctx.save();
        ctx.resetTransform();
        ctx.beginPath();
        ctx.rect(...dirty);
        ctx.clip();
        ctx.scale(scaleX, scaleY);
        // The host renders the whole scroll-clipped box and writes back only the rectangle, so a patch
        // leaves the pixels a full repaint would, edges included.
        ctx[REPAINT_RECT](dirty);
        restores++;
      }
      if (text) {
        ctx.fillStyle = computed.text.color;
        ctx.font = computed.font;
        ctx.textBaseline = 'middle';
        ctx.fillText(text, x, y + height / 2);
      } else {
        if (computed.background) {
          ctx.fillStyle = computed.background;
          ctx.fillRect(x, y, width, height);
        }
        const [top, right, bottom, left] = computed.borders;
        const box = [x, y, width, height], paddingBox = inset(box, computed.borders);
        const background = item.background ?? backgroundPixels(computed);
        if (background) drawImage(ctx, background, paddingBox, box, computed.style, view, true);
        if (computed.borderColor && (top || right || bottom || left)) {
          ctx.fillStyle = computed.borderColor;
          ctx.fillRect(x, y, width, top);
          ctx.fillRect(x, y + height - bottom, width, bottom);
          ctx.fillRect(x, y + top, left, height - top - bottom);
          ctx.fillRect(x + width - right, y + top, right, height - top - bottom);
        }
        if (element.localName === 'img' && element[PIXELS]) {
          const contentBox = inset(paddingBox, computed.padding);
          drawImage(ctx, element[PIXELS], contentBox, contentBox, computed.style, view);
        }
      }
      while (restores--) ctx.restore();
    }

    if (rects === null) {
      ctx.reset();
      ctx.scale(scaleX, scaleY);
      for (const item of items ?? visible) if (shows(item)) draw(item);
    } else {
      for (const [dx, dy, dw, dh] of rects) {
        ctx[CLEAR_DEVICE_RECT](dx, dy, dw, dh);
        for (const item of items) {
          const box = item.box;
          if (!box || box[2] <= dx || box[0] >= dx + dw || box[3] <= dy || box[1] >= dy + dh) continue;
          const [x0, y0, x1, y1] = box;
          draw(item, x0 >= dx && y0 >= dy && x1 <= dx + dw && y1 <= dy + dh ? null : [dx, dy, dw, dh]);
        }
      }
    }
    mark?.();
    if (!rects) submit(width, height, ctx.premultipliedPixels().data);
    else if (rects.length) patch(width, height, Uint32Array.from(rects.flat()), ctx.premultipliedPixels().data);
    previous = { ...current, pending, items };
    return pending;
  };
}
