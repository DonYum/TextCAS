use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use textcas_core::{
    format_unified_diff, ChunkConfig, ChunkStrategy, DiffOptions, HashAlg, DEFAULT_INLINE_THRESHOLD,
};
use textcas_store::{
    ChunkStore, FsStore, ManifestStore, SaveOptions, SqliteStore, StoreError, TextCas,
};

const EXIT_CODE_FAILURE: u8 = 1;
// Exit code 2 is reserved by clap for CLI usage / argument parsing errors.
const EXIT_CODE_VERSION_CONFLICT: u8 = 3;

enum CliError {
    Store(StoreError),
    Message(String),
}

impl From<StoreError> for CliError {
    fn from(err: StoreError) -> Self {
        CliError::Store(err)
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::Store(e) => write!(f, "{}", e),
            CliError::Message(m) => f.write_str(m),
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BackendKind {
    Sqlite,
    Fs,
    #[cfg(feature = "postgres")]
    Postgres,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Strategy {
    Markdown,
    Paragraph,
}

#[derive(Debug, Parser)]
#[command(
    name = "textcas",
    version,
    about = "TextCAS — content-addressed text versioning & two-stage diff CLI"
)]
struct Cli {
    /// Storage backend to use
    #[arg(long, value_enum, default_value_t = BackendKind::Sqlite, global = true)]
    backend: BackendKind,

    /// Store location (SQLite file, filesystem directory or PostgreSQL URI)
    #[arg(long, global = true)]
    store: Option<PathBuf>,

    /// Tenant / workspace isolation scope identifier
    #[arg(long, default_value = "default", global = true)]
    scope: String,

    /// Inline threshold in UTF-8 bytes for short segments
    #[arg(long, default_value_t = DEFAULT_INLINE_THRESHOLD, global = true)]
    inline_threshold: usize,

