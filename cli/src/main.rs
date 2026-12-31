// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

use anyhow::{anyhow, bail, Result};
use clap::{Parser, Subcommand, ValueEnum};
use mcsync_core::client::Store;
use mcsync_core::config::{data_dir, Secret, Settings};
use mcsync_core::launcher::{self, Instance, Launcher, LauncherKind};
use mcsync_core::manifest::{slugify, write_mrpack, Manifest};
use mcsync_core::maps;
use mcsync_core::packsync::{mirror_dir, Installed, PackSync};
use mcsync_core::pairing;
use mcsync_core::play::{Answer, Host, Mode, Phase, Player, Question, SessionView};
use mcsync_core::resolve::Resolver;
use mcsync_core::state::{instance_key, SyncState};
use mcsync_core::sync::{Outcome, Resolution};
use std::io::BufRead;
use std::path::PathBuf;
use tokio::sync::watch;

#[derive(Parser)]
#[command(name = "mcsync", version, about = "Sync Minecraft packs, worlds and maps across launchers and computers")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args, Clone)]
struct Target {
    /// Launcher: prism, pinecone, modrinth or curseforge
    #[arg(long)]
    launcher: String,
    /// Use this launcher data dir instead of the detected one
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

#[derive(clap::Args, Clone)]
struct InstanceArg {
    #[command(flatten)]
    target: Target,
    /// Instance folder name or display name
    #[arg(long)]
    instance: String,
}

/// Answers for a run without anyone to ask.
#[derive(clap::Args, Clone)]
struct Answers {
    /// If mods differ or are missing
    #[arg(long, value_enum)]
    mods: Option<ModsAnswer>,
    /// If a world changed on two computers
    #[arg(long, value_enum)]
    resolve: Option<Keep>,
}

#[derive(Clone, Copy, ValueEnum)]
enum ModsAnswer {
    /// Use the server's mods; yours move to a backup
    Server,
    /// Use this computer's mods, on all computers
    Local,
    /// Make this instance a pack of its own
    Separate,
    /// Go on although some mods have to be downloaded by hand
    WithoutMissing,
    /// Leave mods and settings alone this time
    Skip,
}

#[derive(Clone, Copy, ValueEnum)]
enum Keep {
    /// Keep the server's copy; yours moves to a backup
    KeepServer,
    /// Keep this computer's copy; the server's is saved as a backup
    KeepLocal,
}

#[derive(Subcommand)]
enum Cmd {
    /// Connect this computer with the line that `mcsync-server pair` prints
    Pair {
        /// https://your.server#XXXX-XXXX-XXXX (asks if left out)
        code: Option<String>,
    },
    /// List detected launchers and their instances
    Detect {
        #[arg(long)]
        json: bool,
    },
    /// List packs on the server
    Packs,
    /// Put a pack from the server into a launcher
    Get {
        #[arg(long)]
        pack: String,
        #[command(flatten)]
        target: Target,
    },
    /// Sync, wait for the game, and sync again when it closes
    Play {
        #[command(flatten)]
        inst: InstanceArg,
        #[command(flatten)]
        answers: Answers,
    },
    /// Sync mods, worlds and maps without playing
    Sync {
        #[command(flatten)]
        inst: InstanceArg,
        #[command(flatten)]
        answers: Answers,
    },
    /// Write a pack from the server as a .mrpack file
    Mrpack {
        #[arg(long)]
        pack: String,
        #[arg(short, long)]
        out: PathBuf,
    },
    /// List worlds on the server
    Worlds,
    /// Upload one world
    PushWorld {
        #[command(flatten)]
        inst: InstanceArg,
        #[arg(long)]
        world: String,
        #[arg(long, value_enum)]
        resolve: Option<Keep>,
    },
    /// Download one world
    PullWorld {
        #[command(flatten)]
        inst: InstanceArg,
        #[arg(long)]
        world: String,
        #[arg(long, value_enum)]
        resolve: Option<Keep>,
    },
    /// List JourneyMap / Xaero map data of an instance and the maps on the server
    Maps {
        #[command(flatten)]
        inst: InstanceArg,
    },
    /// Merge map data (tiles: newest wins; waypoints: union) with the server
    SyncMaps {
        #[command(flatten)]
        inst: InstanceArg,
        /// Only this world/server folder name (default: all)
        #[arg(long)]
        item: Option<String>,
    },
    /// Show or change settings
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    Show,
    /// Set server-url, git-repo-url, repo-dir, export-dir, prism-dir (adds),
    /// modrinth-dir, curseforge-dir, auto-mode, map-sync, journeymap-roots,
    /// xaero-minimap-roots, xaero-worldmap-roots
    Set { key: String, value: String },
    /// Store a secret in the OS keychain, read from stdin:
    /// device-token, curseforge-api-key, git-token
    Secret { name: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let settings = Settings::load()?;
    run(cli.cmd, settings).await
}

/// Pick a launcher by name. "pinecone" and "prism" both mean Prism format;
/// with several Prism-format installs, the label decides. A data dir from
/// the command line is added to `settings` for the rest of the run.
fn find_launcher(settings: &mut Settings, t: &Target) -> Result<Box<dyn Launcher>> {
    let kind = LauncherKind::parse(&t.launcher).ok_or_else(|| anyhow!("unknown launcher '{}'", t.launcher))?;
    if let Some(dir) = &t.data_dir {
        let l: Option<Box<dyn Launcher>> = match kind {
            LauncherKind::Prism => {
                settings.launchers.prism.push(dir.clone());
                launcher::prism::PrismLauncher::open(dir).map(|l| Box::new(l) as _)
            }
            LauncherKind::Modrinth => {
                settings.launchers.modrinth = Some(dir.clone());
                launcher::modrinth::ModrinthApp::open(dir).map(|l| Box::new(l) as _)
            }
            LauncherKind::CurseForge => {
                settings.launchers.curseforge = Some(dir.clone());
                launcher::curseforge::CurseForge::open(dir).map(|l| Box::new(l) as _)
            }
        };
        return l.ok_or_else(|| anyhow!("{} is not a {kind} data dir", dir.display()));
    }
    let mut all: Vec<_> = launcher::detect(&settings.launchers).into_iter().filter(|l| l.kind() == kind).collect();
    if all.is_empty() {
        bail!("no {kind} launcher detected; pass --data-dir or set a path override");
    }
    let wanted = t.launcher.to_lowercase();
    let pos = all
        .iter()
        .position(|l| {
            let label = l.label().to_lowercase();
            (wanted.contains("pinecone") || wanted.contains("ely")) && label.contains("pinecone")
                || wanted.starts_with("prism") && label.starts_with("prism launcher")
        })
        .unwrap_or(0);
    Ok(all.swap_remove(pos))
}

fn find_instance(settings: &mut Settings, a: &InstanceArg) -> Result<Instance> {
    let l = find_launcher(settings, &a.target)?;
    let mut all = l.list_instances()?;
    let wanted = a.instance.to_lowercase();
    let pos = all
        .iter()
        .position(|i| i.id == a.instance)
        .or_else(|| all.iter().position(|i| i.name.to_lowercase() == wanted || i.id.to_lowercase() == wanted))
        .ok_or_else(|| anyhow!("no instance '{}' in {}", a.instance, l.label()))?;
    Ok(all.swap_remove(pos))
}

/// Comma-separated list of relative folders.
fn split_list(v: &str) -> Vec<String> {
    v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

fn resolution(k: Option<Keep>) -> Option<Resolution> {
    k.map(|k| match k {
        Keep::KeepServer => Resolution::KeepServer,
        Keep::KeepLocal => Resolution::KeepLocal,
    })
}

fn print_outcome(o: &Outcome) -> Result<()> {
    match o {
        Outcome::Conflict { server_version, base_version } => {
            println!(
                "CONFLICT: server is at v{server_version}, your copy was based on {}.",
                base_version.map(|v| format!("v{v}")).unwrap_or_else(|| "nothing (never synced)".into())
            );
            println!("Re-run with --resolve keep-server (backs up your copy) or --resolve keep-local (backs up the server copy).");
            std::process::exit(2);
        }
        other => println!("{}", serde_json::to_string_pretty(other)?),
    }
    Ok(())
}

/// Runs sessions for the terminal.
struct Terminal {
    settings: Settings,
    changed: watch::Sender<()>,
}

impl Host for Terminal {
    fn show(&self, _: Vec<SessionView>) {
        self.changed.send_replace(());
    }
    fn settings(&self) -> mcsync_core::Result<Settings> {
        Ok(self.settings.clone())
    }
}

fn player(settings: Settings) -> (std::sync::Arc<Player<Terminal>>, watch::Receiver<()>) {
    let (changed, seen) = watch::channel(());
    (Player::new(Terminal { settings, changed }), seen)
}

fn phase_text(v: &SessionView) -> String {
    match v.phase {
        Phase::SyncingMods => "Syncing mods and settings".into(),
        Phase::SyncingWorlds => "Syncing worlds and maps".into(),
        Phase::WaitingForGame => format!("Ready. Start \"{}\" in {}.", v.name, v.launcher),
        Phase::Playing => "Playing. Leave this running; it uploads when you quit the game.".into(),
        Phase::Uploading => "Uploading".into(),
        Phase::Done => "Done.".into(),
        Phase::NeedsAnswer | Phase::Failed | Phase::UploadFailed => String::new(),
    }
}

fn print_question(q: &Question) {
    match q {
        Question::Choice(c) => {
            if let Some(v) = &c.versions {
                println!("\"{}\" on the server is for Minecraft {}, this instance is {}.", c.pack, v.server, v.here);
                println!("Change the instance in the launcher and try again, or use one of these:");
            } else {
                println!("This instance and \"{}\" on the server have different mods.", c.pack);
            }
            for (what, list) in [("Only here", &c.only_here), ("Only on the server", &c.only_server)] {
                if !list.is_empty() {
                    println!("{what} ({}):", list.len());
                    list.iter().for_each(|f| println!("  {f}"));
                }
            }
            if c.versions.is_none() {
                println!("--mods server    use the server's mods; yours move to a backup");
            }
            println!("--mods local     use this computer's mods, on all computers");
            println!("--mods separate  make this instance a pack of its own");
        }
        Question::Missing { files } => {
            println!("These mods can't be downloaded automatically. Put them into the instance and try again:");
            files.iter().for_each(|f| println!("  {f}"));
            println!("--mods without-missing  go on without them");
        }
        Question::Failed { error } => {
            println!("Mods could not be synced: {error}");
            println!("--mods skip  leave mods and settings alone this time");
        }
    }
}

/// Run one session and print what happens.
async fn session(settings: Settings, inst: &Instance, mode: Mode, answers: Answers) -> Result<()> {
    let key = instance_key(inst);
    let (player, mut changed) = player(settings);
    let mut answer = answers.mods.map(|m| match m {
        ModsAnswer::Server => Answer::Server,
        ModsAnswer::Local => Answer::Local,
        ModsAnswer::Separate => Answer::Separate,
        ModsAnswer::WithoutMissing => Answer::WithoutMissing,
        ModsAnswer::Skip => Answer::SkipMods,
    });
    player.start(&key, mode)?;
    let (mut notes, mut said) = (0, String::new());
    loop {
        let Some(v) = player.sessions().pop() else { return Ok(()) };
        for n in v.notes.iter().skip(notes) {
            println!("  {n}");
        }
        notes = v.notes.len();
        let now = v.progress.clone().unwrap_or_else(|| phase_text(&v));
        if now != said && !now.is_empty() {
            println!("{now}");
            said = now;
        }
        match v.phase {
            Phase::Done => return Ok(()),
            Phase::Failed | Phase::UploadFailed => bail!(v.error.unwrap_or_else(|| "stopped".into())),
            Phase::NeedsAnswer => match (&v.question, answer.take()) {
                (Some(_), Some(a)) => player.answer(&key, a)?,
                (Some(q), None) => {
                    print_question(q);
                    std::process::exit(2);
                }
                (None, unused) => {
                    answer = unused;
                    let Some(r) = resolution(answers.resolve) else {
                        for c in &v.conflicts {
                            println!("{} changed here and on another computer. Nothing was overwritten.", c.world);
                        }
                        println!("--resolve keep-server  yours moves to a backup");
                        println!("--resolve keep-local   the server's copy is saved as a backup");
                        player.cancel(&key).await?;
                        std::process::exit(2);
                    };
                    for c in &v.conflicts {
                        player.resolve(&key, &c.world, r).await?;
                    }
                }
            },
            _ => {}
        }
        tokio::select! {
            r = changed.changed() => r?,
            _ = tokio::signal::ctrl_c() => {
                if let Err(e) = player.cancel(&key).await {
                    eprintln!("{e} Press Ctrl+C again to stop without uploading.");
                    tokio::signal::ctrl_c().await?;
                }
                std::process::exit(130);
            }
        }
    }
}

async fn run(cmd: Cmd, mut settings: Settings) -> Result<()> {
    let data = data_dir();
    let quiet = |_: String| {};
    let say = |text: String| eprintln!("{text}");
    match cmd {
        Cmd::Pair { code } => {
            let code = match code {
                Some(c) => c,
                None => {
                    eprintln!("Paste the line that `mcsync-server pair` printed and press Enter:");
                    let mut line = String::new();
                    std::io::stdin().lock().read_line(&mut line)?;
                    line
                }
            };
            let p = pairing::pair(&code).await?;
            println!("Connected to {} as '{}'.", p.server_url, p.device);
        }
        Cmd::Detect { json } => {
            let launchers = launcher::detect(&settings.launchers);
            let mut report = Vec::new();
            for l in &launchers {
                let instances = l.list_instances().unwrap_or_default();
                if !json {
                    println!("{} [{}] {}", l.label(), l.kind(), l.data_dir().display());
                    for i in &instances {
                        println!(
                            "  - {} (mc {}, {} {})",
                            i.name,
                            i.mc_version.as_deref().unwrap_or("?"),
                            i.loader.kind,
                            i.loader.version.as_deref().unwrap_or("")
                        );
                    }
                }
                report.push(serde_json::json!({
                    "label": l.label(), "kind": l.kind(), "data_dir": l.data_dir(), "instances": instances,
                }));
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if launchers.is_empty() {
                println!("No launchers detected.");
            }
        }
        Cmd::Packs => {
            let (client, resolver) = (settings.connect()?, Resolver::new(None));
            let packs = PackSync { client: &client, resolver: &resolver, data_dir: &data, progress: &quiet }.list().await?;
            for p in &packs {
                println!(
                    "{}\t{} (mc {}, {}, {} mods, last change from {})",
                    p.slug,
                    p.name,
                    p.mc_version.as_deref().unwrap_or("?"),
                    p.loader,
                    p.mods,
                    p.updated_by.as_deref().unwrap_or("?")
                );
            }
            if packs.is_empty() {
                println!("No packs on the server yet. `mcsync sync` uploads one.");
            }
        }
        Cmd::Get { pack, target } => {
            let l = find_launcher(&mut settings, &target)?;
            let (player, _) = player(settings);
            match player.install(&slugify(&pack), l.as_ref(), &say).await? {
                Installed::Instance { instance, report } => {
                    println!("Created \"{}\" in {}.", instance.name, l.label());
                    report.notes().iter().for_each(|n| println!("  {n}"));
                    if !report.missing.is_empty() {
                        print_question(&Question::Missing { files: report.missing });
                    }
                }
                Installed::ImportFile { path, manual } => {
                    println!("Import this file in {}: {}", l.label(), path.display());
                    if !manual.is_empty() {
                        print_question(&Question::Missing { files: manual });
                    }
                }
            }
        }
        Cmd::Play { inst, answers } => {
            let instance = find_instance(&mut settings, &inst)?;
            session(settings, &instance, Mode::Play, answers).await?;
        }
        Cmd::Sync { inst, answers } => {
            let instance = find_instance(&mut settings, &inst)?;
            session(settings, &instance, Mode::Sync, answers).await?;
        }
        Cmd::Mrpack { pack, out } => {
            let (client, resolver) = (settings.connect()?, Resolver::new(None));
            let packs = PackSync { client: &client, resolver: &resolver, data_dir: &data, progress: &quiet };
            let dir = packs.refresh_mirror(&slugify(&pack)).await?;
            write_mrpack(&dir, &out)?;
            println!("Wrote {}", out.display());
            let own = Manifest::load(&dir)?.files.iter().filter(|f| f.own_file(&dir).is_some()).count();
            if own > 0 {
                println!("Mods that can't be downloaded are inside the file ({own}). Ask their authors before you share it.");
            }
        }
        Cmd::Worlds => {
            println!("{}", serde_json::to_string_pretty(&settings.connect()?.list_worlds().await?)?);
        }
        Cmd::PushWorld { inst, world, resolve } => {
            let key = instance_key(&find_instance(&mut settings, &inst)?);
            print_outcome(&player(settings).0.upload_world(&key, &world, resolution(resolve)).await?)?;
        }
        Cmd::PullWorld { inst, world, resolve } => {
            let key = instance_key(&find_instance(&mut settings, &inst)?);
            print_outcome(&player(settings).0.download_world(&key, &world, resolution(resolve)).await?)?;
        }
        Cmd::Maps { inst } => {
            let instance = find_instance(&mut settings, &inst)?;
            let pack = SyncState::load(&SyncState::default_path())?.slug_for(&instance);
            for item in maps::map_items(&instance.game_dir, &settings.maps, &mirror_dir(&data, &pack)) {
                println!("{}\t{}\t{}", item.label(), item.id(&pack), item.dir.display());
            }
            if let Ok(client) = settings.connect() {
                println!("\nOn the server:\n{}", serde_json::to_string_pretty(&client.list_sets(Store::Maps).await?)?);
            }
        }
        Cmd::SyncMaps { inst, item } => {
            let key = instance_key(&find_instance(&mut settings, &inst)?);
            let reports = player(settings).0.sync_maps(&key, item.as_deref()).await?;
            if reports.is_empty() {
                bail!("no map data found; see `mcsync config show` for the folders");
            }
            for r in reports {
                println!(
                    "{}: revision {}, {} downloaded, {} uploaded, {} waypoint files merged",
                    r.label, r.revision, r.downloaded, r.uploaded, r.merged
                );
                for u in &r.unmerged {
                    println!("  ! {u}: unknown waypoint format, kept the newer copy (other one is in the backup)");
                }
                for b in &r.backups {
                    println!("  backup of overwritten files: {}", b.display());
                }
            }
        }
        Cmd::Config { cmd } => match cmd {
            ConfigCmd::Show => {
                println!("# {}", Settings::path().display());
                println!("{}", serde_json::to_string_pretty(&settings)?);
                for s in [Secret::DeviceToken, Secret::CurseForgeApiKey, Secret::GitToken] {
                    println!("{s:?}: {}", if s.is_set() { "set" } else { "not set" });
                }
            }
            ConfigCmd::Set { key, value } => {
                let opt = |v: &str| if v.is_empty() { None } else { Some(v.to_string()) };
                match key.as_str() {
                    "server-url" => settings.server_url = opt(&value),
                    "git-repo-url" => settings.git_repo_url = opt(&value),
                    "repo-dir" => settings.repo_dir = value.into(),
                    "export-dir" => settings.export_dir = value.into(),
                    "prism-dir" => settings.launchers.prism.push(value.into()),
                    "modrinth-dir" => settings.launchers.modrinth = opt(&value).map(Into::into),
                    "curseforge-dir" => settings.launchers.curseforge = opt(&value).map(Into::into),
                    "auto-mode" => settings.auto_mode = value.parse()?,
                    "map-sync" => settings.maps.enabled = value.parse()?,
                    "journeymap-roots" => settings.maps.journeymap_roots = split_list(&value),
                    "xaero-minimap-roots" => settings.maps.xaero_minimap_roots = split_list(&value),
                    "xaero-worldmap-roots" => settings.maps.xaero_worldmap_roots = split_list(&value),
                    other => bail!("unknown setting '{other}'"),
                }
                settings.save()?;
                println!("Saved.");
            }
            ConfigCmd::Secret { name } => {
                let secret = match name.as_str() {
                    "device-token" => Secret::DeviceToken,
                    "curseforge-api-key" => Secret::CurseForgeApiKey,
                    "git-token" => Secret::GitToken,
                    other => bail!("unknown secret '{other}'"),
                };
                eprintln!("Paste the value and press Enter (empty clears it):");
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                secret.set(line.trim())?;
                println!("Stored in the OS keychain.");
            }
        },
    }
    Ok(())
}
