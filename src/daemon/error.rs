use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

#[derive(Debug)]
pub(super) struct ApiError(pub StatusCode, pub Value);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl From<miumiu_client::rpc::RpcError> for ApiError {
    fn from(error: miumiu_client::rpc::RpcError) -> Self {
        use miumiu_client::rpc::RpcError::*;
        let status = match &error {
            NotFound(_) => StatusCode::NOT_FOUND,
            Denied(_) => StatusCode::FORBIDDEN,
            Gone(_) => StatusCode::GONE,
            Conflict {
                message,
                revision: Some(current),
            } => {
                return Self(
                    StatusCode::CONFLICT,
                    json!({"error":message,"revision":current}),
                )
            }
            Conflict { .. } => StatusCode::CONFLICT,
            InvalidInput(_) => StatusCode::BAD_REQUEST,
            Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(status, json!({"ok":false,"error":error.to_string()}))
    }
}
