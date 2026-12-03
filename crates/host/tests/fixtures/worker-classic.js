importScripts('./worker-helper.js');
self.onmessage = ({ data }) => {
  const [[blob, [, file]]] = data.attachments;
  postMessage({
    payload: data, sum: add(...data.binary), name,
    isolated: typeof window === 'undefined' && typeof pageOnly === 'undefined',
    attachmentTypes: blob instanceof Blob && file instanceof File,
  });
};
