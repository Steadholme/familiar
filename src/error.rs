//! Error type + responses.
//!
//! Page/form failures render a small branded HTML error page; the JSON history path still gets a
//! sensible status code. 401s additionally carry `WWW-Authenticate`. Keeping one enum mirrors the
//! inkwell/relay error seam.

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    /// Malformed/incomplete input (empty message, etc.).
    #[error("invalid_request: {0}")]
    InvalidRequest(String),

    /// No gateway-injected identity, or a failed CSRF check.
    #[error("unauthorized: {0}")]
    Unauthorized(String),

    /// Authenticated, but not the owner of the targeted conversation.
    #[error("forbidden: {0}")]
    Forbidden(String),

    /// No such conversation.
    #[error("not_found: {0}")]
    NotFound(String),

    /// Per-user rate cap tripped.
    #[error("too_many_requests: {0}")]
    TooManyRequests(String),

    /// Unexpected internal failure (store I/O).
    #[error("server_error: {0}")]
    Internal(String),
}

impl AppError {
    fn parts(&self) -> (StatusCode, String, bool) {
        match self {
            AppError::InvalidRequest(d) => (StatusCode::BAD_REQUEST, d.clone(), false),
            AppError::Unauthorized(d) => (StatusCode::UNAUTHORIZED, d.clone(), true),
            AppError::Forbidden(d) => (StatusCode::FORBIDDEN, d.clone(), false),
            AppError::NotFound(d) => (StatusCode::NOT_FOUND, d.clone(), false),
            AppError::TooManyRequests(d) => (StatusCode::TOO_MANY_REQUESTS, d.clone(), false),
            AppError::Internal(d) => (StatusCode::INTERNAL_SERVER_ERROR, d.clone(), false),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, description, www_authenticate) = self.parts();
        let body = crate::handlers::error_page(status, &description, crate::request_locale());
        let mut response = (status, Html(body)).into_response();
        if www_authenticate {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
        }
        response
    }
}

/// Store failures collapse to their HTTP shape: a duplicate id is a 409-class conflict surfaced as
/// an internal error here (ids are server-minted and collision-free), everything else 500.
impl From<crate::store::StoreError> for AppError {
    fn from(e: crate::store::StoreError) -> Self {
        match e {
            crate::store::StoreError::Conflict(m) => AppError::Internal(format!("conflict: {m}")),
            crate::store::StoreError::Backend(m) => AppError::Internal(m),
        }
    }
}
