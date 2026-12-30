use std::path::{Path, PathBuf};

use clap::ValueEnum;
use serde::Serialize;
use textcas_core::{ChunkConfig, ChunkStrategy, HashAlg, DEFAULT_INLINE_THRESHOLD};

use crate::error::CliError;

pub const WORKSPACE_DIR_NAME: &str = ".textcas";
pub const CONFIG_FILE_NAME: &str = "config.toml";
pub const DEFAULT_SQLITE_FILE: &str = "store.db";
pub const DEFAULT_FS_DIR: &str = "store";
pub const DEFAULT_SCOPE: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    Sqlite,
    Fs,
    Postgres,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Sqlite => "sqlite",
            BackendKind::Fs => "fs",
            BackendKind::Postgres => "postgres",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sqlite" => Ok(BackendKind::Sqlite),
            "fs" => Ok(BackendKind::Fs),
            "postgres" | "postgresql" | "pg" => Ok(BackendKind::Postgres),
            other => Err(CliError::Config(format!(
                "invalid backend '{}': expected one of sqlite, fs, postgres",
                other
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Strategy {
    Markdown,
    Paragraph,
}

impl Strategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Strategy::Markdown => "markdown",
            Strategy::Paragraph => "paragraph",
        }
    }

    pub fn to_chunk_strategy(self) -> ChunkStrategy {
        match self {
            Strategy::Markdown => ChunkStrategy::MarkdownSemantic,
            Strategy::Paragraph => ChunkStrategy::BlankLineParagraph,
        }
    }

    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "markdown" | "markdown_semantic" => Ok(Strategy::Markdown),
            "paragraph" | "blank_line_paragraph" => Ok(Strategy::Paragraph),
            other => Err(CliError::Config(format!(
                "invalid strategy '{}': expected one of markdown, paragraph",
                other
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorChoice {
    Auto,
    Always,
    Never,
}

impl ColorChoice {
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(ColorChoice::Auto),
            "always" => Ok(ColorChoice::Always),
            "never" => Ok(ColorChoice::Never),
            other => Err(CliError::Config(format!(
                "invalid color option '{}': expected one of auto, always, never",
                other
            ))),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigFile {
    pub backend: Option<BackendKind>,
    pub store: Option<String>,
    pub scope: Option<String>,
    pub inline_threshold: Option<usize>,
    pub strategy: Option<Strategy>,
    pub color: Option<ColorChoice>,
}

#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub backend: Option<BackendKind>,
    pub store: Option<String>,
    pub scope: Option<String>,
    pub inline_threshold: Option<usize>,
    pub strategy: Option<Strategy>,
    pub color: Option<ColorChoice>,
}

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub backend: BackendKind,
    pub store: String,
    pub scope: String,
    pub inline_threshold: usize,
    pub strategy: Strategy,
    pub color: ColorChoice,
    #[allow(dead_code)]
    pub workspace_root: Option<PathBuf>,
    #[allow(dead_code)]
    pub config_source: Option<PathBuf>,
}

impl ResolvedConfig {
    pub fn chunk_config(&self) -> ChunkConfig {
        ChunkConfig {
            max_chunk_bytes: None,
            inline_threshold: self.inline_threshold,
            strategy: self.strategy.to_chunk_strategy(),
            hash_alg: HashAlg::Sha256,
        }
    }
}

pub fn is_postgres_uri(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://")
}

/// Redact credentials embedded in PostgreSQL URIs before displaying in terminal or JSON output.
pub fn redact_store_display(store: &str) -> String {
    if !is_postgres_uri(store) {
        return store.to_string();
    }
    let Some(scheme_end) = store.find("://") else {
        return store.to_string();
    };
    let prefix = &store[..scheme_end + 3];
    let rest = &store[scheme_end + 3..];
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let suffix = &rest[auth_end..];

    let redacted_authority = if let Some(at_idx) = authority.rfind('@') {
        let userinfo = &authority[..at_idx];
        let hostport = &authority[at_idx + 1..];
        if let Some(colon_idx) = userinfo.find(':') {
            format!("{}:***@{}", &userinfo[..colon_idx], hostport)
        } else {
            authority.to_string()
        }
    } else {
        authority.to_string()
    };

    let redacted_suffix = redact_query_password(suffix);
    format!("{}{}{}", prefix, redacted_authority, redacted_suffix)
}

fn redact_query_password(suffix: &str) -> String {
    let Some(q_idx) = suffix.find('?') else {
        return suffix.to_string();
    };
    let before_q = &suffix[..q_idx + 1];
    let after_q = &suffix[q_idx + 1..];
    let (query, fragment) = match after_q.find('#') {
        Some(hash_idx) => (&after_q[..hash_idx], &after_q[hash_idx..]),
        None => (after_q, ""),
    };
    let redacted_params: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((k, _)) if k.eq_ignore_ascii_case("password") => format!("{}=***", k),
            _ => pair.to_string(),
        })
        .collect();
    format!("{}{}{}", before_q, redacted_params.join("&"), fragment)
}

/// Find the nearest `.textcas/config.toml` walking upward from `start_dir`.
/// Returns `(workspace_root, config_file_path)`.
pub fn find_workspace_config(start_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut current = Some(start_dir);
    while let Some(dir) = current {
        let cfg = dir.join(WORKSPACE_DIR_NAME).join(CONFIG_FILE_NAME);
        if cfg.is_file() {
            return Some((dir.to_path_buf(), cfg));
        }
        current = dir.parent();
    }
    None
}

/// Resolve the user-level configuration path:
/// 1. `$XDG_CONFIG_HOME/textcas/config.toml`
/// 2. `$HOME/.config/textcas/config.toml` (or `%USERPROFILE%/.config/textcas/config.toml`)
/// 3. `%APPDATA%/textcas/config.toml` (Windows fallback)
pub fn user_config_path() -> Option<PathBuf> {
    if let Some(xdg) = non_empty_env("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join("textcas").join(CONFIG_FILE_NAME));
    }
    if let Some(home) = non_empty_env("HOME").or_else(|| non_empty_env("USERPROFILE")) {
        let candidate = PathBuf::from(&home)
            .join(".config")
            .join("textcas")
            .join(CONFIG_FILE_NAME);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        if let Some(appdata) = non_empty_env("APPDATA") {
            let win_candidate = PathBuf::from(appdata)
                .join("textcas")
                .join(CONFIG_FILE_NAME);
            if win_candidate.is_file() {
                return Some(win_candidate);
            }
        }
        return Some(candidate);
    }
    #[cfg(windows)]
    if let Some(appdata) = non_empty_env("APPDATA") {
        return Some(PathBuf::from(appdata).join("textcas").join(CONFIG_FILE_NAME));
    }
    None
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn read_env_layer() -> Result<ConfigFile, CliError> {
    let backend = match non_empty_env("TEXTCAS_BACKEND") {
        Some(raw) => Some(BackendKind::parse(&raw)?),
        None => None,
    };
    let store = non_empty_env("TEXTCAS_STORE");
    let scope = non_empty_env("TEXTCAS_SCOPE");
    let inline_threshold = match non_empty_env("TEXTCAS_INLINE_THRESHOLD") {
        Some(raw) => Some(raw.trim().parse::<usize>().map_err(|_| {
            CliError::Config(format!(
                "invalid TEXTCAS_INLINE_THRESHOLD '{}': expected non-negative integer",
                raw
            ))
        })?),
        None => None,
    };
    let strategy = match non_empty_env("TEXTCAS_STRATEGY") {
        Some(raw) => Some(Strategy::parse(&raw)?),
        None => None,
    };
    let color = match non_empty_env("TEXTCAS_COLOR") {
        Some(raw) => Some(ColorChoice::parse(&raw)?),
        None => None,
    };
    Ok(ConfigFile {
        backend,
        store,
        scope,
        inline_threshold,
        strategy,
        color,
    })
}

fn resolve_store_relative_to_config(raw_store: &str, config_path: &Path) -> String {
    if is_postgres_uri(raw_store) {
        return raw_store.to_string();
    }
    let path = Path::new(raw_store);
    if path.is_absolute() {
        return raw_store.to_string();
    }
    match config_path.parent() {
        Some(parent) => parent.join(path).to_string_lossy().into_owned(),
        None => raw_store.to_string(),
    }
}

/// Resolve effective runtime configuration with precedence:
/// CLI flags > environment variables > nearest `.textcas/config.toml` > user config.
pub fn resolve_config(cli: &CliOverrides, cwd: &Path) -> Result<ResolvedConfig, CliError> {
    let env_layer = read_env_layer()?;
    let user_path = user_config_path();
    resolve_config_with_sources(cli, &env_layer, cwd, user_path.as_deref())
}

pub fn resolve_config_with_sources(
    cli: &CliOverrides,
    env_layer: &ConfigFile,
    cwd: &Path,
    user_cfg_path: Option<&Path>,
) -> Result<ResolvedConfig, CliError> {
    let workspace_found = find_workspace_config(cwd);
    let (workspace_root, workspace_cfg_path, workspace_cfg) = match workspace_found {
        Some((root, path)) => {
            let parsed = load_config_file(&path)?;
            (Some(root), Some(path), Some(parsed))
        }
        None => (None, None, None),
    };

    let (user_cfg_loaded_path, user_cfg) = match user_cfg_path {
        Some(path) if path.is_file() => (Some(path.to_path_buf()), Some(load_config_file(path)?)),
        _ => (None, None),
    };

    let config_source = workspace_cfg_path.clone().or(user_cfg_loaded_path.clone());

    // Resolve store + track which layer supplied it so backend inference respects precedence.
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Layer {
        User = 1,
        Workspace = 2,
        Env = 3,
        Cli = 4,
    }

    let store_val = cli
        .store
        .as_ref()
        .map(|s| (Layer::Cli, s.clone()))
        .or_else(|| env_layer.store.as_ref().map(|s| (Layer::Env, s.clone())))
        .or_else(|| {
            workspace_cfg
                .as_ref()
                .and_then(|c| c.store.as_ref())
                .zip(workspace_cfg_path.as_ref())
                .map(|(s, p)| (Layer::Workspace, resolve_store_relative_to_config(s, p)))
        })
        .or_else(|| {
            user_cfg
                .as_ref()
                .and_then(|c| c.store.as_ref())
                .zip(user_cfg_loaded_path.as_ref())
                .map(|(s, p)| (Layer::User, resolve_store_relative_to_config(s, p)))
        });

    let backend_val = cli
        .backend
        .map(|b| (Layer::Cli, b))
        .or_else(|| env_layer.backend.map(|b| (Layer::Env, b)))
        .or_else(|| {
            workspace_cfg
                .as_ref()
                .and_then(|c| c.backend)
                .map(|b| (Layer::Workspace, b))
        })
        .or_else(|| {
            user_cfg
                .as_ref()
                .and_then(|c| c.backend)
                .map(|b| (Layer::User, b))
        });

    let Some((store_layer, store)) = store_val else {
        return Err(CliError::WorkspaceNotFound {
            searched_from: cwd.to_path_buf(),
        });
    };

    let backend = match backend_val {
        // If a higher-priority layer provided a postgres:// URI (e.g. CLI --store postgres://...
        // overriding a local workspace sqlite config), infer Postgres automatically.
        Some((backend_layer, _)) if is_postgres_uri(&store) && store_layer > backend_layer => {
            BackendKind::Postgres
        }
        Some((_, b)) => b,
        None if is_postgres_uri(&store) => BackendKind::Postgres,
        None => BackendKind::Sqlite,
    };

    let scope = cli
        .scope
        .clone()
        .or_else(|| env_layer.scope.clone())
        .or_else(|| workspace_cfg.as_ref().and_then(|c| c.scope.clone()))
        .or_else(|| user_cfg.as_ref().and_then(|c| c.scope.clone()))
        .unwrap_or_else(|| DEFAULT_SCOPE.to_string());

    let inline_threshold = cli
        .inline_threshold
        .or(env_layer.inline_threshold)
        .or_else(|| workspace_cfg.as_ref().and_then(|c| c.inline_threshold))
        .or_else(|| user_cfg.as_ref().and_then(|c| c.inline_threshold))
        .unwrap_or(DEFAULT_INLINE_THRESHOLD);

    let strategy = cli
        .strategy
        .or(env_layer.strategy)
        .or_else(|| workspace_cfg.as_ref().and_then(|c| c.strategy))
        .or_else(|| user_cfg.as_ref().and_then(|c| c.strategy))
        .unwrap_or(Strategy::Markdown);

    let color = cli
        .color
        .or(env_layer.color)
        .or_else(|| workspace_cfg.as_ref().and_then(|c| c.color))
        .or_else(|| user_cfg.as_ref().and_then(|c| c.color))
        .unwrap_or(ColorChoice::Auto);

    Ok(ResolvedConfig {
        backend,
        store,
        scope,
        inline_threshold,
        strategy,
        color,
        workspace_root,
        config_source,
    })
}

/// Resolve color preference even when no workspace exists (e.g., `init`, `completions`, errors).
pub fn resolve_color_only(cli_color: Option<ColorChoice>) -> ColorChoice {
    if let Some(c) = cli_color {
        return c;
    }
    non_empty_env("TEXTCAS_COLOR")
        .and_then(|raw| ColorChoice::parse(&raw).ok())
        .unwrap_or(ColorChoice::Auto)
}

pub fn load_config_file(path: &Path) -> Result<ConfigFile, CliError> {
    let content = std::fs::read_to_string(path).map_err(|e| {
        CliError::Config(format!(
            "failed to read config '{}': {}",
            path.display(),
            e
        ))
    })?;
    parse_config_toml(&content, path)
}

/// Serialize workspace settings to clean TOML.
pub fn format_config_toml(
    backend: BackendKind,
    store: &str,
    scope: &str,
    inline_threshold: usize,
    strategy: Strategy,
) -> String {
    format!(
        "# TextCAS workspace configuration\n\
         backend = {}\n\
         store = {}\n\
         scope = {}\n\
         inline_threshold = {}\n\
         strategy = {}\n",
        toml_quote(backend.as_str()),
        toml_quote(store),
        toml_quote(scope),
        inline_threshold,
        toml_quote(strategy.as_str()),
    )
}

fn toml_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn parse_config_toml(input: &str, path: &Path) -> Result<ConfigFile, CliError> {
    let mut cfg = ConfigFile::default();
    let mut section: Option<String> = None;

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = strip_toml_comment(raw_line).trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let name = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
            if name.is_empty() {
                return Err(CliError::Config(format!(
                    "{}:{}: empty table header",
                    path.display(),
                    line_no
                )));
            }
            section = Some(name);
            continue;
        }

        // Ignore unknown sections so future extensions do not break existing configs,
        // while parsing root keys and `[textcas]` / `[defaults]` / `[store]` tables.
        if matches!(
            section.as_deref(),
            Some(sec) if sec != "textcas" && sec != "defaults" && sec != "store"
        ) {
            continue;
        }

        let Some((key_raw, val_raw)) = trimmed.split_once('=') else {
            return Err(CliError::Config(format!(
                "{}:{}: expected 'key = value'",
                path.display(),
                line_no
            )));
        };

        let key = key_raw.trim();
        let val = val_raw.trim();
        if val.is_empty() {
            return Err(CliError::Config(format!(
                "{}:{}: missing value for key '{}'",
                path.display(),
                line_no,
                key
            )));
        }

        match key {
            "backend" => {
                let s = parse_toml_string(val, path, line_no)?;
                cfg.backend = Some(BackendKind::parse(&s)?);
            }
            "store" | "path" | "url" => {
                let s = parse_toml_string(val, path, line_no)?;
                if s.trim().is_empty() {
                    return Err(CliError::Config(format!(
                        "{}:{}: '{}' cannot be empty",
                        path.display(),
                        line_no,
                        key
                    )));
                }
                cfg.store = Some(s);
            }
            "scope" => {
                let s = parse_toml_string(val, path, line_no)?;
                cfg.scope = Some(s);
            }
            "inline_threshold" => {
                let cleaned = val.replace('_', "");
                let n = cleaned.parse::<usize>().map_err(|_| {
                    CliError::Config(format!(
                        "{}:{}: invalid integer for inline_threshold: '{}'",
                        path.display(),
                        line_no,
                        val
                    ))
                })?;
                cfg.inline_threshold = Some(n);
            }
            "strategy" => {
                let s = parse_toml_string(val, path, line_no)?;
                cfg.strategy = Some(Strategy::parse(&s)?);
            }
            "color" => {
                let s = parse_toml_string(val, path, line_no)?;
                cfg.color = Some(ColorChoice::parse(&s)?);
            }
            other => {
                return Err(CliError::Config(format!(
                    "{}:{}: unknown config key '{}'",
                    path.display(),
                    line_no,
                    other
                )));
            }
        }
    }

    Ok(cfg)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    for (i, ch) in line.char_indices() {
        if in_double {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..i],
                _ => {}
            }
        }
    }
    line
}

