use std::{
    collections::HashSet,
    env,
    path::{Path, PathBuf},
};

use crate::Result;

pub(super) const CURSOR_GLOBAL_STORAGE_ENV: &str = "CURSOR_GLOBAL_STORAGE";
pub(super) const CURSOR_DATA_DIR_ENV: &str = "CURSOR_DATA_DIR";
pub(super) const STATE_VSCDB_FILE: &str = "state.vscdb";

pub(super) fn state_vscdb_paths() -> Result<Vec<PathBuf>> {
    if let Ok(raw) = env::var(CURSOR_GLOBAL_STORAGE_ENV) {
        return Ok(existing_state_db_paths(&raw));
    }
    default_state_vscdb_paths()
}

pub(super) fn cursor_data_dirs() -> Result<Vec<PathBuf>> {
    if let Ok(raw) = env::var(CURSOR_DATA_DIR_ENV) {
        return Ok(existing_dir_paths(&raw));
    }
    let home =
        crate::home::home_dir().ok_or_else(|| crate::cli_error("home directory is not set"))?;
    Ok(home.join(".cursor").is_dir().then_some(home.join(".cursor")).into_iter().collect())
}

pub(super) fn ai_tracking_db_paths(data_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for dir in data_dirs {
        let path = dir.join("ai-tracking").join("ai-code-tracking.db");
        if path.is_file() && seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    paths
}

fn existing_state_db_paths(raw: &str) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    raw.split(',')
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .filter_map(resolve_state_db_path)
        .filter(|path| path.is_file() && seen.insert(path.clone()))
        .collect()
}

fn existing_dir_paths(raw: &str) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    raw.split(',')
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_dir() && seen.insert(path.clone()))
        .collect()
}

fn resolve_state_db_path(raw: &str) -> Option<PathBuf> {
    let path = PathBuf::from(raw);
    if path.is_file() {
        return Some(path);
    }
    if path.is_dir() {
        let direct = path.join(STATE_VSCDB_FILE);
        if direct.is_file() {
            return Some(direct);
        }
        let nested = path
            .join("User")
            .join("globalStorage")
            .join(STATE_VSCDB_FILE);
        if nested.is_file() {
            return Some(nested);
        }
    }
    None
}

fn default_state_vscdb_paths() -> Result<Vec<PathBuf>> {
    let home =
        crate::home::home_dir().ok_or_else(|| crate::cli_error("home directory is not set"))?;
    let candidates = default_state_vscdb_candidates(&home);
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for path in candidates {
        if path.is_file() && seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn default_state_vscdb_candidates(home: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(target_os = "macos")]
    {
        candidates.push(
            home.join("Library")
                .join("Application Support")
                .join("Cursor")
                .join("User")
                .join("globalStorage")
                .join(STATE_VSCDB_FILE),
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        candidates.push(
            home.join(".config")
                .join("Cursor")
                .join("User")
                .join("globalStorage")
                .join(STATE_VSCDB_FILE),
        );
    }
    if let Ok(app_data) = env::var("APPDATA") {
        candidates.push(
            PathBuf::from(app_data)
                .join("Cursor")
                .join("User")
                .join("globalStorage")
                .join(STATE_VSCDB_FILE),
        );
    }
    candidates
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use ccusage_test_support::{EnvVarGuard, fs_fixture};

    #[test]
    fn discovers_state_vscdb_from_global_storage_env_file() {
        let fixture = fs_fixture!({
            "state.vscdb": "",
        });
        let _guard = EnvVarGuard::set(CURSOR_GLOBAL_STORAGE_ENV, fixture.path("state.vscdb"));

        let paths = state_vscdb_paths().unwrap();

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with(Path::new("state.vscdb")));
    }

    #[test]
    fn discovers_state_vscdb_from_global_storage_env_directory() {
        let fixture = fs_fixture!({
            "User/globalStorage/state.vscdb": "",
        });
        let _guard = EnvVarGuard::set(CURSOR_GLOBAL_STORAGE_ENV, fixture.root());

        let paths = state_vscdb_paths().unwrap();

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with(Path::new("User/globalStorage/state.vscdb")));
    }

    #[test]
    fn discovers_cursor_data_dir_from_env() {
        let fixture = fs_fixture!({
            "projects/demo/agent-transcripts/a/a.jsonl": "{}\n",
        });
        let _guard = EnvVarGuard::set(CURSOR_DATA_DIR_ENV, fixture.root());

        let dirs = cursor_data_dirs().unwrap();

        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0], fixture.root());
    }
}
