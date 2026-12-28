//! NSH owns the callback and promise lifetimes. Decode, run and encode on the
//! I/O runtime, keeping TSX JSON outside the binary protocol.
pub(super) mod watch;

use crate::{current_host, tokio_rt};
use miumiu_client::rpc::{
    CorePhase, Input, InputPart, Reply as Result, RpcClient as Client, RpcError as Error,
};
use nsh_core::element::{JsError, Later};
use serde::{de::DeserializeOwned, Serialize};
use std::future::Future;
use uuid::Uuid;

pub(super) fn id(raw: &str) -> Result<Uuid> {
    Uuid::parse_str(raw).map_err(|_| Error::InvalidInput("expected a UUID".into()))
}

fn payload<T: DeserializeOwned>(raw: &str) -> Result<T> {
    serde_json::from_str(raw).map_err(|_| Error::InvalidInput("invalid command payload".into()))
}

pub(super) fn input(value: miumiu_client::Input) -> Result<Input> {
    use base64::Engine;
    use miumiu_client::InputPart as Part;
    let mut parts = Vec::with_capacity(value.parts.len());
    for part in value.parts {
        parts.push(match part {
            Part::Text { text } => InputPart::Text(text),
            Part::File { name, path } => InputPart::File { name, path },
            Part::Image { base64 } => InputPart::Image(
                base64::engine::general_purpose::STANDARD
                    .decode(base64)
                    .map_err(|_| Error::InvalidInput("invalid image data".into()))?,
            ),
        });
    }
    Ok(Input {
        receipt_id: value.receipt_id,
        parts,
        reply_to: value.reply_to,
        when_busy: value.when_busy,
        self_contained: value.self_contained,
    })
}

fn rejection(error: Error) -> JsError {
    let code = match &error {
        Error::NotFound(_) => "NotFound",
        Error::Denied(_) => "Denied",
        Error::Gone(_) => "Gone",
        Error::Conflict { .. } => "Conflict",
        Error::InvalidInput(_) => "InvalidInput",
        Error::Unavailable(_) => "Unavailable",
        Error::Internal(_) => "Internal",
    };
    let js = JsError::Error(error.to_string()).with("code", code.to_string());
    match error {
        Error::Conflict { revision, .. } => js.with("revision", revision),
        _ => js,
    }
}

pub(super) fn configure(raw: Option<String>) -> Later<String> {
    let pending = current_host().connection();
    json(async move {
        let connection = pending.await?;
        let response = match raw {
            Some(body) => connection.client.setup(&payload(&body)?).await?,
            None => connection.client.skip_setup().await?,
        };
        if !connection.current() {
            return Err(crate::host::stopping());
        }
        connection.configured(CorePhase::Ready);
        Ok(response)
    })
}

pub(super) fn command<T: Serialize, F: Future<Output = Result<T>> + Send>(
    work: impl FnOnce(Client) -> F + Send + 'static,
) -> Later<String> {
    let pending = current_host().connection();
    json(async move {
        let connection = pending.await?;
        let result = work(connection.client.clone()).await;
        if !connection.current() {
            return Err(crate::host::stopping());
        }
        result
    })
}

pub(super) fn json<T: Serialize>(
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Later<String> {
    let task = tokio_rt().spawn(async move {
        let response = work.await.map_err(rejection)?;
        serde_json::to_string(&response).map_err(|e| JsError::Error(e.to_string()))
    });
    Later::new(async move { task.await.map_err(|e| JsError::Error(e.to_string()))? })
}

pub(super) fn request<T, R, F>(
    raw: String,
    call: impl FnOnce(Client, T) -> F + Send + 'static,
) -> Later<String>
where
    T: DeserializeOwned + Send,
    R: Serialize,
    F: Future<Output = Result<R>> + Send,
{
    command(move |client| async move {
        let body = payload(&raw)?;
        call(client, body).await
    })
}

pub(super) fn request_by_id<T, R, F>(
    key: String,
    raw: String,
    call: impl FnOnce(Client, Uuid, T) -> F + Send + 'static,
) -> Later<String>
where
    T: DeserializeOwned + Send,
    R: Serialize,
    F: Future<Output = Result<R>> + Send,
{
    command(move |client| async move {
        let key = id(&key)?;
        let body = payload(&raw)?;
        call(client, key, body).await
    })
}
