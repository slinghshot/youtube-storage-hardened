"use strict";

// Every state-changing request carries this header; the server refuses requests without it.
const CSRF = { "X-Requested-With": "youtube-storage" };
const $ = (id) => document.getElementById(id);

async function api(method, path, body) {
  const options = { method, headers: { ...CSRF }, credentials: "same-origin" };
  if (body !== undefined) {
    options.headers["Content-Type"] = "application/json";
    options.body = JSON.stringify(body);
  }
  const response = await fetch(path, options);
  let data = {};
  try {
    data = await response.json();
  } catch {
    // Not JSON: keep the status text.
  }
  if (response.status === 401 && path !== "/api/login") {
    show("login");
  }
  if (!response.ok) {
    throw new Error(data.error || response.statusText);
  }
  return data;
}

// Upload with progress (fetch can't report upload progress).
function upload(path, body, onProgress) {
  return new Promise((resolve, reject) => {
    const request = new XMLHttpRequest();
    request.open("POST", path);
    request.setRequestHeader("X-Requested-With", CSRF["X-Requested-With"]);
    request.upload.onprogress = (event) => onProgress(event.loaded, event.total);
    request.onload = () => {
      let data = {};
      try {
        data = JSON.parse(request.responseText);
      } catch {
        // Not JSON.
      }
      if (request.status === 401) {
        show("login");
      }
      if (request.status >= 200 && request.status < 300) {
        resolve(data);
      } else {
        reject(new Error(data.error || request.statusText || "The upload failed"));
      }
    };
    request.onerror = () => reject(new Error("The upload failed: the connection dropped"));
    request.send(body);
  });
}

function size(bytes) {
  const units = ["bytes", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1000;
    unit += 1;
  }
  return unit === 0 ? `${value} bytes` : `${value.toFixed(1)} ${units[unit]}`;
}

function show(view) {
  $("login").hidden = view !== "login";
  $("app").hidden = view !== "app";
  if (view === "login") {
    $("login-password").focus();
  }
}

let currentTab = "backup";

function selectTab(name) {
  currentTab = name;
  for (const button of document.querySelectorAll("nav [data-tab]")) {
    if (button.dataset.tab === name) {
      button.setAttribute("aria-current", "page");
    } else {
      button.removeAttribute("aria-current");
    }
  }
  for (const tab of document.querySelectorAll(".tab")) {
    tab.hidden = tab.id !== `tab-${name}`;
  }
  if (name === "jobs") {
    refreshJobs();
  }
}

// ---- Login, logout, settings -------------------------------------------------------------

$("login-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const button = event.submitter;
  button.disabled = true;
  $("login-error").textContent = "";
  try {
    await api("POST", "/api/login", { password: $("login-password").value });
    $("login-password").value = "";
    show("app");
    refreshJobs();
  } catch (error) {
    $("login-error").textContent = error.message;
  } finally {
    button.disabled = false;
  }
});

$("logout").addEventListener("click", async () => {
  await api("POST", "/api/logout").catch(() => {});
  show("login");
});

for (const button of document.querySelectorAll("nav [data-tab]")) {
  button.addEventListener("click", () => selectTab(button.dataset.tab));
}

$("password-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const status = $("password-status");
  if ($("password-new").value !== $("password-confirm").value) {
    status.textContent = "The new passwords differ.";
    return;
  }
  status.textContent = "Changing…";
  try {
    await api("POST", "/api/password", {
      current: $("password-current").value,
      new: $("password-new").value,
    });
    event.target.reset();
    status.textContent = "Password changed. Other sessions were logged out.";
  } catch (error) {
    status.textContent = error.message;
  }
});

// ---- Choosing files ------------------------------------------------------------------------

// Each entry: { path: "folder/sub/file.txt", file: File }.
let chosen = [];

function showChosen() {
  const total = chosen.reduce((sum, entry) => sum + entry.file.size, 0);
  $("chosen").textContent = chosen.length
    ? `${chosen.length} file${chosen.length === 1 ? "" : "s"}, ${size(total)}`
    : "Nothing chosen yet.";
  $("clear-files").hidden = chosen.length === 0;
}

function addFiles(entries) {
  const seen = new Set(chosen.map((entry) => entry.path));
  for (const entry of entries) {
    if (!seen.has(entry.path)) {
      seen.add(entry.path);
      chosen.push(entry);
    }
  }
  showChosen();
}

$("pick-files").addEventListener("change", (event) => {
  addFiles([...event.target.files].map((file) => ({ path: file.name, file })));
  event.target.value = "";
});

$("pick-folder").addEventListener("change", (event) => {
  addFiles([...event.target.files].map((file) => ({ path: file.webkitRelativePath || file.name, file })));
  event.target.value = "";
});

$("clear-files").addEventListener("click", () => {
  chosen = [];
  showChosen();
});

