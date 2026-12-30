use std::path::PathBuf;

use textcas_core::CoreError;
use textcas_store::StoreError;

pub const EXIT_CODE_FAILURE: u8 = 1;
pub const EXIT_CODE_USAGE: u8 = 2;
pub const EXIT_CODE_VERSION_CONFLICT: u8 = 3;
pub const EXIT_CODE_NOT_FOUND: u8 = 4;
pub const EXIT_CODE_INTEGRITY: u8 = 5;

#[derive(Debug)]
pub enum CliError {
    Store(StoreError),
    WorkspaceNotFound {
        searched_from: PathBuf,
    },
    Config(String),
    InvalidArguments(String),
    #[cfg_attr(feature = "postgres", allow(dead_code))]
    FeatureDisabled(String),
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
            CliError::WorkspaceNotFound { searched_from } => write!(
                f,
                "no TextCAS workspace found (searched upward from '{}'); run 'textcas init' or pass '--store' / 'TEXTCAS_STORE'",
                searched_from.display()
            ),
            CliError::Config(m) => f.write_str(m),
            CliError::InvalidArguments(m) => f.write_str(m),
            CliError::FeatureDisabled(m) => f.write_str(m),
            CliError::Message(m) => f.write_str(m),
        }
    }
}

pub fn is_integrity_error(err: &CoreError) -> bool {
    matches!(
        err,
        CoreError::MissingChunk { .. }
            | CoreError::HashMismatch { .. }
            | CoreError::SizeMismatch { .. }
            | CoreError::InvalidUtf8 { .. }
            | CoreError::TotalBytesMismatch { .. }
            | CoreError::ContentHashMismatch { .. }
            | CoreError::ManifestIdentityMismatch { .. }
            | CoreError::UnsupportedSchema(_)
            | CoreError::InvalidTree(_)
            | CoreError::UnsupportedEntryType(_)
            | CoreError::InvalidVersion(_)
            | CoreError::InvalidParentVersion { .. }
            | CoreError::InvalidRestoredFrom { .. }
            | CoreError::InvalidHash(_)
    )
}

impl CliError {
    pub fn exit_code(&self) -> u8 {
        match self {
            CliError::InvalidArguments(_) | CliError::Store(StoreError::InvalidArgument(_)) => {
                EXIT_CODE_USAGE
            }
            CliError::Store(StoreError::VersionConflict { .. }) => EXIT_CODE_VERSION_CONFLICT,
            CliError::Store(StoreError::DocumentNotFound { .. })
            | CliError::Store(StoreError::VersionNotFound { .. })
            | CliError::WorkspaceNotFound { .. } => EXIT_CODE_NOT_FOUND,
            CliError::Store(StoreError::Integrity(_) | StoreError::InvalidCompression) => {
                EXIT_CODE_INTEGRITY
            }
            CliError::Store(StoreError::Core(core_err)) if is_integrity_error(core_err) => {
                EXIT_CODE_INTEGRITY
            }
            _ => EXIT_CODE_FAILURE,
        }
    }

    pub fn to_json_payload(&self) -> serde_json::Value {
        let msg = self.to_string();
        let code = self.exit_code();
        match self {
            CliError::Store(StoreError::VersionConflict {
                scope_id,
                doc_id,
                expected,
                actual,
            }) => serde_json::json!({
                "error": "version_conflict",
                "code": code,
                "scope_id": scope_id,
                "doc_id": doc_id,
                "expected": expected,
                "actual": actual,
                "message": msg,
            }),
            CliError::Store(StoreError::DocumentNotFound { scope_id, doc_id }) => {
                serde_json::json!({
                    "error": "not_found",
                    "resource": "document",
                    "code": code,
                    "scope_id": scope_id,
                    "doc_id": doc_id,
                    "message": msg,
                })
            }
            CliError::Store(StoreError::VersionNotFound {
                scope_id,
                doc_id,
                version,
            }) => serde_json::json!({
                "error": "not_found",
                "resource": "version",
                "code": code,
                "scope_id": scope_id,
                "doc_id": doc_id,
                "version": version,
                "message": msg,
            }),
            CliError::WorkspaceNotFound { searched_from } => serde_json::json!({
                "error": "workspace_not_found",
                "resource": "workspace",
                "code": code,
                "searched_from": searched_from.to_string_lossy(),
                "message": msg,
            }),
            CliError::Store(StoreError::Integrity(_) | StoreError::InvalidCompression) => {
                serde_json::json!({
                    "error": "integrity_error",
                    "code": code,
                    "message": msg,
                })
            }
            CliError::Store(StoreError::Core(core_err)) if is_integrity_error(core_err) => {
                serde_json::json!({
                    "error": "integrity_error",
                    "code": code,
                    "message": msg,
                })
            }
            CliError::InvalidArguments(_) | CliError::Store(StoreError::InvalidArgument(_)) => {
                serde_json::json!({
                    "error": "invalid_arguments",
                    "code": code,
                    "message": msg,
                })
            }
            CliError::Config(_) => serde_json::json!({
                "error": "config_error",
                "code": code,
                "message": msg,
            }),
            CliError::FeatureDisabled(_) | CliError::Store(StoreError::CompressionUnavailable) => {
                serde_json::json!({
                    "error": "feature_disabled",
                    "code": code,
                    "message": msg,
                })
            }
            _ => serde_json::json!({
                "error": "error",
                "code": code,
                "message": msg,
            }),
        }
    }
}
