const positions = new WeakMap();
const origin = { x: 0, y: 0 };
const axes = ['x', 'y'];
const size = { x: 'width', y: 'height' };
const overflow = new Set(['auto', 'scroll', 'hidden', 'overlay']);

export function scrollAxes(style) {
  const [x = 'visible', y = x] = style.overflow.trim().toLowerCase().split(/\s+/).filter(Boolean);
  const horizontal = style.overflowX.toLowerCase() || x, vertical = style.overflowY.toLowerCase() || y;
  const coupled = overflow.has(horizontal) || overflow.has(vertical);
  const scrolls = value => overflow.has(value) || (coupled && (value === 'visible' || value === 'clip'));
  return { x: scrolls(horizontal), y: scrolls(vertical) };
}

export function hasOverlayScroll(document) {
  const offsets = positions.get(document);
  if (!offsets) return false;
  for (const element of offsets.keys()) if (!element.isConnected) offsets.delete(element);
  return offsets.size !== 0;
}

export function setOverlayScroll(element, value) {
  const document = element.ownerDocument;
  let offsets = positions.get(document);
  const previous = offsets?.get(element) ?? origin;
  if (previous.x === value.x && previous.y === value.y) return false;
  if (value.x === 0 && value.y === 0) offsets.delete(element);
  else {
    if (!offsets) positions.set(document, offsets = new Map());
    offsets.set(element, value);
  }
  return true;
}

export function clampOverlayScroll(port, point) {
  return {
    x: Math.max(0, Math.min(port.max.x, point.x)),
    y: Math.max(0, Math.min(port.max.y, point.y)),
  };
}

export function scrollDelta(start, end, near, far, align) {
  const before = start - near, after = end - far;
  if (align === 'start') return before;
  if (align === 'end') return after;
  if (align === 'center') return (before + after) / 2;
  if ((before >= 0 && after <= 0) || (before < 0 && after > 0)) return 0;
  return (before < 0) === (end - start <= far - near) ? before : after;
}

export function overlayScrollLayout(document, view, paintOrder, styleFor) {
  const root = document.documentElement;
  const ports = new Map();
  if (!root) return ports;
  const port = (element, rect, enabled, style) => ({ element, rect, enabled, style, max: { x: 0, y: 0 }, position: origin });
  ports.set(root, port(root, { ...view }, { x: true, y: true }, styleFor(root)));
  for (const { element, rect, computed } of paintOrder) {
    if (!element || element === root) continue;
    const enabled = scrollAxes(computed.style);
    if (!enabled.x && !enabled.y) continue;
    const [top, right, bottom, left] = computed.borders;
    ports.set(element, port(element, {
      x: rect.x + left, y: rect.y + top,
      width: Math.max(0, rect.width - left - right), height: Math.max(0, rect.height - top - bottom),
    }, enabled, computed.style));
  }
  function ancestors(element, first) {
    const chain = [];
    let seekContainingBlock = element && styleFor(element).position === 'absolute';
    for (let node = first; node; node = node.parentElement) {
      const { position } = styleFor(node);
      if (position === 'fixed' || position === 'absolute' || position === 'relative' || node === root) {
        seekContainingBlock = false;
      }
      if (!seekContainingBlock && ports.has(node)) chain.push(ports.get(node));
      if (position === 'fixed') break;
      if (position === 'absolute') seekContainingBlock = true;
    }
    return chain;
  }
  for (const entry of paintOrder) {
    const { element, parent, rect, computed } = entry;
    const first = element ? element.parentElement : parent;
    const chain = element && computed.style.position === 'fixed' ? [] : ancestors(element, first);
    entry.scrollports = chain;
    for (const axis of axes) {
      const container = chain.find(port => port.enabled[axis]);
      if (!container) continue;
      const edge = rect[axis] + rect[size[axis]];
      container.max[axis] = Math.max(container.max[axis], edge - container.rect[axis] - container.rect[size[axis]]);
    }
  }
  const offsets = positions.get(document);
  for (const [element, port] of ports) {
    const point = offsets?.get(element);
    if (!point) continue;
    port.position = clampOverlayScroll(port, point);
    if (port.position.x === 0 && port.position.y === 0) offsets.delete(element);
    else offsets.set(element, port.position);
  }
  function translate(rect, chain, clipping) {
    let clip;
    for (let index = chain.length - 1; index >= 0; index--) {
      const outer = chain[index];
      rect.x -= outer.position.x;
      rect.y -= outer.position.y;
      if (!clipping || outer === ports.get(root)) continue;
      clip ??= { left: -Infinity, top: -Infinity, right: Infinity, bottom: Infinity };
      if (outer.enabled.x) {
        clip.left = Math.max(clip.left, outer.rect.x);
        clip.right = Math.min(clip.right, outer.rect.x + outer.rect.width);
      }
      if (outer.enabled.y) {
        clip.top = Math.max(clip.top, outer.rect.y);
        clip.bottom = Math.min(clip.bottom, outer.rect.y + outer.rect.height);
      }
    }
    return clip;
  }
  for (const entry of paintOrder) {
    const own = ports.get(entry.element);
    if (own && entry.element !== root) translate(own.rect, entry.scrollports, false);
  }
  for (const entry of paintOrder) entry.clip = translate(entry.rect, entry.scrollports, true);
  return ports;
}
