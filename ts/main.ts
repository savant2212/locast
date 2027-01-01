// Locast PWA client entry point (design.md Decision 11; task 6.1): service
// worker registration + view switching (login vs player) + the cache status
// line. Playback/queue wiring lives in ./player, the passkey ceremony in
// ./auth. Both views live in one static, user-agnostic shell so the SW can
// precache it; TS toggles visibility based on /api/me.
import {
  checkSession,
  logout,
  rememberedLogin,
  signInWithPasskey,
  type SessionUser,
} from "./auth";
import * as player from "./player";
import * as imports from "./imports";

const $ = (id: string) => document.getElementById(id) as HTMLElement;

/// Advisory shown when the browser declined `persist()` (Decision 7:
/// cache may be cleared under storage pressure; a later pin re-requests).
let persistDeclined = false;

if ("serviceWorker" in navigator) {
  navigator.serviceWorker.register("/sw.js").then(
    () => console.debug("[locast] service worker registered"),
    (err) => console.warn("[locast] service worker registration failed", err),
  );
}

function showLogin(message: string): void {
  $("player-view").toggleAttribute("hidden", true);
  $("login-view").toggleAttribute("hidden", false);
  const hint = rememberedLogin();
  $("login-hint").textContent = hint
    ? `Remembered login: ${hint} — use your passkey to sign in with zero typing.`
    : "No remembered login — type your username first, then use your passkey.";
  if (hint) ($("login-input") as HTMLInputElement).value = hint;
  $("login-status").textContent = message;
}

async function showPlayer(user: SessionUser): Promise<void> {
  $("login-view").toggleAttribute("hidden", true);
  $("player-view").toggleAttribute("hidden", false);
  $("whoami").textContent =
    user.role === "admin" ? `${user.login} (admin)` : user.login;
  await player.init(user);
  imports.init();
  ($("cap-input") as HTMLInputElement).value = String(
    await player.cacheCapMb(),
  );
  // Per-device fallback setting (resilient-offline-fallback task 1.2).
  ($("fallback-toggle") as HTMLInputElement).checked =
    await player.offlineFallbackEnabled();
  // htmx loads the server-rendered queue partial (task 6.1).
  document.body.dispatchEvent(new Event("queueLoad"));
  void updateCacheStatus();
}

async function onPinClick(): Promise<void> {
  await player.togglePinCurrent();
  void updateCacheStatus();
}

async function onCapApply(): Promise<void> {
  const input = $("cap-input") as HTMLInputElement;
  const mb = Number(input.value);
  if (!Number.isFinite(mb)) return;
  input.value = String(await player.applyCapMb(mb));
  void updateCacheStatus();
}

async function doSignIn(login: string): Promise<void> {
  $("login-status").textContent = "Waiting for your passkey…";
  try {
    await showPlayer(await signInWithPasskey(login));
  } catch (err) {
    $("login-status").textContent = `Sign-in failed: ${
      err instanceof Error ? err.message : String(err)
    }`;
  }
}

/// Cache status line (tasks 6.1/6.4): connectivity + the IndexedDB audio
/// cache summary (tracks, MB used of the user cap, pins) + origin storage
/// estimate + app-shell state + the persist() advisory.
async function updateCacheStatus(): Promise<void> {
  const parts: string[] = [navigator.onLine ? "online" : "offline"];
  const summary = await player.cacheSummary().catch(() => null);
  if (summary) {
    parts.push(
      `${summary.cached} tracks cached · ${(summary.bytes / 1048576).toFixed(0)} MB of ${summary.capMb} MB cap · ${summary.pinned} pinned`,
    );
  }
  try {
    if (navigator.storage?.estimate) {
      const est = await navigator.storage.estimate();
      if (est.usage != null && est.quota) {
        parts.push(
          `origin ~${(est.usage / 1048576).toFixed(0)} MB of ~${(
            est.quota / 1073741824
          ).toFixed(1)} GB quota`,
        );
      }
    }
  } catch {
    /* estimate unavailable (e.g. non-secure context) */
  }
  if ("serviceWorker" in navigator) {
    const reg = await navigator.serviceWorker
      .getRegistration()
      .catch(() => undefined);
    parts.push(reg ? "app shell cached" : "app shell: registering…");
  }
  if (persistDeclined) {
    parts.push("browser may clear cache under storage pressure");
  }
  $("cache-status").textContent = parts.join(" · ");
  // Pin button reflects the now-playing track (task 6.4).
  const pinBtn = $("btn-pin");
  const pinned = await player.currentPinned().catch(() => false);
  pinBtn.textContent = pinned ? "Unpin" : "Pin";
  pinBtn.toggleAttribute("disabled", !player.hasCurrent());
}

async function boot(): Promise<void> {
  $("btn-passkey").addEventListener("click", () =>
    void doSignIn(rememberedLogin()),
  );
  $("login-form").addEventListener("submit", (ev) => {
    ev.preventDefault();
    void doSignIn(($("login-input") as HTMLInputElement).value.trim());
  });
  $("btn-logout").addEventListener("click", () => {
    void logout().finally(() => showLogin("Logged out."));
  });
  $("btn-pin").addEventListener("click", () => void onPinClick());
  $("btn-cap").addEventListener("click", () => void onCapApply());
  $("fallback-toggle").addEventListener("change", () => {
    const input = $("fallback-toggle") as HTMLInputElement;
    void player.setOfflineFallbackEnabled(input.checked);
  });
  // The player controller reports expired/revoked sessions and cache
  // changes (prefetch/upgrade/pin/cap results).
  document.body.addEventListener("locast:unauthenticated", () =>
    showLogin("Session expired — sign in again."),
  );
  // Task 6.5: disable htmx network swaps while offline — the queue
  // panel keeps its last server-rendered content instead of firing
  // doomed requests (playback continues from the IndexedDB cache).
  document.body.addEventListener("htmx:configRequest", (ev: Event) => {
    if (player.isOffline()) ev.preventDefault();
  });
  document.body.addEventListener("locast:cache-changed", () => {
    void updateCacheStatus();
  });
  document.body.addEventListener("locast:persist-declined", () => {
    persistDeclined = true;
    void updateCacheStatus();
  });
  window.addEventListener("online", () => void updateCacheStatus());
  window.addEventListener("offline", () => void updateCacheStatus());

  const user = await checkSession();
  if (user) await showPlayer(user);
  else showLogin("");
  void updateCacheStatus();
}

void boot();