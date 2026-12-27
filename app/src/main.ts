// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

// ---------- types (mirror the Rust views) ----------

interface Instance {
  key: string;
  name: string;
  launcher: string;
  mc_version: string | null;
  loader: string;
  pack: string;
}

interface Overview {
  server: string | null;
  curseforge_key: boolean;
  launchers: { label: string; data_dir: string; error: string | null }[];
  instances: Instance[];
}

type CopyStatus = "synced" | "ahead" | "behind" | "conflict" | "local_only" | "server_only" | "unknown";

interface World {
  name: string;
  status: CopyStatus;
  updated_by: string | null;
  updated_at: number | null;
  in_use_by: string | null;
}

type Summary =
  | { type: "offline"; error: string }
  | { type: "running" | "same_name" | "new" | "up_to_date" }
  | { type: "in_use"; world: string; device: string }
  | { type: "conflict"; world: string }
  | { type: "download" | "upload"; what: string[] };

interface Detail {
  pack: string;
  on_server: boolean;
  summary: Summary;
  worlds: World[];
  maps: { name: string; label: string; status: CopyStatus }[];
}

interface Pack {
  slug: string;
  name: string;
  mc_version: string | null;
  loader: string;
  mods: number;
}

type Question =
  | {
      type: "choice";
      pack: string;
      only_here: string[];
      only_server: string[];
      versions: { here: string; server: string } | null;
    }
  | { type: "missing"; files: string[] }
  | { type: "failed"; error: string };

type Answer = "server" | "local" | "separate" | "retry" | "without_missing" | "skip_mods";
type Resolution = "keep_server" | "keep_local";

type Phase =
  | "syncing_mods"
  | "syncing_worlds"
  | "waiting_for_game"
  | "playing"
  | "uploading"
  | "needs_answer"
  | "done"
  | "failed"
  | "upload_failed";

interface Session {
  key: string;
  name: string;
  launcher: string;
  phase: Phase;
  progress: string | null;
  question: Question | null;
  conflicts: { world: string; server_version: number; base_version: number | null; uploading: boolean }[];
  notes: string[];
  error: string | null;
}

type Outcome =
  | { type: "up_to_date"; version: number; local_changed: boolean }
  | { type: "pulled"; version: number; backup: string | null }
  | { type: "pushed"; version: number; server_backup: string | null }
  | { type: "kept_local"; server_version: number; server_backup: string }
  | { type: "nothing_on_server" }
  | { type: "no_local_world" }
  | { type: "conflict"; server_version: number; base_version: number | null };

interface Settings {
  server_url: string | null;
  git_repo_url: string | null;
  repo_dir: string;
  export_dir: string;
  launchers: { prism: string[]; modrinth: string | null; curseforge: string | null };
  auto_mode: boolean;
  maps: {
    enabled: boolean;
    journeymap_roots: string[];
    xaero_minimap_roots: string[];
    xaero_worldmap_roots: string[];
  };
}

interface SettingsView {
  settings: Settings;
  version: string;
  curseforge_key_set: boolean;
  git_token_set: boolean;
}

// ---------- DOM helpers (textContent only: names are untrusted) ----------

const $ = <T extends HTMLElement>(sel: string) => document.querySelector(sel) as T;

type Child = Node | string | null | false | undefined;

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  props: { class?: string; title?: string } = {},
  ...children: Child[]
): HTMLElementTagNameMap[K] {
  const e = document.createElement(tag);
  if (props.class) e.className = props.class;
  if (props.title) e.title = props.title;
  for (const c of children) if (c) e.append(c);
  return e;
}

function button(text: string, onClick: () => void, cls = "", small?: string): HTMLButtonElement {
  const b = el("button", { class: cls }, text, small ? el("small", {}, small) : null);
  b.type = "button";
  b.addEventListener("click", onClick);
  return b;
}

const plural = (n: number, one: string, many = one + "s") => `${n} ${n === 1 ? one : many}`;

/** Error texts from the backend, as a sentence. */
function sentence(text: unknown): string {
  const t = String(text).trim().replace(/[.\s]+$/, "");
  return t.charAt(0).toUpperCase() + t.slice(1) + ".";
}

