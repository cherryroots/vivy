//! `config.toml`: everything that isn't a secret. Secrets (tokens) live in `.env`.
//!
//! Each feature has its own `[features.<name>]` section. The core reads the gating keys
//! (`enabled`, `guilds`, `channels`, ...) from every section; the feature reads its own keys
//! with [`Config::feature`].
//!
//! Problems that don't stop the bot (a missing file, keys nothing reads) become warnings,
//! logged once the log channel is up: see [`Config::startup_warnings`].

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use crate::util::discord::{ChannelId, GuildId};
use anyhow::Context as _;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tracing::warn;

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    /// User IDs allowed to run admin commands.
    pub admins: Vec<u64>,
    /// User IDs Vivy leaves alone, set by admins. She keeps her own list too, see chat's
    /// `blocklist.rs`, which says what being on it means.
    pub ai_blocklist: Vec<u64>,
    /// The SQLite file.
    pub database: String,
    pub logging: LoggingConfig,
    /// Model settings, per provider.
    pub ai: crate::ai::AiConfig,
    /// Shared static interactive page publishing settings (`pages.kirei.moe`).
    pub pages: PagesConfig,
    /// Hardened sandbox daemon warm-container preferences (`[sandbox]`).
    pub sandbox: SandboxConfig,
    /// The raw `[features.<name>]` tables, read by [`Config::feature`].
    features: HashMap<String, toml::Table>,
    /// The gating keys of every feature section, parsed once at load.
    #[serde(skip)]
    gates: HashMap<String, Gate>,
    /// Problems found while loading, for [`Config::startup_warnings`]. Loading happens
    /// before logging is set up, so they can't be logged right away.
    #[serde(skip)]
    warnings: Vec<String>,
    /// Unknown keys already warned about, like `features.chat.enable`, so a feature that
    /// reads its settings again doesn't repeat the warning.
    #[serde(skip)]
    warned: Mutex<HashSet<String>>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            admins: Vec::new(),
            ai_blocklist: Vec::new(),
            database: "vivy.db".to_string(),
            logging: LoggingConfig::default(),
            ai: crate::ai::AiConfig::default(),
            pages: PagesConfig::default(),
            sandbox: SandboxConfig::default(),
            features: HashMap::new(),
            gates: HashMap::new(),
            warnings: Vec::new(),
            warned: Mutex::new(HashSet::new()),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    /// Channel that receives warnings, errors and start/stop notices. The old key name
    /// `discord_channel` still works.
    #[serde(alias = "discord_channel")]
    pub log_channel: Option<u64>,
    /// The lowest level posted to that channel: "error", "warn" or "info". The old key
    /// name `discord_level` still works.
    #[serde(alias = "discord_level")]
    pub log_level: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        LoggingConfig {
            log_channel: None,
            log_level: "warn".to_string(),
        }
    }
}

/// Hardened sandbox daemon warm-container preferences (`[sandbox]` in `config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
    /// Keep an isolated `--network=none` Kokoro-82M TTS container warm in RAM.
    pub warm_kokoro: bool,
    /// Number of warm `--network=none`, no-workspace Python containers (`0..=4`).
    pub warm_pool_size: usize,
    /// Seconds of inactivity before idle warm containers are reaped (`900` = 15 minutes).
    pub warm_idle_secs: u64,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            warm_kokoro: true,
            warm_pool_size: 1,
            warm_idle_secs: 900,
        }
    }
}

/// Shared static interactive page publishing settings (`[pages]` in `config.toml`).
///
/// Used by `sandbox` (`publish_page`, `sandbox_run`, `/pages`) and `antigravity`
/// (`antigravity_task`). Any field omitted here falls back to legacy `[features.sandbox]`
/// (then `[features.antigravity]`) keys before built-in defaults.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PagesConfig {
    /// Directory served by Caddy for published interactive pages.
    pub pages_dir: Option<String>,
    /// Public base URL for published interactive pages.
    pub pages_base_url: Option<String>,
    /// Unpinned published page lifetime in days.
    pub page_ttl_days: Option<u64>,
    /// Maximum total bytes per published page.
    pub max_page_bytes: Option<usize>,
}

impl PagesConfig {
    /// Whether any `[pages]` setting was explicitly configured.
    pub fn is_set(&self) -> bool {
        self.pages_dir
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .pages_base_url
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || self.page_ttl_days.is_some()
            || self.max_page_bytes.is_some()
    }
}