fn parse_toml_string(val: &str, path: &Path, line_no: usize) -> Result<String, CliError> {
    if val.starts_with('"') {
        if !val.ends_with('"') || val.len() < 2 {
            return Err(CliError::Config(format!(
                "{}:{}: unterminated double-quoted string",
                path.display(),
                line_no
            )));
        }
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                let Some(next) = chars.next() else {
                    return Err(CliError::Config(format!(
                        "{}:{}: trailing escape in string",
                        path.display(),
                        line_no
                    )));
                };
                match next {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => {
                        return Err(CliError::Config(format!(
                            "{}:{}: unsupported escape sequence '\\{}'",
                            path.display(),
                            line_no,
                            other
                        )));
                    }
                }
            } else {
                out.push(ch);
            }
        }
        Ok(out)
    } else if val.starts_with('\'') {
        if !val.ends_with('\'') || val.len() < 2 {
            return Err(CliError::Config(format!(
                "{}:{}: unterminated single-quoted string",
                path.display(),
                line_no
            )));
        }
        Ok(val[1..val.len() - 1].to_string())
    } else {
        Err(CliError::Config(format!(
            "{}:{}: expected quoted string value, got '{}'",
            path.display(),
            line_no,
            val
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parse_and_format_toml_round_trip() {
        let toml = format_config_toml(
            BackendKind::Sqlite,
            "store.db",
            "acme/prod",
            512,
            Strategy::Paragraph,
        );
        let parsed = parse_config_toml(&toml, Path::new("config.toml")).unwrap();
        assert_eq!(parsed.backend, Some(BackendKind::Sqlite));
        assert_eq!(parsed.store.as_deref(), Some("store.db"));
        assert_eq!(parsed.scope.as_deref(), Some("acme/prod"));
        assert_eq!(parsed.inline_threshold, Some(512));
        assert_eq!(parsed.strategy, Some(Strategy::Paragraph));
    }

    #[test]
    fn parse_toml_comments_and_literal_strings() {
        let toml = r#"
            # User global config
            [defaults]
            backend = "fs" # filesystem backend
            store = 'C:\Users\dev\.textcas\store' # keep backslashes
            scope = "team#1" # hash inside quotes must stay
            inline_threshold = 1_024
            color = "never"
        "#;
        let parsed = parse_config_toml(toml, Path::new("config.toml")).unwrap();
        assert_eq!(parsed.backend, Some(BackendKind::Fs));
        assert_eq!(
            parsed.store.as_deref(),
            Some(r"C:\Users\dev\.textcas\store")
        );
        assert_eq!(parsed.scope.as_deref(), Some("team#1"));
        assert_eq!(parsed.inline_threshold, Some(1024));
        assert_eq!(parsed.color, Some(ColorChoice::Never));
    }

    #[test]
    fn upward_workspace_discovery_and_precedence() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("project");
        let nested = root.join("docs").join("sub");
        std::fs::create_dir_all(&nested).unwrap();

        let ws_dir = root.join(WORKSPACE_DIR_NAME);
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::write(
            ws_dir.join(CONFIG_FILE_NAME),
            format_config_toml(
                BackendKind::Sqlite,
                "store.db",
                "ws-scope",
                256,
                Strategy::Markdown,
            ),
        )
        .unwrap();

        let user_cfg = tmp.path().join("user-config.toml");
        std::fs::write(
            &user_cfg,
            format_config_toml(
                BackendKind::Fs,
                "user-store",
                "user-scope",
                128,
                Strategy::Paragraph,
            ),
        )
        .unwrap();

        // Workspace overrides user config and resolves relative store inside .textcas/
        let resolved = resolve_config_with_sources(
            &CliOverrides::default(),
            &ConfigFile::default(),
            &nested,
            Some(&user_cfg),
        )
        .unwrap();
        assert_eq!(resolved.backend, BackendKind::Sqlite);
        assert_eq!(
            PathBuf::from(&resolved.store),
            ws_dir.join("store.db")
        );
        assert_eq!(resolved.scope, "ws-scope");
        assert_eq!(resolved.inline_threshold, 256);

        // Env overrides workspace; CLI overrides env
        let env = ConfigFile {
            scope: Some("env-scope".into()),
            inline_threshold: Some(512),
            ..ConfigFile::default()
        };
        let cli = CliOverrides {
            scope: Some("cli-scope".into()),
            ..CliOverrides::default()
        };
        let resolved2 =
            resolve_config_with_sources(&cli, &env, &nested, Some(&user_cfg)).unwrap();
        assert_eq!(resolved2.scope, "cli-scope");
        assert_eq!(resolved2.inline_threshold, 512);
        assert_eq!(resolved2.backend, BackendKind::Sqlite);
    }

    #[test]
    fn postgres_uri_auto_detection_overrides_workspace_backend() {
        let tmp = TempDir::new().unwrap();
        let ws_dir = tmp.path().join(WORKSPACE_DIR_NAME);
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::write(
            ws_dir.join(CONFIG_FILE_NAME),
            format_config_toml(
                BackendKind::Sqlite,
                "store.db",
                "local",
                256,
                Strategy::Markdown,
            ),
        )
        .unwrap();

        let cli = CliOverrides {
            store: Some("postgres://user:pass@localhost:5432/textcas".into()),
            ..CliOverrides::default()
        };
        let resolved =
            resolve_config_with_sources(&cli, &ConfigFile::default(), tmp.path(), None).unwrap();
        assert_eq!(resolved.backend, BackendKind::Postgres);
        assert_eq!(
            resolved.store,
            "postgres://user:pass@localhost:5432/textcas"
        );
    }

    #[test]
    fn missing_workspace_returns_workspace_not_found() {
        let tmp = TempDir::new().unwrap();
        let err = resolve_config_with_sources(
            &CliOverrides::default(),
            &ConfigFile::default(),
            tmp.path(),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, CliError::WorkspaceNotFound { .. }));
        assert_eq!(err.exit_code(), crate::error::EXIT_CODE_NOT_FOUND);
    }

    #[test]
    fn workspace_scope_only_falls_back_to_user_config_store() {
        let tmp = TempDir::new().unwrap();
        let ws_dir = tmp.path().join(WORKSPACE_DIR_NAME);
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::write(ws_dir.join(CONFIG_FILE_NAME), "scope = \"ws-only-scope\"\n").unwrap();

        let user_cfg = tmp.path().join("global-config.toml");
        std::fs::write(
            &user_cfg,
            "backend = \"fs\"\nstore = \"global-fs-store\"\nscope = \"global-scope\"\n",
        )
        .unwrap();

        let resolved = resolve_config_with_sources(
            &CliOverrides::default(),
            &ConfigFile::default(),
            tmp.path(),
            Some(&user_cfg),
        )
        .unwrap();
        assert_eq!(resolved.scope, "ws-only-scope");
        assert_eq!(resolved.backend, BackendKind::Fs);
        assert_eq!(
            PathBuf::from(&resolved.store),
            tmp.path().join("global-fs-store")
        );
    }

    #[test]
    fn redact_store_display_hides_postgres_passwords() {
        assert_eq!(
            redact_store_display("postgres://alice:s3cr3t@db.example.com:5432/textcas"),
            "postgres://alice:***@db.example.com:5432/textcas"
        );
        assert_eq!(
            redact_store_display("postgresql://:onlypass@localhost/textcas?password=xyz&sslmode=require"),
            "postgresql://:***@localhost/textcas?password=***&sslmode=require"
        );
        assert_eq!(
            redact_store_display("postgres://alice@localhost:5432/textcas"),
            "postgres://alice@localhost:5432/textcas"
        );
        assert_eq!(
            redact_store_display("/tmp/.textcas/store.db"),
            "/tmp/.textcas/store.db"
        );
    }
}
