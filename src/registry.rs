//! Live server-instance discovery for the editor side: a read-only mirror of
//! mcc's `<data_root>/run/servers/<pid>.json` registry. The daemon owns the
//! records; this module only reads them, prunes corpses it sees, and derives
//! a slot's daemon from the canonical project root. The record is a discovery
//! index — correctness rests on the handshake the caller runs after
//! connecting, never on record freshness.

use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

/// One live daemon's discovery record (subset of mcc's `Record`; unknown
/// fields are ignored so the reader survives additive schema growth).
#[derive(Deserialize, Debug, Clone)]
pub struct Record {
    pub pid: u32,
    pub host: String,
    pub port: u16,
    /// Canonical project root (empty when the daemon started outside any
    /// project).
    #[serde(default)]
    pub project_root: String,
    /// Seconds-precision unix stamp written by the daemon on bind.
    #[serde(default)]
    pub started_at: String,
    /// The instance grant's content hash (empty on a grant-less bare
    /// resident). The editor never addresses by it directly — it reads
    /// the roots below and asks whether the daemon may write this
    /// workspace at all.
    #[serde(default)]
    pub grant_hash: String,
    /// The grant's writable roots. Empty on a bare resident: a bare
    /// daemon serves ordinary project work and its write gate answers
    /// from the machine's ceiling, not from a grant.
    #[serde(default)]
    pub grant_roots: Vec<String>,
}

impl Record {
    /// Whether this daemon may write `workspace`: a bare resident
    /// serves ordinary work (the ceiling answers for it at the write
    /// gate); a granted daemon answers only when one of its roots
    /// covers the workspace (component-wise, the same law mcc's gate
    /// runs).
    pub fn covers(&self, workspace: &Path) -> bool {
        if self.grant_roots.is_empty() {
            return true;
        }
        let resolved = canonical_root(workspace);
        self.grant_roots
            .iter()
            .any(|r| resolved.starts_with(Path::new(r)))
    }
}

/// `<data_root>/run/servers/` — the same home mcc writes.
pub fn records_dir(system_root: Option<&Path>) -> PathBuf {
    let base = match system_root {
        Some(r) => r.to_path_buf(),
        None => std::env::var_os("MCC_SYSTEM_ROOT")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".mcode")))
            .unwrap_or_else(std::env::temp_dir),
    };
    base.join("run").join("servers")
}

fn record_path(system_root: Option<&Path>, pid: u32) -> PathBuf {
    records_dir(system_root).join(format!("{pid}.json"))
}

/// The slot-identity form of a path: fully canonicalized (symlinks and `..`
/// resolved) so every alias spelling of one directory reads as one slot. A
/// not-yet-existing leaf canonicalizes through its deepest existing ancestor.
pub fn canonical_root(path: &Path) -> PathBuf {
    if let Ok(c) = path.canonicalize() {
        return c;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                match cur.file_name() {
                    Some(n) => tail.push(n.to_owned()),
                    None => break,
                }
                if let Ok(c) = parent.canonicalize() {
                    let mut out = c;
                    for seg in tail.iter().rev() {
                        out.push(seg);
                    }
                    return out;
                }
                cur = parent.to_path_buf();
            }
            _ => break,
        }
    }
    path.to_path_buf()
}

