mod completions;
mod config;
mod error;
mod render;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand};
use serde::Serialize;
use textcas_core::{DiffOptions, DEFAULT_INLINE_THRESHOLD};
use textcas_store::{ChunkStore, FsStore, ManifestStore, SaveOptions, SqliteStore, StoreError, TextCas};

use crate::completions::{generate_completions, Shell};
use crate::config::{
    format_config_toml, is_postgres_uri, redact_store_display, resolve_color_only, resolve_config,
    BackendKind, CliOverrides, ColorChoice, ResolvedConfig, Strategy, CONFIG_FILE_NAME,
    DEFAULT_FS_DIR, DEFAULT_SCOPE, DEFAULT_SQLITE_FILE, WORKSPACE_DIR_NAME,
};
use crate::error::{CliError, EXIT_CODE_USAGE};
use crate::render::{
    render_diff, render_init, render_log, render_ls, render_put, render_restore, render_stats,
    render_verify, Painter,
};

const ROOT_AFTER_HELP: &str = "\
EXAMPLES:
  # Initialize a zero-config workspace in the current directory (.textcas/)
  textcas init

  # Store versions from a file or stdin
  textcas put charter.md --file ./charter.md -m \"initial draft\"
  cat charter.md | textcas put charter.md --skip-unchanged -m \"update\"

  # Inspect documents, history, two-stage diff, draft diff, restore, verify & stats
  textcas ls
  textcas log charter.md
  textcas diff charter.md 1 2
  textcas diff-draft charter.md --file ./charter.md
  textcas restore charter.md 1 --expected-version 2
  textcas verify
  textcas stats --json

  # Generate shell completions
  textcas completions zsh > ~/.zfunc/_textcas

CONFIG PRECEDENCE:
  CLI flags > env vars (TEXTCAS_STORE, TEXTCAS_BACKEND, TEXTCAS_SCOPE) >
  nearest ancestor .textcas/config.toml > ~/.config/textcas/config.toml

EXIT CODES:
  0  Success
  1  General, I/O, configuration, or backend error
  2  Invalid CLI usage or arguments
  3  Optimistic concurrency version conflict (--expected-version)
  4  Not found (workspace, document, or version)
  5  Cryptographic or structural integrity verification failure";

#[derive(Debug, Parser)]
#[command(
    name = "textcas",
    version,
    about = "TextCAS — content-addressed text versioning & two-stage diff CLI",
    after_help = ROOT_AFTER_HELP
)]
struct Cli {
    /// Storage backend to use (sqlite, fs, or postgres)
    #[arg(long, value_enum, global = true)]
    backend: Option<BackendKind>,

    /// Store location (SQLite file, filesystem directory, or PostgreSQL URI)
    #[arg(long, global = true)]
    store: Option<String>,

    /// Tenant / workspace isolation scope identifier
    #[arg(long, global = true)]
    scope: Option<String>,

    /// Inline threshold in UTF-8 bytes for short segments
    #[arg(long, global = true)]
    inline_threshold: Option<usize>,

    /// Segmentation policy used when saving or diffing drafts
    #[arg(long, value_enum, global = true)]
    strategy: Option<Strategy>,

    /// Control colored terminal output (auto, always, never)
    #[arg(long, value_enum, global = true)]
    color: Option<ColorChoice>,

    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Initialize a local .textcas/ workspace configuration and store
    #[command(after_help = "\
EXAMPLES:
  textcas init
  textcas init --backend fs --scope team-a
  textcas init --backend postgres --store postgres://user:pass@localhost:5432/textcas")]
    Init {
        /// Directory in which to create .textcas/ (defaults to current directory)
        path: Option<PathBuf>,
        /// Overwrite an existing .textcas/config.toml
        #[arg(long)]
        force: bool,
    },

