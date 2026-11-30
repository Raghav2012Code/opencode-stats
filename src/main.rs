mod analytics;
#[cfg(test)]
mod benchmark;
mod cache;
mod config;
mod db;
mod stats_output;
#[cfg(test)]
mod test_support;
mod ui;
mod utils;

use std::path::PathBuf;

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use color_eyre::eyre::{Context, ContextCompat, Result, bail};

use crate::analytics::view::View;
use crate::cache::models_cache::{PricingCatalog, default_cache_path, refresh_pricing_catalog};
use crate::config::app_config::AppConfig;
use crate::config::theme_config::ThemeCatalog;
use crate::db::models::InputOptions;
use crate::db::queries::load_app_data;
use crate::stats_output::{StatsFormat, format_stats_line, stats_csv, stats_json};
use crate::ui::app::{App, print_exit_art};
use crate::ui::theme::{Theme, ThemeKind, ThemeMode};
use crate::utils::pricing::ZeroCostBehavior;
use crate::utils::time::TimeRange;

#[tokio::main]
async fn main() -> Result<()> {
    color_eyre::install()?;

    let cli = CliArgs::parse();
    // Loaded once and validated up front, so a typo in config.toml fails here rather
    // than silently falling back to a default. Reported as one line, like every other
    // startup failure, so the scripted surfaces stay pipeable.
    let app_config = match AppConfig::load() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    };
    let database_path = configured_database_path(
        cli.database_path,
        app_config.app.database_path().map(PathBuf::from),
    );
    // Resolved once, before either surface runs: a reload reuses the same store.
    let hermes_path = if cli.no_hermes {
        None
    } else {
        crate::db::hermes::discover()
    };
    let pi_sessions_dir = if cli.no_pi {
        None
    } else {
        crate::db::pi::discover()
    };
    let view = app_config.view.view();
    let brand = app_config.brand.brand()?;
    let show_exit_art = brand.show_exit_art;
    let reload_every = app_config.app.reload_interval()?;

    if let Some(command) = cli.command {
        return run_command(
            command,
            database_path,
            hermes_path,
            pi_sessions_dir,
            cli.ignore_zero,
            view,
        )
        .await;
    }

    let page = app_config.app.page()?;
    let range = app_config.app.range()?;

    let input_options = InputOptions {
        database_path,
        hermes_path,
        pi_sessions_dir,
    };

    let pricing = PricingCatalog::load().wrap_err("failed to load pricing catalog")?;
    let (_theme_kind, theme) =
        resolve_theme(cli.theme, &app_config).wrap_err("failed to resolve theme")?;
    let zero_cost_behavior = ZeroCostBehavior::from_ignore_zero(cli.ignore_zero);
    // The shell paints first; the database read lands in the background, like `R`.
    let mut app = App::loading(
        pricing,
        theme,
        zero_cost_behavior,
        input_options,
        page,
        range,
        view,
        brand,
        reload_every,
    )
    .with_fullscreen(cli.fullscreen);
    app.begin_initial_load();
    app.run().await?;
    if show_exit_art {
        print_exit_art();
    }
    Ok(())
}

/// Which database to read, in order: the `--db` flag, then `[app] db` from config. Both
/// are named paths, so they win over `OC_STATS_DB_PATH` and over auto-discovery, and a
/// named path that does not exist is an error rather than a quiet fallback to another
/// database (see `db::connection`).
fn configured_database_path(flag: Option<PathBuf>, config_db: Option<PathBuf>) -> Option<PathBuf> {
    flag.or(config_db)
}

#[derive(Debug, Parser)]
#[command(name = "oc-stats")]
#[command(version, about)]
struct CliArgs {
    #[command(subcommand)]
    command: Option<Command>,

