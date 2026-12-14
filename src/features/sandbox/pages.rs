//! Static interactive web page publishing (`publish_page`) served by Caddy on `pages.kirei.moe`.
//!
//! Pages live under `<pages_dir>/p/<slug>-<8hex>/` with metadata stored separately under
//! `<pages_dir>/.meta/<id>.json` so Caddy's `/p/*` handler never serves metadata.
//! Caddy enforces an opaque-origin CSP (`sandbox allow-scripts`, `connect-src 'none'`,
//! `noindex`) and serves locally vendored libraries from `/vendor/`.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::util::sandbox::{sanitize_page_slug, sanitize_rel_path};

pub const DEFAULT_PAGES_DIR: &str = "/var/www/vivy-pages";
pub const DEFAULT_PAGES_BASE_URL: &str = "https://pages.kirei.moe";
pub const DEFAULT_PAGE_TTL_DAYS: u64 = 30;
pub const DEFAULT_MAX_PAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_FILES_PER_PAGE: usize = 50;
const MAX_TOTAL_PAGES: usize = 200;

/// Static file extensions permitted inside a published page directory.
const ALLOWED_EXTENSIONS: &[&str] = &[
    "html", "css", "js", "mjs", "json", "svg", "txt", "csv", "png", "jpg", "jpeg", "webp", "gif",
    "woff2",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageMeta {
    pub id: String,
    pub title: String,
    pub guild_id: Option<u64>,
    pub author_id: u64,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub pinned: bool,
    pub bytes: usize,
    pub files: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PageFile {
    pub path: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct PageStore {
    root: PathBuf,
    base_url: String,
    ttl_days: u64,
    max_page_bytes: usize,
}

impl PageStore {
    pub fn new(
        root: impl Into<PathBuf>,
        base_url: impl Into<String>,
        ttl_days: u64,
        max_page_bytes: usize,
    ) -> Self {
        Self {
            root: root.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            ttl_days: ttl_days.max(1),
            max_page_bytes: max_page_bytes.clamp(64 * 1024, 25 * 1024 * 1024),
        }
    }

    fn pages_root(&self) -> PathBuf {
        self.root.join("p")
    }

    fn meta_root(&self) -> PathBuf {
        self.root.join(".meta")
    }

    pub fn url_for(&self, id: &str) -> String {
        format!("{}/p/{id}/", self.base_url)
    }

    /// Publishes a validated set of static files (must include `index.html`) atomically.
    pub fn publish(
        &self,
        title: &str,
        slug_hint: Option<&str>,
        guild_id: Option<u64>,
        author_id: u64,
        pinned: bool,
        files: Vec<PageFile>,
    ) -> Result<PageMeta> {
        let _ = self.sweep_expired();

        let title = title.trim();
        if title.is_empty() {
            bail!("page title cannot be empty");
        }
        if files.is_empty() {
            bail!("at least one file (`index.html`) is required");
        }
        if files.len() > MAX_FILES_PER_PAGE {
            bail!("too many files ({}, max {MAX_FILES_PER_PAGE})", files.len());
        }

        let existing = self.list_all()?;
        if existing.len() >= MAX_TOTAL_PAGES {
            bail!("published page limit reached ({MAX_TOTAL_PAGES} pages); delete old pages first");
        }

        let mut total_bytes: usize = 0;
        let mut has_index = false;
        let mut clean_files: Vec<(PathBuf, Vec<u8>)> = Vec::with_capacity(files.len());
        for f in files {
            let rel = sanitize_rel_path(&f.path)?;
            validate_page_extension(&rel)?;
            if rel == Path::new("index.html") {
                has_index = true;
            }
            total_bytes = total_bytes.saturating_add(f.bytes.len());
            if total_bytes > self.max_page_bytes {
                bail!(
                    "page exceeds size limit ({} bytes > {} bytes)",
                    total_bytes,
                    self.max_page_bytes
                );
            }
            clean_files.push((rel, f.bytes));
        }
        if !has_index {
            bail!("published page must include `index.html`");
        }

        let slug = sanitize_page_slug(slug_hint.unwrap_or(title));
        let suffix = format!("{:08x}", fastrand::u32(..));
        let id = format!("{slug}-{suffix}");

        let pages_root = self.pages_root();
        let meta_root = self.meta_root();
        std::fs::create_dir_all(&pages_root)
            .with_context(|| format!("creating {}", pages_root.display()))?;
        set_public_dir_mode(&pages_root);
        std::fs::create_dir_all(&meta_root)
            .with_context(|| format!("creating {}", meta_root.display()))?;

        // Stage into a hidden temporary directory under `.meta/` then atomically rename into `p/<id>`.
        let stage_dir = meta_root.join(format!(".stage-{id}"));
        if stage_dir.exists() {
            let _ = std::fs::remove_dir_all(&stage_dir);
        }
        std::fs::create_dir_all(&stage_dir)?;
        set_public_dir_mode(&stage_dir);

        let mut file_names = Vec::with_capacity(clean_files.len());
        for (rel, data) in clean_files {
            let dest = stage_dir.join(&rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
                set_public_dir_mode(parent);
            }
            std::fs::write(&dest, data)?;
            set_public_file_mode(&dest);
            file_names.push(rel.to_string_lossy().into_owned());
        }
        file_names.sort();

        let final_dir = pages_root.join(&id);
        std::fs::rename(&stage_dir, &final_dir).with_context(|| {
            let _ = std::fs::remove_dir_all(&stage_dir);
            format!("moving published page into {}", final_dir.display())
        })?;

        let now = Utc::now().timestamp();
        let expires_at = (!pinned).then_some(now + (self.ttl_days as i64) * 86_400);
        let meta = PageMeta {
            id: id.clone(),
            title: title.chars().take(120).collect(),
            guild_id,
            author_id,
            created_at: now,
            expires_at,
            pinned,
            bytes: total_bytes,
            files: file_names,
        };
        self.write_meta(&meta)?;
        Ok(meta)
    }

    pub fn list(&self, guild_id: Option<u64>) -> Result<Vec<PageMeta>> {
        let _ = self.sweep_expired();
        let mut all = self.list_all()?;
        all.retain(|m| m.guild_id == guild_id);
        all.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        Ok(all)
    }

    pub fn delete(&self, id: &str, guild_id: Option<u64>) -> Result<PageMeta> {
        let id = validate_page_id(id)?;
        let meta = self.read_meta(&id)?;
        if meta.guild_id != guild_id {
            bail!("page '{id}' does not belong to this server");
        }
        let page_dir = self.pages_root().join(&id);
        if page_dir.exists() {
            std::fs::remove_dir_all(&page_dir)?;
        }
        let meta_file = self.meta_path(&id);
        if meta_file.exists() {
            std::fs::remove_file(&meta_file)?;
        }
        Ok(meta)
    }

    /// Replaces an existing published page's files in-place, preserving its permanent URL.
    pub fn update(
        &self,
        id: &str,
        guild_id: Option<u64>,
        title_override: Option<&str>,
        pinned_override: Option<bool>,
        files: Vec<PageFile>,
    ) -> Result<PageMeta> {
        let id = validate_page_id(id)?;
        let mut meta = self.read_meta(&id)?;
        if meta.guild_id != guild_id {
            bail!("page '{id}' does not belong to this server");
        }
        if files.is_empty() {
            bail!("at least one file (`index.html`) is required");
        }
        if files.len() > MAX_FILES_PER_PAGE {
            bail!("too many files ({}, max {MAX_FILES_PER_PAGE})", files.len());
        }

        let mut total_bytes: usize = 0;
        let mut has_index = false;
        let mut clean_files: Vec<(PathBuf, Vec<u8>)> = Vec::with_capacity(files.len());
        for f in files {
            let rel = sanitize_rel_path(&f.path)?;
            validate_page_extension(&rel)?;
            if rel == Path::new("index.html") {
                has_index = true;
            }
            total_bytes = total_bytes.saturating_add(f.bytes.len());
            if total_bytes > self.max_page_bytes {
                bail!(
                    "page exceeds size limit ({} bytes > {} bytes)",
                    total_bytes,
                    self.max_page_bytes
                );
            }
            clean_files.push((rel, f.bytes));
        }
        if !has_index {
            bail!("updated page must include `index.html`");
        }

        let pages_root = self.pages_root();
        let meta_root = self.meta_root();
        std::fs::create_dir_all(&pages_root)?;
        set_public_dir_mode(&pages_root);
        std::fs::create_dir_all(&meta_root)?;

        let nonce = format!("{:08x}", fastrand::u32(..));
        let stage_dir = meta_root.join(format!(".stage-{id}-{nonce}"));
        let backup_dir = meta_root.join(format!(".old-{id}-{nonce}"));
        std::fs::create_dir_all(&stage_dir)?;
        set_public_dir_mode(&stage_dir);

        let mut file_names = Vec::with_capacity(clean_files.len());
        for (rel, data) in clean_files {
            let dest = stage_dir.join(&rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
                set_public_dir_mode(parent);
            }
            std::fs::write(&dest, data)?;
            set_public_file_mode(&dest);
            file_names.push(rel.to_string_lossy().into_owned());
        }
        file_names.sort();

        let final_dir = pages_root.join(&id);
        let had_existing = final_dir.exists();
        if had_existing {
            std::fs::rename(&final_dir, &backup_dir).with_context(|| {
                let _ = std::fs::remove_dir_all(&stage_dir);
                format!("backing up existing page {}", final_dir.display())
            })?;
        }
        if let Err(err) = std::fs::rename(&stage_dir, &final_dir) {
            if had_existing {
                let _ = std::fs::rename(&backup_dir, &final_dir);
            }
            let _ = std::fs::remove_dir_all(&stage_dir);
            return Err(err)
                .with_context(|| format!("replacing published page {}", final_dir.display()));
        }
        if backup_dir.exists() {
            let _ = std::fs::remove_dir_all(&backup_dir);
        }

        if let Some(t) = title_override.map(str::trim).filter(|s| !s.is_empty()) {
            meta.title = t.chars().take(120).collect();
        }
        if let Some(p) = pinned_override {
            meta.pinned = p;
        }
        meta.bytes = total_bytes;
        meta.files = file_names;
        meta.expires_at =
            (!meta.pinned).then_some(Utc::now().timestamp() + (self.ttl_days as i64) * 86_400);
        self.write_meta(&meta)?;
        Ok(meta)
    }

    pub fn set_pinned(&self, id: &str, guild_id: Option<u64>, pinned: bool) -> Result<PageMeta> {
        let id = validate_page_id(id)?;
        let mut meta = self.read_meta(&id)?;
        if meta.guild_id != guild_id {
            bail!("page '{id}' does not belong to this server");
        }
        meta.pinned = pinned;
        meta.expires_at =
            (!pinned).then_some(Utc::now().timestamp() + (self.ttl_days as i64) * 86_400);
        self.write_meta(&meta)?;
        Ok(meta)
    }

    /// Removes expired unpinned pages. Returns how many pages were removed.
    pub fn sweep_expired(&self) -> Result<usize> {
        let now = Utc::now().timestamp();
        let all = self.list_all()?;
        let mut removed = 0usize;
        for meta in all {
            if !meta.pinned
                && let Some(exp) = meta.expires_at
                && exp <= now
            {
                let page_dir = self.pages_root().join(&meta.id);
                if page_dir.exists() {
                    let _ = std::fs::remove_dir_all(&page_dir);
                }
                let meta_file = self.meta_path(&meta.id);
                if meta_file.exists() {
                    let _ = std::fs::remove_file(&meta_file);
                }
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.meta_root().join(format!("{id}.json"))
    }

    fn write_meta(&self, meta: &PageMeta) -> Result<()> {
        let tmp = self.meta_root().join(format!(".{}.json.tmp", meta.id));
        let dest = self.meta_path(&meta.id);
        std::fs::write(&tmp, serde_json::to_vec_pretty(meta)?)?;
        std::fs::rename(&tmp, &dest)?;
        Ok(())
    }

    fn read_meta(&self, id: &str) -> Result<PageMeta> {
        let path = self.meta_path(id);
        let raw = std::fs::read(&path).with_context(|| format!("page '{id}' not found"))?;
        serde_json::from_slice(&raw).with_context(|| format!("corrupt metadata for page '{id}'"))
    }

    fn list_all(&self) -> Result<Vec<PageMeta>> {
        let meta_root = self.meta_root();
        if !meta_root.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&meta_root)?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = std::fs::read(&path)
                && let Ok(meta) = serde_json::from_slice::<PageMeta>(&raw)
            {
                out.push(meta);
            }
        }
        Ok(out)
    }
}

/// Spawns an hourly background sweeper to clean up expired unpinned pages until shutdown.
pub fn spawn_cleanup(
    tasks: &tokio_util::task::TaskTracker,
    shutdown: tokio_util::sync::CancellationToken,
    store: PageStore,
) {
    tasks.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3600));
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {
                    let st = store.clone();
                    match tokio::task::spawn_blocking(move || st.sweep_expired()).await {
                        Ok(Ok(n)) if n > 0 => info!(removed = n, "swept expired published pages"),
                        Ok(Err(err)) => warn!("published page cleanup failed: {err:#}"),
                        _ => {}
                    }
                }
            }
        }
    });
}

