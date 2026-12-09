//! Embedded MuJoCo Python render scripts extracted on startup.
//!
//! Embedding the scripts with `include_str!` keeps `vivy-worker.exe` a single
//! self-contained binary that always matches the repo's exact render scripts.

use std::fs;
use std::path::{Path, PathBuf};

/// Render scripts that remote clients are allowed to invoke via `POST /run`.
pub const ALLOWED_SCRIPTS: &[(&str, &str)] = &[
    (
        "mujoco_render.py",
        include_str!("../../scripts/mujoco_render.py"),
    ),
    (
        "mujoco_dice.py",
        include_str!("../../scripts/mujoco_dice.py"),
    ),
    (
        "mujoco_sumo.py",
        include_str!("../../scripts/mujoco_sumo.py"),
    ),
    (
        "mujoco_pachinko.py",
        include_str!("../../scripts/mujoco_pachinko.py"),
    ),
    (
        "mujoco_jenga.py",
        include_str!("../../scripts/mujoco_jenga.py"),
    ),
];

/// Internal support scripts extracted alongside the whitelisted render scripts
/// (never directly callable by remote clients).
const SUPPORT_SCRIPTS: &[(&str, &str)] = &[
    ("mujoco_gpu.py", include_str!("../../scripts/mujoco_gpu.py")),
    (
        "mujoco_hot_worker.py",
        include_str!("../../scripts/mujoco_hot_worker.py"),
    ),
];

/// Write every embedded script into `<data_dir>/scripts/` (overwriting stale
/// copies from older worker builds).
pub fn extract_all(data_dir: &Path) -> std::io::Result<PathBuf> {
    let dir = data_dir.join("scripts");
    fs::create_dir_all(&dir)?;
    for (name, contents) in ALLOWED_SCRIPTS.iter().chain(SUPPORT_SCRIPTS.iter()) {
        fs::write(dir.join(name), contents)?;
    }
    Ok(dir)
}

/// Returns `true` if `name` is one of the 5 whitelisted MuJoCo render scripts.
pub fn is_allowed(name: &str) -> bool {
    ALLOWED_SCRIPTS.iter().any(|(allowed, _)| *allowed == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitelists_only_known_scripts() {
        assert!(is_allowed("mujoco_dice.py"));
        assert!(is_allowed("mujoco_pachinko.py"));
        assert!(!is_allowed("mujoco_gpu.py"));
        assert!(!is_allowed("mujoco_hot_worker.py"));
        assert!(!is_allowed("mujoco_remote_worker.py"));
        assert!(!is_allowed("../etc/passwd"));
    }

    #[test]
    fn extracts_all_embedded_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = extract_all(tmp.path()).unwrap();
        for (name, _) in ALLOWED_SCRIPTS.iter().chain(SUPPORT_SCRIPTS.iter()) {
            let p = dir.join(name);
            assert!(p.exists(), "missing extracted script {name}");
            assert!(fs::metadata(p).unwrap().len() > 100);
        }
    }
}