    #[arg(
        long = "db",
        value_name = "PATH",
        global = true,
        help = "Path to OpenCode SQLite database file"
    )]
    database_path: Option<PathBuf>,

    #[arg(long = "theme", help = "Theme to use for the application")]
    theme: Option<ThemeMode>,

    #[arg(
        long = "ignore-zero",
        global = true,
        help = "Treat zero stored costs as missing and estimate them"
    )]
    ignore_zero: bool,

    #[arg(
        long = "no-hermes",
        global = true,
        help = "Leave Hermes usage out even when its store is found"
    )]
    no_hermes: bool,

    #[arg(
        long = "no-pi",
        global = true,
        help = "Leave Pi session usage out even when its sessions directory is found"
    )]
    no_pi: bool,

    #[arg(
        long = "fullscreen",
        help = "Run the dashboard in alternate-screen fullscreen mode"
    )]
    fullscreen: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    Cache {
        #[command(subcommand)]
        action: CacheCommand,
    },
    #[command(about = "Generate shell completions for oc-stats")]
    Completions {
        #[arg(value_enum)]
        shell: Shell,
    },
    #[command(
        about = "Print usage statistics for a range as one line",
        long_about = "Print usage statistics for a range as a single machine-readable line \
            with no colour or terminal codes, so the output stays pipeable.\n\n\
            Shape: range=<name> tokens=<n> input=<n> output=<n> cache=<n> \
            cost=<usd> sessions=<n> messages=<n> prompts=<n> models=<n> active_days=<n>\n\n\
            <name> is one of all|today|7d|30d. Token counts and cost are the \
            exact numbers the overview reports; cost is the known USD total \
            as a plain decimal (0 when nothing is priced) and models is the \
            number of distinct models used. messages counts user and assistant turns, and \
            prompts counts user turns."
    )]
    Stats {
        #[arg(
            long = "range",
            default_value = "all",
            value_parser = parse_stats_range,
            help = "Time range to report: all|today|7d|30d"
        )]
        range: TimeRange,
        #[arg(long = "format", value_enum, default_value_t = StatsFormat::Line)]
        format: StatsFormat,
        #[arg(
            long = "out",
            value_name = "PATH",
            help = "Write the output to this file instead of stdout"
        )]
        out: Option<PathBuf>,
    },
}

/// The bytes a `stats` run produces: identical whether they go to a file or to stdout.
fn stats_content(
    format: StatsFormat,
    snapshot: &crate::analytics::AnalyticsSnapshot,
    range: TimeRange,
) -> color_eyre::eyre::Result<String> {
    Ok(match format {
        StatsFormat::Line => format!("{}\n", format_stats_line(snapshot, range)),
        StatsFormat::Json => format!("{}\n", serde_json::to_string(&stats_json(snapshot, range))?),
        StatsFormat::Csv => stats_csv(snapshot, range),
    })
}

fn parse_stats_range(value: &str) -> std::result::Result<TimeRange, String> {
    TimeRange::from_cli_name(value)
        .ok_or_else(|| format!("invalid range '{value}': expected one of all|today|7d|30d"))
}

#[derive(Debug, Subcommand)]
#[command(about = "Manage the local cache of model pricing data")]
enum CacheCommand {
    #[command(about = "Show the path to the local pricing cache file")]
    Path,
    #[command(about = "Update the local pricing cache")]
    Update,
    #[command(about = "Clean the local pricing cache")]
    Clean,
}

async fn run_command(
    command: Command,
    database_path: Option<PathBuf>,
    hermes_path: Option<PathBuf>,
    pi_sessions_dir: Option<PathBuf>,
    ignore_zero: bool,
    view: View,
) -> Result<()> {
    match command {
        Command::Stats { range, format, out } => {
            // The stats surface is meant for scripts: one line on stderr naming the
            // failure, and a non-zero exit, rather than a multi-line report.
            let data = match load_app_data(&InputOptions {
                database_path,
                hermes_path,
                pi_sessions_dir,
            }) {
                Ok(data) => data,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(1);
                }
            };
            let pricing = PricingCatalog::load().wrap_err("failed to load pricing catalog")?;
            let snapshot = crate::analytics::build_snapshot_view(
                &data,
                &pricing,
                range,
                ZeroCostBehavior::from_ignore_zero(ignore_zero),
                view,
            );
            let content = match stats_content(format, &snapshot, range) {
                Ok(content) => content,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(1);
                }
            };
            match out {
                Some(path) => match std::fs::write(&path, &content) {
                    Ok(()) => {
                        println!("{}", path.display());
                        Ok(())
                    }
                    Err(err) => {
                        eprintln!("error: could not write {}: {err}", path.display());
                        std::process::exit(1);
                    }
                },
                None => {
                    print!("{content}");
                    Ok(())
                }
            }
        }
        Command::Cache { action } => match action {
            CacheCommand::Path => {
                println!("{}", default_cache_path()?.display());
                Ok(())
            }
            CacheCommand::Update => {
                println!("Updating pricing cache...");
                let path = default_cache_path()?;
                let current = PricingCatalog::load().ok();
                let message = finalize_cache_update(
                    &path,
                    current.as_ref(),
                    refresh_pricing_catalog(path.clone())
                        .await
                        .map_err(color_eyre::eyre::Error::from),
                )?;
                println!("{message}");
                Ok(())
            }
            CacheCommand::Clean => {
                let path = default_cache_path()?;
                if path.exists() {
                    std::fs::remove_file(&path)
                        .wrap_err_with(|| format!("failed to remove {}", path.display()))?;
                }
                println!("Cleaned {}", path.display());
                Ok(())
            }
        },
        Command::Completions { shell } => {
            let mut cmd = CliArgs::command();
            let name = cmd.get_name().to_string();
            clap_complete::generate(shell, &mut cmd, name, &mut std::io::stdout());
            Ok(())
        }
    }
}

