# Security report: mcsync

- **Date:** 2026-12-25, updated 2026-12-27 for version 0.1.1 and 2026-12-31 for versions 0.1.2 and 0.1.3
- **Version / commit:** 0.1.0, branch `feat/easier-setup`, before the first release (the commit with this report, which also has the fixes below)
- **Verdict:** **SHIP** (policy: block on Medium and above)

## Summary
This check covers everything that changed since `main`: packs moved from git to the sync server, computers connect with a pairing code, world uploads go up in parts, and there are a new app window, a setup script for the server and builds on GitHub. The dependencies and the older code that these parts use were checked again too.

There are no findings of Medium or above. Four Low points were fixed on the way.

**Update for 0.1.1:** the automatic checks were repeated, and everything that changed after the first check was reviewed: where the launchers keep their instances, the Quit item on the Mac, the new license, and a button that opens this repo in the browser (the address is fixed in the app). There is one new Low point (`zbus`), and the verdict stays the same.

**Update for 0.1.2:** mods that can't be downloaded anywhere are now stored on the server, and the other computers get them from there. That change was reviewed, and nothing new was found in it. The automatic checks were repeated too. Two new warnings about the D-Bus libraries came out on 2026-12-29, and fixed versions of those libraries are in 0.1.2 now. The verdict stays the same.

**Update for 0.1.3:** the far view of Distant Horizons is not uploaded anymore, and every computer keeps its own one when it downloads a world. That change was reviewed, and nothing new was found in it. The automatic checks were repeated, and the programs still consist of the same libraries as in 0.1.2. The verdict stays the same.

| Severity | Found | Open after fixes |
|---|---|---|
| Critical | 0 | 0 |
| High | 0 | 0 |
| Medium | 0 | 0 |
| Low / Info | 10 | 5 |

## Findings (Medium and above first)
None.

## Low / Info
Fixed:
- The app's `save_settings` command could change the server address while the login of the old server stayed in the keychain. A script running in the app window could have used that to send the login to another server. No way to run such a script was found (strict CSP, text is only set with `textContent`). Now only pairing changes the server.
- Uploaded files were not written out to disk before the database referred to them. A power cut on the server could have left a damaged world or pack file that other computers can't use.
- The git backup of packs didn't mention that mod settings can contain passwords or server addresses. The settings window and the README now ask for a private repo.
- `git2` 0.20: RUSTSEC-2026-0183, -0184 and -0706 (unsound functions that mcsync doesn't call). Updated to 0.22.
- `zbus` 5.19.0 and `zvariant` 5.15.1 (RUSTSEC-2026-0724, -0740 and -0741, rated Medium): other programs on the same computer can cut a program off from D-Bus or make it use a lot of memory. Low here, because only Tauri's Linux version contains them, and that is not built or released. Updated to 5.19.2 and 5.15.2 in version 0.1.2, and the programs for Windows and Mac and the server still consist of the same parts as before (`cargo tree --target`).

Open:
- Every connected computer can add mods for all the others, and mods are programs. This is how the app works, so a pairing code or a device token has to be treated like a password. The README says so. `mcsync-server revoke` disconnects a computer. Since 0.1.2 the file of a mod can also come from the server itself. That gives a connected computer (or somebody who controls the server) nothing new, because a pack could already point to any file on GitHub.
- The apps are not signed by Microsoft or Apple, so nobody vouches for a download except this repo. Releases include `SHA256SUMS.txt`.
- `glib` 0.18 (RUSTSEC-2024-0429, GHSA-wrw7-89jp-8q8g): only in Tauri's Linux version, which is not built or released.
- Unmaintained: `chrono` (RUSTSEC-2026-0543), `proc-macro-error` (build time), `zbus_names`, `zvariant`, `zvariant_derive` (only with `zbus`). No known vulnerabilities. Watch upstream.
- Docker base images are pinned to a version, not to a digest.

The secret scanner reports three places in `app/index.html` (two of them in the history). They are names of form fields, not secrets.

## Notes, not introduced by this release
- `reveal_path` in the app shows any existing path that contains a folder called `.mcsync-backups` or `.mcsync-backup`, also outside of an instance. It only opens the file manager and doesn't read or change anything.
- Files uploaded for a map or pack that never gets a revision are not deleted. Only a connected computer can do this, and it only costs disk space.

## Coverage
| Check | Tool / source | Ran? | Notes |
|---|---|---|---|
| Rust dependencies | cargo audit 0.23.0 | yes | 1716 advisories, updated 2026-12-31: 0 vulnerabilities, 6 warnings (all listed above) |
| Python dependencies | pip-audit | n.a. | no Python |
| Node dependencies | npm audit --package-lock-only | yes | 0 vulnerabilities |
| Secrets (working tree + history) | scan_secrets.py --history | yes | 3 hits, all names of form fields |
| Changes since `main` (`184f393`) | git diff + manual | yes | There was no release yet, so `main` was the base. 41 files reviewed, without tests. 12 candidates checked: file paths, pack ids, world names and map folders from the server; download addresses in a pack; upload paths on the server; guessing or reusing a pairing code; SQL built from table names; `save_settings`; opening folders from the window; inputs of the setup script; inputs of the GitHub workflow. 11 are blocked by checks in the code. `save_settings` needs a script in the window first, so it is listed as Low (and fixed) |
| Changes since `v0.1.1` | git diff + manual | yes | 6 source files. Checked: names of stored files, hashes that are used as file names, files whose content doesn't match, where a file is put, files made for other launchers, sizes, and the git backup. All are blocked by checks in the code, and tests cover wrong files and wrong names |
| Changes since `v0.1.2` | git diff + manual | yes | 3 source files. Checked: where the far view files are moved to and what is deleted there (their paths come from the computer's own copy of the world, and a downloaded world can't contain links), and reading the seed out of a downloaded world (at most 64 MB are unpacked, and the number is only compared). Both stay inside the world's folder |
| Own code review | manual | yes | every server route, every place that writes, moves or deletes files, archive and download checks, logins and pairing. No subprocesses, no `unsafe`, no `innerHTML` or `eval` |
| Docker / config | manual | yes | distroless image without root, port only on 127.0.0.1, `read_only`, `cap_drop: ALL`, `no-new-privileges`. `setup.sh` checks its input and writes `.env` readable only for its owner |
| Web app | manual | yes | JSON API, login on every `/v1` route except pairing, size limits on every route, `nosniff`, `no-store` |
| Desktop (Tauri) | manual | yes | strict CSP, no remote content, `withGlobalTauri: false`, `freezePrototype`, only `core:event:default` granted, stored secrets are never sent to the window |
| CI / release | manual | yes | actions pinned by commit, read-only token except for the release job, no event data in scripts, no secrets, checksums, the installed app is tested before a release |

## Not checked
- Big uploads through a real Cloudflare Tunnel. Connecting through one works, but the tests of uploads use a stand-in with the same limits.
- The real game, the Modrinth App and CurseForge on a real install, and real Xaero folders. (Prism Launcher packs and JourneyMap maps were tested with copies of real ones.) Unknown formats are never merged, and replaced files are backed up.
- The Mac app was only tested by a script on GitHub's machines, not used by a person.

## Earlier check
The check on 2026-12-16 found 2 High and 4 Medium, all of them outdated dependencies, and all were fixed before anything was released. Two details in that report were wrong: it was made with cargo audit 0.23.0 (not 0.22), and 19 files had changed (not 14).
