import { layoutOverlay, length, OVERLAY_MEASURE, viewport } from './overlay-layout.js';
import { declarationBase, invalidateOverlay, overlayRevision, overlayStyleResolver } from './dom.js';
import { DRAW_IMAGE_PATTERN, OVERLAY_TEXT_WIDTH } from './canvas2d.js';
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

export function createOverlayPainter(document, submit, clear = () => {}) {
  let canvas, context;
  let backgrounds = new Map();
  let previous, animated = false, transitionUntil = 0, transitionDuration = 0;
  const textWidths = new Map();
  let measuredFonts = [];
  for (const type of ['load', 'error']) {
    document.addEventListener(type, event => {
      if (event.target?.localName === 'img') invalidateOverlay(event.target);
    }, true);
  }
  function drawingContext() {
    if (!context) {
      canvas = document.createElement('canvas');
      canvas.width = canvas.height = 1;
      context = canvas.getContext('2d');
    }
    return context;
  }

  document[OVERLAY_MEASURE] = (font, text) => {
    const ctx = drawingContext();
    ctx.font = font;
    return ctx.measureText(text).width;
  };
  const measureWidth = (font, text) => drawingContext()[OVERLAY_TEXT_WIDTH](font, text, textWidths);

  return (mark) => {
    const view = viewport(document);
    const ratio = document.defaultView?.devicePixelRatio || 1;
    const fonts = [...document.fonts].map(face => JSON.stringify([face.family, face.style, face.weightRange, face.unicodeRange, face.status, face.faceId]));
    const revision = overlayRevision(document);
    const changed = !previous || previous.revision !== revision || previous.width !== view.width
      || previous.height !== view.height || previous.ratio !== ratio || previous.fonts.length !== fonts.length
      || fonts.some((font, index) => font !== previous.fonts[index]);
    const now = performance.now();
    if (!changed && !animated && now >= transitionUntil) return previous.pending;
    const current = { revision, width: view.width, height: view.height, ratio, fonts };
    if (!(view.width > 0 && view.height > 0)) { clear(); previous = current; return; }
    const styleFor = overlayStyleResolver(document);
    if (measuredFonts.length !== fonts.length || fonts.some((font, index) => font !== measuredFonts[index])) {
      textWidths.clear();
      measuredFonts = fonts;
    }
    const { paintOrder } = layoutOverlay(document, styleFor, false, measureWidth);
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
    if (canvas.width !== width) canvas.width = width;
    if (canvas.height !== height) canvas.height = height;
    ctx.reset();
    ctx.scale(width / view.width, height / view.height);
    for (const { element, text, computed, clip, rect: { x, y, width, height } } of visible) {
      const clipped = clip && (x < clip.left || y < clip.top || x + width > clip.right || y + height > clip.bottom);
      if (clipped) {
        const left = Math.max(0, clip.left), top = Math.max(0, clip.top);
        const right = Math.min(view.width, clip.right), bottom = Math.min(view.height, clip.bottom);
        if (right <= left || bottom <= top || x >= right || y >= bottom || x + width <= left || y + height <= top) continue;
        ctx.save();
        ctx.beginPath();
        ctx.rect(left, top, right - left, bottom - top);
        ctx.clip();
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
        const background = backgroundPixels(computed);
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
      if (clipped) ctx.restore();
    }
    mark?.();
    submit(width, height, ctx.premultipliedPixels().data);
    previous = { ...current, pending };
    return pending;
  };
}