    /// Store a new version of a document (reads from --file, --text, or stdin)
    #[command(
        alias = "save",
        after_help = "\
EXAMPLES:
  textcas put charter.md --file ./charter.md -m \"v1\"
  echo '# Notes' | textcas put notes.md --skip-unchanged
  textcas put charter.md --file ./charter.md --expected-version 1 --json"
    )]
    Put {
        /// Document identifier within the scope
        doc_id: String,
        /// Path to a UTF-8 input file
        #[arg(long, short = 'f', conflicts_with = "text")]
        file: Option<PathBuf>,
        /// Inline UTF-8 text content
        #[arg(long, conflicts_with = "file")]
        text: Option<String>,
        /// Optional author name for audit metadata
        #[arg(long)]
        author: Option<String>,
        /// Optional change message
        #[arg(long, short = 'm')]
        message: Option<String>,
        /// Require the current latest version to equal N (use 0 to require new document creation)
        #[arg(long)]
        expected_version: Option<u64>,
        /// Skip creating a new version when the latest version already has identical content
        #[arg(long, alias = "skip-if-unchanged", default_value_t = false)]
        skip_unchanged: bool,
    },

    /// Retrieve and reconstruct a document version (defaults to latest)
    #[command(after_help = "\
EXAMPLES:
  textcas get charter.md
  textcas get charter.md --version 1 --output ./charter-v1.md")]
    Get {
        doc_id: String,
        /// Specific version number (omit for latest)
        #[arg(long)]
        version: Option<u64>,
        /// Write reconstructed text to a file instead of stdout
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
    },

    /// List documents and latest version summaries in the current scope
    #[command(after_help = "\
EXAMPLES:
  textcas ls
  textcas ls docs/ --json")]
    Ls {
        /// Optional document ID prefix filter
        prefix: Option<String>,
    },

    /// Show version history for a document
    #[command(
        alias = "list",
        after_help = "\
EXAMPLES:
  textcas log charter.md
  textcas log charter.md --limit 5 --json"
    )]
    Log {
        doc_id: String,
        /// Show only the most recent N versions
        #[arg(long, short = 'n')]
        limit: Option<usize>,
    },

    /// Compute two-stage diff between two versions of a document
    #[command(after_help = "\
EXAMPLES:
  textcas diff charter.md 1 2
  textcas diff charter.md 1 2 -U 3 --inline --json")]
    Diff {
        doc_id: String,
        old_version: u64,
        new_version: u64,
        /// Number of unchanged context lines to keep around changes within changed spans
        #[arg(short = 'U', long = "context")]
        context: Option<usize>,
        /// Compute and render inline word/CJK-level diff highlights
        #[arg(long)]
        inline: bool,
    },

    /// Preview two-stage diff between a stored version and unsaved draft text (zero writes)
    #[command(
        name = "diff-draft",
        after_help = "\
EXAMPLES:
  textcas diff-draft charter.md --file ./charter.md
  cat draft.md | textcas diff-draft charter.md --version 1 -U 3 --inline --json"
    )]
    DiffDraft {
        doc_id: String,
        /// Base version number to compare against (omit for latest)
        #[arg(long)]
        version: Option<u64>,
        /// Path to a UTF-8 draft file
        #[arg(long, short = 'f', conflicts_with = "text")]
        file: Option<PathBuf>,
        /// Inline UTF-8 draft text content
        #[arg(long, conflicts_with = "file")]
        text: Option<String>,
        /// Number of unchanged context lines to keep around changes within changed spans
        #[arg(short = 'U', long = "context")]
        context: Option<usize>,
        /// Compute and render inline word/CJK-level diff highlights
        #[arg(long)]
        inline: bool,
    },

    /// Restore a historical version by appending a new immutable version
    #[command(after_help = "\
EXAMPLES:
  textcas restore charter.md 1
  textcas restore charter.md 1 --expected-version 2 -m \"rollback\"")]
    Restore {
        doc_id: String,
        target_version: u64,
        #[arg(long)]
        author: Option<String>,
        #[arg(long, short = 'm')]
        message: Option<String>,
        /// Require the current latest version to equal N before appending the restored version
        #[arg(long)]
        expected_version: Option<u64>,
    },

    /// Verify cryptographic & structural integrity of one document, version, or all documents
    #[command(after_help = "\
