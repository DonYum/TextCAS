use std::fmt::Write as _;
use std::io::IsTerminal;

use textcas_core::{format_unified_diff, DiffResult, Manifest, VerifyReport, VersionSummary};
use textcas_store::{
    DeleteDocumentReport, DeleteScopeReport, DocumentSummary, ExportReport, GcReport, ImportReport,
    PruneReport, SaveResult, ScopeStats,
};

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
            if std::env::var("NO_COLOR").is_ok_and(|val| !val.is_empty()) {
                return false;
            }
            if std::env::var("TERM").is_ok_and(|term| term.eq_ignore_ascii_case("dumb")) {
                return false;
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

pub fn render_delete_document(report: &DeleteDocumentReport, painter: &Painter) -> String {
    if report.dry_run {
        format!(
            "{} {}/{} ({} version(s) would be removed; pass --execute to apply)\n",
            painter.cyan("delete (dry-run)"),
            report.scope_id,
            painter.bold(&report.doc_id),
            report.deleted_versions,
        )
    } else {
        format!(
            "{} {}/{} ({} version(s) removed; run `textcas gc --execute` to reclaim unreferenced chunks)\n",
            painter.yellow("deleted"),
            report.scope_id,
            painter.bold(&report.doc_id),
            report.deleted_versions,
        )
    }
}

pub fn render_delete_scope(report: &DeleteScopeReport, painter: &Painter) -> String {
    if report.dry_run {
        format!(
            "{} scope {} ({} documents, {} versions, {} chunks, {} would be removed; pass --execute to apply)\n",
            painter.cyan("delete (dry-run)"),
            painter.bold(&report.scope_id),
            report.deleted_documents,
            report.deleted_versions,
            report.deleted_chunks,
            format_bytes(report.deleted_chunk_bytes),
        )
    } else {
        format!(
            "{} scope {} ({} documents, {} versions, {} chunks, {})\n",
            painter.yellow("deleted"),
            painter.bold(&report.scope_id),
            report.deleted_documents,
            report.deleted_versions,
            report.deleted_chunks,
            format_bytes(report.deleted_chunk_bytes),
        )
    }
}

pub fn render_prune(report: &PruneReport, painter: &Painter) -> String {
    let verb = if report.dry_run {
        painter.cyan("prune (dry-run)")
    } else {
        painter.green("pruned")
    };
    let target = match &report.doc_id {
        Some(doc) => format!("{}/{}", report.scope_id, doc),
        None => format!("scope '{}'", report.scope_id),
    };
    let suffix = if report.dry_run {
        "; pass --execute to apply"
    } else {
        ""
    };
    format!(
        "{} {} (scanned_docs={}, pruned_docs={}, pruned_versions={}, retained_versions={}{})\n",
        verb,
        painter.bold(&target),
        report.scanned_documents,
        report.pruned_documents,
        report.pruned_versions,
        report.retained_versions,
        suffix,
    )
}

pub fn render_gc(scope: &str, report: &GcReport, painter: &Painter) -> String {
    let verb = if report.dry_run {
        painter.cyan("gc (dry-run)")
    } else {
        painter.green("gc")
    };
    let suffix = if report.dry_run {
        "; pass --execute to reclaim"
    } else {
        ""
    };
    format!(
        "{} scope {} (scanned_manifests={}, reachable_chunks={}, reclaimed_chunks={}, reclaimed_bytes={}{})\n",
        verb,
        painter.bold(scope),
        report.scanned_manifests,
        report.reachable_chunks,
        report.reclaimed_chunks,
        format_bytes(report.reclaimed_bytes),
        suffix,
    )
}

pub fn render_export(report: &ExportReport, output_path: &str, painter: &Painter) -> String {
    let short_hash = &report.archive_hash.as_str()[..12];
    let target = match &report.doc_id {
        Some(doc) => format!("{}/{}", report.scope_id, doc),
        None => format!("scope '{}'", report.scope_id),
    };
    format!(
        "{} {} -> {} (documents={}, manifests={}, chunks={}, chunk_bytes={}, archive_hash={})\n",
        painter.green("exported"),
        painter.bold(&target),
        output_path,
        report.documents,
        report.manifests,
        report.chunks,
        format_bytes(report.chunk_bytes),
        painter.dim(short_hash),
    )
}

pub fn render_import(report: &ImportReport, painter: &Painter) -> String {
    let scope_desc = if report.source_scope_id == report.target_scope_id {
        report.target_scope_id.clone()
    } else {
        format!("{} -> {}", report.source_scope_id, report.target_scope_id)
    };
    format!(
        "{} {} (documents={}, manifests_inserted={}, manifests_skipped={}, chunks_verified={}, chunks_written={}, chunks_reused={})\n",
        painter.green("imported"),
        painter.bold(&scope_desc),
        report.documents_imported,
        report.manifests_inserted,
        report.manifests_skipped,
        report.chunks_verified,
        report.chunks_written,
        report.chunks_reused,
    )
}