fn set_public_dir_mode(path: &Path) {
    #[cfg(unix)]
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    #[cfg(not(unix))]
    let _ = path;
}

fn set_public_file_mode(path: &Path) {
    #[cfg(unix)]
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
    #[cfg(not(unix))]
    let _ = path;
}

fn validate_page_id(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        bail!("invalid page ID");
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!("page ID contains invalid characters");
    }
    Ok(trimmed.to_string())
}

fn validate_page_extension(path: &Path) -> Result<()> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !ALLOWED_EXTENSIONS.contains(&ext.as_str()) {
        bail!(
            "file '{}' has disallowed extension '.{ext}' (allowed: {})",
            path.display(),
            ALLOWED_EXTENSIONS.join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_list_pin_delete_and_expire_pages() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::new(dir.path(), "https://pages.kirei.moe", 30, 1024 * 1024);

        let meta = store
            .publish(
                "Weekly Movie Ratings",
                None,
                Some(42),
                7,
                false,
                vec![PageFile {
                    path: "index.html".into(),
                    bytes: b"<!doctype html><h1>Hi</h1>".to_vec(),
                }],
            )
            .unwrap();
        assert!(meta.id.starts_with("weekly-movie-ratings-"));
        assert!(
            store
                .url_for(&meta.id)
                .starts_with("https://pages.kirei.moe/p/")
        );
        assert!(!meta.pinned);
        assert!(meta.expires_at.is_some());
        assert!(
            dir.path()
                .join("p")
                .join(&meta.id)
                .join("index.html")
                .exists()
        );
        // Metadata must live outside `/p/` so Caddy never serves it.
        assert!(
            !dir.path()
                .join("p")
                .join(&meta.id)
                .join("meta.json")
                .exists()
        );

        // Another server cannot see or delete this server's page.
        assert!(store.list(Some(99)).unwrap().is_empty());
        assert!(store.delete(&meta.id, Some(99)).is_err());

        // Pin removes expiry, unpin restores it.
        let pinned = store.set_pinned(&meta.id, Some(42), true).unwrap();
        assert!(pinned.pinned);
        assert!(pinned.expires_at.is_none());

        // Unpin restores expiry, update replaces files in-place at the same ID/URL.
        let unpinned = store.set_pinned(&meta.id, Some(42), false).unwrap();
        assert!(!unpinned.pinned);
        assert!(unpinned.expires_at.is_some());

        let updated = store
            .update(
                &meta.id,
                Some(42),
                Some("Updated Movie Ratings"),
                Some(true),
                vec![PageFile {
                    path: "index.html".into(),
                    bytes: b"<!doctype html><h1>v2</h1>".to_vec(),
                }],
            )
            .unwrap();
        assert_eq!(updated.id, meta.id);
        assert_eq!(updated.title, "Updated Movie Ratings");
        assert!(updated.pinned);
        assert!(updated.expires_at.is_none());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("p").join(&meta.id).join("index.html"))
                .unwrap(),
            "<!doctype html><h1>v2</h1>"
        );
        // Another server cannot overwrite this server's page.
        assert!(
            store
                .update(
                    &meta.id,
                    Some(99),
                    None,
                    None,
                    vec![PageFile {
                        path: "index.html".into(),
                        bytes: b"pwn".to_vec(),
                    }],
                )
                .is_err()
        );

        // Deleting removes both files and metadata.
        store.delete(&meta.id, Some(42)).unwrap();
        assert!(store.list(Some(42)).unwrap().is_empty());
        assert!(!dir.path().join("p").join(&meta.id).exists());
    }

    #[test]
    fn publish_rejects_disallowed_extensions_and_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::new(dir.path(), "https://pages.kirei.moe", 30, 1024 * 1024);

        let bad_ext = store.publish(
            "Bad",
            None,
            Some(1),
            1,
            false,
            vec![
                PageFile {
                    path: "index.html".into(),
                    bytes: b"ok".to_vec(),
                },
                PageFile {
                    path: "shell.php".into(),
                    bytes: b"<?php ?>".to_vec(),
                },
            ],
        );
        assert!(bad_ext.is_err());

        let traversal = store.publish(
            "Escape",
            None,
            Some(1),
            1,
            false,
            vec![PageFile {
                path: "../index.html".into(),
                bytes: b"no".to_vec(),
            }],
        );
        assert!(traversal.is_err());
    }
}