EXAMPLES:
  textcas verify
  textcas verify charter.md
  textcas verify charter.md --version 2 --json")]
    Verify {
        /// Document identifier (omit or pass --all to verify every document in scope)
        doc_id: Option<String>,
        /// Specific version number (requires doc_id)
        #[arg(long, requires = "doc_id", conflicts_with = "all")]
        version: Option<u64>,
        /// Verify every version of every document in the active scope
        #[arg(long, conflicts_with = "doc_id")]
        all: bool,
    },

    /// Show storage and deduplication statistics for the active scope
    #[command(after_help = "\
EXAMPLES:
  textcas stats
  textcas stats --json")]
    Stats,

    /// Inspect the raw Schema-1 manifest JSON of a version (defaults to latest)
    Inspect {
        doc_id: String,
        #[arg(long)]
        version: Option<u64>,
    },

    /// Generate shell completion scripts for bash, zsh, or fish
    #[command(after_help = "\
EXAMPLES:
  textcas completions bash > ~/.local/share/bash-completion/completions/textcas
  textcas completions zsh > ~/.zfunc/_textcas
  textcas completions fish > ~/.config/fish/completions/textcas.fish")]
    Completions {
        /// Target shell
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(Debug, Serialize)]
struct InitOutput {
    workspace_root: String,
    config_path: String,
    backend: BackendKind,
    store: String,
    scope: String,
    inline_threshold: usize,
    strategy: Strategy,
    initialized: bool,
}

#[derive(Debug, Serialize)]
struct CompletionsOutput {
    shell: Shell,
    script: String,
}

fn args_request_json() -> bool {
    for arg in std::env::args_os().skip(1) {
        if arg == "--" {
            break;
        }
        if arg == "--json" {
            return true;
        }
    }
    false
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            if !err.use_stderr() {
                err.exit();
            }
            if args_request_json() {
                let payload = serde_json::json!({
                    "error": "invalid_arguments",
                    "code": EXIT_CODE_USAGE,
                    "message": err.to_string().trim(),
                });
                eprintln!(
                    "{}",
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| err.to_string())
                );
                return ExitCode::from(EXIT_CODE_USAGE);
            }
            err.exit();
        }
    };
    let fallback_color = resolve_color_only(cli.color);

    let result = run(cli).await;
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err((err, json, color)) => {
            let code = err.exit_code();
            if json {
                let payload = err.to_json_payload();
                eprintln!(
                    "{}",
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| err.to_string())
                );
            } else {
                let painter = Painter::for_stderr(color.unwrap_or(fallback_color));
                eprintln!("{} {}", painter.red("error:"), err);
            }
            ExitCode::from(code)
        }
    }
}

async fn run(cli: Cli) -> Result<(), (CliError, bool, Option<ColorChoice>)> {
    let json = cli.json;

    // Commands that do not require an existing workspace.
    match &cli.command {
        Command::Completions { shell } => {
            let cmd = Cli::command();
            let script = generate_completions(*shell, &cmd);
            if cli.json {
                print_json(&CompletionsOutput {
                    shell: *shell,
                    script,
                })
                .map_err(|e| (e, json, cli.color))?;
            } else {
                print!("{}", script);
            }
            return Ok(());
        }
        Command::Init { path, force } => {
            let color = resolve_color_only(cli.color);
            return handle_init(&cli, path.as_ref(), *force, color)
                .map_err(|e| (e, json, Some(color)));
        }
        _ => {}
    }

    let cwd = std::env::current_dir()
        .map_err(|e| (CliError::Message(format!("failed to determine current directory: {}", e)), json, cli.color))?;

    let overrides = CliOverrides {
        backend: cli.backend,
        store: cli.store.clone(),
        scope: cli.scope.clone(),
        inline_threshold: cli.inline_threshold,
        strategy: cli.strategy,
        color: cli.color,
    };

    let cfg = resolve_config(&overrides, &cwd).map_err(|e| (e, json, cli.color))?;
    let color = cfg.color;

    run_with_config(&cli, &cfg)
        .await
        .map_err(|e| (e, json, Some(color)))
}

