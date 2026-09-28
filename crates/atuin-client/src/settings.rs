use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use atuin_common::path::{AbsPathBuf, ExpandError, PathAnchor, PathExt, RelativeTo, ShellExpanded};
use atuin_common::secrets::BuiltinSecrets;
// `AsDuration` is deprecated.
#[allow(deprecated)]
use atuin_common::time::{AsDuration, DurationSchema, Seconds};
use atuin_common::userio;
use atuin_domain::record::HostId;
use clap::ValueEnum;
use config::builder::DefaultState;
use config::{Config, ConfigBuilder, Environment, File as ConfigFile, FileFormat};
use crossterm::style::Color;
use eyre::{Context, Result, eyre};
use fs_err::{File, create_dir_all};
use jiff::civil::DateTime;
use jiff::tz::Offset;
use jiff::{Timestamp, ZonedDateTime};
use regex::RegexSet;
use schemars::JsonSchema;
use secrecy::SecretString;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use thiserror::Error;
use tokio::sync::OnceCell;
use tracing::instrument;
use url::Url;

use self::aliases::CanonicalAliases;
pub use self::unknown_keys::UnknownKeys;
use self::unknown_keys::{Checked, Renamed};

static EXAMPLE_CONFIG: &str = include_str!("../config.toml");

mod aliases;
pub mod daemon;
mod db_location;
#[cfg(feature = "desktop-capture")]
pub mod desktop_capture;
pub mod disk_usage_limit;
pub mod interrupt;
mod kv;
mod logs;
pub mod meta;
pub mod output;
mod scripts;
pub mod security;
pub mod shells;
pub mod sync;
pub mod threads;
mod unknown_keys;
pub mod watcher;

pub use daemon::Daemon;
pub use db_location::DbLocation;
#[cfg(feature = "desktop-capture")]
pub use desktop_capture::{AppSelection, Apps, DesktopCapture, PrivateWindows};
pub use disk_usage_limit::{DiskUsageLimit, DiskUsageLimitParseError};
pub use interrupt::Interrupt;
pub use logs::{LogConfig, Logs};
use output::OutputCaptureConfig;
pub use output::{CaptureLimits, CommandFilter, OutputCapture};
pub use security::Security;
pub use shells::Shells;
pub use sync::SyncMode;
pub use threads::{AiSessionFilterMode, AiSessionResume, Threads};

/// Default sync address for Atuin's hosted service, parsed once.
pub static DEFAULT_SYNC_URL: LazyLock<Url> =
    LazyLock::new(|| Url::parse("https://api.atuin.sh").expect("default sync address is valid"));

/// Default Hub web/API endpoint for Atuin's hosted service, parsed once.
pub static DEFAULT_HUB_URL: LazyLock<Url> =
    LazyLock::new(|| Url::parse("https://hub.atuin.sh").expect("default hub endpoint is valid"));

/// The directory holding `config.toml`, which relative paths in it resolve against.
struct ConfigDir;

impl PathAnchor for ConfigDir {
    fn dir() -> std::io::Result<AbsPathBuf> {
        let mut path = atuin_common::dirs::config_path("config.toml");
        path.pop();
        // A relative `ATUIN_CONFIG_DIR` is relative to the working directory, like the config.toml
        // read from it.
        AbsPathBuf::from_current_dir(path)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchMode {
    Prefix,
    FullText,
    Fuzzy,
    DaemonFuzzy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, ValueEnum, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RequestedSearchMode {
    Prefix,
    #[clap(alias("full-text"))]
    Fulltext,
    Fuzzy,
    DaemonFuzzy,
    /// Removed: falls back to [`Self::Fuzzy`] but shows a warning.
    #[clap(hide = true)]
    #[schemars(skip)]
    Skim,
}

impl RequestedSearchMode {
    /// Return the actual search mode that will be used.
    ///
    /// Not all requested modes are supported; this method returns the closest supported mode for
    /// the given requested mode.
    #[must_use]
    pub fn effective_mode(self) -> SearchMode {
        match self {
            Self::Prefix => SearchMode::Prefix,
            Self::Fulltext => SearchMode::FullText,
            Self::Fuzzy | Self::Skim => SearchMode::Fuzzy,
            Self::DaemonFuzzy => SearchMode::DaemonFuzzy,
        }
    }
}

impl From<RequestedSearchMode> for SearchMode {
    fn from(requested: RequestedSearchMode) -> Self {
        requested.effective_mode()
    }
}

impl SearchMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prefix => "PREFIX",
            Self::FullText => "FULLTXT",
            Self::Fuzzy => "FUZZY",
            Self::DaemonFuzzy => "DAEMON",
        }
    }

    #[must_use]
    pub fn next(self, settings: &Settings) -> Self {
        match self {
            Self::Prefix => Self::FullText,
            // if the user is using daemon-fuzzy, we go to daemon-fuzzy
            Self::FullText if settings.active_search_mode() == Self::DaemonFuzzy => {
                Self::DaemonFuzzy
            }
            // otherwise fuzzy.
            Self::FullText => Self::Fuzzy,
            Self::Fuzzy | Self::DaemonFuzzy => Self::Prefix,
        }
    }
}

#[derive(Copy, Clone, Debug, Deserialize, PartialEq, Eq, ValueEnum, Serialize, JsonSchema)]
pub enum FilterMode {
    #[serde(rename = "global")]
    Global = 0,

    #[serde(rename = "host")]
    Host = 1,

    #[serde(rename = "session")]
    Session = 2,

    #[serde(rename = "directory")]
    Directory = 3,

    #[serde(rename = "workspace")]
    Workspace = 4,

    #[serde(rename = "session-preload")]
    SessionPreload = 5,
}

impl FilterMode {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Global => "GLOBAL",
            Self::Host => "HOST",
            Self::Session => "SESSION",
            Self::Directory => "DIRECTORY",
            Self::Workspace => "WORKSPACE",
            Self::SessionPreload => "SESSION+",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Copy, Serialize, JsonSchema)]
pub enum ExitMode {
    #[serde(rename = "return-original")]
    ReturnOriginal,

    #[serde(rename = "return-query")]
    ReturnQuery,
}

// FIXME: Can use upstream Dialect enum if https://github.com/stevedonovan/chrono-english/pull/16 is merged
// FIXME: Above PR was merged, but dependency was changed to interim (fork of chrono-english) in the ... interim
#[derive(Clone, Debug, Default, Deserialize, Copy, Serialize, JsonSchema)]
pub enum Dialect {
    #[default]
    #[serde(rename = "us")]
    Us,

    #[serde(rename = "uk")]
    Uk,
}

impl From<Dialect> for interim::Dialect {
    fn from(d: Dialect) -> Self {
        match d {
            Dialect::Uk => Self::Uk,
            Dialect::Us => Self::Us,
        }
    }
}

/// Errors returned by [`Dialect::parse_date`].
#[derive(Debug, thiserror::Error)]
pub enum ParseDateError {
    #[error(transparent)]
    Unrecognized(#[from] interim::DateError),
    #[error("the date is out of range")]
    OutOfRange,
}

impl Dialect {
    /// Read an informal date such as `yesterday 3pm` or `2 weeks ago`, relative to `now` and in
    /// its time zone unless the text carries an explicit offset.
    ///
    /// A date or clock time (`2026-07-01`, `yesterday 3pm`) is read in the zone on that date, so
    /// one across a DST change from today still means its local time. A span (`3 hours ago`) is
    /// measured exactly from `now`.
    pub fn parse_date(
        self,
        text: &str,
        now: &ZonedDateTime,
    ) -> Result<ZonedDateTime, ParseDateError> {
        // interim works in one fixed offset. It builds a date or clock time from wall-clock
        // fields at that offset, and a span or an explicit offset by moving the instant. Read at
        // two offsets a second apart, only a wall-clock result moves, and that one is resolved
        // in the zone on its own date instead of at today's offset.
        let offset = now.offset().seconds();
        let nudged = if offset < Offset::MAX.seconds() {
            offset + 1
        } else {
            offset - 1
        };
        let at = self.parse_at(text, now.timestamp(), offset)?;
        let nudged = self.parse_at(text, now.timestamp(), nudged)?;

        if at.unix_timestamp_nanos() == nudged.unix_timestamp_nanos() {
            let at = Timestamp::from_nanosecond(at.unix_timestamp_nanos())
                .map_err(|_| ParseDateError::OutOfRange)?;
            return Ok(at.to_zoned_datetime(now.time_zone().clone()));
        }

        let wall = DateTime::new(
            i16::try_from(at.year()).map_err(|_| ParseDateError::OutOfRange)?,
            u8::from(at.month()).cast_signed(),
            at.day().cast_signed(),
            at.hour().cast_signed(),
            at.minute().cast_signed(),
            at.second().cast_signed(),
            i32::try_from(at.nanosecond()).map_err(|_| ParseDateError::OutOfRange)?,
        )
        .map_err(|_| ParseDateError::OutOfRange)?;
        wall.to_zoned_datetime(now.time_zone().clone()).map_err(|_| ParseDateError::OutOfRange)
    }

    /// `text` as interim reads it against `now`, at `offset` seconds east of UTC.
    fn parse_at(
        self,
        text: &str,
        now: Timestamp,
        offset: i32,
    ) -> Result<time::OffsetDateTime, ParseDateError> {
        let offset =
            time::UtcOffset::from_whole_seconds(offset).map_err(|_| ParseDateError::OutOfRange)?;
        let now = time::OffsetDateTime::from_unix_timestamp_nanos(now.as_nanosecond())
            .map_err(|_| ParseDateError::OutOfRange)?
            .to_offset(offset);
        Ok(interim::parse_date_string(text, now, self.into())?)
    }
}

use atuin_common::time::TimeZoneSpec;

#[derive(Clone, Debug, Deserialize, Copy, Serialize, JsonSchema)]
pub enum Style {
    #[serde(rename = "auto")]
    Auto,

