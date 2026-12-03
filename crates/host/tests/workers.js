function check(condition, message) {
  if (!condition) throw new Error(message);
}
const receive = (worker, type = 'message') => new Promise(resolve => worker.addEventListener(type, resolve, { once: true }));

globalThis.pageOnly = true;
const classic = new Worker('./fixtures/worker-classic.js', { name: 'classic' });
const sent = {
  binary: new Uint8Array([18, 24]),
  map: new Map([[1, new Set([2n])]]),
  date: new Date(4100),
};
sent.cycle = sent;
const blob = new Blob([new Uint8Array([0, 127, 255])], { type: 'application/octet-stream' });
sent.attachments = new Map([[blob, [blob, new File(['worker file'], 'notes.txt', { type: 'text/plain', lastModified: 42 })]]]);
const reply = new Promise(resolve => { classic.onmessage = resolve; });
classic.postMessage(sent);
sent.binary[0] = 0;
try {
  classic.postMessage(() => {});
  throw new Error('uncloneable data did not throw');
} catch (error) {
  check(error.name === 'DataCloneError', String(error));
}
const event = await reply;
check(event instanceof MessageEvent && event.target === classic && event.isTrusted, 'message event');
const { payload, sum, name, isolated, attachmentTypes } = event.data;
check(isolated && name === 'classic' && sum === 42, 'classic scope, name or importScripts');
check(payload === payload.cycle && payload.binary instanceof Uint8Array && payload.binary[0] === 18, 'cyclic clone or snapshot');
check(payload.map instanceof Map && payload.map.get(1) instanceof Set && payload.map.get(1).has(2n), 'Map or Set clone');
check(payload.date instanceof Date && payload.date.getTime() === 4100, 'date clone');
const [[blobKey, [blobValue, file]]] = payload.attachments;
check(attachmentTypes && blobKey === blobValue && blobKey instanceof Blob && blobKey.type === blob.type, 'nested Blob clone or identity');
check(String(new Uint8Array(await blobKey.arrayBuffer())) === '0,127,255', 'Blob bytes');
check(file instanceof File && file.name === 'notes.txt' && file.type === 'text/plain' && file.lastModified === 42 && await file.text() === 'worker file', 'File clone');
classic.terminate();
classic.terminate();

const module = new Worker(new URL('./fixtures/worker-module.js', import.meta.url), { type: 'module' });
const initialized = receive(module);
module.postMessage(2);
check((await initialized).data === 'initialized', 'module top-level await did not receive its initialization message');
const failure = new Promise(resolve => {
  module.onerror = error => {
    error.preventDefault();
    resolve(error);
  };
});
module.postMessage('throw');
const error = await failure;
check(error instanceof ErrorEvent && error.message.includes('worker listener failed'), 'worker listener error');
check(error.filename.endsWith('/worker-module.js') && error.lineno > 0, `worker error location: ${JSON.stringify(error)}`);
const afterError = receive(module);
module.postMessage(21);
check((await afterError).data === 42, 'module imports, top-level await or recovery after error');

for (const type of ['classic', 'module']) {
  const url = URL.createObjectURL(new Blob([
    `onmessage = event => { postMessage(event.data + 1); close(); postMessage('closed'); };`,
  ], { type: 'text/javascript' }));
  const worker = new Worker(url, { type });
  URL.revokeObjectURL(url);
  let seen = 0;
  worker.addEventListener('message', () => seen++);
  const answer = receive(worker);
  worker.postMessage(41);
  worker.postMessage(42);
  check((await answer).data === 42, 'blob worker');
  await new Promise(resolve => setTimeout(resolve, 30));
  check(seen === 1, 'close did not discard pending work');
}

const badUrl = URL.createObjectURL(new Blob([`
  onmessage = event => { postMessage(event.data); close(); };
  throw new Error("worker startup failed");
`]));
const bad = new Worker(badUrl);
URL.revokeObjectURL(badUrl);
bad.addEventListener('error', event => event.preventDefault());
check((await receive(bad, 'error')).message.includes('worker startup failed'), 'worker startup error');
const afterStartupError = receive(bad);
bad.postMessage('still listening');
check((await afterStartupError).data === 'still listening', 'classic worker stopped after a top-level error');

const invalidUrl = URL.createObjectURL(new Blob(['// Invalid worker\n  const = 1;']));
const invalid = new Worker(invalidUrl);
URL.revokeObjectURL(invalidUrl);
invalid.addEventListener('error', event => event.preventDefault());
const syntaxError = await receive(invalid, 'error');
check(syntaxError.message.includes('SyntaxError') &&
  syntaxError.filename === invalidUrl && syntaxError.lineno === 2 && syntaxError.colno === 9,
  `classic worker syntax error location: ${syntaxError.filename}:${syntaxError.lineno}:${syntaxError.colno}`);
invalid.terminate();