fn handle_init(
    cli: &Cli,
    target_path: Option<&PathBuf>,
    force: bool,
    color: ColorChoice,
) -> Result<(), CliError> {
    let base_dir = match target_path {
        Some(p) => {
            std::fs::create_dir_all(p).map_err(|e| {
                CliError::Message(format!("failed to create '{}': {}", p.display(), e))
            })?;
            p.clone()
        }
        None => std::env::current_dir()
            .map_err(|e| CliError::Message(format!("failed to determine current directory: {}", e)))?,
    };
    let workspace_root = std::fs::canonicalize(&base_dir).unwrap_or(base_dir);
    let dot_dir = workspace_root.join(WORKSPACE_DIR_NAME);
    let config_path = dot_dir.join(CONFIG_FILE_NAME);

    if config_path.exists() && !force {
        return Err(CliError::Config(format!(
            "TextCAS workspace already initialized at '{}' (pass --force to overwrite config)",
            config_path.display()
        )));
    }

    let backend = match (cli.backend, cli.store.as_deref()) {
        (Some(b), _) => b,
        (None, Some(s)) if is_postgres_uri(s) => BackendKind::Postgres,
        (None, _) => BackendKind::Sqlite,
    };

    let scope = cli
        .scope
        .clone()
        .unwrap_or_else(|| DEFAULT_SCOPE.to_string());
    textcas_core::validate_identifier("scope_id", &scope)
        .map_err(|e| CliError::Store(StoreError::from(e)))?;

    let inline_threshold = cli.inline_threshold.unwrap_or(DEFAULT_INLINE_THRESHOLD);
    let strategy = cli.strategy.unwrap_or(Strategy::Markdown);

    let (config_store_value, resolved_store_display) = match backend {
        BackendKind::Sqlite => match &cli.store {
            Some(custom) => {
                let p = PathBuf::from(custom);
                let abs = if p.is_absolute() {
                    p
                } else {
                    workspace_root.join(p)
                };
                (
                    abs.to_string_lossy().into_owned(),
                    abs.to_string_lossy().into_owned(),
                )
            }
            None => (
                DEFAULT_SQLITE_FILE.to_string(),
                dot_dir.join(DEFAULT_SQLITE_FILE).to_string_lossy().into_owned(),
            ),
        },
        BackendKind::Fs => match &cli.store {
            Some(custom) => {
                let p = PathBuf::from(custom);
                let abs = if p.is_absolute() {
                    p
                } else {
                    workspace_root.join(p)
                };
                (
                    abs.to_string_lossy().into_owned(),
                    abs.to_string_lossy().into_owned(),
                )
            }
            None => (
                DEFAULT_FS_DIR.to_string(),
                dot_dir.join(DEFAULT_FS_DIR).to_string_lossy().into_owned(),
            ),
        },
        BackendKind::Postgres => {
            let Some(uri) = cli.store.as_deref().filter(|s| !s.trim().is_empty()) else {
                return Err(CliError::Config(
                    "--backend postgres requires --store postgres://...".into(),
                ));
            };
            (uri.to_string(), uri.to_string())
        }
    };

    std::fs::create_dir_all(&dot_dir).map_err(|e| {
        CliError::Message(format!("failed to create '{}': {}", dot_dir.display(), e))
    })?;

    // Initialize local store up front so the workspace is immediately ready.
    match backend {
        BackendKind::Sqlite => {
            let _ = SqliteStore::open(&resolved_store_display)?;
        }
        BackendKind::Fs => {
            let _ = FsStore::open(&resolved_store_display)?;
        }
        BackendKind::Postgres => {}
    }

    let toml_text = format_config_toml(
        backend,
        &config_store_value,
        &scope,
        inline_threshold,
        strategy,
    );
    write_private_config_file(&config_path, &toml_text)?;

    let safe_store_display = redact_store_display(&resolved_store_display);

    if cli.json {
        let out = InitOutput {
            workspace_root: workspace_root.to_string_lossy().into_owned(),
            config_path: config_path.to_string_lossy().into_owned(),
            backend,
            store: safe_store_display,
            scope,
            inline_threshold,
            strategy,
            initialized: true,
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| CliError::Message(e.to_string()))?
        );
    } else {
        let painter = Painter::for_stdout(color);
        print!(
            "{}",
            render_init(
                &workspace_root.to_string_lossy(),
                &config_path.to_string_lossy(),
                backend,
                &safe_store_display,
                &scope,
                &painter,
            )
        );
    }
    Ok(())
}

