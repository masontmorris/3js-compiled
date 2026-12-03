// Window-level APIs a game reaches that need no DOM: document.cookie, crypto, media queries and window.open, each as
// Edge 157 has them.
import { logOnce } from './dom.js';
import { platformError, withStack } from './errors.js';

// document.cookie for one game. Cookies come back in the order they were last set, longest path first, as in Edge.
// The jar honors path, expires and max-age, ignores domain, secure, samesite and httponly, and keeps session
// cookies across a restart, as Edge does when it restores a session. `save` receives every change.
export class CookieJar {
  constructor(cookies, path, now, save) {
    this.cookies = cookies.map(cookie => ({ ...cookie }));
    this.path = path;
    this.now = now;
    this.save = save;
  }
  #live() {
    const now = this.now();
    const live = this.cookies.filter(cookie => cookie.expires === null || cookie.expires > now);
    if (live.length !== this.cookies.length) {
      this.cookies = live;
      this.save(this.cookies);
    }
    return live;
  }
  get() {
    const visible = this.#live().filter(cookie => this.path === cookie.path || this.path.startsWith(cookie.path.endsWith('/') ? cookie.path : `${cookie.path}/`));
    return visible
      .map((cookie, order) => ({ cookie, order }))
      .sort((a, b) => b.cookie.path.length - a.cookie.path.length || a.order - b.order)
      .map(({ cookie }) => (cookie.name ? `${cookie.name}=${cookie.value}` : cookie.value))
      .join('; ');
  }
  set(text) {
    const [pair, ...attributes] = String(text).split(';');
    const equals = pair.indexOf('=');
    const name = equals < 0 ? '' : pair.slice(0, equals).trim();
    const value = (equals < 0 ? pair : pair.slice(equals + 1)).trim();
    let expires = null;
    let path = this.path.slice(0, this.path.lastIndexOf('/')) || '/';
    for (const attribute of attributes) {
      const at = attribute.indexOf('=');
      const key = (at < 0 ? attribute : attribute.slice(0, at)).trim().toLowerCase();
      const argument = at < 0 ? '' : attribute.slice(at + 1).trim();
      if (key === 'max-age' && /^-?\d+$/.test(argument)) expires = this.now() + Number(argument) * 1000;
      else if (key === 'expires' && expires === null && !Number.isNaN(Date.parse(argument))) expires = Date.parse(argument);
      else if (key === 'path' && argument.startsWith('/')) path = argument;
    }
    this.cookies = this.cookies.filter(cookie => cookie.name !== name || cookie.path !== path);
    if (expires === null || expires > this.now()) this.cookies.push({ name, value, path, expires });
    this.save(this.cookies);
  }
}

export class QuotaExceededError extends DOMException {
  constructor(message = '') { super(message, 'QuotaExceededError'); }
}

const INTEGER_ARRAYS = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, BigInt64Array, BigUint64Array];

// crypto.getRandomValues() and randomUUID() over the OS random source `fill`. crypto.subtle is not implemented.
export class Crypto {
  #fill;
  constructor(fill) { this.#fill = fill; }
  getRandomValues(array) {
    if (arguments.length === 0) throw new TypeError("Failed to execute 'getRandomValues' on 'Crypto': 1 argument required, but only 0 present.");
    if (!INTEGER_ARRAYS.some(Type => array instanceof Type)) {
      const type = ArrayBuffer.isView(array) ? array.constructor.name.replace(/Array$/, '') : typeof array;
      if (!ArrayBuffer.isView(array)) throw new TypeError("Failed to execute 'getRandomValues' on 'Crypto': parameter 1 is not of type 'ArrayBufferView'.");
      throw platformError(`Failed to execute 'getRandomValues' on 'Crypto': The provided ArrayBufferView is of type '${type}', which is not an integer array type.`, 'TypeMismatchError');
    }
    if (array.byteLength > 65536) throw withStack(new QuotaExceededError(`Failed to execute 'getRandomValues' on 'Crypto': The ArrayBufferView's byte length (${array.byteLength}) exceeds the number of bytes of entropy available via this API (65536).`));
    this.#fill(new Uint8Array(array.buffer, array.byteOffset, array.byteLength));
    return array;
  }
  randomUUID() {
    const bytes = this.getRandomValues(new Uint8Array(16));
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    const hex = [...bytes].map(byte => byte.toString(16).padStart(2, '0')).join('');
    return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
  }
  get subtle() {
    logOnce('crypto.subtle is not implemented');
    return undefined;
  }
  get [Symbol.toStringTag]() { return 'Crypto'; }
}

// window.open for a native game: an http or https URL opens in the system's default browser through `open`, and
// any other URL is refused. Either way it returns null, as Edge does for a noopener open.
export function openWindow(url, open, log) {
  let parsed;
  try { parsed = new globalThis.URL(String(url)); } catch { parsed = null; }
  if (parsed && (parsed.protocol === 'http:' || parsed.protocol === 'https:')) open(parsed.href);
  else log(`window.open: refused ${url}; only http and https URLs open, in the default browser`);
  return null;
}

// btoa and atob as Edge has them: binary strings of Latin-1 characters to and from forgiving base64, with Edge's
// errors for characters outside Latin-1, text that is not base64 and a missing argument.
const BASE64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
const required = (name, count) => {
  if (count === 0) throw new TypeError(`Failed to execute '${name}' on 'Window': 1 argument required, but only 0 present.`);
};
export function btoa(...args) {
  required('btoa', args.length);
  const text = String(args[0]);
  let out = '';
  for (let i = 0; i < text.length; i += 3) {
    const codes = [text.charCodeAt(i), text.charCodeAt(i + 1), text.charCodeAt(i + 2)];
    if (codes.some(code => code > 255)) {
      throw platformError("Failed to execute 'btoa' on 'Window': The string to be encoded contains characters outside of the Latin1 range.", 'InvalidCharacterError');
    }
    const [a, b = 0, c = 0] = codes.map(code => Number.isNaN(code) ? undefined : code);
    const bits = (a << 16) | (b << 8) | c;
    const count = Math.min(3, text.length - i);
    for (let j = 0; j < 4; j++) out += j <= count ? BASE64[(bits >> (18 - 6 * j)) & 63] : '=';
  }
  return out;
}
export function atob(...args) {
  required('atob', args.length);
  let text = String(args[0]).replace(/[\t\n\f\r ]/g, '');
  if (text.length % 4 === 0) text = text.replace(/==?$/, '');
  if (text.length % 4 === 1 || /[^A-Za-z0-9+/]/.test(text)) {
    throw platformError("Failed to execute 'atob' on 'Window': The string to be decoded is not correctly encoded.", 'InvalidCharacterError');
  }
  let out = '';
  let bits = 0;
  let count = 0;
  for (const letter of text) {
    bits = (bits << 6) | BASE64.indexOf(letter);
    count += 6;
    if (count >= 8) {
      count -= 8;
      out += String.fromCharCode((bits >> count) & 255);
    }
  }
  return out;
}
