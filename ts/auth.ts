// Passkey login/logout for the PWA shell (design.md Decision 8; task 6.1):
// remembered-login zero-typing assertion with typed-login fallback. The
// server issues an assertion ceremony scoped to the login's credentials
// (unknown logins get an identically shaped dummy — no enumeration); on a
// successful verify it establishes the HttpOnly session cookie.

import { b64urlToBuffer, bufferToB64url } from "./webauthn";

export interface SessionUser {
  login: string;
  role: string;
  userId: string;
}

export function rememberedLogin(): string {
  return localStorage.getItem("locast-login") ?? "";
}

export function rememberLogin(login: string): void {
  if (login) localStorage.setItem("locast-login", login);
}

/// `GET /api/me` — the session user, or null when unauthenticated.
export async function checkSession(): Promise<SessionUser | null> {
  try {
    const res = await fetch("/api/me");
    if (!res.ok) return null;
    return (await res.json()) as SessionUser;
  } catch {
    return null;
  }
}

/// Assertion ceremony: options → `navigator.credentials.get` → verify.
/// On success the session cookie is set and the login is remembered for
/// zero-typing assertions later.
export async function signInWithPasskey(login: string): Promise<SessionUser> {
  const optsRes = await fetch("/api/auth/webauthn/login/options", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ login }),
  });
  const data = await optsRes.json();
  if (!optsRes.ok) {
    throw new Error(data.error || `login options failed (${optsRes.status})`);
  }

  const opts = data.publicKey as Record<string, any>;
  opts.challenge = b64urlToBuffer(opts.challenge);
  if (Array.isArray(opts.allowCredentials)) {
    opts.allowCredentials = opts.allowCredentials.map((c: Record<string, any>) => ({
      ...c,
      id: b64urlToBuffer(c.id),
    }));
  }

  const cred = await navigator.credentials.get({
    publicKey: opts as unknown as PublicKeyCredentialRequestOptions,
  });
  if (!cred) throw new Error("passkey assertion was cancelled");
  const pk = cred as PublicKeyCredential;
  const response = pk.response as AuthenticatorAssertionResponse;
  const payload = {
    id: pk.id,
    rawId: bufferToB64url(pk.rawId),
    response: {
      clientDataJSON: bufferToB64url(response.clientDataJSON),
      authenticatorData: bufferToB64url(response.authenticatorData),
      signature: bufferToB64url(response.signature),
      userHandle: response.userHandle ? bufferToB64url(response.userHandle) : null,
    },
    type: pk.type,
    clientExtensionResults: pk.getClientExtensionResults(),
  };

  const vres = await fetch("/api/auth/webauthn/login/verify", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ ceremonyId: data.ceremonyId, credential: payload }),
  });
  const vdata = await vres.json();
  if (!vres.ok) throw new Error(vdata.error || `login failed (${vres.status})`);
  rememberLogin(vdata.login);

  const user = await checkSession();
  if (!user) throw new Error("session cookie was not established");
  return user;
}

/// Destroys the server session (the remembered login is kept: it is a
/// convenience hint, not a credential — Decision 8).
export async function logout(): Promise<void> {
  await fetch("/api/auth/logout", { method: "POST" });
}