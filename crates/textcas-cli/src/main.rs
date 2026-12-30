mod completions;
mod config;
mod error;
mod render;

use std::ffi::OsString;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{CommandFactory, Parser, Subcommand};
use serde::Serialize;
use textcas_core::{DiffOptions, DEFAULT_INLINE_THRESHOLD};
use textcas_store::{
    ChunkMaintenance, ChunkStore, DeleteOptions, ExportOptions, FsStore, GcOptions, ImportOptions,
    ManifestMaintenance, ManifestStore, PrunePolicy, SaveOptions, SqliteStore, StoreError, TextCas,
};

use crate::completions::{generate_completions, Shell};
use crate::config::{
    format_config_toml, is_postgres_uri, redact_store_display, resolve_color_only, resolve_config,
    BackendKind, CliOverrides, ColorChoice, ResolvedConfig, Strategy, CONFIG_FILE_NAME,
    DEFAULT_FS_DIR, DEFAULT_SCOPE, DEFAULT_SQLITE_FILE, WORKSPACE_DIR_NAME,
};
use crate::error::{CliError, EXIT_CODE_USAGE};
use crate::render::{
    render_delete_document, render_delete_scope, render_diff, render_export, render_gc,
    render_import, render_init, render_log, render_ls, render_prune, render_put, render_restore,
    render_stats, render_verify, Painter,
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

  # Lifecycle, GC (safe dry-run by default; pass --execute to apply) & portable migration
  textcas rm old-doc.md
  textcas rm old-doc.md --execute
  textcas prune --retain-latest 10
  textcas prune --retain-latest 10 --execute
  textcas gc
  textcas gc --execute --min-age 5m
  textcas export --scope team --output backup.ndjson
  textcas --backend fs --store ./target import --input backup.ndjson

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

    /// Delete a document's version history (or an entire scope with --entire-scope).
    /// Defaults to dry-run preview; pass --execute to actually delete.
    #[command(
        alias = "delete",
        after_help = "\
EXAMPLES:
  # Preview deletion (safe default, zero side effects)
  textcas rm charter.md
  textcas rm --entire-scope --scope staging

  # Execute deletion explicitly
  textcas rm charter.md --execute
  textcas rm --entire-scope --scope staging --execute --json"
    )]
    Rm {
        /// Document identifier to delete within the active scope
        #[arg(conflicts_with = "entire_scope")]
        doc_id: Option<String>,
        /// Delete EVERY document and chunk inside the active scope
        #[arg(long = "entire-scope", alias = "scope-all", conflicts_with = "doc_id")]
        entire_scope: bool,
        /// Preview what would be deleted without mutating storage (default)
        #[arg(long, conflicts_with = "execute", default_value_t = false)]
        dry_run: bool,
        /// Confirm and execute the deletion (without this flag, rm runs in dry-run preview mode)
        #[arg(long, aliases = ["apply", "yes"], conflicts_with = "dry_run", default_value_t = false)]
        execute: bool,
    },

    /// Prune old versions according to retention rules (always retains the latest version).
    /// Defaults to dry-run preview; pass --execute to actually delete.
    #[command(after_help = "\
EXAMPLES:
  # Preview what would be pruned (safe default)
  textcas prune charter.md --retain-latest 5
  textcas prune --retain-latest 10 --retain-after 2026-01-01T00:00:00Z

  # Apply pruning explicitly
  textcas prune charter.md --retain-latest 5 --execute")]
    Prune {
        /// Document identifier (omit to prune every document in the active scope)
        doc_id: Option<String>,
        /// Keep at least the latest N versions (union with --retain-after; minimum 1)
        #[arg(long = "retain-latest", alias = "keep")]
        retain_latest: Option<usize>,
        /// Keep versions created at or after this RFC 3339 timestamp (union with --retain-latest)
        #[arg(long = "retain-after", alias = "after")]
        retain_after: Option<String>,
        /// Report what would be pruned without deleting anything (default)
        #[arg(long, conflicts_with = "execute", default_value_t = false)]
        dry_run: bool,
        /// Confirm and execute pruning (without this flag, prune runs in dry-run preview mode)
        #[arg(long, aliases = ["apply", "yes"], conflicts_with = "dry_run", default_value_t = false)]
        execute: bool,
    },

    /// Run scope-isolated Mark-and-Sweep GC to reclaim unreferenced orphan chunks.
    /// Defaults to dry-run preview with a 5m grace period; pass --execute to reclaim.
    #[command(after_help = "\
