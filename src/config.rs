//! Effective configuration resolved from layered TOML + CLI overrides.
//!
//! Precedence (lowest to highest): built-in defaults < the view saved by the last
//! review (applied by the caller, see [`crate::state`]) < global
//! `~/.config/revu/config.toml` < repo-local `.revu/config.toml` < CLI flags.
//! The TOML keys are `theme`, `mode`, `vcs`, `line_numbers`, `wrap_lines`,
//! `hunk_headers`, `transparent_background`, `live`, `live_interval_ms`, and
//! `[custom_theme]`. The repo-local file may be a stranger's, so it cannot set colors.
//!
//! The merge core ([`resolve`]) is pure — it takes the layer texts as strings —
//! so precedence is unit-tested without touching the filesystem.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::vcs::git::GitAdapter;
use crate::vcs::VcsAdapter;

/// Default live auto-refresh cadence in milliseconds (1s). The single source of
/// truth for the `live_interval_ms` default.
pub const DEFAULT_LIVE_INTERVAL_MS: u64 = 1000;
pub const MIN_LIVE_INTERVAL_MS: u64 = 250;
/// Longer than this is not live, whatever the status bar says.
pub const MAX_LIVE_INTERVAL_MS: u64 = 60_000;

/// Fully-resolved configuration the rest of the app consumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Color theme name: `auto` or one of [`crate::theme::catalog`]. Default "auto".
    pub theme: String,
    /// Layout: `auto`, `split`, `stack` (or `unified`), or `vertical`. Default
    /// "stack" — revu opens the unified view; the `m` key switches.
    pub mode: String,
    /// Show a line-number gutter. Default true.
    pub line_numbers: bool,
    /// Wrap long lines instead of truncating. Default false.
    pub wrap_lines: bool,
    /// Show `@@ ... @@` hunk headers. Default true.
    pub hunk_headers: bool,
    /// Use the terminal's background instead of the theme's. Default false.
    pub transparent_background: bool,
    /// Preferred VCS backend (e.g. "git"). Parsed only: git is the only one so far.
    pub vcs: Option<String>,
    /// Colors that change the theme.
    pub custom_theme: Option<CustomTheme>,
    /// Auto-refresh the diff while editing (working-tree/staged sources only).
    /// Master switch; the per-source default still decides which sources poll.
    /// Default true.
    pub live: bool,
    /// Live auto-refresh cadence in milliseconds. Default
    /// [`DEFAULT_LIVE_INTERVAL_MS`].
    pub live_interval_ms: u64,
    /// Which of the settings that revu remembers a config file sets.
    pub set_in_file: SetInFile,
}

/// Which of the settings that revu remembers from the last review
/// ([`crate::state`]) a config file sets. Those start as written there every time:
/// the remembered value is neither used nor replaced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SetInFile {
    pub line_numbers: bool,
    pub wrap_lines: bool,
    pub hunk_headers: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: "auto".to_string(),
            mode: "stack".to_string(),
            line_numbers: true,
            wrap_lines: false,
            hunk_headers: true,
            transparent_background: false,
            vcs: None,
            custom_theme: None,
            live: true,
            live_interval_ms: DEFAULT_LIVE_INTERVAL_MS,
            set_in_file: SetInFile::default(),
        }
    }
}

/// A user-defined theme (`[custom_theme]`), which
/// [`resolve_theme`](crate::theme::resolve_theme) applies. `base`/`label` are
/// reserved keys; every other top-level string key under `[custom_theme]` is a UI
/// color and flattens into `colors`, while `[custom_theme.syntax]` holds the
/// per-token syntax colors.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CustomTheme {
    pub base: Option<String>,
    pub label: Option<String>,
    pub syntax: Option<BTreeMap<String, String>>,
    /// UI color keys (`added`, `removed`, ...) captured verbatim.
    #[serde(flatten)]
    pub colors: BTreeMap<String, String>,
}