function hostOf(url: string): string {
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

function listed(items: string[]): string {
  return items.length < 2 ? items.join("") : `${items.slice(0, -1).join(", ")} and ${items[items.length - 1]}`;
}

function ago(unix: number): string {
  const format = new Intl.RelativeTimeFormat("en", { numeric: "auto" });
  let value = unix - Date.now() / 1000;
  for (const [unit, size] of [["second", 60], ["minute", 60], ["hour", 24], ["day", 30], ["month", 12]] as const) {
    if (Math.abs(value) < size) return unit === "second" ? "just now" : format.format(Math.round(value), unit);
    value /= size;
  }
  return format.format(Math.round(value), "year");
}

let toastTimer: number | undefined;
function toast(text: string, kind: "ok" | "error" = "ok") {
  const t = $("#toast");
  t.textContent = text;
  t.className = `toast ${kind}`;
  t.hidden = false;
  window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => (t.hidden = true), kind === "error" ? 12000 : 5000);
}

/** Runs one action at a time, showing what is going on. */
let working = 0;
async function act<T>(label: string, f: () => Promise<T>): Promise<T | undefined> {
  working++;
  $("#working-text").textContent = label;
  $("#working").hidden = false;
  document.body.classList.add("busy");
  try {
    return await f();
  } catch (e) {
    toast(sentence(e), "error");
    return undefined;
  } finally {
    working--;
    if (working === 0) {
      $("#working").hidden = true;
      document.body.classList.remove("busy");
    }
  }
}

function openDialog(id: string): Promise<string> {
  const dlg = $<HTMLDialogElement>(id);
  dlg.returnValue = "";
  dlg.showModal();
  return new Promise((done) => dlg.addEventListener("close", () => done(dlg.returnValue), { once: true }));
}

// ---------- state ----------

let overview: Overview = { server: null, curseforge_key: false, launchers: [], instances: [] };
let packs: Pack[] = [];
let sessions: Session[] = [];
let selected: string | null = localStorage.getItem("selected");
let advancedOpen = localStorage.getItem("advanced") === "open";
/** Last known state per instance, shown while a new one loads. */
const details = new Map<string, Detail>();

const instance = (key: string | null) => overview.instances.find((i) => i.key === key);
const session = (key: string) => sessions.find((s) => s.key === key);
const isOver = (s: Session) => ["done", "failed", "upload_failed"].includes(s.phase);

// ---------- loading ----------

async function loadOverview() {
  overview = await invoke<Overview>("get_overview");
  $("#pair").hidden = overview.server !== null;
  $("#app").hidden = overview.server === null;
  if (overview.server === null) {
    $("#pair-code").focus();
    return;
  }
  if (!instance(selected)) selected = sessions[0]?.key ?? overview.instances[0]?.key ?? null;
  $("#server").textContent = hostOf(overview.server);
  renderList();
  renderMain();
}

async function loadPacks() {
  try {
    packs = await invoke<Pack[]>("server_packs");
    renderList();
  } catch {
    // The status line of the instance says what is wrong with the server.
  }
}

async function loadDetail(key: string) {
  try {
    details.set(key, await invoke<Detail>("instance_detail", { key }));
  } catch (e) {
    if (key === selected) toast(sentence(e), "error");
  }
  if (key === selected) renderMain();
}

let refreshing = false;
let refreshAgain = false;
/** Read everything again. Calls while one is running are done after it. */
async function refresh() {
  refreshAgain = true;
  if (refreshing) return;
  refreshing = true;
  try {
    while (refreshAgain) {
      refreshAgain = false;
      await loadOverview();
      if (overview.server) await Promise.all([loadPacks(), selected ? loadDetail(selected) : null]);
    }
  } catch (e) {
    toast(sentence(e), "error");
  } finally {
    refreshing = false;
  }
}

function select(key: string) {
  selected = key;
  localStorage.setItem("selected", key);
  renderList();
  renderMain();
  void loadDetail(key);
}

// ---------- instance list ----------

const TAGS: Partial<Record<Phase, string>> = {
  syncing_mods: "Syncing",
  syncing_worlds: "Syncing",
  uploading: "Uploading",
  waiting_for_game: "Ready",
  playing: "Playing",
  needs_answer: "Needs you",
  failed: "Stopped",
  upload_failed: "Not uploaded",
};

