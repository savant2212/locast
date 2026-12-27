// ListenBrainz import panel wiring (design.md Decision 13; task 9.3):
// multipart upload with XHR progress, then htmx polls the
// server-rendered status partial (`/ui/imports/{job_id}`) until the job
// finishes. Everything here is personal data: responses are no-store
// and the service worker never caches them.

const $ = (id: string) => document.getElementById(id) as HTMLElement;

/// Minimal htmx surface (the vendored script attaches the global).
interface HtmxGlobal {
  process: (node: HTMLElement | string) => void;
}

function htmx(): HtmxGlobal | undefined {
  return (window as unknown as { htmx?: HtmxGlobal }).htmx;
}

let wired = false;

/// Attach the panel handlers (idempotent: the player view can be shown
/// again after re-login).
export function init(): void {
  if (wired) return;
  wired = true;
  const form = $("import-form") as HTMLFormElement;
  form.addEventListener("submit", (ev) => {
    ev.preventDefault();
    void upload();
  });
  $("btn-clear-imports").addEventListener("click", () => {
    void clearImported();
  });
}

function setStatus(message: string): void {
  $("import-status").textContent = message;
}

async function upload(): Promise<void> {
  const input = $("import-file") as HTMLInputElement;
  const file = input.files?.[0];
  if (!file) {
    setStatus("Choose a ListenBrainz export zip first.");
    return;
  }
  const progress = $("import-progress") as HTMLProgressElement;
  progress.hidden = false;
  progress.value = 0;
  setStatus("Uploading…");
  $("import-job").innerHTML = "";

  const fd = new FormData();
  fd.append("file", file, file.name);
  // XHR (not fetch): upload progress events.
  const xhr = new XMLHttpRequest();
  xhr.open("POST", "/api/me/imports/listenbrainz");
  xhr.upload.addEventListener("progress", (ev) => {
    if (ev.lengthComputable) {
      progress.value = Math.round((ev.loaded / ev.total) * 100);
    }
  });
  xhr.addEventListener("load", () => {
    progress.hidden = true;
    let body: { job_id?: string; error?: string } = {};
    try {
      body = JSON.parse(xhr.responseText);
    } catch {
      // non-JSON body — fall back to the status code
    }
    if (xhr.status === 202 && body.job_id) {
      startPolling(body.job_id);
      return;
    }
    if (xhr.status === 401) {
      setStatus("Session expired — sign in again to import.");
      return;
    }
    setStatus(body.error ?? `Upload failed (HTTP ${xhr.status}).`);
  });
  xhr.addEventListener("error", () => {
    progress.hidden = true;
    setStatus("Upload failed — network error.");
  });
  xhr.send(fd);
}

/// Hand the job over to htmx: the initial load fetch renders the
/// polling partial, which replaces itself every 1.5s until the server
/// renders a terminal (attribute-less) fragment.
function startPolling(jobId: string): void {
  setStatus("Archive accepted — processing…");
  const job = $("import-job");
  job.innerHTML =
    `<div hx-get="/ui/imports/${encodeURIComponent(jobId)}" ` +
    `hx-trigger="load" hx-swap="outerHTML">` +
    `<p class="status">Starting…</p></div>`;
  htmx()?.process(job);
}

async function clearImported(): Promise<void> {
  const ok = window.confirm(
    "Clear your imported listening history? Your likes, skips and plays stay.",
  );
  if (!ok) return;
  setStatus("Clearing…");
  $("import-job").innerHTML = "";
  try {
    const res = await fetch("/api/me/imports", { method: "DELETE" });
    if (res.ok) {
      const body = (await res.json().catch(() => ({}))) as {
        listens_removed?: number;
      };
      setStatus(
        `Imported history cleared (${body.listens_removed ?? 0} listens removed).`,
      );
    } else {
      setStatus("Could not clear imported history.");
    }
  } catch {
    setStatus("Could not clear imported history — network error.");
  }
}