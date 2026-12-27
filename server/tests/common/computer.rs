// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! A simulated computer: a launcher folder, an app data folder and a device
//! token.

use super::{ModHost, TestServer};
use mcsync_core::client::{Store, SyncClient, Tree};
use mcsync_core::config::Settings;
use mcsync_core::launcher::prism::PrismLauncher;
use mcsync_core::launcher::{Instance, Launcher};
use mcsync_core::pack::Lists;
use mcsync_core::packsync::{Choice, Installed, Outcome, PackSync, Pick, Report};
use mcsync_core::play::{Host, Player, SessionView};
use mcsync_core::resolve::Resolver;
use mcsync_core::Result;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// One computer: a Prism-format launcher, an app data dir and a device token.
pub struct Computer {
    pub client: SyncClient,
    pub resolver: Resolver,
    pub data: PathBuf,
    pub launcher: PrismLauncher,
    pub slug: String,
    /// Minecraft is running.
    pub game: Arc<AtomicBool>,
}

impl Computer {
    pub fn new(srv: &TestServer, host: &ModHost, tmp: &Path, n: usize) -> Self {
        let home = tmp.join(format!("computer-{n}"));
        std::fs::create_dir_all(home.join("PrismLauncher/instances")).unwrap();
        Computer {
            client: SyncClient::new(&srv.url, &srv.tokens[n]).unwrap(),
            resolver: host.resolver(),
            data: home.join("data"),
            launcher: PrismLauncher::open(&home.join("PrismLauncher")).unwrap(),
            slug: "my-pack".into(),
            game: Arc::default(),
        }
    }

    /// An instance called "My Pack" made by hand in the launcher.
    pub fn make_instance(&self, mods: &[&str]) -> Instance {
        let dir = self.launcher.data_dir().join("instances").join("My Pack");
        std::fs::create_dir_all(dir.join("minecraft/mods")).unwrap();
        std::fs::write(dir.join("instance.cfg"), "[General]\nname=My Pack\n").unwrap();
        let inst = |mc: &str| write_versions(&dir, mc, "0.15.11");
        inst("1.20.1");
        let inst = self.launcher.read_instance("My Pack").unwrap();
        for m in mods {
            put(&inst, &format!("mods/{m}"), m);
        }
        inst
    }

    pub fn sync_engine(&self) -> PackSync<'_> {
        PackSync { client: &self.client, resolver: &self.resolver, data_dir: &self.data, progress: &|_| {} }
    }

    pub async fn try_sync(&self, inst: &Instance, pick: Option<Pick>) -> Result<Outcome> {
        // Read again, as the app does: versions may have changed.
        let inst = self.launcher.read_instance(&inst.id).unwrap();
        self.sync_engine().sync(&inst, &self.slug, &Lists::default(), pick).await
    }

    pub async fn sync(&self, inst: &Instance) -> Report {
        match self.try_sync(inst, None).await.unwrap() {
            Outcome::Synced(r) => r,
            Outcome::NeedsChoice(c) => panic!("unexpected question: {c:?}"),
        }
    }

    pub async fn asks(&self, inst: &Instance) -> Choice {
        match self.try_sync(inst, None).await.unwrap() {
            Outcome::NeedsChoice(c) => c,
            Outcome::Synced(r) => panic!("expected a question: {r:?}"),
        }
    }

    /// The pack's files on the server.
    pub async fn on_server(&self) -> Tree {
        self.client.tree(Store::Packs, &self.slug).await.unwrap().unwrap().files
    }

    /// Change the pack on the server without mcsync's rules.
    pub async fn tamper(&self, change: impl FnOnce(&mut Tree)) {
        let mut pack = self.client.tree(Store::Packs, &self.slug).await.unwrap().unwrap();
        change(&mut pack.files);
        self.client.commit(Store::Packs, &self.slug, pack.revision, &pack.files).await.unwrap();
    }

    /// Make the pack look like version 0.1.1 wrote it, which did not store
    /// mods without a download.
    pub async fn drop_own_files(&self) {
        self.tamper(|files| files.retain(|path, _| !path.starts_with("files/"))).await;
    }

    pub async fn get(&self) -> (Instance, Report) {
        match self.sync_engine().install(&self.slug, &self.launcher, &self.data).await.unwrap() {
            Installed::Instance { instance, report } => (*instance, report),
            other => panic!("{other:?}"),
        }
    }
}