fn write_private_config_file(path: &Path, content: &str) -> Result<(), CliError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|e| {
        CliError::Message(format!("failed to write '{}': {}", path.display(), e))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|e| {
            CliError::Message(format!(
                "failed to restrict permissions on '{}': {}",
                path.display(),
                e
            ))
        })?;
    }
    file.write_all(content.as_bytes()).map_err(|e| {
        CliError::Message(format!("failed to write '{}': {}", path.display(), e))
    })?;
    Ok(())
}

async fn run_with_config(cli: &Cli, cfg: &ResolvedConfig) -> Result<(), CliError> {
    let chunk_cfg = cfg.chunk_config();
    match cfg.backend {
        BackendKind::Sqlite => {
            let store = SqliteStore::open(&cfg.store)?;
            let cas = TextCas::new(store.clone(), store).with_chunk_config(chunk_cfg);
            dispatch(&cas, cli, cfg).await
        }
        BackendKind::Fs => {
            let store = FsStore::open(&cfg.store)?;
            let cas = TextCas::new(store.clone(), store).with_chunk_config(chunk_cfg);
            dispatch(&cas, cli, cfg).await
        }
        BackendKind::Postgres => {
            #[cfg(feature = "postgres")]
            {
                if cfg.store.trim().is_empty() {
                    return Err(CliError::Config(
                        "--backend postgres requires --store postgres://... (or TEXTCAS_STORE)"
                            .into(),
                    ));
                }
                let store = textcas_store::PostgresStore::connect(&cfg.store).await?;
                let cas = TextCas::new(store.clone(), store).with_chunk_config(chunk_cfg);
                dispatch(&cas, cli, cfg).await
            }
            #[cfg(not(feature = "postgres"))]
            {
                Err(CliError::FeatureDisabled(
                    "PostgreSQL backend is not enabled in this build; rebuild or install with `--features postgres`".into(),
                ))
            }
        }
    }
}

