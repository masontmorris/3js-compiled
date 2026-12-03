export const VOID = new Set(['area', 'base', 'br', 'col', 'embed', 'hr', 'img', 'input', 'link', 'meta', 'param', 'source', 'track', 'wbr']);
const HEAD = new Set(['base', 'link', 'meta', 'noscript', 'script', 'style', 'template', 'title']);
const BLOCK_STARTS = 'address article aside blockquote details dialog div dl fieldset figcaption figure footer form h1 h2 h3 h4 h5 h6 header hgroup hr main menu nav ol p pre search section table ul'.split(' ');
const IMPLIED_END = new Map([
  ...BLOCK_STARTS.map(name => [name, ['p']]),
  ['li', ['p', 'li']], ['dt', ['p', 'dt', 'dd']], ['dd', ['p', 'dt', 'dd']],
  ['option', ['option']], ['optgroup', ['option', 'optgroup']],
  ['tr', ['td', 'th', 'tr']], ['td', ['td', 'th']], ['th', ['td', 'th']],
]);
const END_SCOPE = new Set(['html', 'head', 'body', 'template', 'button', 'ul', 'ol', 'menu', 'dl', 'table', 'tbody', 'thead', 'tfoot', 'select']);

const entities = new Map([['amp', '&'], ['lt', '<'], ['gt', '>'], ['quot', '"'], ['apos', "'"], ['nbsp', '\u00a0']]);
function decode(text) {
  return text.replace(/&(#x[\da-f]+|#\d+|[a-z]+);/gi, (entity, name) => {
    if (!name.startsWith('#')) return entities.get(name) ?? entity;
    const point = /^#x/i.test(name) ? parseInt(name.slice(2), 16) : Number(name.slice(1));
    return point > 0 && point <= 0x10ffff && !(point >= 0xd800 && point <= 0xdfff) ? String.fromCodePoint(point) : '\ufffd';
  });
}

export function parseMarkup(document, source, fullDocument = false) {
  const root = fullDocument ? document.createElement('html') : document.createDocumentFragment();
  const head = fullDocument ? document.createElement('head') : null;
  const body = fullDocument ? document.createElement('body') : null;
  if (fullDocument) root.append(head, body);
  let beforeBody = fullDocument;
  const stack = [root];
  const insertInto = node => node.localName === 'template' ? node.content : node;
  function parentFor(name) {
    if (!fullDocument) return insertInto(stack.at(-1));
    if (stack.at(-1) === head && !HEAD.has(name)) stack.pop();
    if (stack.length > 1) return insertInto(stack.at(-1));
    if (beforeBody && HEAD.has(name)) return head;
    beforeBody = false;
    return body;
  }
  const tokens = /<!--[\s\S]*?(?:-->|$)|<!doctype\b[^>]*>|<\/?[a-z][\w-]*(?:[^<>'"]|"[^"]*"|'[^']*')*>|[^<]+|</gi;
  for (let match; (match = tokens.exec(source));) {
    const [token] = match;
    if (token.startsWith('<!')) continue;
    const tag = /^<(\/?)([a-z][\w-]*)/i.exec(token);
    if (!tag) {
      if (beforeBody && /^\s*$/.test(token)) {
        if (stack.length > 1) insertInto(stack.at(-1)).appendChild(document.createTextNode(token));
      } else parentFor('').appendChild(document.createTextNode(decode(token)));
      continue;
    }
    const name = tag[2].toLowerCase();
    const template = stack.findLastIndex(node => node.localName === 'template');
    if (template > 0 && (name === 'html' || name === 'head' || name === 'body')) continue;
    if (tag[1]) {
      const index = stack.findLastIndex(node => node.localName === name);
      if (index > 0 && index >= template) stack.length = index;
      if (fullDocument && name === 'head') beforeBody = false;
      continue;
    }
    const wrapper = fullDocument && (name === 'html' ? root : name === 'head' ? head : name === 'body' ? body : null);
    const element = wrapper || document.createElement(name);
    const attributes = /([^\s"'=<>\/]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>\x60]+)))?/g;
    for (const [, key, double, single, bare] of token.slice(tag[0].length, -1).matchAll(attributes)) {
      if (!element.hasAttribute(key)) element.setAttribute(key, decode(double ?? single ?? bare ?? ''));
    }
    if (wrapper) {
      if (wrapper === head && beforeBody) stack.splice(1, stack.length, head);
      if (wrapper === body) {
        beforeBody = false;
        stack.splice(1, stack.length, body);
      }
      continue;
    }
    const implied = IMPLIED_END.get(name);
    if (implied) {
      for (let i = stack.length - 1; i > 0; i--) {
        const open = stack[i].localName;
        if (END_SCOPE.has(open) || (open === 'tr' && name !== 'tr')) break;
        if (implied.includes(open)) stack.length = i;
      }
    }
    parentFor(name).appendChild(element);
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
  return root;
}

export function applyDocumentMarkup(document, source) {
  const html = parseMarkup(document, source, true);
  document.replaceChildren(html);
  document.title = (document.head.querySelector('title')?.textContent ?? '').trim().replace(/[\t\n\f\r ]+/g, ' ');
}
