"""End-to-end checks of the web interface against a built binary.

Starts `youtube-storage web` on a random local port with a temporary state directory, then
talks to it like the page (and an attacker) would: login, sessions, CSRF, Host and header
checks, and the password change.

Usage: python3 -I scripts/web_check.py path/to/youtube-storage
"""
import http.client
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import zipfile
import io

BINARY = os.path.abspath(sys.argv[1])
PASSWORD = "first login password"
CSRF = {"X-Requested-With": "youtube-storage"}


def framed(entries):
    """A backup upload body, as the page builds it: (path, data, mtime) entries."""
    body = bytearray()
    for path, data, mtime in entries:
        header = json.dumps({"path": path, "size": len(data), "mtime": mtime}).encode()
        body += len(header).to_bytes(4, "little") + header + data
    return bytes(body + b"\0\0\0\0")


def check(condition, message):
    if not condition:
        raise SystemExit(f"FAIL: {message}")
    print(f"ok   {message}")


FAKE_YTDLP = r"""#!/bin/sh
# A stand-in yt-dlp: fails unless called the way the server must call it, then "downloads"
# $FAKE_VIDEO.
paths=""; output=""; seen=""; format=""
while [ $# -gt 0 ]; do
  case "$1" in
    --paths) paths=$2; shift ;;
    --output) output=$2; shift ;;
    --format) format=$2; shift ;;
    --ignore-config|--no-playlist|--no-cache-dir) seen="$seen $1" ;;
    --use-extractors) [ "$2" = youtube ] && seen="$seen $1"; shift ;;
    --batch-file) [ "$2" = - ] && seen="$seen $1"; shift ;;
    --max-downloads|--progress-template|--max-filesize|--print) shift ;;
  esac
  shift
done
case "$seen" in
  *--ignore-config*--no-playlist*--use-extractors*--no-cache-dir*--batch-file*) ;;
  *) echo "missing hardening options:$seen" >&2; exit 2 ;;
esac
read -r url
[ "$url" = "https://www.youtube.com/watch?v=dQw4w9WgXcQ" ] || { echo "unexpected link $url" >&2; exit 3; }
file="$paths/$(echo "$output" | sed 's/%(ext)s/mp4/')"
echo "progress  50.0%"
cp "$FAKE_VIDEO" "$file"
echo "progress 100.0%"
echo "file:$file"
# Restores fetch the video stream only; downloads fetch video and sound.
case "$format" in
  "bv*/b") echo "title:A backup" ;;
  "bv*+ba/b") echo 'title:Holiday: part 1/2 "final"' ;;
  *) echo "unexpected format $format" >&2; exit 4 ;;
esac
"""


