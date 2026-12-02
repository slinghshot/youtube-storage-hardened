"""Desktop frontend embedded in the youtube-storage executable."""
import os
import queue
import signal
import subprocess
import sys
import threading
import tkinter as tk
from pathlib import Path
from tkinter import filedialog, messagebox, ttk

# Seconds to wait for a cancelled command to clean up before killing it outright.
CANCEL_GRACE = 15
# Video sizes offered when creating a backup, and the arguments for each. 4K survives
# YouTube's re-encoding best: it gets the highest bitrates, and lower versions still decode.
VIDEO_SIZES = {
    "4K (most robust)": ["--resolution", "2160p"],
    "4K dense (4× the data, less margin)": ["--resolution", "2160p", "--dense"],
    "1080p": ["--resolution", "1080p"],
    "720p": ["--resolution", "720p"],
}
# Shorter passphrases need confirmation when creating a backup (the CLI warns below this).
RECOMMENDED_PASSPHRASE = 12


def suggest_output(source, create):
    """Default output for a chosen source: a new video, or a new restore folder."""
    path = Path(source)
    if create:
        name = path.stem + ("-backup.mp4" if path.suffix.lower() == ".mp4" else ".mp4")
    else:
        name = path.stem + "-restored"
    return str(path.with_name(name))


def warnings(stderr):
    """The warning lines (and their indented details) from a command's error output."""
    lines, keep = [], False
    for line in stderr.splitlines():
        # The window already asked about a short passphrase before starting.
        if line.startswith("Warning: the passphrase"):
            keep = False
        elif line.startswith("Warning:"):
            keep = True
        elif not line.startswith("  "):
            keep = False
        if keep:
            lines.append(line)
    return "\n".join(lines[:40])


class Job:
    """One CLI command, in its own process group. Cancelling sends SIGTERM so the command
    stops FFmpeg and removes its partial output; kill() is the fallback if it doesn't stop."""

    def __init__(self, executable, args, secret):
        self.cancelled = False
        self.process = subprocess.Popen([executable, *args], stdin=subprocess.PIPE,
                                        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                                        start_new_session=True)
        self.secret = secret
        # Warnings printed by a command that succeeded, such as skipped links.
        self.warnings = ""

    def wait(self):
        """Run to completion. Returns an error message, or "" on success."""
        try:
            _, stderr = self.process.communicate(self.secret.encode("utf-8"))
        except (OSError, ValueError) as exc:
            return str(exc)
        finally:
            self.secret = ""
        if self.process.returncode == 0:
            self.warnings = warnings(stderr.decode("utf-8", "replace"))
            return ""
        return stderr[-3000:].decode("utf-8", "replace").strip() or "The operation failed."

    def cancel(self):
        self.cancelled = True
        try:
            self.process.send_signal(signal.SIGTERM)
        except OSError:
            self.kill()

    def kill(self):
        if self.process.poll() is not None:
            return
        try:
            os.killpg(self.process.pid, signal.SIGKILL)
        except OSError:
            pass