/// Effective static page settings after applying `[pages]` → legacy `[features.sandbox]` →
/// legacy `[features.antigravity]` → built-in defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPagesConfig {
    pub pages_dir: String,
    pub pages_base_url: String,
    pub page_ttl_days: u64,
    pub max_page_bytes: usize,
}

/// Where a feature may run. Every list is optional; an empty list means "no restriction".
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Gate {
    pub enabled: bool,
    /// Only these servers.
    pub guilds: Vec<u64>,
    /// Never these servers.
    pub deny_guilds: Vec<u64>,
    /// Only these channels.
    pub channels: Vec<u64>,
    /// Never these channels.
    pub deny_channels: Vec<u64>,
}

impl Default for Gate {
    fn default() -> Self {
        Gate {
            enabled: true,
            guilds: Vec::new(),
            deny_guilds: Vec::new(),
            channels: Vec::new(),
            deny_channels: Vec::new(),
        }
    }
}

/// The gate of a feature without a config section, so [`Config::gate`] can always hand out
/// a reference instead of a copy.
static DEFAULT_GATE: LazyLock<Gate> = LazyLock::new(Gate::default);

impl Gate {
    /// Whether the feature may run in this server at all, for work that isn't tied to a
    /// channel, like a daily task.
    pub fn allows_guild(&self, guild: GuildId) -> bool {
        self.enabled
            && (self.guilds.is_empty() || self.guilds.contains(&guild.get()))
            && !self.deny_guilds.contains(&guild.get())
    }

    /// Whether the feature may handle an event from this server (`None` in DMs) and channel.
    /// In a thread, `parent` is the channel the thread is in: the thread counts as both, so
    /// listing a channel in `channels` also allows its threads, and denying a channel also
    /// denies its threads. [`BotCtx::allows`](super::BotCtx::allows) looks the parent up.
    pub fn allows(
        &self,
        guild: Option<GuildId>,
        channel: ChannelId,
        parent: Option<ChannelId>,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        let guild = guild.map(|g| g.get());
        if !self.guilds.is_empty() && !guild.is_some_and(|g| self.guilds.contains(&g)) {
            return false;
        }
        if guild.is_some_and(|g| self.deny_guilds.contains(&g)) {
            return false;
        }
        let ch = channel.get();
        let par = parent.map(|p| p.get());
        if !self.channels.is_empty()
            && !self.channels.contains(&ch)
            && !par.is_some_and(|p| self.channels.contains(&p))
        {
            return false;
        }
        !self.deny_channels.contains(&ch) && !par.is_some_and(|p| self.deny_channels.contains(&p))
    }
}

/// The keys every feature section may have, read into [`Gate`].
const GATE_KEYS: &[&str] = &[
    "enabled",
    "guilds",
    "deny_guilds",
    "channels",
    "deny_channels",
];

/// The gate key `key` looks like a typo of, like `enabled` for `enable` or
/// `deny_channels` for `deny_channel`.
fn gate_key_like(key: &str) -> Option<&'static str> {
    GATE_KEYS
        .iter()
        .find(|gate| gate.starts_with(key) || key.starts_with(*gate))
        .copied()
}

