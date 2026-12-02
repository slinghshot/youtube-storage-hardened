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


class Server:
    def __init__(self, state):
        env = dict(os.environ, STATE_DIRECTORY=state)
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

    def stop(self):
        self.process.terminate()
        self.process.wait(timeout=30)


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

        server.cookie = None
        for _ in range(5):
            server.login("guess")
        status, _, data = server.login("second password")
        check(status == 429 and "Too many" in data.get("error", ""), "repeated wrong passwords lock logins")
        print("web_check: all checks passed")
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