pub fn write_versions(dir: &Path, mc: &str, fabric: &str) {
    let pack = serde_json::json!({ "formatVersion": 1, "components": [
        { "uid": "net.minecraft", "version": mc },
        { "uid": "net.fabricmc.fabric-loader", "version": fabric },
    ]});
    std::fs::write(dir.join("mmc-pack.json"), pack.to_string()).unwrap();
}

pub fn put(inst: &Instance, rel: &str, content: &str) {
    let p = inst.game_dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

/// Set a config's modification time (seconds since 1970).
pub fn touch(inst: &Instance, rel: &str, secs: u64) {
    let f = std::fs::File::options().write(true).open(inst.game_dir.join(rel)).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)).unwrap();
}

pub fn remove(inst: &Instance, rel: &str) {
    std::fs::remove_file(inst.game_dir.join(rel)).unwrap();
}

pub fn read(inst: &Instance, rel: &str) -> String {
    std::fs::read_to_string(inst.game_dir.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

pub fn mods(inst: &Instance) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(inst.game_dir.join("mods"))
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

pub async fn setup() -> (TestServer, ModHost, tempfile::TempDir) {
    let host = ModHost::start().await;
    for (project, name) in [
        ("sodium", "sodium-1.jar"),
        ("sodium", "sodium-2.jar"),
        ("sodium", "sodium-3.jar"),
        ("lithium", "lithium-1.jar"),
        ("iris", "iris-1.jar"),
    ] {
        host.publish(project, name);
    }
    (super::start(|_| {}).await, host, tempfile::tempdir().unwrap())
}

/// What the app uses on a real computer, with this one's folders.
pub struct TestHost {
    client: SyncClient,
    resolver: Resolver,
    data: PathBuf,
    game: Arc<AtomicBool>,
    pub settings: Settings,
}

impl Host for TestHost {
    fn show(&self, _: Vec<SessionView>) {}
    fn settings(&self) -> Result<Settings> {
        Ok(self.settings.clone())
    }
    fn client(&self, _: &Settings) -> Result<SyncClient> {
        Ok(self.client.clone())
    }
    fn resolver(&self) -> Result<Resolver> {
        Ok(self.resolver.clone())
    }
    fn git_token(&self) -> Result<Option<String>> {
        Ok(None)
    }
    fn data_dir(&self) -> PathBuf {
        self.data.clone()
    }
    fn find_games(&self, dirs: &[PathBuf]) -> Vec<Option<u32>> {
        dirs.iter().map(|_| self.game.load(Ordering::Relaxed).then_some(1)).collect()
    }
    fn is_running(&self, _: u32) -> bool {
        self.game.load(Ordering::Relaxed)
    }
    fn poll(&self) -> Duration {
        Duration::from_millis(10)
    }
}

impl Computer {
    pub fn player(&self, change: impl FnOnce(&mut Settings)) -> Arc<Player<TestHost>> {
        let mut settings = Settings {
            server_url: Some("https://set.example".into()),
            repo_dir: self.data.join("repo"),
            export_dir: self.data.join("exports"),
            ..Default::default()
        };
        settings.launchers.prism.push(self.launcher.data_dir().to_path_buf());
        change(&mut settings);
        Player::new(TestHost {
            client: self.client.clone(),
            resolver: self.resolver.clone(),
            data: self.data.clone(),
            game: self.game.clone(),
            settings,
        })
    }
}
