// Octo Afterglow Service Worker: stale-while-revalidate for static player shell & fonts.
// Strict network-only bypass for all audio streams, API calls, radio, and share routes.
const CACHE_NAME = 'octo-afterglow-shell-v15';

const SHELL_ASSETS = [
  '/player/',
  '/player/index.html',
  '/player/player.css',
  '/player/prefs.js',
  '/player/dsp.js',
  '/player/subsonic.js',
  '/player/radio_mix.js',
  '/player/engine.js',
  '/player/connect.js',
  '/player/connect-ui.js',
  '/player/manage-core.js',
  '/player/manage-inspector.js',
  '/player/manage-smart.js',
  '/player/manage.js',
  '/player/manage.css',
  '/player/manage-attention.js',
  '/player/manage-attention.css',
  '/player/manage-wanted.js',
  '/player/manage-wanted.css',
  '/player/scrobble-links.js',
  '/player/scrobble-links.css',
  '/player/back-layers.js',
  '/player/page-scroll.js',
  '/player/stage-keeper.js',
  '/player/queue-drag.js',
  '/player/phone-rows.css',
  '/player/player-pages.js',
  '/player/player-pages.css',
  '/player/account.js',
  '/player/account.css',
  '/player/shares.js',
  '/player/shares.css',
  '/player/radio-stations.js',
  '/player/radio-stations.css',
  '/player/wash.js',
  '/player/first-visit.js',
  '/player/app.js',
  '/player/manifest.webmanifest',
  '/fonts/inter.css',
  '/brand/signin.css',
  '/brand/signin-light.css',
  '/brand/signin.js',
  '/brand/grain.png',
  '/brand/octopus-backlit.svg',
  '/Assets/octo_logo.png',
];

function isCacheableShellRequest(url) {
  const path = url.pathname || '';
  if (
    path.startsWith('/rest/')
    || path.startsWith('/api/')
    || path.startsWith('/radio/')
    || path.startsWith('/share/')
  ) {
    return false;
  }
  return (
    path === '/player'
    || path.startsWith('/player/')
    || path.startsWith('/fonts/')
    || path.startsWith('/brand/')
    || path === '/Assets/octo_logo.png'
  );
}

self.addEventListener('install', event => {
  event.waitUntil(
    caches.open(CACHE_NAME)
      .then(cache => cache.addAll(SHELL_ASSETS).catch(() => {}))
      .then(() => self.skipWaiting()),
  );
});

self.addEventListener('activate', event => {
  event.waitUntil(
    caches.keys()
      .then(keys => Promise.all(keys.filter(k => k !== CACHE_NAME).map(k => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

self.addEventListener('fetch', event => {
  const req = event.request;
  if (!req || req.method !== 'GET') return;

  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  if (!isCacheableShellRequest(url)) return;

  event.respondWith(
    caches.open(CACHE_NAME).then(cache => cache.match(req).then(cached => {
      const networkFetch = fetch(req).then(res => {
        if (res && res.ok && res.type === 'basic') {
          cache.put(req, res.clone()).catch(() => {});
        }
        return res;
      }).catch(() => cached);
      return cached || networkFetch;
    })),
  );
});
