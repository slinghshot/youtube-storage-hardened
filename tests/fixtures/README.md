# Compatibility fixtures

Small videos in every format older releases wrote. `scripts/compat.sh BINARY` restores each one and checks the exact files, so a change that breaks old backups fails CI. Never regenerate these with a newer build: they are only useful because old code made them.

All of them except `v0.2-crafted` back up `source/docs` (`note.txt` and `sub/data.txt`).

| Video | Format | Made by | Passphrase |
|---|---|---|---|
| `v2.mp4` | YTSTORE2 | release build of `3162dfb` (main before the review fixes), `printf … \| --passphrase-stdin` | `fixture-pass-2` |
| `v2-echo-newline.mp4` | YTSTORE2 | same build, `echo … \| --passphrase-stdin`, so the newline is part of the key | `fixture-pass-3` plus a newline |
| `v1.mp4` | YTSTORE1 | build of `a44e261`, passphrase typed at its prompt | `fixture-pass-1` |
| `v0.2-plain.mp4` | unencrypted ZIP | release 0.2.2 (`f73430f`), `compress --file docs` | none |
| `v0.2-password.mp4` | ZipCrypto ZIP | release 0.2.2, `--password` | ZIP password `fixture-zip-pw` |
| `v0.2-dot.mp4` | unencrypted ZIP | release 0.2.2, `compress --file .` inside `docs` (names start with `./`) | none |
| `v0.2-dotdot.mp4` | unencrypted ZIP | release 0.2.2, `compress --file ..` inside `docs/sub` (names start with `../`) | none |
| `v0.2-crafted.mp4` | unencrypted ZIP | `scripts/make_fixture_video.py`: `docs\win.txt`, `C:\drive\x.txt`, `kernel/aux.c`, `/abs/root.txt` and the hostile `a/../../escape.txt` | none |

Release 0.2.2 was built in the `rust:1-bookworm` Docker image, since its compression libraries need a C compiler.
