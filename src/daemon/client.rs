use crate::agent::types::AgentEvent;
use crate::daemon::memory_wire::{
    digest_hex, MemoryOperatorRequestV1, MemoryOperatorResponseV1, MEMORY_API_VERSION_HEADER,
    MEMORY_COLLECTION_ID_HEADER, MEMORY_CONTENT_DIGEST_HEADER, MEMORY_EXPECTED_REVISION_HEADER,
    MEMORY_OBSERVED_AT_HEADER, MEMORY_OPERATION_ID_HEADER, MEMORY_OPERATOR_API_VERSION,
    MEMORY_OPERATOR_CAPABILITY_HEADER, MEMORY_REQUEST_ID_HEADER, MEMORY_SOURCE_RUN_HEADER,
    MEMORY_SOURCE_SESSION_HEADER, MEMORY_SOURCE_STATE_REVISION_HEADER,
};
use crate::memory::system::{MemoryResponse, OperatorMemoryCommand};
#[cfg(test)]
use crate::tools::types::ToolEffectContract;
use crate::tools::types::ToolOutcome;
use anyhow::Context;
use futures::StreamExt;
use mmdb::native_memory::{
    ArtifactCollectionId, ArtifactSnapshotId, EvidenceId, OperationId, RecordRef,
    MAX_ARTIFACT_SNAPSHOT_BYTES, MAX_EVIDENCE_TEXT_BYTES,
};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

const MAX_OPERATOR_RESPONSE_BYTES: usize = 12 * 1024 * 1024;
const MAX_DAEMON_ERROR_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDownloadReceipt {
    pub byte_len: u64,
    pub content_digest: String,
    pub media_type: String,
    pub source_session_id: Option<String>,
    pub source_run_id: Option<String>,
    pub source_state_revision: Option<u64>,
}

pub async fn parse_sse(body: &[u8]) -> anyhow::Result<Vec<AgentEvent>> {
    let text = String::from_utf8_lossy(body);
    let mut events = Vec::new();
    let mut current_event_type = String::new();
    let mut current_data = String::new();

    for line in text.lines() {
        match line {
            _ if line.is_empty() && !current_data.is_empty() => {
                let event = parse_agent_event(&current_event_type, &current_data);
                events.push(event);
                current_event_type.clear();
                current_data.clear();
            }
            _ => match (line.strip_prefix("event: "), line.strip_prefix("data: ")) {
                (Some(event_type), _) => {
                    current_event_type = event_type.trim().to_string();
                }
                (_, Some(data)) => {
                    current_data = data.trim().to_string();
                }
                _ => {}
            },
        }
    }

    Ok(events)
}

fn parse_agent_event(event_type: &str, data: &str) -> AgentEvent {
    match event_type {
        "text_delta" => AgentEvent::TextDelta {
            delta: data.to_string(),
        },
        "reasoning" => AgentEvent::Reasoning {
            delta: data.to_string(),
        },
        "tool_start" => {
            let parsed: serde_json::Value = serde_json::from_str(data).unwrap_or_default();
            AgentEvent::ToolStart {
                tool_name: parsed["tool_name"].as_str().unwrap_or("").to_string(),
                tool_call_id: parsed["tool_call_id"].as_str().unwrap_or("").to_string(),
                arguments: parsed["arguments"].clone(),
                effect_contract: serde_json::from_value(parsed["effect_contract"].clone())
                    .unwrap_or_default(),
                memory_exposure: crate::tools::types::MemoryExposureContract::none(),
            }
        }
        "tool_end" => {
            let parsed: serde_json::Value = serde_json::from_str(data).unwrap_or_default();
            let outcome = serde_json::from_value(parsed["outcome"].clone()).unwrap_or_else(|_| {
                if parsed["success"].as_bool() == Some(true) {
                    ToolOutcome::Succeeded
                } else {
                    ToolOutcome::EffectUnknown
                }
            });
            AgentEvent::ToolEnd {
                tool_name: parsed["tool_name"].as_str().unwrap_or("").to_string(),
                tool_call_id: parsed["tool_call_id"].as_str().unwrap_or("").to_string(),
                result: parsed["result"].as_str().unwrap_or("").to_string(),
                success: outcome.is_success(),
                outcome,
                error: parsed["error"].as_str().map(|s| s.to_string()),
            }
        }
        "done" => AgentEvent::Done {
            stop_reason: crate::llm::types::StopReason::from_anthropic(data),
            usage: Default::default(),
        },
        "error" => AgentEvent::Error {
            message: data.to_string(),
        },
        _ => AgentEvent::TextDelta {
            delta: data.to_string(),
        },
    }
}

