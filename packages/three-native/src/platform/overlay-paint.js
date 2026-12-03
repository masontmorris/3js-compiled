import { layoutOverlay, OVERLAY_MEASURE, viewport } from './overlay-layout.js';
import { createStyleResolver } from './dom.js';

const MAX_DIMENSION = 8192;

export function createOverlayPainter(document, submit) {
  let canvas, context;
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

  return () => {
    const view = viewport(document);
    if (!(view.width > 0 && view.height > 0)) return;
    const styleFor = createStyleResolver(document);
    const { paintOrder } = layoutOverlay(document, styleFor);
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
    const visible = paintOrder.filter(({ element, parent, text, computed, rect }) => computed.visibility === 'visible'
      && !isTransparent(element ?? parent)
      && (text || computed.background || (computed.borderColor && computed.borders.some(Boolean)))
      && rect.width > 0 && rect.height > 0 && rect.x < view.width && rect.y < view.height
      && rect.x + rect.width > 0 && rect.y + rect.height > 0);
    if (!visible.length) return;

    const scale = Math.min(document.defaultView.devicePixelRatio || 1, MAX_DIMENSION / Math.max(view.width, view.height));
    const width = Math.max(1, Math.round(view.width * scale)), height = Math.max(1, Math.round(view.height * scale));
    const ctx = drawingContext();
    if (canvas.width !== width) canvas.width = width;
    if (canvas.height !== height) canvas.height = height;
    ctx.reset();
    ctx.scale(width / view.width, height / view.height);
    for (const { text, computed, rect: { x, y, width, height } } of visible) {
      if (text) {
        ctx.fillStyle = computed.text.color;
        ctx.font = computed.font;
        ctx.textBaseline = 'middle';
        ctx.fillText(text, x, y + height / 2);
        continue;
      }
      if (computed.background) {
        ctx.fillStyle = computed.background;
        ctx.fillRect(x, y, width, height);
      }
      const [top, right, bottom, left] = computed.borders;
      if (computed.borderColor && (top || right || bottom || left)) {
        ctx.fillStyle = computed.borderColor;
        ctx.fillRect(x, y, width, top);
        ctx.fillRect(x, y + height - bottom, width, bottom);
        ctx.fillRect(x, y + top, left, height - top - bottom);
        ctx.fillRect(x + width - right, y + top, right, height - top - bottom);
      }
    }
    submit(width, height, ctx.premultipliedPixels().data);
  };
}