    #[serde(rename = "full")]
    Full,

    #[serde(rename = "compact")]
    Compact,
}

#[derive(Clone, Debug, Deserialize, Copy, PartialEq, Eq, Serialize, JsonSchema)]
pub enum UpdateChannel {
    /// Stable releases only.
    #[serde(rename = "stable")]
    Stable,

    /// Prerelease builds, plus stable releases once they overtake the latest
    /// prerelease.
    #[serde(rename = "nightly")]
    Nightly,
}

#[derive(Clone, Debug, Deserialize, Copy, Serialize, JsonSchema)]
pub enum WordJumpMode {
    #[serde(rename = "emacs")]
    Emacs,

    #[serde(rename = "subl")]
    Subl,
}

#[derive(Clone, Debug, Deserialize, Copy, PartialEq, Eq, ValueEnum, Serialize, JsonSchema)]
pub enum KeymapMode {
    #[serde(rename = "emacs")]
    Emacs,

    #[serde(rename = "vim-normal")]
    VimNormal,

    #[serde(rename = "vim-insert")]
    VimInsert,

    #[serde(rename = "auto")]
    Auto,
}

impl KeymapMode {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Emacs => "EMACS",
            Self::VimNormal => "VIMNORMAL",
            Self::VimInsert => "VIMINSERT",
            Self::Auto => "AUTO",
        }
    }
}

// We want to translate the config to crossterm::cursor::SetCursorStyle, but
// the original type does not implement trait serde::Deserialize unfortunately.
// It seems impossible to implement Deserialize for external types when it is
// used in HashMap (https://stackoverflow.com/questions/67142663).  We instead
// define an adapter type.
#[derive(Clone, Debug, Deserialize, Copy, PartialEq, Eq, ValueEnum, Serialize, JsonSchema)]
pub enum CursorStyle {
    #[serde(rename = "default")]
    DefaultUserShape,

    #[serde(rename = "blink-block")]
    BlinkingBlock,

    #[serde(rename = "steady-block")]
    SteadyBlock,

    #[serde(rename = "blink-underline")]
    BlinkingUnderScore,

    #[serde(rename = "steady-underline")]
    SteadyUnderScore,

    #[serde(rename = "blink-bar")]
    BlinkingBar,

    #[serde(rename = "steady-bar")]
    SteadyBar,
}

impl CursorStyle {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DefaultUserShape => "DEFAULT",
            Self::BlinkingBlock => "BLINKBLOCK",
            Self::SteadyBlock => "STEADYBLOCK",
            Self::BlinkingUnderScore => "BLINKUNDERLINE",
            Self::SteadyUnderScore => "STEADYUNDERLINE",
            Self::BlinkingBar => "BLINKBAR",
            Self::SteadyBar => "STEADYBAR",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct Stats {
    /// Commands `atuin stats` strips from the front, such as `sudo`.
    #[serde(default = "Stats::common_prefix_default")]
    pub common_prefix: Vec<String>,
    /// Commands `atuin stats` counts with their subcommand, such as `kubectl get`.
    #[serde(default = "Stats::common_subcommands_default")]
    pub common_subcommands: Vec<String>,
    /// Commands `atuin stats` leaves out entirely.
    #[serde(default = "Stats::ignored_commands_default")]
    pub ignored_commands: Vec<String>,
}

impl Stats {
    fn common_prefix_default() -> Vec<String> {
        vec!["sudo", "doas"].into_iter().map(String::from).collect()
    }

    fn common_subcommands_default() -> Vec<String> {
        vec![
            "apt",
            "cargo",
            "composer",
            "dnf",
            "docker",
            "dotnet",
            "git",
            "go",
            "ip",
            "jj",
            "kubectl",
            "nix",
            "nmcli",
            "npm",
            "pecl",
            "pnpm",
            "podman",
            "port",
            "systemctl",
            "tmux",
            "yarn",
        ]
        .into_iter()
        .map(String::from)
        .collect()
    }

    fn ignored_commands_default() -> Vec<String> {
        vec![]
    }
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            common_prefix: Self::common_prefix_default(),
            common_subcommands: Self::common_subcommands_default(),
            ignored_commands: Self::ignored_commands_default(),
        }
    }
}

/// Sync protocol type for authentication.
///
/// This setting is primarily for development/testing. When not explicitly set,
/// the protocol is inferred from the sync_address:
/// - Default sync address (api.atuin.sh) → Hub protocol
/// - Custom sync address → Legacy protocol
///
/// Set explicitly to "hub" to use Hub authentication with a custom sync_address
/// (useful for local development against a Hub instance).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize, Default, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SyncProtocol {
    /// Use Hub authentication (Bearer token from Hub OAuth flow)
    Hub,
    /// Use legacy CLI authentication (Token from CLI register/login)
    Legacy,
    /// Infer from sync_address (default behavior)
    #[default]
    Auto,
}

/// Resolved authentication state for sync operations.
///
/// Determined at runtime by examining which tokens are available and what
/// server the client is configured to talk to. Operations use this to pick
/// the right auth header and endpoint style.
#[cfg(feature = "sync")]
#[derive(Debug, Clone)]
pub enum SyncAuth {
    /// Self-hosted Rust server. Uses `Authorization: Token <session>` and
    /// legacy endpoints.
    Legacy {
        token: SecretString,
    },
    /// Hub with a valid Hub API token (`atapi_*`). Uses
    /// `Authorization: Bearer <token>` and v0 endpoints.
    Hub {
        token: SecretString,
    },
    /// Targeting Hub but only has a CLI session token. Uses
    /// `Authorization: Token <session>` against compat/record endpoints.
    /// Sync, password change, and account deletion still work, but the user
    /// should be nudged to run `atuin login` for full Hub auth.
    HubViaCli {
        token: SecretString,
    },
    /// Not authenticated at all. Contains an actionable user-facing message.
    NotLoggedIn {
        reason: String,
    },
}

#[cfg(feature = "sync")]
impl SyncAuth {
    /// Convert into the auth token type used by the API client.
    ///
    /// Returns an error with an actionable message for `NotLoggedIn`.
    pub fn into_auth_token(self) -> Result<crate::api_client::AuthToken> {
        use crate::api_client::AuthToken;
        match self {
            Self::Legacy { token } => Ok(AuthToken::Token(token)),
            Self::Hub { token } => Ok(AuthToken::Bearer(token)),
            Self::HubViaCli { token } => Ok(AuthToken::Token(token)),
            Self::NotLoggedIn { reason } => Err(eyre!(reason)),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Default, Serialize, JsonSchema)]
pub struct Keys {
    /// Leave search when scrolling past the first or the last result.
    pub scroll_exits: bool,
    /// Leave search when moving left from the start of the query.
    pub exit_past_line_start: bool,
    /// Moving right from the end of the query puts the selection on the command line, as tab does.
    pub accept_past_line_end: bool,
    /// Moving left from the start of the query puts the selection on the command line, as tab does.
    pub accept_past_line_start: bool,
    /// Backspace on an empty query puts the selection on the command line, as tab does.
    pub accept_with_backspace: bool,
    /// The key that, with `ctrl`, starts a two-key shortcut. With `a`, `ctrl-a d` deletes the
    /// selection.
    pub prefix: String,
}

impl Keys {
    /// The standard default values for all `[keys]` options.
    /// These match the config defaults set in `builder_with_data_dir()`.
    #[must_use]
    pub fn standard_defaults() -> Self {
        Self {
            scroll_exits: true,
            exit_past_line_start: true,
            accept_past_line_end: true,
            accept_past_line_start: false,
            accept_with_backspace: false,
            prefix: "a".to_string(),
        }
    }

    /// Returns true if any value differs from the standard defaults.
    #[must_use]
    pub fn has_non_default_values(&self) -> bool {
        let d = Self::standard_defaults();
        self.scroll_exits != d.scroll_exits
            || self.exit_past_line_start != d.exit_past_line_start
            || self.accept_past_line_end != d.accept_past_line_end
            || self.accept_past_line_start != d.accept_past_line_start
            || self.accept_with_backspace != d.accept_with_backspace
            || self.prefix != d.prefix
    }
}

/// A single rule within a conditional keybinding config.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct KeyRuleConfig {
    /// Optional condition expression (e.g. "cursor-at-start", "input-empty && no-results").
    /// If absent, the rule always matches.
    #[serde(default)]
    pub when: Option<String>,
    /// The action to perform (e.g. "exit", "cursor-left", "accept").
    pub action: String,
}

/// A keybinding config value: either a simple action string or an ordered list of conditional rules.
#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum KeyBindingConfig {
    /// Simple unconditional binding: `"ctrl-c" = "return-original"`
    Simple(String),
    /// Conditional binding: `"left" = [{ when = "cursor-at-start", action = "exit" }, { action = "cursor-left" }]`
    Rules(Vec<KeyRuleConfig>),
}

/// Picks the variant from the value's type: a string is `Simple` and a list is `Rules`.
///
/// `#[serde(untagged)]` would copy the value into serde's internal buffer before trying each
/// variant. Fields that `KeyRuleConfig` skips would then bypass `serde_ignored`, so a misspelled
/// field in a rule would not appear in the unknown-key warning.
impl<'de> Deserialize<'de> for KeyBindingConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BindingVisitor;

        impl<'de> serde::de::Visitor<'de> for BindingVisitor {
            type Value = KeyBindingConfig;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an action string or a list of keybinding rules")
            }

            fn visit_str<E: serde::de::Error>(self, action: &str) -> Result<Self::Value, E> {
                Ok(KeyBindingConfig::Simple(action.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, action: String) -> Result<Self::Value, E> {
                Ok(KeyBindingConfig::Simple(action))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut rules = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(rule) = seq.next_element()? {
                    rules.push(rule);
                }
                Ok(KeyBindingConfig::Rules(rules))
            }
        }

        deserializer.deserialize_any(BindingVisitor)
    }
}

