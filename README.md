# mcsync

Keeps your Minecraft mods, worlds and maps the same on all your computers, even if they use different launchers.

I have a Windows gaming PC and a Mac, and I wanted to stop playing on one and just go on in the same world on the other. So with mcsync you press **Play**, it gets the newest mods, worlds and maps, and when you quit Minecraft it sends everything back to a small server that you run at home.

![mcsync: a list of packs on the left and one big Play button](docs/app.png)

It works with Prism Launcher, PineconeMC, the Modrinth App and CurseForge, on Windows and Mac. A pack can also move from one launcher to another, so you can use PineconeMC on the PC and the Modrinth App on the Mac.

By n1ji, open source under the [GPL-3.0](#license).

## Setup

You need a computer at home that is always on (a server, an old laptop, whatever you have) with [Docker](https://docs.docker.com/engine/install/) and git on it, and a domain on Cloudflare, so your computers can reach it from everywhere. You only do this once.

### 1. Start the server

1. Open the [Cloudflare dashboard](https://dash.cloudflare.com/), go to **Networking > Tunnels** and select **Create Tunnel**. Give it any name, choose Docker, and copy the command it shows you. You don't have to run it, because mcsync only needs the token inside.
2. Run this on your server. It asks which address you want (for example `https://mcsync.example.com`) and then for the command you just copied.

   ```sh
   git clone https://github.com/n1ji/mcsync.git
   cd mcsync
   ./setup.sh
   ```

3. Go back to your tunnel in the dashboard and select **Add route > Published application**. Enter the same address there, and `http://mcsync:8080` as the **Service URL**.

At the end the script prints a pairing code, and that's all for the server.

### 2. Get the app

Download it from the [latest release](https://github.com/n1ji/mcsync/releases/latest).

- **Windows:** run `mcsync-windows-setup.exe`. Windows warns you because the app isn't signed (that costs money every year), so click **More info** and then **Run anyway**.
- **Mac:** open `mcsync-mac.dmg` and drag mcsync into Applications. The Mac refuses to open it the first time, for the same reason. Go to **System Settings > Privacy & Security**, scroll down to Security and click **Open Anyway**.

### 3. Paste the code

Open mcsync, paste the pairing code and click **Connect**. Done!

For every other computer, run `./setup.sh` on the server again. It prints a new code, because each one only works once and only for an hour.

## Playing

Pick a pack on the left and press **Play**. mcsync gets everything up to date and then tells you to start Minecraft in your launcher, like you always do. Leave mcsync open while you play, because it uploads your worlds, maps and mods when you quit.

While you play, your worlds are reserved for this computer, so you can't play the same world on two computers at once by accident. (If your computer crashes, the reservation ends on its own after 90 seconds.)

On your other computer the pack is in the list under **Not on this computer yet**. Click **Get** and choose a launcher. In Prism Launcher and PineconeMC you get a finished instance. The Modrinth App and CurseForge don't let other apps do that, so mcsync makes a file for them and you import it there.

Sometimes mcsync has to ask you something:

- **Which world do you want to keep?** The same world was changed on two computers, for example because one of them was offline. The copy you don't keep is saved as a backup.
- **Which mods do you want?** This computer already had a pack with the same name, but with other mods in it.
- **A mod can't be downloaded automatically.** This is rare, because mods that aren't on Modrinth or CurseForge come from your own server. But if a mod is bigger than 64 MB, or if somebody took its download down, you have to get it in your browser and put it in the mods folder.

## Good to know

- **Treat a pairing code like a password.** Mods are programs, and every connected computer can send mods to all the others. If you lose a computer, [disconnect it](#server).
- **Mods you remove or turn off disappear on your other computers too.** The same goes for resource packs and shaders.
- **Worlds you delete come back.** They are still on the server, so the next Play downloads them again.
- **Nothing is lost if you pick the wrong thing.** Replaced mods and settings move to `.mcsync-backup` in the instance folder, and replaced worlds move to `saves/.mcsync-backups` (the last 5 of every world). The server also keeps the last 10 versions of every world.
- **Forgot to press Play?** There is a setting for that: "Sync after playing, even if I didn't press Play here". If mcsync is open, it notices the game and uploads everything when you quit. It can't download anything before the game though, because by then the game is already running.

mcsync never syncs account files, logs, crash reports, caches or screenshots. It also leaves out what Distant Horizons saves for its far view, because that can get several times bigger than the world itself. So every computer keeps its own, and on a new computer the mod builds it again while you play.

## If something isn't found

So far mcsync has only been tested with made-up launcher folders and a pretend Minecraft. The folders below come from the code of the launchers and from how the map mods usually do it, and nobody has checked them on a real install yet. If you told Prism, PineconeMC or the Modrinth App to keep your instances somewhere else, mcsync finds them there too. If a launcher or a map still doesn't show up, or if you moved the CurseForge folder (its code isn't public, so I had to guess a bit there), open **Settings > Advanced** and enter the folder there.

| | Windows | Mac |
| --- | --- | --- |
| Prism Launcher, PineconeMC | `%APPDATA%\PrismLauncher`, `%APPDATA%\PineconeMC`, `%APPDATA%\ElyPrismLauncher` | the same names in `~/Library/Application Support` |
| Modrinth App | `%APPDATA%\ModrinthApp` or `%APPDATA%\com.modrinth.theseus` | the same names in `~/Library/Application Support` |
| CurseForge | `%USERPROFILE%\curseforge\minecraft\Instances` | `~/Documents/curseforge/minecraft/Instances` |

| Map mod | Folders inside the instance |
| --- | --- |
| JourneyMap | `journeymap/data` |
| Xaero's Minimap | `xaero/minimap`, `XaeroWaypoints` |
| Xaero's World Map | `xaero/world-map`, `XaeroWorldMap` |

---

The rest is only for you if you want to know how it works or change something.

## Server

`setup.sh` writes a `.env` file with your address and your tunnel token, starts Docker Compose and prints a code. To update the server, run `git pull` and then `./setup.sh`. Your data stays in the Docker volume `mcsync-data`.

You can do the same by hand:

```sh
docker compose up -d --build
docker compose exec mcsync /usr/local/bin/mcsync-server pair
```

Use `docker compose --profile tunnel up -d --build` if there is a tunnel token in `.env`. With another reverse proxy, forward the address to port 8080 on the server and leave the token empty. It has to be https, since the app refuses anything else (except on the same machine). The port itself is only open on the server, so please don't forward it in your router.

To see your computers or disconnect one:

```sh
docker compose exec mcsync /usr/local/bin/mcsync-server list-devices
docker compose exec mcsync /usr/local/bin/mcsync-server revoke --device NAME
```

| In `.env` | |
| --- | --- |
| `MCSYNC_PUBLIC_URL` | Address in the pairing codes |
| `CF_TUNNEL_TOKEN` | Token of your Cloudflare Tunnel, or empty |
| `MCSYNC_TRUST_CF_HEADER` | `true` if the server is only reachable through Cloudflare. It then sees the real addresses, so someone who tries to guess a login only blocks themselves. |

| In `docker-compose.yml` | |
| --- | --- |
| `MCSYNC_KEEP_SNAPSHOTS` | How many versions of a world are kept (10) |
| `MCSYNC_LOCK_TTL` | Seconds until the reservation of a world ends if the computer is gone (90) |
| `MCSYNC_MAX_UPLOAD_MB` | Largest world, compressed (4096) |

## How it works

**Mods, resource packs and shaders.** Most of the time the server only stores which files belong to a pack, and not the files themselves. Every computer downloads them from Modrinth or CurseForge and checks them against their hashes. To find a file there, mcsync looks up its hash on Modrinth, and on CurseForge if you entered an API key. If it can't be downloaded from either of them, the file itself is stored on your server, and your other computers get it from there (mods up to 64 MB each, resource packs and shaders up to 10 MB). Files are compared by content, so it doesn't matter if they have different names. What you add or remove on one computer is added or removed on the others.

**Settings** (`config/` and `options.txt`) are stored on the server. If a file changed on two computers, the newer one wins.

**Worlds** are uploaded as one compressed file per version. Every computer remembers which version its copy came from, and if both sides changed, mcsync asks you. Big worlds go up in parts of 16 MB, so they fit through Cloudflare, and an interrupted upload goes on where it stopped.

**Maps** of JourneyMap and Xaero's mods are separate from the worlds, so the maps of multiplayer servers sync too. They are merged file by file: the newer tile wins and the waypoints of all computers are combined. Tiles and waypoints you delete on one computer come back from the others. Before a merge changes something, the old files are saved in `map-backups` in mcsync's data folder (the last 10 of every map).

**The Modrinth App and CurseForge** keep their instances in formats that change often and can break if another app writes them. So mcsync only reads those, and uses their normal import for new instances.

**Secrets** (the login for your server, API keys) are in the Windows Credential Manager or the Mac's keychain, and never in the settings file. After an update your Mac may ask if mcsync can use its keychain entry, and there you can click **Always Allow**.

**Git backup.** If you want your packs in a git repo as well, enter its address in **Settings > Advanced**. After every sync mcsync commits them there, in the format of Modrinth's `.mrpack`, and it never reads anything back. Mods that are stored on your server stay out of the repo, because their authors may not want them there. Please use a private repo, because some mods keep passwords or server addresses in their settings.

## Command line

There is also a command-line tool, and that one runs on Linux too. Build it with `cargo build --release -p mcsync-cli`.

```text
mcsync pair                                             connect this computer
mcsync detect                                           launchers and instances
mcsync packs                                            packs on the server
mcsync get  --pack "My Pack" --launcher prism           put a pack into a launcher
mcsync play --launcher prism --instance "My Pack"       sync, wait for the game, sync again
mcsync sync --launcher prism --instance "My Pack"       sync without playing
mcsync worlds                                           worlds on the server
mcsync maps --launcher prism --instance "My Pack"       maps of an instance
mcsync mrpack --pack "My Pack" -o my-pack.mrpack        save a pack as a file
mcsync config show
```

`--launcher` is `prism`, `pinecone`, `modrinth` or `curseforge`, and `--data-dir` uses another folder for it (a copy for testing, for example). If a question comes up, the tool stops with exit code 2 and tells you which option answers it. `mcsync <command> --help` shows the rest.

## Development

```text
core/     launchers, packs, worlds, maps, sessions, client for the server
cli/      command-line tool
server/   server (axum, SQLite) and its Dockerfile
app/      desktop app (Tauri, TypeScript)
```

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cd app && npm ci && npx tauri dev
```

On Windows, this clicks through the real app with a real server and a pretend Minecraft. It uses its own launcher folders and never sees your real ones:

```sh
cd app && npx tauri build && cd ..
cargo build --release -p mcsync-cli -p mcsync-server
node app/e2e/run.mjs target/release
```

GitHub does all of this for every pull request, and builds the installers for Windows and Mac. To publish a version, change `version` in `Cargo.toml`, run `cargo check` so `Cargo.lock` follows, commit both and push a tag with the same number, like `v0.1.0`. The release then appears on its own.

To check the CurseForge fingerprint against a real file:

```sh
MCSYNC_CF_JAR=path/to/mod.jar MCSYNC_CF_FINGERPRINT=<packageFingerprint from minecraftinstance.json> cargo test -p mcsync-core -- --ignored fingerprint
```

### Server API

Everything under `/v1` except pairing needs `Authorization: Bearer <device token>`.

| Method | Path | |
| --- | --- | --- |
| GET | `/health` | Is it running? |
| POST | `/v1/pair` | `{"code", "device"}` -> `{"device", "token"}` |
| GET | `/v1/whoami` | Name of the device |
| GET | `/v1/worlds`, `/v1/worlds/{id}` | Versions and who has the world reserved |
| POST, DELETE | `/v1/worlds/{id}/lock` | Reserve or renew, release |
| GET | `/v1/worlds/{id}/snapshot[?version=N]` | Download a world as `tar.zst` |
| PUT | `/v1/worlds/{id}/snapshot?base_version=N[&force=true]` | Upload one (409 if N is not the newest) |
| PUT | `/v1/worlds/{id}/parts/{sha256}?offset=N` | Upload one in parts, then `PUT .../snapshot?base_version=N&sha256=...` |
| GET | `/v1/worlds/{id}/parts/{sha256}` | How much of it has arrived |
| GET | `/v1/packs`, `/v1/packs/{id}[?revision=N]` | Packs, list of files |
| POST | `/v1/packs/{id}/missing`, `/fetch`, `/blobs` | Ask for, download or upload files by hash |
| PUT | `/v1/packs/{id}/manifest?base_revision=N` | New revision (409 if N is not the newest) |
| | `/v1/maps/...` | The same for maps |

## License

mcsync is open source under the GNU General Public License, version 3 or any later version ([LICENSE](LICENSE)). You can use it, change it and share it, but if you share your own version, the license wants two things from you. You have to mention where you took the code from, so the little "mcsync by n1ji" with the link to this repo stays in the code and in the app (the details are in [NOTICE.md](NOTICE.md)). And your version has to be open source under the same license, so everybody else can use your changes too.