/// One TOML layer, every field optional so "unset" cleanly defers to the layer
/// below it.
//
// Unknown keys are intentionally tolerated (serde's default): a config may
// carry keys this version of revu doesn't model, so extra keys are ignored rather
// than rejected.
#[derive(Debug, Default, Deserialize)]
struct PartialConfig {
    theme: Option<String>,
    mode: Option<String>,
    vcs: Option<String>,
    line_numbers: Option<bool>,
    wrap_lines: Option<bool>,
    hunk_headers: Option<bool>,
    // The camelCase spelling is accepted too.
    #[serde(alias = "transparentBackground")]
    transparent_background: Option<bool>,
    custom_theme: Option<CustomTheme>,
    live: Option<bool>,
    live_interval_ms: Option<u64>,
}

/// CLI-supplied overrides, applied last (highest precedence). A `None` field
/// means the flag was not passed and the lower layers decide.
#[derive(Debug, Clone, Default)]
pub struct ConfigOverrides {
    pub theme: Option<String>,
    pub mode: Option<String>,
    pub line_numbers: Option<bool>,
    pub wrap_lines: Option<bool>,
    pub hunk_headers: Option<bool>,
    pub live: Option<bool>,
    /// Where to save the review's comments (`--comments`). Not a config key: it
    /// belongs to one review, and rides along with the other per-run flags.
    pub comments: Option<PathBuf>,
}

impl Config {
    /// Read the real config files and resolve. Missing files are fine (their
    /// layer is simply absent); malformed TOML returns a clear error so the
    /// caller can report it cleanly before entering the terminal UI.
    pub fn load(overrides: &ConfigOverrides) -> Result<Config> {
        let global = global_config_path().and_then(|p| fs::read_to_string(p).ok());
        let repo = read_repo_config(&repo_config_path());
        resolve(global.as_deref(), repo.as_deref(), overrides)
    }
}

/// Pure resolver: merge the (optional) global and repo TOML layers over the
/// defaults, then apply the CLI overrides. Tested exhaustively with in-memory
/// strings.
pub fn resolve(
    global_toml: Option<&str>,
    repo_toml: Option<&str>,
    overrides: &ConfigOverrides,
) -> Result<Config> {
    let mut cfg = Config::default();

    let parse = |text: Option<&str>, source| -> Result<PartialConfig> {
        toml::from_str(text.unwrap_or_default())
            .with_context(|| format!("malformed {source} config TOML"))
    };
    apply_partial(&mut cfg, parse(global_toml, "global")?);
    // With the colors of a stranger, code could look like the background.
    let repo = PartialConfig {
        theme: None,
        transparent_background: None,
        custom_theme: None,
        ..parse(repo_toml, "repo-local")?
    };
    apply_partial(&mut cfg, repo);

    // CLI overrides win over every file layer.
    if let Some(v) = &overrides.theme {
        cfg.theme = v.clone();
        if let Some(custom) = cfg.custom_theme.as_mut() {
            custom.base = None;
        }
    }
    if let Some(v) = &overrides.mode {
        cfg.mode = v.clone();
    }
    if let Some(v) = overrides.line_numbers {
        cfg.line_numbers = v;
    }
    if let Some(v) = overrides.wrap_lines {
        cfg.wrap_lines = v;
    }
    if let Some(v) = overrides.hunk_headers {
        cfg.hunk_headers = v;
    }
    if let Some(v) = overrides.live {
        cfg.live = v;
    }

    if cfg.live_interval_ms < MIN_LIVE_INTERVAL_MS {
        bail!("live_interval_ms must be at least {MIN_LIVE_INTERVAL_MS}");
    }
    cfg.live_interval_ms = cfg.live_interval_ms.min(MAX_LIVE_INTERVAL_MS);

    Ok(cfg)
}

