use std::fs::File;
use std::io::{IsTerminal as _, Write, stderr, stdout};
use std::num::NonZeroU32;
use std::sync::Arc;

use atuin_client::database::{
    Context, DbSearchMode, OptFilters, Sqlite, current_context, ranking_terms,
};
use atuin_client::history::store::HistoryStore;
use atuin_client::history::{AuthorPattern, History, HistoryId};
use atuin_client::ordering::reorder_fuzzy;
use atuin_client::record::sqlite_store::SqliteStore;
use atuin_client::settings::{FilterMode, KeymapMode, RequestedSearchMode, Settings};
use atuin_client::theme::Theme;
use atuin_client::tui::cursor;
use atuin_common::encryption::paseto_v4;
use atuin_common::filter::OrFilter;
use atuin_common::string::EscapeNonPrintablePosixExt as _;
use atuin_common::userio::log::Held;
use atuin_common::{userio, utils};
use clap::Parser;
use eyre::{Context as _, Result};
use futures_util::TryStreamExt as _;
use tracing::instrument;

use super::history::{JsonStyle, ListMode};

mod engines;
mod history_list;
mod inspector;
mod interactive;
pub mod keybindings;
mod syntax;
mod whats_new;

use atuin_common::time::TimeZoneSpec;

use crate::i18n::fl;

#[allow(clippy::struct_excessive_bools, clippy::struct_field_names)]
#[derive(Parser, Debug)]
pub struct Cmd {
    #[arg(long, short, help = fl!("arg-search-cwd"))]
    cwd: Option<String>,

    #[arg(long, help = fl!("arg-search-exclude-cwd"))]
    exclude_cwd: Option<String>,

    #[arg(long, short, help = fl!("arg-search-exit"))]
    exit: Vec<i64>,

    #[arg(long, help = fl!("arg-search-exclude-exit"))]
    exclude_exit: Vec<i64>,

    #[arg(
        long,
        short,
        help = fl!("arg-search-before"),
        long_help = fl!("arg-search-before", "long")
    )]
    before: Option<String>,

    #[arg(long, help = fl!("arg-search-after"))]
    after: Option<String>,

    #[arg(long, help = fl!("arg-search-limit"))]
    limit: Option<NonZeroU32>,

    #[arg(long, help = fl!("arg-search-offset"))]
    offset: Option<u32>,

    #[arg(long, short, help = fl!("arg-search-interactive"))]
    interactive: bool,

    #[arg(long, help = fl!("arg-search-filter-mode"))]
    filter_mode: Option<FilterMode>,

    #[arg(long = "filter-modes", value_delimiter = ',', help = fl!("arg-search-filter-modes"))]
    filter_modes: Option<Vec<FilterMode>>,

    #[arg(
        long,
        help = fl!("arg-search-search-mode"),
        long_help = fl!("arg-search-search-mode", "long")
    )]
    search_mode: Option<RequestedSearchMode>,

    #[arg(long, hide = true, help = fl!("arg-search-shell-up-key-binding"))]
    shell_up_key_binding: bool,

    #[arg(long, default_value = "auto", help = fl!("arg-search-keymap-mode"))]
    keymap_mode: KeymapMode,

    #[arg(long, help = fl!("arg-search-human"))]
    human: bool,

    query: Vec<String>,

    #[arg(long, help = fl!("arg-cmd-only"))]
    cmd_only: bool,

    #[arg(long, help = fl!("arg-print0"))]
    print0: bool,

    #[arg(long, help = fl!("arg-search-delete"))]
    delete: bool,

    #[arg(
        long,
        conflicts_with_all = ["limit", "offset"],
        help = fl!("arg-search-delete-it-all")
    )]
    delete_it_all: bool,

    #[arg(long, short, help = fl!("arg-search-reverse"))]
    reverse: bool,

    #[arg(
        long,
        visible_alias = "tz",
        help = fl!("arg-search-timezone"),
        long_help = fl!("arg-search-timezone", "long")
    )]
    // `num_args = 0..=1` allows a user to run `atuin search --tz` with no argument to `--tz`. This
    // does the same thing as not providing the flag, but we previously allowed it (via an
    // `Option<Option<T>>` field type), so let's keep supporting it to avoid breaking existing
    // scripts.
    #[arg(allow_hyphen_values = true, num_args = 0..=1)]
    timezone: Option<TimeZoneSpec>,

    #[arg(
        long,
        short,
        help = fl!("arg-search-format"),
        long_help = fl!("arg-search-format", "long")
    )]
    format: Option<String>,

    #[arg(
        long,
        value_enum,
        conflicts_with_all = [
            "interactive", "human", "cmd_only", "format", "print0", "delete", "delete_it_all"
        ],
        help = fl!("arg-history-style"),
        long_help = fl!("arg-history-style", "long")
    )]
    style: Option<JsonStyle>,

    #[arg(long, help = fl!("arg-search-inline-height"))]
    inline_height: Option<u16>,

    #[arg(long, help = fl!("arg-search-author"), long_help = fl!("arg-search-author", "long"))]
    author: Vec<AuthorPattern>,

    #[arg(long, help = fl!("arg-search-include-duplicates"))]
    include_duplicates: bool,

    // Show only commands for a specific host.
    #[arg(short = 'm', long, visible_alias = "hn")]
    #[arg(allow_hyphen_values = true)]
    hostname: Option<String>,

    // Show only commands for a specific user.
    #[arg(short, long, visible_alias = "un")]
    #[arg(allow_hyphen_values = true)]
    username: Option<String>,

    // Show only commands for a specific session.
    #[arg(short, long)]
    session: Option<String>,

    // Show hostnames and users available to the current sync user.
    #[arg(short, long = "list")]
    list: bool,

    #[arg(long, hide = true, help = fl!("arg-search-result-file"))]
    result_file: Option<String>,

    #[arg(long, help = fl!("arg-search-shell"), long_help = fl!("arg-search-shell", "long"))]
    shell: Vec<String>,
}