// Dropped folders are read recursively through the File System API.
function readEntry(entry) {
  return new Promise((resolve) => {
    if (entry.isFile) {
      entry.file(
        (file) => resolve([{ path: entry.fullPath.replace(/^\//, ""), file }]),
        () => resolve([]),
      );
    } else if (entry.isDirectory) {
      const reader = entry.createReader();
      const all = [];
      const next = () =>
        reader.readEntries(async (batch) => {
          if (batch.length === 0) {
            const nested = await Promise.all(all.map(readEntry));
            resolve(nested.flat());
          } else {
            all.push(...batch);
            next();
          }
        }, () => resolve([]));
      next();
    } else {
      resolve([]);
    }
  });
}

const drop = $("drop");
drop.addEventListener("dragover", (event) => {
  event.preventDefault();
  drop.classList.add("over");
});
drop.addEventListener("dragleave", () => drop.classList.remove("over"));
drop.addEventListener("drop", async (event) => {
  event.preventDefault();
  drop.classList.remove("over");
  const entries = [...event.dataTransfer.items]
    .map((item) => item.webkitGetAsEntry && item.webkitGetAsEntry())
    .filter(Boolean);
  if (entries.length) {
    const files = await Promise.all(entries.map(readEntry));
    addFiles(files.flat());
  } else {
    addFiles([...event.dataTransfer.files].map((file) => ({ path: file.name, file })));
  }
});

// The upload body: per file, a little-endian u32 header length, a JSON header and the
// file's bytes; a zero length ends it. Blobs made of files are read lazily, not into memory.
function framed(entries) {
  const encoder = new TextEncoder();
  const parts = [];
  for (const { path, file } of entries) {
    const header = encoder.encode(JSON.stringify({
      path,
      size: file.size,
      mtime: Math.floor(file.lastModified / 1000),
    }));
    const length = new Uint8Array(4);
    new DataView(length.buffer).setUint32(0, header.length, true);
    parts.push(length, header, file);
  }
  parts.push(new Uint8Array(4));
  return new Blob(parts);
}

// ---- Create backup -------------------------------------------------------------------------

$("backup-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const status = $("backup-status");
  const progress = $("backup-progress");
  const passphrase = $("backup-passphrase").value;
  if (!chosen.length) {
    status.textContent = "Choose some files or a folder first.";
    return;
  }
  if (passphrase !== $("backup-confirm").value) {
    status.textContent = "The passphrases differ.";
    return;
  }
  if ([...passphrase].length < 12 && !window.confirm(
    `The passphrase has only ${[...passphrase].length} characters. Anyone who finds the video can ` +
    "try to guess it offline. Use at least 12, for example several random words.\n\n" +
    "Create the backup with this passphrase anyway?")) {
    return;
  }
  const [resolution, dense] = $("video-size").value.split(" ");
  const button = $("backup-start");
  button.disabled = true;
  progress.hidden = false;
  progress.value = 0;
  status.textContent = "Uploading…";
  try {
    const staged = await upload("/api/uploads", framed(chosen), (done, total) => {
      progress.value = total ? done / total : 0;
      status.textContent = `Uploading… ${Math.round((100 * done) / (total || 1))}%`;
    });
    let soundtrack;
    const audio = $("soundtrack").files[0];
    if (audio) {
      status.textContent = "Uploading the soundtrack…";
      soundtrack = (await upload("/api/soundtracks", audio, () => {})).soundtrack;
    }
    status.textContent = "Starting the backup…";
    await api("POST", "/api/backups", {
      upload: staged.upload,
      soundtrack,
      passphrase,
      resolution,
      dense: dense === "dense",
      fps: Number($("fps").value),
    });
    event.target.reset();
    chosen = [];
    showChosen();
    status.textContent = "";
    selectTab("jobs");
  } catch (error) {
    status.textContent = error.message;
  } finally {
    button.disabled = false;
    progress.hidden = true;
  }
});

// ---- Restore -------------------------------------------------------------------------------

const restoreSource = () => document.querySelector("input[name=restore-source]:checked").value;
for (const radio of document.querySelectorAll("input[name=restore-source]")) {
  radio.addEventListener("change", () => {
    $("restore-file-field").hidden = restoreSource() !== "file";
    $("restore-link-field").hidden = restoreSource() !== "link";
  });
}

$("restore-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const status = $("restore-status");
  const progress = $("restore-progress");
  const fromLink = restoreSource() === "link";
  const video = $("restore-video").files[0];
  const link = $("restore-link").value.trim();
  const legacy = $("restore-legacy").checked;
  if (fromLink ? !link : !video) {
    status.textContent = fromLink ? "Paste the video's YouTube link." : "Choose the backup video first.";
    return;
  }
  if (!legacy && !$("restore-passphrase").value) {
    status.textContent = "Enter the backup's passphrase.";
    return;
  }
  const number = (id) => ($(id).value ? Number($(id).value) : undefined);
  const button = $("restore-start");
  button.disabled = true;
  progress.hidden = false;
  progress.value = 0;
  try {
    let source;
    if (fromLink) {
      source = { url: link };
    } else {
      status.textContent = "Uploading the video…";
      const uploaded = await upload("/api/videos", video, (done, total) => {
        progress.value = total ? done / total : 0;
        status.textContent = `Uploading the video… ${Math.round((100 * done) / (total || 1))}%`;
      });
      source = { video: uploaded.video, name: video.name };
    }
    status.textContent = "Starting the restore…";
    const maxMb = number("restore-max-mb");
    await api("POST", "/api/restores", {
      ...source,
      passphrase: $("restore-passphrase").value,
      legacy,
      zip_password: $("restore-zip-password").value || undefined,
      max_restore_bytes: maxMb === undefined ? undefined : maxMb * 1000 * 1000,
      max_entries: number("restore-max-entries"),
    });
    event.target.reset();
    status.textContent = "";
    selectTab("jobs");
  } catch (error) {
    status.textContent = error.message;
  } finally {
    button.disabled = false;
    progress.hidden = true;
  }
});

// ---- Download a YouTube video -----------------------------------------------------------------

$("download-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const status = $("download-status");
  const button = $("download-start");
  button.disabled = true;
  status.textContent = "Starting…";
  try {
    await api("POST", "/api/downloads", { url: $("download-link").value.trim() });
    event.target.reset();
    status.textContent = "";
    selectTab("jobs");
  } catch (error) {
    status.textContent = error.message;
  } finally {
    button.disabled = false;
  }
});

// ---- Jobs ----------------------------------------------------------------------------------

const KINDS = { backup: "Backup", restore: "Restore", download: "YouTube download" };

const STATES = { running: "Running", done: "Done", failed: "Failed", cancelled: "Cancelled" };
let polling = null;

function renderJob(job) {
  let item = document.querySelector(`[data-job="${CSS.escape(job.id)}"]`);
  if (!item) {
    item = $("job-template").content.firstElementChild.cloneNode(true);
    item.dataset.job = job.id;
    item.querySelector(".job-cancel").addEventListener("click", () =>
      api("POST", `/api/jobs/${job.id}/cancel`).then(refreshJobs).catch(() => {}));
    item.querySelector(".job-delete").addEventListener("click", () => {
      if (window.confirm("Delete this job and its download?")) {
        api("DELETE", `/api/jobs/${job.id}`).then(refreshJobs).catch((error) => window.alert(error.message));
      }
    });
  }
  const state = job.status.state;
  item.querySelector(".job-name").textContent = job.name;
  const when = new Date(job.created * 1000).toLocaleString([], { dateStyle: "medium", timeStyle: "short" });
  item.querySelector(".job-kind").textContent = `${KINDS[job.kind] || job.kind} · ${when}`;
  const pill = item.querySelector(".job-state");
  pill.textContent = STATES[state] || state;
  pill.dataset.state = state;
  const progress = item.querySelector(".job-progress");
  progress.hidden = state !== "running";
  progress.max = job.total || 1;
  if (job.total) {
    progress.value = job.done;
  } else {
    progress.removeAttribute("value");
  }
  let phase = "";
  if (state === "running") {
    if (job.phase.startsWith("Downloading") && job.total) {
      phase = `${job.phase}: ${job.done}%`;
    } else if (job.total) {
      phase = `${job.phase}: frame ${job.done} of ${job.total}`;
    } else {
      phase = job.phase;
    }
  }
  item.querySelector(".job-phase").textContent = phase;
  item.querySelector(".job-error").textContent = job.status.error || "";
  const log = item.querySelector(".job-log");
  log.hidden = job.log.length === 0;
  log.querySelector("pre").textContent = job.log.join("\n");
  const download = item.querySelector(".job-download");
  download.hidden = !job.download;
  if (job.download) {
    download.href = `/api/jobs/${job.id}/download`;
    download.textContent = `Download ${job.download.file} (${size(job.download.size)})`;
  }
  item.querySelector(".job-cancel").hidden = state !== "running";
  item.querySelector(".job-delete").hidden = state === "running";
  return item;
}

async function refreshJobs() {
  let data;
  try {
    data = await api("GET", "/api/jobs");
  } catch {
    return;
  }
  const list = $("jobs");
  const items = data.jobs.map(renderJob);
  list.replaceChildren(...items);
  $("jobs-empty").hidden = items.length > 0;
  const running = data.jobs.filter((job) => job.status.state === "running").length;
  const badge = $("jobs-badge");
  badge.hidden = running === 0;
  badge.textContent = running ? String(running) : "";
  clearTimeout(polling);
  if (running || currentTab === "jobs") {
    polling = setTimeout(refreshJobs, running ? 1000 : 5000);
  }
}

// ---- Start ---------------------------------------------------------------------------------

api("GET", "/api/session")
  .then((session) => {
    show(session.logged_in ? "app" : "login");
    selectTab("backup");
    if (session.logged_in) {
      refreshJobs();
    }
  })
  .catch(() => show("login"));
