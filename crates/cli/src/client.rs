use crate::config::{validate_server_url, validate_token};
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use serde::de::DeserializeOwned;
use std::time::Duration;
use zli_factory_worker::{
    ApiError, BuildSubmitResponse, CancelTaskResponse, ErrorKind, FeedbackSubmitRequest,
    FeedbackSubmitResponse, MetricsReport, NextTaskResponse, PlanSubmitResponse, Result,
    SubmitBuildRequest, SubmitRequest, SubmitResponse, TaskActionRequest, TaskActionResponse,
    WorkerError, WorkerStatus,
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

    pub fn next_task(&self, kind: Option<&str>) -> Result<NextTaskResponse> {
        let body = match kind {
            Some(kind) => serde_json::json!({ "kind": kind }),
            None => serde_json::json!({}),
        };
        self.request(Method::POST, "/api/tasks/next", Some(body))
    }

    pub fn submit(&self, request: &SubmitRequest) -> Result<SubmitResponse> {
        let body = serde_json::to_value(request)
            .map_err(|_| WorkerError::internal("cannot encode submit request"))?;
        self.request(Method::POST, "/api/tasks/submit", Some(body))
    }

    pub fn submit_build_task(&self, request: &SubmitBuildRequest) -> Result<BuildSubmitResponse> {
        let body = serde_json::to_value(request)
            .map_err(|_| WorkerError::internal("cannot encode build submit request"))?;
        self.request(Method::POST, "/api/tasks/submit-build", Some(body))
    }

    fn task_action(
        &self,
        path: &str,
        task_id: &str,
        fencing_token: u64,
    ) -> Result<TaskActionResponse> {
        let request = TaskActionRequest {
            task_id: task_id.to_string(),
            fencing_token,
        };
        let body = serde_json::to_value(request)
            .map_err(|_| WorkerError::internal("cannot encode task action request"))?;
        self.request(Method::POST, path, Some(body))
    }

    pub fn release_task(&self, task_id: &str, fencing_token: u64) -> Result<TaskActionResponse> {
        self.task_action("/api/tasks/release", task_id, fencing_token)
    }

    pub fn fail_task(&self, task_id: &str, fencing_token: u64) -> Result<TaskActionResponse> {
        self.task_action("/api/tasks/fail", task_id, fencing_token)
    }

    pub fn cancel_task(&self, task_id: &str) -> Result<CancelTaskResponse> {
        self.request(
            Method::POST,
            "/api/admin/tasks/cancel",
            Some(serde_json::json!({ "task_id": task_id })),
        )
    }

    pub fn submit_plan_task(&self, request: &SubmitRequest) -> Result<PlanSubmitResponse> {
        let body = serde_json::to_value(request)
            .map_err(|_| WorkerError::internal("cannot encode plan submit request"))?;
        self.request(Method::POST, "/api/tasks/submit-plan", Some(body))
    }

    pub fn submit_feedback(
        &self,
        request: &FeedbackSubmitRequest,
    ) -> Result<FeedbackSubmitResponse> {
        let body = serde_json::to_value(request)
            .map_err(|_| WorkerError::internal("cannot encode feedback request"))?;
        self.request(Method::POST, "/api/feedback", Some(body))
    }

    pub fn metrics(&self, repo: Option<&str>) -> Result<MetricsReport> {
        let path = match repo {
            Some(repo) => format!("/api/admin/metrics?repo={}", encode_query_value(repo)),
            None => "/api/admin/metrics".to_string(),
        };
        self.request(Method::GET, &path, None)
    }
}

