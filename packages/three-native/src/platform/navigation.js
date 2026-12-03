import { URL, resolveContentUrl } from './images.js';
import { Event, trusted } from './events.js';
import { platformError } from './errors.js';

export class PopStateEvent extends Event {
  constructor(type, init = {}) { super(type, init); this.state = 'state' in init ? init.state : null; }
  get [Symbol.toStringTag]() { return 'PopStateEvent'; }
}

export class HashChangeEvent extends Event {
  constructor(type, init = {}) { super(type, init); this.oldURL = init.oldURL ?? ''; this.newURL = init.newURL ?? ''; }
  get [Symbol.toStringTag]() { return 'HashChangeEvent'; }
}

const withoutFragment = href => href.split('#', 1)[0];
const fragment = href => href.slice(withoutFragment(href).length);
const required = (name, actual, count) => {
  if (actual < count) throw new TypeError(`${name} requires ${count} argument(s)`);
};

export function createNavigation({ href, contentRoot, saved, serialize, deserialize, navigate, dispatch, enqueue }) {
  let { entries, index, nextDocument } = saved ?? {
    entries: [{ href, source: withoutFragment(href), document: 0, data: null, scrollRestoration: 'auto' }],
    index: 0,
    nextDocument: 1,
  };
  const current = () => entries[index];
  const read = () => current().data === null ? null : deserialize(current().data);
  let url = new URL(current().href);
  const resolve = value => resolveContentUrl(value, url, contentRoot);
  let state = read();
  const update = old => {
    url = new URL(current().href);
    state = read();
    return old !== current().href && fragment(old) !== fragment(current().href);
  };
  const hashChange = (oldURL, newURL) => dispatch(trusted(new HashChangeEvent('hashchange', { oldURL, newURL })));
  const popState = () => dispatch(trusted(new PopStateEvent('popstate', { state })));
  const commit = (entry, replace) => replace
    ? entries.map((old, i) => i === index ? entry : old)
    : [...entries.slice(0, index + 1), entry];
  const scheduleDocument = (items, at, next, traverse = false) =>
    navigate(items[at], { entries: items, index: at, nextDocument: next, traverse });
  const reload = () => scheduleDocument(entries, index, nextDocument);
  const changeLocation = (target, replace, hashOnly = false) => {
    const old = url.href;
    if (hashOnly || (fragment(target.href) && withoutFragment(target.href) === withoutFragment(old))) {
      if (target.href === old) return;
      entries = commit({ ...current(), href: target.href, data: null }, replace);
      if (!replace) index++;
      update(old);
      enqueue(() => hashChange(old, target.href));
    } else {
      const entry = { href: target.href, source: withoutFragment(target.href), document: nextDocument, data: null, scrollRestoration: 'auto' };
      scheduleDocument(commit(entry, replace), replace ? index : index + 1, nextDocument + 1);
    }
  };
  const writeState = (data, value, replace) => {
    const file = url.protocol === 'file:';
    const reference = value == null || value === '' ? null : String(value).trim();
    const samePath = file && reference?.split(/[?#]/, 1)[0] === url.pathname;
    const target = reference === null ? url : samePath ? new URL(reference, url) : resolve(reference);
    if (target.protocol !== url.protocol || target.host !== url.host || target.origin !== url.origin ||
        (file && target.pathname !== url.pathname)) {
      throw platformError('History cannot rewrite this URL', 'SecurityError');
    }
    let bytes;
    try { bytes = serialize(data); }
    catch { throw platformError('History state could not be cloned', 'DataCloneError'); }
    const old = url.href;
    entries = commit({ ...current(), href: target.href, data: bytes }, replace);
    if (!replace) index++;
    update(old);
  };
  const go = delta => {
    // History.go takes a Web IDL long; omission and zero both reload the document.
    delta = delta >> 0;
    if (!delta) { reload(); return; }
    enqueue(() => {
      const at = index + delta;
      if (at < 0 || at >= entries.length) return;
      if (entries[at].document !== current().document) {
        scheduleDocument(entries, at, nextDocument, true);
        return;
      }
      const old = url.href;
      index = at;
      const hashChanged = update(old);
      const destination = url.href;
      popState();
      if (hashChanged) hashChange(old, destination);
    });
  };
  const setPart = (name, value) => {
    const target = new URL(url.href);
    target[name] = value;
    changeLocation(target, false, name === 'hash');
  };

  const location = {
    get href() { return url.href; },
    set href(value) { changeLocation(resolve(value), false); },
    get protocol() { return url.protocol; },
    get host() { return url.host; },
    get hostname() { return url.hostname; },
    get port() { return url.port; },
    get pathname() { return url.pathname; },
    set pathname(value) { setPart('pathname', value); },
    get search() { return url.search; },
    set search(value) { setPart('search', value); },
    get origin() { return url.origin; },
    get hash() { return url.hash; },
    set hash(value) { setPart('hash', value); },
    assign(value) { required('Location.assign', arguments.length, 1); this.href = value; },
    replace(value) { required('Location.replace', arguments.length, 1); changeLocation(resolve(value), true); },
    reload,
    toString() { return url.href; },
    get [Symbol.toStringTag]() { return 'Location'; },
  };
  const history = {
    get length() { return entries.length; },
    get state() { return state; },
    pushState(data, unused, value) { required('History.pushState', arguments.length, 2); writeState(data, value, false); },
    replaceState(data, unused, value) { required('History.replaceState', arguments.length, 2); writeState(data, value, true); },
    back() { go(-1); },
    forward() { go(1); },
    go(delta = 0) { go(delta); },
    get scrollRestoration() { return current().scrollRestoration; },
    set scrollRestoration(value) {
      if (value === 'auto' || value === 'manual') current().scrollRestoration = value;
    },
    get [Symbol.toStringTag]() { return 'History'; },
  };
  return { history, location, popState };
}
