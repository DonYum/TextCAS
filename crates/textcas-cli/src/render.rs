use std::fmt::Write as _;
use std::io::IsTerminal;

use textcas_core::{format_unified_diff, DiffResult, Manifest, VerifyReport, VersionSummary};
use textcas_store::{DocumentSummary, SaveResult, ScopeStats};

use crate::config::{BackendKind, ColorChoice};

#[derive(Debug, Clone, Copy)]
pub struct Painter {
    enabled: bool,
}

impl Painter {
    pub fn for_stdout(choice: ColorChoice) -> Self {
        Self {
            enabled: should_color(choice, std::io::stdout().is_terminal()),
        }
    }

    pub fn for_stderr(choice: ColorChoice) -> Self {
        Self {
            enabled: should_color(choice, std::io::stderr().is_terminal()),
        }
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("\x1b[{}m{}\x1b[0m", code, text)
        } else {
            text.to_string()
        }
    }

    pub fn bold(&self, text: &str) -> String {
        self.paint("1", text)
    }

    pub fn dim(&self, text: &str) -> String {
        self.paint("2", text)
    }

    pub fn green(&self, text: &str) -> String {
        self.paint("32", text)
    }

    pub fn red(&self, text: &str) -> String {
        self.paint("31", text)
    }

    pub fn yellow(&self, text: &str) -> String {
        self.paint("33", text)
    }

    pub fn cyan(&self, text: &str) -> String {
        self.paint("36", text)
    }
}

fn should_color(choice: ColorChoice, is_tty: bool) -> bool {
    match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => {
            if !is_tty {
                return false;
            }
            if let Ok(val) = std::env::var("NO_COLOR") {
                if !val.is_empty() {
                    return false;
                }
            }
            if let Ok(term) = std::env::var("TERM") {
                if term.eq_ignore_ascii_case("dumb") {
                    return false;
                }
            }
            true
        }
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{} B", bytes)
    }
}

pub fn render_init(
    workspace_root: &str,
    config_path: &str,
    backend: BackendKind,
    store: &str,
    scope: &str,
    painter: &Painter,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} TextCAS workspace in {}",
        painter.green("initialized"),
        painter.bold(workspace_root)
    );
    let _ = writeln!(out, "  config:  {}", config_path);
    let _ = writeln!(out, "  backend: {}", backend.as_str());
    let _ = writeln!(out, "  store:   {}", store);
    let _ = writeln!(out, "  scope:   {}", scope);
    out
}

pub fn render_put(res: &SaveResult, painter: &Painter) -> String {
    let short_hash = &res.manifest.content_hash.as_str()[..12];
    if res.unchanged {
        format!(
            "{} {}/{} {} ({} bytes, {} entries, content_hash={})\n",
            painter.cyan("unchanged"),
            res.manifest.scope_id,
            res.manifest.doc_id,
            painter.bold(&format!("v{}", res.manifest.version)),
            res.manifest.total_bytes,
            res.manifest.entries.len(),
            painter.dim(short_hash),
        )
    } else {
        format!(
            "{} {}/{} {} ({} bytes, {} entries, chunks_written={}, chunks_reused={}, content_hash={})\n",
            painter.green("saved"),
            res.manifest.scope_id,
            res.manifest.doc_id,
            painter.bold(&format!("v{}", res.manifest.version)),
            res.manifest.total_bytes,
            res.manifest.entries.len(),
            res.chunks_written,
            res.chunks_reused,
            painter.dim(short_hash),
        )
    }
}

pub fn render_ls(scope: &str, docs: &[DocumentSummary], painter: &Painter) -> String {
    if docs.is_empty() {
        return format!("{}\n", painter.dim(&format!("(no documents in scope '{}')", scope)));
    }

    let doc_width = docs
        .iter()
        .map(|d| d.doc_id.len())
        .max()
        .unwrap_or(6)
        .max(6);

    let mut out = String::new();
    let header = format!(
        "{:<doc_width$}  {:<8}  {:<8}  {:>10}  {:<20}  {}",
        "DOC_ID",
        "LATEST",
        "VERSIONS",
        "BYTES",
        "UPDATED_AT",
        "MESSAGE",
        doc_width = doc_width
    );
    let _ = writeln!(out, "{}", painter.bold(&header));
    for d in docs {
        let msg = d.message.as_deref().unwrap_or("-");
        let ver = format!("v{}", d.latest_version);
        let _ = writeln!(
            out,
            "{:<doc_width$}  {}  {:<8}  {:>10}  {:<20}  {}",
            d.doc_id,
            painter.cyan(&format!("{:<8}", ver)),
            d.version_count,
            d.total_bytes,
            painter.dim(&format!("{:<20}", d.updated_at)),
            msg,
            doc_width = doc_width
        );
    }
    out
}