/// User-facing keymap configuration. Each mode maps key strings to bindings.
/// Keys present here override the defaults for that key; unmentioned keys keep defaults.
#[derive(Clone, Debug, Deserialize, Serialize, Default, JsonSchema)]
pub struct KeymapConfig {
    /// Key bindings for the emacs keymap.
    #[serde(default)]
    pub emacs: HashMap<String, KeyBindingConfig>,
    /// Key bindings for vim's normal mode.
    #[serde(default, rename = "vim-normal")]
    pub vim_normal: HashMap<String, KeyBindingConfig>,
    /// Key bindings for vim's insert mode.
    #[serde(default, rename = "vim-insert")]
    pub vim_insert: HashMap<String, KeyBindingConfig>,
    /// Key bindings for the inspector.
    #[serde(default)]
    pub inspector: HashMap<String, KeyBindingConfig>,
    /// Key bindings for the second key of a prefix shortcut.
    #[serde(default)]
    pub prefix: HashMap<String, KeyBindingConfig>,
}

impl KeymapConfig {
    /// Returns true if no keybinding overrides are configured in any mode.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.emacs.is_empty()
            && self.vim_normal.is_empty()
            && self.vim_insert.is_empty()
            && self.inspector.is_empty()
            && self.prefix.is_empty()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct Preview {
    /// How tall the preview is: `auto` fits the selection, `static` fits the longest command,
    /// `fixed` is always `max_preview_height`.
    pub strategy: PreviewStrategy,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct Theme {
    /// The theme: `default`, another built-in one such as `autumn`, or the name of a `.toml` file
    /// in `~/.atuin/themes/` without its extension.
    pub name: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema)]
pub struct PtyProxy {
    /// If enabled, `atuin init` emits shell code that re-execs the shell
    /// inside `atuin pty-proxy`, so no separate `atuin pty-proxy init` line
    /// is needed in shell config. Supported for bash, zsh, fish and nu on
    /// unix platforms.
    // The field has a config builder default, so `settings::aliases` must list this alias.
    #[serde(alias = "enable")]
    pub enabled: bool,
}

/// `[__debug__]`: settings kept out of the docs on purpose, for pointing Atuin Hub at a hub
/// other than Atuin's. Whether it's on, and what goes up, is the user's own `atuin.lua` to say
/// (see [`crate::lua_config`]).
#[cfg(feature = "octavo")]
#[derive(Clone, Debug, Default, Deserialize)]
pub struct DebugSettings {
    /// The gRPC address Atuin Hub uploads to, honored only while `sync_address` is a
    /// self-hosted hub.
    pub hub_address: Option<Url>,
    /// `atuin mcp` forwards thread tools to this MCP server. It is honored only while
    /// `sync_address` is a self-hosted hub.
    pub hub_mcp_address: Option<Url>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct Search {
    /// The filter modes that ctrl-r cycles through, in order. A mode left out can't be used.
    pub filters: Vec<FilterMode>,

    /// The weight of how recently a command last ran, in `daemon-fuzzy` ranking. `0` ignores it.
    pub recency_score_multiplier: f64,

    /// The weight of how often a command has run, in `daemon-fuzzy` ranking. `0` ignores it.
    pub frequency_score_multiplier: f64,

    /// The weight of recency and frequency together, against how well a command matches, in
    /// `daemon-fuzzy` ranking. `0` ranks by the match alone.
    pub frecency_score_multiplier: f64,

    /// Which shells' commands interactive search shows: `auto`, `all`, or a list such as
    /// `["bash", "zsh"]`.
    ///
    /// `auto` shows the commands of the shell that search runs in. It also shows commands that
    /// have no shell recorded, which a list includes with `""`.
    pub shells: Shells,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct Tmux {
    /// Open search in a tmux popup while inside tmux. `ATUIN_TMUX_POPUP=false` turns it off for
    /// one shell.
    ///
    /// iTerm2's tmux integration, `tmux -CC`, can't show the popup, and Atuin can't tell when it
    /// is in use. Leave this off there.
    pub enabled: bool,

    /// The width of the popup: a share of the terminal such as `80%`, or a number of columns.
    pub width: String,

    /// The height of the popup: a share of the terminal such as `60%`, or a number of rows.
    pub height: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct Mcp {
    /// Let agents send feedback to the Atuin team when this machine syncs automatically
    /// with Atuin Hub. Set this to `false` to disable the tool and its prompts.
    pub feedback: bool,
}

impl Default for Mcp {
    fn default() -> Self {
        Self { feedback: true }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RetiredAi {}

impl Default for Preview {
    fn default() -> Self {
        Self {
            strategy: PreviewStrategy::Auto,
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            name: "".to_string(),
        }
    }
}

impl Default for Search {
    fn default() -> Self {
        Self {
            filters: vec![
                FilterMode::Global,
                FilterMode::Host,
                FilterMode::Session,
                FilterMode::SessionPreload,
                FilterMode::Workspace,
                FilterMode::Directory,
            ],

            recency_score_multiplier: 1.0,
            frequency_score_multiplier: 1.0,
            frecency_score_multiplier: 1.0,
            shells: Default::default(),
        }
    }
}

impl Default for Tmux {
    fn default() -> Self {
        Self {
            enabled: false,
            width: "80%".to_string(),
            height: "60%".to_string(),
        }
    }
}

// The preview height strategy also takes max_preview_height into account.
#[derive(Clone, Debug, Deserialize, Copy, PartialEq, Eq, ValueEnum, Serialize, JsonSchema)]
pub enum PreviewStrategy {
    // Preview height is calculated for the length of the selected command.
    #[serde(rename = "auto")]
    Auto,

    // Preview height is calculated for the length of the longest command stored in the history.
    #[serde(rename = "static")]
    Static,

    // max_preview_height is used as fixed height.
    #[serde(rename = "fixed")]
    Fixed,
}

/// Column types available for the interactive search UI.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum UiColumnType {
    /// How long the command ran, such as `123ms`. It is 5 wide by default.
    Duration,
    /// How long ago the command ran, such as `59s ago`. It is 9 wide by default.
    Time,
    /// When the command ran, such as `2025-01-22 14:35`. It is 16 wide by default.
    Datetime,
    /// The directory the command ran in. It is 20 wide by default.
    Directory,
    /// The host the command ran on. It is 15 wide by default.
    Host,
    /// The user who ran the command. It is 10 wide by default.
    User,
    /// The command's exit code. It is 3 wide by default, or 11 on Windows.
    Exit,
    /// The command itself. It expands to fill the space left by default.
    Command,
}

impl UiColumnType {
    /// Returns the default width for this column type (in characters).
    /// The Command column returns 0 as it expands to fill remaining space.
    #[must_use]
    pub fn default_width(&self) -> u16 {
        match self {
            Self::Duration => 5,  // "814ms"
            Self::Time => 9,      // "459ms ago"
            Self::Datetime => 16, // "2025-01-22 14:35"
            Self::Directory => 20,
            Self::Host => 15,
            Self::User => 10,
            Self::Exit => {
                if cfg!(windows) {
                    11 // 32-bit integer on Windows: "-1978335212"
                } else {
                    3 // Usually a byte on Unix
                }
            }
            Self::Command => 0, // Expands to fill
        }
    }
}

/// A column configuration with type and optional custom width.
/// Can be specified as just a string (uses default width) or as an object with type and width.
#[derive(Clone, Debug, Serialize)]
pub struct UiColumn {
    #[serde(rename = "type")]
    pub column_type: UiColumnType,
    pub width: u16,
    /// If true, this column expands to fill remaining space. Only one column should expand.
    pub expand: bool,
}

impl UiColumn {
    #[must_use]
    pub fn new(column_type: UiColumnType) -> Self {
        Self {
            width: column_type.default_width(),
            expand: column_type == UiColumnType::Command,
            column_type,
        }
    }
}

impl JsonSchema for UiColumn {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "UiColumn".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let column_type = generator.subschema_for::<UiColumnType>();
        schemars::json_schema!({
            "anyOf": [
                column_type,
                {
                    "type": "object",
                    "properties": {
                        "type": column_type,
                        "width": { "type": "integer", "minimum": 0 },
                        "expand": { "type": "boolean" },
                    },
                    "required": ["type"],
                    "additionalProperties": false,
                },
            ],
        })
    }
}

// Custom deserialize to handle both string and object formats:
// "duration" or { type = "duration", width = 8, expand = true }
impl<'de> serde::Deserialize<'de> for UiColumn {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{self, MapAccess, Visitor};

        struct UiColumnVisitor;

        impl<'de> Visitor<'de> for UiColumnVisitor {
            type Value = UiColumn;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str(
                    "a column type string or an object with 'type' and optional 'width'/'expand'",
                )
            }

            fn visit_str<E>(self, value: &str) -> Result<UiColumn, E>
            where
                E: de::Error,
            {
                let column_type: UiColumnType =
                    serde::Deserialize::deserialize(serde::de::value::StrDeserializer::new(value))?;
                Ok(UiColumn::new(column_type))
            }

            fn visit_map<M>(self, mut map: M) -> Result<UiColumn, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut column_type: Option<UiColumnType> = None;
                let mut width: Option<u16> = None;
                let mut expand: Option<bool> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => {
                            column_type = Some(map.next_value()?);
                        }
                        "width" => {
                            width = Some(map.next_value()?);
                        }
                        "expand" => {
                            expand = Some(map.next_value()?);
                        }
                        _ => {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let column_type = column_type.ok_or_else(|| de::Error::missing_field("type"))?;
                let width = width.unwrap_or_else(|| column_type.default_width());
                let expand = expand.unwrap_or(column_type == UiColumnType::Command);
                Ok(UiColumn {
                    column_type,
                    width,
                    expand,
                })
            }
        }

        deserializer.deserialize_any(UiColumnVisitor)
    }
}

/// UI-specific settings for the interactive search.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct Ui {
    /// The columns of interactive search, from left to right, after the selection marker. For
    /// example, `["exit", { type = "directory", width = 30 }, "command"]`.
    ///
    /// A column is its type, or a table of its `type`, `width` and `expand`. At most one column
    /// may expand to fill the space left.
    #[serde(default = "Ui::default_columns")]
    pub columns: Vec<UiColumn>,

