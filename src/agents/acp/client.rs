//! MiuMiu's ACP endpoint. Callbacks enqueue synchronously in wire order, so
//! an approval always sees the tool updates that preceded it.
use super::calls::{self, Responder};
use crate::kernel::ports::Verdict;
use acp_core::{
    acp::{self, schema::ProtocolVersion, Agent, Client, ConnectTo},
    acp_v2::{ConnectionTo, InitializeOutcome},
    schema as v2,
};
use anyhow::{bail, Context, Result};
use std::{future::Future, time::Duration};
mod inbox;
pub(super) use inbox::{Inbox, LostUpdate};

const SETUP_LIMIT: Duration = Duration::from_secs(30);
pub(super) type Connection = ConnectionTo<Agent>;

pub(super) enum Inbound {
    Update(v2::UpdateSessionNotification),
    Permission(v2::RequestPermissionRequest, Responder),
}

impl Inbound {
    pub fn before_prompt(self) -> Option<v2::UpdateSessionNotification> {
        match self {
            Self::Update(update) => Some(update),
            Self::Permission(request, responder) => {
                calls::answer(responder, &request.options, Verdict::Cancel);
                None
            }
        }
    }
}

pub(super) async fn connect<T, F: Future<Output = Result<T>> + Send>(
    agent: impl ConnectTo<Client>,
    run: impl FnOnce(Connection, Inbox) -> F + Send,
) -> Result<T> {
    let (send, inbox) = inbox::channel();
    let updates = send.clone();
    let (client_end, agent_end) = acp::Channel::duplex();
    let client = Client
        .v2()
        .name("miumiu")
        .on_receive_notification(
            async move |update: v2::UpdateSessionNotification, _: Connection| {
                updates.send(Inbound::Update(update));
                Ok(())
            },
            acp::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: v2::RequestPermissionRequest,
                        responder: Responder,
                        _: Connection| {
                send.send(Inbound::Permission(request, responder));
                Ok(())
            },
            acp::on_receive_request!(),
        )
        .connect_with(client_end, async move |cx: Connection| {
            Ok(run(cx, inbox).await)
        });
    // Closing the client drops its channel. The peer must finish shutdown
    // even if the caller drops this future midway through a turn.
    let peer = tokio::spawn(agent.connect_to(agent_end));
    let result = client.await;
    let closed = peer.await.context("ACP agent task failed");
    let outcome = result.context("ACP connection failed")??;
    match closed {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "ACP agent shutdown failed after turn completed")
        }
        Err(error) => tracing::warn!(error = %error, "ACP agent task failed after turn completed"),
    }
    Ok(outcome)
}

pub(super) async fn initialize(cx: &Connection, inbox: &mut Inbox) -> Result<String> {
    let init = v2::InitializeRequest::new(
        ProtocolVersion::V2,
        v2::Implementation::new("miumiu", env!("CARGO_PKG_VERSION")),
    )
    .capabilities(v2::ClientCapabilities::default());
    match opening(inbox, "initialize", cx.send_initialize(init).block_task()).await?? {
        InitializeOutcome::Initialized(response) => {
            Ok(format!("{} {}", response.info.name, response.info.version))
        }
        _ => bail!("the agent did not negotiate ACP v2"),
    }
}

/// A backend may replay history or wait for a permission before it answers.
/// Neither belongs to the new turn.
pub(super) async fn opening<T>(
    inbox: &mut Inbox,
    what: &str,
    request: impl Future<Output = acp::Result<T>>,
) -> Result<acp::Result<T>> {
    let reply = timed(what, request);
    tokio::pin!(reply);
    loop {
        tokio::select! {
            result = &mut reply => {
                while let Some(frame) = inbox.try_recv()? { frame.before_prompt(); }
                return result;
            }
            frame = inbox.recv() => { frame?.before_prompt(); }
        }
    }
}

pub(super) async fn timed<T>(
    what: &str,
    request: impl Future<Output = acp::Result<T>>,
) -> Result<acp::Result<T>> {
    tokio::time::timeout(SETUP_LIMIT, request)
        .await
        .with_context(|| {
            format!(
                "the agent did not answer {what} within {} s",
                SETUP_LIMIT.as_secs()
            )
        })
}
