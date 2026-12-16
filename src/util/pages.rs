//! Static interactive web page publishing (`publish_page`) served by Caddy on `pages.kirei.moe`.
//!
//! Pages live under `<pages_dir>/p/<slug>-<16hex>/` with metadata stored separately under
//! `<pages_dir>/.meta/<id>.json` so Caddy's `/p/*` handler never serves metadata.
//! Caddy enforces an opaque-origin CSP (`sandbox allow-scripts`, `connect-src 'none'`,
//! `noindex`) and serves locally vendored libraries from `/vendor/`.

use std::collections::HashMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::core::config::Config;
use crate::util::sandbox::{sanitize_page_slug, sanitize_rel_path};

pub const DEFAULT_PAGES_DIR: &str = "/var/www/vivy-pages";
pub const DEFAULT_PAGES_BASE_URL: &str = "https://pages.kirei.moe";
pub const DEFAULT_PAGE_TTL_DAYS: u64 = 30;
pub const DEFAULT_MAX_PAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_FILES_PER_PAGE: usize = 50;
pub const MAX_TOTAL_PAGES: usize = 200;
pub const MAX_PAGES_PER_GUILD: usize = 60;
pub const MAX_PAGES_PER_USER: usize = 25;

/// Process-wide per-root mutexes serializing `PageStore` mutations even across cloned/rebuilt
/// `PageStore` handles pointing at the same `pages_dir`.
static STORE_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_store(root: &Path) -> Arc<Mutex<()>> {
    let mut map = STORE_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(root.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// Static file extensions permitted inside a published page directory.
const ALLOWED_EXTENSIONS: &[&str] = &[
    "html", "css", "js", "mjs", "json", "svg", "txt", "csv", "png", "jpg", "jpeg", "webp", "gif",
    "woff2", "mp3", "ogg", "wav", "mp4", "webm",
];

/// Caller identity and privileges used to enforce DM isolation and guild modification rules.
#[derive(Debug, Clone)]
pub struct PageCaller {
    pub guild_id: Option<u64>,
    pub user_id: u64,
    pub is_admin: bool,
    pub is_owner: bool,
    /// Known bot owner user IDs so legacy metadata without `author_is_owner` is still protected.
    pub owner_ids: Vec<u64>,
}

impl PageCaller {
    pub fn new(
        guild_id: Option<u64>,
        user_id: u64,
        is_admin: bool,
        is_owner: bool,
        owner_ids: Vec<u64>,
    ) -> Self {
        Self {
            guild_id,
            user_id,
            is_admin,
            is_owner,
            owner_ids,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageMeta {
    pub id: String,
    pub title: String,
    pub guild_id: Option<u64>,
    pub author_id: u64,
    #[serde(default)]
    pub author_is_owner: bool,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub pinned: bool,
    pub bytes: usize,
    pub files: Vec<String>,
}

type ValidatedFile = (PathBuf, Vec<u8>);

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
    max_total_pages: usize,
    max_pages_per_guild: usize,
    max_pages_per_user: usize,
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
            ttl_days: ttl_days.clamp(1, 3650),
            max_page_bytes: max_page_bytes.clamp(64 * 1024, 25 * 1024 * 1024),
            max_total_pages: MAX_TOTAL_PAGES,
            max_pages_per_guild: MAX_PAGES_PER_GUILD,
            max_pages_per_user: MAX_PAGES_PER_USER,
        }
    }

    /// Builds a [`PageStore`] from unified `[pages]` config (with automatic fallback to legacy
    /// `[features.sandbox]` and `[features.antigravity]` keys).
    pub fn from_config(config: &Config) -> Self {
        let resolved = config.resolved_pages();
        Self::new(
            resolved.pages_dir,
            resolved.pages_base_url,
            resolved.page_ttl_days,
            resolved.max_page_bytes,
        )
    }

    /// Returns true if `caller` is permitted to modify, pin/unpin, or delete `meta`.
    pub fn can_mutate(meta: &PageMeta, caller: &PageCaller) -> bool {
        authorize_mutation(meta, caller).is_ok()
    }

    #[cfg(test)]
    fn with_caps(mut self, total: usize, per_guild: usize, per_user: usize) -> Self {
        self.max_total_pages = total;
        self.max_pages_per_guild = per_guild;
        self.max_pages_per_user = per_user;
        self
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
        caller: &PageCaller,
        pinned: bool,
        files: Vec<PageFile>,
    ) -> Result<PageMeta> {
        let lock = lock_store(&self.root);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.sweep_expired_locked();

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
        if existing.len() >= self.max_total_pages {
            bail!(
                "published page limit reached ({} pages); delete old pages first",
                self.max_total_pages
            );
        }
        if let Some(gid) = caller.guild_id {
            let guild_count = existing.iter().filter(|m| m.guild_id == Some(gid)).count();
            if guild_count >= self.max_pages_per_guild {
                bail!(
                    "this server has reached the published page limit ({} pages); delete old pages first",
                    self.max_pages_per_guild
                );
            }
        }
        let user_count = existing
            .iter()
            .filter(|m| m.author_id == caller.user_id)
            .count();
        if user_count >= self.max_pages_per_user {
            bail!(
                "you have reached your published page limit ({} pages); delete or update an existing page first",
                self.max_pages_per_user
            );
        }

        let (mut clean_files, _) = self.validate_files(files, "published")?;

        let pages_root = self.pages_root();
        let meta_root = self.meta_root();
        create_public_dir_all(&pages_root, &self.root)?;
        std::fs::create_dir_all(&meta_root)
            .with_context(|| format!("creating {}", meta_root.display()))?;

        let slug = sanitize_page_slug(slug_hint.unwrap_or(title));
        let mut allocated_id = None;
        for _ in 0..8 {
            let suffix = format!("{:016x}", random_u64()?);
            let candidate = format!("{slug}-{suffix}");
            if !pages_root.join(&candidate).exists() && !self.meta_path(&candidate).exists() {
                allocated_id = Some(candidate);
                break;
            }
        }
        let id =
            allocated_id.ok_or_else(|| anyhow::anyhow!("failed to allocate unique page ID"))?;

        let now = Utc::now().timestamp();
        let expires_at =
            (!pinned).then_some(now.saturating_add((self.ttl_days as i64).saturating_mul(86_400)));
        let mut meta = PageMeta {
            id: id.clone(),
            title: title.chars().take(120).collect(),
            guild_id: caller.guild_id,
            author_id: caller.user_id,
            author_is_owner: caller.is_owner,
            created_at: now,
            expires_at,
            pinned,
            bytes: 0,
            files: Vec::new(),
        };
        meta.bytes = apply_index_enhancements(&mut clean_files, &meta, self.max_page_bytes)?;

        // Stage into a hidden temporary directory under `.meta/` then atomically rename into `p/<id>`.
        let nonce = format!("{:016x}", random_u64()?);
        let stage_dir = meta_root.join(format!(".stage-{id}-{nonce}"));
        std::fs::create_dir_all(&stage_dir)?;
        set_public_dir_mode(&stage_dir);

        let file_names = match write_staged_files(&stage_dir, clean_files) {
            Ok(names) => names,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return Err(err);
            }
        };

        let final_dir = pages_root.join(&id);
        std::fs::rename(&stage_dir, &final_dir).with_context(|| {
            let _ = std::fs::remove_dir_all(&stage_dir);
            format!("moving published page into {}", final_dir.display())
        })?;

        meta.files = file_names;
        if let Err(err) = self.write_meta(&meta) {
            let _ = std::fs::remove_dir_all(&final_dir);
            return Err(err);
        }
        Ok(meta)
    }

    /// Total number of currently published pages across all servers and DMs (for `stats()`).
    pub fn total_count(&self) -> Result<usize> {
        let lock = lock_store(&self.root);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        Ok(self.list_all()?.len())
    }

    pub fn list(&self, caller: &PageCaller) -> Result<Vec<PageMeta>> {
        let lock = lock_store(&self.root);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.sweep_expired_locked();
        let mut all = self.list_all()?;
        all.retain(|m| match caller.guild_id {
            Some(gid) => m.guild_id == Some(gid),
            None => m.guild_id.is_none() && m.author_id == caller.user_id,
        });
        all.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        Ok(all)
    }

    pub fn delete(&self, id: &str, caller: &PageCaller) -> Result<PageMeta> {
        let lock = lock_store(&self.root);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let id = validate_page_id(id)?;
        let meta = self.read_meta(&id)?;
        authorize_mutation(&meta, caller)?;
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
        caller: &PageCaller,
        title_override: Option<&str>,
        pinned_override: Option<bool>,
        files: Vec<PageFile>,
    ) -> Result<PageMeta> {
        let lock = lock_store(&self.root);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let id = validate_page_id(id)?;
        let mut meta = self.read_meta(&id)?;
        authorize_mutation(&meta, caller)?;
        if files.is_empty() {
            bail!("at least one file (`index.html`) is required");
        }
        if files.len() > MAX_FILES_PER_PAGE {
            bail!("too many files ({}, max {MAX_FILES_PER_PAGE})", files.len());
        }

        let (mut clean_files, _) = self.validate_files(files, "updated")?;

        if let Some(t) = title_override.map(str::trim).filter(|s| !s.is_empty()) {
            meta.title = t.chars().take(120).collect();
        }
        if let Some(p) = pinned_override {
            meta.pinned = p;
        }
        meta.expires_at = (!meta.pinned).then_some(
            Utc::now()
                .timestamp()
                .saturating_add((self.ttl_days as i64).saturating_mul(86_400)),
        );
        meta.bytes = apply_index_enhancements(&mut clean_files, &meta, self.max_page_bytes)?;

        let pages_root = self.pages_root();
        let meta_root = self.meta_root();
        create_public_dir_all(&pages_root, &self.root)?;
        std::fs::create_dir_all(&meta_root)?;

        let nonce = format!("{:016x}", random_u64()?);
        let stage_dir = meta_root.join(format!(".stage-{id}-{nonce}"));
        let backup_dir = meta_root.join(format!(".old-{id}-{nonce}"));
        std::fs::create_dir_all(&stage_dir)?;
        set_public_dir_mode(&stage_dir);

        let file_names = match write_staged_files(&stage_dir, clean_files) {
            Ok(names) => names,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return Err(err);
            }
        };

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

        meta.files = file_names;
        self.write_meta(&meta)?;
        Ok(meta)
    }

    pub fn set_pinned(&self, id: &str, caller: &PageCaller, pinned: bool) -> Result<PageMeta> {
        let lock = lock_store(&self.root);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let id = validate_page_id(id)?;
        let mut meta = self.read_meta(&id)?;
        authorize_mutation(&meta, caller)?;
        meta.pinned = pinned;
        meta.expires_at = (!pinned).then_some(
            Utc::now()
                .timestamp()
                .saturating_add((self.ttl_days as i64).saturating_mul(86_400)),
        );
        self.write_meta(&meta)?;
        Ok(meta)
    }

    /// Removes expired unpinned pages. Returns how many pages were removed.
    pub fn sweep_expired(&self) -> Result<usize> {
        let lock = lock_store(&self.root);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        self.sweep_expired_locked()
    }

    fn sweep_expired_locked(&self) -> Result<usize> {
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

    fn validate_files(
        &self,
        files: Vec<PageFile>,
        verb: &str,
    ) -> Result<(Vec<ValidatedFile>, usize)> {
        let mut total_bytes: usize = 0;
        let mut has_index = false;
        let mut seen = std::collections::HashSet::with_capacity(files.len());
        let mut clean_files: Vec<(PathBuf, Vec<u8>)> = Vec::with_capacity(files.len());
        for f in files {
            let rel = sanitize_rel_path(&f.path)?;
            if !seen.insert(rel.clone()) {
                bail!("duplicate file path `{}` in {verb} page", rel.display());
            }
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
            bail!("{verb} page must include `index.html`");
        }
        Ok((clean_files, total_bytes))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.meta_root().join(format!("{id}.json"))
    }

    fn write_meta(&self, meta: &PageMeta) -> Result<()> {
        let nonce = random_u64()?;
        let tmp = self
            .meta_root()
            .join(format!(".{}.{nonce:016x}.json.tmp", meta.id));
        let dest = self.meta_path(&meta.id);
        std::fs::write(&tmp, serde_json::to_vec_pretty(meta)?)?;
        if let Err(err) = std::fs::rename(&tmp, &dest) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err.into());
        }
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

fn authorize_mutation(meta: &PageMeta, caller: &PageCaller) -> Result<()> {
    if meta.guild_id != caller.guild_id {
        bail!("page '{}' not found or not accessible", meta.id);
    }
    if meta.guild_id.is_none() {
        if meta.author_id != caller.user_id {
            bail!("page '{}' not found or not accessible", meta.id);
        }
        return Ok(());
    }
    if meta.author_id == caller.user_id || caller.is_owner {
        return Ok(());
    }
    let author_is_owner = meta.author_is_owner || caller.owner_ids.contains(&meta.author_id);
    if caller.is_admin && !author_is_owner {
        return Ok(());
    }
    bail!(
        "only the page author or an authorized admin can modify or delete page '{}'",
        meta.id
    );
}

fn write_staged_files(stage_dir: &Path, clean_files: Vec<ValidatedFile>) -> Result<Vec<String>> {
    let mut file_names = Vec::with_capacity(clean_files.len());
    for (rel, data) in clean_files {
        let dest = stage_dir.join(&rel);
        if let Some(parent) = dest.parent() {
            create_public_dir_all(parent, stage_dir)?;
        }
        std::fs::write(&dest, data)?;
        set_public_file_mode(&dest);
        file_names.push(rel.to_string_lossy().into_owned());
    }
    file_names.sort();
    Ok(file_names)
}

/// Creates `target` and every missing parent, then walks upward from `target` through `stop_at`
/// applying `chmod 0755` so nested directories are readable by Caddy even under `UMask=0077`.
fn create_public_dir_all(target: &Path, stop_at: &Path) -> Result<()> {
    std::fs::create_dir_all(target).with_context(|| format!("creating {}", target.display()))?;
    let mut cur = Some(target);
    while let Some(dir) = cur {
        set_public_dir_mode(dir);
        if dir == stop_at {
            break;
        }
        cur = dir.parent();
    }
    Ok(())
}

fn random_u64() -> Result<u64> {
    let mut buf = [0u8; 8];
    #[cfg(unix)]
    {
        use std::io::Read as _;
        let mut f = std::fs::File::open("/dev/urandom")
            .context("opening /dev/urandom for page ID randomness")?;
        f.read_exact(&mut buf)
            .context("reading random bytes from /dev/urandom")?;
    }
    #[cfg(not(unix))]
    {
        buf = fastrand::u64(..).to_be_bytes();
    }
    Ok(u64::from_be_bytes(buf))
}

/// Spawns an hourly background sweeper to clean up expired unpinned pages until shutdown.
pub fn spawn_cleanup(
    tasks: &tokio_util::task::TaskTracker,
    timers: crate::core::Timers,
    shutdown: tokio_util::sync::CancellationToken,
    store: PageStore,
) {
    tasks.spawn(async move {
        let timer = timers.add("Page cleanup", "every 1h");
        let every = Duration::from_secs(3600);
        let mut tick = tokio::time::interval(every);
        loop {
            timer.sleeping(every);
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {
                    timer.running();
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

/// Injects missing viewport, OpenGraph (`og:title`, `og:description`), and `theme-color` meta tags
/// right before `</head>` (when present), plus an unobtrusive dismissible corner badge showing the
/// page ID and pin/expiry status right before `</body>` (when present).
pub fn ensure_head_meta(html: &str, meta: &PageMeta) -> String {
    let mut out = html.to_string();

    if let Some(head_end) = rfind_ascii_ignore_case(&out, "</head>") {
        let head_lower = out[..head_end].to_ascii_lowercase();
        let mut injected = String::new();

        if !has_meta_attr(&head_lower, "name", "viewport") {
            injected.push_str(
                "\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">",
            );
        }
        if !has_meta_attr(&head_lower, "property", "og:title") {
            let title_esc = escape_html_attr(&meta.title);
            injected.push_str(&format!(
                "\n<meta property=\"og:title\" content=\"{title_esc}\">"
            ));
        }
        if !has_meta_attr(&head_lower, "property", "og:description") {
            let desc_esc = escape_html_attr(&format!(
                "{} — interactive page hosted via Vivy",
                meta.title
            ));
            injected.push_str(&format!(
                "\n<meta property=\"og:description\" content=\"{desc_esc}\">"
            ));
        }
        if !has_meta_attr(&head_lower, "name", "theme-color") {
            injected.push_str("\n<meta name=\"theme-color\" content=\"#2bc4b4\">");
        }
        if !injected.is_empty() {
            injected.push('\n');
            out.insert_str(head_end, &injected);
        }
    }

    if !out.contains("id=\"vivy-page-badge\"")
        && let Some(body_end) = rfind_ascii_ignore_case(&out, "</body>")
    {
        let id_esc = escape_html_attr(&meta.id);
        let status = if meta.pinned || meta.expires_at.is_none() {
            "Pinned".to_string()
        } else {
            format!("Expires {}", format_date(meta.expires_at.unwrap_or(0)))
        };
        let badge = format!(
            "\n<div id=\"vivy-page-badge\" style=\"position:fixed;right:10px;bottom:10px;z-index:2147483647;font:12px/1.3 system-ui,-apple-system,sans-serif;background:rgba(15,17,23,.82);color:#cbd5e1;border:1px solid rgba(255,255,255,.14);border-radius:999px;padding:4px 10px;display:flex;align-items:center;gap:6px;backdrop-filter:blur(6px);opacity:.78\"><span>ID: {id_esc} · {status}</span><button type=\"button\" aria-label=\"Dismiss\" onclick=\"this.parentElement.remove()\" style=\"background:none;border:none;color:inherit;cursor:pointer;font:inherit;padding:0 2px;line-height:1;opacity:.8\">×</button></div>\n"
        );
        out.insert_str(body_end, &badge);
    }

    out
}

fn apply_index_enhancements(
    clean_files: &mut [ValidatedFile],
    meta: &PageMeta,
    max_page_bytes: usize,
) -> Result<usize> {
    for (rel, data) in clean_files.iter_mut() {
        if rel == Path::new("index.html")
            && let Ok(html) = std::str::from_utf8(data)
        {
            let enhanced = ensure_head_meta(html, meta);
            *data = enhanced.into_bytes();
        }
    }
    let total_bytes = clean_files
        .iter()
        .fold(0usize, |acc, (_, b)| acc.saturating_add(b.len()));
    if total_bytes > max_page_bytes {
        bail!("page exceeds size limit ({total_bytes} bytes > {max_page_bytes} bytes)");
    }
    Ok(total_bytes)
}

fn rfind_ascii_ignore_case(haystack: &str, needle_lower: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    (0..=h.len() - n.len())
        .rev()
        .find(|&start| h[start..start + n.len()].eq_ignore_ascii_case(n))
}

fn has_meta_attr(head_lower: &str, attr: &str, value: &str) -> bool {
    head_lower.contains(&format!("{attr}=\"{value}\""))
        || head_lower.contains(&format!("{attr}='{value}'"))
}

fn escape_html_attr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Human-readable byte size formatting shared across page publishers and `/pages`.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a Unix timestamp as `YYYY-MM-DD` (UTC).
pub fn format_date(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| ts.to_string())
}

/// Formats pin/expiry status using Discord relative timestamps (`<t:ts:R>`).
pub fn format_expiry_discord(meta: &PageMeta) -> String {
    if meta.pinned || meta.expires_at.is_none() {
        "📌 pinned (no expiry)".to_string()
    } else if let Some(ts) = meta.expires_at {
        format!("expires <t:{ts}:R>")
    } else {
        "active".to_string()
    }
}

/// Unified confirmation copy for page publishing/updating across `sandbox` and `antigravity`.
pub fn format_publish_summary(verb: &str, meta: &PageMeta, url: &str) -> String {
    format!(
        "{verb} \"{}\" ({}, {})\nID: `{}`\nURL: {url}",
        meta.title,
        format_bytes(meta.bytes as u64),
        format_expiry_discord(meta),
        meta.id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html_file(body: &str) -> Vec<PageFile> {
        vec![PageFile {
            path: "index.html".into(),
            bytes: body.as_bytes().to_vec(),
        }]
    }

    #[test]
    fn publish_list_pin_delete_and_expire_pages() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::new(dir.path(), "https://pages.kirei.moe", 30, 1024 * 1024);
        let author = PageCaller::new(Some(42), 7, false, false, vec![1]);
        let other_guild = PageCaller::new(Some(99), 7, false, true, vec![7]);

        let meta = store
            .publish(
                "Weekly Movie Ratings",
                None,
                &author,
                false,
                html_file("<!doctype html><h1>Hi</h1>"),
            )
            .unwrap();
        assert!(meta.id.starts_with("weekly-movie-ratings-"));
        let suffix = meta.id.rsplit('-').next().unwrap();
        assert_eq!(
            suffix.len(),
            16,
            "expected 64-bit (16 hex char) page suffix"
        );
        assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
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
        assert!(store.list(&other_guild).unwrap().is_empty());
        assert!(store.delete(&meta.id, &other_guild).is_err());

        // Pin removes expiry, unpin restores it.
        let pinned = store.set_pinned(&meta.id, &author, true).unwrap();
        assert!(pinned.pinned);
        assert!(pinned.expires_at.is_none());

        // Unpin restores expiry, update replaces files in-place at the same ID/URL.
        let unpinned = store.set_pinned(&meta.id, &author, false).unwrap();
        assert!(!unpinned.pinned);
        assert!(unpinned.expires_at.is_some());

        let updated = store
            .update(
                &meta.id,
                &author,
                Some("Updated Movie Ratings"),
                Some(true),
                html_file("<!doctype html><h1>v2</h1>"),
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
                .update(&meta.id, &other_guild, None, None, html_file("pwn"))
                .is_err()
        );

        // Deleting removes both files and metadata.
        store.delete(&meta.id, &author).unwrap();
        assert!(store.list(&author).unwrap().is_empty());
        assert!(!dir.path().join("p").join(&meta.id).exists());
    }

    #[test]
    fn dm_pages_are_strictly_isolated_per_user() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::new(dir.path(), "https://pages.kirei.moe", 30, 1024 * 1024);

        let alice = PageCaller::new(None, 100, false, false, vec![999]);
        let bob_admin = PageCaller::new(None, 200, true, false, vec![999]);
        let owner_in_dm = PageCaller::new(None, 999, true, true, vec![999]);

        let alice_page = store
            .publish("Alice Secret", None, &alice, false, html_file("<h1>A</h1>"))
            .unwrap();
        let owner_page = store
            .publish(
                "Owner Secret",
                None,
                &owner_in_dm,
                false,
                html_file("<h1>O</h1>"),
            )
            .unwrap();

        // Each DM user only sees their own DM pages.
        let alice_list = store.list(&alice).unwrap();
        assert_eq!(alice_list.len(), 1);
        assert_eq!(alice_list[0].id, alice_page.id);

        assert!(store.list(&bob_admin).unwrap().is_empty());

        let owner_list = store.list(&owner_in_dm).unwrap();
        assert_eq!(owner_list.len(), 1);
        assert_eq!(owner_list[0].id, owner_page.id);

        // Neither an admin nor another DM user can mutate or delete someone else's DM page.
        for intruder in [&bob_admin, &owner_in_dm] {
            assert!(
                store
                    .update(&alice_page.id, intruder, None, None, html_file("pwn"))
                    .is_err()
            );
            assert!(store.set_pinned(&alice_page.id, intruder, true).is_err());
            assert!(store.delete(&alice_page.id, intruder).is_err());
        }
        assert!(store.delete(&owner_page.id, &alice).is_err());
        assert!(store.delete(&owner_page.id, &bob_admin).is_err());

        // Alice can still update and delete her own DM page.
        store
            .update(&alice_page.id, &alice, None, Some(true), html_file("v2"))
            .unwrap();
        store.delete(&alice_page.id, &alice).unwrap();
    }

    #[test]
    fn guild_authorization_protects_member_and_owner_pages() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::new(dir.path(), "https://pages.kirei.moe", 30, 1024 * 1024);

        let owners = vec![1];
        let owner = PageCaller::new(Some(42), 1, true, true, owners.clone());
        let admin = PageCaller::new(Some(42), 2, true, false, owners.clone());
        let alice = PageCaller::new(Some(42), 10, false, false, owners.clone());
        let bob = PageCaller::new(Some(42), 11, false, false, owners);

        let alice_page = store
            .publish("Alice Page", None, &alice, false, html_file("alice"))
            .unwrap();
        let owner_page = store
            .publish("Owner Dashboard", None, &owner, true, html_file("owner"))
            .unwrap();

        // Everyone in the guild can list guild pages.
        assert_eq!(store.list(&bob).unwrap().len(), 2);

        // Another normal member cannot modify, pin, or delete Alice's or Owner's page.
        assert!(
            store
                .update(&alice_page.id, &bob, None, None, html_file("pwn"))
                .is_err()
        );
        assert!(store.set_pinned(&alice_page.id, &bob, true).is_err());
        assert!(store.delete(&alice_page.id, &bob).is_err());
        assert!(store.delete(&owner_page.id, &bob).is_err());

        // Admin cannot deface or delete Owner's page.
        assert!(
            store
                .update(&owner_page.id, &admin, None, None, html_file("pwn"))
                .is_err()
        );
        assert!(store.set_pinned(&owner_page.id, &admin, false).is_err());
        assert!(store.delete(&owner_page.id, &admin).is_err());

        // Even legacy metadata without `author_is_owner` is protected via `caller.owner_ids`.
        let legacy_path = store.meta_path(&owner_page.id);
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&legacy_path).unwrap()).unwrap();
        raw["author_is_owner"] = serde_json::Value::Bool(false);
        std::fs::write(&legacy_path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(store.delete(&owner_page.id, &admin).is_err());

        // Admin CAN moderate a normal member's page; Owner CAN update/delete any guild page.
        store.set_pinned(&alice_page.id, &admin, true).unwrap();
        store
            .update(&alice_page.id, &owner, None, None, html_file("owner-edit"))
            .unwrap();
        store.delete(&alice_page.id, &admin).unwrap();
        store.delete(&owner_page.id, &owner).unwrap();
    }

    #[test]
    fn enforces_per_user_per_guild_and_global_page_caps() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::new(dir.path(), "https://pages.kirei.moe", 30, 1024 * 1024)
            .with_caps(4, 3, 2);

        let u1_g1 = PageCaller::new(Some(1), 10, false, false, vec![]);
        let u2_g1 = PageCaller::new(Some(1), 20, false, false, vec![]);
        let u3_g1 = PageCaller::new(Some(1), 30, false, false, vec![]);
        let u3_g2 = PageCaller::new(Some(2), 30, false, false, vec![]);
        let u4_g2 = PageCaller::new(Some(2), 40, false, false, vec![]);

        store
            .publish("P1", None, &u1_g1, false, html_file("1"))
            .unwrap();
        store
            .publish("P2", None, &u1_g1, false, html_file("2"))
            .unwrap();
        // Per-user cap (2) blocks u1's 3rd page.
        assert!(
            store
                .publish("P3", None, &u1_g1, false, html_file("3"))
                .is_err()
        );

        // u2 can publish the 3rd page in guild 1, hitting the per-guild cap (3).
        store
            .publish("P3", None, &u2_g1, false, html_file("3"))
            .unwrap();
        assert!(
            store
                .publish("P4", None, &u3_g1, false, html_file("4"))
                .is_err()
        );

        // Guild 2 can still publish up to the global cap (4), then global cap blocks u4.
        store
            .publish("P4", None, &u3_g2, false, html_file("4"))
            .unwrap();
        assert!(
            store
                .publish("P5", None, &u4_g2, false, html_file("5"))
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn nested_subdirectories_receive_0755_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pages-root");
        std::fs::create_dir(&root).unwrap();
        // Simulate restrictive 0700 umask on root before publish.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();

        let store = PageStore::new(&root, "https://pages.kirei.moe", 30, 1024 * 1024);
        let caller = PageCaller::new(Some(1), 10, false, false, vec![]);
        let meta = store
            .publish(
                "Nested",
                None,
                &caller,
                false,
                vec![
                    PageFile {
                        path: "index.html".into(),
                        bytes: b"<h1>Hi</h1>".to_vec(),
                    },
                    PageFile {
                        path: "assets/css/themes/app.css".into(),
                        bytes: b"body{}".to_vec(),
                    },
                ],
            )
            .unwrap();

        for rel in [
            PathBuf::new(),
            PathBuf::from("p"),
            PathBuf::from("p").join(&meta.id),
            PathBuf::from("p").join(&meta.id).join("assets"),
            PathBuf::from("p").join(&meta.id).join("assets/css"),
            PathBuf::from("p").join(&meta.id).join("assets/css/themes"),
        ] {
            let mode = std::fs::metadata(root.join(&rel))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o755, "expected 0755 on {}", rel.display());
        }
        let file_mode = std::fs::metadata(
            root.join("p")
                .join(&meta.id)
                .join("assets/css/themes/app.css"),
        )
        .unwrap()
        .permissions()
        .mode()
            & 0o777;
        assert_eq!(file_mode, 0o644);
    }

    #[test]
    fn publish_rejects_disallowed_extensions_and_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::new(dir.path(), "https://pages.kirei.moe", 30, 1024 * 1024);
        let caller = PageCaller::new(Some(1), 1, false, false, vec![]);

        let bad_ext = store.publish(
            "Bad",
            None,
            &caller,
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
            &caller,
            false,
            vec![PageFile {
                path: "../index.html".into(),
                bytes: b"no".to_vec(),
            }],
        );
        assert!(traversal.is_err());
    }

    #[test]
    fn ensure_head_meta_injects_missing_tags_escapes_html_and_adds_badge() {
        let meta = PageMeta {
            id: "movie-stats-0123456789abcdef".into(),
            title: "Movies <2026> & \"Ratings\"".into(),
            guild_id: Some(1),
            author_id: 2,
            author_is_owner: false,
            created_at: 1_700_000_000,
            expires_at: Some(1_767_225_600), // 2026-01-01
            pinned: false,
            bytes: 100,
            files: vec!["index.html".into()],
        };
        let raw =
            "<!doctype html><html><head><title>Hi</title></head><body><h1>Hi</h1></body></html>";
        let enhanced = ensure_head_meta(raw, &meta);
        assert!(
            enhanced.contains(
                r#"<meta name="viewport" content="width=device-width, initial-scale=1">"#
            )
        );
        assert!(enhanced.contains(
            r#"<meta property="og:title" content="Movies &lt;2026&gt; &amp; &quot;Ratings&quot;">"#
        ));
        assert!(enhanced.contains(r#"<meta property="og:description" content="Movies &lt;2026&gt; &amp; &quot;Ratings&quot; — interactive page hosted via Vivy">"#));
        assert!(enhanced.contains(r##"<meta name="theme-color" content="#2bc4b4">"##));
        assert!(enhanced.contains("id=\"vivy-page-badge\""));
        assert!(enhanced.contains("ID: movie-stats-0123456789abcdef · Expires 2026-01-01"));

        // Idempotent: running again must not duplicate meta tags or badge.
        let again = ensure_head_meta(&enhanced, &meta);
        assert_eq!(again, enhanced);

        // Existing tags are preserved rather than duplicated.
        let custom = "<html><head><meta name=\"viewport\" content=\"width=device-width\"><meta property=\"og:title\" content=\"Custom\"><meta property=\"og:description\" content=\"Desc\"><meta name=\"theme-color\" content=\"#000000\"></head><body>ok</body></html>";
        let mut pinned_meta = meta.clone();
        pinned_meta.pinned = true;
        pinned_meta.expires_at = None;
        let out = ensure_head_meta(custom, &pinned_meta);
        assert_eq!(out.matches("viewport").count(), 1);
        assert_eq!(out.matches("og:title").count(), 1);
        assert_eq!(out.matches("og:description").count(), 1);
        assert_eq!(out.matches("theme-color").count(), 1);
        assert!(out.contains("ID: movie-stats-0123456789abcdef · Pinned"));
    }

    #[test]
    fn publish_and_update_inject_head_meta_and_badge_and_from_config_works() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::parse(&format!(
            r#"
            [pages]
            pages_dir = "{}"
            pages_base_url = "https://custom.pages.test/"
            page_ttl_days = 14
            max_page_bytes = 524288
            "#,
            dir.path().display()
        ))
        .unwrap();
        let store = PageStore::from_config(&cfg);
        let caller = PageCaller::new(Some(1), 42, false, false, vec![]);
        let doc =
            "<!doctype html><html><head><title>Dash</title></head><body><p>v1</p></body></html>";
        let meta = store
            .publish("My Dash", None, &caller, false, html_file(doc))
            .unwrap();
        assert_eq!(
            store.url_for(&meta.id),
            format!("https://custom.pages.test/p/{}/", meta.id)
        );
        let on_disk =
            std::fs::read_to_string(dir.path().join("p").join(&meta.id).join("index.html"))
                .unwrap();
        assert!(on_disk.contains(r#"<meta property="og:title" content="My Dash">"#));
        assert!(on_disk.contains("vivy-page-badge"));

        let updated = store
            .update(
                &meta.id,
                &caller,
                Some("My Dash v2"),
                Some(true),
                html_file("<!doctype html><html><head></head><body><p>v2</p></body></html>"),
            )
            .unwrap();
        let on_disk_v2 =
            std::fs::read_to_string(dir.path().join("p").join(&updated.id).join("index.html"))
                .unwrap();
        assert!(on_disk_v2.contains(r#"<meta property="og:title" content="My Dash v2">"#));
        assert!(on_disk_v2.contains(" · Pinned<"));
        let summary = format_publish_summary("Updated", &updated, &store.url_for(&updated.id));
        assert!(summary.contains("📌 pinned (no expiry)"));
        assert!(summary.contains("KiB") || summary.contains(" B"));
    }
}