impl Cmd {
    /// Returns true if this search command will run in interactive (TUI) mode
    pub fn is_interactive(&self) -> bool {
        self.interactive
    }

    // clippy: please write this instead
    // clippy: now it has too many lines
    // me: I'll do it later OKAY
    #[allow(clippy::too_many_lines)]
    #[instrument(level = "trace", skip_all, err(level = "debug"))]
    pub async fn run(
        mut self,
        db: Sqlite,
        mut settings: Settings,
        store: SqliteStore,
        theme: &Theme,
        held: &Held,
    ) -> Result<()> {
        let query = if self.query.is_empty() {
            atuin_common::env::var("ATUIN_QUERY").map_or_else(
                |_| vec![],
                |query| query.split(' ').map(std::string::ToString::to_string).collect(),
            )
        } else {
            std::mem::take(&mut self.query)
        };

        if self.interactive && (self.hostname.is_some() || self.username.is_some()) {
            // --interactive cannot be used with --hostname or --username
            eprintln!("\"--interactive\" is not compatible with \"--hostname\" or \"--username\".");
            return Ok(());
        }

        let action = Action::from_args(&self, &query)?;

        if let Some(search_mode) = self.search_mode {
            settings.requested_search_mode = search_mode;
        }
        if let Some(filter_mode) = self.filter_mode {
            settings.filter_mode = Some(filter_mode);
        }
        if let Some(inline_height) = self.inline_height {
            settings.inline_height = inline_height;
        }

        settings.shell_up_key_binding = self.shell_up_key_binding;

        // `keymap_mode` specified in config.toml overrides the `--keymap-mode`
        // option specified in the keybindings.
        settings.keymap_mode = match settings.keymap_mode {
            KeymapMode::Auto => self.keymap_mode,
            value => value,
        };
        settings.keymap_mode_shell = self.keymap_mode;
        let settings = Arc::new(settings);

        let encryption_key = paseto_v4::Key::try_load_or_generate(&settings.key_path)
            .context("could not load or generate encryption key")?;

        let host_id = settings.host_id().await?;
        let history_store = HistoryStore::new(store.clone(), host_id, encryption_key);

        if self.list {
            let results = db.list_hostnames().await?;

            println!("{:<40} | {:<20}", "Hostname", "Username");
            println!("{:-<40}-|-{:-<20}", "", "");
            for element in results {
                let v: Vec<&str> = element.hostname.split(':').collect();
                println!("{:<40} | {:<20}", v[0], v[1]);
            }
            std::process::exit(0);
        }

        if self.interactive {
            let item =
                interactive::history(&query, &settings, db, &history_store, theme, held).await?;

            if let Some(result_file) = self.result_file {
                let mut file = File::create(result_file)?;
                write!(file, "{item}")?;
            } else if !stdout().is_terminal() {
                // stdout is not a terminal - likely command substitution like VAR=$(atuin search -i)
                // Write to stdout so it gets captured. This requires some care on Windows, as the current
                // console code page or `[Console]::OutputEncoding` on PowerShell may be different from UTF-8.
                println!("{item}");
            } else if stderr().is_terminal() {
                eprintln!("{}", item.escape_non_printable());
            } else {
                eprintln!("{item}");
            }
        } else {
            // An empty `--author` / `--shell` list means no filtering on that field.
            let authors = OrFilter::from_list(self.author).unwrap_or_default();
            let shells = OrFilter::from_list(self.shell).unwrap_or_default();
            let tz = self.timezone.unwrap_or_else(|| settings.timezone.clone());

            let opt_filter = OptFilters {
                exit: &self.exit,
                exclude_exit: &self.exclude_exit,
                only_failed: false,
                cwd: self.cwd.as_deref(),
                exclude_cwd: self.exclude_cwd.as_deref(),
                before: self.before.as_deref(),
                after: self.after.as_deref(),
                limit: self.limit.map(|limit| i64::from(limit.get())),
                offset: self.offset.map(i64::from),
                reverse: self.reverse,
                include_duplicates: self.include_duplicates || action.deletes(),
                hostname: self.hostname.as_deref(),
                username: self.username.as_deref(),
                session: self.session.as_deref(),
                authors: authors.as_slice_filter(),
                shells: shells.as_slice_filter(),
                timezone: tz.clone(),
                dialect: settings.dialect,
                exclude_id: action.excluded_id(),
            };

            let filter_modes = self.filter_modes.as_deref();
            let entries =
                run_non_interactive(&settings, opt_filter, filter_modes, &query, &db).await?;
            let matched = !entries.is_empty();

            if action.deletes() {
                for entry in &entries {
                    userio::log::info!("history-deleting", id = entry.id.to_string());
                }

                super::history::delete_history_entries(&settings, &history_store, &db, entries)
                    .await?;
            } else {
                let format = self.format.as_deref().unwrap_or(settings.history_format.as_str());

                super::history::print_list(
                    &entries,
                    ListMode::from_flags(self.human, self.cmd_only, self.style),
                    Some(format),
                    self.print0,
                    true,
                    &tz,
                );
            }

            // Print before exiting so that `--style json` still writes `[]` when nothing matches.
            if !matched {
                std::process::exit(1)
            }
        }
        Ok(())
    }
}