pub async fn poll_health(port: u16, timeout_ms: u64) -> bool {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/health");
    match tokio::time::timeout(
        std::time::Duration::from_millis(timeout_ms),
        client.get(&url).send(),
    )
    .await
    {
        Ok(Ok(resp)) => resp.status().is_success(),
        _ => false,
    }
}

pub async fn post_new_session(port: u16) -> anyhow::Result<String> {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/chat/new");
    let resp = client.post(&url).send().await?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await?;
    if !status.is_success() {
        anyhow::bail!("failed to create session: {body}");
    }
    body["sessionId"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow::anyhow!("session response missing sessionId"))
}

pub async fn post_chat_turn(
    port: u16,
    session_id: &str,
    message: &str,
) -> anyhow::Result<reqwest::Response> {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/chat");
    let resp = client
        .post(&url)
        .json(&serde_json::json!({ "sessionId": session_id, "message": message }))
        .send()
        .await?;
    Ok(resp)
}

pub async fn post_memory_operator(
    port: u16,
    auth_token: Option<&str>,
    memory_operator_capability: &str,
    command: &OperatorMemoryCommand,
) -> anyhow::Result<MemoryResponse> {
    let wire = MemoryOperatorRequestV1::from_application(command)?;
    let request_id = wire.request_id.clone();
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/memory/operator");
    let request = authenticated(
        client.post(&url).json(&wire),
        auth_token,
        memory_operator_capability,
    );
    let response = request.send().await?;
    let status = response.status();
    let response: MemoryOperatorResponseV1 =
        collect_json_response(response, MAX_OPERATOR_RESPONSE_BYTES).await?;
    anyhow::ensure!(
        response.request_id == request_id,
        "memory operator response request id mismatch"
    );
    if !status.is_success() && response.ok {
        anyhow::bail!("daemon returned HTTP {status} with a successful response body");
    }
    response.into_application()
}

#[allow(clippy::too_many_arguments)]
pub async fn post_artifact_snapshot(
    port: u16,
    auth_token: Option<&str>,
    memory_operator_capability: &str,
    operation_id: OperationId,
    collection_id: ArtifactCollectionId,
    expected_collection_revision: u64,
    observed_at_ms: i64,
    media_type: &str,
    file_path: &Path,
) -> anyhow::Result<MemoryResponse> {
    let file =
        open_bounded_regular_file(file_path, MAX_ARTIFACT_SNAPSHOT_BYTES, "artifact snapshot")?;
    let byte_len = file.metadata()?.len();
    let file = tokio::fs::File::from_std(file);
    let request_id = uuid::Uuid::new_v4().to_string();
    let url = format!("http://127.0.0.1:{port}/memory/artifacts/snapshots");
    let request = reqwest::Client::new()
        .post(url)
        .header(MEMORY_API_VERSION_HEADER, MEMORY_OPERATOR_API_VERSION)
        .header(MEMORY_REQUEST_ID_HEADER, &request_id)
        .header(MEMORY_OPERATION_ID_HEADER, operation_id.to_string())
        .header(
            MEMORY_COLLECTION_ID_HEADER,
            crate::runtime::memory_record::record_ref_label(RecordRef::ArtifactCollection(
                collection_id,
            )),
        )
        .header(
            MEMORY_EXPECTED_REVISION_HEADER,
            expected_collection_revision.to_string(),
        )
        .header(MEMORY_OBSERVED_AT_HEADER, observed_at_ms.to_string())
        .header(reqwest::header::CONTENT_TYPE, media_type)
        .header(reqwest::header::CONTENT_LENGTH, byte_len)
        .body(reqwest::Body::wrap_stream(ReaderStream::new(file)));
    let response = authenticated(request, auth_token, memory_operator_capability)
        .send()
        .await?;
    let status = response.status();
    let response: MemoryOperatorResponseV1 =
        collect_json_response(response, MAX_OPERATOR_RESPONSE_BYTES).await?;
    anyhow::ensure!(
        response.request_id == request_id,
        "artifact import response request id mismatch"
    );
    if !status.is_success() && response.ok {
        anyhow::bail!("daemon returned HTTP {status} with a successful response body");
    }
    response.into_application()
}

pub async fn download_artifact_snapshot(
    port: u16,
    auth_token: Option<&str>,
    memory_operator_capability: &str,
    snapshot_id: ArtifactSnapshotId,
    output: &Path,
) -> anyhow::Result<MemoryDownloadReceipt> {
    let url = format!("http://127.0.0.1:{port}/memory/artifacts/snapshots/{snapshot_id}/content");
    let response = authenticated(
        reqwest::Client::new().get(url),
        auth_token,
        memory_operator_capability,
    )
    .send()
    .await?;
    stream_verified_download(response, output, MAX_ARTIFACT_SNAPSHOT_BYTES).await
}

