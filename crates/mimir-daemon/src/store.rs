//! Persistence of `AppState` to state.json, and merging configured projects.

use super::dlog;
use crate::config::Config;
use crate::model::{AppState, Project, new_id, now_secs};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Load state from `path`. Missing file → default. A corrupt file is copied aside
/// (`state.json.corrupt-<ts>`, never deleted) and a default state is returned.
pub fn load(path: &Path) -> AppState {
    match std::fs::read_to_string(path) {
        Ok(s) => match serde_json::from_str::<AppState>(&s) {
            Ok(st) => st,
            Err(e) => {
                let backup = path.with_extension(format!("json.corrupt-{}", now_secs()));
                let _ = std::fs::write(&backup, &s);
                dlog!(
                    "invalid state file {}: {e}; copied to {} and starting fresh",
                    path.display(),
                    backup.display()
                );
                AppState::default()
            }
        },
        Err(_) => AppState::default(),
    }
}

/// Save atomically: write `<path>.tmp`, fsync, then rename over `path`.
pub fn save(path: &Path, state: &AppState) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(state)?;
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

pub fn dir_name(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| p.display().to_string())
}

/// Add configured projects that aren't in state yet (matched by canonical path).
/// Returns true if anything was added.
pub fn merge_config_projects(state: &mut AppState, cfg: &Config) -> bool {
    let mut changed = false;
    for pc in &cfg.projects {
        let path = canonical(&pc.path);
        if state.projects.iter().any(|p| canonical(&p.path) == path) {
            continue;
        }
        state.projects.push(Project {
            id: new_id(),
            name: pc.name.clone().unwrap_or_else(|| dir_name(&path)),
            path,
            default_agent: pc
                .default_agent
                .clone()
                .unwrap_or_else(|| cfg.default_agent.clone()),
        });
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProjectConfig;
    use crate::model::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mimir-test-{}-{}", name, new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn roundtrip() {
        let d = tmpdir("store");
        let path = d.join("state.json");
        assert_eq!(load(&path), AppState::default());
        let mut st = AppState::default();
        st.projects.push(Project {
            id: "p1".into(),
            name: "proj".into(),
            path: "/x".into(),
            default_agent: "claude".into(),
        });
        st.sessions.push(Session {
            id: "s1".into(),
            project_id: "p1".into(),
            title: "t".into(),
            worktree: Some(Worktree {
                path: "/w".into(),
                branch: "mimir/t".into(),
                created_branch: true,
            }),
            panes: vec![Pane {
                id: "a".into(),
                kind: PaneKind::Agent {
                    agent: "claude".into(),
                    agent_session_id: Some("x".into()),
                },
                cwd: "/w".into(),
                title: "claude".into(),
                status: Status::Idle,
                last_output: 5,
                context_tokens: None,
                tokens: Default::default(),
                command: None,
            }],
            created_at: 1,
            archived: false,
            run_id: None,
            hub: None,
        });
        st.ui.selected_session = Some("s1".into());
        save(&path, &st).unwrap();
        assert!(!path.with_extension("json.tmp").exists());
        assert_eq!(load(&path), st);
    }

    #[test]
    fn loads_legacy_task_state_fields() {
        // state.json written before the v1 task stages were removed.
        let d = tmpdir("legacy");
        let path = d.join("state.json");
        let mut v = serde_json::to_value(AppState::default()).unwrap();
        v["sessions"] = serde_json::json!([{"id":"s1","project_id":"p1","title":"t",
            "worktree":null,"task_state":"Verification","state_pinned":true,"has_edits":true,
            "panes":[],"created_at":1,"archived":false}]);
        std::fs::write(&path, v.to_string()).unwrap();
        let st = load(&path);
        assert_eq!(st.sessions.len(), 1);
        assert_eq!(st.sessions[0].id, "s1");
    }

    #[test]
    fn merge_projects() {
        let d = tmpdir("merge");
        let mut cfg = Config::default();
        cfg.projects.push(ProjectConfig {
            name: None,
            path: d.clone(),
            default_agent: None,
        });
        let mut st = AppState::default();
        assert!(merge_config_projects(&mut st, &cfg));
        assert!(!merge_config_projects(&mut st, &cfg));
        assert_eq!(st.projects.len(), 1);
        assert_eq!(st.projects[0].default_agent, "claude");
        assert_eq!(st.projects[0].name, dir_name(&d));
    }
}
