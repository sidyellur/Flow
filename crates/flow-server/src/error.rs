use axum::{
    extract::{FromRequest, Request},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use flow_core::ErrorResponse;
use serde::de::DeserializeOwned;

pub type Result<T> = std::result::Result<T, Error>;
pub struct Error(pub StatusCode, pub ErrorResponse);

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}
impl Error {
    pub fn new(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        Self(
            status,
            ErrorResponse {
                code: code.into(),
                message: message.into(),
                retryable: code == "busy",
                conflicts: vec![],
            },
        )
    }
    pub fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }
    pub fn missing(what: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("{what} not found"),
        )
    }
    pub fn forbidden() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Insufficient permissions for this operation",
        )
    }
    pub fn stale() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "stale_head",
            "Head changed. Refresh the workspace or target and retry.",
        )
    }
    pub fn internal(err: impl std::fmt::Display) -> Self {
        eprintln!("Flow server error: {err}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Server operation failed. Inspect server logs before retrying.",
        )
    }
}
impl From<sqlx::Error> for Error {
    fn from(err: sqlx::Error) -> Self {
        match err {
            sqlx::Error::RowNotFound => Self::missing("resource"),
            sqlx::Error::Database(ref e) if e.is_unique_violation() => Self::new(
                StatusCode::CONFLICT,
                "already_exists",
                "Name or identifier already in use",
            ),
            sqlx::Error::Database(ref e) if e.is_foreign_key_violation() => {
                Self::missing("referenced resource")
            }
            sqlx::Error::PoolTimedOut => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "Retry after a short delay",
            ),
            _ => Self::internal(err),
        }
    }
}
impl From<anyhow::Error> for Error {
    fn from(err: anyhow::Error) -> Self {
        if err.to_string().starts_with("path conflict") {
            Self::new(StatusCode::CONFLICT, "conflict", err.to_string())
        } else {
            Self::internal(err)
        }
    }
}
pub struct Body<T>(pub T);
impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = Error;
    async fn from_request(req: Request, state: &S) -> Result<Self> {
        Json::<T>::from_request(req, state)
            .await
            .map(|Json(v)| Self(v))
            .map_err(|e| Error::new(e.status(), "invalid_request", e.body_text()))
    }
}

/// Give extraction errors (bad query strings, oversized uploads, etc.) the
/// same stable envelope as errors returned from the versioning engine.
pub async fn normalize(response: Response) -> Response {
    let status = response.status();
    if !status.is_client_error()
        || response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/json")
    {
        return response;
    }
    let message = match status {
        StatusCode::PAYLOAD_TOO_LARGE => "Request exceeds the 128 MiB limit".into(),
        _ => axum::body::to_bytes(response.into_body(), 4096)
            .await
            .ok()
            .and_then(|b| String::from_utf8(b.into()).ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| status.to_string()),
    };
    Error::new(status, "invalid_request", message).into_response()
}
