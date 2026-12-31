// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! What the app shows about an instance before anything is pressed.

use crate::client::{Store, SyncClient, WorldInfo};
use crate::error::Result;
use crate::launcher::{self, Instance};
use crate::maps::{self, MapItem};
use crate::packsync::{local_pack, mirror_dir};
use crate::play::{Host, Player};
use crate::state::{map_key, world_key, SyncState};
use crate::{blocking, world};
use serde::Serialize;
use std::collections::BTreeMap;

/// How a local copy compares with the server's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Copy {
    Synced,
    /// Changed here.
    Ahead,
    /// Changed on the server.
    Behind,
    /// Changed on both sides.
    Conflict,
    LocalOnly,
    ServerOnly,
    /// The server could not be asked.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorldView {
    pub name: String,
    pub status: Copy,
    /// Computer that uploaded the server's copy, and when.
    pub updated_by: Option<String>,
    pub updated_at: Option<i64>,
    /// Other computer that has the world open.
    pub in_use_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MapView {
    /// World or server name; also the argument for syncing just this map.
    pub name: String,
    pub label: String,
    pub status: Copy,
}

/// The one line under the Play button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Summary {
    /// The server can't be reached, or refuses this computer.
    Offline { error: String },
    Running,
    InUse { world: String, device: String },
    Conflict { world: String },
    /// Never synced, but the server has a pack with this name.
    SameName,
    /// Never synced.
    New,
    /// Play downloads these first.
    Download { what: Vec<String> },
    /// These are not on the server yet.
    Upload { what: Vec<String> },
    UpToDate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Detail {
    /// Pack id.
    pub pack: String,
    pub on_server: bool,
    pub summary: Summary,
    pub worlds: Vec<WorldView>,
    pub maps: Vec<MapView>,
}

#[derive(Default)]
struct Server {
    me: String,
    pack: Option<u64>,
    worlds: BTreeMap<String, WorldInfo>,
    maps: BTreeMap<String, u64>,
}

async fn ask(client: &SyncClient, slug: &str) -> Result<Server> {
    let (me, worlds, packs, maps) = tokio::try_join!(
        client.whoami(),
        client.list_worlds(),
        client.list_sets(Store::Packs),
        client.list_sets(Store::Maps),
    )?;
    Ok(Server {
        me,
        pack: packs.iter().find(|p| p.id == slug).map(|p| p.revision),
        worlds: worlds.into_iter().map(|w| (w.id.clone(), w)).collect(),
        maps: maps.into_iter().map(|m| (m.id, m.revision)).collect(),
    })
}

fn world_view(state: &SyncState, inst: &Instance, slug: &str, name: String, server: Option<&Server>) -> WorldView {
    let dir = inst.game_dir.join("saves").join(&name);
    let id = world::world_id(slug, &name);
    let here = dir.join("level.dat").is_file();
    let known = state.worlds.get(&world_key(&inst.game_dir, &name)).filter(|w| w.id.as_deref().is_none_or(|i| i == id));
    let fingerprint = known.and_then(|w| w.fingerprint.as_deref());
    let changed = here && !fingerprint.is_some_and(|f| world::is_unchanged(&dir, f).unwrap_or(false));
    let info = server.and_then(|s| s.worlds.get(&id));
    let there = info.filter(|w| w.version > 0);
    let status = match (server.is_some(), here, there) {
        (false, ..) => Copy::Unknown,
        (_, false, _) => Copy::ServerOnly,
        (_, _, None) => Copy::LocalOnly,
        (_, _, Some(w)) => {
            let same = known.is_some_and(|k| {
                k.base_version == Some(w.version) && (k.sha256.is_none() || w.sha256.is_none() || k.sha256 == w.sha256)
            });
            match (same, changed) {
                (true, false) => Copy::Synced,
                (true, true) => Copy::Ahead,
                (false, false) => Copy::Behind,
                (false, true) => Copy::Conflict,
            }
        }
    };
    WorldView {
        name,
        status,
        updated_by: there.and_then(|w| w.updated_by.clone()),
        updated_at: there.map(|w| w.updated_at),
        in_use_by: info
            .and_then(|w| w.lock.as_ref())
            .map(|l| l.device.clone())
            .filter(|d| server.is_some_and(|s| s.me != *d)),
    }
}

