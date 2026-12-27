use crate::config::{validate_server_url, validate_token};
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use serde::de::DeserializeOwned;
use std::time::Duration;
use zli_factory_worker::{
    ApiError, ErrorKind, NextTaskResponse, Result, SubmitRequest, SubmitResponse, WorkerError,
    WorkerStatus,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub struct ApiClient {
    base_url: String,
    auth: HeaderValue,
    client: reqwest::blocking::Client,
}

impl ApiClient {
    pub fn new(server_url: &str, token: &str) -> Result<Self> {
        let base_url = validate_server_url(server_url)?;
        validate_token(token)?;
        let auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| WorkerError::config("token is invalid"))?;
        let client = reqwest::blocking::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| WorkerError::network("cannot initialize HTTP client"))?;
        Ok(Self {
            base_url,
            auth,
            client,
        })
    }

    fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<T> {
        let url = format!("{}{path}", self.base_url);
        let mut builder = self
            .client
            .request(method, url)
            .header(AUTHORIZATION, self.auth.clone())
            .header(ACCEPT, "application/json");
        if body.is_some() {
            builder = builder.header(CONTENT_TYPE, "application/json");
        }
        let response = match body {
            Some(value) => builder.json(&value),
            None => builder,
        }
        .send()
        .map_err(|_| WorkerError::network("cannot connect to control plane"))?;
        handle_response(response, &self.auth)
    }

    pub fn get_status(&self) -> Result<WorkerStatus> {
        self.request(Method::GET, "/api/status", None)
    }

    pub fn pause(&self) -> Result<WorkerStatus> {
        self.request(Method::POST, "/api/pause", Some(serde_json::json!({})))
    }

    pub fn resume(&self) -> Result<WorkerStatus> {
        self.request(Method::POST, "/api/resume", Some(serde_json::json!({})))
    }

    pub fn next_task(&self) -> Result<NextTaskResponse> {
        self.request(Method::POST, "/api/tasks/next", Some(serde_json::json!({})))
    }

    pub fn submit(&self, request: &SubmitRequest) -> Result<SubmitResponse> {
        let body = serde_json::to_value(request)
            .map_err(|_| WorkerError::internal("cannot encode submit request"))?;
        self.request(Method::POST, "/api/tasks/submit", Some(body))
    }
}

fn handle_response<T: DeserializeOwned>(
    response: reqwest::blocking::Response,
    auth: &HeaderValue,
) -> Result<T> {
    let status = response.status();
    let bytes = response
        .bytes()
        .map_err(|_| WorkerError::network("failed to read control plane response"))?;
    if status.is_success() {
        return serde_json::from_slice(&bytes)
            .map_err(|_| WorkerError::internal("control plane returned invalid JSON"));
    }
    let token = auth
        .to_str()
        .ok()
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("");
    Err(api_error_from_response(status.as_u16(), &bytes, token))
}

fn sanitize_server_text(raw: &str, token: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let redacted = if token.is_empty() {
        cleaned
    } else {
        cleaned.replace(token, "[redacted]")
    };
    let trimmed = redacted.trim();
    if trimmed.chars().count() > 512 {
        let mut short: String = trimmed.chars().take(512).collect();
        short.push_str("...");
        short
    } else {
        trimmed.to_string()
    }
}

fn api_error_from_response(status: u16, body: &[u8], token: &str) -> WorkerError {
    let kind = match status {
        401 | 403 => ErrorKind::Auth,
        409 => ErrorKind::Limit,
        400 | 404 | 422 => ErrorKind::Input,
        500..=599 => ErrorKind::Internal,
        _ => ErrorKind::Internal,
    };
    let fallback = match kind {
        ErrorKind::Auth => format!("authentication failed (HTTP {status})"),
        ErrorKind::Limit => format!("control-plane limit or lease conflict (HTTP {status})"),
        ErrorKind::Input => format!("control-plane request rejected (HTTP {status})"),
        ErrorKind::Internal if (500..=599).contains(&status) => {
            format!("control-plane server error (HTTP {status})")
        }
        _ => format!("unexpected response from control plane (HTTP {status})"),
    };
    let message = match serde_json::from_slice::<ApiError>(body) {
        Ok(api_error) => {
            let code = sanitize_server_text(&api_error.code, token);
            let text = sanitize_server_text(&api_error.message, token);
            match (code.is_empty(), text.is_empty()) {
                (false, false) => format!("control plane error ({code}): {text}"),
                (false, true) => format!("control plane error ({code})"),
                (true, false) => format!("control plane error: {text}"),
                (true, true) => fallback,
            }
        }
        Err(_) => fallback,
    };
    WorkerError::new(kind, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_status_codes_to_error_kinds() {
        let cases = [
            (401, ErrorKind::Auth),
            (403, ErrorKind::Auth),
            (409, ErrorKind::Limit),
            (400, ErrorKind::Input),
            (404, ErrorKind::Input),
            (422, ErrorKind::Input),
            (500, ErrorKind::Internal),
            (503, ErrorKind::Internal),
            (418, ErrorKind::Internal),
        ];
        for (status, expected) in cases {
            let err = api_error_from_response(status, b"not json", "secret-token");
            assert_eq!(err.kind(), expected, "status {status}");
            assert!(!err.to_string().contains("not json"));
            assert!(!err.to_string().contains("secret-token"));
        }
    }

    #[test]
    fn displays_api_error_message_and_redacts_token() {
        let body = serde_json::to_vec(&ApiError {
            code: "LEASE_EXPIRED".to_string(),
            message: "lease expired for secret-token".to_string(),
        })
        .unwrap();
        let err = api_error_from_response(409, &body, "secret-token");
        assert_eq!(err.kind(), ErrorKind::Limit);
        assert!(err.to_string().contains("LEASE_EXPIRED"));
        assert!(err.to_string().contains("lease expired"));
        assert!(!err.to_string().contains("secret-token"));
        assert!(err.to_string().contains("[redacted]"));

        let body = serde_json::to_vec(&ApiError {
            code: "BAD_REQUEST".to_string(),
            message: "invalid task result".to_string(),
        })
        .unwrap();
        let err = api_error_from_response(400, &body, "secret-token");
        assert_eq!(err.kind(), ErrorKind::Input);
        assert!(err.to_string().contains("invalid task result"));
    }

    #[test]
    fn rejects_invalid_server_url_and_token() {
        assert_eq!(
            ApiClient::new("ftp://example.invalid", "token")
                .err()
                .unwrap()
                .kind(),
            ErrorKind::Config
        );
        assert_eq!(
            ApiClient::new("http://127.0.0.1", "bad token")
                .err()
                .unwrap()
                .kind(),
            ErrorKind::Config
        );
    }
}
