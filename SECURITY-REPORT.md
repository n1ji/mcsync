# Security report: mcsync

- **Date:** 2026-12-16
- **Version / commit:** 0.1.0, branch `feat/journeymap-sync` (scanned at `1ffee96`; fixes in the following commit), pre-release
- **Verdict:** **SHIP** after fixes (policy: block on Medium and above). The initial scan was **DON'T SHIP** (2 High, 4 Medium, counting the open Dependabot `cookie` alert). All six are fixed in this pass and were re-checked with `cargo audit` and `npm audit`.

## Summary
Checked the Rust workspace (core, CLI, axum server, Tauri app) and the TypeScript frontend:
- dependency advisories (cargo audit, npm audit)
- secrets in the working tree and git history
- a close review of everything changed since `main`, mainly the new JourneyMap/Xaero map sync
- spot checks of the older trust boundaries
- the Docker/Compose and Tauri configs

The new map-sync code introduced no vulnerabilities. Every finding was an outdated dependency. The most important were `serde_json` (a stack overflow when parsing untrusted JSON, reachable through waypoint merging) and `libz-sys` (a heap overflow in libgit2's zlib, reachable through git fetches).

| Severity | Found | Open after fixes |
|---|---|---|
| Critical | 0 | 0 |
| High | 2 | 0 |
| Medium | 4 | 0 |
| Low / Info | 9 | 8 |

## Findings (Medium and above first)

### [High] `serde_json` stack overflow on untrusted input (fixed)
- **Where:** `serde_json@1.0.154`, used by `core/src/maps.rs` `merge_json`
- **Advisory:** RUSTSEC-2026-0650 (also RUSTSEC-2026-0649 RawValue validation skip, RUSTSEC-2026-0659 non-UTF-8 error message; mcsync never uses `RawValue`)
- **Impact in this app:** waypoint files written by other devices are parsed into `serde_json::Value` during a map merge. A deeply nested file on the server, put there by any holder of a device token or by a compromised server, could crash the client during sync. Reachable.
- **Fix (applied):** `cargo update -p serde_json` to 1.0.157.

### [High] `libz-sys` heap buffer overflow (fixed)
- **Where:** `libz-sys@1.1.31` via `libgit2-sys` / `git2` (`core/src/git.rs`)
- **Advisory:** RUSTSEC-2026-0544
- **Impact in this app:** libgit2 inflates pack data fetched from the pack repo's remote. A malicious or compromised remote could send crafted compressed data. Reachable on every "Sync pack repo".
- **Fix (applied):** `cargo update -p libz-sys` to 1.1.33.

### [Medium] Vite dev-server remote code execution (fixed)
- **Where:** `vite@7.3.7` (`app/package.json`, dev dependency)
- **Advisory:** GHSA-p4f5-76q4-ffq7 / CVE-2026-140097 (Critical upstream, CVSS 9.1)
- **Impact in this app:** this only affects a Vite dev server that is exposed to the network (`--host` or `server.host`). `app/vite.config.ts` binds it to `localhost`, and shipped builds contain only static output, so it is not reachable as configured. Rated Medium per policy (vulnerable dependency, path probably not reachable).
- **Fix (applied):** `"vite": "^7.3.8"` in `app/package.json` and the lockfile updated. `npm audit` now reports 0 vulnerabilities.

### [Medium] Bundled SQLite vulnerability (fixed)
- **Where:** `libsqlite3-sys@0.30.1` via `rusqlite@0.32.1` (server DB, Modrinth App profile DB reader)
- **Advisory:** RUSTSEC-2026-0459 (C SQLite CVE-2026-119375; CVSS 4.0 AV:L, UI:P)
- **Impact in this app:** this needs a crafted database file to be opened. The server only opens its own DB. The client reads the Modrinth App's local DB. Exploiting it needs local write access to those files, so it is not remotely reachable.
- **Fix (applied):** workspace `rusqlite = "0.44"` (libsqlite3-sys 0.41.0). No code changes were needed. Tests pass.

### [Medium] `url` stack overflow in `Url::origin()` (fixed)
- **Where:** `url@2.5.8`
- **Advisory:** RUSTSEC-2026-0592
- **Impact in this app:** mcsync never calls `origin()`. Dependencies (reqwest) parse server-supplied redirect URLs, so this was rated Medium rather than dismissed.
- **Fix (applied):** `cargo update -p url` to 2.5.9.

### [Medium] `cookie` private-cookie nonce reuse (fixed, Dependabot alert)
- **Where:** `cookie@0.18.2` via `tauri`
- **Advisory:** GHSA-8wcq-xq25-7fhm
- **Impact in this app:** mcsync uses no private cookies, so this is not reachable.
- **Fix (applied):** `cargo update -p cookie --precise 0.18.3`.

## Low / Info
- *(fixed)* Yanked crates `serde`/`serde_core`/`serde_derive 1.0.229`, `pin-project-lite 0.2.17`, `async-executor 1.14.0`: updated to current releases.
- `git2@0.20.4`: RUSTSEC-2026-0183 / -0184, unsound `Remote::list` and `BlameHunk` APIs. mcsync calls neither (grep confirmed). No fixed git2 release yet.
- `glib@0.18.5` RUSTSEC-2024-0429: Linux GTK dependency of Tauri, unused API.
- Unmaintained transitive crates: `chrono` (RUSTSEC-2026-0543), `proc-macro-error` (build time), `zbus_names`, `zvariant`, `zvariant_derive` (Linux D-Bus via keyring/Tauri). Watch upstream.
- Map server: blobs uploaded to a map that never gets a manifest commit are never garbage-collected. Only an authenticated device can do this (disk use, not a vulnerability). Consider a periodic GC sweep.
- Map sync never propagates deletions (by design). A waypoint removed on one PC returns from another. Documented in the README.
- Secret scanner hits at `app/index.html:42,55` are form field names (`device-token`, `curseforge-api-key`), not values. False positive.
- Older public commits (`90b1a4c`..`7298b0a`) carry the author's personal email in their metadata. This is not a secret, but it is visible on the public repo.

## Notes, not introduced by this release
- `app/src-tauri/src/lib.rs` `reveal_path` allows revealing any existing path that contains a component named `.mcsync-backups` or the pack backup folder name, not only paths under an instance. Revealing only opens the file manager and does not read or change files. Low.

## Coverage
| Check | Tool / source | Ran? | Notes |
|---|---|---|---|
| Rust dependencies | cargo audit 0.22 | yes | advisory DB updated 2026-12-16 (1651 advisories); re-run after fixes: 0 vulnerabilities |
| Python dependencies | pip-audit | n.a. | no Python |
| Node dependencies | npm audit --package-lock-only | yes | re-run after fixes: 0 vulnerabilities |
| Secrets (working tree + history) | scan_secrets.py --history | yes | 4 hits, all form field names |
| Changes since `main` (`7298b0a`) | git diff + manual | yes | no release tag exists, so `main` (last pushed state) is the base. 14 code/config files reviewed. 6 candidates checked (map paths from the server → file writes; blob names → server writes; fetch hashes → server reads; new `reveal_path` root; map roots from settings; manifest JSON splice), 6 dropped: each is blocked by `valid_map_path`/`is_safe_component`, the sha256 format check, the symlink check, or serde serialisation |
| Own code review | manual | yes | path-taking handlers (map sync, world install, pack apply/export), deletions (`remove_dir_all`/`remove_file` sites), server auth and body limits, archive extraction, no subprocess/`unsafe`/`innerHTML`/`eval` in app code |
| Docker / config | manual | yes | distroless non-root image, multi-stage, port bound to 127.0.0.1, `read_only`, `cap_drop: ALL`, `no-new-privileges`, tunnel token from `.env` (git-ignored) |
| Web app | manual | yes | server is a JSON API: bearer auth on every `/v1` route, `nosniff`, `no-store`, per-route body limits |
| Desktop (Tauri) | manual | yes | strict CSP (no remote scripts, no `unsafe-eval`), `withGlobalTauri: false`, `freezePrototype`, only `core:event:default` granted, secrets never returned to the webview, UI uses `textContent` only |
| CI / release | manual | n.a. | no CI workflows or updater in the repo |

## Not checked
- The Docker image was not built or scanned (Docker isn't installed on the build machine).
- The JourneyMap / Xaero on-disk formats were not checked against a real install. Parsing is defensive (unknown formats are not merged).
- macOS build (only the Windows build was produced).
