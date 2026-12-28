//! rmcp logs both raw content types during decoding and Debug error contexts
//! in its worker. Keep HTTP diagnostics local and expose only fixed failures.
use crate::mcp::client::BoundedMcpHttpClient;
use futures::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use rmcp::model::ClientJsonRpcMessage;
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
    StreamableHttpResponseLimits,
};
use std::{collections::HashMap, sync::Arc};
use tracing::instrument::WithSubscriber;

#[derive(Clone)]
pub(super) struct PrivateHttp(pub(super) BoundedMcpHttpClient);

type Headers = HashMap<HeaderName, HeaderValue>;
type Error = StreamableHttpError<reqwest::Error>;
type Events = BoxStream<'static, Result<sse_stream::Sse, SseError>>;

fn sanitize(error: Error) -> Error {
    match error {
        // Preserve the worker's capability and session control signals.
        Error::ServerDoesNotSupportSse
        | Error::ServerDoesNotSupportDeleteSession
        | Error::SessionExpired => error,
        _ => Error::UnexpectedServerResponse("ontology HTTP request failed".into()),
    }
}

impl StreamableHttpClient for PrivateHttp {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: Headers,
    ) -> Result<StreamableHttpPostResponse, Error> {
        self.post_message_with_response_limits(
            uri,
            message,
            session,
            auth,
            headers,
            Default::default(),
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: Headers,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, Error> {
        let mut limits = StreamableHttpResponseLimits::default();
        limits.max_sse_event_size = max_sse_event_size;
        self.post_message_with_response_limits(uri, message, session, auth, headers, limits)
            .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: Headers,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, Error> {
        self.0
            .post_message_with_response_limits(uri, message, session, auth, headers, limits)
            .with_subscriber(tracing::subscriber::NoSubscriber::default())
            .await
            .map_err(sanitize)
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth: Option<String>,
        headers: Headers,
    ) -> Result<(), Error> {
        self.0
            .delete_session(uri, session, auth, headers)
            .with_subscriber(tracing::subscriber::NoSubscriber::default())
            .await
            .map_err(sanitize)
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last: Option<String>,
        auth: Option<String>,
        headers: Headers,
    ) -> Result<Events, Error> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session,
            last,
            auth,
            headers,
            StreamableHttpResponseLimits::default().max_sse_event_size,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last: Option<String>,
        auth: Option<String>,
        headers: Headers,
        max_sse_event_size: usize,
    ) -> Result<Events, Error> {
        self.0
            .get_stream_with_max_sse_event_size(
                uri,
                session,
                last,
                auth,
                headers,
                max_sse_event_size,
            )
            .with_subscriber(tracing::subscriber::NoSubscriber::default())
            .await
            .map_err(sanitize)
    }
}