pub async fn download_evidence_source(
    port: u16,
    auth_token: Option<&str>,
    memory_operator_capability: &str,
    evidence_id: EvidenceId,
    output: &Path,
) -> anyhow::Result<MemoryDownloadReceipt> {
    let url = format!("http://127.0.0.1:{port}/memory/evidence/{evidence_id}/source");
    let response = authenticated(
        reqwest::Client::new().get(url),
        auth_token,
        memory_operator_capability,
    )
    .send()
    .await?;
    stream_verified_download(response, output, MAX_EVIDENCE_TEXT_BYTES).await
}

fn authenticated(
    mut request: reqwest::RequestBuilder,
    auth_token: Option<&str>,
    memory_operator_capability: &str,
) -> reqwest::RequestBuilder {
    request = request.header(
        MEMORY_OPERATOR_CAPABILITY_HEADER,
        memory_operator_capability,
    );
    if let Some(token) = auth_token {
        request = request.bearer_auth(token);
    }
    request
}

async fn collect_json_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<T> {
    let bytes = collect_response_bytes(response, max_bytes).await?;
    serde_json::from_slice(&bytes).context("daemon returned invalid versioned memory JSON")
}

async fn collect_response_bytes(
    response: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        anyhow::bail!("daemon response exceeds {max_bytes} bytes");
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        anyhow::ensure!(
            bytes.len().saturating_add(chunk.len()) <= max_bytes,
            "daemon response exceeds {max_bytes} bytes"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn stream_verified_download(
    response: reqwest::Response,
    output: &Path,
    max_bytes: usize,
) -> anyhow::Result<MemoryDownloadReceipt> {
    let status = response.status();
    if !status.is_success() {
        let error = String::from_utf8_lossy(
            &collect_response_bytes(response, MAX_DAEMON_ERROR_BYTES).await?,
        )
        .into_owned();
        anyhow::bail!("memory download failed with HTTP {status}: {error}");
    }
    let headers = response.headers();
    anyhow::ensure!(
        header_value(headers, MEMORY_API_VERSION_HEADER)? == MEMORY_OPERATOR_API_VERSION,
        "unsupported memory download API version"
    );
    let byte_len = header_value(headers, reqwest::header::CONTENT_LENGTH.as_str())?
        .parse::<u64>()
        .context("invalid memory download content length")?;
    anyhow::ensure!(
        byte_len > 0 && byte_len <= max_bytes as u64,
        "memory download length exceeds its route limit"
    );
    let expected_digest = header_value(headers, MEMORY_CONTENT_DIGEST_HEADER)?.to_string();
    anyhow::ensure!(
        expected_digest.len() == 64 && expected_digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid memory download digest"
    );
    let media_type = header_value(headers, reqwest::header::CONTENT_TYPE.as_str())?.to_string();
    let source_session_id = optional_header(headers, MEMORY_SOURCE_SESSION_HEADER)?;
    let source_run_id = optional_header(headers, MEMORY_SOURCE_RUN_HEADER)?;
    let source_state_revision = optional_header(headers, MEMORY_SOURCE_STATE_REVISION_HEADER)?
        .map(|value| value.parse::<u64>())
        .transpose()
        .context("invalid canonical source state revision")?;

    let (staging, file) = create_secure_staging_file(output)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut hasher = blake3::Hasher::new();
    let mut observed = 0_u64;
    let mut stream = response.bytes_stream();
    let transfer = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            observed = observed
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| anyhow::anyhow!("memory download length overflow"))?;
            anyhow::ensure!(
                observed <= byte_len && observed <= max_bytes as u64,
                "memory download exceeded its declared length"
            );
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        anyhow::ensure!(observed == byte_len, "memory download was truncated");
        anyhow::ensure!(
            digest_hex(hasher.finalize().as_bytes()) == expected_digest.to_ascii_lowercase(),
            "memory download digest mismatch"
        );
        file.sync_all().await?;
        anyhow::Ok(())
    }
    .await;
    drop(file);
    if let Err(error) = transfer {
        let _ = std::fs::remove_file(&staging);
        return Err(error);
    }
    install_staging_file(&staging, output)?;
    Ok(MemoryDownloadReceipt {
        byte_len,
        content_digest: expected_digest,
        media_type,
        source_session_id,
        source_run_id,
        source_state_revision,
    })
}

