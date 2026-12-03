export const VOID = new Set(['area', 'base', 'br', 'col', 'embed', 'hr', 'img', 'input', 'link', 'meta', 'param', 'source', 'track', 'wbr']);

const entities = new Map([['amp', '&'], ['lt', '<'], ['gt', '>'], ['quot', '"'], ['apos', "'"], ['nbsp', '\u00a0']]);
function decode(text) {
  return text.replace(/&(#x[\da-f]+|#\d+|[a-z]+);/gi, (entity, name) => {
    if (!name.startsWith('#')) return entities.get(name) ?? entity;
    const point = /^#x/i.test(name) ? parseInt(name.slice(2), 16) : Number(name.slice(1));
    return point > 0 && point <= 0x10ffff && !(point >= 0xd800 && point <= 0xdfff) ? String.fromCodePoint(point) : '\ufffd';
  });
}

export function parseMarkup(document, source) {
  const fragment = document.createDocumentFragment();
  const stack = [fragment];
  const tokens = /<!--[\s\S]*?(?:-->|$)|<\/?[a-z][\w-]*(?:[^<>'"]|"[^"]*"|'[^']*')*>|[^<]+|</gi;
  for (let match; (match = tokens.exec(source));) {
    const [token] = match;
    if (token.startsWith('<!--')) continue;
    const tag = /^<(\/?)([a-z][\w-]*)/i.exec(token);
    if (!tag) {
      stack.at(-1).appendChild(document.createTextNode(decode(token)));
      continue;
    }
    const name = tag[2].toLowerCase();
    if (tag[1]) {
      const index = stack.findLastIndex(node => node.localName === name);
      if (index > 0) stack.length = index;
      continue;
    }
    const element = document.createElement(name);
    const attributes = /([^\s"'=<>\/]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>\x60]+)))?/g;
    for (const [, key, double, single, bare] of token.slice(tag[0].length, -1).matchAll(attributes)) {
      if (!element.hasAttribute(key)) element.setAttribute(key, decode(double ?? single ?? bare ?? ''));
    }
    stack.at(-1).appendChild(element);
    if (name === 'script' || name === 'style' || name === 'textarea' || name === 'title') {
      const end = new RegExp(`</${name}\\s*>`, 'gi');
      const start = tokens.lastIndex;
      end.lastIndex = start;
      const close = end.exec(source);
      const raw = source.slice(start, close?.index);
      element.textContent = name === 'textarea' || name === 'title' ? decode(raw) : raw;
      tokens.lastIndex = close ? end.lastIndex : source.length;
    } else if (!VOID.has(name)) {
      stack.push(element);
    }
  }
  return fragment;
}