EXAMPLES:
  # Safe preview with default 5m grace period (zero side effects)
  textcas gc
  textcas gc --min-age 0s --json

  # Execute GC explicitly
  textcas gc --execute --min-age 5m
  textcas gc --execute --min-age 0s")]
    Gc {
        /// Report reclaimable chunks without deleting anything (default)
        #[arg(long, conflicts_with = "execute", default_value_t = false)]
        dry_run: bool,
        /// Confirm and execute GC (without this flag, gc runs in dry-run preview mode)
        #[arg(long, aliases = ["apply", "yes"], conflicts_with = "dry_run", default_value_t = false)]
        execute: bool,
        /// Grace period protecting newly written chunks (e.g. 0s, 500ms, 30s, 5m, 1h, 7d)
        #[arg(long = "min-age", default_value = "5m")]
        min_age: String,
    },

    /// Export a scope (or a single document) as a verified portable NDJSON archive
    #[command(after_help = "\
EXAMPLES:
  textcas export --scope team --output backup.ndjson
  textcas export --scope team --doc charter.md --output charter.ndjson
  textcas export --scope team --output - | textcas --backend fs --store ./copy import --input -")]
    Export {
        /// Restrict export to a single document within the active scope
        #[arg(long = "doc")]
        doc: Option<String>,
        /// Output NDJSON file path (omit or pass '-' to stream to stdout)
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
    },

    /// Import a verified portable NDJSON archive into the target backend
    #[command(after_help = "\
EXAMPLES:
  textcas import --input backup.ndjson
  textcas --backend fs --store ./copy import --input backup.ndjson --target-scope staging
  cat backup.ndjson | textcas import --input - --json")]
    Import {
        /// Input NDJSON file path (omit or pass '-' to read from stdin)
        #[arg(long, short = 'i')]
        input: Option<PathBuf>,
        /// Override destination scope_id (defaults to the archive header's scope_id)
        #[arg(long = "target-scope")]
        target_scope: Option<String>,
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
    M: ManifestStore + ManifestMaintenance,
    C: ChunkStore + ChunkMaintenance,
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
        Command::Rm {
            doc_id,
            entire_scope,
            dry_run: _,
            execute,
        } => {
            let opts = DeleteOptions { dry_run: !*execute };
            if *entire_scope {
                let report = cas.delete_scope_with_options(&cfg.scope, opts).await?;
                if cli.json {
                    print_json(&report)?;
                } else {
                    print!("{}", render_delete_scope(&report, &painter));
                }
            } else if let Some(doc) = doc_id {
                let report = cas
                    .delete_document_with_options(&cfg.scope, doc, opts)
                    .await?;
                if cli.json {
                    print_json(&report)?;
                } else {
                    print!("{}", render_delete_document(&report, &painter));
                }
            } else {
                return Err(CliError::InvalidArguments(
                    "specify a <doc_id> to delete or pass --entire-scope to delete the whole scope"
                        .to_string(),
                ));
            }
        }
        Command::Prune {
            doc_id,
            retain_latest,
            retain_after,
            dry_run: _,
            execute,
        } => {
            let policy = PrunePolicy {
                retain_latest_n: *retain_latest,
                retain_after: retain_after.clone(),
                dry_run: !*execute,
            };
            let report = match doc_id.as_deref() {
                Some(doc) => cas.prune_document(&cfg.scope, doc, &policy).await?,
                None => cas.prune_scope(&cfg.scope, &policy).await?,
            };
            if cli.json {
                print_json(&report)?;
            } else {
                print!("{}", render_prune(&report, &painter));
            }
        }
        Command::Gc {
            dry_run: _,
            execute,
            min_age,
        } => {
            let min_age_dur = parse_duration(min_age)?;
            let report = cas
                .gc(
                    &cfg.scope,
                    GcOptions {
                        dry_run: !*execute,
                        min_age: min_age_dur,
                    },
                )
                .await?;
            if cli.json {
                print_json(&report)?;
            } else {
                print!("{}", render_gc(&cfg.scope, &report, &painter));
            }
        }
        Command::Export { doc, output } => {
            let opts = ExportOptions { doc_id: doc.clone() };
            let to_stdout = match output.as_deref() {
                None => true,
                Some(p) => p == Path::new("-"),
            };
            if to_stdout {
                let stdout = std::io::stdout();
                let mut writer = BufWriter::new(stdout.lock());
                let _report = cas.export_ndjson(&cfg.scope, opts, &mut writer).await?;
            } else {
                let path = output.as_ref().unwrap();
                validate_export_output_path(cfg, path)?;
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
                let tmp_name = format!(
                    ".{}.tmp-{}",
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("export"),
                    std::process::id()
                );
                let tmp_path = path.with_file_name(tmp_name);
                let export_res = {
                    let file = std::fs::File::create(&tmp_path).map_err(|e| {
                        CliError::Message(format!(
                            "failed to create '{}': {}",
                            tmp_path.display(),
                            e
                        ))
                    })?;
                    let mut writer = BufWriter::new(file);
                    cas.export_ndjson(&cfg.scope, opts, &mut writer).await
                };
                match export_res {
                    Ok(report) => {
                        if let Err(e) = std::fs::rename(&tmp_path, path) {
                            let _ = std::fs::remove_file(&tmp_path);
                            return Err(CliError::Message(format!(
                                "failed to write '{}': {}",
                                path.display(),
                                e
                            )));
                        }
                        if cli.json {
                            print_json(&report)?;
                        } else {
                            print!(
                                "{}",
                                render_export(&report, &path.to_string_lossy(), &painter)
                            );
                        }
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp_path);
                        return Err(CliError::Store(e));
                    }
                }
            }
        }
        Command::Import {
            input,
            target_scope,
        } => {
            let opts = ImportOptions {
                target_scope: target_scope.clone(),
            };
            let from_stdin = match input.as_deref() {
                None => true,
                Some(p) => p == Path::new("-"),
            };
            let report = if from_stdin {
                let stdin = std::io::stdin();
                let reader = BufReader::new(stdin.lock());
                cas.import_ndjson(opts, reader).await?
            } else {
                let path = input.as_ref().unwrap();
                let file = std::fs::File::open(path).map_err(|e| {
                    CliError::Message(format!("failed to open '{}': {}", path.display(), e))
                })?;
                let reader = BufReader::new(file);
                cas.import_ndjson(opts, reader).await?
            };
            if cli.json {
                print_json(&report)?;
            } else {
                print!("{}", render_import(&report, &painter));
            }
        }
    }

    Ok(())
}

