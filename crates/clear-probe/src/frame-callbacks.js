const runAnimationFrameCallbacks = (() => {
  const ops = Deno.core.ops;
  const callbacks = new Map();
  let nextFrame = 1;
  let running = null;

  globalThis.requestAnimationFrame = callback => { const id = nextFrame++; callbacks.set(id, callback); return id; };
  globalThis.cancelAnimationFrame = id => { callbacks.delete(id); running?.delete(id); };
  globalThis.setClearColor = (r, g, b, a = 1) => ops.op_clear(r, g, b, a);

  return (timestamp, report, checkpoint) => {
    running = new Map(callbacks);
    callbacks.clear();
    const now = timestamp();
    for (const [id, callback] of running) {
      if (!running.has(id)) continue;
      try { callback(now); } catch (error) { report(error); }
      checkpoint();
    }
    running = null;
  };
})();