const version = (i: { mc_version: string | null; loader: string }) => `${i.mc_version ?? "?"} · ${i.loader}`;

function renderList() {
  const filter = $<HTMLInputElement>("#filter");
  filter.hidden = overview.instances.length < 9;
  const query = filter.hidden ? "" : filter.value.trim().toLowerCase();
  const matches = (name: string) => name.toLowerCase().includes(query);
  const groups: Child[] = [];
  for (const l of overview.launchers) {
    const rows = overview.instances.filter((i) => i.launcher === l.label && matches(i.name)).map((i) => {
      const s = session(i.key);
      const tag = s && TAGS[s.phase];
      const row = button("", () => select(i.key), `row${i.key === selected ? " selected" : ""}`);
      if (i.key === selected) row.setAttribute("aria-current", "true");
      row.append(el("span", { class: "row-name" }, i.name));
      if (tag) row.append(el("span", { class: `tag ${s.phase}` }, tag));
      row.append(el("span", { class: "row-meta" }, version(i)));
      return row;
    });
    if (rows.length || l.error || !query) {
      groups.push(
        el("h2", { title: l.data_dir }, l.label),
        l.error ? el("p", { class: "error-text" }, sentence(l.error)) : null,
        ...rows,
        !rows.length && !l.error ? el("p", { class: "hint" }, "No instances yet.") : null,
      );
    }
  }
  if (!overview.launchers.length) {
    groups.push(el("p", { class: "hint" }, "No launcher found on this computer. If you have one, set its folder in Settings."));
  }
  const elsewhere = packs.filter((p) => matches(p.name) && !overview.instances.some((i) => i.pack === p.slug));
  if (elsewhere.length) {
    groups.push(el("h2", {}, "Not on this computer yet"));
    for (const p of elsewhere) {
      groups.push(
        el(
          "div",
          { class: "row pack" },
          el("span", { class: "row-name" }, p.name),
          button("Get", () => getPack(p.slug, p.name)),
          el("span", { class: "row-meta" }, `${version(p)} · ${plural(p.mods, "mod")}`),
        ),
      );
    }
  }
  $("#list").replaceChildren(...groups.filter((g): g is Node => !!g));
}

// ---------- one instance ----------

function describe(s: Summary, launcher: string, failed: boolean): string {
  switch (s.type) {
    case "offline":
      return (failed ? "" : `${sentence(s.error)} `) +
        `You can still start Minecraft in ${launcher}. Press Play here next time, and mcsync catches up.`;
    case "running":
      return "Minecraft is running, so it is too late to download anything. mcsync can upload when you quit.";
    case "in_use":
      return `“${s.world}” is open on ${s.device}. Quit Minecraft there first.`;
    case "conflict":
      return `“${s.world}” was changed here and on another computer. Play asks which copy to keep.`;
    case "same_name":
      return "Your server already has a pack with this name. Play compares the mods first, and asks if they differ.";
    case "new":
      return "Not on your server yet. Play uploads it.";
    case "download":
      return `Newer on your server: ${listed(s.what)}. Play downloads that first.`;
    case "upload":
      return `Not on your server yet: ${listed(s.what)}. Play uploads that too.`;
    case "up_to_date":
      return "Everything is up to date.";
  }
}

let shown = "";
function renderMain() {
  const main = $("#main");
  const inst = instance(selected);
  const s = inst && session(inst.key);
  const detail = inst && details.get(inst.key);
  // Rebuilding while only the progress text changes would swallow clicks.
  const shape = JSON.stringify([inst, detail, s && { ...s, progress: null }, overview.curseforge_key]);
  if (shape === shown) {
    const p = main.querySelector(".progress");
    if (p) p.textContent = s?.progress ?? "";
    return;
  }
  shown = shape;
  if (!inst) {
    main.replaceChildren(
      el("div", { class: "empty" }, el("h1", {}, "Nothing to play yet"), el("p", {},
        packs.length ? "Get a pack from the list on the left." : "Create an instance in your launcher, then come back here.")),
    );
    return;
  }
  const focused = document.activeElement instanceof HTMLButtonElement ? document.activeElement.textContent : null;
  main.replaceChildren(
    el("header", {}, el("h1", {}, inst.name), el("p", { class: "muted" }, `${inst.launcher} · Minecraft ${version(inst)}`)),
    s && !isOver(s) ? sessionPanel(s) : idlePanel(inst, detail, s),
    detail ? advanced(inst, detail) : "",
  );
  if (focused) [...main.querySelectorAll("button")].find((b) => b.textContent === focused)?.focus();
}

