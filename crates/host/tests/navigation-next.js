if (!location.pathname.endsWith('/navigation-next.js') ||
    location.search !== '?track=2' || history.length !== 3) {
  throw new Error('pathname navigation did not load a different module');
}
location.replace('navigation.js?track=3');
