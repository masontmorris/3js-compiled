if (!location.pathname.endsWith('/navigation-next.js') ||
    location.search !== '?track=2' || history.length !== 3) {
  throw new Error('pathname navigation did not load a different module');
}
const workerUrl = URL.createObjectURL(new Blob(['postMessage("ready"); close();']));
const worker = new Worker(workerUrl);
URL.revokeObjectURL(workerUrl);
const reply = await new Promise(resolve => { worker.onmessage = resolve; });
if (reply.data !== 'ready') throw new Error('worker failed in the new document');
location.replace('navigation.js?track=3');
