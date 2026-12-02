"""Check the desktop interface's process handling without a display or Tk.

Loads src/gui.py against minimal stand-in tkinter modules, then runs its Job class
against a built binary: success, failure, cancellation and the hard-kill fallback.
Linux and macOS only (uses pgrep and process groups).

Usage: python3 scripts/gui_check.py path/to/youtube-storage
"""
import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time

sys.dont_write_bytecode = True  # don't leave __pycache__ in src/
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BINARY = os.path.abspath(sys.argv[1])
STUBS = {
    "__init__.py": "class Tk: pass\nclass StringVar: pass\n",
    "ttk.py": "class Frame: pass\n",
    "filedialog.py": "",
    "messagebox.py": "",
}


def load_gui(stub_root):
    package = os.path.join(stub_root, "tkinter")
    os.makedirs(package)
    for name, text in STUBS.items():
        with open(os.path.join(package, name), "w") as handle:
            handle.write(text)
    sys.path.insert(0, stub_root)
    spec = importlib.util.spec_from_file_location("gui", os.path.join(ROOT, "src", "gui.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def check(condition, message):
    print(("ok   " if condition else "FAIL ") + message)
    if not condition:
        sys.exit(1)


def ffmpeg_running():
    return subprocess.run(["pgrep", "-x", "ffmpeg"], capture_output=True).returncode == 0


def started(gui, args):
    """Start a job the way the GUI does: wait() runs at once in a worker thread."""
    job = gui.Job(BINARY, args, "pw")
    result = []
    worker = threading.Thread(target=lambda: result.append(job.wait()))
    worker.start()
    return job, worker, result


def main():
    work = tempfile.mkdtemp()
    try:
        gui = load_gui(os.path.join(work, "stubs"))
        os.chdir(work)

        check(gui.suggest_output("/a/docs", True) == "/a/docs.mp4", "folder suggests docs.mp4")
        check(gui.suggest_output("/a/clip.MP4", True) == "/a/clip-backup.mp4",
              "an .mp4 source doesn't suggest itself as the output")
        check(gui.suggest_output("/v/backup.mp4", False) == "/v/backup-restored", "restore folder name")
        check(gui.warnings("Warning: the passphrase has only 2 characters.\nWarning: skipped 1 link or "
                           "special file; only regular files and folders are backed up:\n  \"/a/b\"\n")
              == 'Warning: skipped 1 link or special file; only regular files and folders are backed up:\n  "/a/b"',
              "the window shows warnings, except the passphrase one it already asked about")

        with open("note.txt", "w") as handle:
            handle.write("hello\n")
        job = gui.Job(BINARY, ["compress", "--file", "note.txt", "--output", "note.mp4",
                               "--passphrase-stdin"], "pw")
        check(job.wait() == "" and os.path.exists("note.mp4"), "compress succeeds")
        os.makedirs("linked")
        with open("linked/real.txt", "w") as handle:
            handle.write("kept\n")
        os.symlink("real.txt", "linked/alias")
        job = gui.Job(BINARY, ["compress", "--file", "linked", "--output", "linked.mp4",
                               "--passphrase-stdin"], "pw")
        check(job.wait() == "" and "skipped 1 link or special file" in job.warnings and "alias" in job.warnings,
              "a skipped link succeeds with a warning the window can show")
        for index, (label, arguments) in enumerate(gui.VIDEO_SIZES.items()):
            job = gui.Job(BINARY, ["compress", "--file", "note.txt", "--output", f"size{index}.mp4",
                                   "--passphrase-stdin", *arguments], "pw")
            check(job.wait() == "", f"video size {label!r} is accepted")
        error = gui.Job(BINARY, ["decompress", "--file", "note.mp4", "--output", "bad",
                                 "--passphrase-stdin"], "wrong").wait()
        check("incorrect passphrase" in error and not os.path.exists("bad"), "a wrong passphrase is reported")
        job = gui.Job(BINARY, ["decompress", "--file", "note.mp4", "--output", "good",
                               "--passphrase-stdin"], "pw")
        check(job.wait() == "" and open("good/note.txt").read() == "hello\n", "restore succeeds")

        with open("big.bin", "wb") as handle:
            handle.write(os.urandom(30_000_000))
        job, worker, result = started(gui, ["compress", "--file", "big.bin", "--output", "big.mp4",
                                            "--passphrase-stdin"])
        time.sleep(4)
        begin = time.time()
        job.cancel()
        worker.join()
        check(job.cancelled and "Cancelled" in result[0], f"cancel stops the job in {time.time() - begin:.2f}s")
        time.sleep(1)
        leftovers = [name for name in os.listdir(".") if name.startswith(".tmp") or name == "big.mp4"]
        check(not leftovers, f"cancel leaves no partial video {leftovers}")
        check(not ffmpeg_running(), "cancel leaves no FFmpeg running")

        job, worker, result = started(gui, ["compress", "--file", "big.bin", "--output", "big2.mp4",
                                            "--passphrase-stdin"])
        time.sleep(4)
        job.kill()
        worker.join()
        time.sleep(1)
        check(job.process.returncode == -9, "the hard-kill fallback stops the command")
        check(not ffmpeg_running(), "the hard-kill fallback also stops FFmpeg")
        print("gui_check: all checks passed")
    finally:
        os.chdir("/")
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
