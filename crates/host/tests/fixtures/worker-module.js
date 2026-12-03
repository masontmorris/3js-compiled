import fixture from './data.json' with { type: 'json' };

const multiplier = await new Promise(resolve => setTimeout(resolve, 5, fixture.ok ? 2 : 0));
addEventListener('message', ({ data }) => {
  if (data === 'throw') throw new Error('worker listener failed');
  postMessage(data * multiplier);
  close();
});
