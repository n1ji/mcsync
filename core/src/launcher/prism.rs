// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Prism Launcher format, shared by PineconeMC (formerly ElyPrismLauncher).
//!
//! `<data>/instances/<folder>/instance.cfg` + `mmc-pack.json`, game files in
//! `minecraft/` or `.minecraft/`. `prismlauncher.cfg` can name another folder
//! for the instances (`InstanceDir`) and, since Prism 12, more of them
//! (`AdditionalInstanceDirs`, a JSON list).

use super::{
    parse_ini, quote, unique_dir, user_data_dir, Instance, Launcher, LauncherKind, NewInstance,
    WriteOutcome,
};
use crate::error::{Error, IoContext, Result};
use crate::manifest::{Loader, LoaderKind};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Settings files, newest name first: PineconeMC keeps the ones from before
/// it was renamed, and from Prism, but no longer reads them.
const CONFIG_FILES: &[&str] = &["pineconemc.cfg", "elyprismlauncher.cfg", "prismlauncher.cfg"];

/// Folder names of Prism-format launchers, in detection order.
pub const KNOWN_DATA_DIRS: &[&str] = &["PineconeMC", "ElyPrismLauncher", "PrismLauncher"];

const UID_MINECRAFT: &str = "net.minecraft";
const LOADER_UIDS: &[(&str, LoaderKind)] = &[
    ("net.minecraftforge", LoaderKind::Forge),
    ("net.neoforged", LoaderKind::NeoForge),
    ("net.fabricmc.fabric-loader", LoaderKind::Fabric),
    ("org.quiltmc.quilt-loader", LoaderKind::Quilt),
];

pub struct PrismLauncher {
    label: String,
    data_dir: PathBuf,
    /// The main folder, where new instances go, and then the additional ones.
    instance_dirs: Vec<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MmcPack {
    components: Vec<Component>,
    format_version: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Component {
    uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    important: Option<bool>,
}

impl PrismLauncher {
    /// Open a Prism-format data dir. Returns None if it has no `instances`
    /// folder and no launcher config.
    pub fn open(data_dir: &Path) -> Option<Self> {
        let cfg = CONFIG_FILES
            .iter()
            .map(|n| data_dir.join(n))
            .find(|p| p.is_file());
        let settings = cfg
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| parse_ini(&t))
            .unwrap_or_default();
        let main = settings.get("InstanceDir").filter(|d| !d.is_empty()).cloned();
        let more: Vec<String> = settings
            .get("AdditionalInstanceDirs")
            .and_then(|list| serde_json::from_str(list).ok())
            .unwrap_or_default();
        let mut instance_dirs: Vec<PathBuf> = Vec::new();
        for dir in std::iter::once(main.unwrap_or_else(|| "instances".into())).chain(more) {
            // Joining an absolute path gives just that path.
            let dir = data_dir.join(dir);
            if !instance_dirs.contains(&dir) {
                instance_dirs.push(dir);
            }
        }
        if cfg.is_none() && !instance_dirs[0].is_dir() {
            return None;
        }
        Some(PrismLauncher {
            label: label_for(data_dir),
            data_dir: data_dir.to_path_buf(),
            instance_dirs,
        })
    }

    pub fn detect(overrides: &[PathBuf]) -> Vec<Self> {
        let mut dirs: Vec<PathBuf> = overrides.to_vec();
        for base in default_bases() {
            for name in KNOWN_DATA_DIRS {
                dirs.push(base.join(name));
            }
        }
        let mut seen = Vec::new();
        let mut found: Vec<Self> = dirs
            .into_iter()
            .filter(|d| d.is_dir())
            .filter_map(|d| {
                let canon = d.canonicalize().unwrap_or(d.clone());
                if seen.contains(&canon) {
                    return None;
                }
                seen.push(canon);
                PrismLauncher::open(&d)
            })
            .collect();
        // The app tells launchers apart by their label.
        let labels: Vec<String> = found.iter().map(|l| l.label.clone()).collect();
        for l in &mut found {
            if labels.iter().filter(|label| **label == l.label).count() > 1 {
                l.label = format!("{} ({})", l.label, l.data_dir.display());
            }
        }
        found
    }

    fn read_dir_instance(&self, dir: &Path) -> Result<Instance> {
        let cfg_path = dir.join("instance.cfg");
        let cfg = parse_ini(&std::fs::read_to_string(&cfg_path).at(&cfg_path)?);
        let id = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = cfg.get("name").cloned().unwrap_or_else(|| id.clone());

        let (mc_version, loader) = match std::fs::read_to_string(dir.join("mmc-pack.json")) {
            Ok(text) => parse_mmc_pack(&text)?,
            Err(_) => (None, Loader { kind: LoaderKind::Vanilla, version: None }),
        };

        // Prism prefers `minecraft` if there are both.
        let game_dir = ["minecraft", ".minecraft"]
            .iter()
            .map(|n| dir.join(n))
            .find(|p| p.is_dir())
            .unwrap_or_else(|| dir.join("minecraft"));

        Ok(Instance {
            launcher: LauncherKind::Prism,
            launcher_label: self.label.clone(),
            id,
            name,
            root: dir.to_path_buf(),
            game_dir,
            mc_version,
            loader,
            hints: Vec::new(),
        })
    }
}

fn label_for(data_dir: &Path) -> String {
    let name = data_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.contains("pinecone") || name.contains("ely") {
        "PineconeMC".into()
    } else if name.contains("prism") {
        "Prism Launcher".into()
    } else {
        format!("Prism-format ({})", data_dir.display())
    }
}

fn default_bases() -> Vec<PathBuf> {
    let mut bases: Vec<PathBuf> = user_data_dir().into_iter().collect();
    if cfg!(target_os = "linux") {
        if let Some(home) = super::home_dir() {
            bases.push(home.join(".var/app/org.prismlauncher.PrismLauncher/data"));
        }
    }
    bases
}

fn parse_mmc_pack(text: &str) -> Result<(Option<String>, Loader)> {
    let pack: MmcPack = serde_json::from_str(text)?;
    let version_of = |c: &Component| c.version.clone().or_else(|| c.cached_version.clone());
    let mc = pack
        .components
        .iter()
        .find(|c| c.uid == UID_MINECRAFT)
        .and_then(version_of);
    let loader = pack
        .components
        .iter()
        .find_map(|c| {
            LOADER_UIDS
                .iter()
                .find(|(uid, _)| *uid == c.uid)
                .map(|(_, kind)| Loader { kind: *kind, version: version_of(c) })
        })
        .unwrap_or(Loader { kind: LoaderKind::Vanilla, version: None });
    Ok((mc, loader))
}

fn mmc_pack_for(mc: &str, loader: &Loader) -> MmcPack {
    let mut components = vec![Component {
        uid: UID_MINECRAFT.into(),
        version: Some(mc.into()),
        cached_version: None,
        important: Some(true),
    }];
    if let Some((uid, _)) = LOADER_UIDS.iter().find(|(_, k)| *k == loader.kind) {
        components.push(Component {
            uid: (*uid).into(),
            version: loader.version.clone(),
            cached_version: None,
            important: None,
        });
    }
    // Prism resolves the remaining dependencies (LWJGL, intermediary) itself.
    MmcPack { components, format_version: 1 }
}

impl Launcher for PrismLauncher {
    fn kind(&self) -> LauncherKind {
        LauncherKind::Prism
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn list_instances(&self) -> Result<Vec<Instance>> {
        let mut out: Vec<Instance> = Vec::new();
        for (n, dir) in self.instance_dirs.iter().enumerate() {
            let entries = match std::fs::read_dir(dir) {
                Ok(e) => e,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) if n == 0 => return Err(e).at(dir),
                Err(e) => {
                    tracing::warn!("skipping {}: {e}", dir.display());
                    continue;
                }
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let id = entry.file_name().to_string_lossy().into_owned();
                // Prism ignores a name that an earlier folder already has.
                if id.starts_with(['_', '.']) || !path.join("instance.cfg").is_file() || out.iter().any(|i| i.id == id) {
                    continue;
                }
                match self.read_dir_instance(&path) {
                    Ok(i) => out.push(i),
                    Err(e) => tracing::warn!("skipping {}: {e}", path.display()),
                }
            }
        }
        out.sort_by_key(|a| a.name.to_lowercase());
        Ok(out)
    }