    /// Highlight the syntax of commands in the results. The `Syntax*` keys of a theme set the
    /// colors.
    ///
    /// Commands from shells without a grammar, such as nu, xonsh and PowerShell, aren't
    /// highlighted.
    #[serde(default = "Ui::default_syntax_highlight")]
    pub syntax_highlight: bool,

    /// Background color for the selected history row, independent of the keymap.
    #[serde(default)]
    pub selected_row_background: Option<String>,
}

impl Ui {
    fn default_columns() -> Vec<UiColumn> {
        vec![
            UiColumn::new(UiColumnType::Duration),
            UiColumn::new(UiColumnType::Time),
            UiColumn::new(UiColumnType::Command),
        ]
    }

    fn default_syntax_highlight() -> bool {
        true
    }

    /// Validate the UI configuration.
    /// Returns an error if more than one column has expand = true.
    pub fn validate(&self) -> Result<(), UiValidationError> {
        let expand_count = self.columns.iter().filter(|c| c.expand).count();
        if expand_count > 1 {
            return Err(UiValidationError::MultipleExpandingColumns(expand_count));
        }
        if let Some(color) = &self.selected_row_background {
            crate::theme::from_string(color)
                .map_err(UiValidationError::InvalidSelectedRowBackground)?;
        }
        Ok(())
    }

    /// Parse the optional selected-row color after settings validation.
    #[must_use]
    pub fn selected_row_background_color(&self) -> Option<Color> {
        self.selected_row_background
            .as_deref()
            .and_then(|color| crate::theme::from_string(color).ok())
    }
}

/// A [`Ui`] configuration that cannot be used as written.
#[derive(Debug, Error)]
pub enum UiValidationError {
    #[error("Only one column can have expand = true, but {0} columns are set to expand")]
    MultipleExpandingColumns(usize),

    #[error("Invalid selected row background color: {0}")]
    InvalidSelectedRowBackground(String),
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            columns: Self::default_columns(),
            syntax_highlight: Self::default_syntax_highlight(),
            selected_row_background: None,
        }
    }
}

#[allow(deprecated)]
#[serde_as]
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct Settings {
    /// The directory that holds Atuin's data. The other paths default to files in it.
    #[serde_as(as = "RelativeTo<ConfigDir>")]
    pub data_dir: AbsPathBuf,
    /// How `atuin stats` reads dates: `us` for month first, `uk` for day first.
    pub dialect: Dialect,
    /// The time zone that times are shown in: `local`, `utc`, an offset from UTC such as `+9:30`,
    /// or an IANA time zone name such as `Europe/Berlin`.
    pub timezone: TimeZoneSpec,
    /// The look of interactive search: `compact`, `full`, or `auto`, which picks `compact` when the
    /// terminal is short.
    pub style: Style,
    /// Sync automatically while logged in, every `sync_frequency`.
    pub auto_sync: bool,
    /// Check for a new release at most once an hour, and say so when one is out.
    pub update_check: bool,
    /// Which releases the update check reports: `stable`, or `nightly` for prereleases as well.
    pub update_channel: UpdateChannel,

    /// The server that Atuin syncs with. `atuin setup --only --sync <URL>` points it at your own
    /// server.
    pub sync_address: Url,

    /// Sync protocol for authentication. When set to "auto" (default), the protocol
    /// is inferred from sync_address. Set to "hub" to force Hub auth with a custom
    /// sync_address (useful for local development).
    #[serde(default)]
    pub sync_protocol: SyncProtocol,

    /// How often to sync automatically, such as `5m`. `0` syncs after every command.
    #[serde_as(as = "AsDuration<Seconds>")]
    #[schemars(with = "DurationSchema<Seconds>")]
    pub sync_frequency: Duration,
    /// The history database.
    #[serde_as(as = "RelativeTo<ConfigDir>")]
    pub db_path: DbLocation,
    /// The record store, which holds what sync sends and receives.
    #[serde_as(as = "RelativeTo<ConfigDir>")]
    pub record_store_path: DbLocation,
    /// The key that sync encrypts your data with.
    #[serde_as(as = "RelativeTo<ConfigDir>")]
    pub key_path: AbsPathBuf,
    /// How interactive search matches what you type: `prefix`, `fulltext`, `fuzzy`, or
    /// `daemon-fuzzy`. `atuin setup --only --daemon` sets `daemon-fuzzy` as it turns the daemon on.
    #[serde(rename = "search_mode")]
    pub requested_search_mode: RequestedSearchMode,
    /// The filter interactive search starts in. If unset, the first of `search.filters`.
    pub filter_mode: Option<FilterMode>,
    /// The filter search starts in when the up arrow opens it. If unset, `filter_mode`.
    pub filter_mode_shell_up_key_binding: Option<FilterMode>,
    /// The search mode when the up arrow opens search. If unset, `search_mode`.
    #[serde(rename = "search_mode_shell_up_key_binding")]
    pub requested_search_mode_shell_up_key_binding: Option<RequestedSearchMode>,

    /// This is not a real setting. Instead, `atuin search` manually sets this field to true if
    /// the hidden `--shell-up-key-binding` option was passed.
    #[schemars(skip)]
    pub shell_up_key_binding: bool,
    /// Whether `atuin init` binds ctrl-r to search.
    pub bind_ctrl_r: bool,
    /// Whether `atuin init` binds the up arrow to search.
    pub bind_up_arrow: bool,
    /// Whether `atuin init` binds ctrl-t to `atuin threads resume` in zsh, bash and fish.
    ///
    /// The binding applies only while `threads.enabled` is on.
    pub bind_ai_resume: bool,
    /// The most lines interactive search takes up. `0` uses the whole screen.
    pub inline_height: u16,
    /// The most lines search takes up when the up arrow opens it. If unset, `inline_height`.
    pub inline_height_shell_up_key_binding: Option<u16>,
    /// Put the search bar at the top, with the results below it.
    pub invert: bool,
    /// Show the selected command in full below the results.
    pub show_preview: bool,
    /// The most lines the preview takes up.
    pub max_preview_height: u16,
    /// Show the help row: the version, a keymap hint, and how many commands your history holds.
    pub show_help: bool,
    /// Show the search and inspector tabs.
    pub show_tabs: bool,
    /// After an upgrade, show a short note about new features, once.
    pub show_whats_new: bool,
    /// Show the `1` to `9` shortcuts beside the results.
    pub show_numeric_shortcuts: bool,
    /// Hide extra lines of the `compact` style below this many rows. `0` never hides them.
    pub auto_hide_height: u16,
    /// What escape does: `return-original` leaves what you typed, `return-query` leaves the search
    /// query. Ctrl-c and ctrl-d always leave what you typed.
    pub exit_mode: ExitMode,
    /// The keymap search starts in: `emacs`, `vim-normal`, `vim-insert`, or `auto`, which follows
    /// the shell's mode.
    ///
    /// Nushell doesn't support `auto`, and starts search in `emacs`.
    pub keymap_mode: KeymapMode,
    /// The shell's keymap, whose cursor style search restores on exit. `auto` leaves the cursor
    /// as it is.
    pub keymap_mode_shell: KeymapMode,
    /// The cursor style in each keymap, such as `{ vim_insert = "blink-bar" }`. The keymaps are
    /// `emacs`, `vim_insert` and `vim_normal`.
    pub keymap_cursor: HashMap<String, CursorStyle>,
    /// How word movement treats punctuation: `emacs`, or `subl` for Sublime Text's rules.
    pub word_jump_mode: WordJumpMode,
    /// The characters word movement counts as part of a word, with `word_jump_mode = "subl"`.
    pub word_chars: String,
    /// How many results stay visible above or below the selection as it scrolls.
    pub scroll_context_lines: usize,
    /// The default format of `atuin history list`. `--format` overrides it.
    pub history_format: String,
    /// Trim whitespace from the end of a command before saving it.
    pub strip_trailing_whitespace: bool,
    /// Keep the interface still, without live-updating timestamps. Setting the `NO_MOTION`
    /// environment variable turns it on too.
    pub prefers_reduced_motion: bool,
    /// Save commands that exit with a non-zero status.
    pub store_failed: bool,
    /// Leave the mouse to the terminal rather than using it in search.
    pub no_mouse: bool,

    /// Regular expressions of commands to keep out of your history, such as `"^secret-cmd"`.
    ///
    /// An expression matches anywhere in the command unless `^` or `$` anchors it.
    #[serde(with = "serde_regex", default = "RegexSet::empty", skip_serializing)]
    #[schemars(with = "Vec<String>")]
    pub history_filter: RegexSet,

    /// Regular expressions of directories whose commands stay out of your history, such as
    /// `"^/very/secret/directory"`.
    ///
    /// An expression matches anywhere in the path unless `^` or `$` anchors it.
    #[serde(with = "serde_regex", default = "RegexSet::empty", skip_serializing)]
    #[schemars(with = "Vec<String>")]
    pub cwd_filter: RegexSet,

    /// Refuse to save commands that look like they hold a secret, such as an AWS key or a GitHub
    /// token.
    ///
    /// The same patterns redact captured output and threads.
    pub secrets_filter: bool,
    /// Add a `workspace` filter that searches the Git or Jujutsu repository you are in.
    pub workspaces: bool,
    /// Use `ctrl` rather than `alt` with the number keys to pick a result. This helps on macOS,
    /// where Option may type characters rather than act as `alt`.
    pub ctrl_n_shortcuts: bool,

    /// How long to wait for a connection to the sync server, such as `5s`.
    #[serde_as(as = "AsDuration<Seconds>")]
    #[schemars(with = "DurationSchema<Seconds>")]
    pub network_connect_timeout: Duration,
    /// How long a request to the sync server may take before it fails, such as `30s`.
    #[serde_as(as = "AsDuration<Seconds>")]
    #[schemars(with = "DurationSchema<Seconds>")]
    pub network_timeout: Duration,
    /// How long to wait for a connection to the local database, such as `2s`.
    #[serde_as(as = "AsDuration<Seconds>")]
    #[schemars(with = "DurationSchema<Seconds>")]
    pub local_timeout: Duration,

    /// HTTP headers to send with every request to the sync server, such as those that Cloudflare
    /// Access asks for in front of a self-hosted server.
    ///
    /// Headers that Atuin sets itself, such as `Authorization`, win over these. While any are set,
    /// Atuin doesn't follow a redirect to another origin.
    #[serde(default, skip_serializing)]
    #[schemars(with = "HashMap<String, String>")]
    pub extra_headers: HashMap<String, SecretString>,

    /// Run the selected command on enter, rather than putting it on the command line. Tab still
    /// puts it there.
    ///
    /// The config file that a new install starts with sets it to `true`.
    pub enter_accept: bool,
    /// Rank results that start with the query above those that only contain it, newest first among
    /// equals.
    pub smart_sort: bool,
    /// After `&&` or `||` on the command line, search for the next command and append it.
    pub command_chaining: bool,

    /// What `atuin stats` counts.
    #[serde(default)]
    pub stats: Stats,

    /// How the arrow keys, backspace and the prefix key behave in interactive search.
    #[serde(default)]
    pub keys: Keys,

    /// Your own key bindings for interactive search, per keymap.
    #[serde(default)]
    pub keymap: KeymapConfig,

    /// The preview of the selected command in interactive search.
    #[serde(default)]
    pub preview: Preview,

    /// The background daemon, which can record history and sync in place of each shell.
    pub daemon: Daemon,

    /// How this machine syncs encrypted records with the sync server.
    #[serde(default)]
    pub sync: sync::Settings,

    /// `atuin pty-proxy`, which wraps your shell so Atuin can capture command output.
    #[serde(default)]
    pub pty_proxy: PtyProxy,

    /// Capturing the output of the commands you run.
    #[serde(default)]
    pub output: OutputCapture,

    #[cfg(feature = "octavo")]
    #[serde(rename = "__debug__", default, skip_serializing)]
    #[schemars(skip)]
    pub debug: DebugSettings,

    /// Interactive search: its filters and how it ranks results.
    #[serde(default)]
    pub search: Search,

    /// The colors of interactive search.
    #[serde(default)]
    pub theme: Theme,

    /// The layout of interactive search.
    #[serde(default)]
    pub ui: Ui,

    /// Scripts saved with `atuin scripts`.
    pub scripts: scripts::Settings,

    /// The key-value store behind `atuin kv`.
    pub kv: kv::Settings,

    /// Opening interactive search in a tmux popup.
    ///
    /// The popup needs tmux 3.2 or later, in zsh, bash or fish. Anywhere else, search opens as it
    /// does outside tmux. `atuin init` reads these settings, so restart your shell after changing
    /// them.
    #[serde(default)]
    pub tmux: Tmux,

    /// Atuin's log files.
    pub logs: Logs,

    /// Atuin's own state, such as your Hub session.
    pub meta: meta::Settings,

    /// Atuin AI's settings, from before it was removed, so that a typo in `[ai]` is still found.
    /// Left out of the schema, as there is nothing in it to set.
    #[serde(default)]
    #[schemars(skip)]
    pub ai: RetiredAi,

    /// AI agent threads, which `atuin threads` lists and resumes.
    #[serde(default)]
    pub threads: Threads,

    /// Background context interrupts across AI coding harnesses (`atuin interrupt`).
    #[serde(default)]
    pub interrupt: Interrupt,

    /// The MCP server behind `atuin mcp`.
    #[serde(default)]
    pub mcp: Mcp,

    /// Credentials of your own for Atuin to redact.
    #[serde(default)]
    pub security: Security,

    /// Settings for capturing what applications show on the desktop.
    #[cfg(feature = "desktop-capture")]
    #[serde(default)]
    pub desktop_capture: DesktopCapture,
}