    /// Segmentation policy used only when saving
    #[arg(long, value_enum, default_value_t = Strategy::Markdown, global = true)]
    strategy: Strategy,

    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Save a new version of a document (reads from --file, --text, or stdin)
    Save {
        /// Document identifier within the scope
        doc_id: String,
        /// Path to a UTF-8 input file
        #[arg(long, conflicts_with = "text")]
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
        #[arg(long, default_value_t = false)]
        skip_if_unchanged: bool,
    },
    /// Retrieve and reconstruct a document version (defaults to latest)
    Get {
        doc_id: String,
        /// Specific version number (omit for latest)
        #[arg(long)]
        version: Option<u64>,
    },
    /// List version history for a document
    List { doc_id: String },
    /// Compute two-stage diff between two versions of a document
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
    /// Preview two-stage diff between a stored version (defaults to latest) and unpersisted draft text
    DiffDraft {
        /// Document identifier within the scope
        doc_id: String,
        /// Base version to compare against (omit for latest)
        #[arg(long)]
        version: Option<u64>,
        /// Path to a UTF-8 draft input file
        #[arg(long, conflicts_with = "text")]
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
    /// Verify cryptographic & structural integrity of one version (or all versions)
    Verify {
        doc_id: String,
        /// Specific version number (omit to verify all versions)
        #[arg(long)]
        version: Option<u64>,
    },
    /// Inspect the raw Schema-1 manifest JSON of a version (defaults to latest)
    Inspect {
        doc_id: String,
        #[arg(long)]
        version: Option<u64>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let store_path = cli.store.clone().unwrap_or_else(|| match cli.backend {
        BackendKind::Sqlite => PathBuf::from(".textcas.db"),
        BackendKind::Fs => PathBuf::from(".textcas"),
        #[cfg(feature = "postgres")]
        BackendKind::Postgres => PathBuf::new(),
    });

    let chunk_cfg = ChunkConfig {
        inline_threshold: cli.inline_threshold,
        strategy: match cli.strategy {
            Strategy::Markdown => ChunkStrategy::MarkdownSemantic,
            Strategy::Paragraph => ChunkStrategy::BlankLineParagraph,
        },
        hash_alg: HashAlg::Sha256,
    };

    let result = match cli.backend {
        #[cfg(feature = "postgres")]
        BackendKind::Postgres => match store_path.to_str().filter(|s| !s.is_empty()) {
            Some(url) => match textcas_store::PostgresStore::connect(url).await {
                Ok(store) => {
                    let cas = TextCas::new(store.clone(), store).with_chunk_config(chunk_cfg);
                    dispatch(&cas, &cli).await
                }
                Err(e) => Err(CliError::Store(e)),
            },
            None => Err(CliError::Message("--backend postgres requires --store postgres://...".into())),
        },
        BackendKind::Sqlite => match SqliteStore::open(&store_path) {
            Ok(store) => {
                let cas = TextCas::new(store.clone(), store).with_chunk_config(chunk_cfg);
                dispatch(&cas, &cli).await
            }
            Err(e) => Err(CliError::Store(e)),
        },
        BackendKind::Fs => match FsStore::open(&store_path) {
            Ok(store) => {
                let cas = TextCas::new(store.clone(), store).with_chunk_config(chunk_cfg);
                dispatch(&cas, &cli).await
            }
            Err(e) => Err(CliError::Store(e)),
        },
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let msg = err.to_string();
            match err {
                CliError::Store(StoreError::VersionConflict {
                    scope_id,
                    doc_id,
                    expected,
                    actual,
                }) => {
                    if cli.json {
                        let payload = serde_json::json!({
                            "error": "version_conflict",
                            "code": EXIT_CODE_VERSION_CONFLICT,
                            "scope_id": scope_id,
                            "doc_id": doc_id,
                            "expected": expected,
                            "actual": actual,
                            "message": msg,
                        });
                        eprintln!(
                            "{}",
                            serde_json::to_string_pretty(&payload).unwrap_or(msg)
                        );
                    } else {
                        eprintln!("error: {}", msg);
                    }
                    ExitCode::from(EXIT_CODE_VERSION_CONFLICT)
                }
                _ => {
                    if cli.json {
                        let payload = serde_json::json!({
                            "error": "error",
                            "code": EXIT_CODE_FAILURE,
                            "message": msg,
                        });
                        eprintln!(
                            "{}",
                            serde_json::to_string_pretty(&payload).unwrap_or(msg)
                        );
                    } else {
                        eprintln!("error: {}", msg);
                    }
                    ExitCode::from(EXIT_CODE_FAILURE)
                }
            }
        }
    }
}

async fn dispatch<M, C>(cas: &TextCas<M, C>, cli: &Cli) -> Result<(), CliError>
where
    M: ManifestStore,
    C: ChunkStore,
{
    match &cli.command {
        Command::Save {
            doc_id,
            file,
            text,
            author,
            message,
            expected_version,
            skip_if_unchanged,
        } => {
            let input = read_input_text(file.as_ref(), text.as_ref()).map_err(CliError::Message)?;
            let res = cas
                .save_version(
                    &cli.scope,
                    doc_id,
                    &input,
                    SaveOptions {
                        author: author.clone(),
                        message: message.clone(),
                        created_at: None,
                        expected_version: *expected_version,
                        skip_if_unchanged: *skip_if_unchanged,
                    },
                )
                .await?;

            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| CliError::Message(e.to_string()))?
                );
            } else if res.unchanged {
                println!(
                    "unchanged {}/{} v{} ({} bytes, {} entries, content_hash={})",
                    res.manifest.scope_id,
                    res.manifest.doc_id,
                    res.manifest.version,
                    res.manifest.total_bytes,
                    res.manifest.entries.len(),
                    &res.manifest.content_hash.as_str()[..12]
                );
            } else {
                println!(
                    "saved {}/{} v{} ({} bytes, {} entries, chunks_written={}, chunks_reused={}, content_hash={})",
                    res.manifest.scope_id,
                    res.manifest.doc_id,
                    res.manifest.version,
                    res.manifest.total_bytes,
                    res.manifest.entries.len(),
                    res.chunks_written,
                    res.chunks_reused,
                    &res.manifest.content_hash.as_str()[..12]
                );
            }
        }
        Command::Get { doc_id, version } => {
            let res = match version {
                Some(v) => cas.get_version(&cli.scope, doc_id, *v).await?,
                None => cas.get_latest(&cli.scope, doc_id).await?,
            };

            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| CliError::Message(e.to_string()))?
                );
            } else {
                print!("{}", res.text);
            }
        }
        Command::List { doc_id } => {
            let summaries = cas.list_versions(&cli.scope, doc_id).await?;

            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summaries)
                        .map_err(|e| CliError::Message(e.to_string()))?
                );
            } else if summaries.is_empty() {
                println!("(no versions for {}/{})", cli.scope, doc_id);
            } else {
                println!(
                    "{:<6} {:<8} {:<10} {:<10} {:<8} {:<20} {}",
                    "VER", "PARENT", "RESTORED", "BYTES", "CHUNKS", "CREATED_AT", "MESSAGE"
                );
                for s in summaries {
                    let parent = s
                        .parent_version
                        .map(|v| format!("v{}", v))
                        .unwrap_or_else(|| "-".to_string());
                    let restored = s
                        .restored_from
                        .map(|v| format!("v{}", v))
                        .unwrap_or_else(|| "-".to_string());
                    let msg = s.message.as_deref().unwrap_or("-");
                    println!(
                        "v{:<5} {:<8} {:<10} {:<10} {:<8} {:<20} {}",
                        s.version,
                        parent,
                        restored,
                        s.total_bytes,
                        s.chunk_count,
                        s.created_at,
                        msg
                    );
                }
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
                .diff_with_options(&cli.scope, doc_id, *old_version, *new_version, &opts)
                .await?;

            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&diff)
                        .map_err(|e| CliError::Message(e.to_string()))?
                );
            } else {
                print!("{}", format_unified_diff(&diff));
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
            let input = read_input_text(file.as_ref(), text.as_ref()).map_err(CliError::Message)?;
            let opts = DiffOptions {
                context_lines: *context,
                inline_diff: *inline,
            };
            let diff = cas
                .diff_against_text(&cli.scope, doc_id, *version, &input, &opts)
                .await?;

            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&diff)
                        .map_err(|e| CliError::Message(e.to_string()))?
                );
            } else {
                print!("{}", format_unified_diff(&diff));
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
                    &cli.scope,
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
                println!(
                    "{}",
                    serde_json::to_string_pretty(&manifest)
                        .map_err(|e| CliError::Message(e.to_string()))?
                );
            } else {
                println!(
                    "restored {}/{} v{} -> new v{} (parent={:?}, total_bytes={})",
                    manifest.scope_id,
                    manifest.doc_id,
                    target_version,
                    manifest.version,
                    manifest.parent_version,
                    manifest.total_bytes
                );
            }
        }
        Command::Verify { doc_id, version } => {
            let mut reports = Vec::new();
            match version {
                Some(v) => {
                    reports.push(cas.verify(&cli.scope, doc_id, *v).await?);
                }
                None => {
                    let versions = cas.list_versions(&cli.scope, doc_id).await?;
                    if versions.is_empty() {
                        return Err(CliError::Store(StoreError::DocumentNotFound {
                            scope_id: cli.scope.clone(),
                            doc_id: doc_id.clone(),
                        }));
                    }
                    for summary in versions {
                        reports.push(cas.verify(&cli.scope, doc_id, summary.version).await?);
                    }
                }
            }

            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&reports)
                        .map_err(|e| CliError::Message(e.to_string()))?
                );
            } else {
                for r in reports {
                    println!(
                        "OK {}/{} v{} ({} bytes, inline={}, chunk_refs={}, unique_chunks_verified={})",
                        r.scope_id,
                        r.doc_id,
                        r.version,
                        r.total_bytes,
                        r.inline_entries,
                        r.chunk_entries,
                        r.unique_chunks_verified
                    );
                }
            }
        }
        Command::Inspect { doc_id, version } => {
            let manifest = match version {
                Some(v) => cas.get_manifest(&cli.scope, doc_id, *v).await?,
                None => {
                    let list = cas.list_versions(&cli.scope, doc_id).await?;
                    let latest = list
                        .last()
                        .ok_or_else(|| {
                            CliError::Store(StoreError::DocumentNotFound {
                                scope_id: cli.scope.clone(),
                                doc_id: doc_id.clone(),
                            })
                        })?
                        .version;
                    cas.get_manifest(&cli.scope, doc_id, latest).await?
                }
            };

            println!(
                "{}",
                serde_json::to_string_pretty(&manifest)
                    .map_err(|e| CliError::Message(e.to_string()))?
            );
        }
    }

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