impl Config {
    /// Reads `path`. A missing file gives the defaults, so the bot can start without one,
    /// with a warning: the defaults turn every feature on everywhere and name no admins.
    pub fn load(path: &Path) -> anyhow::Result<Config> {
        if !path.exists() {
            let mut config = Config::default();
            config.warnings.push(format!(
                "{} not found: running with the defaults (every feature on everywhere, no admins). \
Copy config.example.toml to start one.",
                path.display()
            ));
            return Ok(config);
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Config> {
        // `serde_ignored` reports every key the structs don't read, anywhere in the file
        // (`[logging]`, `[ai.claude]`, ...), instead of dropping it silently. A typo is
        // only a warning: it never stops the bot.
        let mut ignored = Vec::new();
        let deserializer = toml::Deserializer::parse(text)?;
        let mut config: Config = serde_ignored::deserialize(deserializer, |path| {
            ignored.push(path.to_string());
        })?;
        for path in ignored {
            config
                .warnings
                .push(format!("config.toml: unknown key `{path}` is ignored"));
        }
        config.sandbox.warm_pool_size = config.sandbox.warm_pool_size.min(4);
        config.read_gates()?;
        Ok(config)
    }

    fn read_gates(&mut self) -> anyhow::Result<()> {
        let mut gates = HashMap::new();
        let mut warnings = Vec::new();
        for (name, table) in &self.features {
            let (gate, _) = self.read_section::<Gate>(name)?;
            gates.insert(name.clone(), gate);
            // The feature's own keys are only known when it reads them (see `feature`),
            // but a near miss of a gate key is a typo in any section.
            for key in table.keys() {
                if let Some(gate_key) = gate_key_like(key).filter(|g| g != key) {
                    let path = format!("features.{name}.{key}");
                    warnings.push(format!(
                        "config.toml: unknown key `{path}` is ignored (did you mean `{gate_key}`?)"
                    ));
                    self.warned.lock().unwrap().insert(path);
                }
            }
        }
        warnings.sort();
        self.warnings.extend(warnings);
        self.gates = gates;
        Ok(())
    }

    /// What to warn about once logging is up: problems found while loading, the common
    /// mistakes (no admins, a setting the AI will refuse), and `[features.<name>]` sections
    /// that match none of `features` (a typo in the name).
    pub fn startup_warnings(&self, features: &[&str]) -> Vec<String> {
        let mut warnings = self.warnings.clone();
        // A missing file already says there are no admins.
        if self.admins.is_empty() && !warnings.iter().any(|w| w.contains("not found")) {
            warnings.push(
                "config.toml: `admins` is empty, so only the bot application owner can use admin commands \
(Memory delete in /dashboard, leaderboard resets, /dashboard → Snails Backfill, /wheel admin). Add admin user IDs if you want to delegate them."
                    .to_string(),
            );
        }
        warnings.extend(crate::ai::config_warnings(&self.ai));
        let mut unknown: Vec<&String> = self
            .features
            .keys()
            .filter(|name| !features.contains(&name.as_str()))
            .collect();
        unknown.sort();
        for name in unknown {
            warnings.push(format!(
                "config.toml: there is no feature named `{name}`, so [features.{name}] is ignored"
            ));
        }
        warnings
    }

    /// The gate of a feature. Features without a config section are enabled everywhere.
    pub fn gate(&self, feature: &str) -> &Gate {
        self.gates.get(feature).unwrap_or(&DEFAULT_GATE)
    }

    /// Resolves effective interactive static page settings: top-level `[pages]` first, falling
    /// back to legacy `[features.sandbox]`, then `[features.antigravity]`, then built-in defaults.
    pub fn resolved_pages(&self) -> ResolvedPagesConfig {
        let sandbox = self
            .feature_part::<PagesConfig>("sandbox")
            .unwrap_or_default();
        let agy = self
            .feature_part::<PagesConfig>("antigravity")
            .unwrap_or_default();
        let non_empty = |opt: &Option<String>| {
            opt.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        ResolvedPagesConfig {
            pages_dir: non_empty(&self.pages.pages_dir)
                .or_else(|| non_empty(&sandbox.pages_dir))
                .or_else(|| non_empty(&agy.pages_dir))
                .unwrap_or_else(|| crate::util::pages::DEFAULT_PAGES_DIR.to_string()),
            pages_base_url: non_empty(&self.pages.pages_base_url)
                .or_else(|| non_empty(&sandbox.pages_base_url))
                .or_else(|| non_empty(&agy.pages_base_url))
                .unwrap_or_else(|| crate::util::pages::DEFAULT_PAGES_BASE_URL.to_string()),
            page_ttl_days: self
                .pages
                .page_ttl_days
                .or(sandbox.page_ttl_days)
                .or(agy.page_ttl_days)
                .unwrap_or(crate::util::pages::DEFAULT_PAGE_TTL_DAYS),
            max_page_bytes: self
                .pages
                .max_page_bytes
                .or(sandbox.max_page_bytes)
                .or(agy.max_page_bytes)
                .unwrap_or(crate::util::pages::DEFAULT_MAX_PAGE_BYTES),
        }
    }

    /// Whether static page publishing is configured (via `[pages]`, legacy feature keys, or
    /// an enabled `sandbox` / `antigravity` feature) so background page expiry cleanup should run.
    pub fn has_pages(&self) -> bool {
        self.pages.is_set()
            || self.gate("sandbox").enabled
            || self.gate("antigravity").enabled
            || self
                .feature_part::<PagesConfig>("sandbox")
                .is_ok_and(|p| p.is_set())
            || self
                .feature_part::<PagesConfig>("antigravity")
                .is_ok_and(|p| p.is_set())
    }

    /// Reads a feature's `[features.<name>]` section into its own settings struct.
    /// Keys that neither the struct nor the gate reads are typos: each is warned about once.
    pub fn feature<T: DeserializeOwned + Default>(&self, name: &str) -> anyhow::Result<T> {
        let (settings, ignored) = self.read_section::<T>(name)?;
        self.warn_unknown(name, &[ignored]);
        Ok(settings)
    }

    /// Like [`Config::feature`], for a feature whose section is split over several
    /// structs (memory's faces, mood checks, diary...). One struct can't tell another's
    /// keys from typos, so this warns about nothing: the feature calls
    /// [`Config::warn_unknown`] once with what every part leaves out.
    pub fn feature_part<T: DeserializeOwned + Default>(&self, name: &str) -> anyhow::Result<T> {
        Ok(self.read_section::<T>(name)?.0)
    }

    /// The keys of a feature section that `T` doesn't read, for [`Config::warn_unknown`].
    pub fn ignored_by<T: DeserializeOwned + Default>(&self, name: &str) -> Vec<String> {
        self.read_section::<T>(name)
            .map(|(_, ignored): (T, _)| ignored)
            .unwrap_or_default()
    }

    /// Warns once about each key of `[features.<name>]` that every one of `parts` (the
    /// keys each settings struct didn't read) left out, unless the gate reads it.
    pub fn warn_unknown(&self, name: &str, parts: &[Vec<String>]) {
        let Some((first, rest)) = parts.split_first() else {
            return;
        };
        for path in first {
            if rest.iter().any(|part| !part.contains(path)) {
                continue;
            }
            let top = path.split('.').next().unwrap_or_default();
            if GATE_KEYS.contains(&top) {
                continue;
            }
            let path = format!("features.{name}.{path}");
            if self.warned.lock().unwrap().insert(path.clone()) {
                warn!(target: "config", "config.toml: unknown key `{path}` is ignored");
            }
        }
    }

    /// Unknown feature keys already warned about, for tests.
    pub fn warned_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.warned.lock().unwrap().iter().cloned().collect();
        keys.sort();
        keys
    }

    /// Reads a feature section into `T`, and returns the keys `T` didn't read.
    fn read_section<T: DeserializeOwned + Default>(
        &self,
        name: &str,
    ) -> anyhow::Result<(T, Vec<String>)> {
        let Some(table) = self.features.get(name) else {
            return Ok((T::default(), Vec::new()));
        };
        let mut ignored = Vec::new();
        let settings = serde_ignored::deserialize(toml::Value::Table(table.clone()), |path| {
            ignored.push(path.to_string());
        })
        .with_context(|| format!("invalid [features.{name}] in config.toml"))?;
        Ok((settings, ignored))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gates() {
        let config = Config::parse(
            r#"
            [features.wheel]
            guilds = [1]
            deny_channels = [10]

            [features.chat]
            enabled = false
            "#,
        )
        .unwrap();

        let wheel = config.gate("wheel");
        let guild = Some(GuildId::new(1));
        assert!(wheel.allows(guild, ChannelId::new(11), None));
        assert!(!wheel.allows(guild, ChannelId::new(10), None));
        assert!(!wheel.allows(Some(GuildId::new(2)), ChannelId::new(11), None));
        assert!(!wheel.allows(None, ChannelId::new(11), None));
        // A thread (12) in the denied channel is denied too.
        assert!(!wheel.allows(guild, ChannelId::new(12), Some(ChannelId::new(10))));
        assert!(wheel.allows(guild, ChannelId::new(12), Some(ChannelId::new(11))));

        assert!(!config.gate("chat").allows(None, ChannelId::new(1), None));
        assert!(config.gate("unknown").allows(None, ChannelId::new(1), None));
    }

    #[test]
    fn threads_follow_their_channel() {
        let config = Config::parse(
            r#"
            [features.chat]
            channels = [10, 20]
            deny_channels = [21]
            "#,
        )
        .unwrap();
        let chat = config.gate("chat");
        let (here, other) = (Some(ChannelId::new(10)), Some(ChannelId::new(30)));
        // A thread is allowed when it or its channel is listed.
        assert!(chat.allows(None, ChannelId::new(11), here));
        assert!(chat.allows(None, ChannelId::new(20), other));
        assert!(!chat.allows(None, ChannelId::new(11), other));
        // Denied when either is denied, even if the other is listed.
        assert!(!chat.allows(None, ChannelId::new(21), here));
    }

    #[test]
    fn reads_the_ai_blocklist() {
        let config = Config::parse("admins = [1]\nai_blocklist = [5, 6]").unwrap();
        assert_eq!(config.ai_blocklist, vec![5, 6]);
        assert!(
            Config::parse("admins = [1]")
                .unwrap()
                .ai_blocklist
                .is_empty()
        );
    }

    #[test]
    fn warns_about_unknown_keys() {
        let config = Config::parse(
            r#"
            admins = [1]

            [features.chat]
            enable = false
            deny_channel = [1]

            [features.reminder]
            "#,
        )
        .unwrap();
        let warnings = config.startup_warnings(&["chat", "reminders"]);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings[0].contains("`features.chat.deny_channel`"));
        assert!(warnings[0].contains("`deny_channels`"));
        assert!(warnings[1].contains("`features.chat.enable`"));
        assert!(warnings[2].contains("[features.reminder]"));
        // The typo doesn't turn the feature off.
        assert!(config.gate("chat").enabled);

        // A key the feature's settings don't read either.
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Settings {
            #[allow(dead_code)]
            interval: u64,
        }
        let config =
            Config::parse("admins = [1]\n[features.x]\nenabled = true\nintervall = 5").unwrap();
        config.feature::<Settings>("x").unwrap();
        assert!(
            config
                .warned
                .lock()
                .unwrap()
                .contains("features.x.intervall")
        );
        assert!(config.startup_warnings(&["x"]).is_empty());
    }

    #[test]
    fn split_sections_warn_only_about_keys_no_part_reads() {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Faces {
            #[allow(dead_code)]
            faces_dir: String,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Moods {
            #[allow(dead_code)]
            timezone: String,
        }
        let config = Config::parse(
            "[features.memory]\nguilds = [1]\nfaces_dir = \"f\"\ntimezone = \"UTC\"\nfaces_dri = 1",
        )
        .unwrap();
        config.feature_part::<Faces>("memory").unwrap();
        config.feature_part::<Moods>("memory").unwrap();
        assert!(config.warned.lock().unwrap().is_empty());
        config.warn_unknown(
            "memory",
            &[
                config.ignored_by::<Faces>("memory"),
                config.ignored_by::<Moods>("memory"),
            ],
        );
        let warned = config.warned.lock().unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned.contains("features.memory.faces_dri"));
    }

    #[test]
    fn unknown_keys_anywhere_only_warn() {
        let config = Config::parse(
            r#"
            admin = [1]

            [logging]
            discord_levl = "info"

            [ai]
            provder = "claude"

            [ai.claude]
            modle = "x"

            [ai.openai]
            verbose = "high"
            "#,
        )
        .unwrap();
        let warnings = config.startup_warnings(&[]);
        for path in [
            "admin",
            "logging.discord_levl",
            "ai.provder",
            "ai.claude.modle",
            "ai.openai.verbose",
        ] {
            let warning = format!("config.toml: unknown key `{path}` is ignored");
            assert!(warnings.contains(&warning), "{path}: {warnings:?}");
        }
        // Plus one for `admins` being empty (the typo above left it so).
        assert_eq!(warnings.len(), 6, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("`admins` is empty")));
        // The keys that are right still count.
        assert_eq!(config.logging.log_level, "warn");
    }

    #[test]
    fn old_key_names_still_work() {
        let config =
            Config::parse("admins = [1]\n[logging]\ndiscord_channel = 5\ndiscord_level = \"info\"")
                .unwrap();
        assert_eq!(config.logging.log_channel, Some(5));
        assert_eq!(config.logging.log_level, "info");
        assert!(config.startup_warnings(&[]).is_empty());

        let config =
            Config::parse("admins = [1]\n[logging]\nlog_channel = 5\nlog_level = \"info\"")
                .unwrap();
        assert_eq!(config.logging.log_channel, Some(5));
        assert_eq!(config.logging.log_level, "info");
    }

    #[test]
    fn settings_the_ai_would_refuse_warn_at_startup() {
        let config = Config::parse(
            "admins = [1]\n[ai.claude]\neffort = \"mediun\"\n[ai.openai]\nverbosity = \"loud\"\n[ai.openai.jobs.mood]\neffort = \"max\"",
        )
        .unwrap();
        let warnings = config.startup_warnings(&[]);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(
            warnings[0].contains("ai.claude.effort = \"mediun\""),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("ai.openai.jobs.mood.effort"))
        );
        assert!(warnings.iter().any(|w| w.contains("ai.openai.verbosity")));
    }