impl Settings {
    /// Whether redaction removes the built-in secrets, as `secrets_filter` says.
    #[must_use]
    pub const fn builtin_secrets(&self) -> BuiltinSecrets {
        if self.secrets_filter {
            BuiltinSecrets::On
        } else {
            BuiltinSecrets::Off
        }
    }

    #[must_use]
    pub fn utc() -> Self {
        Self::builder()
            .expect("Could not build default")
            .set_override("timezone", "0")
            .expect("failed to override timezone with UTC")
            .build()
            .expect("Could not build config")
            .try_deserialize()
            .expect("Could not deserialize config")
    }

    #[must_use]
    pub fn search_mode(&self) -> SearchMode {
        self.requested_search_mode.into()
    }

    pub fn search_mode_shell_up_key_binding(&self) -> Option<SearchMode> {
        self.requested_search_mode_shell_up_key_binding.map(Into::into)
    }

    /// Return the active search mode depending on whether Atuin was invoked from the "up"
    /// keybinding.
    ///
    /// If Atuin was invoked from the "up" keybinding, this returns
    /// [`Self::search_mode_shell_up_key_binding`], falling back to [`Self::search_mode`] if that
    /// binding isn't defined. Otherwise, [`Self::search_mode`] is returned.
    #[must_use]
    pub fn active_search_mode(&self) -> SearchMode {
        self.shell_up_key_binding
            .then(|| self.search_mode_shell_up_key_binding())
            .flatten()
            .unwrap_or_else(|| self.search_mode())
    }

    /// Directory of the durable command-output capture store, under the [data dir](Self::data_dir).
    /// Unlike the sqlite stores this is a fjall database directory, not a single file.
    ///
    /// The user should not mess with this directory. Bad things can happen.
    #[must_use]
    pub fn command_capture_dir(&self) -> PathBuf {
        self.data_dir.join("output-capture")
    }

    /// Directory of the desktop capture store, under the [data dir](Self::data_dir).
    /// The directory holds the store's fjall database in a `db-<n>` directory.
    #[cfg(feature = "desktop-capture")]
    #[must_use]
    pub fn desktop_capture_dir(&self) -> PathBuf {
        self.data_dir.join("desktop-capture")
    }

    /// The threads sidecar database, under the [data dir](Self::data_dir). The daemon owns and
    /// writes it; other readers open it read-only (`AiSessionDatabase::open_read_only`).
    #[must_use]
    pub fn threads_db_path(&self) -> PathBuf {
        self.data_dir.join("threads.db")
    }

    #[cfg(feature = "octavo")]
    #[must_use]
    pub fn octavo_queue_path(&self) -> PathBuf {
        self.data_dir.join("octavo.db")
    }

    // -- Meta store: lazily initialized on first access --

    /// Load the meta store.
    ///
    /// Note: there is one meta store per process. The first time this method is called, the meta
    /// store will be initialized from the parameters in that [`Settings`] instance (most notably
    /// [`meta.db_path`](meta::Settings::db_path)). All future calls to this method will return the
    /// same [`MetaStore`](crate::meta::MetaStore), even if called on a different [`Settings`]
    /// instance. This matches existing behavior.
    pub async fn meta_store(&self) -> Result<&'static crate::meta::MetaStore> {
        static META_STORE: OnceCell<crate::meta::MetaStore> = OnceCell::const_new();

