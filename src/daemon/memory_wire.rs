//! Versioned, MiuMiu-owned HTTP protocol for local memory administration.
//!
//! Exact artifact/source bytes never pass through the generic JSON envelope;
//! they use the dedicated binary streaming routes.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::memory::system::{MemoryResponse, OperatorMemoryCommand};

pub use miumiu_contracts::daemon::{read_capability, MEMORY_OPERATOR_CAPABILITY_HEADER};

pub const MEMORY_OPERATOR_API_VERSION: &str = "miumiu.memory-operator.v1";
pub const MEMORY_API_VERSION_HEADER: &str = "x-miumiu-api-version";
pub const MEMORY_REQUEST_ID_HEADER: &str = "x-miumiu-request-id";
pub const MEMORY_OPERATION_ID_HEADER: &str = "x-miumiu-operation-id";
pub const MEMORY_COLLECTION_ID_HEADER: &str = "x-miumiu-collection-id";
pub const MEMORY_EXPECTED_REVISION_HEADER: &str = "x-miumiu-expected-revision";
pub const MEMORY_OBSERVED_AT_HEADER: &str = "x-miumiu-observed-at-ms";
pub const MEMORY_CONTENT_DIGEST_HEADER: &str = "x-miumiu-content-digest";
pub const MEMORY_SOURCE_SESSION_HEADER: &str = "x-miumiu-source-session";
pub const MEMORY_SOURCE_RUN_HEADER: &str = "x-miumiu-source-run";
pub const MEMORY_SOURCE_STATE_REVISION_HEADER: &str = "x-miumiu-source-state-revision";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryOperatorRequestV1 {
    pub api_version: String,
    pub request_id: String,
    pub command: OperatorMemoryCommand,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryOperatorResponseV1 {
    pub api_version: String,
    pub request_id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<MemoryResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn ensure_json_command(command: &OperatorMemoryCommand) -> anyhow::Result<()> {
    anyhow::ensure!(
        !matches!(
            command,
            OperatorMemoryCommand::ImportArtifactSnapshot { .. }
                | OperatorMemoryCommand::MaterializeArtifactSnapshot { .. }
                | OperatorMemoryCommand::ResolveEvidenceSource { .. }
        ),
        "exact memory bytes require the dedicated streaming API"
    );
    Ok(())
}

fn ensure_json_response(response: &MemoryResponse) -> anyhow::Result<()> {
    anyhow::ensure!(
        !matches!(
            response,
            MemoryResponse::ArtifactSnapshotMaterialized { .. }
                | MemoryResponse::EvidenceSourceResolved { .. }
        ),
        "exact memory bytes require the dedicated streaming API"
    );
    Ok(())
}

impl MemoryOperatorRequestV1 {
    pub fn from_application(command: &OperatorMemoryCommand) -> anyhow::Result<Self> {
        ensure_json_command(command)?;
        Ok(Self {
            api_version: MEMORY_OPERATOR_API_VERSION.to_string(),
            request_id: uuid::Uuid::new_v4().to_string(),
            command: command.clone(),
        })
    }

    pub fn into_application(self) -> anyhow::Result<(String, OperatorMemoryCommand)> {
        validate_envelope(&self.api_version, &self.request_id)?;
        ensure_json_command(&self.command)?;
        Ok((self.request_id, self.command))
    }
}

impl MemoryOperatorResponseV1 {
    pub fn success(request_id: String, response: &MemoryResponse) -> anyhow::Result<Self> {
        validate_request_id(&request_id)?;
        ensure_json_response(response)?;
        Ok(Self {
            api_version: MEMORY_OPERATOR_API_VERSION.to_string(),
            request_id,
            ok: true,
            result: Some(response.clone()),
            error: None,
        })
    }

    pub fn failure(request_id: String, error: String) -> Self {
        Self {
            api_version: MEMORY_OPERATOR_API_VERSION.to_string(),
            request_id,
            ok: false,
            result: None,
            error: Some(error),
        }
    }

    pub fn into_application(self) -> anyhow::Result<MemoryResponse> {
        validate_envelope(&self.api_version, &self.request_id)?;
        if !self.ok {
            anyhow::bail!(
                "memory operator request failed: {}",
                self.error
                    .unwrap_or_else(|| "unknown daemon error".to_string())
            );
        }
        anyhow::ensure!(
            self.error.is_none(),
            "successful response contained an error"
        );
        let result = self
            .result
            .ok_or_else(|| anyhow::anyhow!("successful response is missing result"))?;
        ensure_json_response(&result)?;
        Ok(result)
    }
}

pub fn load_or_create_capability(path: &Path) -> anyhow::Result<String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| anyhow::anyhow!("memory operator capability path has no parent"))?;
    std::fs::create_dir_all(parent).with_context(|| {
        format!(
            "cannot create memory operator capability directory `{}`",
            parent.display()
        )
    })?;

    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("memory operator capability path has no file name"))?
        .to_string_lossy();
    let staging = parent.join(format!(
        ".{file_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let capability = format!(
        "{}.{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let mut staged = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&staging)
        .with_context(|| format!("cannot stage capability beside `{}`", path.display()))?;
    staged.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    staged.write_all(capability.as_bytes())?;
    staged.write_all(b"\n")?;
    staged.sync_all()?;
    drop(staged);

    match std::fs::hard_link(&staging, path) {
        Ok(()) => {
            std::fs::remove_file(&staging)?;
            std::fs::File::open(parent)?.sync_all()?;
            Ok(capability)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(&staging)?;
            read_capability(path)
        }
        Err(error) => {
            let _ = std::fs::remove_file(&staging);
            Err(error).with_context(|| {
                format!(
                    "cannot install memory operator capability `{}`",
                    path.display()
                )
            })
        }
    }
}

pub fn capability_matches(expected: &str, presented: &str) -> bool {
    blake3::hash(expected.as_bytes()) == blake3::hash(presented.as_bytes())
}

pub fn digest_hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn validate_envelope(api_version: &str, request_id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        api_version == MEMORY_OPERATOR_API_VERSION,
        "unsupported memory operator API version"
    );
    validate_request_id(request_id)
}