    #[test]
    fn missing_file_warns() {
        let config = Config::load(Path::new("/nonexistent/config.toml")).unwrap();
        let warnings = config.startup_warnings(&[]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("not found"));
    }

    #[test]
    fn ai_provider() {
        use crate::ai::Provider;
        let default = Config::parse("").unwrap();
        assert_eq!(default.ai.provider, Provider::Openai);
        let claude = Config::parse("[ai]\nprovider = \"claude\"").unwrap();
        assert_eq!(claude.ai.provider, Provider::Claude);
        let gemini = Config::parse("[ai]\nprovider = \"gemini\"").unwrap();
        assert_eq!(gemini.ai.provider, Provider::Gemini);
        assert_eq!(gemini.ai.gemini.model, "gemini-4-neon");
        assert!(Config::parse("[ai]\nprovider = \"mistral\"").is_err());
    }

    #[test]
    fn feature_settings() {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Settings {
            interval: u64,
        }
        let config = Config::parse("[features.x]\nenabled = true\ninterval = 5").unwrap();
        assert_eq!(config.feature::<Settings>("x").unwrap().interval, 5);
        assert_eq!(config.feature::<Settings>("y").unwrap().interval, 0);
    }

    #[test]
    fn example_config_parses() {
        let config = Config::parse(include_str!("../../config.example.toml")).unwrap();
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
    }

