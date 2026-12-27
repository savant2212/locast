// Enrollment redemption (task 3.2): consumes the single-use enrollment
// token in the first WebAuthn ceremony. On success the server has already
// established a session (Decision 8: enrollment ends in a session); the
// login is remembered for zero-typing assertions later.
//
// Ceremony UX: browsers reject navigator.credentials calls from inactive
// tabs or without user activation (Firefox's exact wording:
// "CredentialsContainer request is not allowed") — and an auto-start right
// after `await fetch` can lose both when the link opens a background tab.
// So: options are fetched once on load (that consumes the token), the
// auto-attempt stays as a head start for the happy path, and every
// failure leaves a pressable button — a real click in an active tab gives
// fresh activation, with create() called directly in the handler (no
// await before it, which Safari/Firefox can otherwise drop).

import { b64urlToBuffer, bufferToB64url } from "./webauthn";

const $ = (id: string) => document.getElementById(id) as HTMLElement;

interface Ready {
  opts: PublicKeyCredentialCreationOptions;
  ceremonyId: string;
}

let ready: Ready | null = null;

async function loadOptions(token: string): Promise<Ready> {
  const res = await fetch("/api/auth/webauthn/register/options", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ token }),
  });
  const data = await res.json();
  if (!res.ok) throw new Error(data.error || `options failed (${res.status})`);
  const opts = data.publicKey;
  opts.challenge = b64urlToBuffer(opts.challenge);
  opts.user.id = b64urlToBuffer(opts.user.id);
  if (opts.excludeCredentials) {
    opts.excludeCredentials = opts.excludeCredentials.map((c: any) => ({
      ...c,
      id: b64urlToBuffer(c.id),
    }));
  }
  return { opts, ceremonyId: data.ceremonyId };
}

async function runCeremony(
  status: HTMLElement,
  btn: HTMLButtonElement,
): Promise<void> {
  if (!ready) throw new Error("enrollment options were not loaded");
  status.textContent = "Create your passkey (biometrics/PIN when prompted)…";
  const cred = await navigator.credentials.create({ publicKey: ready.opts });
  if (!cred) throw new Error("passkey creation was cancelled");
  const pk = cred as PublicKeyCredential;
  const response = pk.response as AuthenticatorAttestationResponse;
  const payload = {
    id: pk.id,
    rawId: bufferToB64url(pk.rawId),
    response: {
      clientDataJSON: bufferToB64url(response.clientDataJSON),
      attestationObject: bufferToB64url(response.attestationObject),
      transports:
        typeof response.getTransports === "function"
          ? response.getTransports()
          : [],
    },
    type: pk.type,
    clientExtensionResults: pk.getClientExtensionResults(),
  };
  const vres = await fetch("/api/auth/webauthn/register/verify", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ ceremonyId: ready.ceremonyId, credential: payload }),
  });
  const vdata = await vres.json();
  if (!vres.ok) throw new Error(vdata.error || `verification failed (${vres.status})`);
  // Remembered login for later zero-typing assertions (Decision 8).
  if (vdata.login) localStorage.setItem("locast-login", vdata.login);
  status.textContent =
    "Passkey registered — you are signed in. You can close this page.";
  btn.remove();
}

function describe(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

async function main() {
  const status = $("status");
  const params = new URLSearchParams(location.search);
  const token = params.get("token");
  if (!token) {
    status.textContent = "Missing enrollment token — use the link from the admin CLI.";
    return;
  }
  // Load options up front (consumes the token) so the button can run
  // create() directly inside a click handler.
  try {
    status.textContent = "Requesting registration options…";
    ready = await loadOptions(token);
  } catch (err) {
    status.textContent = `Enrollment failed: ${describe(err)}`;
    return;
  }

  // Pressable retry — always available, never removed until success.
  const btn = document.createElement("button");
  btn.type = "button";
  btn.textContent = "Create passkey now";
  btn.style.marginTop = "1rem";
  btn.addEventListener("click", () => {
    runCeremony(status, btn).catch((err) => {
      status.textContent =
        `Enrollment failed: ${describe(err)} — press the button again, ` +
        `or ask the admin for a new enrollment token if this persists.`;
    });
  });
  document.querySelector("main")?.appendChild(btn);

  // Auto-attempt: works when the tab is active and activation holds;
  // browsers may reject it otherwise — the button covers that case.
  runCeremony(status, btn).catch(() => {
    status.textContent =
      "The browser blocked the auto-start (background tab or lost user " +
      "activation) — press “Create passkey now”.";
  });
}

main();