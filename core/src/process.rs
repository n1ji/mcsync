// mcsync by n1ji, https://github.com/n1ji/mcsync
// GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.

//! Find the Minecraft (java) process running from an instance's game dir.

use std::path::PathBuf;
use sysinfo::{Pid, Process, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System, UpdateKind};

fn norm(p: &str) -> String {
    let s = p.replace('\\', "/");
    let s = s.strip_prefix("//?/").unwrap_or(&s).trim_end_matches('/').to_string();
    if cfg!(windows) || cfg!(target_os = "macos") {
        s.to_lowercase()
    } else {
        s
    }
}

fn refresh() -> System {
    System::new_with_specifics(
        RefreshKind::nothing().with_processes(
            ProcessRefreshKind::nothing()
                .with_cmd(UpdateKind::Always)
                .with_cwd(UpdateKind::Always)
                .with_exe(UpdateKind::OnlyIfNotSet),
        ),
    )
}

fn is_java(p: &Process) -> bool {
    p.name().to_string_lossy().to_lowercase().contains("java")
}

/// For each game dir, the id of the Minecraft process running from it: a
/// java process that works in that folder or gets it as an argument
/// (`--gameDir`, `-Dsomething=...`).
pub fn find_games(game_dirs: &[PathBuf]) -> Vec<Option<u32>> {
    let sys = refresh();
    let java: Vec<_> = sys.processes().iter().filter(|(_, p)| is_java(p)).collect();
    let runs_from = |p: &Process, dirs: &[String]| {
        p.cwd().is_some_and(|c| dirs.contains(&norm(&c.to_string_lossy())))
            || p.cmd().iter().any(|a| {
                let a = norm(&a.to_string_lossy());
                dirs.iter().any(|d| a == *d || a.ends_with(&format!("={d}")))
            })
    };
    game_dirs
        .iter()
        .map(|dir| {
            // Also the folder behind a link.
            let dirs: Vec<String> = [Some(dir.clone()), dir.canonicalize().ok()]
                .into_iter()
                .flatten()
                .map(|d| norm(&d.to_string_lossy()))
                .collect();
            java.iter().find(|(_, p)| runs_from(p, &dirs)).map(|(pid, _)| pid.as_u32())
        })
        .collect()
}

/// The game is still running (and its id was not given to another program).
pub fn is_running(pid: u32) -> bool {
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(pid)]), true);
    sys.process(Pid::from_u32(pid)).is_some_and(is_java)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn normalises_paths() {
        assert_eq!(norm("C:\\Games\\Pack\\"), norm("C:/Games/Pack"));
    }

    /// Stands in for Minecraft in the test below.
    #[test]
    #[ignore = "helper process"]
    fn pretend_game() {
        std::thread::sleep(Duration::from_secs(30));
    }

    #[test]
    fn finds_a_game_by_its_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (game, other) = (tmp.path().join("My Pack"), tmp.path().join("My Pack 2"));
        std::fs::create_dir(&game).unwrap();
        let java = tmp.path().join(format!("javaw{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(std::env::current_exe().unwrap(), &java).unwrap();
        let mut child = std::process::Command::new(&java)
            .args(["--ignored", "--exact", "process::tests::pretend_game"])
            .current_dir(&game)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut found = Vec::new();
        for _ in 0..50 {
            found = find_games(&[other.clone(), game.clone()]);
            if found[1].is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let running = is_running(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(found, [None, Some(child.id())]);
        assert!(running);
        assert!(!is_running(child.id()));
        assert!(!is_running(std::process::id()), "not a java process");
    }
}