pub fn render_log(
    scope: &str,
    doc_id: &str,
    summaries: &[VersionSummary],
    painter: &Painter,
) -> String {
    if summaries.is_empty() {
        return format!(
            "{}\n",
            painter.dim(&format!("(no versions for {}/{})", scope, doc_id))
        );
    }

    let mut out = String::new();
    let header = format!(
        "{:<6} {:<8} {:<10} {:<10} {:<8} {:<14} {:<20} {}",
        "VER", "PARENT", "RESTORED", "BYTES", "CHUNKS", "AUTHOR", "CREATED_AT", "MESSAGE"
    );
    let _ = writeln!(out, "{}", painter.bold(&header));
    for s in summaries {
        let ver = format!("v{:<5}", s.version);
        let parent = s
            .parent_version
            .map(|v| format!("v{}", v))
            .unwrap_or_else(|| "-".to_string());
        let restored = s
            .restored_from
            .map(|v| format!("v{}", v))
            .unwrap_or_else(|| "-".to_string());
        let author = s.author.as_deref().unwrap_or("-");
        let msg = s.message.as_deref().unwrap_or("-");
        let restored_cell = if s.restored_from.is_some() {
            painter.yellow(&format!("{:<10}", restored))
        } else {
            format!("{:<10}", restored)
        };
        let _ = writeln!(
            out,
            "{} {:<8} {} {:<10} {:<8} {:<14} {} {}",
            painter.cyan(&ver),
            parent,
            restored_cell,
            s.total_bytes,
            s.chunk_count,
            author,
            painter.dim(&format!("{:<20}", s.created_at)),
            msg
        );
    }
    out
}

pub fn render_diff(result: &DiffResult, painter: &Painter) -> String {
    let raw = format_unified_diff(result);
    if !painter.enabled {
        return raw;
    }
    let mut out = String::with_capacity(raw.len() + 64);
    for line in raw.lines() {
        let styled = if line.starts_with("--- ") || line.starts_with("+++ ") {
            painter.bold(line)
        } else if line.starts_with("@@ ") {
            painter.cyan(line)
        } else if line.starts_with('-') {
            painter.red(line)
        } else if line.starts_with('+') {
            painter.green(line)
        } else if line.starts_with("# stats:")
            || line.starts_with("\\ No newline")
            || line.starts_with("(no differences")
        {
            painter.dim(line)
        } else {
            line.to_string()
        };
        out.push_str(&styled);
        out.push('\n');
    }
    out
}

pub fn render_restore(target_version: u64, manifest: &Manifest, painter: &Painter) -> String {
    format!(
        "{} {}/{} v{} -> new {} (parent={:?}, total_bytes={})\n",
        painter.green("restored"),
        manifest.scope_id,
        manifest.doc_id,
        target_version,
        painter.bold(&format!("v{}", manifest.version)),
        manifest.parent_version,
        manifest.total_bytes
    )
}

pub fn render_verify(reports: &[VerifyReport], scope: &str, painter: &Painter) -> String {
    if reports.is_empty() {
        return format!(
            "{}\n",
            painter.dim(&format!("(no versions to verify in scope '{}')", scope))
        );
    }
    let mut out = String::new();
    for r in reports {
        let _ = writeln!(
            out,
            "{} {}/{} {} ({} bytes, inline={}, chunk_refs={}, unique_chunks_verified={})",
            painter.green("OK"),
            r.scope_id,
            r.doc_id,
            painter.bold(&format!("v{}", r.version)),
            r.total_bytes,
            r.inline_entries,
            r.chunk_entries,
            r.unique_chunks_verified
        );
    }
    out
}

pub fn render_stats(stats: &ScopeStats, painter: &Painter) -> String {
    let dedup_pct = if stats.chunk_ref_bytes > 0 {
        (stats.dedup_saved_bytes as f64 / stats.chunk_ref_bytes as f64) * 100.0
    } else {
        0.0
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        painter.bold("Scope:"),
        painter.cyan(&stats.scope_id)
    );
    let _ = writeln!(out, "  documents:          {}", stats.document_count);
    let _ = writeln!(out, "  versions:           {}", stats.version_count);
    let _ = writeln!(
        out,
        "  logical size:       {} ({} bytes)",
        format_bytes(stats.logical_bytes),
        stats.logical_bytes
    );
    let _ = writeln!(
        out,
        "  inline entries:     {} ({})",
        stats.inline_entries,
        format_bytes(stats.inline_bytes)
    );
    let _ = writeln!(
        out,
        "  chunk references:   {} ({})",
        stats.chunk_refs,
        format_bytes(stats.chunk_ref_bytes)
    );
    let _ = writeln!(
        out,
        "  unique chunks:      {} ({})",
        stats.unique_chunks,
        format_bytes(stats.stored_chunk_bytes)
    );
    let _ = writeln!(
        out,
        "  dedup saved:        {} ({:.1}%)",
        painter.green(&format_bytes(stats.dedup_saved_bytes)),
        dedup_pct
    );
    out
}
