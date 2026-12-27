// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Tauri backend for mcsync. Thin layer over `mcsync-core`: sessions and
//! sync live there, this file only passes views and answers along.
//!
//! The webview never sees secret values (only whether each is set) and gets
//! no filesystem/opener permissions; `reveal_path` only accepts paths under
//! the export dir and mcsync's own backup folders.

use mcsync_core::config::{data_dir, Secret, Settings};
use mcsync_core::launcher;
use mcsync_core::maps::MapReport;
use mcsync_core::pack::BACKUP_DIR;
use mcsync_core::packsync::{Installed, PackInfo, PackSync};
use mcsync_core::pairing::{self, Paired};
use mcsync_core::play::{Answer, Host, Mode, Player, SessionView};
use mcsync_core::resolve::Resolver;
use mcsync_core::state::instance_key;
use mcsync_core::status::Detail;
use mcsync_core::sync::{Outcome, Resolution};
use mcsync_core::world::LOCAL_BACKUPS;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, MenuItemKind};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent, Wry};
use tauri_plugin_opener::OpenerExt;

type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// This computer, with the window as display.
struct Desktop(AppHandle);

impl Host for Desktop {
    fn show(&self, sessions: Vec<SessionView>) {
        if let Err(e) = self.0.emit("sessions-changed", sessions) {
            tracing::warn!("could not update the window: {e}");
        }
    }
}

type App<'a> = State<'a, Arc<Player<Desktop>>>;

// ---------- overview ----------

#[derive(Serialize)]
struct InstanceView {
    key: String,
    name: String,
    /// Label of its launcher.
    launcher: String,
    mc_version: Option<String>,
    loader: String,
    /// Pack id, linked or by name.
    pack: String,
}

#[derive(Serialize)]
struct LauncherView {
    label: String,
    data_dir: PathBuf,
    error: Option<String>,
}

#[derive(Serialize)]
struct Overview {
    /// Address of the server, once this computer is paired.
    server: Option<String>,
    curseforge_key: bool,
    launchers: Vec<LauncherView>,
    instances: Vec<InstanceView>,
}

/// What is on this computer; doesn't ask the server.
#[tauri::command]
async fn get_overview(app: App<'_>) -> CmdResult<Overview> {
    let settings = Settings::load().map_err(err)?;
    let state = app.state().map_err(err)?;
    tokio::task::spawn_blocking(move || {
        let (mut launchers, mut instances) = (Vec::new(), Vec::new());
        for l in launcher::detect(&settings.launchers) {
            let list = l.list_instances();
            launchers.push(LauncherView {
                label: l.label().into(),
                data_dir: l.data_dir().into(),
                error: list.as_ref().err().map(err),
            });
            instances.extend(list.unwrap_or_default().into_iter().map(|i| InstanceView {
                key: instance_key(&i),
                pack: state.slug_for(&i),
                loader: i.loader.kind.label().into(),
                name: i.name,
                launcher: i.launcher_label,
                mc_version: i.mc_version,
            }));
        }
        Overview {
            curseforge_key: Secret::CurseForgeApiKey.is_set(),
            server: settings.server_url.clone().filter(|_| settings.is_paired()),
            launchers,
            instances,
        }
    })
    .await
    .map_err(err)
}

#[tauri::command]
async fn instance_detail(app: App<'_>, key: String) -> CmdResult<Detail> {
    app.detail(&key).await.map_err(err)
}

// ---------- server ----------

#[tauri::command]
async fn pair(code: String) -> CmdResult<Paired> {
    pairing::pair(&code).await.map_err(err)
}

#[tauri::command]
async fn test_connection() -> CmdResult<String> {
    let client = Settings::load().and_then(|s| s.connect()).map_err(err)?;
    client.whoami().await.map_err(err)
}

