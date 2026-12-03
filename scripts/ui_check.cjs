// Browser test of the web page: logs in, backs up three files, downloads the video, restores
// it through the Restore tab and checks the restored files, failing on any console error or
// CSP violation. Screenshots go to the work folder.
//
// Needs Node and Playwright with Chromium (not run in CI). Usage:
//   PLAYWRIGHT_CORE=/path/to/node_modules/playwright-core node scripts/ui_check.cjs BINARY
const path = require("path");
const fs = require("fs");
const os = require("os");
const { spawn, execFileSync } = require("child_process");
const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright-core");

const binary = path.resolve(process.argv[2]);
const password = "ui check password";
const work = fs.mkdtempSync(path.join(os.tmpdir(), "ui-check-"));
const problems = [];

function startServer() {
  const state = path.join(work, "state");
  fs.mkdirSync(state, { mode: 0o700 });
  const env = { ...process.env, STATE_DIRECTORY: state };
  execFileSync(binary, ["--passphrase-stdin", "web", "--set-password"], { input: password, env });
  const server = spawn(binary, ["web", "--listen", "127.0.0.1:0"], { env });
  return new Promise((resolve, reject) => {
    server.stderr.once("data", (line) => {
      const match = /http:\/\/127\.0\.0\.1:(\d+)/.exec(String(line));
      if (match) resolve({ server, url: `http://127.0.0.1:${match[1]}` });
      else reject(new Error(`server did not start: ${line}`));
    });
  });
}

(async () => {
  fs.mkdirSync(path.join(work, "src"));
  fs.writeFileSync(path.join(work, "src", "notes.txt"), "hello from the browser check\n");
  fs.writeFileSync(path.join(work, "src", "data.bin"), require("crypto").randomBytes(200000));
  fs.writeFileSync(path.join(work, "src", "photo.jpg"), require("crypto").randomBytes(50000));
  const { server, url } = await startServer();
  const browser = await chromium.launch();
  const context = await browser.newContext({ acceptDownloads: true, viewport: { width: 1100, height: 800 } });
  const page = await context.newPage();
  page.on("console", (message) => {
    if (message.type() === "error") problems.push(`console: ${message.text()}`);
  });
  page.on("pageerror", (error) => problems.push(`page error: ${error.message}`));

  await page.goto(url);
  await page.waitForSelector("#login:not([hidden])");
  await page.screenshot({ path: path.join(work, "1-login.png") });
  await page.fill("#login-password", "wrong");
  await page.click("#login-form button");
  await page.waitForFunction(() => document.getElementById("login-error").textContent.length > 0);
  console.log("wrong password message:", await page.textContent("#login-error"));
  // The deliberate wrong password above logs a 401; count problems from here on.
  problems.length = 0;
  await page.fill("#login-password", password);
  await page.click("#login-form button");
  await page.waitForSelector("#app:not([hidden])");

  // Create a backup of three files.
  const files = ["notes.txt", "data.bin", "photo.jpg"].map((name) => path.join(work, "src", name));
  await page.setInputFiles("#pick-files", files);
  await page.waitForFunction(() => document.getElementById("chosen").textContent.startsWith("3 files"));
  await page.selectOption("#video-size", "720p");
  await page.fill("#backup-passphrase", "a long enough passphrase");
  await page.fill("#backup-confirm", "a long enough passphrase");
  await page.screenshot({ path: path.join(work, "2-backup-form.png"), fullPage: true });
  await page.click("#backup-start");
  await page.waitForSelector("#tab-jobs:not([hidden])");
  await page.waitForSelector(".job .job-state[data-state=\"done\"]", { timeout: 300000 });
  await page.screenshot({ path: path.join(work, "3-jobs-backup-done.png"), fullPage: true });
  const [videoDownload] = await Promise.all([
    page.waitForEvent("download"),
    page.click(".job .job-download"),
  ]);
  const video = path.join(work, "downloaded.mp4");
  await videoDownload.saveAs(video);
  console.log("video download name:", videoDownload.suggestedFilename(), fs.statSync(video).size, "bytes");

  // Restore it.
  await page.click("nav [data-tab=restore]");
  await page.setInputFiles("#restore-video", video);
  await page.fill("#restore-passphrase", "a long enough passphrase");
  await page.screenshot({ path: path.join(work, "4-restore-form.png"), fullPage: true });
  await page.click("#restore-start");
  await page.waitForSelector("#tab-jobs:not([hidden])");
  await page.waitForFunction(
    () => document.querySelectorAll(".job .job-state[data-state=\"done\"]").length === 2,
    null, { timeout: 300000 });
  await page.click(".job:first-child .job-log summary");
  await page.screenshot({ path: path.join(work, "5-jobs-restore-done.png"), fullPage: true });
  const [zipDownload] = await Promise.all([
    page.waitForEvent("download"),
    page.click(".job:first-child .job-download"),
  ]);
  const zip = path.join(work, "restored.zip");
  await zipDownload.saveAs(zip);
  console.log("restore download name:", zipDownload.suggestedFilename(), fs.statSync(zip).size, "bytes");

  // The Download video tab refuses links that aren't YouTube's.
  await page.click("nav [data-tab=download]");
  await page.fill("#download-link", "https://example.com/video");
  await page.click("#download-start");
  await page.waitForFunction(() => document.getElementById("download-status").textContent.includes("YouTube"));
  // That refusal is a 400 the browser logs; it's expected.
  problems.splice(0, problems.length, ...problems.filter((p) => !p.includes("400")));
  await page.screenshot({ path: path.join(work, "6-download-tab.png"), fullPage: true });

  // Narrow screen.
  await page.setViewportSize({ width: 390, height: 800 });
  await page.click("nav [data-tab=backup]");
  await page.screenshot({ path: path.join(work, "7-mobile.png"), fullPage: true });
  await page.click("nav [data-tab=jobs]");
  await page.screenshot({ path: path.join(work, "8-mobile-jobs.png"), fullPage: true });

  await browser.close();
  server.kill();
  execFileSync("python3", ["-I", "-c", `
import sys, zipfile
z = zipfile.ZipFile(sys.argv[1])
for name in ("notes.txt", "data.bin", "photo.jpg"):
    assert z.read(name) == open(sys.argv[2] + "/" + name, "rb").read(), name
`, zip, path.join(work, "src")]);
  console.log("restored files match; screenshots in", work);
  if (problems.length) {
    console.log("PROBLEMS:\n" + problems.join("\n"));
    process.exit(1);
  }
  console.log("ui_check: ok");
})().catch((error) => {
  console.error("FAIL:", error.message);
  process.exit(1);
});