/// What `atuin search` does with the entries that it finds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// Print the entries.
    List,
    /// Delete every entry that matches, including older runs of each command.
    DeleteMatches,
    /// Delete the entries in a `--limit`/`--offset` window, counted one history entry at a time.
    ///
    /// The window was asked for with `--include-duplicates`, so the search without `--delete`
    /// lists the same entries.
    DeleteWindow,
}

/// Errors returned by [`Action::from_args`].
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
enum DeleteArgsError {
    #[error("{}", fl!("search-delete-needs-query"))]
    NoQuery,
    #[error("{}", fl!("search-delete-it-all-with-query"))]
    DeleteItAllWithQuery,
    #[error("{}", fl!("search-delete-window-needs-duplicates"))]
    WindowWithoutDuplicates,
}

impl Action {
    /// Read the action from the flags of `cmd`.
    ///
    /// `query` is the query from the arguments, or from `ATUIN_QUERY` when they hold none.
    fn from_args(cmd: &Cmd, query: &[String]) -> Result<Self, DeleteArgsError> {
        if !(cmd.delete || cmd.delete_it_all) {
            return Ok(Self::List);
        }
        // // A `--limit` window bounds what `--delete` removes, so it may stand in for a query.
        // if cmd.delete && query.is_empty() && cmd.limit.is_none() {
        //     return Err(DeleteArgsError::NoQuery);
        // }
        // if cmd.delete_it_all && !query.is_empty() {
        //     return Err(DeleteArgsError::DeleteItAllWithQuery);
        // }
        if cmd.limit.is_none() && cmd.offset.is_none() {
            return Ok(Self::DeleteMatches);
        }
        if !cmd.include_duplicates {
            return Err(DeleteArgsError::WindowWithoutDuplicates);
        }
        Ok(Self::DeleteWindow)
    }

    const fn deletes(self) -> bool {
        match self {
            Self::List => false,
            Self::DeleteMatches | Self::DeleteWindow => true,
        }
    }

    /// The entry that the search leaves out, if any.
    ///
    /// The shell hook saves the running command before the search starts, and that entry would
    /// take a place in a deletion window. `ATUIN_HISTORY_ID` holds its id. Without a window,
    /// deletion removes the running command if it matches, so that a query that holds a secret
    /// leaves no trace in history.
    fn excluded_id(self) -> Option<HistoryId> {
        match self {
            Self::DeleteWindow => atuin_common::env::var("ATUIN_HISTORY_ID").ok()?.parse().ok(),
            Self::List | Self::DeleteMatches => None,
        }
    }
}