fn normalize_fs_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut clean = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other.as_os_str()),
        }
    }
    if let Ok(canon) = std::fs::canonicalize(&clean) {
        return canon;
    }
    let mut tail: Vec<OsString> = Vec::new();
    let mut cur = clean.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut out = canon_parent;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        cur = parent;
    }
    clean
}

fn append_os_suffix(base: &Path, suffix: &str) -> PathBuf {
    let mut raw = base.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

fn validate_export_output_path(cfg: &ResolvedConfig, output: &Path) -> Result<(), CliError> {
    if output.is_dir() {
        return Err(CliError::InvalidArguments(format!(
            "export --output path '{}' is a directory; specify a file path",
            output.display()
        )));
    }
    match cfg.backend {
        BackendKind::Postgres => Ok(()),
        BackendKind::Sqlite => {
            let store_path = normalize_fs_path(Path::new(&cfg.store));
            let out_path = normalize_fs_path(output);
            let conflicts = out_path == store_path
                || out_path == append_os_suffix(&store_path, "-wal")
                || out_path == append_os_suffix(&store_path, "-shm")
                || out_path == append_os_suffix(&store_path, "-journal");
            if conflicts {
                return Err(CliError::InvalidArguments(format!(
                    "refusing to export over active SQLite store path '{}' (choose a different --output path)",
                    output.display()
                )));
            }
            Ok(())
        }
        BackendKind::Fs => {
            let store_path = normalize_fs_path(Path::new(&cfg.store));
            let out_path = normalize_fs_path(output);
            if out_path == store_path
                || out_path.starts_with(&store_path)
                || store_path.starts_with(&out_path)
            {
                return Err(CliError::InvalidArguments(format!(
                    "refusing to export into active filesystem store path '{}' (choose an --output path outside '{}')",
                    output.display(),
                    cfg.store
                )));
            }
            Ok(())
        }
    }
}

fn parse_duration(raw: &str) -> Result<Duration, CliError> {
    let trimmed = raw.trim();
    if trimmed == "0" {
        return Ok(Duration::ZERO);
    }
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| {
            CliError::InvalidArguments(format!(
                "invalid duration '{}': expected a unit suffix (ms, s, m, h, d), e.g. 0s, 30s, 5m, 1h",
                raw
            ))
        })?;
    if split == 0 {
        return Err(CliError::InvalidArguments(format!(
            "invalid duration '{}': expected a non-negative integer followed by ms, s, m, h, or d",
            raw
        )));
    }
    let value: u64 = trimmed[..split].parse().map_err(|_| {
        CliError::InvalidArguments(format!("invalid duration number in '{}'", raw))
    })?;
    let unit = trimmed[split..].trim().to_ascii_lowercase();
    match unit.as_str() {
        "ms" => Ok(Duration::from_millis(value)),
        "s" => Ok(Duration::from_secs(value)),
        "m" => value
            .checked_mul(60)
            .map(Duration::from_secs)
            .ok_or_else(|| CliError::InvalidArguments(format!("duration overflow: '{}'", raw))),
        "h" => value
            .checked_mul(3_600)
            .map(Duration::from_secs)
            .ok_or_else(|| CliError::InvalidArguments(format!("duration overflow: '{}'", raw))),
        "d" => value
            .checked_mul(86_400)
            .map(Duration::from_secs)
            .ok_or_else(|| CliError::InvalidArguments(format!("duration overflow: '{}'", raw))),
        _ => Err(CliError::InvalidArguments(format!(
            "invalid duration unit '{}' in '{}': expected ms, s, m, h, or d",
            unit, raw
        ))),
    }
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
