function check(condition, message) {
  if (!condition) throw new Error(message);
}

async function recordAudio() {
  const context = new AudioContext();
  const tone = context.createOscillator();
  tone.connect(context.destination);
  tone.start();
  const began = context.currentTime;
  while (context.currentTime < began + 0.05) await new Promise(requestAnimationFrame);
}

const track = new URLSearchParams(location.search).get('track');
if (track === null && !sessionStorage.started) {
  sessionStorage.started = 'before';
  localStorage.route = 'before';
  document.cookie = 'route=before';
  document.body.append(document.createElement('canvas'));
  globalThis.oldDocument = true;
  const data = { bytes: new Uint8Array([1, 2]) };
  data.self = data;
  history.replaceState(data, '', '#start');
  history.pushState({ track: 'preview' }, '', '?track=preview#next');
  const traversed = new Promise(resolve => window.onhashchange = resolve);
  const order = [];
  addEventListener('popstate', event => order.push(event.state.bytes[0]));
  history.back();
  check(location.search === '?track=preview', 'back must be asynchronous');
  const hash = await traversed;
  check(hash instanceof HashChangeEvent && hash.oldURL.endsWith('#next') &&
    hash.newURL.endsWith('#start') && order.join() === '1', 'popstate must precede hashchange on window');
  await recordAudio();
  location.assign('?track=2');
  sessionStorage.started = 'yes';
  localStorage.route = 'start';
  document.cookie = 'route=start';
} else if (track === '2') {
  check(!globalThis.oldDocument && !document.querySelector('canvas'), 'assign did not create a fresh document');
  check(location.hash === '' && history.length === 2 && history.state === null, 'assign did not replace the forward branch');
  check(localStorage.route === 'start' && document.cookie === 'route=start' && sessionStorage.started === 'yes',
    'storage did not survive the document change');
  try {
    location.assign('not-a-local-entry.js');
    throw new Error('missing modules should be rejected');
  } catch (error) {
    check(error instanceof TypeError && location.search === '?track=2', 'invalid navigation changed the active URL');
  }
  check(innerWidth === 1024 && devicePixelRatio === 2, 'navigation lost the window dimensions or scale');
  await recordAudio();
  location.pathname = location.pathname.replace(/navigation\.js$/, 'navigation-next.js');
} else if (track === '3' && !history.state) {
  check(history.length === 3, 'Location.replace added a history entry');
  history.replaceState({ reloaded: true }, '', '?track=3&view=reload#reload');
  globalThis.beforeReload = true;
  history.go(0);
} else if (track === '3') {
  check(!globalThis.beforeReload && history.state.reloaded && location.hash === '#reload', 'reload did not preserve the entry');
  check(location.search === '?track=3&view=reload' && new URL(import.meta.url).search === '?track=3',
    'the history rewrite should change the document URL without changing the module source');
  history.go(-2);
} else if (track === null) {
  const event = await new Promise(resolve => addEventListener('popstate', resolve, { once: true }));
  check(event instanceof PopStateEvent && event.isTrusted && event.state === history.state &&
    event.state.self === event.state && event.state.bytes[1] === 2 && location.hash === '#start',
  'cross-document traversal did not restore structured state and dispatch popstate');
  requestAnimationFrame(() => setClearColor(0, 1, 0, 1));
} else {
  throw new Error(`unexpected location ${location.href}`);
}
