// A lightweight DOM for game code, with a viewport-sized canvas fallback for the game surface.
import { EventTarget, Event, FocusEvent, MouseEvent, trusted, defineHandlers, INPUT, OVERLAY_HIT } from './events.js';
import { DOM_METHODS, EVENT_HANDLERS, CSS_PROPERTIES } from './dom-methods.js';
import { DOMRect } from './geometry.js';
import { platformError } from './errors.js';
import { queueAttribute, queueCharacterData, queueChildList } from './observers.js';
import { CanvasRenderingContext2D, CONTEXT_2D, CONTEXT_GPU, FontFaceSet, RESIZE, encodeCanvasPNG, parseColor, parseFont, webgpuContext } from './canvas2d.js';
import { parseMarkup, VOID } from './dom-markup.js';
import { overlayHit, overlayLayout, viewport } from './overlay-layout.js';
import { clampOverlayScroll, hasScrollOffset, scrollDelta, setOverlayScroll } from './overlay-scroll.js';
import { evaluateMedia } from './media.js';
import { cssDelimiters, cssImageURL, splitCssList } from './css-values.js';

const ATTRIBUTES = Symbol('attributes');
const CHILDREN = Symbol('children');
const STYLE = Symbol('style');
const CLASSES = Symbol('classes');
const DATASET = Symbol('dataset');
const REFLECT_STYLE = Symbol('reflectStyle');
const NAMESPACE = Symbol('namespace');
const PREFIX = Symbol('prefix');
const QUALIFIED = Symbol('qualifiedName');
const WRITE_STYLE = Symbol('writeStyle');
export const ATTRIBUTE_CHANGED = Symbol('attributeChanged');
const RESET_SELECTION = Symbol('resetSelection');
const SELECTED = Symbol('selected');
const smoothScrolls = new WeakMap();
const HTML_NAMESPACE = 'http://www.w3.org/1999/xhtml';
const SVG_NAMESPACE = 'http://www.w3.org/2000/svg';
const XLINK_NAMESPACE = 'http://www.w3.org/1999/xlink';
const XML_NAMESPACE = 'http://www.w3.org/XML/1998/namespace';
const XMLNS_NAMESPACE = 'http://www.w3.org/2000/xmlns/';

// The host's log, set by the platform, for methods and features the stand-in lacks.
let log = message => globalThis.console?.warn(message);
export function setLog(callback) { log = callback; }
const logged = new Set();
export function logOnce(message) {
  if (logged.has(message)) return;
  logged.add(message);
  log(message);
}

const kebab = name => name.replace(/[A-Z]/g, letter => `-${letter.toLowerCase()}`);
const camel = name => name.replace(/-([a-z])/g, (_, letter) => letter.toUpperCase());