class BackupForm(ttk.Frame):
    def __init__(self, parent, create, start):
        super().__init__(parent, padding=20)
        self.create = create
        self.start = start
        self.columnconfigure(1, weight=1)
        self.source = tk.StringVar()
        self.output = tk.StringVar()
        self.audio = tk.StringVar()
        self.temp = tk.StringVar()
        self.size = tk.StringVar(value=next(iter(VIDEO_SIZES)))
        self.secret = tk.StringVar()
        self.confirm = tk.StringVar()
        self.field(0, "Source" if create else "Backup video", self.source)
        picks = ttk.Frame(self)
        picks.grid(row=0, column=2, padx=(8, 0))
        ttk.Button(picks, text="File…", command=self.pick_file).pack(side="left")
        if create:
            ttk.Button(picks, text="Folder…", command=self.pick_folder).pack(side="left")
        self.field(1, "Output video" if create else "New restore folder", self.output)
        ttk.Button(self, text="Choose…", command=self.pick_output).grid(row=1, column=2, sticky="w", padx=8)
        if create:
            self.field(2, "Soundtrack (optional)", self.audio)
            ttk.Button(self, text="Choose…", command=self.pick_audio).grid(row=2, column=2, sticky="w", padx=8)
            ttk.Label(self, text="Video size").grid(row=3, column=0, sticky="w", padx=(0, 14), pady=7)
            ttk.Combobox(self, textvariable=self.size, values=list(VIDEO_SIZES), state="readonly",
                         width=40).grid(row=3, column=1, sticky="w", pady=7)
        self.field(4, "Temporary folder (optional)", self.temp)
        ttk.Button(self, text="Choose…", command=self.pick_temp).grid(row=4, column=2, sticky="w", padx=8)
        self.field(5, "Passphrase", self.secret, masked=True)
        if create:
            self.field(6, "Confirm passphrase", self.confirm, masked=True)
        self.action = ttk.Button(self, text="Create backup" if create else "Restore files", command=self.submit)
        self.action.grid(row=7, column=1, sticky="w", pady=(16, 0))

    def field(self, row, title, variable, masked=False):
        ttk.Label(self, text=title).grid(row=row, column=0, sticky="w", padx=(0, 14), pady=7)
        ttk.Entry(self, textvariable=variable, show="*" if masked else "", width=42).grid(
            row=row, column=1, sticky="ew", pady=7)

    def select_source(self, value):
        if value:
            self.source.set(value)
            self.output.set(suggest_output(value, self.create))

    def pick_file(self):
        self.select_source(filedialog.askopenfilename(title="Choose a file"))

    def pick_folder(self):
        self.select_source(filedialog.askdirectory(title="Choose a folder to back up"))

    def pick_output(self):
        if self.create:
            # The command never overwrites, so don't let the dialog offer to replace a file.
            value = filedialog.asksaveasfilename(title="Choose a new output video", defaultextension=".mp4",
                                                 filetypes=[("MP4 video", "*.mp4")], confirmoverwrite=False)
        else:
            if not self.source.get():
                messagebox.showinfo("Choose the video first", "Choose the backup video, then the restore location.")
                return
            parent = filedialog.askdirectory(title="Choose the parent of the new restore folder")
            value = str(Path(parent) / Path(suggest_output(self.source.get(), False)).name) if parent else ""
        if value:
            self.output.set(value)

    def pick_audio(self):
        value = filedialog.askopenfilename(title="Choose a soundtrack",
            filetypes=[("Audio files", "*.wav *.mp3 *.flac *.m4a *.aac *.ogg"), ("All files", "*")])
        if value:
            self.audio.set(value)

    def pick_temp(self):
        value = filedialog.askdirectory(title="Choose a folder for the temporary archive")
        if value:
            self.temp.set(value)

    def submit(self):
        secret = self.secret.get()
        if not self.source.get() or not self.output.get() or not secret:
            messagebox.showerror("Missing information", "Choose the source and destination and enter a passphrase.")
            return
        if self.create and secret != self.confirm.get():
            messagebox.showerror("Passphrase mismatch", "Enter the same passphrase in both fields.")
            return
        if self.create and len(secret) < RECOMMENDED_PASSPHRASE and not messagebox.askyesno(
                "Short passphrase",
                f"The passphrase has only {len(secret)} characters. Anyone who downloads the video can "
                f"try to guess it offline. Use at least {RECOMMENDED_PASSPHRASE}, for example several "
                "random words.\n\nCreate the backup with this passphrase anyway?",
                icon="warning", default="no"):
            return
        if os.path.lexists(self.output.get()):
            messagebox.showerror("Destination exists", "Choose a new output path.")
            return
        args = ["compress" if self.create else "decompress", "--file", self.source.get(),
                "--output", self.output.get(), "--passphrase-stdin"]
        if self.create:
            args.extend(VIDEO_SIZES[self.size.get()])
        if self.create and self.audio.get():
            args.extend(["--audio", self.audio.get()])
        if self.temp.get():
            args.extend(["--temp-dir", self.temp.get()])
        self.secret.set("")
        self.confirm.set("")
        self.start(args, secret, self.output.get())


def main(executable):
    root = tk.Tk()
    root.title("YouTube Storage")
    root.minsize(640, 400)
    outer = ttk.Frame(root, padding=16)
    outer.pack(expand=True, fill="both")
    notebook = ttk.Notebook(outer)
    notebook.pack(expand=True, fill="both")
    results = queue.Queue()
    status = tk.StringVar(value="")
    state = {"job": None, "closing": False}

    def finish():
        try:
            error, destination = results.get_nowait()
        except queue.Empty:
            root.after(150, finish)
            return
        job = state["job"]
        state["job"] = None
        progress.stop()
        cancel_button.state(["disabled"])
        for form in forms:
            form.action.state(["!disabled"])
        if state["closing"]:
            root.destroy()
            return
        if job.cancelled:
            status.set("Cancelled")
        elif error:
            status.set("Operation failed")
            messagebox.showerror("Backup operation failed", error)
        else:
            status.set("Saved to " + destination)
            if job.warnings:
                messagebox.showwarning("Finished with warnings", job.warnings)

    def start(args, secret, destination):
        if state["job"]:
            return
        try:
            job = Job(executable, args, secret)
        except OSError as exc:
            messagebox.showerror("Backup operation failed", str(exc))
            return
        state["job"] = job
        for form in forms:
            form.action.state(["disabled"])
        cancel_button.state(["!disabled"])
        status.set("Creating video…" if args[0] == "compress" else "Restoring files…")
        progress.start()
        threading.Thread(target=lambda: results.put((job.wait(), destination)), daemon=True).start()
        root.after(150, finish)

    def cancel():
        job = state["job"]
        if job and not job.cancelled:
            job.cancel()
            cancel_button.state(["disabled"])
            status.set("Cancelling…")
            root.after(CANCEL_GRACE * 1000, job.kill)

    forms = [BackupForm(notebook, True, start), BackupForm(notebook, False, start)]
    for form, title in zip(forms, ["Create backup", "Restore backup"]):
        notebook.add(form, text=title)
    progress = ttk.Progressbar(outer, mode="indeterminate")
    progress.pack(fill="x", pady=(12, 4))
    bottom = ttk.Frame(outer)
    bottom.pack(fill="x")
    ttk.Label(bottom, textvariable=status, wraplength=480).pack(side="left", anchor="w")
    cancel_button = ttk.Button(bottom, text="Cancel", command=cancel)
    cancel_button.pack(side="right")
    cancel_button.state(["disabled"])

    def close():
        if not state["job"]:
            root.destroy()
        elif messagebox.askyesno("Operation in progress", "Cancel the current operation and close?"):
            state["closing"] = True
            cancel()

    root.protocol("WM_DELETE_WINDOW", close)
    root.mainloop()


if __name__ == "__main__":
    main(sys.argv[1])