        META_STORE
            .get_or_try_init(|| async {
                crate::meta::MetaStore::new(&self.meta.db_path, &self.data_dir, self.local_timeout)
                    .await
            })
            .await
    }

    pub async fn host_id(&self) -> Result<HostId> {
        self.meta_store().await?.host_id().await
    }

    pub async fn last_sync(&self) -> Result<Timestamp> {
        self.meta_store().await?.last_sync().await
    }

    pub async fn save_sync_time(&self) -> Result<()> {
        self.meta_store().await?.save_sync_time().await
    }

    pub async fn last_version_check(&self) -> Result<Timestamp> {
        self.meta_store().await?.last_version_check().await
    }

    pub async fn save_version_check_time(&self) -> Result<()> {
        self.meta_store().await?.save_version_check_time().await
    }

    pub async fn should_sync(&self) -> Result<bool> {
        if !self.auto_sync
            || self.sync.mode == SyncMode::Off
            || !self.meta_store().await?.logged_in().await?
        {
            return Ok(false);
        }

        Ok(Timestamp::now() - self.last_sync().await?
            >= jiff::SignedDuration::try_from(self.sync_frequency)?)
    }

    pub async fn logged_in(&self) -> Result<bool> {
        self.meta_store().await?.logged_in().await
    }

    pub async fn session_token(&self) -> Result<SecretString> {
        match self.meta_store().await?.session_token().await? {
            Some(token) => Ok(token),
            None => Err(eyre!("Tried to load session; not logged in")),
        }
    }

    pub async fn hub_session_token(&self) -> Result<SecretString> {
        match self.meta_store().await?.hub_session_token().await? {
            Some(token) => Ok(token),
            None => Err(eyre!("Tried to load hub session; not logged in")),
        }
    }

    /// Check if a URL matches one of Atuin's official hosted addresses.
    fn is_official_address(url: &Url) -> bool {
        let origin = url.origin();
        origin == DEFAULT_SYNC_URL.origin() || origin == DEFAULT_HUB_URL.origin()
    }

    /// Returns whether this configuration uses Hub-style sync.
    ///
    /// Hub sync uses Bearer token authentication and is the default for
    /// Atuin's hosted service. This returns true when:
    /// - `sync_protocol` is explicitly set to `Hub`, OR
    /// - `sync_protocol` is `Auto` and `sync_address` is an official Atuin address
    #[must_use]
    pub fn is_hub_sync(&self) -> bool {
        match self.sync_protocol {
            SyncProtocol::Hub => true,
            SyncProtocol::Legacy => false,
            SyncProtocol::Auto => Self::is_official_address(&self.sync_address),
        }
    }

    /// A self-hosted server can also use the Hub protocol.
    fn allows_mcp_feedback(&self) -> bool {
        self.mcp.feedback
            && self.is_hub_sync()
            && Self::is_official_address(&self.sync_address)
            && self.auto_sync
            && self.sync.mode != SyncMode::Off
            && (!self.daemon.enabled || self.daemon.sync_frequency.is_some())
    }

    /// Check the session on each request because the user can log out while `atuin mcp` runs.
    pub async fn mcp_feedback_enabled(&self) -> bool {
        self.allows_mcp_feedback() && self.logged_in().await.unwrap_or(false)
    }

    /// The base URL for the Hub endpoint.
    ///
    /// For Atuin's official hosted service this is always `https://hub.atuin.sh`,
    /// regardless of whether `sync_address` is `api.atuin.sh` or `hub.atuin.sh`.
    /// For a self-hosted Hub, it is the configured `sync_address`.
    pub fn hub_endpoint(&self) -> Url {
        if self.is_hub_sync() && !Self::is_official_address(&self.sync_address) {
            self.sync_address.clone()
        } else {
            DEFAULT_HUB_URL.clone()
        }
    }

    /// The [`Self::extra_headers`] to send to [`Self::hub_endpoint`].
    ///
    /// They often carry credentials for the server at `sync_address`, so there are none if the Hub
    /// is another server.
    #[cfg(feature = "hub")]
    pub(crate) fn hub_extra_headers(&self) -> Option<&HashMap<String, SecretString>> {
        (self.hub_endpoint().origin() == self.sync_address.origin()).then_some(&self.extra_headers)
    }

    /// Examines the configured sync target and available tokens to determine
    /// the correct auth strategy. Also performs cleanup of mis-stored tokens
    /// (e.g. a CLI token incorrectly saved in the Hub session slot).
    #[cfg(feature = "sync")]
    #[must_use]
    pub async fn resolve_sync_auth(&self) -> SyncAuth {
        let meta = match self.meta_store().await {
            Ok(m) => m,
            Err(e) => {
                // Unlike not being logged in, a failure: callers tracing the result at debug
                // would hide it.
                tracing::warn!("failed to open the meta store for sync auth: {e}");
                return SyncAuth::NotLoggedIn {
                    reason: format!("Failed to open meta store: {e}"),
                };
            }
        };

        if !self.is_hub_sync() {
            // Self-hosted / legacy server
            return match meta.session_token().await {
                Ok(Some(token)) => SyncAuth::Legacy { token },
                _ => SyncAuth::NotLoggedIn {
                    reason: "Not logged in. Run 'atuin login' to authenticate with your sync \
                             server."
                        .into(),
                },
            };
        }

        // Targeting Hub — check for a valid Hub API token first
        if let Ok(Some(hub_token)) = meta.hub_session_token().await {
            if crate::meta::is_hub_token(&hub_token) {
                return SyncAuth::Hub { token: hub_token };
            }

            // A non-atapi_ token in the hub_session slot is a mis-stored CLI
            // token (from the migration-fallback bug). Move it to the CLI
            // session slot if that slot is empty, then clear hub_session
            // only if the move succeeded.
            if let Ok(None) = meta.session_token().await {
                if meta.save_session(&hub_token).await.is_ok() {
                    let _ = meta.delete_hub_session().await;
                }
            } else {
                // CLI slot already has a token; just clear the bad hub_session
                let _ = meta.delete_hub_session().await;
            }
            // Fall through to check CLI token below
        }

        // No valid Hub token — check for a CLI session token
        match meta.session_token().await {
            Ok(Some(token)) => SyncAuth::HubViaCli { token },
            _ => SyncAuth::NotLoggedIn {
                reason: "Not logged in. Run 'atuin login' or 'atuin register' to authenticate."
                    .into(),
            },
        }
    }

    /// Returns the appropriate auth token for sync operations.
    ///
    /// Delegates to [`Self::resolve_sync_auth`] and converts the result to an
    /// `AuthToken`. Callers that need to distinguish between auth states
    /// (e.g. to show different UI) should call `resolve_sync_auth` directly.
    ///
    /// Not being logged in is an expected state (an offline daemon asks on every start), so the
    /// error is traced at debug, and callers that fail on it report it themselves.
    #[cfg(feature = "sync")]
    #[instrument(level = "trace", skip_all, err(level = "debug"))]
    pub async fn sync_auth_token(&self) -> Result<crate::api_client::AuthToken> {
        self.resolve_sync_auth().await.into_auth_token()
    }

    #[cfg(feature = "check-update")]
    async fn needs_update_check(&self) -> Result<bool> {
        let last_check = self.last_version_check().await?;
        let diff = Timestamp::now() - last_check;

        // Check a max of once per hour
        Ok(diff.as_hours() >= 1)
    }

    #[cfg(feature = "check-update")]
    async fn latest_version(&self) -> Result<Version> {
        // Default to the current version, and if that doesn't parse, a version so high it's unlikely to ever
        // suggest upgrading.
        let current =
            Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version::new(100_000, 0, 0));

        if !self.needs_update_check().await? {
            let meta = self.meta_store().await?;
            let version = match meta.latest_version().await? {
                Some(v) => Version::parse(&v).unwrap_or(current),
                None => current,
            };

            return Ok(version);
        }

        #[cfg(feature = "sync")]
        let latest = crate::api_client::latest_version().await.unwrap_or(current);

        #[cfg(not(feature = "sync"))]
        let latest = current;

        let meta = self.meta_store().await?;
        self.save_version_check_time().await?;
        meta.save_latest_version(&latest.to_string()).await?;

        Ok(latest)
    }

    // Return Some(latest version) if an update is needed. Otherwise, none.
    #[cfg(feature = "check-update")]
    pub async fn needs_update(&self) -> Option<Version> {
        if !self.update_check {
            return None;
        }

        let current =
            Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version::new(100_000, 0, 0));

        let latest = self.latest_version().await;

        if latest.is_err() {
            return None;
        }

        let latest = latest.unwrap();

        if latest > current {
            return Some(latest);
        }

        None
    }

    #[must_use]
    pub fn default_filter_mode(&self, has_vcs_root: bool) -> FilterMode {
        self.filter_mode
            .filter(|x| self.search.filters.contains(x))
            .or_else(|| {
                self.search
                    .filters
                    .iter()
                    .find(|x| match (x, has_vcs_root, self.workspaces) {
                        (FilterMode::Workspace, true, true) => true,
                        (FilterMode::Workspace, _, _) => false,
                        (_, _, _) => true,
                    })
                    .copied()
            })
            .unwrap_or(FilterMode::Global)
    }

    #[cfg(not(feature = "check-update"))]
    #[allow(
        clippy::unused_async,
        reason = "needs to match the `check-update` version of this method"
    )]
    pub async fn needs_update(&self) -> Option<Version> {
        None
    }

    /// The JSON Schema of `config.toml`, with each setting's built-in default. `ATUIN_*`
    /// overrides in the environment don't apply, so none of their values can reach the schema.
    pub fn config_schema() -> Result<serde_json::Value> {
        let data_dir = atuin_common::dirs::unconfigured_data_dir();
        let defaults: serde_json::Value =
            Self::with_legacy_keys(Self::defaults_builder(&data_dir)?.build()?)?
                .try_deserialize()?;
        Ok(atuin_common::json::schema::with_defaults(schemars::schema_for!(Self), &defaults))
    }

    pub fn builder() -> Result<ConfigBuilder<DefaultState>> {
        Ok(Self::builder_with_data_dir(&atuin_common::dirs::unconfigured_data_dir())?)
    }

    /// The default of each path setting, for `data_dir`, [escaped](ShellExpanded::escape) as
    /// config.toml would write it. An empty value of a path setting falls back to its default
    /// here, so every path setting needs one.
    fn path_defaults(data_dir: &Path) -> [(&'static str, Option<String>); 13] {
        let path = |path: &Path| path.to_str().map(ShellExpanded::escape);
        [
            ("data_dir", path(data_dir)),
            ("db_path", path(&data_dir.join("history.db"))),
            ("record_store_path", path(&data_dir.join("records.db"))),
            ("key_path", path(&data_dir.join("key"))),
            ("daemon.socket_path", None),
            ("daemon.pidfile_path", path(&data_dir.join("atuin-daemon.pid"))),
            ("logs.dir", path(&atuin_common::dirs::logs_dir())),
            ("logs.search.file", Some("search.log".to_owned())),
            ("logs.daemon.file", Some("daemon.log".to_owned())),
            ("logs.ai.file", Some("ai.log".to_owned())),
            ("kv.db_path", path(&data_dir.join("kv.db"))),
            ("scripts.db_path", path(&data_dir.join("scripts.db"))),
            ("meta.db_path", path(&data_dir.join("meta.db"))),
        ]
    }

    /// `config`, with each path setting in `defaults` that is empty set to its default instead.
    /// Warns about those, and about each that names a variable that isn't set, which loads as
    /// written.
    fn with_lenient_paths(
        config: Config,
        defaults: impl IntoIterator<Item = (&'static str, Option<String>)>,
    ) -> Result<Config, config::ConfigError> {
        let mut emptied = Vec::new();
        for (key, default) in defaults {
            let Ok(raw) = config.get_string(key) else {
                continue;
            };
            match ShellExpanded::expand(&raw) {
                Ok(_) => {}
                Err(ExpandError::Empty) => {
                    userio::log::warn!("settings-path-empty", key = key);
                    emptied.push((key, default));
                }
                Err(err @ ExpandError::Variable { .. }) => userio::log::warn!(
                    "settings-path-unexpanded",
                    key = key,
                    raw = format!("{raw:?}"),
                    error = err.to_string()
                ),
            }
        }
        if emptied.is_empty() {
            return Ok(config);
        }

        emptied
            .into_iter()
            .try_fold(Config::builder().add_source(config), |builder, (key, default)| {
                builder.set_override(key, default)
            })?
            .build()
    }

    fn builder_with_data_dir(
        data_dir: &std::path::Path,
    ) -> Result<ConfigBuilder<DefaultState>, config::ConfigError> {
        Ok(Self::defaults_builder(data_dir)?.add_source(Self::environment()))
    }

    /// The defaults of every setting, for a data directory of `data_dir`.
    fn defaults_builder(
        data_dir: &std::path::Path,
    ) -> Result<ConfigBuilder<DefaultState>, config::ConfigError> {
        let output = OutputCaptureConfig::default();

        let builder = Self::path_defaults(data_dir)
            .into_iter()
            .try_fold(Config::builder(), |builder, (key, default)| {
                builder.set_default(key, default)
            })?
            .set_default("history_format", "{time}\t{command}\t{duration}")?
            .set_default("dialect", "us")?
            .set_default("timezone", "local")?
            .set_default("auto_sync", true)?
            .set_default("update_check", cfg!(feature = "check-update"))?
            .set_default("update_channel", "stable")?
            .set_default("sync_address", DEFAULT_SYNC_URL.as_str())?
            .set_default("sync_frequency", "5m")?
            .set_default("sync.mode", "full")?
            .set_default("search_mode", "fuzzy")?
            .set_default("filter_mode", None::<String>)?
            .set_default("style", "compact")?
            .set_default("bind_ctrl_r", true)?
            .set_default("bind_up_arrow", true)?
            .set_default("bind_ai_resume", true)?
            .set_default("inline_height", 40)?
            .set_default("show_preview", true)?
            .set_default("preview.strategy", "auto")?
            .set_default("max_preview_height", 4)?
            .set_default("show_help", true)?
            .set_default("show_tabs", true)?
            .set_default("show_whats_new", true)?
            .set_default("show_numeric_shortcuts", true)?
            .set_default("auto_hide_height", 8)?
            .set_default("invert", false)?
            .set_default("exit_mode", "return-original")?
            .set_default("word_jump_mode", "emacs")?
            .set_default(
                "word_chars",
                "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
            )?
            .set_default("scroll_context_lines", 1)?
            .set_default("shell_up_key_binding", false)?
            .set_default("workspaces", true)?
            .set_default("ctrl_n_shortcuts", false)?
            .set_default("secrets_filter", true)?
            .set_default("strip_trailing_whitespace", true)?
            .set_default("network_connect_timeout", "5s")?
            .set_default("network_timeout", "30s")?
            .set_default("extra_headers", HashMap::<String, String>::new())?
            .set_default("local_timeout", "2s")?
            // enter_accept defaults to false here, but true in the default config file. The dissonance is
            // intentional!
            // Existing users will get the default "False", so we don't mess with any potential
            // muscle memory.
            // New users will get the new default, that is more similar to what they are used to.
            .set_default("enter_accept", false)?
            .set_default("keys.scroll_exits", true)?
            .set_default("keys.accept_past_line_end", true)?
            .set_default("keys.exit_past_line_start", true)?
            .set_default("keys.accept_past_line_start", false)?
            .set_default("keys.accept_with_backspace", false)?
            .set_default("keys.prefix", "a")?
            .set_default("keymap_mode", "emacs")?
            .set_default("keymap_mode_shell", "auto")?
            .set_default("keymap_cursor", HashMap::<String, String>::new())?
            .set_default("smart_sort", false)?
            .set_default("command_chaining", false)?
            .set_default("store_failed", true)?
            .set_default("daemon.sync_frequency", "5m")?
            .set_default("daemon.enabled", false)?
            .set_default("daemon.autostart", false)?
            .set_default("daemon.systemd_socket", false)?
            .set_default("daemon.tcp_port", 8889)?
            .set_default("output.enabled", output.enabled)?
            // In SI units, as `ByteSize::mb` sets it: its binary `to_string`, `976.6 KiB`, would
            // read back as a few bytes more than 1MB.
            .set_default(
                "output.max_output_size",
                output.max_output_size.display().si().to_string(),
            )?
            .set_default("output.sync", output.sync)?
            .set_default("output.max_disk_usage", output.max_disk_usage.to_string())?
            .set_default("logs.enabled", true)?
            .set_default("logs.level", "info")?
            .set_default("search.recency_score_multiplier", 1.0)?
            .set_default("search.frequency_score_multiplier", 1.0)?
            .set_default("search.frecency_score_multiplier", 1.0)?
            .set_default("search.shells", "auto")?
            .set_default("ui.syntax_highlight", true)?
            .set_default("search.filters", vec![
                "global",
                "host",
                "session",
                "workspace",
                "directory",
                "session-preload",
            ])?
            .set_default("theme.name", "default")?
            .set_default("tmux.enabled", false)?
            .set_default("tmux.width", "80%")?
            .set_default("tmux.height", "60%")?
            .set_default(
                "prefers_reduced_motion",
                atuin_common::env::var_os("NO_MOTION").is_some(),
            )?
            .set_default("no_mouse", false)?
            .set_default("pty_proxy.enabled", false)?
            .set_default("mcp.feedback", true)?;

        Ok(builder)
    }

    /// The `ATUIN_*` environment variables, as a config source.
    ///
    /// `config` reads the process environment itself, past `atuin_common::env`, so a test's mock
    /// environment is handed to it as the source instead.
    fn environment() -> Environment {
        Environment::with_prefix("atuin")
            .prefix_separator("_")
            .separator("__")
            .source(atuin_common::env::mocked_vars().map(|vars| vars.into_iter().collect()))
    }

    /// Layers a config file over `builder`, with `env` on top of it again so that environment
    /// variables override the file.
    fn add_config_file(
        builder: ConfigBuilder<DefaultState>,
        file: impl config::Source + Send + Sync + 'static,
        env: Environment,
    ) -> ConfigBuilder<DefaultState> {
        builder.add_source(CanonicalAliases::new(file)).add_source(env)
    }

    pub fn get_config_path() -> Result<PathBuf> {
        let config_file = atuin_common::dirs::config_path("config.toml");

        if let Some(config_dir) = config_file.parent() {
            create_dir_all(config_dir)
                .wrap_err_with(|| format!("could not create dir {config_dir:?}"))?;
        }

        Ok(config_file)
    }

    /// The user's config file, merged over the defaults and under the environment.
    ///
    /// This resolves `data_dir` and creates the data directory. When the config file doesn't
    /// exist, this writes the example config there but loads only the defaults and environment.
    fn build_config() -> Result<LoadedConfig> {
        let config_file = Self::get_config_path()?;

        let file = if config_file.exists() {
            let path =
                config_file.to_str().ok_or_else(|| eyre!("config file path is not valid UTF-8"))?;
            Some(Config::builder().add_source(ConfigFile::new(path, FileFormat::Toml)).build()?)
        } else {
            // Use `create_new` to avoid overwriting the file if it just got created in between our
            // existence check and now.
            match File::create_new(&config_file) {
                Ok(mut file) => file
                    .write_all(EXAMPLE_CONFIG.as_bytes())
                    .wrap_err("could not write default config file")?,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err).wrap_err("could not create config file"),
            }
            None
        };

        // extract data_dir first so we can use it as the base for other path defaults
        let effective_data_dir = match &file {
            Some(file) => {
                #[serde_as]
                #[derive(Deserialize)]
                struct DataDirOnly {
                    #[serde_as(as = "Option<RelativeTo<ConfigDir>>")]
                    data_dir: Option<AbsPathBuf>,
                }

                let partial = Config::builder()
                    .add_source(file.clone())
                    .add_source(Self::environment())
                    .build()?;
                Self::with_lenient_paths(partial, [("data_dir", None)])?
                    .try_deserialize::<DataDirOnly>()?
                    .data_dir
                    .map_or_else(atuin_common::dirs::unconfigured_data_dir, PathBuf::from)
            }
            None => atuin_common::dirs::unconfigured_data_dir(),
        };

        create_dir_all(&effective_data_dir)
            .wrap_err_with(|| format!("could not create dir {effective_data_dir:?}"))?;

        let merged = Self::layered_config(&effective_data_dir, file.clone(), Self::environment())?;
        Ok(LoadedConfig {
            merged,
            file: file.map(|file| file.cache),
        })
    }

    /// The defaults for `data_dir`, overridden by `file` and then by `env`, with renamed and
    /// empty path settings resolved.
    fn layered_config(
        data_dir: &Path,
        file: Option<Config>,
        env: Environment,
    ) -> Result<Config, config::ConfigError> {
        let builder = Self::defaults_builder(data_dir)?;
        let builder = match file {
            Some(file) => Self::add_config_file(builder, file, env),
            None => builder.add_source(env),
        };

        // Explicitly set `data_dir` here to ensure it matches the `data_dir` that the caller
        // calculated.
        let builder =
            builder.set_override("data_dir", data_dir.to_str().map(ShellExpanded::escape))?;

        Self::with_lenient_paths(
            Self::with_legacy_keys(builder.build()?)?,
            Self::path_defaults(data_dir),
        )
    }

    /// The keys of the config file that no setting reads.
    ///
    /// Deserializing settings ignores these keys. When a key is misspelled, the setting that the
    /// user meant to change stays at its default. Keys that only the environment sets are not
    /// included.
    pub fn unknown_keys() -> Result<UnknownKeys> {
        let LoadedConfig { merged, file } = Self::build_config()?;
        Ok(Self::deserialize_checked(merged, file.as_ref())?.unknown)
    }

    /// Deserializes `merged`, with the keys of `file` that no setting reads.
    fn deserialize_checked(merged: Config, file: Option<&config::Value>) -> Result<Checked<Self>> {
        unknown_keys::deserialize(merged, file, &Self::LEGACY_KEYS, Self::UNCHECKED_KEYS)
            .map_err(|e| eyre!("failed to deserialize: {}", e))
    }

    /// The renamed keys that [`Self::with_legacy_keys`] reads under their old names.
    ///
    /// When several old names of one key are set, the later one in this list wins.
    const LEGACY_KEYS: [Renamed; 4] = [
        Renamed {
            old: "ai.capture_sessions",
            new: "threads.enabled",
        },
        Renamed {
            old: "threads.capture",
            new: "threads.enabled",
        },
        Renamed {
            old: "ai.capture_tools",
            new: "threads.capture_tools",
        },
        Renamed {
            old: "ai.sessions",
            new: "threads",
        },
    ];

    /// Keys that this build has no setting for, but that a build with other features reads, or
    /// that Atuin AI read before it was removed.
    const UNCHECKED_KEYS: &[&str] = &[
        #[cfg(not(feature = "octavo"))]
        "__debug__",
        // A build without desktop capture ignores its section, which a build with it may have
        // written.
        #[cfg(not(feature = "desktop-capture"))]
        "desktop_capture",
        "ai.api_token",
        "ai.capabilities",
        "ai.db_path",
        "ai.enabled",
        "ai.endpoint",
        "ai.endpoint_protocol",
        "ai.model",
        "ai.opening",
        "ai.send_cwd",
        "ai.session_continue_minutes",
        "ai.tips",
        "ai.yolo",
    ];

    /// Read renamed keys under their new names, when the config doesn't already set those keys
    /// under their new names.
    fn with_legacy_keys(config: Config) -> Result<Config, config::ConfigError> {
        fn leaves(prefix: String, value: config::Value, out: &mut Vec<(String, config::Value)>) {
            match value.kind {
                config::ValueKind::Table(table) => {
                    for (key, value) in table {
                        leaves(format!("{prefix}.{key}"), value, out);
                    }
                }
                _ => out.push((prefix, value)),
            }
        }

        let mut legacy = Vec::new();
        for Renamed { old, new } in Self::LEGACY_KEYS {
            if let Ok(value) = config.get::<config::Value>(old) {
                leaves(new.to_string(), value, &mut legacy);
            }
        }
        legacy.retain(|(key, _)| config.get::<config::Value>(key).is_err());

        let defaults = Config::builder()
            .set_default("threads.enabled", false)?
            .set_default("threads.messaging", false)?
            .set_default("threads.capture_tools", true)?;
        legacy
            .into_iter()
            .try_fold(defaults.add_source(config), |builder, (key, value)| {
                builder.set_override(key, value)
            })?
            .build()
    }

    /// Look up a single config value by dotted key (e.g. `"daemon.sync_frequency"`).
    ///
    /// Returns the effective value after merging defaults, config file, and environment, with the
    /// path settings as `self` resolved them.
    pub fn get_config_value(&self, key: &str) -> Result<String> {
        use config::Value;

        // When unset, `daemon.socket_path` is calculated dynamically by [`Daemon::socket_path`] and
        // wouldn't show up in `atuin config get --resolved daemon.socket_path`. However, it may be
        // useful for users to see the path when debugging socket issues, so it's shown here.
        #[cfg(unix)]
        let socket_path = (key == "daemon" || key == "daemon.socket_path")
            .then(|| self.daemon.socket_path().as_path().to_path_buf());
        #[cfg(not(unix))]
        let socket_path = self.daemon.socket_path.clone().map(AbsPathBuf::into_path_buf);

        // Loading `self` warned about its paths already.
        let config = tracing::subscriber::with_default(
            tracing::subscriber::NoSubscriber::default(),
            || Self::build_config().map(|loaded| loaded.merged),
        )?;
        let config = self
            .resolved_paths()
            .into_iter()
            .chain(socket_path.as_deref().map(|path| ("daemon.socket_path", path.as_os_str())))
            .try_fold(Config::builder().add_source(config), |builder, (key, path)| {
                builder.set_override(key, path.to_string_lossy().into_owned())
            })?
            .build()?;

        let value: Value =
            config.get(key).map_err(|e| eyre!("failed to get config value '{}': {}", key, e))?;

        Ok(Self::format_resolved_value(&value, key))
    }

    /// The path settings by key, as deserialization resolved them; the merged [`Config`] holds
    /// them as written, with Atuin's own defaults [escaped](ShellExpanded::escape). A new path
    /// setting belongs here too, or `atuin config get --resolved` shows it as written.
    fn resolved_paths(&self) -> [(&'static str, &OsStr); 12] {
        [
            ("data_dir", self.data_dir.as_os_str()),
            ("db_path", self.db_path.as_os_str()),
            ("record_store_path", self.record_store_path.as_os_str()),
            ("key_path", self.key_path.as_os_str()),
            ("daemon.pidfile_path", self.daemon.pidfile_path.as_os_str()),
            ("logs.dir", self.logs.dir.as_os_str()),
            ("logs.search.file", self.logs.search.file.as_os_str()),
            ("logs.daemon.file", self.logs.daemon.file.as_os_str()),
            ("logs.ai.file", self.logs.ai.file.as_os_str()),
            ("kv.db_path", self.kv.db_path.as_os_str()),
            ("scripts.db_path", self.scripts.db_path.as_os_str()),
            ("meta.db_path", self.meta.db_path.as_os_str()),
        ]
    }

    fn format_resolved_value(value: &config::Value, prefix: &str) -> String {
        use config::ValueKind;

        match &value.kind {
            ValueKind::Nil => String::new(),
            ValueKind::Boolean(b) => b.to_string(),
            ValueKind::I64(i) => i.to_string(),
            ValueKind::I128(i) => i.to_string(),
            ValueKind::U64(u) => u.to_string(),
            ValueKind::U128(u) => u.to_string(),
            ValueKind::Float(f) => f.to_string(),
            ValueKind::String(s) => s.clone(),
            ValueKind::Array(arr) => {
                let items: Vec<String> =
                    arr.iter().map(|v| Self::format_resolved_value(v, "")).collect();
                format!("[{}]", items.join(", "))
            }
            ValueKind::Table(map) => {
                let mut lines = Vec::new();
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort();

                for k in keys {
                    let v = &map[k];
                    let full_key = if prefix.is_empty() {
                        k.clone()
                    } else {
                        format!("{prefix}.{k}")
                    };

                    match &v.kind {
                        ValueKind::Table(_) => {
                            lines.push(Self::format_resolved_value(v, &full_key));
                        }
                        _ => {
                            lines.push(format!(
                                "{} = {}",
                                full_key,
                                Self::format_resolved_value(v, "")
                            ));
                        }
                    }
                }

                lines.join("\n")
            }
        }
    }

    pub fn new() -> Result<Self> {
        let settings: Self = Self::build_config()?
            .merged
            .try_deserialize()
            .map_err(|e| eyre!("failed to deserialize: {}", e))?;

        // Validate UI settings
        settings.ui.validate()?;

        Ok(settings)
    }

    #[must_use]
    pub fn example_config() -> &'static str {
        EXAMPLE_CONFIG
    }

    #[must_use]
    pub fn paths_ok(&self) -> bool {
        [
            self.db_path.file(),
            self.record_store_path.file(),
            Some(self.key_path.as_abs_path()),
            self.meta.db_path.file(),
        ]
        .into_iter()
        .flatten()
        .all(|path| !path.is_dangling_symlink())
    }

    /// Check that a TOML string can be successfully deserialized into a [`Settings`] object.
    ///
    /// Returns the keys of `toml` that no setting reads.
    pub fn validate_str(toml: &str) -> Result<UnknownKeys, ValidationError> {
        let data_dir = atuin_common::dirs::unconfigured_data_dir();
        let file =
            Config::builder().add_source(ConfigFile::from_str(toml, FileFormat::Toml)).build()?;
        let config = Self::with_lenient_paths(
            Self::with_legacy_keys(
                Self::builder_with_data_dir(&data_dir)?
                    .add_source(CanonicalAliases::new(file.clone()))
                    .build()?,
            )?,
            Self::path_defaults(&data_dir),
        )?;

        let Checked {
            value: settings,
            unknown,
        } = unknown_keys::deserialize::<Self>(
            config,
            Some(&file.cache),
            &Self::LEGACY_KEYS,
            Self::UNCHECKED_KEYS,
        )?;
        settings.ui.validate()?;
        Ok(unknown)
    }
}

impl Default for Settings {
    fn default() -> Self {
        // if this panics something is very wrong, as the default config
        // does not build or deserialize into the settings struct
        Self::builder()
            .expect("Could not build default")
            .build()
            .expect("Could not build config")
            .try_deserialize()
            .expect("Could not deserialize config")
    }
}

/// The merged configuration that [`Settings::build_config`] loads.
struct LoadedConfig {
    merged: Config,
    /// The config file alone, or `None` when there is no config file.
    file: Option<config::Value>,
}

/// Error returned by [`Settings::validate_str`] when validation fails.
#[derive(Debug, Error)]
pub enum ValidationError {
    #[error(transparent)]
    Config(#[from] config::ConfigError),

    #[error(transparent)]
    Ui(#[from] UiValidationError),
}

#[cfg(test)]
pub(crate) fn test_local_timeout() -> Duration {
    let secs = atuin_common::env::var("ATUIN_TEST_LOCAL_TIMEOUT")
        .ok()
        .and_then(|x| x.parse::<f64>().ok())
        // this hardcoded value should be replaced by a simple way to get the
        // default local_timeout of Settings if possible
        .unwrap_or(2.0);
    Duration::try_from_secs_f64(secs).unwrap_or_else(|_| Duration::from_secs(2))
}

