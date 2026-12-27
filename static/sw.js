// Locast service worker: precaches the static, user-agnostic app shell only.
// Authenticated API and audio responses are no-store and never cached here
// (design.md Decision 7/11). Personal state lives in IndexedDB via TS modules.
//
// Cache-first means SHELL entries (including the manifest) only refresh when
// this file's bytes change — Chrome re-fetches sw.js from the network, sees
// the diff, and reinstalls, re-precacheing everything. Bump SHELL_REV when
// shell assets change so staleness can't outlive one deploy.
const SHELL_REV = 5;
const SHELL = [
  "/",
  "/manifest.json",
  "/static/app.js",
  "/static/app.css",
  "/static/htmx.min.js",
];

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches.open("locast-shell").then((cache) => cache.addAll(SHELL)),
  );
  self.skipWaiting();
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches.keys().then((keys) =>
      Promise.all(
        keys.filter((k) => k !== "locast-shell").map((k) => caches.delete(k)),
      ),
    ),
  );
  self.clients.claim();
});

self.addEventListener("fetch", (event) => {
  const req = event.request;
  if (req.method !== "GET") return;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  // Only the static shell is cache-controlled; everything else goes to network.
  if (!SHELL.includes(url.pathname) && !url.pathname.startsWith("/static/")) return;
  event.respondWith(
    caches.match(req).then((hit) => hit || fetch(req)),
  );
});
