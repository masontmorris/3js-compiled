import { isStylesheetLink } from './dom.js';
import { applyDocumentMarkup } from './dom-markup.js';
import { Event, trusted } from './events.js';
import { fetch, HTMLImageElement, resolveContentUrl } from './images.js';
import { MutationObserver } from './observers.js';

export function resolveHtmlAssetUrl(value, base, contentRoot) {
  const url = resolveContentUrl(value, base, contentRoot);
  if (url.protocol !== 'file:') throw new TypeError(`Expected a local file URL: ${url.href}`);
  return url.href;
}

export function createHtmlLoader(document, contentRoot, registerInline, log) {
  const pending = new WeakMap();
  const active = link => link.isConnected && isStylesheetLink(link);
  function loadStylesheet(link, base = document.URL) {
    const href = active(link) && link.getAttribute('href')?.trim();
    const previous = pending.get(link);
    if (!href) {
      if (previous) {
        pending.delete(link);
        document.setLinkedStylesheet(link, null);
      }
      return;
    }
    if (previous?.href === href && previous.base === base) return previous.promise;
    document.setLinkedStylesheet(link, null);
    const request = { href, base };
    pending.set(link, request);
    const current = () => pending.get(link) === request && active(link) && link.getAttribute('href')?.trim() === href;
    request.promise = (async () => {
      let text, url;
      try {
        url = resolveHtmlAssetUrl(href, base, contentRoot);
        const response = await fetch(url);
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        text = await response.text();
      } catch (error) {
        if (current()) {
          log(`Stylesheet ${href}: ${error.message}`);
          link.dispatchEvent(trusted(new Event('error')));
        }
        return;
      }
      if (!current()) return;
      document.setLinkedStylesheet(link, text, url);
      link.dispatchEvent(trusted(new Event('load')));
    })();
    return request.promise;
  }

  new MutationObserver(records => {
    const links = new Set();
    for (const record of records) {
      if (record.type === 'attributes') {
        if (record.target.localName === 'link') links.add(record.target);
      } else for (const node of [...record.addedNodes, ...record.removedNodes]) {
        if (node.nodeType !== 1) continue;
        if (node.localName === 'link') links.add(node);
        for (const link of node.querySelectorAll('link')) links.add(link);
      }
    }
    for (const link of links) loadStylesheet(link);
  }).observe(document, { subtree: true, childList: true, attributes: true, attributeFilter: ['rel', 'href'] });

  return async (markup, url) => {
    document.readyState = 'loading';
    applyDocumentMarkup(document, markup);
    const scripts = document.querySelectorAll('script');
    const modules = scripts.filter(script => script.getAttribute('type')?.trim().toLowerCase() === 'module');
    if (scripts.some(script => /^$|^(?:text|application)\/(?:java|ecma)script$/i.test(script.getAttribute('type')?.trim() ?? ''))) {
      log('Classic scripts in HTML entries are not supported.');
    }
    const inline = registerInline(modules.filter(script => !script.hasAttribute('src')).map(script => script.textContent));
    await Promise.all(document.querySelectorAll('link').map(link => loadStylesheet(link)));
    let index = 0;
    for (const script of modules) {
      const src = script.getAttribute('src');
      if (src !== null && !src.trim()) throw new TypeError('An HTML module script has an empty src.');
      await import(src === null ? inline[index++] : resolveHtmlAssetUrl(src, url, contentRoot));
    }
    document.readyState = 'interactive';
    document.dispatchEvent(trusted(new Event('DOMContentLoaded', { bubbles: true })));
    const pendingImages = document.querySelectorAll('img')
      .filter(image => image instanceof HTMLImageElement && image.loading !== 'lazy' && !image.complete);
    if (pendingImages.length) await Promise.allSettled(pendingImages.map(image => image.decode()));
    document.readyState = 'complete';
    document.defaultView.dispatchEvent(trusted(new Event('load')));
  };
}