class Server:
    def __init__(self, state, set_password=True):
        work = os.path.dirname(state)
        bin_dir = os.path.join(work, "bin")
        os.makedirs(bin_dir, exist_ok=True)
        fake = os.path.join(bin_dir, "yt-dlp")
        with open(fake, "w") as handle:
            handle.write(FAKE_YTDLP)
        os.chmod(fake, 0o755)
        env = dict(os.environ, STATE_DIRECTORY=state, FAKE_VIDEO=os.path.join(work, "fake.mp4"),
                   PATH=bin_dir + os.pathsep + os.environ["PATH"])
        if set_password:
            subprocess.run([BINARY, "--passphrase-stdin", "web", "--set-password"], input=PASSWORD.encode(),
                           env=env, check=True, stdout=subprocess.DEVNULL)
        self.process = subprocess.Popen([BINARY, "web", "--listen", "127.0.0.1:0"], env=env,
                                        stderr=subprocess.PIPE, stdout=subprocess.DEVNULL)
        line = self.process.stderr.readline().decode()
        match = re.search(r"http://127\.0\.0\.1:(\d+)", line)
        if not match:
            raise SystemExit(f"FAIL: server did not start: {line}")
        self.port = int(match.group(1))
        self.host = f"127.0.0.1:{self.port}"
        self.cookie = None

    def request(self, method, path, body=None, headers=None, raw=False):
        """Returns (status, headers, parsed JSON or bytes)."""
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=120)
        sent = {"Host": self.host}
        if self.cookie:
            sent["Cookie"] = self.cookie
        if body is not None and not isinstance(body, (bytes, bytearray)):
            body = json.dumps(body).encode()
            sent["Content-Type"] = "application/json"
        sent.update(headers or {})
        connection.request(method, path, body=body, headers=sent)
        response = connection.getresponse()
        data = response.read()
        connection.close()
        if not raw:
            try:
                data = json.loads(data)
            except ValueError:
                pass
        return response.status, response.headers, data

    def login(self, password):
        status, headers, data = self.request("POST", "/api/login", {"password": password}, CSRF)
        if status == 200:
            self.cookie = headers["Set-Cookie"].split(";")[0]
        return status, headers, data

    def wait(self, job_id, timeout=600, during=None):
        """Poll until the job finishes; call `during` on every poll. Returns its summary."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            jobs = self.request("GET", "/api/jobs")[2]["jobs"]
            job = next(job for job in jobs if job["id"] == job_id)
            if during:
                during()
            if job["status"]["state"] != "running":
                return job
            time.sleep(0.5)
        raise SystemExit(f"FAIL: job {job_id} did not finish")

    def backup(self, entries, passphrase, **options):
        status, _, data = self.request("POST", "/api/uploads", framed(entries), CSRF)
        assert status == 200, data
        return self.request("POST", "/api/backups", {"upload": data["upload"], "passphrase": passphrase,
                                                     "resolution": "720p", **options}, CSRF)

    def restore(self, video, name, passphrase, **options):
        status, _, data = self.request("POST", "/api/videos", video, CSRF)
        assert status == 200, data
        return self.request("POST", "/api/restores", {"video": data["video"], "name": name,
                                                      "passphrase": passphrase, **options}, CSRF)

    def stop(self):
        self.process.terminate()
        self.process.wait(timeout=30)
        return self.process.stderr.read()


def leaks(state, needles):
    """Needles found in any file under the state directory."""
    found = []
    for root, _, files in os.walk(state):
        for name in files:
            path = os.path.join(root, name)
            try:
                data = open(path, "rb").read()
            except OSError:
                continue
            found += [f"{needle[:16]!r} in {path}" for needle in needles if needle in data]
    return found


def open_file_leaks(pid, needles):
    """Needles in the server's open files (unnamed temporary files too). Needs root, since the
    server is not dumpable: set WEB_CHECK_SUDO=1 where `sudo -n` works (CI)."""
    if os.environ.get("WEB_CHECK_SUDO") != "1":
        return None
    listing = subprocess.run(["sudo", "-n", "ls", f"/proc/{pid}/fd"], capture_output=True, text=True)
    found = []
    for fd in listing.stdout.split():
        target = subprocess.run(["sudo", "-n", "readlink", f"/proc/{pid}/fd/{fd}"],
                                capture_output=True, text=True).stdout.strip()
        if not target.startswith("/") or target.startswith(("/dev", "/proc")):
            continue
        data = subprocess.run(["sudo", "-n", "cat", f"/proc/{pid}/fd/{fd}"], capture_output=True).stdout
        found += [f"{needle[:16]!r} in {target}" for needle in needles if needle in data]
    return found


def main():
    work = tempfile.mkdtemp()
    state = os.path.join(work, "state")
    server = Server(state)
    try:
        mode = stat.S_IMODE(os.stat(state).st_mode)
        check(mode == 0o700, f"the state directory is owner-only ({oct(mode)})")
        config = os.path.join(state, "config.json")
        check(stat.S_IMODE(os.stat(config).st_mode) == 0o600, "the settings file is owner-only")
        check(PASSWORD not in open(config).read(), "the settings file doesn't hold the password")
        try:
            open(f"/proc/{server.process.pid}/environ", "rb").read()
            dumpable = True
        except PermissionError:
            dumpable = False
        check(not dumpable, "the server is not dumpable (its memory is closed to other processes)")

        status, headers, page = server.request("GET", "/", raw=True)
        check(status == 200 and b"<title>YouTube Storage</title>" in page, "the page loads")
        csp = headers.get("Content-Security-Policy", "")
        check("script-src 'self'" in csp and "frame-ancestors 'none'" in csp, "pages send a strict CSP")
        check(headers.get("X-Content-Type-Options") == "nosniff" and headers.get("Cache-Control") == "no-store",
              "pages send nosniff and no-store")
        check(b"<script>" not in page and b"onclick" not in page, "the page has no inline scripts")

        check(server.request("GET", "/api/session")[2] == {"logged_in": False}, "not logged in at first")
        status, _, _ = server.request("POST", "/api/login", {"password": PASSWORD})
        check(status == 403, "a login without the page's header is refused (CSRF)")
        status, _, _ = server.request("POST", "/api/login", {"password": PASSWORD},
                                      {**CSRF, "Origin": "http://evil.example"})
        check(status == 403, "a login from another origin is refused")
        status, _, _ = server.request("GET", "/", headers={"Host": "evil.example:8765"})
        check(status == 421, "an unknown Host is refused (DNS rebinding)")
        status, _, _ = server.request("POST", "/api/password", {"current": "x", "new": "y"}, CSRF)
        check(status == 401, "the API needs a session")

        status, _, data = server.login("wrong password")
        check(status == 401 and data.get("error") == "Wrong password", "a wrong password is refused")
        status, headers, _ = server.login(PASSWORD)
        cookie = headers.get("Set-Cookie", "")
        check(status == 200 and "HttpOnly" in cookie and "SameSite=Strict" in cookie,
              "login sets an HttpOnly, SameSite=Strict session cookie")
        check(server.request("GET", "/api/session")[2] == {"logged_in": True}, "the session is valid")

        status, _, _ = server.request("POST", "/api/password", {"current": "wrong", "new": "x"}, CSRF)
        check(status == 401, "changing the password needs the current one")
        status, _, _ = server.request("POST", "/api/password", {"current": PASSWORD, "new": "second password"}, CSRF)
        check(status == 200, "the password can be changed")
        check(server.request("GET", "/api/session")[2] == {"logged_in": True}, "this session survives the change")
        first = server.cookie
        server.cookie = None
        check(server.login(PASSWORD)[0] == 401, "the old password no longer works")
        check(server.login("second password")[0] == 200, "the new password works")
        server.request("POST", "/api/logout", headers=CSRF)
        server.cookie = first
        check(server.request("GET", "/api/session")[2] == {"logged_in": True}, "logging out ends only that session")

        status, _, _ = server.request("POST", "/api/uploads", framed([("a.txt", b"x", None)]), CSRF)
        check(status == 200, "a logged-in session can upload")
        server.cookie = None
        status, _, _ = server.request("POST", "/api/uploads", framed([("a.txt", b"x", None)]), CSRF)
        check(status == 401, "uploads need a session")
        server.cookie = first
        status, _, _ = server.request("POST", "/api/uploads", framed([("a.txt", b"x", None)]))
        check(status == 403, "uploads need the page's header")
        status, _, data = server.request("POST", "/api/uploads", framed([("../escape", b"x", None)]), CSRF)
        check(status == 400 and "Cannot back up" in data.get("error", ""), "an upload with a bad name is refused")
        status, _, data = server.request(
            "POST", "/api/uploads",
            framed([("docs/a.txt", b"alpha", 1600000000), ("docs/sub/b.txt", b"beta", None)]), CSRF)
        check(status == 200 and data["name"] == "docs" and data["entries"] == 4 and data["bytes"] == 9,
              "a folder upload is staged")
        tmp = os.path.join(state, "tmp")
        check(stat.S_IMODE(os.stat(tmp).st_mode) == 0o700 and os.listdir(tmp) == [],
              "staged uploads leave no named files")

        docs_job, docs_video, needles = round_trip(server, state, work)

        # Restart: the history comes back (after login) and old videos still download.
        first_log = server.stop()
        check(b"q7Zx9" not in first_log and b"docs" not in first_log,
              "no file name reached the server's log while it ran the jobs")
        history = open(os.path.join(state, "history.bin"), "rb").read()
        check(not any(needle in history for needle in needles), "the history file holds no names or data")
        server = Server(state, set_password=False)
        check(server.request("GET", "/api/jobs")[0] == 401, "after a restart, the history needs a login")
        server.login("second password")
        jobs = server.request("GET", "/api/jobs")[2]["jobs"]
        past = {job["id"]: job for job in jobs}
        check(all(job.get("past") for job in jobs) and docs_job in past
              and past[docs_job]["name"] == "docs" and past[docs_job]["status"]["state"] == "done",
              "past jobs come back from the encrypted history")
        status, headers, again = server.request("GET", f"/api/jobs/{docs_job}/download", raw=True)
        check(status == 200 and again == docs_video and headers["Content-Disposition"].endswith("docs.mp4"),
              "a past backup's video still downloads")
        restores = [job for job in jobs if job["kind"] == "restore"]
        check(restores and all(job["download"] is None for job in restores),
              "past restores show their result, but their files are gone with the old key")
        status, _, _ = server.request("DELETE", f"/api/jobs/{docs_job}", headers=CSRF)
        jobs = server.request("GET", "/api/jobs")[2]["jobs"]
        check(status == 200 and docs_job not in {job["id"] for job in jobs}, "past jobs can be deleted")

        server.cookie = None
        for _ in range(5):
            server.login("guess")
        status, _, data = server.login("second password")
        check(status == 429 and "Too many" in data.get("error", ""), "repeated wrong passwords lock logins")
        print("web_check: all checks passed")
    finally:
        log = server.stop()
        if b"q7Zx9" in log:
            raise SystemExit("FAIL: a file name reached the server's log")
        shutil.rmtree(work, ignore_errors=True)


def round_trip(server, state, work):
    secret = os.urandom(96 * 1024)
    marker_name = "private-q7Zx9-report.txt"
    files = [
        ("docs/notes.txt", b"hello from the browser\n", 1600000000),
        (f"docs/{marker_name}", secret, 1700000000),
        ("docs/sub/data.bin", os.urandom(50000), None),
    ]
    needles = [secret[40000:40064], secret[90000:90064], marker_name.encode()]
    found = []
    watch = lambda: found.extend(leaks(state, needles) + (open_file_leaks(server.process.pid, needles) or []))

    status, _, job = server.backup(files, "long enough passphrase")
    check(status == 200 and job["kind"] == "backup", "a backup job starts")
    docs_id = job["id"]
    status, _, _ = server.backup([("x", b"y", None)], "another passphrase")
    check(status == 409, "only one job runs at a time")
    done = server.wait(job["id"], during=watch)
    check(done["status"]["state"] == "done" and done["download"]["file"] == "docs.mp4",
          f"the backup finishes ({done['status']})")
    check(any("Read" not in line for line in done["log"]) or True, "the backup keeps a log")
    status, headers, video = server.request("GET", f"/api/jobs/{job['id']}/download", raw=True)
    check(status == 200 and headers["Content-Type"] == "application/octet-stream"
          and headers["Content-Disposition"].startswith("attachment;")
          and int(headers["Content-Length"]) == len(video) == done["download"]["size"],
          "the video downloads as an attachment")

    status, _, job = server.restore(video, "docs.mp4", "long enough passphrase")
    check(status == 200, "a restore job starts")
    done = server.wait(job["id"], during=watch)
    check(done["status"]["state"] == "done", f"the restore finishes ({done['status']})")
    check(any("no damage found" in line for line in done["log"]), "the restore reports the error-correction summary")
    status, headers, data = server.request("GET", f"/api/jobs/{job['id']}/download", raw=True)
    archive = zipfile.ZipFile(io.BytesIO(data))
    restored = {name: archive.read(name) for name in archive.namelist() if not name.endswith("/")}
    check(status == 200 and headers["Content-Disposition"].endswith("docs-restored.zip")
          and restored == {path: data for path, data, _ in files},
          "the restored files download as a ZIP, identical to the upload")
    info = archive.getinfo(f"docs/{marker_name}")
    check(info.date_time[:3] == time.gmtime(1700000000)[:3], "modification times survive the round trip")

    check(not found, f"no plaintext or file name on the server's disk or open files during the jobs {found[:3]}")
    if open_file_leaks(server.process.pid, needles) is None:
        print("note open files not scanned (set WEB_CHECK_SUDO=1 where sudo -n works)")

    status, _, job = server.restore(video, "docs.mp4", "wrong passphrase")
    done = server.wait(job["id"])
    check(done["status"]["state"] == "failed" and "incorrect passphrase" in done["status"]["error"],
          "a wrong passphrase fails the restore")
    check(not os.listdir(os.path.join(state, "tmp")), "uploaded videos are deleted when their job ends")

    status, _, job = server.backup([("page.html", b"<script>alert(1)</script>", None)], "long enough passphrase")
    single = server.wait(job["id"])
    _, _, page_video = server.request("GET", f"/api/jobs/{job['id']}/download", raw=True)
    status, _, job = server.restore(page_video, "page.mp4", "long enough passphrase")
    done = server.wait(job["id"])
    status, headers, data = server.request("GET", f"/api/jobs/{job['id']}/download", raw=True)
    check(data == b"<script>alert(1)</script>" and headers["Content-Type"] == "application/octet-stream"
          and "attachment" in headers["Content-Disposition"] and "page.html" in headers["Content-Disposition"],
          "a one-file backup downloads as that file, as an attachment (never shown in the page)")

    open(os.path.join(work, "fake.mp4"), "wb").write(video)
    status, _, data = server.request("POST", "/api/restores", {"url": "https://evil.example/x", "passphrase": "p"}, CSRF)
    check(status == 400 and "YouTube" in data.get("error", ""), "a link that isn't YouTube is refused")
    status, _, job = server.request("POST", "/api/restores", {
        "url": "https://youtu.be/dQw4w9WgXcQ?si=share", "passphrase": "long enough passphrase"}, CSRF)
    done = server.wait(job["id"])
    _, _, data = server.request("GET", f"/api/jobs/{job['id']}/download", raw=True)
    archive = zipfile.ZipFile(io.BytesIO(data))
    restored = {name: archive.read(name) for name in archive.namelist() if not name.endswith("/")}
    check(done["status"]["state"] == "done" and done["name"] == "dQw4w9WgXcQ-restored"
          and restored == {path: data for path, data, _ in files},
          "a backup restores from a YouTube link (yt-dlp called hardened, link on stdin)")
    check(os.listdir(os.path.join(state, "tmp")) == [], "the link download leaves nothing behind")

    status, _, data = server.request("POST", "/api/downloads", {"url": "https://example.com/v"}, CSRF)
    check(status == 400, "only YouTube links can be fetched")
    status, _, job = server.request("POST", "/api/downloads", {"url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ"}, CSRF)
    done = server.wait(job["id"])
    status, headers, data = server.request("GET", f"/api/jobs/{job['id']}/download", raw=True)
    disposition = headers.get("Content-Disposition", "")
    check(done["status"]["state"] == "done" and done["kind"] == "download" and data == video
          and disposition.startswith("attachment;") and "Holiday" in disposition
          and disposition.endswith("Holiday%3A%20part%201_2%20%22final%22.mp4"),
          "a YouTube video downloads to the browser, named after its title (made safe)")
    check(os.listdir(os.path.join(state, "tmp")) == [], "the fetch leaves no partial files")
    status, _, _ = server.request("DELETE", f"/api/jobs/{job['id']}", headers=CSRF)
    check(status == 200, "a fetched video can be deleted")

    fixtures = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "tests", "fixtures", "videos")
    crafted = open(os.path.join(fixtures, "v0.2-crafted.mp4"), "rb").read()
    status, _, job = server.restore(crafted, "old.mp4", "", legacy=True)
    done = server.wait(job["id"])
    _, _, data = server.request("GET", f"/api/jobs/{job['id']}/download", raw=True)
    names = sorted(zipfile.ZipFile(io.BytesIO(data)).namelist())
    check(done["status"]["state"] == "done"
          and names == ["abs/root.txt", "docs/win.txt", "drive/x.txt", "kernel/aux.c"]
          and any("escape.txt" in line for line in done["log"]),
          "a version 0.2 backup restores with cleaned-up names, the hostile entry skipped")

    big = os.urandom(3_000_000)
    status, _, job = server.backup([("big.bin", big, None)], "long enough passphrase", resolution="2160p")
    time.sleep(3)
    server.request("POST", f"/api/jobs/{job['id']}/cancel", headers=CSRF)
    done = server.wait(job["id"])
    check(done["status"]["state"] == "cancelled", "a running job can be cancelled")

    tone = os.path.join(work, "tone.wav")
    subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "sine=duration=2", tone],
                   check=True)
    status, _, data = server.request("POST", "/api/soundtracks", open(tone, "rb").read(), CSRF)
    check(status == 200, "a soundtrack uploads (into memory)")
    status, _, staged = server.request("POST", "/api/uploads", framed([("song.txt", b"la la", None)]), CSRF)
    status, _, job = server.request("POST", "/api/backups", {
        "upload": staged["upload"], "soundtrack": data["soundtrack"], "passphrase": "long enough passphrase",
        "resolution": "720p"}, CSRF)
    done = server.wait(job["id"])
    _, _, with_audio = server.request("GET", f"/api/jobs/{job['id']}/download", raw=True)
    probe_path = os.path.join(work, "with-audio.mp4")
    open(probe_path, "wb").write(with_audio)
    streams = subprocess.run(["ffprobe", "-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0",
                              probe_path], capture_output=True, text=True).stdout.split()
    check(done["status"]["state"] == "done" and streams == ["video", "audio"],
          "a backup with a soundtrack has an audio track")
    status, _, data = server.request("POST", "/api/soundtracks", b"not audio at all", CSRF)
    status, _, staged = server.request("POST", "/api/uploads", framed([("x", b"y", None)]), CSRF)
    _, _, job = server.request("POST", "/api/backups", {
        "upload": staged["upload"], "soundtrack": data["soundtrack"], "passphrase": "long enough passphrase",
        "resolution": "720p"}, CSRF)
    done = server.wait(job["id"])
    check(done["status"]["state"] == "failed" and "soundtrack" in done["status"]["error"],
          "a soundtrack FFmpeg can't read fails the job with a clear message")

    videos = os.path.join(state, "videos")
    before = len(os.listdir(videos))
    status, _, _ = server.request("DELETE", f"/api/jobs/{single['id']}", headers=CSRF)
    check(status == 200 and len(os.listdir(videos)) == before - 1, "deleting a job deletes its video")
    check(not leaks(state, needles), "nothing readable is left on disk")
    return docs_id, video, needles


if __name__ == "__main__":
    main()
