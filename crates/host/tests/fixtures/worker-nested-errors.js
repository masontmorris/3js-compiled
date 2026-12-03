onmessage = ({ data: { url, cancelAt } }) => {
  self.onerror = (message, filename) => {
    postMessage(message.includes('nested failure') && filename === url ? 'handler' : 'invalid');
    return cancelAt === 'handler';
  };
  self.addEventListener('error', event => {
    postMessage(event instanceof ErrorEvent && event.target === self && event.filename === url ? 'global' : 'invalid');
    if (cancelAt === 'global') event.preventDefault();
  });
  const child = new Worker(url);
  child.onerror = event => {
    postMessage(event.message.includes('nested failure') ? 'child' : 'invalid');
    if (cancelAt === 'child') event.preventDefault();
  };
  child.onmessage = ({ data }) => { postMessage(data); close(); };
  child.postMessage('throw');
  child.postMessage('drain');
};