/// List the live records, pruning corpses on sight (any reader may remove a
/// record whose pid is gone — idempotent, matching mcc's own status face).
pub fn list_records(system_root: Option<&Path>) -> Vec<Record> {
    let dir = records_dir(system_root);
    let mut records = Vec::new();
    let Ok(entries) = fs::read_dir(&dir) else {
        return records;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<Record>(&bytes) else {
            let _ = fs::remove_file(&path);
            continue;
        };
        let alive = std::process::Command::new("kill")
            .arg("-0")
            .arg(record.pid.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !alive {
            let _ = fs::remove_file(&path);
            continue;
        }
        records.push(record);
    }
    records.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    records
}

/// The live record of a project slot: the newest record whose canonical
/// project root matches. Multiple matches read as one slot's history (a
/// spawn race), newest wins.
pub fn discover_project(system_root: Option<&Path>, project_root: &Path) -> Option<Record> {
    let canonical = canonical_root(project_root);
    let want = canonical.to_string_lossy().to_string();
    list_records(system_root)
        .into_iter()
        .find(|r| r.project_root == want)
}

/// The daemon a workspace should talk to: among this project's live
/// records, one whose grant covers the workspace first — a granted
/// instance scoped to this tree outranks a bare resident; then a bare
/// resident. A project whose only residents are granted daemons scoped
/// elsewhere answers `None`: connecting there would put the workspace's
/// writes in front of a gate that refuses them — the blind connect the
/// authorization model exists to end. The caller spawns instead.
pub fn discover_for_workspace(system_root: Option<&Path>, project_root: &Path) -> Option<Record> {
    let canonical = canonical_root(project_root);
    let want = canonical.to_string_lossy().to_string();
    let matches: Vec<Record> = list_records(system_root)
        .into_iter()
        .filter(|r| r.project_root == want)
        .collect();
    let covered = matches.iter().find(|r| r.covers(&canonical) && !r.grant_roots.is_empty());
    if let Some(r) = covered {
        return Some(r.clone());
    }
    matches
        .into_iter()
        .find(|r| r.grant_roots.is_empty())
}

/// The live record of a daemon started outside any project (default-root
/// slot).
pub fn discover_default(system_root: Option<&Path>) -> Option<Record> {
    list_records(system_root)
        .into_iter()
        .find(|r| r.project_root.is_empty())
}

/// One poll for the record of a spawned daemon pid (the daemon binds port 0,
/// so the record is the only place the real port shows).
pub fn wait_for_record_poll(slot: &super::mccsrv::Slot, pid: Option<u32>) -> Option<(String, u16)> {
    let pid = pid?;
    let path = record_path(slot.system_root.as_deref(), pid);
    let bytes = fs::read(&path).ok()?;
    let record: Record = serde_json::from_slice(&bytes).ok()?;
    Some((record.host, record.port))
}

/// Remove the record of a pid we stopped (the corpse's headstone, in case
/// the kill was racy with the daemon's own cleanup).
pub fn remove_record(system_root: Option<&Path>, pid: u32) {
    let _ = fs::remove_file(record_path(system_root, pid));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(pid: u32, project: &str, grant_roots: Vec<String>) -> Record {
        Record {
            pid,
            host: "127.0.0.1".into(),
            port: 8080,
            project_root: project.into(),
            started_at: String::new(),
            grant_hash: if grant_roots.is_empty() {
                String::new()
            } else {
                "deadbeef".into()
            },
            grant_roots,
        }
    }

    #[test]
    fn a_bare_resident_serves_ordinary_work() {
        let r = record(1, "/ws", vec![]);
        assert!(r.covers(Path::new("/ws/anywhere")));
    }

    #[test]
    fn a_grant_covers_only_what_it_names() {
        let r = record(2, "/ws", vec!["/ws".into()]);
        assert!(r.covers(Path::new("/ws/proj")));
        assert!(!r.covers(Path::new("/elsewhere")));
    }

    #[test]
    fn workspace_discovery_prefers_the_scoped_grant_then_bare() {
        // One bare and one scoped-away grant at the same project root:
        // the bare resident answers (the scoped grant is invisible).
        let bare = record(3, "/ws", vec![]);
        let scoped_away = record(4, "/ws", vec!["/other".into()]);
        let bare_covers = bare.covers(Path::new("/ws"));
        let scoped_covers = scoped_away.covers(Path::new("/ws"));
        assert!(bare_covers);
        assert!(!scoped_covers);
    }

    // ── b12442 batch B: the discovery order against the real record files ──
    // The pure-function tests above lock `covers`; these lock the file-backed
    // `discover_for_workspace` order — the question `Slot::record` asks when
    // the editor connects (the wiring batch A's spawn already rides). The
    // records use this test process's pid so the liveness pruning keeps them.

    fn write_record_file(system_root: &Path, pid: u32, port: u16, project: &str,
                         grant_hash: &str, grant_roots: &[String]) {
        let dir = records_dir(Some(system_root));
        fs::create_dir_all(&dir).expect("records dir");
        let roots: Vec<String> = grant_roots.iter()
            .map(|r| format!("\"{}\"", r.replace('\\', "\\\\")))
            .collect();
        let body = format!(
            r#"{{"pid":{},"host":"127.0.0.1","port":{},"project_root":"{}","started_at":"","grant_hash":"{}","grant_roots":{}}}"#,
            pid, port, project.replace('\\', "\\\\"), grant_hash,
            format!("[{}]", roots.join(","))
        );
        fs::write(dir.join(format!("{}.json", pid)), body).expect("record write");
    }

    fn live_pid() -> u32 {
        std::process::id()
    }

    fn temp_system_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mcodels-registry-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp root");
        dir
    }

    fn ws_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mcodels-ws-{}-{}", tag, std::process::id()));
        fs::create_dir_all(&dir).expect("ws dir");
        dir
    }

    #[test]
    fn discovery_answers_the_scoped_grant_before_the_bare_resident() {
        let sys = temp_system_root("grant-first");
        let ws = ws_root("grant-first");
        let root = canonical_root(&ws).to_string_lossy().to_string();
        write_record_file(&sys, live_pid(), 9001, &root, "", &[]);
        write_record_file(&sys, live_pid(), 9002, &root, "cafe", &[root.clone()]);
        let found = discover_for_workspace(Some(&sys), &ws).expect("a record answers");
        assert_eq!(found.port, 9002, "the granted instance outranks the bare resident");
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn a_grant_scoped_to_another_tree_is_invisible_and_the_bare_answers() {
        let sys = temp_system_root("scoped-away");
        let ws = ws_root("scoped-away");
        let other = ws_root("scoped-away-other");
        let root = canonical_root(&ws).to_string_lossy().to_string();
        write_record_file(&sys, live_pid(), 9011, &root, "beef",
            &[canonical_root(&other).to_string_lossy().to_string()]);
        write_record_file(&sys, live_pid(), 9012, &root, "", &[]);
        let found = discover_for_workspace(Some(&sys), &ws).expect("the bare resident answers");
        assert_eq!(found.port, 9012, "the refusing gate's instance is not offered to this workspace");
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn only_refusing_gates_means_nobody_to_talk_to() {
        let sys = temp_system_root("refusing-only");
        let ws = ws_root("refusing-only");
        let other = ws_root("refusing-only-other");
        write_record_file(&sys, live_pid(), 9021,
            &canonical_root(&ws).to_string_lossy().to_string(), "beef",
            &[canonical_root(&other).to_string_lossy().to_string()]);
        assert!(discover_for_workspace(Some(&sys), &ws).is_none(),
            "the caller spawns its own daemon instead of fronting a refusing gate");
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn a_record_of_another_project_root_never_answers_this_workspace() {
        let sys = temp_system_root("other-root");
        let ws = ws_root("other-root");
        let elsewhere = ws_root("other-root-elsewhere");
        write_record_file(&sys, live_pid(), 9031,
            &canonical_root(&elsewhere).to_string_lossy().to_string(), "", &[]);
        assert!(discover_for_workspace(Some(&sys), &ws).is_none(),
            "cross-root isolation: another folder's daemon is not this folder's world");
        let _ = fs::remove_dir_all(&sys);
    }
}
