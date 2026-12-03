import fixture from './data.json' with { type: 'json' };

const initial = await new Promise(resolve => addEventListener('message', event => resolve(event.data), { once: true }));
const multiplier = await new Promise(resolve => setTimeout(resolve, 5, fixture.ok ? initial : 0));
addEventListener('message', ({ data }) => {
  if (data === 'throw') throw new Error('worker listener failed');
  postMessage(data * multiplier);
  close();
});
postMessage('initialized');