/// Overlay a parsed layer onto `cfg`: only keys present in the layer override.
fn apply_partial(cfg: &mut Config, p: PartialConfig) {
    if let Some(v) = p.theme {
        cfg.theme = v;
    }
    if let Some(v) = p.mode {
        cfg.mode = v;
    }
    if let Some(v) = p.vcs {
        cfg.vcs = Some(v);
    }
    if let Some(v) = p.line_numbers {
        cfg.line_numbers = v;
        cfg.set_in_file.line_numbers = true;
    }
    if let Some(v) = p.wrap_lines {
        cfg.wrap_lines = v;
        cfg.set_in_file.wrap_lines = true;
    }
    if let Some(v) = p.hunk_headers {
        cfg.hunk_headers = v;
        cfg.set_in_file.hunk_headers = true;
    }
    if let Some(v) = p.transparent_background {
        cfg.transparent_background = v;
    }
    if let Some(v) = p.custom_theme {
        cfg.custom_theme = Some(v);
    }
    if let Some(v) = p.live {
        cfg.live = v;
    }
    if let Some(v) = p.live_interval_ms {
        cfg.live_interval_ms = v;
    }
}

/// `$XDG_CONFIG_HOME/revu` else `$HOME/.config/revu`. `None` if neither env var
/// is set (e.g. a stripped environment) — callers then skip that layer.
pub(crate) fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|base| base.join("revu"))
}

fn global_config_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("config.toml"))
}

/// `.revu/config.toml` at the repository root, falling back to the current
/// directory when not inside a repo (e.g. `revu pager` on an arbitrary diff).
fn repo_config_path() -> PathBuf {
    let root = GitAdapter::new()
        .repo_root()
        .unwrap_or_else(|_| PathBuf::from("."));
    root.join(".revu").join("config.toml")
}

/// Far more than any real config needs.
const MAX_REPO_CONFIG_BYTES: u64 = 1024 * 1024;