/// None for a map that is only listed in the pack, but not on the server.
fn map_view(state: &SyncState, inst: &Instance, slug: &str, item: MapItem, server: Option<&Server>) -> Option<MapView> {
    let id = item.id(slug);
    let known = state.map_items.get(&map_key(&inst.game_dir, &id));
    let there = server.and_then(|s| s.maps.get(&id));
    let status = match (item.dir.is_dir(), there, known) {
        _ if server.is_none() => Copy::Unknown,
        (false, None, _) => return None,
        (false, ..) => Copy::ServerOnly,
        (_, None, _) => Copy::LocalOnly,
        (_, Some(rev), Some(k)) if *rev == k.revision => {
            let changed = world::fingerprint(&item.dir).ok().as_ref() != Some(&k.fingerprint);
            if changed { Copy::Ahead } else { Copy::Synced }
        }
        _ => Copy::Behind,
    };
    Some(MapView { label: item.label(), name: item.name, status })
}

impl<H: Host> Player<H> {
    /// Look at an instance and at the server, without changing anything.
    pub async fn detail(&self, key: &str) -> Result<Detail> {
        let settings = self.host.settings()?;
        let inst = launcher::find_instance(&settings.launchers, key)?;
        let state = self.state()?;
        let slug = state.slug_for(&inst);
        let asked = match self.host.client(&settings) {
            Ok(client) => ask(&client, &slug).await,
            Err(e) => Err(e),
        };
        let running = self.find_game(&inst).is_some();
        let names = self.worlds(&slug, &inst);
        let data_dir = self.host.data_dir();
        blocking(move || {
            let server = asked.as_ref().ok();
            let worlds: Vec<WorldView> =
                names.into_iter().map(|n| world_view(&state, &inst, &slug, n, server)).collect();
            let maps: Vec<MapView> = maps::map_items(&inst.game_dir, &settings.maps, &mirror_dir(&data_dir, &slug))
                .into_iter()
                .filter_map(|m| map_view(&state, &inst, &slug, m, server))
                .collect();
            let pack = local_pack(&data_dir, &inst, &slug)?;
            let on_server = server.and_then(|s| s.pack);
            let summary = match &asked {
                Err(e) => Summary::Offline { error: e.to_string() },
                Ok(_) if running => Summary::Running,
                Ok(_) => summary(pack.revision, pack.changed, on_server, &worlds, &maps),
            };
            Ok(Detail { pack: slug, on_server: on_server.is_some(), summary, worlds, maps })
        })
        .await?
    }
}

fn summary(synced: Option<u64>, changed: bool, on_server: Option<u64>, worlds: &[WorldView], maps: &[MapView]) -> Summary {
    if let Some((w, device)) = worlds.iter().find_map(|w| Some((w, w.in_use_by.clone()?))) {
        return Summary::InUse { world: w.name.clone(), device };
    }
    if synced.is_none() {
        return if on_server.is_some() { Summary::SameName } else { Summary::New };
    }
    if let Some(w) = worlds.iter().find(|w| w.status == Copy::Conflict) {
        return Summary::Conflict { world: w.name.clone() };
    }
    let list = |pack: bool, wanted: [Copy; 2]| -> Vec<String> {
        let mut what = Vec::new();
        if pack {
            what.push("mods or settings".to_string());
        }
        what.extend(worlds.iter().filter(|w| wanted.contains(&w.status)).map(|w| w.name.clone()));
        if maps.iter().any(|m| wanted.contains(&m.status)) {
            what.push("maps".into());
        }
        what
    };
    let down = list(on_server.is_some_and(|r| synced != Some(r)), [Copy::Behind, Copy::ServerOnly]);
    if !down.is_empty() {
        return Summary::Download { what: down };
    }
    let up = list(changed || on_server.is_none(), [Copy::Ahead, Copy::LocalOnly]);
    if up.is_empty() {
        Summary::UpToDate
    } else {
        Summary::Upload { what: up }
    }
}
