// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Play sessions. Before the game: mods, worlds and maps are brought up to
//! date and the worlds are locked. After the game has closed: everything
//! goes back to the server and the locks are released.
//!
//! The app only shows [`SessionView`]s and passes on the user's answers.

use crate::client::SyncClient;
use crate::config::{data_dir, Secret, Settings};
use crate::error::{Error, Result};
use crate::launcher::{self, Instance, Launcher};
use crate::maps::{self, MapItem, MapReport};
use crate::pack::{self, Lists};
use crate::packsync::{self, mirror_dir, Choice, Installed, PackSync, Pick};
use crate::resolve::Resolver;
use crate::state::{instance_key, map_key, world_key, MapState, SyncState};
use crate::sync::{pull_world, push_world, Locks, Outcome, Resolution, WorldRef};
use crate::{blocking, git, process, world};
use futures_util::{FutureExt, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::AbortHandle;

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const AUTO_SCAN: Duration = Duration::from_secs(10);

/// The computer the sessions run on. Tests replace parts of it.
pub trait Host: Send + Sync + 'static {
    /// The sessions changed.
    fn show(&self, sessions: Vec<SessionView>);

    fn settings(&self) -> Result<Settings> {
        Settings::load()
    }
    fn client(&self, settings: &Settings) -> Result<SyncClient> {
        settings.connect()
    }
    fn resolver(&self) -> Result<Resolver> {
        Ok(Resolver::new(Secret::CurseForgeApiKey.get()?))
    }
    fn git_token(&self) -> Result<Option<String>> {
        Secret::GitToken.get()
    }
    fn data_dir(&self) -> PathBuf {
        data_dir()
    }
    /// For each folder, the process id of Minecraft running from it.
    fn find_games(&self, game_dirs: &[PathBuf]) -> Vec<Option<u32>> {
        process::find_games(game_dirs)
    }
    fn is_running(&self, pid: u32) -> bool {
        process::is_running(pid)
    }
    /// How often to look whether the game has started or closed.
    fn poll(&self) -> Duration {
        Duration::from_secs(3)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Sync, wait for the game, sync again.
    Play,
    /// Sync without playing.
    Sync,
    /// The game was started without mcsync: sync when it closes.
    Running,
    /// Try the upload after the game again.
    Upload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    SyncingMods,
    SyncingWorlds,
    WaitingForGame,
    Playing,
    Uploading,
    /// Waiting for the user: see `question` and `conflicts`.
    NeedsAnswer,
    Done,
    Failed,
    /// The game has closed, but not everything reached the server.
    UploadFailed,
}

/// What the user has to decide about the mods. No locks are held meanwhile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Question {
    /// Both sides have mods, and they differ.
    Choice(Choice),
    /// These have to be downloaded by hand.
    Missing { files: Vec<String> },
    /// Mods could not be synced.
    Failed { error: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    /// Use the server's mods.
    Server,
    /// Use this computer's mods.
    Local,
    /// Give this instance a pack of its own.
    Separate,
    /// Look again; the user changed something.
    Retry,
    /// Go on although files are missing.
    WithoutMissing,
    /// Go on with the mods as they are.
    SkipMods,
}

/// A world that changed on this computer and on another one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conflict {
    pub world: String,
    pub server_version: u64,
    pub base_version: Option<u64>,
    /// Found after the game, when uploading.
    pub uploading: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionView {
    pub key: String,
    /// Instance name.
    pub name: String,
    /// Launcher to start the game from.
    pub launcher: String,
    pub phase: Phase,
    /// What is happening right now.
    pub progress: Option<String>,
    pub question: Option<Question>,
    pub conflicts: Vec<Conflict>,
    /// What has been done, one sentence each.
    pub notes: Vec<String>,
    pub error: Option<String>,
}

struct Session {
    view: SessionView,
    mode: Mode,
    skip_mods: bool,
    locks: Arc<Locks>,
    task: Option<AbortHandle>,
    /// Told when a conflict is resolved.
    resolved: Arc<Notify>,
}

impl Session {
    /// Something is going on that a second session would disturb.
    fn is_busy(&self) -> bool {
        match self.view.phase {
            Phase::Done | Phase::Failed | Phase::UploadFailed => false,
            Phase::NeedsAnswer => self.view.question.is_none(),
            _ => true,
        }
    }
}

/// One instance and what it needs to talk to the server.
struct Ctx {
    settings: Settings,
    client: SyncClient,
    inst: Instance,
}

pub struct Player<H> {
    pub host: H,
    sessions: Mutex<BTreeMap<String, Session>>,
}

fn invalid<T>(text: &str) -> Result<T> {
    Err(Error::Invalid(text.into()))
}

impl<H: Host> Player<H> {
    pub fn new(host: H) -> Arc<Self> {
        Arc::new(Player { host, sessions: Mutex::default() })
    }

    // -------------------------------------------------------- session list

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Session>> {
        self.sessions.lock().expect("sessions")
    }

    pub fn sessions(&self) -> Vec<SessionView> {
        self.lock().values().map(|s| s.view.clone()).collect()
    }

    pub fn is_busy(&self, key: &str) -> bool {
        self.lock().get(key).is_some_and(Session::is_busy)
    }

    /// A session is running that has something to upload later.
    pub fn any_busy(&self) -> bool {
        self.lock().values().any(Session::is_busy)
    }

    fn update(&self, key: &str, f: impl FnOnce(&mut Session)) {
        if let Some(s) = self.lock().get_mut(key) {
            f(s);
        }
        self.host.show(self.sessions());
    }

    fn phase(&self, key: &str, phase: Phase) {
        self.update(key, |s| {
            s.view.phase = phase;
            s.view.progress = None;
        });
    }

    fn progress(&self, key: &str, text: String) {
        self.update(key, |s| s.view.progress = Some(text));
    }

    fn note(&self, key: &str, text: impl Into<String>) {
        let text = text.into();
        self.update(key, |s| s.view.notes.push(text));
    }

    // -------------------------------------------------------------- helpers

    fn state_path(&self) -> PathBuf {
        self.host.data_dir().join("state.json")
    }

    pub fn state(&self) -> Result<SyncState> {
        SyncState::load(&self.state_path())
    }

    fn ctx(&self, key: &str) -> Result<Ctx> {
        let settings = self.host.settings()?;
        let client = self.host.client(&settings)?;
        let inst = launcher::find_instance(&settings.launchers, key)?;
        Ok(Ctx { settings, client, inst })
    }

    pub(crate) fn find_game(&self, inst: &Instance) -> Option<u32> {
        self.host.find_games(std::slice::from_ref(&inst.game_dir)).pop().flatten()
    }

    fn check_game_closed(&self, inst: &Instance) -> Result<()> {
        match self.find_game(inst) {
            Some(_) => invalid("Minecraft is running from this instance. Quit it first."),
            None => Ok(()),
        }
    }

    /// Worlds of an instance: the local ones and those other computers
    /// added to the pack.
    pub fn worlds(&self, slug: &str, inst: &Instance) -> Vec<String> {
        let mut names = world::list_worlds(&inst.game_dir);
        for n in pack::pack_worlds(&mirror_dir(&self.host.data_dir(), slug)) {
            if !names.contains(&n) {
                names.push(n);
            }
        }
        names.sort();
        names
    }

    fn map_items(&self, ctx: &Ctx, slug: &str) -> Vec<MapItem> {
        maps::map_items(&ctx.inst.game_dir, &ctx.settings.maps, &mirror_dir(&self.host.data_dir(), slug))
    }

    /// Worlds and maps from here that are on the server, for the pack.
    fn lists(&self, ctx: &Ctx, slug: &str) -> Result<Lists> {
        let (state, dir) = (self.state()?, &ctx.inst.game_dir);
        let mut maps = maps::list_map_items(dir, &ctx.settings.maps);
        maps.retain(|m| state.map_items.get(&map_key(dir, &m.id(slug))).is_some_and(|s| s.revision > 0));
        Ok(Lists { worlds: state.synced_worlds(dir), maps })
    }

    async fn sync_world(
        &self,
        ctx: &Ctx,
        slug: &str,
        name: &str,
        upload: bool,
        resolution: Option<Resolution>,
    ) -> Result<Outcome> {
        let (session, shown) = (instance_key(&ctx.inst), AtomicU64::new(0));
        let progress = |done: u64, total: u64| {
            let percent = done * 100 / total.max(1);
            if shown.swap(percent, Ordering::Relaxed) != percent {
                self.progress(&session, format!("{} {name}: {percent}%", if upload { "Uploading" } else { "Downloading" }));
            }
        };
        let id = world::world_id(slug, name);
        let w = WorldRef { game_dir: &ctx.inst.game_dir, world: name, id, progress: &progress };
        // Work on a copy, so the state file stays free during the transfer.
        let mut state = self.state()?;
        let out = if upload {
            push_world(&ctx.client, &mut state, &w, resolution).await
        } else {
            pull_world(&ctx.client, &mut state, &w, resolution).await
        };
        let key = world_key(&ctx.inst.game_dir, name);
        if let (Ok(_), Some(entry)) = (&out, state.worlds.remove(&key)) {
            SyncState::update(&self.state_path(), |s| s.worlds.insert(key, entry))?;
        }
        out
    }

    /// Merge the map data of an instance, or of one world or server.
    async fn merge_maps(&self, ctx: &Ctx, slug: &str, only: Option<&str>) -> (Vec<MapReport>, Vec<String>) {
        let (mut reports, mut errors) = (Vec::new(), Vec::new());
        for item in self.map_items(ctx, slug).into_iter().filter(|i| only.is_none_or(|n| i.name == n)) {
            let id = item.id(slug);
            let paths = maps::MapPaths::under(&self.host.data_dir(), &id);
            let res = maps::sync_map(&ctx.client, &item, &id, &paths).await.and_then(|r| {
                let key = map_key(&ctx.inst.game_dir, &id);
                let entry = MapState { revision: r.revision, fingerprint: world::fingerprint(&item.dir)? };
                SyncState::update(&self.state_path(), |s| s.map_items.insert(key, entry))?;
                Ok(r)
            });
            match res {
                Ok(r) => reports.push(r),
                Err(e) => errors.push(format!("{}: {e}", item.label())),
            }
        }
        (reports, errors)
    }

    // ------------------------------------------------------------- sessions

    pub fn start(self: &Arc<Self>, key: &str, mode: Mode) -> Result<()> {
        self.begin(key, mode, None)
    }

    /// Answer the question about mods; the session starts over with it.
    pub fn answer(self: &Arc<Self>, key: &str, answer: Answer) -> Result<()> {
        let mode = self.lock().get(key).filter(|s| s.view.question.is_some()).map(|s| s.mode);
        match mode {
            Some(mode) => self.begin(key, mode, Some(answer)),
            None => invalid("This question was already answered."),
        }
    }

    fn begin(self: &Arc<Self>, key: &str, mode: Mode, answer: Option<Answer>) -> Result<()> {
        let ctx = self.ctx(key)?;
        if mode != Mode::Running {
            self.check_game_closed(&ctx.inst)?;
        }
        let locks = Arc::new(Locks::new(&ctx.client));
        {
            let mut all = self.lock();
            let old = all.get(key);
            if old.is_some_and(Session::is_busy) {
                return invalid("This instance is already syncing.");
            }
            // An answer continues the session that asked.
            let old = old.filter(|_| answer.is_some());
            let session = Session {
                view: SessionView {
                    key: key.to_string(),
                    name: ctx.inst.name.clone(),
                    launcher: ctx.inst.launcher_label.clone(),
                    phase: Phase::SyncingMods,
                    progress: None,
                    question: None,
                    conflicts: Vec::new(),
                    notes: old.map(|s| s.view.notes.clone()).unwrap_or_default(),
                    error: None,
                },
                mode,
                skip_mods: answer == Some(Answer::SkipMods),
                locks: locks.clone(),
                task: None,
                resolved: Arc::default(),
            };
            all.insert(key.to_string(), session);
        }
        let (me, k) = (self.clone(), key.to_string());
        let task = tokio::spawn(async move { me.run(&k, &ctx, &locks, mode, answer).await });
        self.update(key, |s| s.task = Some(task.abort_handle()));
        Ok(())
    }

    async fn run(&self, key: &str, ctx: &Ctx, locks: &Locks, mode: Mode, answer: Option<Answer>) {
        let end = self.steps(key, ctx, locks, mode, answer).await;
        locks.release_all().await;
        self.update(key, |s| {
            s.view.progress = None;
            match end {
                Ok(phase) => s.view.phase = phase,
                Err(e) => {
                    s.view.phase = Phase::Failed;
                    s.view.error = Some(e.to_string());
                }
            }
        });
    }

    async fn steps(&self, key: &str, ctx: &Ctx, locks: &Locks, mode: Mode, answer: Option<Answer>) -> Result<Phase> {
        if matches!(mode, Mode::Play | Mode::Sync) {
            if answer != Some(Answer::SkipMods) {
                if let Some(q) = self.mods_before(key, ctx, answer).await? {
                    self.update(key, |s| s.view.question = Some(q));
                    return Ok(Phase::NeedsAnswer);
                }
            }
            self.phase(key, Phase::SyncingWorlds);
            self.worlds_before(key, ctx, locks).await?;
            self.maps_for(key, ctx).await?;
            self.conflicts_resolved(key).await;
        }
        if mode == Mode::Running {
            self.lock_running(key, ctx, locks).await?;
        }
        if mode == Mode::Play {
            self.phase(key, Phase::WaitingForGame);
            if !self.game_started(ctx).await {
                self.note(key, "Minecraft was not started, so the worlds are free for other computers again.");
                return Ok(Phase::Done);
            }
        }
        if matches!(mode, Mode::Play | Mode::Running) {
            self.phase(key, Phase::Playing);
            self.game_closed(ctx).await;
        }
        self.phase(key, Phase::Uploading);
        self.upload(key, ctx, locks, mode != Mode::Sync).await
    }

    /// Sync the mods. Returns a question if the user has to decide.
    async fn mods_before(&self, key: &str, ctx: &Ctx, answer: Option<Answer>) -> Result<Option<Question>> {
        let data_dir = self.host.data_dir();
        let resolver = self.host.resolver()?;
        let progress = |text: String| self.progress(key, text);
        let packs = PackSync { client: &ctx.client, resolver: &resolver, data_dir: &data_dir, progress: &progress };
        let state = self.state()?;
        let slug = match answer {
            Some(Answer::Separate) => packs.separate_slug(&ctx.inst.name).await?,
            _ => state.slug_for(&ctx.inst),
        };
        if answer == Some(Answer::WithoutMissing) {
            packsync::accept_missing(&data_dir, &ctx.inst)?;
        }
        let pick = match answer {
            Some(Answer::Server) => Some(Pick::Server),
            Some(Answer::Local) => Some(Pick::Local),
            _ => None,
        };
        match packs.sync(&ctx.inst, &slug, &self.lists(ctx, &slug)?, pick).await {
            Ok(packsync::Outcome::Synced(r)) => {
                self.link(&ctx.inst, &slug)?;
                self.update(key, |s| s.view.notes.extend(r.notes()));
                Ok((!r.missing.is_empty()).then_some(Question::Missing { files: r.missing }))
            }
            Ok(packsync::Outcome::NeedsChoice(c)) => Ok(Some(Question::Choice(c))),
            Err(e) if e.is_offline() => Err(e),
            Err(e) => Ok(Some(Question::Failed { error: e.to_string() })),
        }
    }

    fn link(&self, inst: &Instance, slug: &str) -> Result<()> {
        let key = instance_key(inst);
        SyncState::update(&self.state_path(), |s| s.links.insert(key, slug.to_string())).map(|_| ())
    }

    /// Lock and download the worlds. Ones that changed on both sides become
    /// conflicts of the session.
    async fn worlds_before(&self, key: &str, ctx: &Ctx, locks: &Locks) -> Result<()> {
        let slug = self.state()?.slug_for(&ctx.inst);
        let worlds = self.worlds(&slug, &ctx.inst);
        // All locks first, so nobody starts playing while we download.
        futures_util::stream::iter(worlds.clone())
            .map(|name| {
                let id = world::world_id(&slug, &name);
                async move { locks.take(&id).await.map_err(|e| Error::Invalid(format!("{name}: {e}"))) }.boxed()
            })
            .buffer_unordered(8)
            .try_collect::<()>()
            .await?;
        for name in &worlds {
            self.progress(key, format!("Checking {name}"));
            match self.sync_world(ctx, &slug, name, false, None).await {
                Ok(Outcome::Conflict { server_version, base_version }) => self.update(key, |s| {
                    let world = name.clone();
                    s.view.conflicts.push(Conflict { world, server_version, base_version, uploading: false });
                }),
                Ok(Outcome::Pulled { .. }) => self.note(key, format!("Downloaded the newest {name}.")),
                Ok(_) => {}
                Err(e) => return Err(Error::Invalid(format!("Could not download {name}: {e}"))),
            }
        }
        Ok(())
    }

    /// The game is already running: too late to download, but keep other
    /// computers from starting the same worlds.
    async fn lock_running(&self, key: &str, ctx: &Ctx, locks: &Locks) -> Result<()> {
        let slug = self.state()?.slug_for(&ctx.inst);
        for name in self.worlds(&slug, &ctx.inst) {
            if let Err(e) = locks.take(&world::world_id(&slug, &name)).await {
                self.note(key, format!("{name} could not be locked: {e}."));
            }
        }
        Ok(())
    }

    /// Map problems are only notes; they never keep anyone from playing.
    async fn maps_for(&self, key: &str, ctx: &Ctx) -> Result<()> {
        self.progress(key, "Merging maps".into());
        let slug = self.state()?.slug_for(&ctx.inst);
        let (reports, errors) = self.merge_maps(ctx, &slug, None).await;
        let changed = reports.iter().filter(|r| r.downloaded + r.uploaded + r.merged > 0).count();
        if changed > 0 {
            self.note(key, format!("Merged {changed} map{}.", if changed == 1 { "" } else { "s" }));
        }
        let unmerged: usize = reports.iter().map(|r| r.unmerged.len()).sum();
        if unmerged > 0 {
            self.note(key, format!("{unmerged} waypoint files have an unknown format, so only the newer copy was kept. The other one is in the map backup."));
        }
        for e in errors {
            self.note(key, format!("Map not synced: {e}."));
        }
        Ok(())
    }

    async fn conflicts_resolved(&self, key: &str) {
        let resolved = self.lock().get(key).map(|s| s.resolved.clone());
        let Some(resolved) = resolved else { return };
        while self.lock().get(key).is_some_and(|s| !s.view.conflicts.is_empty()) {
            self.phase(key, Phase::NeedsAnswer);
            resolved.notified().await;
        }
    }

    async fn game_started(&self, ctx: &Ctx) -> bool {
        let start = Instant::now();
        while start.elapsed() < LAUNCH_TIMEOUT {
            if self.find_game(&ctx.inst).is_some() {
                return true;
            }
            tokio::time::sleep(self.host.poll()).await;
        }
        false
    }

    async fn game_closed(&self, ctx: &Ctx) {
        // Look again after each exit: launchers restart the game after a
        // crash or an update.
        while let Some(pid) = self.find_game(&ctx.inst) {
            while self.host.is_running(pid) {
                tokio::time::sleep(self.host.poll()).await;
            }
            tokio::time::sleep(self.host.poll()).await;
        }
    }

    async fn upload(&self, key: &str, ctx: &Ctx, locks: &Locks, with_maps: bool) -> Result<Phase> {
        let slug = self.state()?.slug_for(&ctx.inst);
        let mut errors = Vec::new();
        for name in world::list_worlds(&ctx.inst.game_dir) {
            self.progress(key, format!("Uploading {name}"));
            let id = world::world_id(&slug, &name);
            let res = match locks.take(&id).await {
                Ok(()) => self.sync_world(ctx, &slug, &name, true, None).await,
                Err(e) => Err(e),
            };
            match res {
                Ok(Outcome::Conflict { server_version, base_version }) => {
                    self.update(key, |s| {
                        s.view.conflicts.push(Conflict { world: name, server_version, base_version, uploading: true })
                    });
                    continue; // stays locked until the user has decided
                }
                Ok(Outcome::Pushed { .. }) => self.note(key, format!("Uploaded {name}.")),
                Ok(_) => {}
                Err(e) => errors.push(format!("{name} was not uploaded: {e}.")),
            }
            if let Err(e) = locks.release(&id).await {
                tracing::warn!("could not release the lock on {id}: {e}");
            }
        }
        if with_maps {
            self.maps_for(key, ctx).await?;
        }
        if !self.lock().get(key).is_some_and(|s| s.skip_mods) {
            if let Err(e) = self.mods_after(key, ctx, &slug).await {
                errors.push(format!("Mods and settings were not uploaded: {e}."));
            }
        }
        self.conflicts_resolved(key).await;
        if errors.is_empty() {
            return Ok(Phase::Done);
        }
        self.update(key, |s| s.view.error = Some(errors.join(" ")));
        Ok(Phase::UploadFailed)
    }

    /// Upload mods and settings that changed while playing, and tell other
    /// computers about new worlds and maps.
    async fn mods_after(&self, key: &str, ctx: &Ctx, slug: &str) -> Result<()> {
        let data_dir = self.host.data_dir();
        let resolver = self.host.resolver()?;
        let progress = |text: String| self.progress(key, text);
        let packs = PackSync { client: &ctx.client, resolver: &resolver, data_dir: &data_dir, progress: &progress };
        match packs.sync(&ctx.inst, slug, &self.lists(ctx, slug)?, None).await? {
            packsync::Outcome::Synced(r) => {
                self.link(&ctx.inst, slug)?;
                self.update(key, |s| s.view.notes.extend(r.notes()));
            }
            packsync::Outcome::NeedsChoice(_) => {
                self.note(key, "Your mods and the server's differ. mcsync asks about it when you press Play.");
                return Ok(());
            }
        }
        if let Some(url) = ctx.settings.git_repo_url.clone().filter(|u| !u.trim().is_empty()) {
            self.progress(key, "Backing up to git".into());
            let (repo, slug, dir) = (ctx.settings.repo_dir.clone(), slug.to_string(), mirror_dir(&data_dir, slug));
            let res = match self.host.git_token() {
                Ok(token) => blocking(move || git::backup_pack(&repo, &url, token, &slug, &dir)).await?,
                Err(e) => Err(e),
            };
            match res {
                Ok(true) => self.note(key, "Backed up the pack to git."),
                Ok(false) => {}
                Err(e) => self.note(key, format!("The git backup failed: {e}.")),
            }
        }
        Ok(())
    }

    /// Carry out the user's decision about a world that changed twice.
    pub async fn resolve(&self, key: &str, world: &str, resolution: Resolution) -> Result<()> {
        let found = self.lock().get(key).and_then(|s| {
            let c = s.view.conflicts.iter().find(|c| c.world == world)?;
            Some((c.uploading, s.locks.clone(), s.resolved.clone()))
        });
        let Some((uploading, locks, resolved)) = found else {
            return invalid("This conflict was already resolved.");
        };
        let ctx = self.ctx(key)?;
        let slug = self.state()?.slug_for(&ctx.inst);
        self.sync_world(&ctx, &slug, world, uploading, Some(resolution)).await?;
        if uploading {
            locks.release(&world::world_id(&slug, world)).await?;
        }
        self.update(key, |s| {
            s.view.conflicts.retain(|c| c.world != world);
            if s.view.conflicts.is_empty() && s.view.phase == Phase::NeedsAnswer {
                s.view.phase = if uploading { Phase::Uploading } else { Phase::SyncingWorlds };
            }
            s.view.notes.push(match resolution {
                Resolution::KeepServer => format!("{world}: took the server's copy. Yours is in saves/{}.", world::LOCAL_BACKUPS),
                Resolution::KeepLocal => format!("{world}: kept your copy. The server's is in saves/{}.", world::LOCAL_BACKUPS),
            });
        });
        resolved.notify_one();
        Ok(())
    }

    /// Stop a session and free its worlds.
    pub async fn cancel(&self, key: &str) -> Result<()> {
        let (task, locks, phase) = match self.lock().get(key) {
            Some(s) if s.view.phase == Phase::Playing => {
                return invalid("Minecraft is still running. mcsync uploads your worlds when you quit the game.")
            }
            Some(s) => (s.task.clone(), s.locks.clone(), s.view.phase),
            None => return Ok(()),
        };
        if let Some(t) = task {
            t.abort();
        }
        locks.release_all().await;
        self.update(key, |s| {
            s.view.progress = None;
            s.view.question = None;
            let unsent = phase == Phase::Uploading || s.view.conflicts.iter().any(|c| c.uploading);
            s.view.conflicts.clear();
            s.view.phase = if unsent { Phase::UploadFailed } else { Phase::Done };
            s.view.notes.push("Stopped.".into());
        });
        Ok(())
    }

    /// Remove a finished session from the list.
    pub fn dismiss(&self, key: &str) {
        {
            let mut all = self.lock();
            if all.get(key).is_some_and(|s| !s.is_busy()) {
                all.remove(key);
            }
        }
        self.host.show(self.sessions());
    }

    /// Auto mode: notice games that were started straight from a launcher.
    pub async fn watch(self: Arc<Self>) {
        loop {
            tokio::time::sleep(AUTO_SCAN).await;
            if let Err(e) = self.adopt_running_games() {
                tracing::warn!("auto mode: {e}");
            }
        }
    }

    pub fn adopt_running_games(self: &Arc<Self>) -> Result<()> {
        let settings = self.host.settings()?;
        if !settings.auto_mode || settings.server_url.is_none() {
            return Ok(());
        }
        let state = self.state()?;
        let (keys, dirs): (Vec<String>, Vec<PathBuf>) = launcher::detect(&settings.launchers)
            .iter()
            .flat_map(|l| l.list_instances().unwrap_or_default())
            .map(|i| (instance_key(&i), i.game_dir))
            .filter(|(key, _)| state.links.contains_key(key) && !self.is_busy(key))
            .unzip();
        if dirs.is_empty() {
            return Ok(());
        }
        for (key, game) in keys.iter().zip(self.host.find_games(&dirs)) {
            if game.is_some() {
                self.start(key, Mode::Running)?;
            }
        }
        Ok(())
    }

    // ---------------------------------------------------- without a session

    fn idle_ctx(&self, key: &str) -> Result<Ctx> {
        if self.is_busy(key) {
            return invalid("This instance is syncing. Wait until it is done.");
        }
        let ctx = self.ctx(key)?;
        self.check_game_closed(&ctx.inst)?;
        Ok(ctx)
    }

    /// Download one world.
    pub async fn download_world(&self, key: &str, name: &str, resolution: Option<Resolution>) -> Result<Outcome> {
        let ctx = self.idle_ctx(key)?;
        let slug = self.state()?.slug_for(&ctx.inst);
        self.sync_world(&ctx, &slug, name, false, resolution).await
    }

    /// Upload one world.
    pub async fn upload_world(&self, key: &str, name: &str, resolution: Option<Resolution>) -> Result<Outcome> {
        let ctx = self.idle_ctx(key)?;
        let slug = self.state()?.slug_for(&ctx.inst);
        let locks = Locks::new(&ctx.client);
        locks.take(&world::world_id(&slug, name)).await?;
        let out = self.sync_world(&ctx, &slug, name, true, resolution).await;
        locks.release_all().await;
        out
    }

    /// Merge the maps of an instance, or only those of one world or server.
    pub async fn sync_maps(&self, key: &str, only: Option<&str>) -> Result<Vec<MapReport>> {
        let ctx = self.idle_ctx(key)?;
        let slug = self.state()?.slug_for(&ctx.inst);
        let (reports, errors) = self.merge_maps(&ctx, &slug, only).await;
        if errors.is_empty() {
            Ok(reports)
        } else {
            Err(Error::Invalid(errors.join("; ")))
        }
    }

    /// Put a pack from the server into a launcher.
    pub async fn install(
        &self,
        slug: &str,
        launcher: &dyn Launcher,
        progress: &(dyn Fn(String) + Send + Sync),
    ) -> Result<Installed> {
        let settings = self.host.settings()?;
        let client = self.host.client(&settings)?;
        let data_dir = self.host.data_dir();
        let resolver = self.host.resolver()?;
        let packs = PackSync { client: &client, resolver: &resolver, data_dir: &data_dir, progress };
        let out = packs.install(slug, launcher, &settings.export_dir).await?;
        if let Installed::Instance { instance, .. } = &out {
            self.link(instance, slug)?;
        }
        Ok(out)
    }
}