async fn dispatch<M, C>(cas: &TextCas<M, C>, cli: &Cli, cfg: &ResolvedConfig) -> Result<(), CliError>
where
    M: ManifestStore,
    C: ChunkStore,
{
    let painter = Painter::for_stdout(cfg.color);

    match &cli.command {
        Command::Init { .. } | Command::Completions { .. } => unreachable!(),
        Command::Put {
            doc_id,
            file,
            text,
            author,
            message,
            expected_version,
            skip_unchanged,
        } => {
            let input = read_input_text(file.as_ref(), text.as_ref()).map_err(CliError::Message)?;
            let res = cas
                .save_version(
                    &cfg.scope,
                    doc_id,
                    &input,
                    SaveOptions {
                        author: author.clone(),
                        message: message.clone(),
                        created_at: None,
                        expected_version: *expected_version,
                        skip_if_unchanged: *skip_unchanged,
                    },
                )
                .await?;

            if cli.json {
                print_json(&res)?;
            } else {
                print!("{}", render_put(&res, &painter));
            }
        }
        Command::Get {
            doc_id,
            version,
            output,
        } => {
            let res = match version {
                Some(v) => cas.get_version(&cfg.scope, doc_id, *v).await?,
                None => cas.get_latest(&cfg.scope, doc_id).await?,
            };

            if let Some(path) = output {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            CliError::Message(format!(
                                "failed to create parent directory '{}': {}",
                                parent.display(),
                                e
                            ))
                        })?;
                    }
                }
                std::fs::write(path, &res.text).map_err(|e| {
                    CliError::Message(format!("failed to write '{}': {}", path.display(), e))
                })?;
                if cli.json {
                    print_json(&res)?;
                }
            } else if cli.json {
                print_json(&res)?;
            } else {
                print!("{}", res.text);
            }
        }
        Command::Ls { prefix } => {
            let mut docs = cas.list_documents(&cfg.scope).await?;
            if let Some(pfx) = prefix {
                docs.retain(|d| d.doc_id.starts_with(pfx.as_str()));
            }
            if cli.json {
                print_json(&docs)?;
            } else {
                print!("{}", render_ls(&cfg.scope, &docs, &painter));
            }
        }
        Command::Log { doc_id, limit } => {
            let mut summaries = cas.list_versions(&cfg.scope, doc_id).await?;
            if summaries.is_empty() {
                return Err(CliError::Store(StoreError::DocumentNotFound {
                    scope_id: cfg.scope.clone(),
                    doc_id: doc_id.clone(),
                }));
            }
            if let Some(n) = *limit {
                if summaries.len() > n {
                    let keep_from = summaries.len() - n;
                    summaries = summaries.split_off(keep_from);
                }
            }

            if cli.json {
                print_json(&summaries)?;
            } else {
                print!("{}", render_log(&cfg.scope, doc_id, &summaries, &painter));
            }
        }
        Command::Diff {
            doc_id,
            old_version,
            new_version,
            context,
            inline,
        } => {
            let opts = DiffOptions {
                context_lines: *context,
                inline_diff: *inline,
            };
            let diff = cas
                .diff_with_options(&cfg.scope, doc_id, *old_version, *new_version, &opts)
                .await?;

            if cli.json {
                print_json(&diff)?;
            } else {
                print!("{}", render_diff(&diff, &painter));
            }
        }
        Command::DiffDraft {
            doc_id,
            version,
            file,
            text,
            context,
            inline,
        } => {
            let draft = read_input_text(file.as_ref(), text.as_ref()).map_err(CliError::Message)?;
            let opts = DiffOptions {
                context_lines: *context,
                inline_diff: *inline,
            };
            let diff = cas
                .diff_against_text(&cfg.scope, doc_id, *version, &draft, &opts)
                .await?;

            if cli.json {
                print_json(&diff)?;
            } else {
                print!("{}", render_diff(&diff, &painter));
            }
        }
        Command::Restore {
            doc_id,
            target_version,
            author,
            message,
            expected_version,
        } => {
            let manifest = cas
                .restore(
                    &cfg.scope,
                    doc_id,
                    *target_version,
                    SaveOptions {
                        author: author.clone(),
                        message: message.clone(),
                        created_at: None,
                        expected_version: *expected_version,
                        skip_if_unchanged: false,
                    },
                )
                .await?;

            if cli.json {
                print_json(&manifest)?;
            } else {
                print!("{}", render_restore(*target_version, &manifest, &painter));
            }
        }
        Command::Verify {
            doc_id,
            version,
            all: _,
        } => {
            let reports = match (doc_id.as_deref(), version) {
                (Some(doc), Some(v)) => vec![cas.verify(&cfg.scope, doc, *v).await?],
                (Some(doc), None) => cas.verify_document(&cfg.scope, doc).await?,
                (None, _) => cas.verify_scope(&cfg.scope).await?,
            };

            if cli.json {
                print_json(&reports)?;
            } else {
                print!("{}", render_verify(&reports, &cfg.scope, &painter));
            }
        }
        Command::Stats => {
            let stats = cas.stats(&cfg.scope).await?;
            if cli.json {
                print_json(&stats)?;
            } else {
                print!("{}", render_stats(&stats, &painter));
            }
        }
        Command::Inspect { doc_id, version } => {
            let manifest = match version {
                Some(v) => cas.get_manifest(&cfg.scope, doc_id, *v).await?,
                None => {
                    let list = cas.list_versions(&cfg.scope, doc_id).await?;
                    let latest = list
                        .last()
                        .ok_or_else(|| {
                            CliError::Store(StoreError::DocumentNotFound {
                                scope_id: cfg.scope.clone(),
                                doc_id: doc_id.clone(),
                            })
                        })?
                        .version;
                    cas.get_manifest(&cfg.scope, doc_id, latest).await?
                }
            };

            print_json(&manifest)?;
        }
    }

    Ok(())
}

fn print_json<T: Serialize>(value: &T) -> Result<(), CliError> {
    let text = serde_json::to_string_pretty(value).map_err(|e| CliError::Message(e.to_string()))?;
    println!("{}", text);
    Ok(())
}

fn read_input_text(file: Option<&PathBuf>, text: Option<&String>) -> Result<String, String> {
    if let Some(t) = text {
        return Ok(t.clone());
    }
    if let Some(path) = file {
        return std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read '{}': {}", path.display(), e));
    }
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| format!("failed to read stdin: {}", e))?;
    Ok(buf)
}