/// Read the repository's config, which may come from a stranger: as a link to an
/// endless device or a pipe it would fill the memory or wait forever.
fn read_repo_config(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_REPO_CONFIG_BYTES {
        return None;
    }
    let mut text = String::new();
    let file = fs::File::open(path).ok()?;
    file.take(MAX_REPO_CONFIG_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_regular_file_of_sane_size_is_a_repo_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "theme = \"nord\"\n").unwrap();
        assert_eq!(read_repo_config(&path).unwrap(), "theme = \"nord\"\n");
        fs::write(&path, "#".repeat(MAX_REPO_CONFIG_BYTES as usize + 1)).unwrap();
        assert_eq!(read_repo_config(&path), None);
        #[cfg(unix)]
        {
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink("/dev/zero", &path).unwrap();
            assert_eq!(read_repo_config(&path), None);
        }
    }

    #[test]
    fn defaults_when_no_layers_present() {
        let cfg = resolve(None, None, &ConfigOverrides::default()).unwrap();
        assert_eq!(cfg, Config::default());
        assert_eq!(cfg.theme, "auto");
        assert_eq!(cfg.mode, "stack");
        assert!(cfg.line_numbers);
        assert!(!cfg.wrap_lines);
        assert!(cfg.hunk_headers);
        assert!(!cfg.transparent_background);
        // Live auto-refresh defaults: on, 1s cadence.
        assert!(cfg.live);
        assert_eq!(cfg.live_interval_ms, DEFAULT_LIVE_INTERVAL_MS);
    }

    #[test]
    fn live_settings_layer_and_override() {
        // Global sets both; repo flips the interval; CLI forces live off last.
        let global = "live = true\nlive_interval_ms = 2000\n";
        let repo = "live_interval_ms = 500\n";
        let cfg = resolve(Some(global), Some(repo), &ConfigOverrides::default()).unwrap();
        assert!(cfg.live, "repo did not touch live, global's true stands");
        assert_eq!(cfg.live_interval_ms, 500, "repo overrides global interval");

        // --no-live (overrides.live = Some(false)) beats the file layers.
        let overrides = ConfigOverrides {
            live: Some(false),
            ..Default::default()
        };
        let cfg = resolve(Some(global), Some(repo), &overrides).unwrap();
        assert!(!cfg.live, "CLI --no-live wins over config");
        assert_eq!(cfg.live_interval_ms, 500);
    }

    #[test]
    fn zero_live_interval_is_rejected() {
        let err = resolve(
            None,
            Some("live_interval_ms = 0\n"),
            &ConfigOverrides::default(),
        )
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("live_interval_ms must be at least 250"));
        assert!(resolve(
            None,
            Some("live_interval_ms = 249\n"),
            &ConfigOverrides::default()
        )
        .is_err());
        assert_eq!(
            resolve(
                None,
                Some("live_interval_ms = 250\n"),
                &ConfigOverrides::default()
            )
            .unwrap()
            .live_interval_ms,
            250
        );
    }

    #[test]
    fn a_long_live_interval_is_shortened() {
        let repo = format!("live_interval_ms = {}\n", i64::MAX);
        let cfg = resolve(None, Some(&repo), &ConfigOverrides::default()).unwrap();
        assert_eq!(cfg.live_interval_ms, MAX_LIVE_INTERVAL_MS);
    }

    #[test]
    fn default_mode_is_stack() {
        // revu defaults to the unified (stack) layout; "auto"/"split" remain
        // selectable via config or `--mode`.
        assert_eq!(Config::default().mode, "stack");
        let cfg = resolve(None, None, &ConfigOverrides::default()).unwrap();
        assert_eq!(cfg.mode, "stack");
    }

    #[test]
    fn global_only_overrides_defaults() {
        let global = "line_numbers = false\ntheme = \"dark\"\n";
        let cfg = resolve(Some(global), None, &ConfigOverrides::default()).unwrap();
        assert!(!cfg.line_numbers);
        assert_eq!(cfg.theme, "dark");
        // Untouched keys keep their defaults.
        assert!(cfg.hunk_headers);
    }

    #[test]
    fn repo_overrides_global() {
        let global = "line_numbers = false\nwrap_lines = false\n";
        let repo = "line_numbers = true\n";
        let cfg = resolve(Some(global), Some(repo), &ConfigOverrides::default()).unwrap();
        // repo flips line_numbers back on; wrap_lines (global-only) stays false.
        assert!(cfg.line_numbers);
        assert!(!cfg.wrap_lines);
    }

    /// A branch can bring its own file, and must not get to paint code invisible.
    #[test]
    fn a_repository_cannot_set_colors() {
        let colors = |theme, added| {
            format!(
                "theme = \"{theme}\"\ntransparent_background = true\n\
                 [custom_theme]\nadded = \"{added}\"\n"
            )
        };
        let repo = format!("wrap_lines = true\n{}", colors("dracula", "#000000"));
        let cfg = resolve(None, Some(&repo), &ConfigOverrides::default()).unwrap();
        let expected = Config {
            wrap_lines: true,
            set_in_file: SetInFile {
                wrap_lines: true,
                ..SetInFile::default()
            },
            ..Config::default()
        };
        assert_eq!(cfg, expected);

        // The reader's own stay in place.
        let own = colors("nord", "#00ff00");
        let with_repo = resolve(Some(&own), Some(&repo), &ConfigOverrides::default()).unwrap();
        let without = resolve(Some(&own), None, &ConfigOverrides::default()).unwrap();
        assert_eq!(with_repo.theme, "nord");
        assert_eq!(with_repo.custom_theme, without.custom_theme);
    }

    #[test]
    fn settings_from_either_file_count_as_set_there_but_flags_do_not() {
        let global = "line_numbers = true\n";
        let repo = "wrap_lines = false\n";
        let overrides = ConfigOverrides {
            hunk_headers: Some(false),
            ..Default::default()
        };
        let cfg = resolve(Some(global), Some(repo), &overrides).unwrap();
        // Both files repeat the default, which counts too.
        let expected = SetInFile {
            line_numbers: true,
            wrap_lines: true,
            hunk_headers: false,
        };
        assert_eq!(cfg.set_in_file, expected);
    }

    #[test]
    fn cli_overrides_repo() {
        let global = "line_numbers = true\n";
        let repo = "line_numbers = true\nhunk_headers = true\n";
        let overrides = ConfigOverrides {
            line_numbers: Some(false),
            hunk_headers: Some(false),
            theme: Some("solarized".to_string()),
            ..Default::default()
        };
        let cfg = resolve(Some(global), Some(repo), &overrides).unwrap();
        assert!(!cfg.line_numbers);
        assert!(!cfg.hunk_headers);
        assert_eq!(cfg.theme, "solarized");
    }

    #[test]
    fn cli_theme_suppresses_custom_base_but_keeps_overrides() {
        let own = "theme = \"dark\"\n[custom_theme]\nbase = \"dracula\"\nadded = \"#010203\"\n";
        let overrides = ConfigOverrides {
            theme: Some("nord".to_string()),
            ..ConfigOverrides::default()
        };
        let cfg = resolve(Some(own), None, &overrides).unwrap();
        assert_eq!(cfg.theme, "nord");
        let custom = cfg.custom_theme.expect("custom overlay preserved");
        assert_eq!(custom.base, None);
        assert_eq!(
            custom.colors.get("added").map(String::as_str),
            Some("#010203")
        );
    }

    #[test]
    fn config_keys_are_parsed() {
        // A representative config covering the display and custom-theme keys.
        let toml = "\
theme = \"auto\"
mode = \"auto\"
vcs = \"git\"
line_numbers = false
wrap_lines = true
hunk_headers = false
transparent_background = true

[custom_theme]
base = \"dark\"
label = \"mine\"
added = \"#00ff00\"
removed = \"#ff0000\"

[custom_theme.syntax]
keyword = \"#ff00ff\"
";
        let cfg = resolve(Some(toml), None, &ConfigOverrides::default()).unwrap();
        assert_eq!(cfg.vcs.as_deref(), Some("git"));
        assert!(!cfg.line_numbers);
        assert!(cfg.wrap_lines);
        assert!(!cfg.hunk_headers);
        assert!(cfg.transparent_background);

        let ct = cfg.custom_theme.expect("custom_theme parsed");
        assert_eq!(ct.base.as_deref(), Some("dark"));
        assert_eq!(ct.label.as_deref(), Some("mine"));
        // Non-reserved UI keys flatten into `colors`.
        assert_eq!(ct.colors.get("added").map(String::as_str), Some("#00ff00"));
        assert_eq!(
            ct.colors.get("removed").map(String::as_str),
            Some("#ff0000")
        );
        // Reserved keys do NOT leak into `colors`.
        assert!(!ct.colors.contains_key("base"));
        assert!(!ct.colors.contains_key("label"));
        // Syntax sub-table is parsed separately.
        let syntax = ct.syntax.expect("syntax table parsed");
        assert_eq!(syntax.get("keyword").map(String::as_str), Some("#ff00ff"));
    }

    #[test]
    fn malformed_toml_is_an_error() {
        let err = resolve(
            Some("this is = = not toml"),
            None,
            &ConfigOverrides::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("malformed"),
            "expected a clear malformed-config error, got: {err}"
        );
    }

    #[test]
    fn unknown_keys_are_tolerated() {
        // A config may have keys revu doesn't model.
        // Unknown keys are ignored, and the keys we DO model still apply.
        let cfg = resolve(
            Some(
                "line_numbers = false\nwatch = true\nexclude_untracked = false\nagent_notes = true\n",
            ),
            None,
            &ConfigOverrides::default(),
        )
        .expect("a config with unmodeled keys should load, ignoring them");
        assert!(!cfg.line_numbers);
    }

    #[test]
    fn transparent_background_camelcase_alias() {
        let cfg = resolve(
            Some("transparentBackground = true\n"),
            None,
            &ConfigOverrides::default(),
        )
        .unwrap();
        assert!(cfg.transparent_background);
    }
}