fn encode_query_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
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
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn mock_server(
        status: &'static str,
        body: &'static str,
    ) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                if let Some(pos) = data.windows(4).position(|window| window == b"\r\n\r\n") {
                    break pos + 4;
                }
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "connection closed before headers");
                data.extend_from_slice(&buf[..n]);
            };
            let headers = String::from_utf8_lossy(&data[..header_end]).to_string();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if name.eq_ignore_ascii_case("content-length") {
                        value.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            while data.len() < header_end + content_length {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "connection closed before body");
                data.extend_from_slice(&buf[..n]);
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
            String::from_utf8_lossy(&data).to_string()
        });
        (format!("http://{addr}"), handle)
    }

    fn build_request() -> SubmitBuildRequest {
        SubmitBuildRequest {
            task_id: "task-1".to_string(),
            fencing_token: 5,
            result_json: "{\"summary\":\"ok\"}".to_string(),
            changes: vec![zli_factory_worker::FileChange {
                path: "src/app.js".to_string(),
                status: "M".to_string(),
                content_base64: Some("aGk=".to_string()),
            }],
            harness: Some("opencode".to_string()),
            harness_version: Some("2.2.7".to_string()),
            model: None,
        }
    }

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

    #[test]
    fn next_task_sends_requested_kind_in_json_body() {
        let (url, handle) = mock_server("200 OK", r#"{"task":null}"#);
        let client = ApiClient::new(&url, "secret-token").unwrap();
        assert!(client.next_task(Some("review")).unwrap().task.is_none());
        let raw = handle.join().unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let request_line = head.lines().next().unwrap();
        assert_eq!(request_line, "POST /api/tasks/next HTTP/1.1");
        let sent: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(sent["kind"], "review");

        let (url, handle) = mock_server("200 OK", r#"{"task":null}"#);
        let client = ApiClient::new(&url, "secret-token").unwrap();
        assert!(client.next_task(None).unwrap().task.is_none());
        let raw = handle.join().unwrap();
        let (_, body) = raw.split_once("\r\n\r\n").unwrap();
        let sent: serde_json::Value = serde_json::from_str(body).unwrap();
        assert!(sent.get("kind").is_none());
    }

    #[test]
    fn submit_build_task_posts_to_build_endpoint_with_bearer_and_json_body() {
        let body = r#"{"task_id":"task-1","status":"pr_created","pull_request":12,"branch":"zli/task-1","head_sha":"abc123","review_task_id":"task-2","reasons":[]}"#;
        let (url, handle) = mock_server("200 OK", body);
        let client = ApiClient::new(&url, "secret-token").unwrap();
        let response = client.submit_build_task(&build_request()).unwrap();
        let raw = handle.join().unwrap();

        assert_eq!(response.task_id, "task-1");
        assert_eq!(response.status, "pr_created");
        assert_eq!(response.pull_request, Some(12));
        assert_eq!(response.branch, "zli/task-1");
        assert_eq!(response.head_sha.as_deref(), Some("abc123"));
        assert_eq!(response.review_task_id.as_deref(), Some("task-2"));
        assert!(response.reasons.is_empty());

        let (head, request_body) = raw.split_once("\r\n\r\n").unwrap();
        let request_line = head.lines().next().unwrap();
        assert_eq!(request_line, "POST /api/tasks/submit-build HTTP/1.1");
        let lower = head.to_ascii_lowercase();
        assert!(lower.contains("authorization: bearer secret-token"));
        assert!(lower.contains("content-type: application/json"));
        let sent: serde_json::Value = serde_json::from_str(request_body).unwrap();
        assert_eq!(sent["task_id"], "task-1");
        assert_eq!(sent["fencing_token"], 5);
        assert_eq!(sent["result_json"], "{\"summary\":\"ok\"}");
        assert_eq!(sent["changes"][0]["path"], "src/app.js");
        assert_eq!(sent["changes"][0]["status"], "M");
        assert_eq!(sent["changes"][0]["content_base64"], "aGk=");
        assert_eq!(sent["harness"], "opencode");
    }

    #[test]
    fn cancel_task_posts_to_admin_endpoint_with_bearer_and_json_body() {
        let body = r#"{"task_id":"task-000001","status":"cancelled"}"#;
        let (url, handle) = mock_server("200 OK", body);
        let client = ApiClient::new(&url, "admin-token-value").unwrap();
        let response = client.cancel_task("task-000001").unwrap();
        let raw = handle.join().unwrap();

        assert_eq!(response.task_id, "task-000001");
        assert_eq!(response.status, "cancelled");

        let (head, request_body) = raw.split_once("\r\n\r\n").unwrap();
        let request_line = head.lines().next().unwrap();
        assert_eq!(request_line, "POST /api/admin/tasks/cancel HTTP/1.1");
        let lower = head.to_ascii_lowercase();
        assert!(lower.contains("authorization: bearer admin-token-value"));
        assert!(lower.contains("content-type: application/json"));
        let sent: serde_json::Value = serde_json::from_str(request_body).unwrap();
        assert_eq!(sent["task_id"], "task-000001");
    }

    #[test]
    fn submit_plan_task_posts_to_plan_endpoint_with_bearer_and_json_body() {
        let body = r#"{"task_id":"task-1","status":"awaiting_human","issue_number":7,"comment_id":"12","build_task_id":null,"reasons":["path is outside allowed paths: x"]}"#;
        let (url, handle) = mock_server("200 OK", body);
        let client = ApiClient::new(&url, "secret-token").unwrap();
        let request = SubmitRequest {
            task_id: "task-1".to_string(),
            fencing_token: 8,
            result_json: "{\"summary\":\"plan\",\"paths\":[\"docs/a.md\"]}".to_string(),
            harness: Some("opencode".to_string()),
            harness_version: None,
            model: None,
        };
        let response = client.submit_plan_task(&request).unwrap();
        let raw = handle.join().unwrap();
        assert_eq!(response.task_id, "task-1");
        assert_eq!(response.status, "awaiting_human");
        assert_eq!(response.issue_number, Some(7));
        assert_eq!(response.comment_id.as_deref(), Some("12"));
        assert!(response.build_task_id.is_none());
        let (head, request_body) = raw.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            head.lines().next().unwrap(),
            "POST /api/tasks/submit-plan HTTP/1.1"
        );
        let lower = head.to_ascii_lowercase();
        assert!(lower.contains("authorization: bearer secret-token"));
        let sent: serde_json::Value = serde_json::from_str(request_body).unwrap();
        assert_eq!(sent["task_id"], "task-1");
        assert_eq!(sent["fencing_token"], 8);
        assert_eq!(sent["result_json"], request.result_json);
    }

    #[test]
    fn submit_feedback_posts_to_feedback_endpoint_with_bearer_and_json_body() {
        let body =
            r#"{"repo":"Zli-UoA/zoo2","issue_number":1001,"category":"bug","duplicate":false}"#;
        let (url, handle) = mock_server("200 OK", body);
        let client = ApiClient::new(&url, "secret-token").unwrap();
        let request = FeedbackSubmitRequest {
            repo: "Zli-UoA/zoo2".to_string(),
            category: "bug".to_string(),
            title: "ログインできない".to_string(),
            body: "手順を書きます".to_string(),
            harness: Some("opencode".to_string()),
            model: None,
        };
        let response = client.submit_feedback(&request).unwrap();
        let raw = handle.join().unwrap();

        assert_eq!(response.repo, "Zli-UoA/zoo2");
        assert_eq!(response.issue_number, 1001);
        assert_eq!(response.category, "bug");
        assert!(!response.duplicate);

        let (head, request_body) = raw.split_once("\r\n\r\n").unwrap();
        assert_eq!(head.lines().next().unwrap(), "POST /api/feedback HTTP/1.1");
        let lower = head.to_ascii_lowercase();
        assert!(lower.contains("authorization: bearer secret-token"));
        assert!(lower.contains("content-type: application/json"));
        let sent: serde_json::Value = serde_json::from_str(request_body).unwrap();
        assert_eq!(sent["repo"], "Zli-UoA/zoo2");
        assert_eq!(sent["category"], "bug");
        assert_eq!(sent["title"], "ログインできない");
        assert_eq!(sent["body"], "手順を書きます");
        assert_eq!(sent["harness"], "opencode");
        assert!(sent["model"].is_null());
    }

    #[test]
    fn admin_metrics_requests_admin_endpoint_with_optional_repo_filter() {
        let body = r#"{
            "repo": "Zli-UoA/zoo2",
            "generated_at": 1234,
            "audit_events": 2,
            "audit_event_kinds": {"task_queued": 1, "task_claimed": 1},
            "first_event_at": 1200,
            "last_event_at": 1300,
            "builds": {
                "total": 1, "merged": 0, "escalated": 0, "pr_created": 1,
                "pr_updated": 0, "queued": 0, "running": 0, "failed": 0,
                "cancelled": 0, "by_status": {"pr_created": 1},
                "fix_rounds_total": 0, "fix_tasks": 0
            },
            "plans": {
                "total": 0, "auto_approved": 0, "awaiting_human": 0, "running": 0,
                "queued": 0, "failed": 0, "cancelled": 0, "by_status": {}
            },
            "reviews": {
                "total": 1, "pass": 1, "changes_required": 0, "needs_human": 0,
                "abstain": 0, "by_verdict": {"pass": 1},
                "first_posted_at": 1200, "last_posted_at": 1200
            },
            "auto_merge": {"merged": 0, "escalated": 0, "pending": 1, "other": 0},
            "queue": {
                "queued": 1, "running": 0, "waiting_for_worker_limit": 1,
                "waiting_reasons": {"worker_daily_limit": 1}
            },
            "workers": {
                "total": 2, "active_workers": 0, "active_tasks": 0, "paused": 0,
                "limit_blocked": 1, "daily_limit_reached": 1,
                "concurrent_limit_reached": 0
            }
        }"#;
        let (url, handle) = mock_server("200 OK", body);
        let client = ApiClient::new(&url, "admin-token-value").unwrap();
        let report = client.metrics(Some("Zli-UoA/zoo2")).unwrap();
        assert_eq!(report.repo.as_deref(), Some("Zli-UoA/zoo2"));
        assert_eq!(report.builds.total, 1);
        assert_eq!(report.builds.pr_created, 1);
        assert_eq!(report.reviews.pass, 1);
        assert_eq!(
            report.queue.waiting_reasons.get("worker_daily_limit"),
            Some(&1)
        );
        assert_eq!(report.workers.total, 2);
        // 新フィールドを含まない旧形式の応答も既定値でデシリアライズできる
        assert_eq!(
            report.ci_failures,
            zli_factory_worker::CiFailureMetrics::default()
        );
        assert_eq!(report.reverts, zli_factory_worker::RevertMetrics::default());
        assert_eq!(
            report.human_intervention,
            zli_factory_worker::HumanInterventionMetrics::default()
        );
        let raw = handle.join().unwrap();
        let (head, _) = raw.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            head.lines().next().unwrap(),
            "GET /api/admin/metrics?repo=Zli-UoA%2Fzoo2 HTTP/1.1"
        );
        let lower = head.to_ascii_lowercase();
        assert!(lower.contains("authorization: bearer admin-token-value"));

        let (url, handle) = mock_server("200 OK", body);
        let client = ApiClient::new(&url, "admin-token-value").unwrap();
        let report = client.metrics(None).unwrap();
        assert_eq!(report.builds.total, 1);
        let raw = handle.join().unwrap();
        let (head, _) = raw.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            head.lines().next().unwrap(),
            "GET /api/admin/metrics HTTP/1.1"
        );
    }

    #[test]
    fn admin_metrics_deserializes_new_metric_fields() {
        let body = r#"{
            "repo": null,
            "generated_at": 2000,
            "audit_events": 0,
            "audit_event_kinds": {},
            "first_event_at": null,
            "last_event_at": null,
            "builds": {
                "total": 0, "merged": 0, "escalated": 0, "pr_created": 0,
                "pr_updated": 0, "queued": 0, "running": 0, "failed": 0,
                "cancelled": 0, "by_status": {},
                "fix_rounds_total": 0, "fix_tasks": 0
            },
            "plans": {
                "total": 0, "auto_approved": 0, "awaiting_human": 0, "running": 0,
                "queued": 0, "failed": 0, "cancelled": 0, "by_status": {}
            },
            "reviews": {
                "total": 0, "pass": 0, "changes_required": 0, "needs_human": 0,
                "abstain": 0, "by_verdict": {},
                "first_posted_at": null, "last_posted_at": null
            },
            "verify": {
                "total": 0, "pass": 0, "changes_required": 0, "needs_human": 0,
                "abstain": 0, "by_verdict": {},
                "first_posted_at": null, "last_posted_at": null
            },
            "auto_merge": {"merged": 0, "escalated": 0, "pending": 0, "other": 0},
            "ci_failures": {
                "total": 5, "evaluated": 3, "success": 1, "failure": 2,
                "pending": 1, "unknown": 0, "none": 1, "failure_rate_bps": 6666
            },
            "reverts": {"merged": 3, "reverted": 1, "revert_rate_bps": 3333},
            "human_intervention": {
                "completed_samples": 2, "total_wait_secs": 90,
                "average_wait_secs": 45, "max_wait_secs": 60,
                "unresolved": 1, "longest_unresolved_wait_secs": 25
            },
            "queue": {
                "queued": 0, "running": 0, "waiting_for_worker_limit": 0,
                "waiting_reasons": {}
            },
            "workers": {
                "total": 0, "active_workers": 0, "active_tasks": 0, "paused": 0,
                "limit_blocked": 0, "daily_limit_reached": 0,
                "concurrent_limit_reached": 0
            }
        }"#;
        let (url, handle) = mock_server("200 OK", body);
        let client = ApiClient::new(&url, "admin-token-value").unwrap();
        let report = client.metrics(None).unwrap();
        handle.join().unwrap();

        assert_eq!(report.ci_failures.total, 5);
        assert_eq!(report.ci_failures.evaluated, 3);
        assert_eq!(report.ci_failures.failure, 2);
        assert_eq!(report.ci_failures.failure_rate_bps, 6_666);
        assert_eq!(report.reverts.merged, 3);
        assert_eq!(report.reverts.reverted, 1);
        assert_eq!(report.reverts.revert_rate_bps, 3_333);
        assert_eq!(report.human_intervention.completed_samples, 2);
        assert_eq!(report.human_intervention.average_wait_secs, 45);
        assert_eq!(report.human_intervention.longest_unresolved_wait_secs, 25);
    }

    #[test]
    fn submit_build_task_classifies_and_redacts_server_errors() {
        let body = r#"{"code":"LEASE_EXPIRED","message":"lease expired for secret-token"}"#;
        let (url, handle) = mock_server("409 Conflict", body);
        let client = ApiClient::new(&url, "secret-token").unwrap();
        let err = client.submit_build_task(&build_request()).unwrap_err();
        let raw = handle.join().unwrap();
        assert!(raw.starts_with("POST /api/tasks/submit-build HTTP/1.1"));
        assert_eq!(err.kind(), ErrorKind::Limit);
        assert!(err.to_string().contains("LEASE_EXPIRED"));
        assert!(err.to_string().contains("[redacted]"));
        assert!(!err.to_string().contains("secret-token"));

        let (url, handle) = mock_server(
            "422 Unprocessable Entity",
            r#"{"code":"INVALID_CHANGE","message":"bad change"}"#,
        );
        let client = ApiClient::new(&url, "secret-token").unwrap();
        let err = client.submit_build_task(&build_request()).unwrap_err();
        handle.join().unwrap();
        assert_eq!(err.kind(), ErrorKind::Input);
        assert!(err.to_string().contains("bad change"));
    }
}
