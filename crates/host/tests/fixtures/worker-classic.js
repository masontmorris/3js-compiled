importScripts('./worker-helper.js');
self.onmessage = ({ data }) => {
  postMessage({ payload: data, sum: add(...data.binary), name, isolated: typeof window === 'undefined' && typeof pageOnly === 'undefined' });
};