const startupErrorUrl = URL.createObjectURL(new Blob([`
  self.onerror = (message, filename, line, column, error) =>
    name === 'handler' && error instanceof Error && message.includes(error.message);
  self.addEventListener('error', event => {
    if (name === 'listener') event.preventDefault();
    postMessage(event instanceof ErrorEvent && event.isTrusted && event.target === self && event.error instanceof Error
      && event.filename === location.href && event.lineno > 0 && event.defaultPrevented ? event.error.message : 'invalid');
  });
  onmessage = () => { postMessage('drained'); close(); };
  queueMicrotask(() => { throw new Error('microtask'); });
  setTimeout(() => { throw new Error('timer'); }, 1);
  throw new Error('startup');
`]));
for (const [type, name] of [['classic', 'handler'], ['module', 'listener']]) {
  const worker = new Worker(startupErrorUrl, { type, name });
  const uncanceled = [];
  worker.onerror = event => { event.preventDefault(); uncanceled.push(event.message); };
  const errors = await new Promise(resolve => {
    const messages = [];
    worker.onmessage = ({ data }) => {
      messages.push(data);
      if (messages.length === 3) resolve([...messages]);
    };
  });
  const drained = receive(worker);
  worker.postMessage(null);
  check((await drained).data === 'drained', 'worker did not continue after reporting errors');
  check(String(errors.sort()) === 'microtask,startup,timer' && uncanceled.length === 0, `worker ${type} errors: ${errors}; uncanceled: ${uncanceled}`);
}
URL.revokeObjectURL(startupErrorUrl);

const sharedUrl = URL.createObjectURL(new Blob([`
  globalThis.importedValue = 21;
  if (name === 'nested') postMessage(importedValue);
`], { type: 'text/javascript' }));
const outerUrl = URL.createObjectURL(new Blob([`
  onmessage = ({ data: { url, revoked } }) => {
    if (revoked) {
      const fails = action => {
        try { action(); } catch (error) { return error.name === 'NetworkError'; }
        return false;
      };
      postMessage(fails(() => importScripts(url)) && fails(() => new Worker(url)));
      close();
      return;
    }
    importScripts(url);
    const nested = new Worker(url, { name: 'nested' });
    nested.onmessage = event => {
      postMessage(importedValue + event.data);
      nested.terminate();
    };
  };
`]));
const outer = new Worker(outerUrl);
URL.revokeObjectURL(outerUrl);
const sharedAnswer = receive(outer);
outer.postMessage({ url: sharedUrl });
check((await sharedAnswer).data === 42, 'page blob URL was not shared with importScripts or nested Worker');
URL.revokeObjectURL(sharedUrl);
const revokedAnswer = receive(outer);
outer.postMessage({ url: sharedUrl, revoked: true });
check((await revokedAnswer).data, 'workers could still load a revoked blob URL');

const creatorUrl = URL.createObjectURL(new Blob([`
  postMessage(URL.createObjectURL(new Blob(['owned by worker'])));
  onmessage = () => close();
`]));
for (const terminate of [true, false]) {
  const creator = new Worker(creatorUrl);
  const { data: ownedUrl } = await receive(creator);
  check(await (await fetch(ownedUrl)).text() === 'owned by worker', 'live worker blob URL was not available');
  if (terminate) creator.terminate();
  else creator.postMessage('close');
  const deadline = performance.now() + 5000;
  for (;;) {
    try { await fetch(ownedUrl); } catch { break; }
    check(!terminate && performance.now() < deadline, 'worker exit did not revoke its blob URL');
    await new Promise(resolve => setTimeout(resolve, 5));
  }
  check((await fetch(creatorUrl)).ok, 'worker exit revoked a page-owned blob URL');
}
URL.revokeObjectURL(creatorUrl);

const throwUrl = URL.createObjectURL(new Blob([`
  onmessage = ({ data }) => {
    if (data === 'throw') throw new Error('nested failure');
    postMessage('drained');
  };
`]));
for (const cancelAt of ['never', 'child', 'handler', 'global']) {
  const worker = new Worker('./fixtures/worker-nested-errors.js');
  const delivered = [];
  worker.addEventListener('error', event => {
    event.preventDefault();
    delivered.push(event instanceof ErrorEvent && event.message.includes('nested failure') && event.filename === throwUrl ? 'parent' : 'invalid');
  });
  const drained = new Promise(resolve => {
    worker.onmessage = ({ data }) => {
      if (data === 'drained') resolve();
      else delivered.push(data);
    };
  });
  worker.postMessage({ url: throwUrl, cancelAt });
  await drained;
  const expected = cancelAt === 'child' ? 'child' : cancelAt === 'never' ? 'child,handler,global,parent' : 'child,handler,global';
  check(String(delivered) === expected, `nested error handling at ${cancelAt}: ${delivered}`);
}
URL.revokeObjectURL(throwUrl);

const loopUrl = URL.createObjectURL(new Blob(['onmessage = () => { postMessage("running"); postMessage("drop"); for (;;) {} };']));
const loop = new Worker(loopUrl);
URL.revokeObjectURL(loopUrl);
const seen = [];
loop.onmessage = event => {
  seen.push(event.data);
  loop.terminate();
};
const running = receive(loop);
loop.postMessage(null);
await running;
await new Promise(resolve => setTimeout(resolve, 30));
check(seen.length === 1 && seen[0] === 'running', 'terminate leaked a queued reply');
setClearColor(0, 1, 0, 1);