// This is supposed to more-or-less mirror the command line version, so ofc
// it is going to have a lot of args
async fn run_non_interactive(
    settings: &Settings,
    filter_options: OptFilters<'_>,
    filter_modes: Option<&[FilterMode]>,
    query: &[String],
    db: &Sqlite,
) -> Result<Vec<History>> {
    let current_dir;
    let current_dir_str;

    let dir = if filter_options.cwd == Some(".") {
        current_dir = utils::get_current_dir();
        current_dir_str = current_dir.to_string_lossy();
        Some(&*current_dir_str)
    } else {
        filter_options.cwd
    };

    let context = current_context(settings).await?;

    let opt_filter = OptFilters {
        cwd: dir,
        ..filter_options
    };

    // Search the requested modes in priority order, falling back to the single
    // configured default when no explicit list is given.
    let modes = match filter_modes {
        Some(modes) if !modes.is_empty() => modes.to_vec(),
        _ => vec![settings.default_filter_mode(context.vcs_root.is_some())],
    };

    search_filter_modes(
        db,
        settings.search_mode().closest_db_mode(),
        &context,
        &modes,
        query.join(" ").as_str(),
        opt_filter,
    )
    .await
}

/// Search an ordered list of filter modes, highest priority first.
///
/// Without a limit, the results of the first mode that returns any match are used.
/// With a limit, commands are accumulated across modes (higher-priority first) until the
/// limit is filled or all modes are exhausted, paging deeper into a mode when
/// de-duplication leaves it short. Unless `--include-duplicates` is set, a command
/// contributed by a higher-priority mode is dropped from lower-priority ones. The user's
/// `offset` then applies to the combined, ordered result stream.
///
/// The matches on a page are the same in every search mode. A fuzzy search ranks each mode's
/// matches within the page.
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss)]
async fn search_filter_modes(
    db: &Sqlite,
    search_mode: DbSearchMode,
    context: &Context,
    modes: &[FilterMode],
    query: &str,
    opt_filter: OptFilters<'_>,
) -> Result<Vec<History>> {
    // A negative limit means no limit, as it does in SQLite.
    let Some(limit) = opt_filter.limit.filter(|&limit| limit >= 0) else {
        // Without a limit, return the results of the first mode that yields a match.
        for &filter_mode in modes {
            let found =
                db.search(search_mode, filter_mode, context, query, opt_filter.clone()).await?;
            if !found.is_empty() {
                return Ok(found);
            }
        }
        return Ok(Vec::new());
    };

    // The offset pages the combined stream, so collect enough to cover offset + limit.
    let offset = opt_filter.offset.unwrap_or(0).max(0);
    let target = offset.saturating_add(limit);

    // The matches of each mode, newest first.
    let mut matches: Vec<Vec<History>> = Vec::with_capacity(modes.len());
    let mut collected = 0;
    // Commands already contributed by a higher-priority mode, so each appears only once.
    let mut seen = std::collections::HashSet::new();

    'modes: for &filter_mode in modes {
        // Page through this mode from its own start, advancing the offset, until we've
        // collected enough or exhausted its results. Over-fetch by the number of
        // already-seen commands - the most this mode could collide with - so a single
        // query usually suffices.
        let mut page_offset = 0;
        matches.push(Vec::new());
        loop {
            let remaining = target - collected;
            if remaining <= 0 {
                break 'modes;
            }

            let fetch = remaining + seen.len() as i64;
            let mut found = db
                .search_rows(search_mode, filter_mode, context, query, &OptFilters {
                    limit: Some(fetch),
                    offset: Some(page_offset),
                    ..opt_filter.clone()
                })?
                .try_collect::<Vec<_>>()
                .await?;

            let fetched = found.len() as i64;
            if !opt_filter.include_duplicates {
                found.retain(|h| seen.insert(h.command.clone()));
            }
            collected += found.len() as i64;
            matches.last_mut().expect("this mode's matches were pushed").append(&mut found);

            // A short page means this mode has no more results to page through.
            if fetched < fetch {
                break;
            }
            page_offset += fetched;
        }
    }

    // Rank only what is on the page. Ranking everything that was collected would move matches
    // between pages, because each page collects more than the page before it.
    let terms = ranking_terms(query);
    let (mut skip, mut take) = (offset as usize, limit as usize);
    let mut results = Vec::new();
    for found in matches {
        let page: Vec<_> = found.iter().skip(skip).take(take).cloned().collect();
        skip = skip.saturating_sub(found.len());
        take -= page.len();
        results.extend(reorder_fuzzy(search_mode, &terms, page));
    }
    Ok(results)
}

#[instrument(level = "trace", skip_all, err)]
pub async fn prepare_index(settings: &Arc<Settings>) -> Result<()> {
    use engines::AnySearchEngine;
    #[cfg(feature = "daemon")]
    if let AnySearchEngine::Daemon(mut search) = engines::engine(settings.search_mode(), settings) {
        search.prepare_index().await?;
    }
    Ok(())
}

