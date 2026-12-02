"use strict";

// Every state-changing request carries this header; the server refuses requests without it.
const HEADERS = { "X-Requested-With": "youtube-storage" };

async function api(method, path, body) {
  const options = { method, headers: { ...HEADERS }, credentials: "same-origin" };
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

const $ = (id) => document.getElementById(id);

function show(view) {
  $("login").hidden = view !== "login";
  $("app").hidden = view !== "app";
  if (view === "login") {
    $("login-password").focus();
  }
}

function selectTab(name) {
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
  window.dispatchEvent(new CustomEvent("tab", { detail: name }));
}

$("login-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const button = event.submitter;
  button.disabled = true;
  $("login-error").textContent = "";
  try {
    await api("POST", "/api/login", { password: $("login-password").value });
    $("login-password").value = "";
    show("app");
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

api("GET", "/api/session")
  .then((session) => {
    show(session.logged_in ? "app" : "login");
    selectTab(document.querySelector("nav [data-tab]").dataset.tab);
  })
  .catch(() => show("login"));