    fn read_instance(&self, id: &str) -> Result<Instance> {
        if !super::is_safe_component(id) {
            return Err(Error::Invalid(format!("bad instance id {id}")));
        }
        let dir = self.instance_dirs.iter().map(|d| d.join(id)).find(|d| d.join("instance.cfg").is_file());
        self.read_dir_instance(&dir.ok_or_else(|| Error::NotFound(format!("{} instance '{id}'", self.label)))?)
    }

    fn write_instance(&self, spec: &NewInstance) -> Result<WriteOutcome> {
        let mc = spec
            .manifest
            .mc_version()
            .ok_or_else(|| Error::Invalid("manifest has no minecraft version".into()))?;
        let instances = &self.instance_dirs[0];
        std::fs::create_dir_all(instances).at(instances)?;
        let dir = unique_dir(instances, spec.name);
        std::fs::create_dir(&dir).at(&dir)?;
        let game_dir = dir.join("minecraft");
        std::fs::create_dir(&game_dir).at(&game_dir)?;

        let cfg = format!(
            "[General]\nConfigVersion=1.2\nInstanceType=OneSix\niconKey=default\nname={}\n",
            quote(spec.name)
        );
        std::fs::write(dir.join("instance.cfg"), cfg).at(&dir)?;
        let pack = mmc_pack_for(mc, &spec.manifest.loader());
        std::fs::write(dir.join("mmc-pack.json"), serde_json::to_string_pretty(&pack)?)
            .at(&dir)?;

        Ok(WriteOutcome::Created(self.read_dir_instance(&dir)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_forge_pack() {
        let text = r#"{"components":[
            {"uid":"org.lwjgl3","version":"3.3.1","dependencyOnly":true},
            {"uid":"net.minecraft","version":"1.20.1","important":true},
            {"uid":"net.minecraftforge","version":"47.4.0"}],"formatVersion":1}"#;
        let (mc, loader) = parse_mmc_pack(text).unwrap();
        assert_eq!(mc.as_deref(), Some("1.20.1"));
        assert_eq!(loader, Loader { kind: LoaderKind::Forge, version: Some("47.4.0".into()) });
    }

    #[test]
    fn labels() {
        assert_eq!(label_for(Path::new("/x/ElyPrismLauncher")), "PineconeMC");
        assert_eq!(label_for(Path::new("/x/PineconeMC")), "PineconeMC");
        assert_eq!(label_for(Path::new("/x/PrismLauncher")), "Prism Launcher");
    }
}