fn finalize_cache_update(
    path: &std::path::Path,
    current: Option<&PricingCatalog>,
    result: Result<PricingCatalog>,
) -> Result<String> {
    match result {
        Ok(_) => Ok(format!("Updated {}", path.display())),
        Err(err) => {
            let fallback_hint = current
                .map(PricingCatalog::refresh_failure_hint)
                .unwrap_or("current pricing fallback status is unknown");
            Err(err.wrap_err(format!(
                "failed to update {}; {fallback_hint}",
                path.display()
            )))
        }
    }
}

fn resolve_theme(
    cli_theme: Option<ThemeMode>,
    app_config: &AppConfig,
) -> Result<(ThemeKind, Theme)> {
    let catalog = ThemeCatalog::load().wrap_err("failed to load theme catalog")?;

    let mode = cli_theme.unwrap_or(app_config.theme.default);
    let kind = mode.resolve();
    let selected_name = match kind {
        ThemeKind::Dark => app_config.theme.dark.as_str(),
        ThemeKind::Light => app_config.theme.light.as_str(),
    };

    let selected = catalog.get(selected_name).wrap_err_with(|| {
        format!(
            "theme '{selected_name}' not found; available themes: {}",
            catalog.names().join(", ")
        )
    })?;

    if selected.kind != kind {
        bail!(
            "theme '{selected_name}' has type {:?}, expected {:?}",
            selected.kind,
            kind
        );
    }

    Ok((kind, selected.theme.clone()))
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre::{Result, eyre};

    use super::{configured_database_path, finalize_cache_update, stats_content};
    use crate::analytics::build_snapshot;
    use crate::cache::models_cache::{PricingAvailability, PricingCatalog};
    use crate::config::app_config::AppConfig;
    use crate::db::models::{AppData, ImportStats};
    use crate::stats_output::{StatsFormat, format_stats_line, stats_csv, stats_json};
    use crate::test_support::unique_temp_dir;
    use crate::ui::app::Page;
    use crate::utils::pricing::ZeroCostBehavior;
    use crate::utils::time::TimeRange;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    fn empty_snapshot() -> crate::analytics::AnalyticsSnapshot {
        let data = AppData {
            events: Vec::new(),
            messages: Vec::new(),
            session_records: Vec::new(),
            import_stats: ImportStats::default(),
        };
        build_snapshot(
            &data,
            &test_catalog(PricingAvailability::Empty),
            TimeRange::All,
            ZeroCostBehavior::KeepZero,
        )
    }

    #[test]
    fn the_database_error_reads_as_a_single_line() {
        let err = crate::db::errors::Error::database_not_found(vec![PathBuf::from(
            r"C:\nope\missing.db",
        )]);
        let message = format!("error: {err}");

        assert_eq!(
            message.lines().count(),
            1,
            "the stats surface prints exactly one line: {message}"
        );
        assert!(message.contains(r"C:\nope\missing.db"));
        // `{err:#}` is what the interactive report uses; it folds in the cause chain and
        // is deliberately not the formatter for scripted output.
        assert!(format!("error: {err:#}").lines().count() >= 1);
    }

    #[test]
    fn stats_content_matches_the_serializers() {
        let snapshot = empty_snapshot();

        assert_eq!(
            stats_content(StatsFormat::Line, &snapshot, TimeRange::All).unwrap(),
            format!("{}\n", format_stats_line(&snapshot, TimeRange::All)),
        );
        assert_eq!(
            stats_content(StatsFormat::Json, &snapshot, TimeRange::All).unwrap(),
            format!(
                "{}\n",
                serde_json::to_string(&stats_json(&snapshot, TimeRange::All)).unwrap()
            ),
        );
        // CSV carries its own trailing newline, so nothing extra is added.
        assert_eq!(
            stats_content(StatsFormat::Csv, &snapshot, TimeRange::All).unwrap(),
            stats_csv(&snapshot, TimeRange::All),
        );
    }

    #[test]
    fn the_written_file_holds_exactly_what_stdout_would() {
        let snapshot = empty_snapshot();
        let dir = unique_temp_dir("out-test");
        std::fs::create_dir_all(&dir).unwrap();

        for (format, name) in [
            (StatsFormat::Line, "stats.txt"),
            (StatsFormat::Json, "stats.json"),
            (StatsFormat::Csv, "stats.csv"),
        ] {
            let content = stats_content(format, &snapshot, TimeRange::All).unwrap();
            let path = dir.join(name);
            std::fs::write(&path, &content).unwrap();

            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn writing_into_a_missing_directory_fails_instead_of_inventing_it() {
        let missing = std::env::temp_dir()
            .join("oc-stats-absent-dir")
            .join("nested")
            .join("stats.txt");

        assert!(
            std::fs::write(&missing, "x").is_err(),
            "a missing parent must be an error, not a silent mkdir"
        );
        assert!(!missing.parent().unwrap().exists());
    }

    #[test]
    fn the_flag_beats_the_configured_database_and_config_is_used_without_one() {
        let flag = PathBuf::from("from-flag.db");
        let configured = PathBuf::from("from-config.db");

        assert_eq!(
            configured_database_path(Some(flag.clone()), Some(configured.clone())),
            Some(flag)
        );
        assert_eq!(
            configured_database_path(None, Some(configured.clone())),
            Some(configured)
        );
        assert_eq!(configured_database_path(None, None), None);
    }

    #[test]
    fn a_default_config_changes_nothing_about_the_output() {
        // The regression guard for the whole personalisation spec: with no config, or a
        // config that sets nothing, every surface reports exactly what it did before.
        let absent = AppConfig::default();
        let empty: AppConfig = toml::from_str("[app]\n[theme]\n").unwrap();

        for config in [absent, empty] {
            assert_eq!(config.app.page().unwrap(), Page::Overview);
            assert_eq!(config.app.range().unwrap(), TimeRange::All);
            assert_eq!(config.app.database_path(), None);

            let snapshot = empty_snapshot();
            for format in [StatsFormat::Line, StatsFormat::Json, StatsFormat::Csv] {
                assert_eq!(
                    stats_content(format, &snapshot, config.app.range().unwrap()).unwrap(),
                    stats_content(format, &snapshot, TimeRange::All).unwrap(),
                    "a default config must not change {format:?} output"
                );
            }
        }
    }

    #[test]
    fn every_image_the_readme_references_exists() {
        let readme = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md"))
            .expect("the README is part of the repository");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));

        let mut missing = Vec::new();
        let mut checked = 0;
        for token in readme.split('"') {
            let Some(relative) = token.strip_prefix("./").or(Some(token)) else {
                continue;
            };
            if !relative.starts_with("images/") {
                continue;
            }
            checked += 1;
            if !root.join(relative).exists() {
                missing.push(relative.to_string());
            }
        }

        assert!(
            checked >= 4,
            "expected the README to show its screenshots, found {checked}"
        );
        assert!(
            missing.is_empty(),
            "the README references missing images: {missing:?}"
        );
    }

    fn test_catalog(availability: PricingAvailability) -> PricingCatalog {
        PricingCatalog {
            models: BTreeMap::new(),
            cache_path: PathBuf::from("/tmp/models.json"),
            refresh_needed: false,
            availability,
            load_notice: None,
        }
    }

    #[test]
    fn cache_update_success_keeps_success_message() {
        let path = Path::new("/tmp/models.json");
        let result = finalize_cache_update(
            path,
            None,
            Ok::<PricingCatalog, _>(test_catalog(PricingAvailability::Cached)),
        )
        .unwrap();

        assert_eq!(result, "Updated /tmp/models.json");
    }

    #[test]
    fn cache_update_failure_returns_error_with_fallback_hint() {
        let path = Path::new("/tmp/models.json");
        let err = finalize_cache_update(
            path,
            Some(&test_catalog(PricingAvailability::OverridesOnly)),
            Err(eyre!("network down")),
        )
        .unwrap_err();

        let message = format!("{err:#}");
        assert!(message.contains("failed to update /tmp/models.json"));
        assert!(message.contains("using local pricing overrides only"));
    }

    #[test]
    fn cache_update_failure_without_catalog_still_returns_error() {
        let path = Path::new("/tmp/models.json");
        let result: Result<PricingCatalog> = Err(eyre!("network down"));
        let err = finalize_cache_update(path, None, result).unwrap_err();

        assert!(format!("{err:#}").contains("current pricing fallback status is unknown"));
    }

    #[test]
    fn cli_parses_fullscreen_flag() {
        use clap::Parser;

        let default_args = super::CliArgs::try_parse_from(["oc-stats"]).unwrap();
        assert!(!default_args.fullscreen);

        let fullscreen_args = super::CliArgs::try_parse_from(["oc-stats", "--fullscreen"]).unwrap();
        assert!(fullscreen_args.fullscreen);
    }
}
