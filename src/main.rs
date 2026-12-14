use clap::{CommandFactory, Parser, Subcommand};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

mod cli_docs;

use anyhow::{Context as _, Result, bail};
use fs_err::{read_to_string, write};
use serde_json::json;

use anyhow::anyhow;
use log::warn;
#[cfg(feature = "self-update")]
use rv::cli::update_rv;
use rv::cli::{
    Context, OutputFormat, RCommandLookup, ResolveMode, SCRIPT_CONFIG_RE, SyncHelper, export_renv,
    extract_script_config, find_r_repositories, init, init_structure, migrate_renv,
    resolve_dependencies, resolve_r_lookup, tree,
};
use rv::r_finder::get_r_from_path;
use rv::system_req::{SysDep, SysInstallationStatus};
use rv::{
    AddOptions, Cache, FetchPackage, Http, RepositoryOperation as LibRepositoryOperation,
    SystemInfo, hash_string,
};
use rv::{
    CacheInfo, Config, GitExecutor, ProjectSummary, RepositoryAction, RepositoryMatcher,
    RepositoryPositioning, RepositoryUpdates, Version, activate, add_packages, deactivate,
    execute_repository_action, parse_add_package_spec, read_and_verify_config,
    resolve_add_options_reference_with_executor, system_req,
};

/// rv, the R package manager
#[derive(Parser)]
#[clap(version = env!("RV_LONG_VERSION"), author, about, subcommand_negates_reqs = true)]
pub struct Cli {
    #[command(flatten)]
    verbose: clap_verbosity_flag::Verbosity,

    /// Output in JSON format. This will also ignore the --verbose flag and not log anything.
    #[clap(long, global = true)]
    json: bool,

    /// Stream NDJSON progress events to stdout while suppressing any other output.
    /// Intended for IDE / GUI integration.
    #[clap(long, global = true, conflicts_with = "json")]
    emit_events: bool,

    /// Path to a config file other than rproject.toml in the current directory
    #[clap(short = 'c', long, default_value = "rproject.toml", global = true)]
    pub config_file: PathBuf,

