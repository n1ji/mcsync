// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

// Clicks through the real app on Windows, with a real server, two throwaway
// computers and a pretend Minecraft:
//
//   node app/e2e/run.mjs <folder with the programs> [path to mcsync-app.exe]
//
// Everything happens in a temporary folder, except for the keychain entries
// of the two computers, which are removed at the end. Screenshots go to
// app/e2e/shots. Close mcsync before running it.
import { spawn, spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { openWindow } from "./window.mjs";

const programs = resolve(process.argv[2] ?? "target/release");
const appExe = resolve(process.argv[3] ?? join(programs, "mcsync-app.exe"));
const work = mkdtempSync(join(tmpdir(), "mcsync-e2e-"));
const shots = resolve(import.meta.dirname, "shots");
rmSync(shots, { recursive: true, force: true });
mkdirSync(shots);

const SERVER = "127.0.0.1:18080";
const LAUNCHER = "PrismLauncher";
const started = [];
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
const step = (text) => console.log(`- ${text}`);
function check(what, got, want) {
  if (got !== want) throw new Error(`${what}: expected ${JSON.stringify(want)}, got ${JSON.stringify(got)}`);
}
function start(exe, args, options = {}) {
  const p = spawn(exe, args, { stdio: "ignore", ...options });
  started.push(p);
  return p;
}

// ---------- the two computers ----------

const env = (who) => ({
  ...process.env,
  MCSYNC_CONFIG_DIR: join(work, who, "config"),
  MCSYNC_DATA_DIR: join(work, who, "data"),
  MCSYNC_LAUNCHERS_DIR: join(work, who),
  WEBVIEW2_USER_DATA_FOLDER: join(work, who, "webview"),
});
const run = (exe, args, options) => {
  const r = spawnSync(join(programs, exe), args, { encoding: "utf8", input: "\n", ...options });
  return { code: r.status, text: `${r.stdout}${r.stderr}`.trim() };
};
function mcsync(who, ...args) {
  const { code, text } = run("mcsync.exe", args, { env: env(who) });
  if (code !== 0) throw new Error(`mcsync ${args.join(" ")} on ${who}: ${text}`);
  return text;
}
const syncMac = (name) => mcsync("mac", "sync", "--launcher", "prism", "--instance", name);
const pairingCode = () =>
  run("mcsync-server.exe", ["--data", join(work, "server"), "pair", "--url", `http://${SERVER}`]).text.match(/http\S+/)[0];

const game = (who, name, ...path) => join(work, who, LAUNCHER, "instances", name, "minecraft", ...path);
const read = (...at) => readFileSync(game(...at), "utf8");
function write(text, ...at) {
  mkdirSync(join(game(...at), ".."), { recursive: true });
  writeFileSync(game(...at), text);
}
const mods = (who, name) => readdirSync(game(who, name, "mods")).sort().join(", ");
function makeInstance(who, name, modNames = [], minecraft = "1.21.1") {
  for (const m of modNames) write(`not a real mod: ${m}`, who, name, "mods", m);
  write("fov:1", who, name, "options.txt");
  write(`made on ${who}`, who, name, "saves", "Base", "level.dat");
  write("tile", who, name, "journeymap", "data", "sp", "Base", "overworld", "day", "0,0.png");
  const root = join(game(who, name), "..");
  writeFileSync(join(root, "instance.cfg"), `[General]\nInstanceType=OneSix\nname=${name}\n`);
  const components = [
    { uid: "net.minecraft", version: minecraft },
    { uid: "net.fabricmc.fabric-loader", version: "0.16.9" },
  ];
  writeFileSync(join(root, "mmc-pack.json"), JSON.stringify({ formatVersion: 1, components }));
}

/** Something called javaw.exe that runs in the game folder. */
const java = join(work, "javaw.exe");
copyFileSync(process.execPath, java);
const startGame = (who, name) => start(java, ["-e", "setTimeout(() => {}, 60000)"], { cwd: game(who, name) });

for (const who of ["pc", "mac"]) {
  mkdirSync(join(work, who, LAUNCHER, "instances"), { recursive: true });
  writeFileSync(join(work, who, LAUNCHER, "prismlauncher.cfg"), "[General]\n");
  mcsync(who, "config", "set", "prism-dir", join(work, who, LAUNCHER));
}
mkdirSync(join(work, "pc", "curseforge", "Instances"), { recursive: true });
mcsync("pc", "config", "set", "curseforge-dir", join(work, "pc", "curseforge", "Instances"));
for (const who of ["pc", "mac"]) {
  const folders = JSON.parse(mcsync(who, "detect", "--json")).map((l) => l.data_dir);
  check(`real launchers that ${who} can see`, folders.filter((f) => !f.startsWith(work)).join(", "), "");
}

// ---------- the walkthrough ----------

let app, ui;
try {
  const server = start(join(programs, "mcsync-server.exe"), ["--data", join(work, "server"), "serve", "--bind", SERVER]);
  await sleep(1000);
  mcsync("mac", "pair", pairingCode());

  // A real mod, to see it come back from Modrinth on the other computer.
  const query = "game_versions=%5B%221.21.1%22%5D&loaders=%5B%22fabric%22%5D";
  const versions = await (await fetch(`https://api.modrinth.com/v2/project/modmenu/version?${query}`)).json();
  const mod = versions[0].files.find((f) => f.primary) ?? versions[0].files[0];
  makeInstance("pc", "Valhelsia 6");
  write(Buffer.from(await (await fetch(mod.url)).arrayBuffer()), "pc", "Valhelsia 6", "mods", mod.filename);

  makeInstance("mac", "Mac Only", ["mac-1.jar"]);
  makeInstance("mac", "Skyblock", ["shared-1.jar"]);
  const tooLarge = Buffer.alloc(65 * 1024 * 1024, "not a real mod either");
  write(tooLarge, "mac", "Skyblock", "mods", "server-map-3.jar");
  makeInstance("pc", "Skyblock", ["shared-1.jar", "my-minimap-1.jar"]);
  makeInstance("mac", "Versions");
  makeInstance("pc", "Versions", [], "1.20.1");
  for (const name of ["Mac Only", "Skyblock", "Versions"]) syncMac(name);

  // Programs that run as administrator ignore this variable, like on GitHub.
  // There, the workflow puts the same into the registry of the machine.
  const debugging = process.env.CI ? {} : { WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: "--remote-debugging-port=0" };
  app = start(appExe, [], { env: { ...env("pc"), ...debugging } });
  ui = await openWindow(app, [env("pc").WEBVIEW2_USER_DATA_FOLDER, join(process.env.LOCALAPPDATA, "dev.n1ji.mcsync")]);
  await ui.theme("light");
  const shot = (name) => ui.screenshot(join(shots, `${name}.png`));

  step("connect with a pairing code");
  await ui.shows("Connect this computer");
  await shot("connect");
  await ui.fill("#pair-code", "hello");
  await ui.click("Connect");
  await ui.shows("That is not a pairing code");
  await ui.fill("#pair-code", pairingCode());
  await ui.click("Connect");
  await ui.shows("Not on this computer yet");

  step("play for the first time");
  await ui.click("Valhelsia 6", "#list");
  await ui.shows("Not on your server yet. Play uploads it.");
  await shot("play");
  await ui.click("Play", "#main");
  await ui.shows("Ready. Now start “Valhelsia 6” in Prism Launcher.");
  await shot("ready");
  const first = startGame("pc", "Valhelsia 6");
  await ui.shows("Have fun!");

  step("closing the window asks first");
  spawnSync("taskkill", ["/PID", String(app.pid)]);
  await ui.shows("mcsync isn't finished yet");
  await ui.click("Keep it open");
  await ui.gone("mcsync isn't finished yet");

  step("quitting the game uploads");
  write("day 2", "pc", "Valhelsia 6", "saves", "Base", "level.dat");
  first.kill();
  await ui.shows("Uploaded Base.");
  await ui.shows("Everything is up to date.");

  step("the other computer gets mods, settings, the world and its map");
  mcsync("mac", "get", "--pack", "Valhelsia 6", "--launcher", "prism");
  syncMac("Valhelsia 6");
  check("world on the mac", read("mac", "Valhelsia 6", "saves", "Base", "level.dat"), "day 2");
  check("mods on the mac", mods("mac", "Valhelsia 6"), mod.filename);
  check("settings on the mac", read("mac", "Valhelsia 6", "options.txt"), "fov:1");
  check("map on the mac", read("mac", "Valhelsia 6", "journeymap", "data", "sp", "Base", "overworld", "day", "0,0.png"), "tile");

  step("a world that changed twice");
  write("played on the mac", "mac", "Valhelsia 6", "saves", "Base", "level.dat");
  syncMac("Valhelsia 6");
  await ui.click("Skyblock", "#list");
  await ui.click("Valhelsia 6", "#list");
  await ui.shows("Newer on your server: Base. Play downloads that first.");
  write("played offline", "pc", "Valhelsia 6", "saves", "Base", "level.dat");
  await ui.click("Skyblock", "#list");
  await ui.click("Valhelsia 6", "#list");
  await ui.shows("“Base” was changed here and on another computer.");
  await ui.click("Play", "#main");
  await ui.shows("Which “Base” do you want to keep?");
  await shot("conflict");
  await ui.click("Keep the server's copy", "#main");
  await ui.shows("Ready. Now start");
  check("world on the pc", read("pc", "Valhelsia 6", "saves", "Base", "level.dat"), "played on the mac");
  await ui.click("Cancel", "#main");
  await ui.shows("Everything is up to date.");

  step("get a pack, for two kinds of launchers");
  await ui.click("Get", "#list");
  await ui.shows("Where should “Mac Only” go?");
  await ui.click("CurseForge", "#dlg-target");
  await ui.shows("One more step in CurseForge");
  await ui.click("Close", "#dlg-import");
  check("import files", readdirSync(join(work, "pc", "data", "exports")).length, 1);
  await ui.click("Get", "#list");
  await ui.click("Prism Launcher", "#dlg-target");
  await ui.until("the new instance", `document.querySelector("#main h1")?.textContent === "Mac Only"`);
  check("a mod that only your server has", read("pc", "Mac Only", "mods", "mac-1.jar"), "not a real mod: mac-1.jar");

  step("different mods");
  await ui.click("Skyblock", "#list");
  await ui.shows("Your server already has a pack with this name.");
  await ui.click("Play", "#main");
  await ui.shows("Which mods do you want?");
  await shot("mods");
  await ui.click("Use the server's mods", "#main");
  await ui.shows("1 mod can't be downloaded automatically");
  await shot("missing-mod");
  check("mods on the pc", mods("pc", "Skyblock"), "shared-1.jar");
  check("backup", existsSync(game("pc", "Skyblock", ".mcsync-backup")), true);
  write(tooLarge, "pc", "Skyblock", "mods", "server-map-3.jar");
  await ui.click("Check again", "#main");
  await ui.click("Keep this computer's copy", "#main");
  await ui.shows("Ready. Now start");
  await ui.click("Cancel", "#main");

  step("different Minecraft versions");
  await ui.click("Versions", "#list");
  await ui.click("Play", "#main");
  await ui.shows("“Versions” on your server is for 1.21.1 with Fabric. This instance is 1.20.1 with Fabric.");
  await ui.click("Keep them separate", "#main");
  await ui.shows("Ready. Now start");
  await ui.click("Cancel", "#main");
  await ui.gone("Ready. Now start");

  step("a game started without mcsync");
  await ui.click("Settings");
  await ui.shows(`Connected to ${SERVER} as`);
  const about = await ui.js(`document.querySelector("#btn-project").parentElement.innerText`);
  check("the mention in the settings", /^mcsync \d+\.\d+\.\d+ by n1ji, github\.com\/n1ji\/mcsync$/.test(about), true);
  await ui.js(`document.querySelector("#btn-project").scrollIntoView()`);
  await shot("about");
  await ui.js(`document.querySelector("#dlg-settings").scrollTop = 0`);
  await shot("settings");
  await ui.js(`document.querySelector("#settings-form [name=auto_mode]").checked = true`);
  await ui.click("Save", "#dlg-settings");
  await ui.shows("Settings saved.");
  await ui.click("Skyblock", "#list");
  const second = startGame("pc", "Skyblock");
  await ui.shows("Have fun!");
  write("played without mcsync", "pc", "Skyblock", "saves", "Base", "level.dat");
  second.kill();
  await ui.shows("Uploaded Base.");

  step("two folders of the same launcher");
  makeInstance("pc/old", "Old Pack");
  await ui.click("Settings");
  await ui.shows(`Connected to ${SERVER} as`);
  const old = join(work, "pc", "old", LAUNCHER);
  await ui.js(`document.querySelector("#settings-form [name=prism_dirs]").value += ${JSON.stringify(`\n${old}`)}`);
  await ui.click("Save", "#dlg-settings");
  await ui.until("the other folder", `document.querySelector("#list").textContent.includes("Old Pack")`);
  const twice = await ui.js(`(() => {
    const names = [...document.querySelectorAll("#list h2, #list button.row .row-name")].map((e) => e.textContent);
    return names.filter((n, i) => names.indexOf(n) !== i).join();
  })()`);
  check("launchers and instances that are listed twice", twice, "");
  await shot("two-folders");

  step("the server is off");
  server.kill();
  await ui.click("Versions", "#list");
  await ui.shows("Can't connect to 127.0.0.1.");
  await ui.theme("dark");
  await ui.click("Play", "#main");
  await ui.shows("Stopped before the game");
  await shot("server-off");

  check("errors in the window", ui.problems.join("\n"), "");
  console.log("All good.");
} catch (e) {
  console.error(`FAILED: ${e.message}`);
  await ui?.screenshot(join(shots, "failed.png")).catch(() => {});
  process.exitCode = 1;
} finally {
  ui?.close();
  for (const p of started) p.kill();
  for (const who of ["pc", "mac"]) mcsync(who, "config", "secret", "device-token");
  await sleep(1000);
  rmSync(work, { recursive: true, force: true, maxRetries: 5, retryDelay: 500 });
}
