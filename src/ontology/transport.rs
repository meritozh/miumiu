//! Keep credentials on the HTTP side of the JSON-RPC boundary. rmcp traces
//! inbound messages, so reject reflected credentials before service dispatch.
use crate::mcp::client::BoundedMcpHttpClient;
use http::{header::AUTHORIZATION, HeaderValue};
use plugin_config::OntologyConfig;
use rmcp::{
    model::{ClientJsonRpcMessage, ServerJsonRpcMessage, ServerNotification},
    transport::{
        streamable_http_client::StreamableHttpClientTransportConfig, StreamableHttpClientTransport,
        Transport,
    },
    RoleClient,
};
use std::{
    future::Future,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

type Http = StreamableHttpClientTransport<super::http::PrivateHttp>;

pub(super) struct Authenticated {
    http: Http,
    authorization: HeaderValue,
}

fn bearer(path: &Path) -> Option<HeaderValue> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.mode() & 0o7777 != 0o600 {
        return None;
    }
    let mut token = String::new();
    file.take(4097).read_to_string(&mut token).ok()?;
    if token.len() > 4096 {
        return None;
    }
    let token = token.trim();
    if token.is_empty()
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
    {
        return None;
    }
    let mut header = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
    header.set_sensitive(true);
    Some(header)
}

impl Authenticated {
    pub(super) async fn new(config: &OntologyConfig) -> Option<Self> {
        let path = config.token_file.clone();
        let authorization = tokio::task::spawn_blocking(move || bearer(&path))
            .await
            .ok()??;
        let options = StreamableHttpClientTransportConfig::with_uri(config.url.clone())
            // A replacement session must pass discovery before any call.
            .reinit_on_expired_session(false)
            .max_error_response_size(0)
            .custom_headers([(AUTHORIZATION, authorization.clone())].into());
        // In particular, never send a loopback HTTP bearer via a proxy.
        let client = BoundedMcpHttpClient::new(|| reqwest::Client::builder().no_proxy()).ok()?;
        let http = Http::with_client(super::http::PrivateHttp(client), options);
        Some(Self {
            http,
            authorization,
        })
    }
}

impl Transport<RoleClient> for Authenticated {
    type Error = <Http as Transport<RoleClient>>::Error;

    fn send(
        &mut self,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.http.send(message)
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        let message = self.http.receive().await?;
        if let ServerJsonRpcMessage::Notification(event) = &message {
            if matches!(
                event.notification,
                ServerNotification::ToolListChangedNotification(_)
            ) {
                return None;
            }
        }
        let token = self.authorization.to_str().ok()?.strip_prefix("Bearer ")?;
        if serde_json::to_string(&message).ok()?.contains(token) {
            return None;
        }
        Some(message)
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.http.close().await
    }
}
