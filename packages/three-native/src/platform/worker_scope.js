import * as events from './events.js';
import { Blob, File, URL, URLSearchParams, objectURLText } from './images.js';
import { dispatchMessage, installWorkers, serializeMessage } from './workers.js';

const core = Deno.core;
const ops = core.ops;
const scope = globalThis;
const config = scope.__workerConfig;
delete scope.__workerConfig;

let closing = false;
let reporting = false;
function reportToOwner(details, thrown = null) {
  if (reporting) {
    ops.op_worker_error(details);
    return;
  }
  reporting = true;
  try {
    const event = events.trusted(new events.ErrorEvent('error', { ...details, error: thrown, cancelable: true }));
    try {
      if (typeof scope.onerror === 'function' &&
          scope.onerror(event.message, event.filename, event.lineno, event.colno, event.error) === true) {
        event.preventDefault();
      }
    } catch (error) {
      report(error);
    }
    if (events.asHost(() => scope.dispatchEvent(event))) ops.op_worker_error(details);
  } finally {
    reporting = false;
  }
}

function report(error, location) {
  const { exceptionMessage: message, frames } = core.destructureError(error);
  const { fileName: filename = config.href, lineNumber: lineno = 0, columnNumber: colno = 0 } = location ?? frames[0] ?? {};
  reportToOwner({ message, filename: filename ?? config.href, lineno: lineno ?? 0, colno: colno ?? 0 }, error);
}

const timers = new Map();
let nextTimer = 1;
function schedule(repeat, callback, delay, args) {
  if (typeof callback !== 'function') throw new TypeError('Worker timer callback must be a function');
  const id = nextTimer++;
  const timer = core.createTimer(() => {
    if (!repeat) timers.delete(id);
    if (!closing) {
      try { callback.apply(scope, args); } catch (error) { report(error); }
    }
  }, Math.max(0, delay | 0), undefined, repeat, true, true);
  timers.set(id, timer);
  return id;
}
function clearTimer(id) {
  const timer = timers.get(id | 0);
  if (timer) core.cancelTimer(timer);
  timers.delete(id | 0);
}

Object.assign(scope, {
  self: scope,
  name: config.name,
  location: new URL(config.href),
  Blob, File, URL, URLSearchParams,
  Event: events.Event, EventTarget: events.EventTarget, ErrorEvent: events.ErrorEvent, MessageEvent: events.MessageEvent,
  DOMException: class DOMException extends Error {
    constructor(message = '', name = 'Error') { super(message); this.name = String(name); }
    get code() { return { SecurityError: 18, NetworkError: 19, DataCloneError: 25 }[this.name] ?? 0; }
  },
  TextEncoder: class TextEncoder {
    get encoding() { return 'utf-8'; }
    encode(text = '') { return core.encode(String(text)); }
  },
  TextDecoder: class TextDecoder {
    get encoding() { return 'utf-8'; }
    decode(input = new Uint8Array()) {
      return core.decode(ArrayBuffer.isView(input) ? new Uint8Array(input.buffer, input.byteOffset, input.byteLength) : new Uint8Array(input));
    }
  },
  performance: { now: () => ops.op_worker_now() },
  console: Object.fromEntries(['log', 'info', 'warn', 'error', 'debug'].map(level => [
    level, (...args) => ops.op_worker_log(args.map(String).join(' ')),
  ])),
  setTimeout: (callback, delay, ...args) => schedule(false, callback, delay, args),
  setInterval: (callback, delay, ...args) => schedule(true, callback, delay, args),
  clearTimeout: clearTimer,
  clearInterval: clearTimer,
  addEventListener: (type, callback, options) => events.addEventListener.call(scope, type, callback, options),
  removeEventListener: (type, callback, options) => events.removeEventListener.call(scope, type, callback, options),
  dispatchEvent: event => events.dispatchEvent.call(scope, event),
  onerror: null,
  postMessage(message, options) {
    if (!arguments.length) throw new TypeError('postMessage requires a message');
    if (!closing) ops.op_worker_send(serializeMessage(message, options));
  },
  close() {
    closing = true;
    ops.op_worker_close();
  },
  importScripts(...urls) {
    if (config.module) throw new TypeError('importScripts is not available in module workers');
    for (const input of urls) {
      const url = new URL(input, config.href);
      let source;
      try { source = url.protocol === 'blob:' ? objectURLText(url.href) : ops.op_worker_import(url.href); } catch {}
      if (source === undefined) throw new DOMException(`Failed to load ${url.href}`, 'NetworkError');
      const [, error] = core.evalContext(source, url.href);
      if (error) throw error.thrown;
    }
  },
  reportError: report,
});
events.defineHandlers(scope, ['message', 'messageerror']);
installWorkers(reportToOwner);
core.setReportExceptionCallback(report);
core.setUnhandledPromiseRejectionHandler((_promise, reason) => { if (!closing) report(reason); return true; });
scope.__workerStart = source => {
  delete scope.__workerStart;
  if (source !== undefined) {
    const failure = ops.op_worker_run_classic(source, config.href);
    if (failure) {
      const [thrown, fileName, lineNumber, columnNumber] = failure;
      report(thrown, failure.length > 1 ? { fileName, lineNumber, columnNumber } : undefined);
    }
  }
  (async () => {
    while (!closing) {
      const bytes = await ops.op_worker_receive();
      if (bytes == null || closing) break;
      dispatchMessage(scope, bytes);
    }
  })().catch(report);
};
