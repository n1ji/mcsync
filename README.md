# mcsync

Keep Minecraft modpacks, configs, worlds and maps in sync across computers and across launchers.

- **Packs** (mods, resource/shader packs, `config/`, `options.txt`) live in a git repo as a
  launcher-neutral manifest. The manifest is a superset of Modrinth's `.mrpack` index, so any
  pack directory zipped up is a valid `.mrpack`.
- **Worlds** sync through a small self-hosted server (Docker) that stores versioned
  `tar.zst` snapshots and hands out a per-world lock, so two PCs never play the same world at once.
- **Maps** (JourneyMap, plus Xaero's Minimap / World Map) sync per world or server, separately
  from world saves, so maps of multiplayer servers sync too. No lock: tiles keep the newest copy,
  waypoints from every device are combined.
- **Cross-launcher**: export from one launcher, rebuild in another on a different PC.

By n1ji. MIT licensed.

## Supported launchers

| Launcher | Read | Create instance |
| --- | --- | --- |
| Prism Launcher | `instances/<name>/instance.cfg` + `mmc-pack.json` | Writes a ready instance |
| PineconeMC (Prism fork, formerly ElyPrismLauncher) | Same as Prism; data dir `PineconeMC` or `ElyPrismLauncher` | Writes a ready instance |
| Modrinth App | `profiles/<name>/` + `app.db` (read-only) | `.mrpack` to import |
| CurseForge | `Instances/<name>/minecraftinstance.json` | CurseForge modpack zip to import |

Default locations (all can be overridden in Settings):

| | Windows | macOS | Linux |
| --- | --- | --- | --- |
| Prism / PineconeMC | `%APPDATA%\PrismLauncher`, `%APPDATA%\PineconeMC`, `%APPDATA%\ElyPrismLauncher` | `~/Library/Application Support/<same names>` | `~/.local/share/<same names>`, Flatpak data dir |
| Modrinth App | `%APPDATA%\ModrinthApp` (or `com.modrinth.theseus`) | `~/Library/Application Support/ModrinthApp` | `~/.local/share/ModrinthApp` |
| CurseForge | `~\curseforge\minecraft\Instances` | `~/Documents/curseforge/minecraft/Instances` | n/a |

Prism's `InstanceDir=` setting (relocated instance folders) is respected.

**Why Modrinth and CurseForge get import files:** the Modrinth App keeps instance metadata in a
SQLite database whose schema changes often (2026 builds split it across `instances`,
`instance_content_sets`, `instance_files` and a shared content store). mcsync only ever opens it
read-only. CurseForge's `minecraftinstance.json` carries app-generated install data that is fragile
to hand-write. Both apps import their own pack formats reliably.

## How mods are resolved

1. Each jar is hashed. Modrinth is queried by sha512 (`POST /v2/version_files`) and project
   client/server sides are recorded.
2. CurseForge: IDs the CurseForge app already recorded are used directly. With an API key, the
   fingerprint endpoint (murmur2) fills in the rest.
3. Mods whose authors block third-party downloads, and that aren't on Modrinth, are marked
   **manual** and listed in the UI. Download those yourself on each PC.

Downloads are only accepted over https from `cdn.modrinth.com`, `edge.forgecdn.net`,
`mediafilez.forgecdn.net`, `github.com`, `raw.githubusercontent.com` and `gitlab.com`, and every
file is checked against its sha1 and sha512.

Never synced through git: worlds, logs, crash reports, caches, screenshots, account/auth files
(`accounts.json`, `launcher_profiles.json`, `usercache.json`...), and any file whose name contains
"token" or "credential".

## Safety

- mcsync never deletes files from an instance. Files that a pack update replaces or removes go
  to `<game dir>/.mcsync-backup/<timestamp>/`.
- Creating an instance never overwrites an existing folder; it picks a new name.
- Replacing a world first moves the old copy to `saves/.mcsync-backups/` (last 5 kept per world).
- World conflicts are never resolved silently (see below).
- Pack and world operations refuse to run while Minecraft is running from that instance.

---

## Setup

In short: run the server at home, give each computer its own token, install the app on each
computer and fill in Settings. You only do this once.

### 1. Deploy the world server

On the home server (Docker + Compose):

```bash
git clone https://github.com/n1ji/mcsync.git
cd mcsync
docker compose up -d --build
```

The container listens on `127.0.0.1:8080` only. Data (snapshots + SQLite) lives in the
`mcsync-data` volume. Settings via environment in `docker-compose.yml`:

| Variable | Default | Meaning |
| --- | --- | --- |
| `MCSYNC_KEEP_SNAPSHOTS` | 10 | Snapshots kept per world for rollback |
| `MCSYNC_LOCK_TTL` | 90 | Seconds a lock lives without a heartbeat |
| `MCSYNC_MAX_UPLOAD_MB` | 4096 | Max world snapshot size |
| `MCSYNC_TRUST_CF_HEADER` | false | Use `CF-Connecting-IP` for auth rate limiting |

### 2. Expose it with a Cloudflare Tunnel

The server assumes nothing about the network: every API call needs a device token, request sizes
are capped, and world ids are validated so they can't act as paths. Don't port-forward it;
publish it through a tunnel:

1. In the Cloudflare dashboard: Zero Trust > Networks > Tunnels > Create a tunnel.
2. Add a public hostname, e.g. `mcsync.example.com`, pointing to `http://mcsync:8080`.
3. Put the tunnel token in a `.env` file next to `docker-compose.yml` (it's gitignored):
   `CF_TUNNEL_TOKEN=...`
4. Start with the tunnel profile:

```bash
docker compose --profile tunnel up -d
```

When the server is reachable only through Cloudflare, set `MCSYNC_TRUST_CF_HEADER: "true"` so
rate limiting sees real client IPs. You can also put a Cloudflare Access policy in front, but
note that the desktop app authenticates with its own bearer token, not Access cookies.

### 3. Pair each device

Issue one token per device on the server. The token is printed once; only its hash is stored.

```bash
docker compose exec mcsync mcsync-server issue-token --device laptop
```

```bash
docker compose exec mcsync mcsync-server issue-token --device mac
```

Revoke a lost device with `mcsync-server revoke --device <name>`, and list devices with
`mcsync-server list-devices`.

Copy each token right away: it can't be shown again (issue a new one if you lose it). You'll
paste it into the app in step 6.

### 4. Create the pack repo

Create an empty **private** repo (e.g. `n1ji/mc-packs`) and put its URL under Settings >
Pack repo. SSH URLs use your SSH agent. HTTPS URLs use git's credential helper, or a
fine-grained token entered as "Git token".

Optional: a CurseForge API key (from console.curseforge.com) improves resolution of
CurseForge-only mods.

### 5. Install the app on each computer

- **Windows**: run `mcsync_<version>_x64-setup.exe` (or the `.msi`) from a GitHub release once one is
  published, or build it yourself with `cd app && npm ci && npx tauri build`; the installers end up in
  `target/release/bundle/`.
- **macOS**: build it on the Mac with the same commands (a Tauri app has to be built on the OS it
  runs on); the `.dmg` / `.app` ends up in `target/release/bundle/`.

### 6. Fill in Settings

Open **Settings** in the app on each computer:

| Setting | What to enter |
| --- | --- |
| Server URL | Your tunnel address, e.g. `https://mcsync.example.com` |
| Device token | This computer's token from step 3, then click **Test connection** |
| Pack repo URL | The repo from step 4 (plus a **Git token** if you use HTTPS and it's private) |
| CurseForge API key | Optional, improves matching of CurseForge-only mods |
| Launcher folders | Only if your launcher wasn't found, e.g. a portable or renamed PineconeMC install |
| Map sync | On by default; change the folders only if your maps don't show up (see [Map sync](#map-sync)) |
| Auto mode | Optional, see below |

Tokens and API keys are stored in the OS keychain (Windows Credential Manager / macOS Keychain),
never in the settings file.

---

## Using it

### Desktop app

Pick an instance in the list on the left. Instances from every detected launcher show up there.

**Playing: use Play (auto sync).** This is the button you'll use most:

1. mcsync downloads the latest version of each of the instance's worlds and locks them, so your
   other computer can't play them at the same time.
2. It merges the instance's maps.
3. You start Minecraft from your launcher as usual.
4. When you quit, it uploads your worlds, merges the maps again and releases the locks.

Locks stay alive while the game's java process runs and expire on their own if the app is
closed, so a crash never blocks the other computer for long.

**Auto mode** (Settings) does the same for linked instances even when you start the game straight
from your launcher, without pressing Play.

**Packs (mods and configs):**

- **Export to pack repo**: hash the mods, look them up on Modrinth / CurseForge, copy configs,
  commit. Do this on the computer where you set the pack up.
- **Sync pack repo**: commit, pull and push, so the other computer gets your changes.
- **Pull pack into instance**: update this instance from the repo (replaced files are backed up).
- **Move pack to launcher…**: rebuild the pack in another launcher, e.g. open a PineconeMC pack in
  the Modrinth App on your Mac. Prism/PineconeMC get a ready instance; Modrinth App/CurseForge get
  an import file, revealed in your file manager.

**Doing things by hand:**

- **Worlds**: per-world status (in sync / local changes / server newer / conflict) with **Pull** and
  **Push**.
- **Maps**: every JourneyMap / Xaero map folder of the instance with its sync state, a **Sync**
  button per map and **Sync maps** for all of them. Close Minecraft before syncing maps by hand.

**A typical first run across two computers:**

1. Computer A: **Export to pack repo**, then **Play** once so the worlds and maps reach the server.
2. Computer B: **Sync pack repo**, then **Move pack to launcher…** (or **Pull pack into instance**
   if the instance already exists), then **Play**.
3. From then on, just use **Play** on whichever computer you're at, and **Sync pack repo** after
   changing mods.

### Map sync

Map data lives in the instance, not in `saves/`, so it syncs as its own item per world or server
(`journeymap/data/sp/<world>`, `journeymap/data/mp/<server>`, `xaero/minimap/<world>`,
`xaero/world-map/<world>`, and the older `XaeroWaypoints/` and `XaeroWorldMap/`). Two PCs can
explore different areas at the same time, so instead of a lock it merges file by file:

- **Tiles and other map files**: the newer copy (by modification time) wins.
- **Waypoints**: the waypoints of both sides are combined and deduplicated by name + position.
  JourneyMap JSON waypoint files and Xaero's `waypoint:` text files are understood. A waypoint file
  in a format mcsync doesn't recognise keeps the newer copy and is reported.
- **Nothing is deleted**: a file or waypoint removed on one PC comes back from the other.
- **Backups**: before a merge overwrites any local file, the old copies are saved to
  `map-backups/<map id>/<time>.tar.zst` in the mcsync data folder (last 10 kept). Restore by
  extracting the archive into the map folder.
- Close Minecraft before syncing by hand; the map mod would otherwise overwrite merged files.

The folder names above were taken from the mods' usual layout, not checked on a real install,
and they change between mod versions. If your maps aren't listed, check where your version writes
them and set the folders in **Settings → Map sync** (or `mcsync config set journeymap-roots
journeymap/data`, comma-separated, relative to the instance's game folder).

### Conflicts

Each local world remembers the server version it came from. If the server moved on *and* your
copy changed, nothing is overwritten. You choose:

- **Keep server copy**: your local copy is moved to `saves/.mcsync-backups/`.
- **Keep local copy**: the server copy is downloaded to `saves/.mcsync-backups/`, then yours is
  uploaded. The server also keeps the old version in its history.
- **Cancel**.

### CLI

```text
mcsync detect                                   list launchers + instances
mcsync export --launcher pinecone --instance "Valhelsia 6" --commit
mcsync import --launcher prism --pack valhelsia-6
mcsync apply  --launcher modrinth --instance create --pack create
mcsync mrpack --pack valhelsia-6 -o valhelsia.mrpack
mcsync repo pull | push | status
mcsync worlds
mcsync pull-world --launcher prism --instance "Valhelsia 6" --world "New World" --lock
mcsync push-world --launcher prism --instance "Valhelsia 6" --world "New World" [--resolve keep-local|keep-server]
mcsync maps     --launcher prism --instance "Valhelsia 6"     list map folders + maps on the server
mcsync sync-maps --launcher prism --instance "Valhelsia 6" [--item "New World"]
mcsync config set server-url https://mcsync.example.com
mcsync config set map-sync true|false
mcsync config set journeymap-roots journeymap/data      (also xaero-minimap-roots, xaero-worldmap-roots)
mcsync config secret device-token               reads the token from stdin
```

`--launcher` accepts `prism`, `pinecone`, `modrinth`, `curseforge`; add `--data-dir` to point at a
specific install (e.g. a copy of an instance folder for testing).

---

## Development

```text
core/     launcher adapters, manifest, resolution, git, world archives, server client
cli/      `mcsync` command line
server/   axum world server, Dockerfile
app/      Tauri v2 app (src-tauri/ backend, src/ TypeScript frontend)
```

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cd app && npm install && npx tauri dev
cd app && npx tauri build
```

Adapter tests run against fixture instance folders in `core/tests/fixtures/`, copied to a temp dir
per test. A real-file check of the CurseForge fingerprint:

```bash
MCSYNC_CF_JAR=path/to/mod.jar MCSYNC_CF_FINGERPRINT=<packageFingerprint from minecraftinstance.json> cargo test -p mcsync-core -- --ignored
```

### Server API

All `/v1` routes need `Authorization: Bearer <device token>`.

| Method | Path | |
| --- | --- | --- |
| GET | `/health` | Liveness (no auth) |
| GET | `/v1/whoami` | Device name |
| GET | `/v1/worlds` | All worlds |
| GET | `/v1/worlds/{id}` | Version, history, lock |
| POST | `/v1/worlds/{id}/lock` | Acquire or refresh (409 if held by another device) |
| POST | `/v1/worlds/{id}/heartbeat` | Same as lock |
| DELETE | `/v1/worlds/{id}/lock` | Release |
| PUT | `/v1/worlds/{id}/snapshot?base_version=N[&force=true]` | Upload `tar.zst` (lock holder only; 409 `conflict` if N is stale) |
| GET | `/v1/worlds/{id}/snapshot[?version=N]` | Download (`x-world-version`, `x-sha256` headers) |
| GET | `/v1/maps` | All maps (revision, file count, size) |
| GET | `/v1/maps/{id}[?revision=N]` | Manifest: path -> sha256, size, mtime |
| POST | `/v1/maps/{id}/missing` | `{"shas": [...]}` -> which blobs the server lacks |
| POST | `/v1/maps/{id}/blobs` | Upload a tar of blobs named by sha256 (hash-checked, 96 MiB max) |
| POST | `/v1/maps/{id}/fetch` | `{"shas": [...]}` -> tar of those blobs |
| PUT | `/v1/maps/{id}/manifest?base_revision=N` | Commit a manifest (409 `conflict` if N is stale, 409 `missing_blobs` if a blob isn't uploaded) |