#[tauri::command]
async fn server_packs() -> CmdResult<Vec<PackInfo>> {
    let client = Settings::load().and_then(|s| s.connect()).map_err(err)?;
    let (resolver, data_dir) = (Resolver::new(None), data_dir());
    let packs = PackSync { client: &client, resolver: &resolver, data_dir: &data_dir, progress: &|_| {} };
    packs.list().await.map_err(err)
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Got {
    Instance { key: String, name: String, missing: Vec<String> },
    ImportFile { path: PathBuf, missing: Vec<String> },
}

/// Put a pack from the server into a launcher.
#[tauri::command]
async fn get_pack(handle: AppHandle, app: App<'_>, slug: String, launcher: String) -> CmdResult<Got> {
    let settings = Settings::load().map_err(err)?;
    let target = launcher::detect(&settings.launchers)
        .into_iter()
        .find(|l| l.label() == launcher)
        .ok_or_else(|| format!("{launcher} was not found on this computer."))?;
    let progress = move |text: String| {
        let _ = handle.emit("progress", text);
    };
    Ok(match app.install(&slug, target.as_ref(), &progress).await.map_err(err)? {
        Installed::Instance { instance, report } => {
            Got::Instance { key: instance_key(&instance), name: instance.name, missing: report.missing }
        }
        Installed::ImportFile { path, manual } => Got::ImportFile { path, missing: manual },
    })
}

// ---------- sessions ----------
// Commands that start one have to be async: they need the async runtime.

#[tauri::command]
fn get_sessions(app: App<'_>) -> Vec<SessionView> {
    app.sessions()
}

/// Sync and wait for the game, or for it to close if it already runs.
#[tauri::command]
async fn play(app: App<'_>, key: String, running: bool) -> CmdResult<()> {
    app.start(&key, if running { Mode::Running } else { Mode::Play }).map_err(err)
}

#[tauri::command]
async fn sync_now(app: App<'_>, key: String) -> CmdResult<()> {
    app.start(&key, Mode::Sync).map_err(err)
}

#[tauri::command]
async fn retry_upload(app: App<'_>, key: String) -> CmdResult<()> {
    app.start(&key, Mode::Upload).map_err(err)
}

#[tauri::command]
async fn answer(app: App<'_>, key: String, answer: Answer) -> CmdResult<()> {
    app.answer(&key, answer).map_err(err)
}

#[tauri::command]
async fn resolve_conflict(app: App<'_>, key: String, world: String, resolution: Resolution) -> CmdResult<()> {
    app.resolve(&key, &world, resolution).await.map_err(err)
}

#[tauri::command]
async fn cancel(app: App<'_>, key: String) -> CmdResult<()> {
    app.cancel(&key).await.map_err(err)
}

#[tauri::command]
fn dismiss(app: App<'_>, key: String) {
    app.dismiss(&key);
}

fn show_window(handle: &AppHandle) {
    if let Some(w) = handle.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// While a session is running, the window asks before the app closes. True
/// if it does.
fn asks_before_closing(handle: &AppHandle) -> bool {
    let busy = handle.state::<Arc<Player<Desktop>>>().any_busy();
    if busy {
        show_window(handle);
        let _ = handle.emit("close-requested", ());
    }
    busy
}

const MAC_QUIT: &str = "quit";

/// The usual menu of a Mac app, but with a Quit item (Cmd+Q) of our own: the
/// normal one ends the app at once, even in the middle of an upload.
fn mac_menu(handle: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let menu = Menu::default(handle)?;
    if let Some(MenuItemKind::Submenu(app)) = menu.items()?.first() {
        if let Some(quit) = app.items()?.last() {
            app.remove(quit)?;
        }
        app.append(&MenuItem::with_id(handle, MAC_QUIT, "Quit mcsync", true, Some("Cmd+Q"))?)?;
    }
    Ok(menu)
}

/// Close the app although a session is running.
#[tauri::command]
async fn quit(handle: AppHandle, app: App<'_>) -> CmdResult<()> {
    // Free the worlds, but don't hang if the server is away. Worlds of a
    // running game stay locked until the lock expires.
    let free = async {
        for s in app.sessions() {
            let _ = app.cancel(&s.key).await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), free).await;
    handle.exit(0);
    Ok(())
}

// ---------- single worlds and maps ----------

#[tauri::command]
async fn pull_world(app: App<'_>, key: String, world: String, resolution: Option<Resolution>) -> CmdResult<Outcome> {
    app.download_world(&key, &world, resolution).await.map_err(err)
}

#[tauri::command]
async fn push_world(app: App<'_>, key: String, world: String, resolution: Option<Resolution>) -> CmdResult<Outcome> {
    app.upload_world(&key, &world, resolution).await.map_err(err)
}

#[tauri::command]
async fn sync_maps(app: App<'_>, key: String, item: Option<String>) -> CmdResult<Vec<MapReport>> {
    app.sync_maps(&key, item.as_deref()).await.map_err(err)
}

// ---------- settings ----------

#[derive(Serialize)]
struct SettingsView {
    settings: Settings,
    version: &'static str,
    curseforge_key_set: bool,
    git_token_set: bool,
}

#[tauri::command]
async fn get_settings() -> CmdResult<SettingsView> {
    Ok(SettingsView {
        settings: Settings::load().map_err(err)?,
        version: env!("CARGO_PKG_VERSION"),
        curseforge_key_set: Secret::CurseForgeApiKey.is_set(),
        git_token_set: Secret::GitToken.is_set(),
    })
}

#[tauri::command]
async fn save_settings(new: Settings) -> CmdResult<()> {
    // Only pairing changes the server, because the login belongs to it.
    let server_url = Settings::load().map_err(err)?.server_url;
    Settings { server_url, ..new }.save().map_err(err)
}

#[tauri::command]
async fn set_secret(name: String, value: String) -> CmdResult<()> {
    let secret = match name.as_str() {
        "curseforge-api-key" => Secret::CurseForgeApiKey,
        "git-token" => Secret::GitToken,
        _ => return Err(format!("unknown secret {name}")),
    };
    secret.set(value.trim()).map_err(err)
}

// ---------- files ----------

/// Show a file in the file manager.
#[tauri::command]
async fn reveal_path(handle: AppHandle, path: PathBuf) -> CmdResult<()> {
    let export_dir = Settings::load().map_err(err)?.export_dir;
    let path = path.canonicalize().map_err(err)?;
    if !may_reveal(&path, &[export_dir, data_dir().join("map-backups")]) {
        return Err("Only export files and mcsync backups can be shown.".into());
    }
    handle.opener().reveal_item_in_dir(&path).map_err(err)
}

fn may_reveal(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|r| r.canonicalize().is_ok_and(|r| path.starts_with(r)))
        || path.components().any(|c| c.as_os_str() == LOCAL_BACKUPS || c.as_os_str() == BACKUP_DIR)
}

/// Open the mods folder of an instance, to put files in by hand.
#[tauri::command]
async fn open_mods(handle: AppHandle, key: String) -> CmdResult<()> {
    let settings = Settings::load().map_err(err)?;
    let mods = launcher::find_instance(&settings.launchers, &key).map_err(err)?.game_dir.join("mods");
    std::fs::create_dir_all(&mods).map_err(err)?;
    handle.opener().open_path(mods.to_string_lossy(), None::<&str>).map_err(err)
}

/// Open mcsync's page, with its source code and license, in the browser.
#[tauri::command]
fn open_project_page(handle: AppHandle) -> CmdResult<()> {
    handle.opener().open_url("https://github.com/n1ji/mcsync", None::<&str>).map_err(err)
}

pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let mut builder = tauri::Builder::default();
    if cfg!(target_os = "macos") {
        builder = builder.menu(mac_menu).on_menu_event(|app, event| {
            if event.id() == MAC_QUIT && !asks_before_closing(app) {
                app.exit(0);
            }
        });
    }
    builder
        // Two copies would both sync when the game closes.
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show_window(app)))
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let player = Player::new(Desktop(app.handle().clone()));
            tauri::async_runtime::spawn(player.clone().watch());
            app.manage(player);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if asks_before_closing(window.app_handle()) {
                    api.prevent_close();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_overview,
            instance_detail,
            pair,
            test_connection,
            server_packs,
            get_pack,
            get_sessions,
            play,
            sync_now,
            retry_upload,
            answer,
            resolve_conflict,
            cancel,
            dismiss,
            quit,
            pull_world,
            push_world,
            sync_maps,
            get_settings,
            save_settings,
            set_secret,
            reveal_path,
            open_mods,
            open_project_page,
        ])
        .run(tauri::generate_context!())
        .expect("error while running mcsync");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exports_and_backups_can_be_revealed() {
        let tmp = std::env::temp_dir().canonicalize().unwrap();
        let roots = [tmp.clone(), PathBuf::from("does/not/exist")];
        assert!(may_reveal(&tmp.join("x.mrpack"), &roots));
        assert!(!may_reveal(tmp.parent().unwrap(), &roots));
        assert!(may_reveal(Path::new("/games/pack/saves/.mcsync-backups/World-1"), &[]));
        assert!(!may_reveal(Path::new("/games/pack/saves/World"), &[]));
    }
}