    #[clap(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum Command {
    /// Creates a new rv project
    Init {
        #[clap(value_parser, default_value = ".")]
        project_directory: PathBuf,
        #[clap(short = 'r', long)]
        /// Specify a non-default R version
        r_version: Option<Version>,
        #[clap(long)]
        /// Do no populated repositories
        no_repositories: bool,
        #[clap(long, action = clap::ArgAction::Append)]
        /// Add simple package to the config (repeatable, e.g. --add pkg1 --add pkg2)
        add: Vec<String>,
        #[clap(long)]
        /// Turn off rv access through .rv R environment
        no_r_environment: bool,
        #[clap(long)]
        /// Force new init. This will replace content in your rproject.toml
        force: bool,
        #[clap(long)]
        /// Whether this project will use a sandbox
        sandbox: bool,
    },
    /// Migrate renv to rv
    Migrate {
        #[clap(subcommand)]
        subcommand: MigrateSubcommand,
    },
    /// Export rv project to other formats
    Export {
        #[clap(subcommand)]
        subcommand: ExportSubcommand,
    },
    /// Replaces the library using the lockfile when possible or solving the dependencies
    /// otherwise.
    Sync {
        /// Forces the usage of the R at the given path.
        /// If it doesn't match the R version in the `rproject.toml`, pass `--r-version` as well
        /// to force its use (in which case the lockfile will not be read nor updated) otherwise
        /// it will error.
        #[clap(long, env = rv::consts::R_BIN_ENV_VAR_NAME)]
        r_bin: Option<PathBuf>,
        /// Use this R version instead of the one in the config.
        /// If the R version doesn't match the config and `--r-bin` is not passed it will error.
        #[clap(long, env = rv::consts::R_VERSION_ENV_VAR_NAME)]
        r_version: Option<Version>,
        /// If you want to save the install logs for the package somewhere, use this flag.
        #[clap(long)]
        save_install_logs_in: Option<PathBuf>,
        /// Fail if the lockfile is missing or out of sync with the config.
        /// Intended for CI and reproducible installs.
        #[clap(long)]
        locked: bool,
    },
    /// Add packages to the project and sync
    Add {
        /// Package names or `owner/repo[@ref][:subdir]` shorthands for git repositories
        #[clap(value_parser, required = true)]
        packages: Vec<String>,
        #[clap(long)]
        /// Do not make any changes, only report what would happen if those packages were added
        dry_run: bool,
        #[clap(long)]
        /// Add packages to config file, but do not sync. No effect if --dry-run is used
        no_sync: bool,
        /// Forces the usage of the R at the given path. Its version must match the config's R
        /// version, otherwise it will error.
        #[clap(long, env = rv::consts::R_BIN_ENV_VAR_NAME)]
        r_bin: Option<PathBuf>,
        #[clap(flatten)]
        add_options: AddOptions,
    },
    /// Remove packages from the project and sync
    Remove {
        /// Packages to remove from config
        #[clap(value_parser, required = true)]
        packages: Vec<String>,
        /// Do not make any changes, only report what would happen if those packages were removed
        #[clap(long)]
        dry_run: bool,
        /// Remove packages from config file, but do not sync. No effect if --dry-run is used
        #[clap(long)]
        no_sync: bool,
        /// Forces the usage of the R at the given path. Its version must match the config's R
        /// version, otherwise it will error.
        #[clap(long, env = rv::consts::R_BIN_ENV_VAR_NAME)]
        r_bin: Option<PathBuf>,
    },
    /// Upgrade packages to the latest versions available
    Upgrade {
        #[clap(long)]
        dry_run: bool,
        /// Forces the usage of the R at the given path. Its version must match the config's R
        /// version, otherwise it will error.
        #[clap(long, env = rv::consts::R_BIN_ENV_VAR_NAME)]
        r_bin: Option<PathBuf>,
    },
    /// Dry run of what sync would do
    Plan {
        #[clap(short, long)]
        upgrade: bool,
        /// Use the R at the given path instead of discovering one.
        #[clap(long, env = rv::consts::R_BIN_ENV_VAR_NAME)]
        r_bin: Option<PathBuf>,
        /// Specify a R version different from the one in the config.
        /// The command will not error even if this R version is not found
        #[clap(long, env = rv::consts::R_VERSION_ENV_VAR_NAME)]
        r_version: Option<Version>,
        /// Fail if the lockfile is missing or out of sync with the config.
        /// Intended for CI and reproducible installs.
        #[clap(long)]
        locked: bool,
    },
    /// Provide a summary about the project status
    Summary {
        /// Use the R at the given path instead of discovering one.
        #[clap(long, env = rv::consts::R_BIN_ENV_VAR_NAME)]
        r_bin: Option<PathBuf>,
        /// Specify a R version different from the one in the config.
        /// The command will not error even if this R version is not found
        #[clap(long, env = rv::consts::R_VERSION_ENV_VAR_NAME)]
        r_version: Option<Version>,
    },
    /// Configure project settings
    Configure {
        #[command(subcommand)]
        subcommand: ConfigureSubcommand,
    },
    /// Formats the toml configuration file while preserving comments and spacing
    Fmt {
        // add a --check flag to check formatting without changing the file
        /// check the formatting without changing the file
        #[clap(long)]
        check: bool,
    },
    /// Shows the project packages in tree format
    Tree {
        #[clap(long)]
        /// How deep are we going in the tree: 1 == only root deps, 2 == root deps + their direct dep etc
        /// Defaults to showing everything
        depth: Option<usize>,
        #[clap(long)]
        /// Whether to not display the system dependencies on each leaf.
        /// This only does anything on supported platforms (eg some Linux), it's already
        /// hidden otherwise
        hide_system_deps: bool,
        /// Use the R at the given path instead of discovering one.
        #[clap(long, env = rv::consts::R_BIN_ENV_VAR_NAME)]
        r_bin: Option<PathBuf>,
        #[clap(long, env = rv::consts::R_VERSION_ENV_VAR_NAME)]
        /// Specify an R version different from the one in the config.
        /// The command will not error even if this R version is not found
        r_version: Option<Version>,
        #[clap(long)]
        /// Invert the tree to show which top-level dependencies depend on the specified package
        invert: Option<String>,
    },
    /// Returns the path for the library for the current project/system in UNIX format, even
    /// on Windows.
    Library {
        /// Use the R at the given path instead of discovering one.
        #[clap(long, env = rv::consts::R_BIN_ENV_VAR_NAME)]
        r_bin: Option<PathBuf>,
        /// Specify a R version different from the one in the config.
        /// The command will not error even if this R version is not found
        #[clap(long, env = rv::consts::R_VERSION_ENV_VAR_NAME)]
        r_version: Option<Version>,
    },
    /// Gives information about where the cache is for that project
    Cache,
    /// Simple information about the project
    Info {
        #[clap(long)]
        /// The relative library path
        library: bool,
        #[clap(long)]
        /// The R version specified in the config
        r_version: bool,
        /// The repositories specified in the config
        #[clap(long)]
        repositories: bool,
        /// The system library sandbox path, built on demand if missing.
        /// Prints an empty value when the project does not enable the sandbox
        #[clap(long)]
        sandbox: bool,
    },
    /// List the system dependencies needed by the dependency tree.
    /// This is currently only supported on various Linux distributions.
    ///
    /// The present/absent status may be wrong if a dependency was installed in
    /// a way that we couldn't detect (eg not via the main package manager of the OS).
    /// If a dependency that you know is installed but is showing up as
    Sysdeps {
        /// Only show the dependencies not detected on the system.
        #[clap(long)]
        only_absent: bool,

        /// Ignore the dependencies in that list from the output.
        /// For example if you have installed pandoc manually without using the OS package manager
        /// and want to not return it from this command.
        #[clap(long)]
        ignore: Vec<String>,
    },
    /// Activate a previously initialized rv project
    Activate {
        #[clap(long)]
        no_r_environment: bool,
    },
    /// Deactivate an rv project
    Deactivate,
    /// Run an Rscript command with the project library paths configured
    /// You can also embed a configuration in the script to make it self-contained and runnable
    /// outside of a rv project.
    /// All rv flags must precede the script.
    #[clap(trailing_var_arg = true)]
    Run {
        /// Do not sync the project library before running the command
        #[clap(long)]
        no_sync: bool,
        /// Forces the usage of the R at the given path. If it doesn't match the config's R
        /// version, pass `--r-version` as well to confirm; the lockfile is then neither used
        /// nor updated.
        #[clap(long, env = rv::consts::R_BIN_ENV_VAR_NAME)]
        r_bin: Option<PathBuf>,
        /// Use this R version instead of the one in the config (only differs from the config
        /// together with `--r-bin`, where it asserts the given R's version).
        #[clap(long, env = rv::consts::R_VERSION_ENV_VAR_NAME)]
        r_version: Option<Version>,
        #[clap(allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Generate CLI documentation (experimental - output format may change)
    Docs {
        #[clap(subcommand)]
        subcommand: DocsSubcommand,
    },
    /// Manage rv itself
    #[cfg(feature = "self-update")]
    #[clap(name = "self")]
    RvSelf {
        #[clap(subcommand)]
        subcommand: SelfSubcommand,
    },
}

#[cfg(feature = "self-update")]
#[derive(Debug, Subcommand)]
pub enum SelfSubcommand {
    /// Update rv to the latest version
    Update,
}

#[derive(Debug, Subcommand)]
pub enum DocsSubcommand {
    /// Print complete CLI documentation for all commands (experimental - output format may change)
    Cli {
        /// Output format: markdown or json
        #[clap(long, default_value = "markdown")]
        format: String,
    },
    /// Print a terse list of all available commands (experimental - output format may change)
    CliCmds {
        /// Hide the description for each command
        #[clap(long)]
        no_description: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfigureSubcommand {
    /// Configure project repositories
    Repository {
        #[clap(subcommand)]
        operation: RepositoryOperation,
    },
}

#[derive(Debug, Subcommand)]
pub enum RepositoryOperation {
    /// Add a new repository
    Add {
        /// Repository alias
        alias: String,
        /// Repository URL
        #[clap(long)]
        url: String,
        /// Enable force_source for this repository
        #[clap(long)]
        force_source: bool,
        /// Add as first repository
        #[clap(long, conflicts_with_all = ["last", "before", "after"])]
        first: bool,
        /// Add as last repository (default)
        #[clap(long, conflicts_with_all = ["first", "before", "after"])]
        last: bool,
        /// Add before the specified alias
        #[clap(long, conflicts_with_all = ["first", "last", "after"])]
        before: Option<String>,
        /// Add after the specified alias
        #[clap(long, conflicts_with_all = ["first", "last", "before"])]
        after: Option<String>,
    },
    /// Replace an existing repository (keeps original alias if not specified)
    Replace {
        /// Repository alias to replace
        old_alias: String,
        /// New repository alias (optional, keeps original if not specified)
        #[clap(long)]
        alias: Option<String>,
        /// Repository URL
        #[clap(long)]
        url: String,
        /// Enable/disable force_source for this repository
        #[clap(long)]
        force_source: bool,
    },
    /// Update an existing repository (partial updates)
    Update {
        /// Repository alias to update (if not using --match-url)
        target_alias: Option<String>,
        /// Match repository by URL instead of alias
        #[clap(long, conflicts_with = "target_alias")]
        match_url: Option<String>,
        /// New repository alias
        #[clap(long)]
        alias: Option<String>,
        /// New repository URL
        #[clap(long)]
        url: Option<String>,
        /// Enable force_source
        #[clap(long, conflicts_with = "no_force_source")]
        force_source: bool,
        /// Disable force_source
        #[clap(long, conflicts_with = "force_source")]
        no_force_source: bool,
    },
    /// Remove an existing repository
    Remove {
        /// Repository alias to remove
        alias: String,
    },
    /// Clear all repositories
    Clear,
}

#[derive(Debug, Subcommand)]
pub enum MigrateSubcommand {
    Renv {
        #[clap(value_parser, default_value = "renv.lock")]
        renv_file: PathBuf,
        #[clap(long)]
        /// Include the patch in the R version
        strict_r_version: bool,
        #[clap(long)]
        /// Turn off rv access through .rv R environment
        no_r_environment: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ExportSubcommand {
    /// Export to renv.lock format
    Renv {
        /// Output file path
        #[clap(long, short, default_value = "renv.lock")]
        output: PathBuf,
    },
}

fn print_add_summary(output_format: &OutputFormat, added: &[String], dry_run: bool) {
    if output_format.is_json() {
        return;
    }
    if added.is_empty() {
        println!("All packages already in rproject.toml. Nothing to add.");
        return;
    }
    let verb = if dry_run { "Would add" } else { "Added" };
    let noun = if added.len() == 1 {
        "package"
    } else {
        "packages"
    };
    println!("{} {} {} to rproject.toml:", verb, added.len(), noun);
    for name in added {
        println!("  + {name}");
    }
}

fn print_remove_summary(output_format: &OutputFormat, removed: &[String], dry_run: bool) {
    if output_format.is_json() {
        return;
    }
    if removed.is_empty() {
        println!("No matching packages in rproject.toml. Nothing to remove.");
        return;
    }
    let verb = if dry_run { "Would remove" } else { "Removed" };
    let noun = if removed.len() == 1 {
        "package"
    } else {
        "packages"
    };
    println!("{} {} {} from rproject.toml:", verb, removed.len(), noun);
    for name in removed {
        println!("  - {name}");
    }
}

/// Build a [`Context`], honoring the `--r-bin`/`--r-version` flags (and their env vars).
/// `default_lookup` is used when no selector was given.
/// `needs_toolchain` is true for commands that install packages (sync, add, remove, upgrade, run):
/// only those warn when the selected R doesn't match the config, since only they use the lockfile.
/// `allow_mismatch` is false for commands made to edit config/lockfile changes (add, remove,
/// upgrade) since running those with a mismatched version would leave them in a weird place.
fn make_context(
    config_file: &Path,
    r_bin: Option<PathBuf>,
    r_version: Option<Version>,
    needs_toolchain: bool,
    allow_mismatch: bool,
    default_lookup: RCommandLookup,
) -> Result<Context> {
    let config = Config::from_file(config_file).map_err(|e| anyhow!("{e}"))?;
    let lookup = resolve_r_lookup(r_bin, r_version, config.r_version(), needs_toolchain)
        .map_err(|e| anyhow!("{e}"))?
        .unwrap_or(default_lookup);
    let context = Context::new(config_file, lookup).map_err(|e| anyhow!("{e}"))?;
    if !context.r_matches_config() {
        if !allow_mismatch {
            return Err(anyhow!(
                "The selected R ({}) does not match the config ({}), which is not supported by this command.",
                context.r_cmd.version,
                context.config.r_version()
            ));
        }
        if needs_toolchain {
            warn!(
                "Running R {} which does not match the config ({}); the lockfile won't be used or updated.",
                context.r_cmd.version,
                context.config.r_version()
            );
        }
    }
    Ok(context)
}

fn get_default_r_version() -> Result<(String, bool)> {
    match get_r_from_path() {
        Some(r_install) => {
            let [major, minor] = r_install.version.major_minor();
            Ok((format!("{major}.{minor}"), r_install.is_devel))
        }
        None => {
            bail!(
                "Either no R available in path or R-devel detected but could not determine its version"
            );
        }
    }
}

fn try_main() -> Result<()> {
    let cli = Cli::parse();
    let output_format = if cli.json {
        OutputFormat::Json
    } else {
        OutputFormat::Plain
    };
    let log_enabled = cli.verbose.is_present() && !output_format.is_json();

    if cli.emit_events {
        use std::io::Write;
        rv::events::on(|value| {
            let mut out = std::io::stdout().lock();
            if let Ok(s) = serde_json::to_string(value) {
                let _ = writeln!(out, "{s}");
                let _ = out.flush();
            }
        });
    }
    env_logger::Builder::new()
        .filter_level(if cli.json {
            log::LevelFilter::Off
        } else {
            cli.verbose.log_level_filter()
        })
        .filter(Some("ureq"), log::LevelFilter::Off)
        .filter(Some("rustls"), log::LevelFilter::Off)
        .filter(Some("os_info"), log::LevelFilter::Off)
        .init();

    system_req::validate_sysreq_url().map_err(|e| anyhow!("{e}"))?;

    match cli.command {
        Command::Init {
            project_directory,
            r_version,
            no_repositories,
            add,
            no_r_environment,
            force,
            sandbox,
        } => {
            let (r_version, use_devel) = if let Some(r) = r_version {
                (r.original, false)
            } else {
                get_default_r_version()?
            };

            let repositories = if no_repositories {
                Vec::new()
            } else {
                match find_r_repositories() {
                    Ok(repos) if !repos.is_empty() => repos,
                    _ => {
                        eprintln!(
                            "WARNING: Could not set default repositories. Set with your company preferred package URL or public url (i.e. `https://packagemanager.posit.co/cran/latest`)\n"
                        );
                        Vec::new()
                    }
                }
            };

            init(
                &project_directory,
                &r_version,
                &repositories,
                &add,
                use_devel,
                force,
                sandbox,
            )?;
            activate(&project_directory, no_r_environment)?;

            if output_format.is_json() {
                println!(
                    "{}",
                    json!({"directory": format!("{}", project_directory.display())})
                );
            } else {
                println!(
                    "rv project successfully initialized at {}",
                    project_directory.display()
                );
            }
        }
        Command::Migrate {
            subcommand:
                MigrateSubcommand::Renv {
                    renv_file,
                    strict_r_version,
                    no_r_environment,
                },
        } => {
            let unresolved = migrate_renv(&renv_file, &cli.config_file, strict_r_version)?;
            // migrate renv will create the config file, so parent directory is confirmed to exist
            let project_dir = &cli
                .config_file
                .canonicalize()?
                .parent()
                .unwrap()
                .to_path_buf();
            init_structure(project_dir)?;
            activate(project_dir, no_r_environment)?;
            let content = read_to_string(project_dir.join(".Rprofile"))?.replace(
                "source(\"renv/activate.R\")",
                "# source(\"renv/activate.R\")",
            );
            write(project_dir.join(".Rprofile"), content)?;

            if unresolved.is_empty() {
                if output_format.is_json() {
                    println!(
                        "{}",
                        json!({
                            "success": true,
                            "unresolved": [],
                        })
                    );
                } else {
                    println!(
                        "{} was successfully migrated to {}",
                        renv_file.display(),
                        cli.config_file.display()
                    );
                }
            } else if output_format.is_json() {
                println!(
                    "{}",
                    json!({
                        "success": false,
                        "unresolved": unresolved.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    })
                );
            } else {
                println!(
                    "{} was migrated to {} with {} unresolved packages: ",
                    renv_file.display(),
                    cli.config_file.display(),
                    unresolved.len()
                );
                for u in &unresolved {
                    eprintln!("    {u}");
                }
            }
        }
        Command::Export {
            subcommand: ExportSubcommand::Renv { output },
        } => {
            let warnings = export_renv(&cli.config_file, &output)?;
            if output_format.is_json() {
                println!(
                    "{}",
                    json!({
                        "success": true,
                        "output": output.display().to_string(),
                        "warnings": warnings,
                    })
                );
            } else {
                if !warnings.is_empty() {
                    for w in &warnings {
                        eprintln!("WARNING: {w}");
                    }
                }
                println!("Successfully exported to {}", output.display());
            }
        }
        Command::Sync {
            r_bin,
            r_version,
            save_install_logs_in,
            locked,
        } => {
            let mut context = make_context(
                &cli.config_file,
                r_bin,
                r_version,
                true,
                true,
                RCommandLookup::Strict,
            )?;

            if locked && !context.r_matches_config() {
                return Err(anyhow!(
                    "`--locked` requires the config's R version ({}) but --r-bin runs R {}",
                    context.config.r_version(),
                    context.r_cmd.version
                ));
            }

            if !log_enabled && !cli.emit_events {
                context.show_progress_bar();
            }
            let resolve_mode = ResolveMode::Default;
            context
                .load_for_resolve_mode(resolve_mode)
                .map_err(|e| anyhow!("{e}"))?;
            SyncHelper {
                dry_run: false,
                output_format: if cli.emit_events {
                    None
                } else {
                    Some(output_format)
                },
                save_install_logs_in,
                locked,
                ..Default::default()
            }
            .run(&context, resolve_mode)?;
        }
        Command::Add {
            packages,
            dry_run,
            no_sync,
            r_bin,
            add_options,
        } => {
            // Validate that multiple packages only work with simple adds
            if add_options.has_details_options() && packages.len() > 1 {
                return Err(anyhow::anyhow!(
                    "Can only specify one package when using detailed options. Found {} packages.",
                    packages.len()
                ));
            }

            // Validate git requires exactly one of commit/tag/branch
            if add_options.git.is_some() {
                let ref_count = [
                    add_options.commit.is_some(),
                    add_options.tag.is_some(),
                    add_options.branch.is_some(),
                ]
                .iter()
                .filter(|&&x| x)
                .count();
                if ref_count != 1 {
                    return Err(anyhow::anyhow!(
                        "Git dependencies require exactly one of --commit, --tag, or --branch"
                    ));
                }
            }

            // Load config to verify structure is valid
            let mut doc = read_and_verify_config(&cli.config_file)?;

            // no-sync does not require R
            let r_lookup = if no_sync {
                RCommandLookup::Skip
            } else {
                RCommandLookup::Strict
            };

            let mut context = make_context(&cli.config_file, r_bin, None, true, false, r_lookup)?;
            if !log_enabled {
                context.show_progress_bar();
            }

            // Validate repository alias exists if specified
            if let Some(ref repo_alias) = add_options.repository {
                let repo_exists = context
                    .config
                    .repositories()
                    .iter()
                    .any(|r| r.alias == *repo_alias);
                if !repo_exists {
                    return Err(anyhow::anyhow!(
                        "Repository alias '{}' not found in config. Available repositories: {}",
                        repo_alias,
                        context
                            .config
                            .repositories()
                            .iter()
                            .map(|r| r.alias.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            }

            // Parse shorthand git repo specs unless an explicit source option is provided.
            let mut added = Vec::new();
            if !add_options.has_source_options() {
                for package in packages {
                    let parsed = parse_add_package_spec(
                        package.as_str(),
                        context.config.git_shorthand_base_url(),
                    )
                    .map_err(|e| anyhow!("Invalid package spec `{package}`: {e}"))?;

                    if add_options.force_source && parsed.options.git.is_some() {
                        return Err(anyhow!(
                            "--force-source cannot be used with the `{package}` git shorthand. --force-source only applies to packages from a configured repository."
                        ));
                    }

                    let mut options = parsed.options;
                    options.install_suggestions = add_options.install_suggestions;
                    options.dependencies_only = add_options.dependencies_only;
                    options.force_source = add_options.force_source;
                    let resolved_ref =
                        resolve_add_options_reference_with_executor(&mut options, &GitExecutor {})
                            .map_err(|e| anyhow!("Invalid package spec `{package}`: {e}"))?;

                    let final_name = match (parsed.name, resolved_ref, options.git.as_deref()) {
                        (None, Some(ref_), Some(git_url)) => {
                            let fetcher: FetchPackage<'_, Http, _> = FetchPackage::Git {
                                git_url,
                                reference: &ref_,
                                directory: options.directory.as_deref(),
                                executor: GitExecutor,
                            };
                            let pkg = fetcher
                                .fetch(&context.cache)
                                .map_err(|e| anyhow!("Failed to add `{package}`: {e}"))?;
                            pkg.name
                        }
                        (Some(name), _, _) => name,
                        _ => unreachable!(
                            "parser invariant: git-spec → name=None+git=Some, simple → name=Some"
                        ),
                    };
                    added.extend(add_packages(&mut doc, vec![final_name], options)?);
                }
            } else {
                let mut resolved_options = add_options.clone();
                let _ = resolve_add_options_reference_with_executor(
                    &mut resolved_options,
                    &GitExecutor {},
                )
                .map_err(|e| anyhow!("Invalid package spec: {e}"))?;
                added.extend(add_packages(&mut doc, packages, resolved_options)?);
            }

            let updated_config_toml = doc.to_string();
            // if no sync, exit early
            if no_sync {
                print_add_summary(&output_format, &added, dry_run);
                // no_sync means we should persist config edits immediately
                if !dry_run {
                    write(&cli.config_file, &updated_config_toml)?;
                }
                if output_format.is_json() {
                    // Nothing to output for JSON format here since we didn't sync anything
                    println!("{{}}");
                }
                return Ok(());
            }

            // Keep config edits in-memory during sync; persist only after successful sync.
            context.config = updated_config_toml.parse::<Config>()?;
            let resolve_mode = ResolveMode::Default;
            context
                .load_for_resolve_mode(resolve_mode)
                .map_err(|e| anyhow!("{e}"))?;

            if !output_format.is_json() {
                println!("\nResolving dependencies...");
            }

            let sync_helper = SyncHelper {
                dry_run,
                output_format: Some(output_format.clone()),
                exit_on_failure: false,
                ..Default::default()
            };

            let print_aborted = || {
                eprintln!("---");
                eprintln!("The rproject.toml hasn't been modified.");
            };

            match sync_helper.run(&context, resolve_mode) {
                Ok(resolution) => {
                    if resolution.is_success() {
                        print_add_summary(&output_format, &added, dry_run);
                        if !dry_run {
                            write(&cli.config_file, &updated_config_toml)?;
                        }
                    } else {
                        resolution.print_failures();
                        print_aborted();
                        return Err(anyhow!("One or more dependencies could not be resolved."));
                    }
                }
                Err(e) => {
                    print_aborted();
                    return Err(e);
                }
            }
        }
        Command::Remove {
            packages,
            dry_run,
            no_sync,
            r_bin,
        } => {
            use rv::remove_packages;

            // Load config to verify structure is valid
            let mut doc = read_and_verify_config(&cli.config_file)?;

            let removed = remove_packages(&mut doc, packages)?;

            // write the update if not dry run
            if !dry_run {
                write(&cli.config_file, doc.to_string())?;
            }
            print_remove_summary(&output_format, &removed, dry_run);

            // if no sync, exit early
            if no_sync {
                if output_format.is_json() {
                    println!("{{}}");
                }
                return Ok(());
            }

            let r_lookup = if no_sync {
                RCommandLookup::Skip
            } else {
                RCommandLookup::Strict
            };

            let mut context = make_context(&cli.config_file, r_bin, None, true, false, r_lookup)?;

            if !log_enabled {
                context.show_progress_bar();
            }

            // if dry run, the config won't have been edited to reflect the removed changes so must be updated
            if dry_run {
                context.config = doc.to_string().parse::<Config>()?;
            }

            let resolve_mode = ResolveMode::Default;
            context
                .load_for_resolve_mode(resolve_mode)
                .map_err(|e| anyhow!("{e}"))?;
            if !output_format.is_json() {
                println!("\nResolving dependencies...");
            }
            SyncHelper {
                dry_run,
                output_format: Some(output_format),
                ..Default::default()
            }
            .run(&context, resolve_mode)?;
        }
        Command::Upgrade { dry_run, r_bin } => {
            let mut context = make_context(
                &cli.config_file,
                r_bin,
                None,
                true,
                false,
                RCommandLookup::Strict,
            )?;

            if !log_enabled {
                context.show_progress_bar();
            }
            let resolve_mode = ResolveMode::FullUpgrade;
            context
                .load_for_resolve_mode(resolve_mode)
                .map_err(|e| anyhow!("{e}"))?;
            SyncHelper {
                dry_run,
                output_format: Some(output_format),
                ..Default::default()
            }
            .run(&context, resolve_mode)?;
        }
        Command::Plan {
            upgrade,
            r_bin,
            r_version,
            locked,
        } => {
            if locked && upgrade {
                return Err(anyhow!("--locked and --upgrade are mutually exclusive"));
            }
            let upgrade = if upgrade || r_version.is_some() {
                ResolveMode::FullUpgrade
            } else {
                ResolveMode::Default
            };
            let mut context = make_context(
                &cli.config_file,
                r_bin,
                r_version,
                false,
                true,
                RCommandLookup::Strict,
            )?;

            if !log_enabled {
                context.show_progress_bar();
            }
            // We always load the databases for plan because we need them to know if we have
            // source or binary available
            context.load_databases().map_err(|e| anyhow!("{e}"))?;
            context.load_system_requirements();
            SyncHelper {
                dry_run: true,
                output_format: Some(output_format),
                locked,
                ..Default::default()
            }
            .run(&context, upgrade)?;
        }
        Command::Summary { r_bin, r_version } => {
            let mut context = make_context(
                &cli.config_file,
                r_bin,
                r_version,
                false,
                true,
                RCommandLookup::Strict,
            )?;
            context.load_databases().map_err(|e| anyhow!("{e}"))?;
            context.load_system_requirements();
            if !log_enabled {
                context.show_progress_bar();
            }
            let resolved = resolve_dependencies(&context, ResolveMode::Default, true).found;
            let project_sys_deps: HashSet<_> = resolved
                .iter()
                .flat_map(|x| context.system_dependencies.get(x.name.as_ref()))
                .flatten()
                .map(|x| x.as_str())
                .collect();

            let sys_deps: Vec<_> = system_req::check_installation_status(
                context.cache.system_info(),
                &project_sys_deps,
            )
            .into_iter()
            .map(|(name, status)| SysDep { name, status })
            .collect();

            let summary = ProjectSummary::new(&context, &resolved, sys_deps);
            if output_format.is_json() {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).expect("valid json")
                );
            } else {
                println!("{summary}");
            }
        }
        // configure left at bottom due to its size
        Command::Fmt { check } => {
            let contents = read_to_string(&cli.config_file)?;
            let formatted = rv::format_document(&contents);
            if contents == formatted {
                if output_format.is_json() {
                    println!("{{\"reformat\": false}}");
                } else {
                    println!("Config file is already formatted");
                }
                return Ok(());
            }
            // if we've gotten here we weren't formatted, so if check we bail
            // otherwise we rewrite the file
            if check {
                eprintln!("Config file is not formatted correctly");
                ::std::process::exit(1);
            } else {
                write(&cli.config_file, formatted)?;
                if output_format.is_json() {
                    println!("{{\"reformat\": true}}");
                } else {
                    println!("Config file successfully formatted");
                }
            }
        }
        Command::Tree {
            depth,
            hide_system_deps,
            r_bin,
            r_version,
            invert,
        } => {
            let mut context = make_context(
                &cli.config_file,
                r_bin,
                r_version,
                false,
                true,
                RCommandLookup::Strict,
            )?;
            context.load_databases().map_err(|e| anyhow!("{e}"))?;
            if !hide_system_deps {
                context.load_system_requirements();
            }
            if !log_enabled {
                context.show_progress_bar();
            }
            let resolution = resolve_dependencies(&context, ResolveMode::Default, false);
            let tree = tree(
                &context,
                &resolution.found,
                &resolution.failed,
                invert.as_deref(),
            );

            if let Some(target) = &invert
                && tree.is_empty()
            {
                return Err(anyhow!(
                    "Package `{target}` is not in the resolved dependency tree"
                ));
            }

            if output_format.is_json() {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&tree).expect("valid json")
                );
            } else {
                tree.print(depth, !hide_system_deps);
            }
        }
        Command::Library { r_bin, r_version } => {
            let context = make_context(
                &cli.config_file,
                r_bin,
                r_version,
                false,
                true,
                RCommandLookup::Skip,
            )?;
            let path_str = context.library_path().to_string_lossy();
            let path_out = if cfg!(windows) {
                path_str.replace('\\', "/")
            } else {
                path_str.to_string()
            };

            if output_format.is_json() {
                println!("{}", json!({"directory": path_out}));
            } else {
                println!("{path_out}");
            }
        }
        Command::Cache => {
            let mut context =
                Context::new(&cli.config_file, RCommandLookup::Skip).map_err(|e| anyhow!("{e}"))?;
            context.load_databases().map_err(|e| anyhow!("{e}"))?;
            if !log_enabled {
                context.show_progress_bar();
            }
            let found = resolve_dependencies(&context, ResolveMode::Default, true).found;
            let local_info = CacheInfo::new(&context.config, context.cache.local(), found.clone());
            let global_info = context
                .cache
                .global()
                .map(|x| CacheInfo::new(&context.config, x, found));
            if output_format.is_json() {
                let info = json!({"local_info": local_info, "global_info": global_info});
                println!(
                    "{}",
                    serde_json::to_string_pretty(&info).expect("valid json")
                );
            } else {
                println!("Local:\n");
                println!("{local_info}");
                if let Some(g) = global_info {
                    println!("\nGlobal:\n");
                    println!("{g}");
                }
            }
        }
        Command::Info {
            library,
            r_version,
            repositories,
            sandbox,
        } => {
            // TODO: handle info, eg need to accumulate fields
            let mut output = Vec::new();
            let context =
                Context::new(&cli.config_file, RCommandLookup::Skip).map_err(|e| anyhow!("{e}"))?;
            if library {
                let path_str = context.library_path().to_string_lossy();
                let path_out = if cfg!(windows) {
                    path_str.replace('\\', "/")
                } else {
                    path_str.to_string()
                };
                output.push(("library", path_out));
            }
            if r_version {
                output.push(("r-version", context.r_version.original.to_owned()));
            }
            if repositories {
                let repos = context
                    .config
                    .repositories()
                    .iter()
                    .map(|r| format!("({}, {})", r.alias, r.url()))
                    .collect::<Vec<_>>()
                    .join(", ");
                output.push(("repositories", repos));
            }
            if sandbox {
                let sandbox_out = match context
                    .sandbox()
                    .context("sandbox is enabled but could not be created")?
                {
                    Some(path) => {
                        let path_str = path.to_string_lossy();
                        if cfg!(windows) {
                            path_str.replace('\\', "/")
                        } else {
                            path_str.to_string()
                        }
                    }
                    None => String::new(),
                };
                output.push(("sandbox", sandbox_out));
            }

            if output_format.is_json() {
                let output: HashMap<_, _> = output.into_iter().collect();
                println!("{}", serde_json::to_string_pretty(&output)?);
            } else {
                for (key, val) in output {
                    println!("{key}: {val}");
                }
            }
        }
        Command::Sysdeps {
            only_absent,
            ignore,
        } => {
            let mut context =
                Context::new(&cli.config_file, RCommandLookup::Skip).map_err(|e| anyhow!("{e}"))?;
            if !log_enabled {
                context.show_progress_bar();
            }
            context.load_databases().map_err(|e| anyhow!("{e}"))?;
            context.load_system_requirements();

            let resolved = resolve_dependencies(&context, ResolveMode::Default, false).found;
            let project_sys_deps: HashSet<_> = resolved
                .iter()
                .flat_map(|x| context.system_dependencies.get(x.name.as_ref()))
                .flatten()
                .map(|x| x.as_str())
                .collect();

            let sys_deps_status = system_req::check_installation_status(
                context.cache.system_info(),
                &project_sys_deps,
            );

            let mut sys_deps_names: Vec<_> = sys_deps_status
                .into_iter()
                .filter(|(name, status)| {
                    // Filter by only_absent flag
                    if only_absent && *status != SysInstallationStatus::Absent {
                        return false;
                    }

                    // Filter by ignore list
                    !ignore.contains(name)
                })
                .map(|(name, _)| name)
                .collect();

            // Sort by name for consistent output
            sys_deps_names.sort();

            if output_format.is_json() {
                println!("{}", json!(sys_deps_names));
            } else {
                for name in &sys_deps_names {
                    println!("{name}");
                }
            }
        }
        Command::Activate { no_r_environment } => {
            let config_file = cli.config_file.canonicalize()?;
            let project_dir = config_file.parent().expect("parent to exist");
            activate(project_dir, no_r_environment)?;
            if output_format.is_json() {
                println!("{{}}");
            } else {
                println!("rv activated");
            }
        }
        Command::Deactivate => {
            let config_file = cli.config_file.canonicalize()?;
            let project_dir = config_file.parent().expect("parent to exist");
            deactivate(project_dir)?;
            if output_format.is_json() {
                println!("{{}}");
            } else {
                println!("rv deactivated");
            }
        }
        Command::Docs {
            subcommand: DocsSubcommand::Cli { format },
        } => {
            let mut cmd = Cli::command();
            let output = match format.to_lowercase().as_str() {
                "json" => cli_docs::generate_json(&mut cmd),
                "markdown" | "md" => cli_docs::generate_markdown(&mut cmd),
                _ => {
                    return Err(anyhow!(
                        "Unknown format '{}'. Supported formats: markdown, json",
                        format
                    ));
                }
            };
            println!("{}", output);
        }
        Command::Docs {
            subcommand: DocsSubcommand::CliCmds { no_description },
        } => {
            let cmd = Cli::command();
            let output = cli_docs::generate_commands_list(&cmd, !no_description);
            println!("{}", output);
        }

        #[cfg(feature = "self-update")]
        Command::RvSelf {
            subcommand: SelfSubcommand::Update,
        } => {
            update_rv()?;
        }

        Command::Run {
            no_sync,
            r_bin,
            r_version,
            args,
        } => {
            let script_config_file = args
                .iter()
                .find(|x| Path::new(x).is_file())
                .map(read_to_string)
                .transpose()?
                .map(|x| x.replace("\r\n", "\n"))
                .filter(|x| SCRIPT_CONFIG_RE.is_match(x))
                .map(|x| -> Result<PathBuf> {
                    let default_r = match &r_version {
                        Some(v) => v.original.clone(),
                        None => get_default_r_version()?.0,
                    };
                    let repos = find_r_repositories()?;
                    let Some((config, toml_text)) = extract_script_config(&x, &default_r, &repos)?
                    else {
                        bail!("Could not extract configuration from script");
                    };
                    if config.repositories().is_empty() {
                        bail!("No repositories configured and we could not detect default ones");
                    }
                    let cache = Cache::new(config.r_version(), SystemInfo::from_os_info())
                        .map_err(|e| anyhow!("{e}"))?;
                    let dir = cache.script_path(&hash_string(&toml_text));
                    fs_err::create_dir_all(&dir)?;
                    let path = dir.join("rproject.toml");
                    write(&path, &toml_text)?;
                    Ok(path)
                })
                .transpose()?;

            let config_file = script_config_file.as_deref().unwrap_or(&cli.config_file);
            let mut context = make_context(
                config_file,
                r_bin,
                r_version,
                true,
                true,
                RCommandLookup::Strict,
            )?;

            if !no_sync {
                if !log_enabled {
                    context.show_progress_bar();
                }
                let resolve_mode = ResolveMode::Default;
                context
                    .load_for_resolve_mode(resolve_mode)
                    .map_err(|e| anyhow!("{e}"))?;
                SyncHelper {
                    dry_run: false,
                    ..Default::default()
                }
                .run(&context, resolve_mode)?;
            }

            let sandbox = context
                .sandbox()
                .context("sandbox is enabled but could not be created")?;

            let code = rv::run(
                &context.r_cmd.bin_path,
                context.library_path(),
                sandbox.as_deref(),
                context.config.repositories(),
                &args,
            )?;
            std::process::exit(code);
        }

        Command::Configure { subcommand } => {
            match subcommand {
                ConfigureSubcommand::Repository { operation } => {
                    let action = match operation {
                        RepositoryOperation::Clear => RepositoryAction::Clear,

                        RepositoryOperation::Remove { alias } => RepositoryAction::Remove { alias },

                        RepositoryOperation::Add {
                            alias,
                            url,
                            force_source,
                            first,
                            last,
                            before,
                            after,
                        } => {
                            let parsed_url = url::Url::parse(&url)
                                .map_err(|e| anyhow::anyhow!("Invalid URL: {}", e))?;

                            let positioning = if first {
                                RepositoryPositioning::First
                            } else if last {
                                RepositoryPositioning::Last
                            } else if let Some(before_alias) = before {
                                RepositoryPositioning::Before(before_alias)
                            } else if let Some(after_alias) = after {
                                RepositoryPositioning::After(after_alias)
                            } else {
                                RepositoryPositioning::Last // Default
                            };

                            RepositoryAction::Add {
                                alias,
                                url: parsed_url,
                                positioning,
                                force_source,
                            }
                        }

                        RepositoryOperation::Replace {
                            old_alias,
                            alias,
                            url,
                            force_source,
                        } => {
                            let parsed_url = url::Url::parse(&url)
                                .map_err(|e| anyhow::anyhow!("Invalid URL: {}", e))?;
                            let new_alias = alias.unwrap_or_else(|| old_alias.clone());

                            RepositoryAction::Replace {
                                old_alias,
                                new_alias,
                                url: parsed_url,
                                force_source,
                            }
                        }

                        RepositoryOperation::Update {
                            target_alias,
                            match_url,
                            alias,
                            url,
                            force_source,
                            no_force_source,
                        } => {
                            // Determine matcher
                            let matcher = if let Some(match_url_str) = match_url {
                                let parsed_url = url::Url::parse(&match_url_str)
                                    .map_err(|e| anyhow::anyhow!("Invalid match URL: {}", e))?;
                                RepositoryMatcher::ByUrl(parsed_url)
                            } else if let Some(target_alias) = target_alias {
                                RepositoryMatcher::ByAlias(target_alias)
                            } else {
                                return Err(anyhow::anyhow!(
                                    "Must specify either target alias or --match-url"
                                ));
                            };

                            // Parse URL if provided
                            let parsed_url = if let Some(url_str) = url {
                                Some(
                                    url::Url::parse(&url_str)
                                        .map_err(|e| anyhow::anyhow!("Invalid URL: {}", e))?,
                                )
                            } else {
                                None
                            };

                            // Determine force_source value
                            let force_source_update = if force_source {
                                Some(true)
                            } else if no_force_source {
                                Some(false)
                            } else {
                                None
                            };

                            let updates = RepositoryUpdates {
                                alias,
                                url: parsed_url,
                                force_source: force_source_update,
                            };

                            RepositoryAction::Update { matcher, updates }
                        }
                    };

                    let response = execute_repository_action(&cli.config_file, action)?;

                    // Handle output based on format preference
                    if output_format.is_json() {
                        println!("{}", serde_json::to_string_pretty(&response)?);
                    } else {
                        // Print detailed text output
                        match response.operation {
                            LibRepositoryOperation::Add => {
                                println!(
                                    "Repository '{}' added successfully with URL: {}",
                                    response.alias.as_ref().unwrap(),
                                    response.url.as_ref().unwrap()
                                );
                            }
                            LibRepositoryOperation::Replace => {
                                println!(
                                    "Repository replaced successfully - new alias: '{}', URL: {}",
                                    response.alias.as_ref().unwrap(),
                                    response.url.as_ref().unwrap()
                                );
                            }
                            LibRepositoryOperation::Update => {
                                println!(
                                    "Repository '{}' updated successfully",
                                    response.alias.as_ref().unwrap()
                                );
                            }
                            LibRepositoryOperation::Remove => {
                                println!(
                                    "Repository '{}' removed successfully",
                                    response.alias.as_ref().unwrap()
                                );
                            }
                            LibRepositoryOperation::Clear => {
                                println!("All repositories cleared successfully");
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

fn main() {
    if let Err(e) = try_main() {
        eprintln!("{e:?}");
        ::std::process::exit(1)
    }
}