pub fn validate_request_id(request_id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !request_id.is_empty()
            && request_id.len() <= 128
            && request_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')),
        "invalid memory operator request id"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::system::UserClaimDomain;
    use mmdb::native_memory::{ArtifactCollectionId, EvidenceId, OperationId, RecordRef};

    #[test]
    fn capability_is_stable_private_and_rejects_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("memory-operator.capability");
        assert!(read_capability(&path).is_err());
        assert!(!path.exists(), "a read-only client must not mint authority");
        let first = load_or_create_capability(&path).unwrap();
        let second = load_or_create_capability(&path).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let symlink = temp.path().join("symlink.capability");
        std::os::unix::fs::symlink(&path, &symlink).unwrap();
        assert!(read_capability(&symlink).is_err());
    }

    #[test]
    fn versioned_request_and_response_round_trip() {
        let operation_id = OperationId::new();
        let request =
            MemoryOperatorRequestV1::from_application(&OperatorMemoryCommand::RememberUserClaim {
                operation_id,
                domain: UserClaimDomain::Preference,
                evidence_text: "I prefer oolong".to_string(),
                proposition: "The owner prefers oolong".to_string(),
                observed_at_ms: 1_700_000_000_000,
            })
            .unwrap();
        let json = serde_json::to_vec(&request).unwrap();
        let round_tripped: MemoryOperatorRequestV1 = serde_json::from_slice(&json).unwrap();
        let (_, decoded) = round_tripped.into_application().unwrap();
        assert!(matches!(
            decoded,
            OperatorMemoryCommand::RememberUserClaim { operation_id: id, .. } if id == operation_id
        ));

        let evidence_id = EvidenceId::new();
        let wire = MemoryOperatorResponseV1::success(
            "request-1".to_string(),
            &MemoryResponse::Retraction {
                record: RecordRef::Evidence(evidence_id),
                revision: 2,
            },
        )
        .unwrap();
        let json = serde_json::to_vec(&wire).unwrap();
        let round_tripped: MemoryOperatorResponseV1 = serde_json::from_slice(&json).unwrap();
        assert!(matches!(
            round_tripped.into_application().unwrap(),
            MemoryResponse::Retraction {
                record: RecordRef::Evidence(id),
                revision: 2
            } if id == evidence_id
        ));
    }

    #[test]
    fn bulk_bytes_are_rejected_by_the_generic_json_protocol() {
        let Err(error) = MemoryOperatorRequestV1::from_application(
            &OperatorMemoryCommand::ImportArtifactSnapshot {
                operation_id: OperationId::new(),
                collection_id: ArtifactCollectionId::new(),
                expected_collection_revision: 1,
                observed_at_ms: 1,
                media_type: "application/octet-stream".to_string(),
                bytes: vec![1, 2, 3],
            },
        ) else {
            panic!("bulk import command must require dedicated streaming API");
        };
        assert!(error.to_string().contains("dedicated streaming API"));

        let Err(error) = MemoryOperatorResponseV1::success(
            "request-2".to_string(),
            &MemoryResponse::EvidenceSourceResolved {
                pin: crate::memory::sources::CanonicalRuntimeSourcePin {
                    session_id: "session-1".to_string(),
                    run_id: "run-1".to_string(),
                    observed_state_revision: 1,
                    source: crate::memory::sources::CanonicalRuntimeSourceKind::ToolCall {
                        tool_call_id: "tool-1".to_string(),
                    },
                    content_digest: [0; 32],
                    byte_len: 3,
                },
                bytes: vec![4, 5, 6],
            },
        ) else {
            panic!("resolved source response must require dedicated streaming API");
        };
        assert!(error.to_string().contains("dedicated streaming API"));
    }
}