export class DOMTokenList {
  #element;
  #attribute;
  constructor(element, attribute) { this.#element = element; this.#attribute = attribute; }
  #tokens() { return (this.#element.getAttribute(this.#attribute) ?? '').split(/[ \t\n\f\r]+/).filter(Boolean).filter((token, index, all) => all.indexOf(token) === index); }
  #write(tokens) { this.#element.setAttribute(this.#attribute, tokens.join(' ')); }
  #check(token) {
    token = String(token);
    if (!token) throw platformError("Failed to execute on 'DOMTokenList': The token provided must not be empty.", 'SyntaxError');
    if (/[ \t\n\f\r]/.test(token)) throw platformError(`Failed to execute on 'DOMTokenList': The token provided ('${token}') contains HTML space characters, which are not valid in tokens.`, 'InvalidCharacterError');
    return token;
  }
  get length() { return this.#tokens().length; }
  get value() { return this.#element.getAttribute(this.#attribute) ?? ''; }
  set value(value) { this.#element.setAttribute(this.#attribute, value); }
  item(index) { return this.#tokens()[index] ?? null; }
  contains(token) { return this.#tokens().includes(String(token)); }
  add(...tokens) {
    const list = this.#tokens();
    for (const token of tokens.map(token => this.#check(token))) if (!list.includes(token)) list.push(token);
    this.#write(list);
  }
  remove(...tokens) {
    const removed = tokens.map(token => this.#check(token));
    if (this.#element.hasAttribute(this.#attribute)) this.#write(this.#tokens().filter(token => !removed.includes(token)));
  }
  toggle(token, force) {
    token = this.#check(token);
    const has = this.contains(token);
    const want = force === undefined ? !has : !!force;
    if (want && !has) this.add(token);
    if (!want && has) this.remove(token);
    return want;
  }
  replace(token, replacement) {
    const list = this.#tokens();
    const index = list.indexOf(this.#check(token));
    if (index < 0) return false;
    list[index] = this.#check(replacement);
    this.#write(list.filter((item, i) => list.indexOf(item) === i));
    return true;
  }
  supports() { throw new TypeError("Failed to execute 'supports' on 'DOMTokenList': DOMTokenList has no supported tokens."); }
  forEach(callback, thisArg) { this.#tokens().forEach((token, index) => callback.call(thisArg, token, index, this)); }
  entries() { return this.#tokens().entries(); }
  keys() { return this.#tokens().keys(); }
  values() { return this.#tokens().values(); }
  [Symbol.iterator]() { return this.#tokens()[Symbol.iterator](); }
  toString() { return this.value; }
}

// An element's inline style, kept in step with its style attribute as in Edge: setting the attribute parses it into
// the declaration, and changing the declaration writes its text back. Every CSS property Edge knows, in camel case or
// hyphenated, reads '' while unset; other names are plain expandos. Nothing checks that a value is valid CSS.
const DECLARATIONS = Symbol('declarations');
const OWNER = Symbol('owner');
const READ_ONLY = Symbol('readOnly');
const CHECK_WRITABLE = Symbol('checkWritable');
const cssName = key => key === 'cssFloat' ? 'float' : key.startsWith('-') ? key : kebab(key).replace(/^webkit-/, '-webkit-');
const cssNames = new Map([...CSS_PROPERTIES].map(key => [key, cssName(key)]));
const propertyName = name => name.startsWith('--') ? name : name.toLowerCase();
const cssStringsOrComments = /"(?:\\[\s\S]|[^"\\])*"|'(?:\\[\s\S]|[^'\\])*'|\/\*[\s\S]*?(?:\*\/|$)/g;
const withoutComments = text => text.replace(cssStringsOrComments, token => token.startsWith('/*') ? '' : token);

function* declarationList(text) {
  text = withoutComments(String(text));
  let start = 0;
  for (const end of [...cssDelimiters(text, /;/), text.length]) {
    const declaration = text.slice(start, end);
    start = end + 1;
    const colon = declaration.indexOf(':');
    const name = declaration.slice(0, colon).trim();
    if (colon <= 0 || !/^(?:--[\w-]+|-?[a-z][\w-]*)$/i.test(name)) continue;
    const raw = declaration.slice(colon + 1).trim();
    const important = /\s*!\s*important$/i.exec(raw);
    const value = important ? raw.slice(0, important.index) : raw;
    if (value) yield [propertyName(name), { value, priority: important ? 'important' : '' }];
  }
}

export class CSSStyleDeclaration {
  constructor(element = null, declarations = new Map(), readOnly = false) {
    this[DECLARATIONS] = declarations;
    this[OWNER] = element;
    this[READ_ONLY] = readOnly;
    return new Proxy(this, {
      get: (target, key, receiver) => {
        if (typeof key === 'string' && !(key in target)) {
          const name = cssNames.get(key);
          if (name !== undefined) return target.getPropertyValue(name);
          const custom = cssName(key);
          if (target[DECLARATIONS].has(custom)) return target.getPropertyValue(custom);
        }
        return Reflect.get(target, key, receiver);
      },
      set: (target, key, value, receiver) => {
        if (typeof key !== 'string' || key in target || !(CSS_PROPERTIES.has(key) || target[DECLARATIONS].has(cssName(key)))) return Reflect.set(target, key, value, receiver);
        target.setProperty(cssName(key), value);
        return true;
      },
      has: (target, key) => (typeof key === 'string' && CSS_PROPERTIES.has(key)) || key in target,
    });
  }
  [CHECK_WRITABLE]() {
    if (this[READ_ONLY]) throw platformError("The computed style is read-only.", 'NoModificationAllowedError');
  }
  // Writes the declaration's text to the owner's style attribute.
  [REFLECT_STYLE]() { this[OWNER]?.[WRITE_STYLE](this.cssText); }
  // Replaces the declarations with those parsed from `text`, without touching the attribute.
  [STYLE](text) {
    this[DECLARATIONS].clear();
    for (const [name, declaration] of declarationList(text)) {
      if (!declaration.priority && this[DECLARATIONS].get(name)?.priority) continue;
      this[DECLARATIONS].delete(name);
      this[DECLARATIONS].set(name, declaration);
    }
  }
  setProperty(name, value, priority = '') {
    this[CHECK_WRITABLE]();
    name = String(name);
    if (value === null || value === '') return void this.removeProperty(name);
    const custom = name.startsWith('--');
    const text = String(value);
    const normalized = custom ? text : text.trim();
    if (!normalized) return;
    const key = propertyName(name);
    this[DECLARATIONS].delete(key);
    this[DECLARATIONS].set(key, { value: normalized, priority: priority === 'important' ? 'important' : '' });
    this[REFLECT_STYLE]();
  }
  getPropertyValue(name) { return this[DECLARATIONS].get(propertyName(String(name)))?.value ?? ''; }
  getPropertyPriority(name) { return this[DECLARATIONS].get(propertyName(String(name)))?.priority ?? ''; }
  removeProperty(name) {
    this[CHECK_WRITABLE]();
    const key = propertyName(String(name));
    const value = this.getPropertyValue(key);
    if (this[DECLARATIONS].delete(key)) this[REFLECT_STYLE]();
    return value;
  }
  get length() { return this[DECLARATIONS].size; }
  item(index) { return [...this[DECLARATIONS].keys()][index] ?? ''; }
  get cssText() {
    return [...this[DECLARATIONS]].map(([name, { value, priority }]) => `${name}: ${value}${priority ? ' !important' : ''};`).join(' ');
  }
  set cssText(text) {
    this[CHECK_WRITABLE]();
    this[STYLE](text);
    this[REFLECT_STYLE]();
  }
}

export function declarationBase(style, name) { return style[DECLARATIONS].get(name)?.base; }

// Selectors: compound selectors of type, universal, id, class, attribute and a few pseudo-classes, joined by the
// descendant, child and sibling combinators, in comma-separated lists. Each list compiles once and is cached.
const selectorCache = new Map();
const compareSpecificity = (a, b) => (a[0] - b[0]) || (a[1] - b[1]) || (a[2] - b[2]) || (a[3] - b[3]);
const addSpecificity = (a, b) => a.map((count, index) => count + b[index]);
function invalidSelector(selector) {
  return platformError(`Failed to execute 'querySelector' on 'Document': '${selector}' is not a valid selector.`, 'SyntaxError');
}
function parseCompound(text, selector) {
  const tests = [];
  let key;
  let specificity = [0, 0, 0, 0];
  const pattern = /^(?:(\*|[a-zA-Z][\w-]*)|#([\w-]+)|\.([\w-]+)|\[\s*([\w:-]+)\s*(?:([~|^$*]?=)\s*(?:"([^"]*)"|'([^']*)'|([\w-]+))\s*(i)?\s*)?\]|:(not|is|where)\(([^()]*)\)|:([\w-]+))/;
  let rest = text;
  while (rest) {
    const match = pattern.exec(rest);
    if (!match) throw invalidSelector(selector);
    rest = rest.slice(match[0].length);
    const [, tag, id, className, attribute, operator, double, single, bare, insensitive, functional, argument, pseudo] = match;
    if (tag) {
      if (rest.length + match[0].length !== text.length) throw invalidSelector(selector);
      if (tag === '*') continue;
      key ??= `t:${tag.toLowerCase()}`;
      specificity[3]++;
      tests.push(element => element[NAMESPACE] === HTML_NAMESPACE ? element.localName.toLowerCase() === tag.toLowerCase() : element.localName === tag);
    } else if (id) {
      key = `#${id}`;
      specificity[1]++;
      tests.push(element => element.id === id);
    } else if (className) {
      if (!key || key.startsWith('t:')) key = `.${className}`;
      specificity[2]++;
      tests.push(element => element.classList.contains(className));
    } else if (attribute) {
      specificity[2]++;
      const expected = double ?? single ?? bare;
      const fold = value => insensitive ? value.toLowerCase() : value;
      const want = expected === undefined ? undefined : fold(expected);
      tests.push(element => {
        const actual = element.getAttribute(attribute);
        if (actual === null) return false;
        if (want === undefined) return true;
        const value = fold(actual);
        switch (operator) {
          case '=': return value === want;
          case '~=': return value.split(/\s+/).includes(want);
          case '|=': return value === want || value.startsWith(`${want}-`);
          case '^=': return want !== '' && value.startsWith(want);
          case '$=': return want !== '' && value.endsWith(want);
          default: return want !== '' && value.includes(want);
        }
      });
    } else if (functional) {
      const inner = compile(argument);
      if (functional !== 'where') specificity = addSpecificity(specificity, inner.specificity);
      tests.push(functional === 'not' ? element => !inner.test(element) : inner.test);
    } else {
      const test = {
        __proto__: null,
        'first-child': element => element.previousElementSibling === null,
        'last-child': element => element.nextElementSibling === null,
        'only-child': element => !element.previousElementSibling && !element.nextElementSibling,
        root: element => element.ownerDocument?.documentElement === element,
        empty: element => element.childNodes.length === 0,
        focus: element => element.ownerDocument?.activeElement === element,
        checked: element => element instanceof HTMLOptionElement ? element.selected : element.hasAttribute('checked'),
        disabled: element => element.hasAttribute('disabled'),
        enabled: element => !element.hasAttribute('disabled'),
      }[pseudo];
      if (!test) throw invalidSelector(selector);
      specificity[2]++;
      tests.push(test);
    }
  }
  return { test: element => tests.every(test => test(element)), specificity, key };
}
function compileComplex(text, selector) {
  const parts = [];
  let start = 0;
  for (const end of [...cssDelimiters(text, /[\s>+~]/), text.length]) {
    if (end > start) parts.push(text.slice(start, end));
    if (/^[>+~]$/.test(text[end])) parts.push(text[end]);
    start = end + 1;
  }
  const isCombinator = part => /^[>+~]$/.test(part);
  if (!parts.length || parts.some((part, i) => isCombinator(part)
    && (i === 0 || i === parts.length - 1 || isCombinator(parts[i - 1])))) throw invalidSelector(selector);
  const steps = [];
  let key;
  let specificity = [0, 0, 0, 0];
  for (let i = parts.length - 1; i >= 0; i--) {
    if (isCombinator(parts[i])) continue;
    const combinator = i > 0 && isCombinator(parts[i - 1]) ? parts[i - 1] : ' ';
    const compound = parseCompound(parts[i], selector);
    if (!steps.length) key = compound.key;
    specificity = addSpecificity(specificity, compound.specificity);
    steps.push({ test: compound.test, combinator });
  }
  const match = (element, index) => {
    if (!steps[index].test(element)) return false;
    if (index === steps.length - 1) return true;
    const combinator = steps[index].combinator;
    if (combinator === '>') return element.parentElement !== null && match(element.parentElement, index + 1);
    if (combinator === '+') return element.previousElementSibling !== null && match(element.previousElementSibling, index + 1);
    if (combinator === '~') {
      for (let sibling = element.previousElementSibling; sibling; sibling = sibling.previousElementSibling) if (match(sibling, index + 1)) return true;
      return false;
    }
    for (let ancestor = element.parentElement; ancestor; ancestor = ancestor.parentElement) if (match(ancestor, index + 1)) return true;
    return false;
  };
  return { test: element => match(element, 0), specificity, key };
}
function compile(selector) {
  selector = String(selector);
  let compiled = selectorCache.get(selector);
  if (!compiled) {
    const alternatives = [];
    let start = 0;
    for (const end of [...cssDelimiters(selector, /,/), selector.length]) {
      alternatives.push(compileComplex(selector.slice(start, end), selector));
      start = end + 1;
    }
    alternatives.sort((a, b) => compareSpecificity(b.specificity, a.specificity));
    compiled = {
      test: element => alternatives.some(({ test }) => test(element)),
      matchingSpecificity: element => alternatives.find(({ test }) => test(element))?.specificity,
      keys: alternatives.some(({ key }) => !key) ? [] : [...new Set(alternatives.map(({ key }) => key))],
      specificity: alternatives[0].specificity,
    };
    if (selectorCache.size > 1000) selectorCache.clear();
    selectorCache.set(selector, compiled);
  }
  return compiled;
}
function* descendants(root) {
  for (const child of root[CHILDREN] ?? []) {
    if (child.nodeType === 1) yield child;
    yield* descendants(child);
  }
}

const LINKED_SHEETS = Symbol('linkedSheets');
const overlayRevisions = new WeakMap();
const styleRevisions = new WeakMap();
export const overlayRevision = document => overlayRevisions.get(document) ?? 0;
export function invalidateOverlay(node, stylesChanged = false) {
  const document = node.getRootNode();
  if (document.nodeType !== 9) return;
  overlayRevisions.set(document, overlayRevision(document) + 1);
  if (stylesChanged) styleRevisions.set(document, (styleRevisions.get(document) ?? 0) + 1);
}
const parsedSheets = new WeakMap();
const INLINE_SPECIFICITY = [1, 0, 0, 0];
const INHERITED = new Set(['color', 'font', 'line-height', 'visibility', 'pointer-events', 'text-align', 'white-space', 'letter-spacing', 'cursor']);
const isInherited = name => INHERITED.has(name) || name.startsWith('font-') || name.startsWith('--');
export const isStylesheetLink = node => node.localName === 'link'
  && (node.getAttribute('rel') ?? '').toLowerCase().split(/\s+/).includes('stylesheet');

function parseStylesheet(text, media = []) {
  const rules = [];
  let start = 0, body = 0, depth = 0;
  for (const end of cssDelimiters(text, /[{};]/)) {
    if (text[end] === '{') {
      if (depth++ === 0) body = end + 1;
    } else if (text[end] === '}') {
      if (depth > 0 && --depth === 0) {
        const selector = text.slice(start, body - 1).trim();
        const contents = text.slice(body, end);
        const query = /^@media\b\s*(.+)$/is.exec(selector)?.[1];
        if (query) {
          for (const rule of parseStylesheet(contents, [...media, query])) rules.push(rule);
        } else if (selector && !selector.startsWith('@')) {
          let compiled;
          try { compiled = compile(selector); }
          catch (error) { if (error.name !== 'SyntaxError') throw error; }
          if (compiled) rules.push({ compiled, media, declarations: [...expandedDeclarations(declarationList(contents))] });
        }
      }
      if (depth === 0) start = end + 1;
    } else if (depth === 0) start = end + 1;
  }
  return rules;
}

function* styleRules(document) {
  const view = document.defaultView;
  const env = { width: view?.innerWidth ?? 0, height: view?.innerHeight ?? 0, ratio: view?.devicePixelRatio ?? 1 };
  const matches = query => evaluateMedia(query, env, logOnce);
  for (const node of descendants(document)) {
    let text, base;
    if (node.localName === 'style') text = node.textContent;
    else if (isStylesheetLink(node)) {
      const sheet = document[LINKED_SHEETS].get(node);
      if (sheet && sheet.href === node.getAttribute('href')) ({ text, base } = sheet);
    }
    if (!text) continue;
    const media = node.getAttribute('media')?.trim();
    if (media && !matches(media)) continue;
    let sheet = parsedSheets.get(node);
    if (sheet?.text !== text) {
      sheet = { text, rules: parseStylesheet(withoutComments(text)) };
      parsedSheets.set(node, sheet);
    }
    for (const rule of sheet.rules) if (rule.media.every(matches)) yield { ...rule, base };
  }
}

const EDGES = ['top', 'right', 'bottom', 'left'];
const FONT_PROPERTIES = ['font-size', 'font-family', 'font-weight', 'font-style', 'font-variant', 'font-stretch', 'line-height'];
const wideKeyword = value => /^(inherit|unset|initial)$/i.test(value);
function edgeValues(tokens) {
  const [top, right = top, bottom = top, left = right] = tokens;
  return [top, right, bottom, left];
}
function shorthandFields(name, value) {
  if (name === 'font') {
    const font = parseFont(value);
    if (!font) return wideKeyword(value) ? FONT_PROPERTIES.map(property => [property, value]) : [];
    return Object.entries({
      'font-size': value.match(/(?:^|\s)([\d.]+(?:%|em))(?=\s|\/)/i)?.[1] ?? `${font.size}px`,
      'font-family': font.families.map(({ name, quoted }) => quoted ? JSON.stringify(name) : name).join(', '),
      'font-weight': font.weight === 400 ? 'normal' : font.weight === 700 ? 'bold' : String(font.weight),
      'font-style': font.style,
      'font-variant': font.variant,
      'font-stretch': font.stretch,
      'line-height': value.match(/^[^"']*?\/\s*(\S+)/)?.[1] ?? 'normal',
    });
  }
  if (name === 'padding' || name === 'inset' || name === 'border-width') {
    return edgeValues(splitCssList(value, /\s/)).map((part, i) => [
      name === 'padding' ? `padding-${EDGES[i]}` : name === 'border-width' ? `border-${EDGES[i]}-width` : EDGES[i], part,
    ]);
  }
  if (name === 'gap') {
    const [row, column = row] = splitCssList(value, /\s/);
    return [['row-gap', row], ['column-gap', column]];
  }
  if (name === 'background') {
    const properties = ['background-color', 'background-image', 'background-position', 'background-size', 'background-repeat'];
    if (wideKeyword(value)) return properties.map(property => [property, value]);
    const [before, after = ''] = splitCssList(value, /\//);
    const first = splitCssList(before, /\s/), second = splitCssList(after, /\s/);
    const all = [...first, ...second];
    const color = all.find(token => token.toLowerCase() === 'currentcolor' || parseColor(token)) ?? 'transparent';
    const image = all.find(token => cssImageURL(token)) ?? 'none';
    const repeats = all.filter(token => /^(no-repeat|repeat|repeat-x|repeat-y)$/i.test(token));
    const position = first.filter(token => token !== color && token !== image && token.toLowerCase() !== 'none' && !repeats.includes(token));
    const size = second.filter(token => token !== color && !repeats.includes(token));
    return properties.map((property, i) => [property, [color, image, position.join(' '), size.join(' '), repeats.join(' ')][i]]);
  }
  if (name === 'border') {
    const tokens = value.match(/(?:\([^)]*\)|[^\s(])+/g) ?? [];
    const wide = wideKeyword(value);
    const width = wide ? value : tokens.find(token => /^(-?[\d.]+(?:px|%|vw|vh)|0)$/.test(token)) ?? '0';
    return [
      ...EDGES.map(edge => [`border-${edge}-width`, width]),
      ['border-style', wide ? value : tokens.find(token => /^(none|hidden|solid)$/i.test(token)) ?? 'none'],
      ['border-color', wide ? value : tokens.find(token => parseColor(token)) ?? 'currentcolor'],
    ];
  }
  return [];
}

function* expandedDeclarations(declarations) {
  for (const [name, declaration] of declarations) {
    yield [name, declaration];
    const deferred = /\bvar\(/i.test(declaration.value);
    for (const [property, value] of shorthandFields(name, deferred ? 'inherit' : declaration.value)) {
      yield [property, deferred ? { ...declaration, shorthand: name } : { value, priority: declaration.priority }];
    }
  }
}

function substituteVariables(value, custom) {
  if (!/var\(/i.test(value)) return value.trim();
  let end = 0, result = '';
  for (const match of value.matchAll(/"(?:\\[\s\S]|[^"\\])*"|'(?:\\[\s\S]|[^'\\])*'|(?<![\w-])var\(/gi)) {
    if (match.index < end || !/^var\(/i.test(match[0])) continue;
    const start = match.index + match[0].length;
    const argumentsText = value.slice(start);
    const delimiters = cssDelimiters(argumentsText, /[,)]/);
    const first = delimiters.next().value;
    if (first === undefined) return null;
    const name = argumentsText.slice(0, first).trim();
    if (!/^--[\w-]+$/.test(name)) return null;
    let close = first;
    if (argumentsText[first] === ',') {
      for (const at of delimiters) if (argumentsText[at] === ')') { close = at; break; }
      if (close === first) return null;
    }
    const replacement = custom(name) ?? (close === first ? null : substituteVariables(argumentsText.slice(first + 1, close), custom));
    if (replacement === null) return null;
    result += value.slice(end, match.index) + replacement;
    end = start + close + 1;
  }
  return (result + value.slice(end)).trim();
}

function indexStyleRules(document) {
  const rules = document ? [...styleRules(document)] : [];
  const unindexed = [];
  const buckets = new Map();
  for (const [index, { compiled: { keys } }] of rules.entries()) {
    if (!keys.length) unindexed.push(index);
    for (const key of keys) {
      if (!buckets.has(key)) buckets.set(key, []);
      buckets.get(key).push(index);
    }
  }
  return function* candidates(element) {
    const indices = new Set(unindexed);
    function add(key) {
      for (const index of buckets.get(key) ?? []) indices.add(index);
    }
    add(`t:${element.localName.toLowerCase()}`);
    if (element.id) add(`#${element.id}`);
    for (const name of element.classList) add(`.${name}`);
    for (const index of [...indices].sort((a, b) => a - b)) yield rules[index];
  };
}

export function createStyleResolver(document, reusable = new WeakMap()) {
  const candidates = indexStyleRules(document);
  const styles = new WeakMap();
  function resolve(element) {
    if (styles.has(element)) return styles.get(element);
    const parentStyle = element.parentElement && resolve(element.parentElement);
    const matches = [];
    if (element.isConnected) for (const rule of candidates(element)) {
      const specificity = rule.compiled.matchingSpecificity(element);
      if (specificity) matches.push(rule.declarations, specificity, rule.base);
    }
    // The style attribute in no namespace, whose value the inline declarations are parsed from. A
    // namespaced attribute with the same qualified name hides it from getAttribute.
    const inline = element[ATTRIBUTES].get(attributeKey(null, 'style'))?.value ?? '';
    const previous = reusable.get(element);
    if (previous && previous.parent === parentStyle && previous.inline === inline
        && previous.matches.length === matches.length && matches.every((part, i) => part === previous.matches[i])) {
      styles.set(element, previous.style);
      return previous.style;
    }
    const winners = new Map();
    function apply(declarations, specificity, base) {
      for (const [name, declaration] of declarations) {
        const { priority } = declaration;
        const previous = winners.get(name);
        if (previous && (priority < previous.priority || (priority === previous.priority
          && compareSpecificity(specificity, previous.specificity) < 0))) continue;
        winners.set(name, { ...declaration, specificity, base });
      }
    }
    for (let i = 0; i < matches.length; i += 3) apply(matches[i], matches[i + 1], matches[i + 2]);
    if (element[STYLE]) apply(expandedDeclarations(element[STYLE][DECLARATIONS]), INLINE_SPECIFICITY);
    const parent = parentStyle?.[DECLARATIONS];
    const declarations = new Map();
    for (const [name, declaration] of parent ?? []) if (isInherited(name)) declarations.set(name, declaration);
    const resolved = new Map(), resolving = new Set(), cyclic = new Set();
    function custom(name) {
      if (resolved.has(name)) return resolved.get(name);
      if (resolving.has(name)) {
        let inCycle = false;
        for (const active of resolving) {
          inCycle ||= active === name;
          if (inCycle) cyclic.add(active);
        }
        return null;
      }
      const value = winners.get(name)?.value;
      const keyword = value?.trim().toLowerCase();
      if (keyword === 'initial') return null;
      if (value === undefined || keyword === 'unset' || keyword === 'inherit') return parent?.get(name)?.value ?? null;
      resolving.add(name);
      const computed = substituteVariables(value, custom);
      resolving.delete(name);
      resolved.set(name, cyclic.has(name) ? null : computed);
      return resolved.get(name);
    }
    for (const [name, winner] of winners) {
      let value = name.startsWith('--') ? custom(name) : substituteVariables(winner.value, custom);
      if (winner.shorthand && value !== null) value = shorthandFields(winner.shorthand, value).find(([property]) => property === name)?.[1] ?? null;
      const keyword = value?.toLowerCase();
      if (keyword === 'inherit' || (keyword === 'unset' && isInherited(name)) || (keyword === 'currentcolor' && name === 'color')) {
        if (parent?.has(name)) declarations.set(name, parent.get(name));
      } else if (keyword === 'initial' || keyword === 'unset') declarations.delete(name);
      else if (value !== null) declarations.set(name, { value, priority: '', base: winner.base });
      else if (name.startsWith('--')) declarations.delete(name);
    }
    const fontSize = declarations.get('font-size')?.value ?? '';
    const relativeSize = /^(\d*\.?\d+)(%|em)$/i.exec(fontSize);
    if (relativeSize) {
      const inheritedSize = Number.parseFloat(parent?.get('font-size')?.value);
      const parentSize = Number.isFinite(inheritedSize) ? inheritedSize : 16;
      const value = `${parentSize * Number(relativeSize[1]) / (relativeSize[2] === '%' ? 100 : 1)}px`;
      declarations.set('font-size', { value, priority: '' });
    }
    const style = new CSSStyleDeclaration(null, declarations, true);
    styles.set(element, style);
    reusable.set(element, { parent: parentStyle, inline, matches, style });
    return style;
  }
  return resolve;
}

const overlayStyles = new WeakMap();
export function overlayStyleResolver(document) {
  const view = document.defaultView;
  const width = view?.innerWidth, height = view?.innerHeight, ratio = view?.devicePixelRatio;
  const revision = styleRevisions.get(document);
  let cache = overlayStyles.get(document);
  if (!cache || cache.revision !== revision || cache.width !== width || cache.height !== height || cache.ratio !== ratio) {
    const reusable = cache && cache.width === width && cache.height === height && cache.ratio === ratio
      ? cache.reusable : new WeakMap();
    cache = { width, height, ratio, revision, reusable, resolve: createStyleResolver(document, reusable) };
    overlayStyles.set(document, cache);
  }
  return cache.resolve;
}

// The style resolver that shares its cache with layout and paint. A detached element's mutations invalidate
// nothing, so its style resolves afresh on every read.
function sharedStyleResolver(element) {
  return element.getRootNode() === element.ownerDocument
    ? overlayStyleResolver(element.ownerDocument) : createStyleResolver(element.ownerDocument);
}

// The declarations a live computed style reads through. Every read resolves the element's current style, so a held
// object follows later changes. Every write throws, and reads hand out copies, so no caller can reach the resolver's
// shared map through the object's symbols and change what the next call or the overlay paint sees.
class LiveComputedDeclarations {
  #element;
  constructor(element) { this.#element = element; }
  #current() { return sharedStyleResolver(this.#element)(this.#element)[DECLARATIONS]; }
  #readOnly() { throw platformError("The computed style is read-only.", 'NoModificationAllowedError'); }
  get(name) { const found = this.#current().get(name); return found && { ...found }; }
  has(name) { return this.#current().has(name); }
  get size() { return this.#current().size; }
  keys() { return this.#current().keys(); }
  *[Symbol.iterator]() {
    for (const [name, declaration] of this.#current()) yield [name, { ...declaration }];
  }
  set() { this.#readOnly(); }
  delete() { this.#readOnly(); }
  clear() { this.#readOnly(); }
}

// CSSOM gives each `getComputedStyle` call its own live object, so a property added to one does not appear on the
// next, and each object reads the element's current computed values. Repeat reads share the resolver's cached work.
export function getComputedStyle(element) {
  if (!(element instanceof Element)) throw new TypeError("Failed to execute 'getComputedStyle': parameter 1 is not an Element.");
  return new CSSStyleDeclaration(null, new LiveComputedDeclarations(element), true);
}

// DOM's insert, remove and replace steps. A fragment moves its children in order, leaves itself empty, and queues one
// record on itself and one on the parent; every other move queues a removal and an insertion. The records name the
// added and removed nodes with the siblings they sat between, as Edge queues them.
function convertNodes(parent, items) {
  if (!items.length) return null;
  if (items.length === 1) return items[0] instanceof Node ? items[0] : parent.ownerDocument.createTextNode(String(items[0]));
  const fragment = parent.ownerDocument.createDocumentFragment();
  for (const item of items) fragment.appendChild(item instanceof Node ? item : parent.ownerDocument.createTextNode(String(item)));
  return fragment;
}
function resetOptionList(parent, nodes) {
  if (!nodes.some(node => node.nodeType === 1)) return;
  const context = optionContext(parent);
  if (context && optionsUnder(nodes, context.group).next().value) context.select[RESET_SELECTION]();
}
function detach(node) {
  const parent = node.parentNode;
  if (!parent) return null;
  const siblings = parent[CHILDREN];
  const index = siblings.indexOf(node);
  if (index < 0) { node.parentNode = null; return null; }
  const previous = siblings[index - 1] ?? null;
  const next = siblings[index + 1] ?? null;
  siblings.splice(index, 1);
  node.parentNode = null;
  parent.ownerDocument?.[INPUT]?.removed(node);
  return { parent, previous, next };
}
function removeNode(node) {
  const removed = detach(node);
  if (removed) {
    resetOptionList(removed.parent, [node]);
    queueChildList(removed.parent, [], [node], removed.previous, removed.next);
  }
}
function insertNode(parent, node, reference) {
  const nodes = node.nodeType === 11 ? [...node[CHILDREN]] : [node];
  if (!nodes.length) return;
  const previous = reference ? reference.previousSibling : parent.lastChild;
  if (node.nodeType === 11) {
    for (const child of nodes) child.parentNode = null;
    node[CHILDREN].length = 0;
    queueChildList(node, [], nodes, null, null);
  }
  for (const child of nodes) {
    if (child.parentNode) removeNode(child);
    const index = reference ? parent[CHILDREN].indexOf(reference) : parent[CHILDREN].length;
    parent[CHILDREN].splice(index, 0, child);
    child.parentNode = parent;
  }
  resetOptionList(parent, nodes);
  queueChildList(parent, nodes, [], previous, reference ?? null);
}
function replaceNode(parent, old, node) {
  const reference = old.nextSibling === node ? node.nextSibling : old.nextSibling;
  const previous = old.previousSibling;
  const nodes = node ? (node.nodeType === 11 ? [...node[CHILDREN]] : [node]) : [];
  detach(old);
  if (node?.nodeType === 11) {
    for (const child of nodes) child.parentNode = null;
    node[CHILDREN].length = 0;
    queueChildList(node, [], nodes, null, null);
  }
  for (const child of nodes) {
    if (child.parentNode) removeNode(child);
    const index = reference ? parent[CHILDREN].indexOf(reference) : parent[CHILDREN].length;
    parent[CHILDREN].splice(index, 0, child);
    child.parentNode = parent;
  }
  resetOptionList(parent, [old, ...nodes]);
  queueChildList(parent, nodes, [old], previous, reference ?? null);
}
function replaceAll(parent, node) {
  const added = node ? (node.nodeType === 11 ? [...node[CHILDREN]] : [node]) : [];
  const removed = [...parent[CHILDREN]];
  queueChildList(parent, added, removed, null, null);
  for (const child of removed) {
    child.parentNode = null;
    parent.ownerDocument?.[INPUT]?.removed(child);
  }
  parent[CHILDREN].length = 0;
  if (node?.nodeType === 11) node[CHILDREN].length = 0;
  for (const child of added) {
    if (child.parentNode) removeNode(child);
    parent[CHILDREN].push(child);
    child.parentNode = parent;
  }
  resetOptionList(parent, [...removed, ...added]);
}

export class Node extends EventTarget {
  static ELEMENT_NODE = 1;
  static TEXT_NODE = 3;
  static DOCUMENT_NODE = 9;
  static DOCUMENT_FRAGMENT_NODE = 11;
  constructor(document) {
    super();
    this.ownerDocument = document;
    this.parentNode = null;
    this[CHILDREN] = [];
  }
  get childNodes() { return [...this[CHILDREN]]; }
  get children() { return this[CHILDREN].filter(node => node.nodeType === 1); }
  get childElementCount() { return this.children.length; }
  get firstChild() { return this[CHILDREN][0] ?? null; }
  get lastChild() { return this[CHILDREN].at(-1) ?? null; }
  get firstElementChild() { return this.children[0] ?? null; }
  get lastElementChild() { return this.children.at(-1) ?? null; }
  get parentElement() { return this.parentNode?.nodeType === 1 ? this.parentNode : null; }
  #sibling(offset, elements) {
    const siblings = this.parentNode?.[CHILDREN].filter(node => !elements || node.nodeType === 1) ?? [];
    const index = siblings.indexOf(this);
    return index < 0 ? null : siblings[index + offset] ?? null;
  }
  get nextSibling() { return this.#sibling(1, false); }
  get previousSibling() { return this.#sibling(-1, false); }
  get nextElementSibling() { return this.#sibling(1, true); }
  get previousElementSibling() { return this.#sibling(-1, true); }
  get isConnected() { return this.getRootNode().nodeType === 9; }
  getRootNode() {
    let node = this;
    while (node.parentNode) node = node.parentNode;
    return node;
  }
  hasChildNodes() { return this[CHILDREN].length > 0; }
  contains(other) {
    for (let node = other; node; node = node.parentNode) if (node === this) return true;
    return false;
  }
  appendChild(node) {
    if (!(node instanceof Node)) throw new TypeError("Failed to execute 'appendChild' on 'Node': parameter 1 is not of type 'Node'.");
    if (node.contains(this)) throw platformError("Failed to execute 'appendChild' on 'Node': The new child element contains the parent.", 'HierarchyRequestError');
    insertNode(this, node, null);
    return node;
  }
  insertBefore(node, reference) {
    if (!(node instanceof Node)) throw new TypeError("Failed to execute 'insertBefore' on 'Node': parameter 1 is not of type 'Node'.");
    if (reference !== null && reference !== undefined && reference.parentNode !== this) throw platformError("Failed to execute 'insertBefore' on 'Node': The node before which the new node is to be inserted is not a child of this node.", 'NotFoundError');
    if (node.contains(this)) throw platformError("Failed to execute 'insertBefore' on 'Node': The new child element contains the parent.", 'HierarchyRequestError');
    insertNode(this, node, reference ?? null);
    return node;
  }
  removeChild(node) {
    if (!(node instanceof Node) || node.parentNode !== this) throw platformError("Failed to execute 'removeChild' on 'Node': The node to be removed is not a child of this node.", 'NotFoundError');
    const index = this[CHILDREN].indexOf(node);
    const previous = this[CHILDREN][index - 1] ?? null;
    const next = this[CHILDREN][index + 1] ?? null;
    this[CHILDREN].splice(index, 1);
    node.parentNode = null;
    this.ownerDocument?.[INPUT]?.removed(node);
    resetOptionList(this, [node]);
    queueChildList(this, [], [node], previous, next);
    return node;
  }
  replaceChild(node, old) {
    if (!(node instanceof Node)) throw new TypeError("Failed to execute 'replaceChild' on 'Node': parameter 1 is not of type 'Node'.");
    if (old?.parentNode !== this) throw platformError("Failed to execute 'replaceChild' on 'Node': The node to be replaced is not a child of this node.", 'NotFoundError');
    if (node.contains(this)) throw platformError("Failed to execute 'replaceChild' on 'Node': The new child element contains the parent.", 'HierarchyRequestError');
    replaceNode(this, old, node);
    return old;
  }
  remove() { this.parentNode?.removeChild(this); }
  append(...items) { const node = convertNodes(this, items); if (node) insertNode(this, node, null); }
  prepend(...items) { const node = convertNodes(this, items); if (node) insertNode(this, node, this.firstChild); }
  replaceChildren(...items) { replaceAll(this, convertNodes(this, items)); }
  before(...items) { const node = convertNodes(this, items); if (this.parentNode && node) insertNode(this.parentNode, node, this); }
  after(...items) { const node = convertNodes(this, items); if (this.parentNode && node) insertNode(this.parentNode, node, this.nextSibling); }
  replaceWith(...items) { if (this.parentNode) replaceNode(this.parentNode, this, convertNodes(this, items)); }
  get textContent() { return this[CHILDREN].map(child => child.textContent).join(''); }
  set textContent(value) {
    const text = value === null || value === undefined ? '' : String(value);
    replaceAll(this, text === '' ? null : this.ownerDocument.createTextNode(text));
  }
  cloneNode(deep = false) {
    const copy = this.nodeType === 3 ? this.ownerDocument.createTextNode(this.data) : this.ownerDocument.createDocumentFragment();
    if (deep) for (const child of this[CHILDREN]) copy.appendChild(child.cloneNode(true));
    return copy;
  }
  isSameNode(other) { return this === other; }
}
for (const [name, value] of Object.entries({ ELEMENT_NODE: 1, TEXT_NODE: 3, DOCUMENT_NODE: 9, DOCUMENT_FRAGMENT_NODE: 11 })) Object.defineProperty(Node.prototype, name, { value });

export class Text extends Node {
  constructor(document, data) { super(document); this._data = String(data); }
  get data() { return this._data; }
  set data(value) { const old = this._data; this._data = String(value ?? ''); queueCharacterData(this, old); }
  get nodeType() { return 3; }
  get nodeName() { return '#text'; }
  get textContent() { return this._data; }
  set textContent(value) { this.data = value; }
  get nodeValue() { return this._data; }
  set nodeValue(value) { this.data = value; }
  get length() { return this._data.length; }
}

export class DocumentFragment extends Node {
  get nodeType() { return 11; }
  get nodeName() { return '#document-fragment'; }
  querySelector(selector) { return Element.prototype.querySelector.call(this, selector); }
  querySelectorAll(selector) { return Element.prototype.querySelectorAll.call(this, selector); }
}

const escapeText = text => text.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
const serializeChildren = node => node[CHILDREN].map(child => child.nodeType === 3 ? escapeText(child.data) : child.outerHTML).join('');
const FOCUSABLE = new Set(['a', 'button', 'input', 'select', 'textarea', 'iframe']);

// Attributes as Edge keeps them: one per namespace and local name, with the prefix and qualified name it was given.
// getAttribute() and setAttribute() lower-case only on HTML elements, and getAttribute compares qualified names.
const attributeKey = (namespace, localName) => `${namespace ?? ''}\n${localName}`;

function updateScroll(port, point, behavior) {
  const { element, style, position } = port;
  const view = element.ownerDocument.defaultView;
  const value = clampOverlayScroll(port, point);
  smoothScrolls.delete(element);
  const update = next => {
    if (setOverlayScroll(element, next)) invalidateOverlay(element);
  };
  if ((behavior === 'smooth' || (behavior === 'auto' && style.scrollBehavior === 'smooth'))
      && typeof view?.requestAnimationFrame === 'function' && (value.x !== position.x || value.y !== position.y)) {
    const animation = {};
    smoothScrolls.set(element, animation);
    let start;
    const frame = time => {
      if (smoothScrolls.get(element) !== animation) return;
      if (!element.isConnected) { smoothScrolls.delete(element); return; }
      start ??= time;
      const progress = Math.min(1, Math.max(0, (time - start) / 250));
      const eased = progress * progress * (3 - 2 * progress);
      update({ x: position.x + (value.x - position.x) * eased, y: position.y + (value.y - position.y) * eased });
      if (progress < 1) view.requestAnimationFrame(frame);
      else smoothScrolls.delete(element);
    };
    view.requestAnimationFrame(frame);
  } else update(value);
  return value;
}

const alignments = ['start', 'center', 'end', 'nearest'];
const scrollBehaviors = ['auto', 'instant', 'smooth'];
function scrollOption(options, name, values, fallback) {
  const raw = options?.[name];
  if (raw === undefined) return fallback;
  const value = String(raw);
  if (!values.includes(value)) throw new TypeError(`Invalid scrollIntoView ${name}: ${value}`);
  return value;
}
function setAttributeValue(element, namespace, prefix, localName, qualifiedName, value, parseStyle = true) {
  const key = attributeKey(namespace, localName);
  const attributes = element[ATTRIBUTES];
  const old = attributes.get(key);
  attributes.set(key, { namespace: namespace ?? null, prefix: prefix ?? null, localName, qualifiedName, value: String(value) });
  if (namespace === null && localName === 'style' && parseStyle) element.style[STYLE](value);
  if (namespace === null && (localName === 'width' || localName === 'height')) element[CONTEXT_2D]?.[RESIZE]();
  if (namespace === null) element[ATTRIBUTE_CHANGED]?.(localName, !!old, true);
  queueAttribute(element, localName, namespace ?? null, old ? old.value : null);
}
function removeAttributeValue(element, namespace, localName) {
  const key = attributeKey(namespace, localName);
  const attributes = element[ATTRIBUTES];
  const old = attributes.get(key);
  if (!old) return;
  attributes.delete(key);
  if (namespace === null && localName === 'style') element.style[STYLE]('');
  if (namespace === null && (localName === 'width' || localName === 'height')) element[CONTEXT_2D]?.[RESIZE]();
  if (namespace === null) element[ATTRIBUTE_CHANGED]?.(localName, true, false);
  queueAttribute(element, localName, namespace ?? null, old.value);
}
// DOM's "validate and extract" for setAttributeNS, with Edge's NamespaceError for each invalid prefix.
function validateAndExtract(namespace, qualifiedName, operation) {
  namespace = namespace === null || namespace === undefined || namespace === '' ? null : String(namespace);
  qualifiedName = String(qualifiedName);
  const colon = qualifiedName.indexOf(':');
  const prefix = colon < 0 ? null : qualifiedName.slice(0, colon);
  const localName = colon < 0 ? qualifiedName : qualifiedName.slice(colon + 1);
  const bad = (prefix !== null && namespace === null)
    || (prefix === 'xml' && namespace !== XML_NAMESPACE)
    || ((qualifiedName === 'xmlns' || prefix === 'xmlns') && namespace !== XMLNS_NAMESPACE);
  if (bad) throw platformError(`Failed to execute '${operation}' on 'Element': '${namespace ?? ''}' is an invalid namespace for attributes.`, 'NamespaceError');
  return { namespace, prefix, localName, qualifiedName };
}

// SVG elements by local name, each with the class name Edge reports for its interface.
const SVG_CLASSES = new Map();
function svgClass(localName) {
  let Class = SVG_CLASSES.get(localName);
  if (!Class) {
    Class = class extends Element {};
    const name = localName === 'svg' ? 'SVGSVGElement' : `SVG${localName.slice(0, 1).toUpperCase()}${localName.slice(1)}Element`;
    Object.defineProperty(Class, 'name', { value: name });
    SVG_CLASSES.set(localName, Class);
  }
  return Class;
}

export class Element extends Node {
  constructor(document, localName = '', namespace = HTML_NAMESPACE, prefix = null, qualifiedName = localName) {
    super(document);
    this.localName = String(localName);
    this[NAMESPACE] = namespace;
    this[PREFIX] = prefix;
    this[QUALIFIED] = String(qualifiedName);
    this[ATTRIBUTES] = new Map();
  }
  get nodeType() { return 1; }
  get tagName() {
    return this[NAMESPACE] === HTML_NAMESPACE && this.ownerDocument?.contentType === 'text/html'
      ? this[QUALIFIED].toUpperCase() : this[QUALIFIED];
  }
  get nodeName() { return this.tagName; }
  get namespaceURI() { return this[NAMESPACE]; }
  get prefix() { return this[PREFIX]; }
  getAttribute(name) {
    name = this[NAMESPACE] === HTML_NAMESPACE ? String(name).toLowerCase() : String(name);
    for (const attribute of this[ATTRIBUTES].values()) if (attribute.qualifiedName === name) return attribute.value;
    return null;
  }
  setAttribute(name, value) {
    name = String(name);
    if (this[NAMESPACE] === HTML_NAMESPACE) name = name.toLowerCase();
    setAttributeValue(this, null, null, name, name, value);
  }
  removeAttribute(name) {
    name = String(name);
    if (this[NAMESPACE] === HTML_NAMESPACE) name = name.toLowerCase();
    for (const attribute of this[ATTRIBUTES].values()) {
      if (attribute.qualifiedName === name) { removeAttributeValue(this, attribute.namespace, attribute.localName); return; }
    }
  }
  hasAttribute(name) {
    name = this[NAMESPACE] === HTML_NAMESPACE ? String(name).toLowerCase() : String(name);
    for (const attribute of this[ATTRIBUTES].values()) if (attribute.qualifiedName === name) return true;
    return false;
  }
  getAttributeNS(namespace, localName) {
    namespace = namespace === null || namespace === undefined || namespace === '' ? null : String(namespace);
    return this[ATTRIBUTES].get(attributeKey(namespace, String(localName)))?.value ?? null;
  }
  setAttributeNS(namespace, qualifiedName, value) {
    if (arguments.length < 3) throw new TypeError("Failed to execute 'setAttributeNS' on 'Element': 3 arguments required, but only 2 present.");
    const { namespace: ns, prefix, localName, qualifiedName: qname } = validateAndExtract(namespace, qualifiedName, 'setAttributeNS');
    const existing = this[ATTRIBUTES].get(attributeKey(ns, localName));
    setAttributeValue(this, ns, existing ? existing.prefix : prefix, localName, existing ? existing.qualifiedName : qname, value);
  }
  removeAttributeNS(namespace, localName) {
    namespace = namespace === null || namespace === undefined || namespace === '' ? null : String(namespace);
    removeAttributeValue(this, namespace, String(localName));
  }
  hasAttributeNS(namespace, localName) {
    namespace = namespace === null || namespace === undefined || namespace === '' ? null : String(namespace);
    return this[ATTRIBUTES].has(attributeKey(namespace, String(localName)));
  }
  hasAttributes() { return this[ATTRIBUTES].size > 0; }
  getAttributeNames() { return [...this[ATTRIBUTES].values()].map(attribute => attribute.qualifiedName); }
  toggleAttribute(name, force) {
    const want = force === undefined ? !this.hasAttribute(name) : !!force;
    if (want && !this.hasAttribute(name)) this.setAttribute(name, '');
    if (!want) this.removeAttribute(name);
    return want;
  }
  get attributes() { return [...this[ATTRIBUTES].values()].map(({ qualifiedName, value }) => ({ name: qualifiedName, value })); }
  [WRITE_STYLE](text) { setAttributeValue(this, null, null, 'style', 'style', text, false); }
  get id() { return this.getAttribute('id') ?? ''; }
  set id(value) { this.setAttribute('id', value); }
  get className() { return this.getAttribute('class') ?? ''; }
  set className(value) { this.setAttribute('class', value); }
  get classList() { return this[CLASSES] ??= new DOMTokenList(this, 'class'); }
  set classList(value) { this.classList.value = value; }
  get style() { return this[STYLE] ??= new CSSStyleDeclaration(this); }
  set style(value) { this.style.cssText = value; }
  get dataset() {
    return this[DATASET] ??= new Proxy({}, {
      get: (_, key) => typeof key === 'string' ? this.getAttribute(`data-${kebab(key)}`) ?? undefined : undefined,
      set: (_, key, value) => { this.setAttribute(`data-${kebab(String(key))}`, value); return true; },
      deleteProperty: (_, key) => { this.removeAttribute(`data-${kebab(String(key))}`); return true; },
      has: (_, key) => typeof key === 'string' && this.hasAttribute(`data-${kebab(key)}`),
      ownKeys: () => this.getAttributeNames().filter(name => name.startsWith('data-')).map(name => camel(name.slice(5))),
      getOwnPropertyDescriptor: (_, key) => typeof key === 'string' && this.hasAttribute(`data-${kebab(key)}`)
        ? { value: this.getAttribute(`data-${kebab(key)}`), writable: true, enumerable: true, configurable: true } : undefined,
    });
  }
  matches(selector) { return compile(selector).test(this); }
  closest(selector) {
    const { test } = compile(selector);
    for (let element = this; element; element = element.parentElement) if (test(element)) return element;
    return null;
  }
  querySelector(selector) {
    const { test } = compile(selector);
    for (const element of descendants(this)) if (test(element)) return element;
    return null;
  }
  querySelectorAll(selector) {
    const { test } = compile(selector);
    return [...descendants(this)].filter(test);
  }
  getElementsByClassName(names) {
    const wanted = String(names).split(/\s+/).filter(Boolean);
    return [...descendants(this)].filter(element => wanted.every(name => element.classList.contains(name)));
  }
  getElementsByTagName(name) {
    name = String(name).toLowerCase();
    return [...descendants(this)].filter(element => name === '*' || element.localName === name);
  }
  get innerHTML() {
    return serializeChildren(this);
  }
  set innerHTML(value) {
    replaceAll(this, parseMarkup(this.ownerDocument, String(value ?? '')));
  }
  get outerHTML() {
    const attributes = [...this[ATTRIBUTES].values()].map(({ qualifiedName, value }) => ` ${qualifiedName}="${value.replace(/&/g, '&amp;').replace(/"/g, '&quot;')}"`).join('');
    const tag = this[NAMESPACE] === HTML_NAMESPACE ? this[QUALIFIED].toLowerCase() : this[QUALIFIED];
    return VOID.has(this.localName) ? `<${tag}${attributes}>` : `<${tag}${attributes}>${this.innerHTML}</${tag}>`;
  }
  get innerText() { return this.textContent; }
  set innerText(value) { this.textContent = value; }
  #layoutRect() {
    if (!this.isConnected) return null;
    const styleFor = overlayStyleResolver(this.ownerDocument);
    const box = overlayLayout(this.ownerDocument).boxes.get(this);
    if (box) return new DOMRect(box.x, box.y, box.width, box.height);
    if (!['canvas', 'body', 'html'].includes(this.localName)) return null;
    for (let element = this; element; element = element.parentElement) {
      if (element.hidden || styleFor(element).display === 'none') return null;
    }
    const { width, height } = viewport(this.ownerDocument);
    return new DOMRect(0, 0, width, height);
  }
  getBoundingClientRect() { return this.#layoutRect() ?? new DOMRect(); }
  getClientRects() {
    const rect = this.#layoutRect();
    const list = rect ? [rect] : [];
    return Object.defineProperty(list, 'item', {
      value(index) { return list[index >>> 0] ?? null; },
    });
  }
  get clientWidth() { return Math.round(this.getBoundingClientRect().width); }
  get clientHeight() { return Math.round(this.getBoundingClientRect().height); }
  get offsetWidth() { return Math.round(this.getBoundingClientRect().width); }
  get offsetHeight() { return Math.round(this.getBoundingClientRect().height); }
  get clientLeft() { return 0; }
  get clientTop() { return 0; }
  get offsetLeft() { return 0; }
  get offsetTop() { return 0; }
  get offsetParent() { return null; }
  #scrollLayout() {
    return this.isConnected ? overlayLayout(this.ownerDocument, true) : null;
  }
  #scrollPort() { return this.#scrollLayout()?.scrollports.get(this); }
  get scrollWidth() {
    const port = this.#scrollPort();
    return port ? Math.round(port.rect.width + port.max.x) : this.clientWidth;
  }
  get scrollHeight() {
    const port = this.#scrollPort();
    return port ? Math.round(port.rect.height + port.max.y) : this.clientHeight;
  }
  get scrollLeft() { return hasScrollOffset(this) ? this.#scrollPort()?.position.x ?? 0 : 0; }
  set scrollLeft(value) { this.#setScroll('x', value); }
  get scrollTop() { return hasScrollOffset(this) ? this.#scrollPort()?.position.y ?? 0 : 0; }
  set scrollTop(value) { this.#setScroll('y', value); }
  #setScroll(axis, value) {
    value = +value;
    const port = this.#scrollPort();
    if (port) updateScroll(port, { ...port.position, [axis]: Number.isFinite(value) ? value : 0 }, 'auto');
  }
  scrollIntoView(arg) {
    const dictionary = arg == null || typeof arg === 'object' || typeof arg === 'function';
    const options = dictionary ? arg : null;
    const behavior = scrollOption(options, 'behavior', scrollBehaviors, 'auto');
    const block = scrollOption(options, 'block', alignments, dictionary || arg ? 'start' : 'end');
    const inline = scrollOption(options, 'inline', alignments, 'nearest');
    const layout = this.#scrollLayout();
    const entry = layout?.paintOrder.find(({ element }) => element === this);
    if (!entry) return;
    const { width, height } = entry.rect;
    let { x, y } = entry.rect;
    for (const port of entry.scrollports) {
      const { rect, position } = port;
      const next = updateScroll(port, {
        x: position.x + scrollDelta(x, x + width, rect.x, rect.x + rect.width, inline),
        y: position.y + scrollDelta(y, y + height, rect.y, rect.y + rect.height, block),
      }, behavior);
      x += position.x - next.x;
      y += position.y - next.y;
    }
  }
  get tabIndex() {
    const value = Number.parseInt(this.getAttribute('tabindex'), 10);
    if (Number.isInteger(value)) return value;
    return FOCUSABLE.has(this.localName) && (this.localName !== 'a' || this.hasAttribute('href')) ? 0 : -1;
  }
  set tabIndex(value) { this.setAttribute('tabindex', String(value | 0)); }
  get #focusable() { return this.isConnected && (this.hasAttribute('tabindex') || this.tabIndex >= 0 || this.hasAttribute('contenteditable')); }
  focus() { if (this.#focusable) this.ownerDocument.setFocus(this); }
  blur() { if (this.ownerDocument?.activeElement === this) this.ownerDocument.setFocus(null); }
  get isContentEditable() { return this.closest('[contenteditable]:not([contenteditable="false"])') !== null; }
  setPointerCapture(pointerId) {
    if (!this.isConnected) throw platformError("Failed to execute 'setPointerCapture' on 'Element': InvalidStateError", 'InvalidStateError');
    this.ownerDocument[INPUT]?.capture(this, pointerId);
  }
  releasePointerCapture(pointerId) { this.ownerDocument[INPUT]?.release(this, pointerId); }
  hasPointerCapture(pointerId) { return this.ownerDocument[INPUT]?.captured(pointerId) === this; }
  cloneNode(deep = false) {
    const copy = this.ownerDocument.createElementNS(this[NAMESPACE], this[QUALIFIED]);
    for (const attribute of this[ATTRIBUTES].values()) setAttributeValue(copy, attribute.namespace, attribute.prefix, attribute.localName, attribute.qualifiedName, attribute.value);
    if (deep) for (const child of this[CHILDREN]) copy.appendChild(child.cloneNode(true));
    return copy;
  }
}

export class HTMLElement extends Element {
  get hidden() { return this.hasAttribute('hidden'); }
  set hidden(value) { this.toggleAttribute('hidden', !!value); }
  get title() { return this.getAttribute('title') ?? ''; }
  set title(value) { this.setAttribute('title', value); }
  get dir() { return this.getAttribute('dir') ?? ''; }
  set dir(value) { this.setAttribute('dir', value); }
  get lang() { return this.getAttribute('lang') ?? ''; }
  set lang(value) { this.setAttribute('lang', value); }
  click() {
    this.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, composed: true, view: globalThis, detail: 1 }));
  }
}
defineHandlers(HTMLElement.prototype, EVENT_HANDLERS.element);

class DisableableElement extends HTMLElement {
  get disabled() { return this.hasAttribute('disabled'); }
  set disabled(value) { this.toggleAttribute('disabled', !!value); }
}

// Inputs keep their value and type, so a game's guard on text fields can read them.
export class HTMLInputElement extends DisableableElement {
  get value() { return this._value ?? this.getAttribute('value') ?? ''; }
  set value(value) { this._value = String(value); }
  get type() { return this.getAttribute('type') ?? 'text'; }
  set type(value) { this.setAttribute('type', value); }
  get checked() { return this.hasAttribute('checked'); }
  set checked(value) { this.toggleAttribute('checked', !!value); }
}
export class HTMLTextAreaElement extends HTMLInputElement {}

export class HTMLTemplateElement extends HTMLElement {
  #content = this.ownerDocument.createDocumentFragment();
  get content() { return this.#content; }
  get innerHTML() { return serializeChildren(this.#content); }
  set innerHTML(value) { replaceAll(this.#content, parseMarkup(this.ownerDocument, String(value ?? ''))); }
  cloneNode(deep = false) {
    const copy = super.cloneNode(deep);
    if (deep) for (const child of this.#content.childNodes) copy.content.append(child.cloneNode(true));
    return copy;
  }
}

export class HTMLOptGroupElement extends DisableableElement {
  get label() { return this.getAttribute('label') ?? ''; }
  set label(value) { this.setAttribute('label', value); }
}

const OPTION_BOUNDARIES = new Set(['datalist', 'hr', 'option', 'selectedcontent']);
const stopsOptions = element => element.namespaceURI === HTML_NAMESPACE && OPTION_BOUNDARIES.has(element.localName);
function optionContext(parent) {
  let group = null;
  for (let node = parent; node; node = node.parentElement) {
    if (node instanceof HTMLSelectElement) return { select: node, group };
    if (stopsOptions(node)) break;
    if (node instanceof HTMLOptGroupElement) {
      if (group) break;
      group = node;
    }
  }
  return null;
}
function* optionsUnder(nodes, group) {
  for (const node of nodes) {
    if (node instanceof HTMLOptionElement) yield node;
    if (node.nodeType !== 1 || node instanceof HTMLSelectElement || stopsOptions(node)) continue;
    if (node instanceof HTMLOptGroupElement && group) continue;
    yield* optionsUnder(node.children, group || (node instanceof HTMLOptGroupElement && node));
  }
}
const listOptions = select => [...optionsUnder(select.children, null)];
const optionDisabled = option => option.disabled || !!optionContext(option.parentElement)?.group?.disabled;
const namedOption = (options, name) => name === '' ? null
  : options.find(option => option.id === name || option.getAttribute('name') === name) ?? null;

export class HTMLOptionElement extends DisableableElement {
  [SELECTED] = false;
  #dirty = false;
  get text() { return this.textContent.replace(/[\t\n\f\r ]+/g, ' ').replace(/^ | $/g, ''); }
  set text(value) { this.textContent = String(value); }
  get value() { return this.getAttribute('value') ?? this.text; }
  set value(value) { this.setAttribute('value', value); }
  get label() { return this.getAttribute('label') ?? this.text; }
  set label(value) { this.setAttribute('label', value); }
  get selected() { return this[SELECTED]; }
  set selected(value) {
    this.#dirty = true;
    this.#updateSelected(!!value);
  }
  get defaultSelected() { return this.hasAttribute('selected'); }
  set defaultSelected(value) { this.toggleAttribute('selected', !!value); }
  get index() {
    const select = optionContext(this.parentElement)?.select;
    return select ? listOptions(select).indexOf(this) : 0;
  }
  get form() { return null; }
  [ATTRIBUTE_CHANGED](name, had, has) {
    if (had === has) return;
    if (name === 'selected' && !this.#dirty) this.#updateSelected(has);
    else if (name === 'selected' || name === 'disabled') optionContext(this.parentElement)?.select[RESET_SELECTION]();
  }
  #updateSelected(value) {
    invalidateOverlay(this, true);
    this[SELECTED] = value;
    const select = optionContext(this.parentElement)?.select;
    if (select && value && !select.multiple) {
      for (const option of listOptions(select)) if (option !== this) option[SELECTED] = false;
    }
    select?.[RESET_SELECTION]();
  }
  cloneNode(deep = false) {
    const copy = super.cloneNode(deep);
    copy[SELECTED] = this[SELECTED];
    copy.#dirty = this.#dirty;
    return copy;
  }
}

export function createOptionConstructor(document) {
  function Option(text = '', value, defaultSelected = false, selected = false) {
    if (!new.target) throw new TypeError("Failed to construct 'Option': Please use the 'new' operator.");
    const option = document.createElement('option');
    option.text = text;
    if (value !== undefined) option.value = value;
    option.defaultSelected = defaultSelected;
    option[SELECTED] = !!selected;
    return option;
  }
  Object.defineProperty(Option, 'prototype', { value: HTMLOptionElement.prototype, writable: false });
  return Option;
}

const COLLECTION = Symbol('collection');
const SELECT = Symbol('select');
const SET_OPTION = Symbol('setOption');
const MAX_OPTIONS = 100000;
const isOptionIndex = key => /^(0|[1-9]\d*)$/.test(key) && Number(key) < 0xFFFFFFFF;
export class HTMLCollection {
  constructor(list) {
    this[COLLECTION] = list;
    return new Proxy(this, {
      get: (target, key, receiver) => {
        if (Reflect.has(target, key) || typeof key !== 'string') return Reflect.get(target, key, receiver);
        return (isOptionIndex(key) ? target.item(key) : target.namedItem(key)) ?? undefined;
      },
      has: (target, key) => Reflect.has(target, key) || (typeof key === 'string' &&
        (isOptionIndex(key) ? target.item(key) : target.namedItem(key)) !== null),
      set: (target, key, value, receiver) => {
        if (typeof key !== 'string' || !isOptionIndex(key) || !target[SET_OPTION]) {
          return Reflect.set(target, key, value, receiver);
        }
        target[SET_OPTION](Number(key), value);
        return true;
      },
    });
  }
  get length() { return this[COLLECTION]().length; }
  item(index) { return this[COLLECTION]()[index >>> 0] ?? null; }
  namedItem(name) { return namedOption(this[COLLECTION](), String(name)); }
  [Symbol.iterator]() { return this[COLLECTION]()[Symbol.iterator](); }
}

export class HTMLOptionsCollection extends HTMLCollection {
  constructor(select) {
    super(() => listOptions(select));
    this[SELECT] = select;
  }
  get length() { return super.length; }
  set length(value) { this[SELECT].length = value; }
  get selectedIndex() { return this[SELECT].selectedIndex; }
  set selectedIndex(value) { this[SELECT].selectedIndex = value; }
  [SET_OPTION](index, value) {
    const select = this[SELECT];
    if (value == null) { select.remove(index); return; }
    if (!(value instanceof HTMLOptionElement)) throw new TypeError('The assigned value is not an HTMLOptionElement.');
    const option = this.item(index);
    if (option) {
      if (option !== value) option.parentNode.replaceChild(value, option);
    } else if (index < MAX_OPTIONS) {
      if (index > this.length) this.length = index;
      select.append(value);
    }
  }
  add(element, before) { this[SELECT].add(element, before); }
  remove(index) {
    if (!arguments.length) throw new TypeError("Failed to execute 'remove' on 'HTMLOptionsCollection': 1 argument required.");
    this[SELECT].remove(index);
  }
}

export class HTMLSelectElement extends DisableableElement {
  #options;
  #selectedOptions;
  get options() { return this.#options ??= new HTMLOptionsCollection(this); }
  get selectedOptions() { return this.#selectedOptions ??= new HTMLCollection(() => listOptions(this).filter(option => option.selected)); }
  get length() { return this.options.length; }
  set length(value) {
    const length = value >>> 0;
    const options = listOptions(this);
    if (length < options.length) {
      for (let i = options.length - 1; i >= length; i--) options[i].remove();
    } else if (length > options.length && length <= MAX_OPTIONS) {
      const fragment = this.ownerDocument.createDocumentFragment();
      for (let i = options.length; i < length; i++) fragment.append(this.ownerDocument.createElement('option'));
      this.append(fragment);
    }
  }
  get selectedIndex() { return listOptions(this).findIndex(option => option.selected); }
  set selectedIndex(value) {
    const index = value | 0;
    this.#choose(options => options[index]);
  }
  get value() { return listOptions(this).find(option => option.selected)?.value ?? ''; }
  set value(value) {
    value = String(value);
    this.#choose(options => options.find(option => option.value === value));
  }
  #choose(find) {
    invalidateOverlay(this, true);
    const options = listOptions(this);
    const selected = find(options);
    for (const option of options) option[SELECTED] = false;
    if (selected) selected.selected = true;
  }
  get type() { return this.multiple ? 'select-multiple' : 'select-one'; }
  get multiple() { return this.hasAttribute('multiple'); }
  set multiple(value) { this.toggleAttribute('multiple', !!value); }
  get size() {
    const value = Number.parseInt(this.getAttribute('size'), 10);
    return value > 0 && value <= 0xFFFFFFFF ? value : 0;
  }
  set size(value) { this.setAttribute('size', value >>> 0); }
  focus() { if (!this.disabled) super.focus(); }
  add(element, before = null) {
    if (!(element instanceof HTMLOptionElement || element instanceof HTMLOptGroupElement)) {
      throw new TypeError("Failed to execute 'add' on 'HTMLSelectElement': parameter 1 is not an option or optgroup.");
    }
    if (before instanceof Element) {
      if (before === this || !this.contains(before)) throw platformError("Failed to execute 'add' on 'HTMLSelectElement': The reference element is not a descendant.", 'NotFoundError');
    } else if (before !== null) {
      before = this.item(before | 0);
    }
    if (element !== before) (before?.parentNode ?? this).insertBefore(element, before);
  }
  remove(index) {
    if (!arguments.length) super.remove();
    else this.item(index | 0)?.remove();
  }
  item(index) { return this.options.item(index); }
  namedItem(name) { return this.options.namedItem(name); }
  [ATTRIBUTE_CHANGED](name, had, has) {
    if (name === 'multiple' && had && !has) {
      const options = listOptions(this);
      const first = options.findIndex(option => option.selected);
      if (first >= 0) for (const option of options.slice(first + 1)) option[SELECTED] = false;
    }
    if ((name === 'multiple' && had !== has) || name === 'size') this[RESET_SELECTION]();
  }
  [RESET_SELECTION]() {
    if (this.multiple) return;
    const options = listOptions(this);
    const last = options.findLastIndex(option => option.selected);
    if (last < 0 && this.size <= 1) {
      const first = options.find(option => !optionDisabled(option));
      if (first) first[SELECTED] = true;
    } else if (last >= 0) {
      for (let i = 0; i < last; i++) options[i][SELECTED] = false;
    }
  }
}

const reflectSize = (name, fallback) => ({
  get() { const value = Number.parseInt(this.getAttribute(name), 10); return Number.isInteger(value) && value >= 0 ? value : fallback; },
  set(value) { this.setAttribute(name, String(value >>> 0)); },
  configurable: true,
  enumerable: true,
});
export class HTMLCanvasElement extends HTMLElement {
  getContext(type) {
    if (type === '2d') return this[CONTEXT_GPU] ? null : (this[CONTEXT_2D] ??= new CanvasRenderingContext2D(this, this.ownerDocument?.fonts));
    if (type === 'webgpu') return webgpuContext(this);
    logOnce(`DOM stand-in: HTMLCanvasElement.getContext('${type}') is not implemented and returns null`);
    return null;
  }
  toDataURL() {
    const png = encodeCanvasPNG(this);
    if (!png) return 'data:,';
    let data = 'data:image/png;base64,';
    const chunk = 12_288;
    for (let i = 0; i < png.length; i += chunk) data += globalThis.btoa(String.fromCharCode(...png.subarray(i, i + chunk)));
    return data;
  }
  toBlob(callback) {
    if (typeof callback !== 'function') throw new TypeError('The callback must be a function.');
    const png = encodeCanvasPNG(this);
    setTimeout(() => callback(png ? new globalThis.Blob([png], { type: 'image/png' }) : null), 0);
  }
  get [Symbol.for('threejsc.pixels')]() { return this[CONTEXT_2D]?.[Symbol.for('threejsc.pixels')]; }
}
Object.defineProperties(HTMLCanvasElement.prototype, { width: reflectSize('width', 300), height: reflectSize('height', 150) });

class StylesheetElement extends HTMLElement {
  get media() { return this.getAttribute('media') ?? ''; }
  set media(value) { this.setAttribute('media', value); }
}
export class HTMLStyleElement extends StylesheetElement {}

// Element classes by tag name. images.js adds the image element.
export class HTMLLinkElement extends StylesheetElement {
  get href() {
    const href = this.getAttribute('href');
    if (href === null) return '';
    return globalThis.URL.parse(href, this.ownerDocument.URL)?.href ?? href;
  }
  set href(value) { this.setAttribute('href', value); }
  get rel() { return this.getAttribute('rel') ?? ''; }
  set rel(value) { this.setAttribute('rel', value); }
}

export const ELEMENT_CLASSES = new Map([
  ['button', DisableableElement],
  ['canvas', HTMLCanvasElement],
  ['input', HTMLInputElement],
  ['link', HTMLLinkElement],
  ['optgroup', HTMLOptGroupElement],
  ['option', HTMLOptionElement],
  ['select', HTMLSelectElement],
  ['style', HTMLStyleElement],
  ['template', HTMLTemplateElement],
  ['textarea', HTMLTextAreaElement],
]);

export class Document extends Node {
  [LINKED_SHEETS] = new WeakMap();
  constructor(window) {
    super(null);
    this.ownerDocument = null;
    this.defaultView = window;
    this.readyState = 'complete';
    this.fonts = new FontFaceSet();
    this.visibilityState = 'visible';
    this.hidden = false;
    this.characterSet = 'UTF-8';
    this.compatMode = 'CSS1Compat';
    this.contentType = 'text/html';
    this.cookie = '';
    this.referrer = '';
    this.title = '';
    this.currentScript = null;
    this.focused = true;
    const html = this.createElement('html');
    html.append(this.createElement('head'), this.createElement('body'));
    this.appendChild(html);
    this.activeNode = null;
  }
  get nodeType() { return 9; }
  [OVERLAY_HIT](x, y) { return overlayHit(this, x, y); }
  setLinkedStylesheet(link, text, base) {
    if (link.ownerDocument !== this || link.localName !== 'link') throw new TypeError('Expected a link element owned by this document.');
    if (text === null) this[LINKED_SHEETS].delete(link);
    else this[LINKED_SHEETS].set(link, { href: link.getAttribute('href'), text: String(text), base });
    invalidateOverlay(link, true);
  }
  get nodeName() { return '#document'; }
  get documentElement() { return this.firstElementChild; }
  get scrollingElement() { return this.documentElement; }
  get head() { return this.documentElement?.children.find(child => child.localName === 'head') ?? null; }
  get body() { return this.documentElement?.children.find(child => child.localName === 'body') ?? null; }
  get activeElement() { return this.activeNode?.isConnected ? this.activeNode : this.body; }
  hasFocus() { return this.focused; }
  get URL() { return globalThis.location?.href ?? 'about:blank'; }
  get documentURI() { return this.URL; }
  get location() { return globalThis.location; }
  createElement(name) {
    const localName = String(name).toLowerCase();
    if (!/^[a-z][a-z0-9-]*$/.test(localName)) throw platformError(`Failed to execute 'createElement' on 'Document': The tag name provided ('${name}') is not a valid name.`, 'InvalidCharacterError');
    const Class = ELEMENT_CLASSES.get(localName) ?? HTMLElement;
    return new Class(this, localName, HTML_NAMESPACE, null, localName);
  }
  createElementNS(namespace, qualifiedName) {
    if (arguments.length < 2) throw new TypeError("Failed to execute 'createElementNS' on 'Document': 2 arguments required, but only 1 present.");
    namespace = namespace === null || namespace === undefined || namespace === '' ? null : String(namespace);
    qualifiedName = String(qualifiedName);
    const colon = qualifiedName.indexOf(':');
    const prefix = colon < 0 ? null : qualifiedName.slice(0, colon);
    const localName = colon < 0 ? qualifiedName : qualifiedName.slice(colon + 1);
    if (prefix !== null && namespace === null) throw platformError("Failed to execute 'createElementNS' on 'Document': The namespace is invalid.", 'NamespaceError');
    const Class = namespace === SVG_NAMESPACE ? svgClass(localName)
      : namespace === HTML_NAMESPACE ? (ELEMENT_CLASSES.get(localName.toLowerCase()) ?? HTMLElement)
      : Element;
    return new Class(this, localName, namespace, prefix, qualifiedName);
  }
  createTextNode(data) { return new Text(this, data); }
  createDocumentFragment() { return new DocumentFragment(this); }
  createEvent(type) { return new Event('', {}); }
  getElementById(id) {
    id = String(id);
    for (const element of descendants(this)) if (element.id === id) return element;
    return null;
  }
  querySelector(selector) { return Element.prototype.querySelector.call(this, selector); }
  querySelectorAll(selector) { return Element.prototype.querySelectorAll.call(this, selector); }
  getElementsByClassName(names) { return Element.prototype.getElementsByClassName.call(this, names); }
  getElementsByTagName(name) { return Element.prototype.getElementsByTagName.call(this, name); }
  // Moves focus as HTML's focus update steps do: blur and focusout at the old element, then focus and focusin at the
  // new one. Focus on the body is no element's focus, so it fires nothing.
  setFocus(element) {
    const old = this.activeElement;
    const next = element ?? this.body;
    if (old === next) return;
    this.activeNode = element;
    invalidateOverlay(this, true);
    if (old && old !== this.body) {
      old.dispatchEvent(trusted(new FocusEvent('blur', { view: this.defaultView, relatedTarget: null, composed: true })));
      old.dispatchEvent(trusted(new FocusEvent('focusout', { bubbles: true, view: this.defaultView, relatedTarget: null, composed: true })));
    }
    if (next && next !== this.body) {
      next.dispatchEvent(trusted(new FocusEvent('focus', { view: this.defaultView, relatedTarget: null, composed: true })));
      next.dispatchEvent(trusted(new FocusEvent('focusin', { bubbles: true, view: this.defaultView, relatedTarget: null, composed: true })));
    }
  }
}
defineHandlers(Document.prototype, EVENT_HANDLERS.document);

// Lookups that miss every class in an element's or the document's prototype chain end here. A name Edge defines as
// a DOM method returns a stub that logs the method once and returns undefined, so a game that calls one keeps
// running. Any other name reads as undefined, as it does in Edge.
const missing = new Proxy(Object.create(Object.prototype), {
  get(target, key, receiver) {
    if (key in target || typeof key !== 'string' || !DOM_METHODS.has(key)) return Reflect.get(target, key, receiver);
    const owner = receiver?.constructor?.name ?? 'Element';
    return function () { logOnce(`DOM method not implemented: ${owner}.${key}`); };
  },
  has(target, key) { return key in target || (typeof key === 'string' && DOM_METHODS.has(key)); },
});
Object.setPrototypeOf(EventTarget.prototype, missing);