    #[test]
    fn pages_config_resolves_top_level_and_falls_back_to_legacy_feature_keys() {
        // Legacy `[features.sandbox]` keys work transparently when `[pages]` is omitted.
        let legacy = Config::parse(
            r#"
            [features.sandbox]
            pages_dir = "/srv/legacy-pages"
            pages_base_url = "https://legacy.example.com"
            page_ttl_days = 14
            max_page_bytes = 2097152
            "#,
        )
        .unwrap();
        let resolved = legacy.resolved_pages();
        assert_eq!(resolved.pages_dir, "/srv/legacy-pages");
        assert_eq!(resolved.pages_base_url, "https://legacy.example.com");
        assert_eq!(resolved.page_ttl_days, 14);
        assert_eq!(resolved.max_page_bytes, 2_097_152);
        assert!(legacy.has_pages());

        // Top-level `[pages]` overrides legacy keys, while omitted keys still fall back.
        let mixed = Config::parse(
            r#"
            [pages]
            pages_dir = "/srv/unified-pages"
            page_ttl_days = 60

            [features.sandbox]
            enabled = false
            pages_dir = "/srv/old-pages"
            pages_base_url = "https://sandbox-fallback.example.com"

            [features.antigravity]
            enabled = false
            max_page_bytes = 4194304
            "#,
        )
        .unwrap();
        let resolved = mixed.resolved_pages();
        assert_eq!(resolved.pages_dir, "/srv/unified-pages");
        assert_eq!(
            resolved.pages_base_url,
            "https://sandbox-fallback.example.com"
        );
        assert_eq!(resolved.page_ttl_days, 60);
        assert_eq!(resolved.max_page_bytes, 4_194_304);
        // Even with both features disabled, `[pages]` keeps cleanup active.
        assert!(mixed.has_pages());

        // When `[pages]` is unset and both page-using features are disabled, cleanup stays off.
        let disabled = Config::parse(
            r#"
            [features.sandbox]
            enabled = false
            [features.antigravity]
            enabled = false
            "#,
        )
        .unwrap();
        assert!(!disabled.has_pages());
        let defs = disabled.resolved_pages();
        assert_eq!(defs.pages_dir, crate::util::pages::DEFAULT_PAGES_DIR);
        assert_eq!(
            defs.pages_base_url,
            crate::util::pages::DEFAULT_PAGES_BASE_URL
        );
    }

    #[test]
    fn sandbox_config_defaults_and_clamps_pool_size() {
        let defaults = Config::parse("").unwrap();
        assert!(defaults.sandbox.warm_kokoro);
        assert_eq!(defaults.sandbox.warm_pool_size, 1);
        assert_eq!(defaults.sandbox.warm_idle_secs, 900);

        let custom = Config::parse(
            r#"
            [sandbox]
            warm_kokoro = false
            warm_pool_size = 99
            warm_idle_secs = 1800
            "#,
        )
        .unwrap();
        assert!(!custom.sandbox.warm_kokoro);
        assert_eq!(custom.sandbox.warm_pool_size, 4);
        assert_eq!(custom.sandbox.warm_idle_secs, 1800);
        assert!(custom.warnings.is_empty(), "{:?}", custom.warnings);
    }
}
