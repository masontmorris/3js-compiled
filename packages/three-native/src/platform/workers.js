import { asHost, defineHandlers, ErrorEvent, EventTarget, MessageEvent, trusted } from './events.js';
import { objectURLText, registerBlobClones, shareObjectURLs } from './images.js';

const core = Deno.core;
const ops = core.ops;
registerBlobClones(core);

function cloneError(message) {
  return new DOMException(message, 'DataCloneError');
}

export function serializeMessage(value, options) {
  const transfers = options?.[Symbol.iterator] ? options : options?.transfer;
  if (transfers != null && Array.from(transfers).length) throw cloneError('Worker transfer lists are not supported');
  return core.serialize(value, undefined, message => { throw cloneError(message); });
}

export function dispatchMessage(target, bytes) {
  let event;
  try {
    event = new MessageEvent('message', { data: core.deserialize(bytes, { deserializers: core.getCloneableDeserializers() }) });
  } catch {
    event = new MessageEvent('messageerror');
  }
  asHost(() => target.dispatchEvent(trusted(event)));
}

export function installWorkers(onUnhandledError = ({ message }) => console.error(message)) {
  shareObjectURLs(ops);
  const workers = new Map();
  class Worker extends EventTarget {
    #id;
    constructor(scriptURL, options = {}) {
      super();
      if (!arguments.length) throw new TypeError('Worker requires a script URL');
      const type = String(options?.type ?? 'classic');
      if (type !== 'classic' && type !== 'module') throw new TypeError(`Invalid Worker type: ${type}`);
      const url = new URL(scriptURL, location.href);
      if (url.protocol !== 'file:' && url.protocol !== 'blob:') {
        throw new DOMException('Worker scripts must use file: or blob: URLs', 'SecurityError');
      }
      let source;
      if (url.protocol === 'blob:') {
        source = objectURLText(url.href);
        if (source === undefined) throw new DOMException(`No worker script at ${url.href}`, 'NetworkError');
      }
      this.#id = ops.op_worker_spawn(url.href, source, type === 'module', String(options?.name ?? ''));
      workers.set(this.#id, this);
    }
    postMessage(message, options) {
      if (!arguments.length) throw new TypeError('postMessage requires a message');
      const bytes = serializeMessage(message, options);
      if (workers.has(this.#id)) ops.op_worker_post(this.#id, bytes);
    }
    terminate() {
      if (workers.delete(this.#id)) ops.op_worker_terminate(this.#id);
    }
  }
  defineHandlers(Worker.prototype, ['message', 'messageerror', 'error']);
  Object.assign(globalThis, { Worker, MessageEvent });
  async function receive() {
    for (;;) {
      const event = await ops.op_worker_next();
      const worker = workers.get(event.id);
      if (!worker) continue;
      if (event.type === 'closed') workers.delete(event.id);
      else if (event.type === 'message') dispatchMessage(worker, event.data);
      else {
        const error = trusted(new ErrorEvent('error', { ...event.error, cancelable: true }));
        if (asHost(() => worker.dispatchEvent(error))) onUnhandledError(event.error);
      }
    }
  }
  receive().catch(error => globalThis.reportError(error));
}
