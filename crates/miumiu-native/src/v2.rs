//! NSH owns the callback and promise lifetimes. Decode, run and encode on the
//! I/O runtime, with all daemon paths, credentials and wire types in the client.
pub(super) mod watch;

use crate::{current_host, tokio_rt};
use miumiu_client::{Client, Error, Result};
use nsh_core::element::{JsError, Later};
use serde::{de::DeserializeOwned, Serialize};
use std::future::Future;
use uuid::Uuid;

pub(super) async fn client() -> Result<Client> {
    current_host().client_v2().await
}

pub(super) fn id(raw: &str) -> Result<Uuid> {
    Uuid::parse_str(raw).map_err(|_| Error::Protocol("expected a UUID"))
}

fn payload<T: DeserializeOwned>(raw: &str) -> Result<T> {
    serde_json::from_str(raw).map_err(|_| Error::Protocol("invalid command payload"))
}

fn rejection(error: Error) -> JsError {
    let js = JsError::Error(error.to_string());
    match error {
        Error::Http {
            status, revision, ..
        } => js.with("status", status).with("revision", revision),
        _ => js,
    }
}

pub(super) fn command<T: Serialize>(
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
    command(async move {
        let body = payload(&raw)?;
        call(client().await?, body).await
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
    command(async move {
        let key = id(&key)?;
        let body = payload(&raw)?;
        call(client().await?, key, body).await
    })
}