fn open_bounded_regular_file(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> anyhow::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("cannot open {label} file `{}`", path.display()))?;
    let metadata = file.metadata()?;
    anyhow::ensure!(metadata.is_file(), "{label} path is not a regular file");
    anyhow::ensure!(
        metadata.len() > 0 && metadata.len() <= max_bytes as u64,
        "{label} file has an invalid length"
    );
    Ok(file)
}

fn create_secure_staging_file(
    output: &Path,
) -> anyhow::Result<(std::path::PathBuf, std::fs::File)> {
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = output
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("export path must name a file"))?;
    let staging = parent.join(format!(
        ".{}.miumiu-{}.tmp",
        file_name.to_string_lossy(),
        ulid::Ulid::new()
    ));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&staging)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok((staging, file))
}

fn install_staging_file(staging: &Path, output: &Path) -> anyhow::Result<()> {
    if let Err(error) = std::fs::hard_link(staging, output) {
        let _ = std::fs::remove_file(staging);
        return Err(error)
            .with_context(|| format!("refusing to overwrite export path `{}`", output.display()));
    }
    std::fs::remove_file(staging)?;
    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn header_value<'a>(
    headers: &'a reqwest::header::HeaderMap,
    name: &str,
) -> anyhow::Result<&'a str> {
    headers
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("memory download is missing header `{name}`"))?
        .to_str()
        .with_context(|| format!("memory download header `{name}` is invalid"))
}

fn optional_header(
    headers: &reqwest::header::HeaderMap,
    name: &str,
) -> anyhow::Result<Option<String>> {
    headers
        .get(name)
        .map(|value| {
            value
                .to_str()
                .map(str::to_owned)
                .with_context(|| format!("memory download header `{name}` is invalid"))
        })
        .transpose()
}

pub async fn post_context_read(
    port: u16,
    auth_token: Option<&str>,
    capability: &str,
    command: &crate::runtime::context::ContextReadRequest,
) -> anyhow::Result<serde_json::Value> {
    let request = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/context/read"))
        .json(command);
    let response = authenticated(request, auth_token, capability)
        .send()
        .await?;
    let status = response.status();
    let value: serde_json::Value = collect_json_response(response, 8 * 1024 * 1024).await?;
    anyhow::ensure!(
        status.is_success() && value.get("ok").and_then(serde_json::Value::as_bool) == Some(true),
        "context read failed: HTTP {status}"
    );
    value
        .get("value")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("context response has no value"))
}

pub async fn post_graph_constraints(
    port: u16,
    auth_token: Option<&str>,
    capability: &str,
    run_id: &str,
    expected_revision: u64,
    constraints: &[String],
) -> anyhow::Result<crate::runtime::graph::model::GraphRun> {
    let mut url = reqwest::Url::parse(&format!("http://127.0.0.1:{port}/graph/runs/"))?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid local graph URL"))?
        .pop_if_empty()
        .push(run_id)
        .push("constraints");
    let request = reqwest::Client::new()
        .post(url)
        .json(&serde_json::json!({"expectedRevision":expected_revision,"constraints":constraints}));
    let response = authenticated(request, auth_token, capability)
        .send()
        .await?;
    let status = response.status();
    let value: serde_json::Value = collect_json_response(response, 8 * 1024 * 1024).await?;
    anyhow::ensure!(
        status.is_success() && value.get("ok").and_then(serde_json::Value::as_bool) == Some(true),
        "constraint update failed: HTTP {status}"
    );
    Ok(serde_json::from_value(
        value
            .get("run")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("constraint response has no run"))?,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_sse_round_trip_preserves_contract_and_treats_outcome_as_truth() {
        let start = parse_agent_event(
            "tool_start",
            r#"{"tool_name":"write","tool_call_id":"call-1","arguments":{},"effect_contract":{"effectClass":"idempotentWrite","supportsIdempotencyKey":true,"supportsReconciliation":false,"supportsCompensation":false}}"#,
        );
        assert!(matches!(
            start,
            AgentEvent::ToolStart {
                effect_contract,
                ..
            } if effect_contract
                == ToolEffectContract::idempotent_write().with_idempotency_key_support()
        ));

        let end = parse_agent_event(
            "tool_end",
            r#"{"tool_name":"write","tool_call_id":"call-1","result":"failed","success":true,"outcome":"effectUnknown","error":"timeout"}"#,
        );
        assert!(matches!(
            end,
            AgentEvent::ToolEnd {
                success: false,
                outcome: ToolOutcome::EffectUnknown,
                ..
            }
        ));
    }
}
