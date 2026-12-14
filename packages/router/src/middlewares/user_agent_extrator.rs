use anyhow::Result;

use axum::{extract::FromRequestParts, http::request::Parts, response::Response};

#[allow(dead_code)]
pub struct ExtractUserAgent(pub String);

impl<S> FromRequestParts<S> for ExtractUserAgent
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let headers = parts.headers.clone();

        // Header values may legally contain non-ASCII bytes; Java's getHeader
        // returns them as an opaque string. Decode lossily instead of turning a
        // malformed request header into a global HTTP 500.
        Ok(Self(match headers.get("User-Agent") {
            Some(user_agent) => String::from_utf8_lossy(user_agent.as_bytes()).into_owned(),
            None => String::new(),
        }))
    }
}