function idlePanel(inst: Instance, detail: Detail | undefined, s: Session | undefined): HTMLElement {
  const running = detail?.summary.type === "running";
  const start = () => act("Starting", async () => {
    await invoke("play", { key: inst.key, running });
    await loadSessions();
  });
  const play = button("", start, "primary play");
  if (running) {
    play.append("Sync when I quit");
  } else {
    play.append(el("span", { class: "triangle" }), "Play");
  }
  return el(
    "section",
    {},
    s && s.phase !== "done" ? failurePanel(s) : null,
    s?.phase === "upload_failed" ? null : play,
    s?.phase === "upload_failed"
      ? null
      : el("p", { class: `status ${detail?.summary.type ?? ""}` }, detail ? describe(detail.summary, inst.launcher, s?.phase === "failed") : "Asking your server…"),
    s?.phase === "done" && s.notes.length ? notes(s.notes, "Last sync") : null,
  );
}

function failurePanel(s: Session): HTMLElement {
  const upload = s.phase === "upload_failed";
  return el(
    "div",
    { class: "panel" },
    el("h2", {}, upload ? "Not everything reached your server" : "Stopped before the game"),
    s.error ? el("p", { class: "error-text" }, sentence(s.error)) : null,
    upload ? el("p", {}, "Your worlds are safe on this computer.") : null,
    notes(s.notes),
    el(
      "div",
      { class: "buttons" },
      upload ? button("Upload again", () => send("Uploading", "retry_upload", { key: s.key }), "primary") : null,
      button("Hide", () => send("Hiding", "dismiss", { key: s.key })),
    ),
  );
}

function notes(items: string[], title?: string): HTMLElement | null {
  if (!items.length) return null;
  return el("div", { class: "notes" }, title ? el("h2", {}, title) : null, el("ul", {}, ...items.map((n) => el("li", {}, n))));
}

const HEADLINES: Partial<Record<Phase, string>> = {
  syncing_mods: "Getting your mods and settings ready",
  syncing_worlds: "Getting your worlds and maps ready",
  playing: "Have fun!",
  uploading: "Uploading what changed",
};

function sessionPanel(s: Session): HTMLElement {
  const cancel = button("Cancel", () => send("Stopping", "cancel", { key: s.key }));
  if (s.phase === "needs_answer") {
    const panel = el("section", { class: "panel" }, ...(s.question ? questionParts(s, s.question) : conflictParts(s)));
    const row = panel.querySelector(".buttons") ?? panel.appendChild(el("div", { class: "buttons" }));
    row.append(cancel);
    row.before(notes(s.notes) ?? "");
    return panel;
  }
  const waiting = s.phase === "waiting_for_game";
  const playing = s.phase === "playing";
  return el(
    "section",
    { class: `panel ${s.phase}` },
    el("h2", {}, waiting || playing ? null : el("span", { class: "spinner" }),
      waiting ? `Ready. Now start “${s.name}” in ${s.launcher}.` : (HEADLINES[s.phase] ?? "")),
    waiting ? el("p", {}, "Your worlds are reserved for this computer while you play.") : null,
    playing ? el("p", {}, "Leave mcsync open. It uploads your worlds, maps and mods when you quit Minecraft.") : null,
    waiting || playing ? null : el("p", { class: "progress muted" }, s.progress ?? ""),
    notes(s.notes),
    playing ? null : el("div", { class: "buttons" }, cancel),
  );
}

function questionParts(s: Session, q: Question): Child[] {
  const reply = (text: string, answer: Answer, small?: string, cls = "") =>
    button(text, () => send("Continuing", "answer", { key: s.key, answer }), cls, small);
  const files = (title: string, paths: string[]) =>
    paths.length
      ? el("div", {}, el("h3", {}, `${title} (${paths.length})`),
          el("ul", { class: "files" }, ...paths.map((p) => el("li", {}, p.replace(/^mods\//, "")))))
      : null;
  if (q.type === "choice") {
    const separate = reply("Keep them separate", "separate", "This instance becomes a pack of its own, with its own worlds on your server.");
    if (q.versions) {
      return [
        el("h2", {}, "These are for different Minecraft versions"),
        el("p", {}, `“${q.pack}” on your server is for ${q.versions.server}. This instance is ${q.versions.here}.`),
        el("div", { class: "choices" },
          reply("Check again", "retry", `After you changed the version of this instance in ${s.launcher}.`),
          reply("Use this computer's version", "local", "The pack on your server changes, and your other computers have to follow."),
          separate),
      ];
    }
    return [
      el("h2", {}, "Which mods do you want?"),
      el("p", {}, `This instance and “${q.pack}” on your server have different mods.`),
      el("div", { class: "columns" }, files("Only on this computer", q.only_here), files("Only on your server", q.only_server)),
      el("div", { class: "choices" },
        reply("Use the server's mods", "server", "Mods that are only here move to a backup folder."),
        reply("Use this computer's mods", "local", "Your other computers get them on their next Play."),
        separate),
    ];
  }
  if (q.type === "missing") {
    const one = q.files.length === 1;
    return [
      el("h2", {}, `${plural(q.files.length, "mod")} can't be downloaded automatically`),
      el("p", {}, `Download ${one ? "it" : "them"} in your browser and put ${one ? "it" : "them"} in the mods folder.`,
        overview.curseforge_key ? "" : ` With a CurseForge key in Settings, mcsync may be able to get ${one ? "it" : "some of them"} itself.`),
      el("ul", { class: "files" }, ...q.files.map((f) => el("li", {}, f.replace(/^mods\//, "")))),
      el("div", { class: "buttons" },
        button("Open the mods folder", () => send("Opening", "open_mods", { key: s.key })),
        reply("Check again", "retry", undefined, "primary"),
        reply(`Go on without ${one ? "it" : "them"}`, "without_missing")),
    ];
  }
  return [
    el("h2", {}, "The mods couldn't be synced"),
    el("p", { class: "error-text" }, sentence(q.error)),
    el("div", { class: "buttons" },
      reply("Try again", "retry", undefined, "primary"),
      reply("Go on with the mods as they are", "skip_mods")),
  ];
}

function conflictParts(s: Session): Child[] {
  return s.conflicts.flatMap((c) => {
    const keep = (text: string, resolution: Resolution, small: string) =>
      button(text, () => send(`Saving your choice for ${c.world}`, "resolve_conflict", { key: s.key, world: c.world, resolution }), "", small);
    const other = details.get(s.key)?.worlds.find((w) => w.name === c.world);
    const from = other?.updated_by && other.updated_at ? `Saved by ${other.updated_by}, ${ago(other.updated_at)}.` : "";
    return [
      el("h2", {}, `Which “${c.world}” do you want to keep?`),
      el("p", {}, "It was changed on this computer and on another one. The copy you don't keep is saved as a backup."),
      el("div", { class: "choices" },
        keep("Keep the server's copy", "keep_server", from),
        keep("Keep this computer's copy", "keep_local", "The one you last played here.")),
    ];
  });
}

/** Run a command, then show the sessions as they are now. */
async function send(label: string, command: string, args: Record<string, unknown>) {
  await act(label, () => invoke(command, args));
  await loadSessions();
}

// ---------- advanced ----------

const COPY_TEXT: Record<CopyStatus, string> = {
  synced: "Up to date",
  ahead: "Changed here",
  behind: "Newer on the server",
  conflict: "Changed on both",
  local_only: "Only here",
  server_only: "Only on the server",
  unknown: "Unknown",
};

function advanced(inst: Instance, d: Detail): HTMLElement {
  const box = el("details", { class: "advanced" }, el("summary", {}, "Advanced"));
  box.open = advancedOpen;
  box.addEventListener("toggle", () => {
    advancedOpen = box.open;
    localStorage.setItem("advanced", box.open ? "open" : "closed");
  });
  const s = session(inst.key);
  const free = !s || isOver(s);
  const others = overview.launchers.length > 1;
  if (free) {
    box.append(
      el("div", { class: "buttons" },
        button("Sync without playing", () => send("Starting", "sync_now", { key: inst.key })),
        d.on_server && others ? button("Copy to another launcher", () => getPack(d.pack, inst.name, inst.launcher)) : null),
    );
  }
  const worlds = d.worlds.map((w) =>
    el("tr", {},
      el("td", {}, w.name),
      el("td", { class: `copy ${w.status}` }, w.in_use_by ? `Open on ${w.in_use_by}` : COPY_TEXT[w.status]),
      el("td", { class: "muted" }, w.updated_by && w.updated_at ? `${w.updated_by}, ${ago(w.updated_at)}` : ""),
      el("td", { class: "cell-buttons" },
        free && !["local_only", "unknown"].includes(w.status) ? button("Download", () => moveWorld("pull_world", inst.key, w.name)) : null,
        free && !["server_only", "unknown"].includes(w.status) ? button("Upload", () => moveWorld("push_world", inst.key, w.name)) : null)));
  box.append(el("h3", {}, "Worlds"),
    worlds.length ? table(["World", "Status", "Last upload", ""], worlds) : el("p", { class: "hint" }, "No worlds yet."));
  const maps = d.maps.map((m) =>
    el("tr", {},
      el("td", {}, m.label),
      el("td", { class: `copy ${m.status}` }, COPY_TEXT[m.status]),
      el("td", { class: "cell-buttons" }, free && m.status !== "unknown" ? button("Merge", () => mergeMap(inst.key, m.name)) : null)));
  box.append(el("h3", {}, "Maps"),
    maps.length ? table(["Map", "Status", ""], maps) : el("p", { class: "hint" }, "No JourneyMap or Xaero's map found in this instance."));
  return box;
}

function table(head: string[], rows: HTMLElement[]): HTMLElement {
  return el("table", {}, el("thead", {}, el("tr", {}, ...head.map((h) => el("th", {}, h)))), el("tbody", {}, ...rows));
}

function outcomeText(world: string, o: Outcome): string {
  switch (o.type) {
    case "up_to_date":
      return o.local_changed ? `${world} has changes here that are not uploaded yet.` : `${world} is up to date.`;
    case "pulled":
      return `Downloaded ${world}.` + (o.backup ? " Your copy from before is in the backup." : "");
    case "pushed":
      return `Uploaded ${world}.`;
    case "kept_local":
      return `Kept your ${world}. Upload it to replace the one on the server.`;
    case "nothing_on_server":
      return `${world} is not on the server yet.`;
    case "no_local_world":
      return `${world} is not on this computer yet.`;
    case "conflict":
      return "";
  }
}

async function moveWorld(command: "pull_world" | "push_world", key: string, world: string, resolution: Resolution | null = null) {
  const label = `${command === "pull_world" ? "Downloading" : "Uploading"} ${world}`;
  const o = await act(label, () => invoke<Outcome>(command, { key, world, resolution }));
  if (o?.type === "conflict") {
    $("#conflict-title").textContent = `Which “${world}” do you want to keep?`;
    const choice = await openDialog("#dlg-conflict");
    if (choice === "keep_server" || choice === "keep_local") await moveWorld(command, key, world, choice);
    return;
  }
  if (o) toast(outcomeText(world, o));
  await loadDetail(key);
}

async function mergeMap(key: string, item: string) {
  const reports = await act("Merging the map", () =>
    invoke<{ downloaded: number; uploaded: number; merged: number }[]>("sync_maps", { key, item }));
  if (reports) {
    const files = reports.reduce((n, r) => n + r.downloaded + r.uploaded + r.merged, 0);
    toast(files ? `Merged ${plural(files, "map file")}.` : "The map was already up to date.");
  }
  await loadDetail(key);
}

// ---------- packs from the server ----------

type Got = { type: "instance"; key: string; name: string; missing: string[] } | { type: "import_file"; path: string; missing: string[] };

async function getPack(slug: string, name: string, except?: string) {
  const targets = overview.launchers.map((l) => l.label).filter((l) => l !== except);
  let launcher: string | undefined = targets[0];
  if (!launcher) {
    toast("Install a Minecraft launcher first.", "error");
    return;
  }
  if (targets.length > 1 || except) {
    $("#target-title").textContent = `Where should “${name}” go?`;
    $("#target-list").replaceChildren(...targets.map((t) => {
      const b = el("button", {}, t);
      b.value = t;
      return b;
    }));
    launcher = await openDialog("#dlg-target");
    if (!launcher) return;
  }
  const got = await act("Downloading the pack", () => invoke<Got>("get_pack", { slug, launcher }));
  if (!got) return;
  if (got.type === "import_file") {
    $("#import-title").textContent = `One more step in ${launcher}`;
    $("#import-text").textContent = `Import the file that mcsync just saved. “${name}” then shows up here.` +
      (got.missing.length ? " These mods are not in it, because they can't be downloaded automatically:" : "");
    const list = $("#import-missing");
    list.hidden = !got.missing.length;
    list.replaceChildren(...got.missing.map((m) => el("li", {}, m.replace(/^mods\//, ""))));
    if ((await openDialog("#dlg-import")) === "show") await act("Opening", () => invoke("reveal_path", { path: got.path }));
    return;
  }
  selected = got.key;
  localStorage.setItem("selected", got.key);
  toast(`“${got.name}” is now in ${launcher}.` +
    (got.missing.length ? ` ${plural(got.missing.length, "mod")} can't be downloaded automatically. Press Play to see which.` : ""));
  await refresh();
}

// ---------- sessions ----------

async function loadSessions() {
  try {
    showSessions(await invoke<Session[]>("get_sessions"));
  } catch (e) {
    toast(sentence(e), "error");
  }
}

function showSessions(now: Session[]) {
  const before = new Map(sessions.map((s) => [s.key, s.phase]));
  sessions = now;
  renderList();
  renderMain();
  for (const s of now) {
    if (before.get(s.key) === s.phase) continue;
    // A session can link the instance to another pack, or add a pack.
    if (isOver(s)) void refresh();
    // Who saved the other copy of the world?
    if (isOver(s) || s.phase === "needs_answer") void loadDetail(s.key);
  }
}

async function askToClose() {
  const playing = sessions.find((s) => s.phase === "playing");
  $("#close-text").textContent = playing
    ? `You're still playing “${playing.name}”. If you close mcsync now, what you do there stays on this computer until your next Play.`
    : "It is still syncing. If you close it now, some changes may not reach your server until your next Play.";
  const dlg = $<HTMLDialogElement>("#dlg-close");
  if (dlg.open) return;
  document.querySelectorAll("dialog").forEach((d) => d.open && d.close());
  if ((await openDialog("#dlg-close")) === "quit") await act("Closing", () => invoke("quit"));
}

// ---------- pairing and settings ----------

async function pairWith(code: string): Promise<string | null> {
  const paired = await invoke<{ server_url: string; device: string }>("pair", { code });
  details.clear();
  packs = [];
  toast(`Connected to ${hostOf(paired.server_url)} as ${paired.device}.`);
  return paired.server_url;
}

async function submitPairing(ev: Event) {
  ev.preventDefault();
  const input = $<HTMLInputElement>("#pair-code");
  const error = $("#pair-error");
  error.textContent = "";
  if (!input.value.trim()) {
    error.textContent = "Paste the code first.";
    return;
  }
  const form = $("#pair-form");
  const submit = form.querySelector("button")!;
  submit.disabled = true;
  submit.textContent = "Connecting…";
  try {
    await pairWith(input.value);
    input.value = "";
    await refresh();
  } catch (e) {
    error.textContent = sentence(e);
  } finally {
    submit.disabled = false;
    submit.textContent = "Connect";
  }
}

async function openSettings() {
  const v = await act("Opening", () => invoke<SettingsView>("get_settings"));
  if (!v) return;
  const old = v.settings;
  const form = $<HTMLFormElement>("#settings-form");
  const field = (name: string) => form.elements.namedItem(name) as HTMLInputElement | HTMLTextAreaElement;
  const check = (name: string) => form.elements.namedItem(name) as HTMLInputElement;
  const lines = (name: string) => field(name).value.split("\n").map((l) => l.trim()).filter(Boolean);
  const orNull = (name: string) => field(name).value.trim() || null;

  const where = $("#settings-server");
  const showServer = (text: string) => (where.textContent = text);
  const host = hostOf(overview.server ?? "");
  showServer(`Connecting to ${host}…`);
  invoke<string>("test_connection").then(
    (device) => showServer(`Connected to ${host} as ${device}.`),
    (e) => showServer(sentence(e)),
  );

  $("#app-version").textContent = v.version;
  field("pair_code").value = "";
  check("auto_mode").checked = old.auto_mode;
  field("prism_dirs").value = old.launchers.prism.join("\n");
  field("modrinth_dir").value = old.launchers.modrinth ?? "";
  field("curseforge_dir").value = old.launchers.curseforge ?? "";
  check("maps_enabled").checked = old.maps.enabled;
  field("journeymap_roots").value = old.maps.journeymap_roots.join("\n");
  field("xaero_minimap_roots").value = old.maps.xaero_minimap_roots.join("\n");
  field("xaero_worldmap_roots").value = old.maps.xaero_worldmap_roots.join("\n");
  field("git_repo_url").value = old.git_repo_url ?? "";
  field("repo_dir").value = old.repo_dir;
  field("export_dir").value = old.export_dir;
  const secrets = { "curseforge-api-key": v.curseforge_key_set, "git-token": v.git_token_set };
  for (const [name, isSet] of Object.entries(secrets)) {
    field(name).value = "";
    (field(name) as HTMLInputElement).placeholder = isSet ? "Leave empty to keep the saved one" : "";
    $(`[data-secret="${name}"]`).textContent = isSet ? "(saved)" : "";
  }

  if ((await openDialog("#dlg-settings")) !== "save") return;
  const saved = await act("Saving", async () => {
    const next: Settings = {
      ...old,
      git_repo_url: orNull("git_repo_url"),
      repo_dir: field("repo_dir").value.trim() || old.repo_dir,
      export_dir: field("export_dir").value.trim() || old.export_dir,
      launchers: { prism: lines("prism_dirs"), modrinth: orNull("modrinth_dir"), curseforge: orNull("curseforge_dir") },
      auto_mode: check("auto_mode").checked,
      maps: {
        ...old.maps,
        enabled: check("maps_enabled").checked,
        journeymap_roots: lines("journeymap_roots"),
        xaero_minimap_roots: lines("xaero_minimap_roots"),
        xaero_worldmap_roots: lines("xaero_worldmap_roots"),
      },
    };
    await invoke("save_settings", { new: next });
    for (const name of Object.keys(secrets)) {
      const value = field(name).value.trim();
      field(name).value = "";
      if (value) await invoke("set_secret", { name, value });
    }
    return true;
  });
  if (saved) {
    toast("Settings saved.");
    await refresh();
  }
}

async function pairAgain() {
  const input = $<HTMLFormElement>("#settings-form").elements.namedItem("pair_code") as HTMLInputElement;
  const url = await act("Connecting", () => pairWith(input.value));
  if (!url) return;
  input.value = "";
  $("#settings-server").textContent = `Connected to ${hostOf(url)}.`;
  await refresh();
}

// ---------- start ----------

window.addEventListener("DOMContentLoaded", async () => {
  $("#pair-form").addEventListener("submit", submitPairing);
  $("#btn-settings").addEventListener("click", openSettings);
  $("#btn-pair-again").addEventListener("click", pairAgain);
  $("#btn-project").addEventListener("click", () => act("Opening", () => invoke("open_project_page")));
  $("#filter").addEventListener("input", renderList);
  await listen<Session[]>("sessions-changed", (e) => showSessions(e.payload));
  await listen<string>("progress", (e) => ($("#working-text").textContent = e.payload));
  await listen("close-requested", askToClose);
  await loadSessions();
  await refresh();
  // Coming back from the launcher, or from another computer.
  let last = Date.now();
  const again = () => {
    if (working || document.querySelector("dialog[open]") || Date.now() - last < 3000) return;
    last = Date.now();
    void refresh();
  };
  window.addEventListener("focus", again);
  window.setInterval(() => document.hasFocus() && Date.now() - last > 60000 && again(), 10000);
});
