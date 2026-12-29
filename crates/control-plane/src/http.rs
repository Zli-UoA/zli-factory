use crate::control_plane::{
    ControlPlane, QueueStatus, WorkerLimits, WorkerUpdate, PLAN_APPROVED_LABEL,
};
use crate::error::ControlPlaneError;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::Sha256;
use std::sync::Arc;
use zli_factory_worker::{
    ApiError, BuildSubmitRequest, FeedbackSubmitRequest, FeedbackSubmitResponse, NextTaskResponse,
    SubmitRequest, TaskActionRequest, TaskActionResponse, WorkerStatus,
};

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Default)]
pub struct HttpOptions {
    /// GitHub Webhook の署名検証シークレット。設定時だけ `/hooks/github` を有効にする。
    pub github_webhook_secret: Option<String>,
    /// ワーカー登録用の運用者トークン。設定時だけ `/api/admin/workers` を有効にする。
    pub admin_token: Option<String>,
}

#[derive(Clone)]
struct AppState {
    plane: Arc<ControlPlane>,
    options: HttpOptions,
}

struct ApiFailure {
    status: StatusCode,
    error: ApiError,
}

impl IntoResponse for ApiFailure {
    fn into_response(self) -> Response {
        (self.status, Json(self.error)).into_response()
    }
}

#[derive(Debug, Deserialize)]
struct AdminWorkerRequest {
    name: String,
    token: String,
    #[serde(default)]
    max_concurrent: Option<u32>,
    #[serde(default)]
    max_tasks_per_day: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct NextTaskRequest {
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AdminWorkerUpdateRequest {
    #[serde(default)]
    max_concurrent: Option<u32>,
    #[serde(default)]
    max_tasks_per_day: Option<u32>,
    #[serde(default, alias = "daily_count")]
    daily_tasks: Option<u32>,
    #[serde(default)]
    paused: Option<bool>,
    #[serde(default, alias = "reset")]
    reset_daily_tasks: bool,
}

#[derive(Debug, Deserialize)]
struct AdminReviewRequest {
    repo: String,
    pull_request: u64,
}

#[derive(Debug, Deserialize)]
struct AdminSweepRequest {
    repo: String,
}

#[derive(Debug, Deserialize)]
struct AdminIssuePollRequest {
    repo: String,
}

#[derive(Debug, Deserialize)]
struct AdminResultsQuery {
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    pull_request: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct AdminBuildRequest {
    repo: String,
    #[serde(default)]
    base_branch: Option<String>,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    issue_number: Option<u64>,
    #[serde(default)]
    task_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AdminBuildsQuery {
    #[serde(default)]
    repo: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AdminCancelTaskRequest {
    task_id: String,
}

#[derive(Debug, Deserialize)]
struct AdminAutoMergeRequest {
    repo: String,
    #[serde(default)]
    pull_request: Option<u64>,
}

fn api_failure(status: StatusCode, code: &str, message: impl Into<String>) -> ApiFailure {
    ApiFailure {
        status,
        error: ApiError {
            code: code.to_string(),
            message: message.into(),
        },
    }
}

fn map_error(err: ControlPlaneError) -> ApiFailure {
    let (status, code) = match &err {
        ControlPlaneError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
        ControlPlaneError::InvalidRequest(_) => (StatusCode::BAD_REQUEST, "invalid_request"),
        ControlPlaneError::Validation(_) => (StatusCode::UNPROCESSABLE_ENTITY, "validation"),
        ControlPlaneError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
        ControlPlaneError::LeaseExpired => (StatusCode::CONFLICT, "lease_expired"),
        ControlPlaneError::LeaseConflict => (StatusCode::CONFLICT, "lease_conflict"),
        ControlPlaneError::TaskCancelled => (StatusCode::CONFLICT, "task_cancelled"),
        ControlPlaneError::Forge(_) => (StatusCode::BAD_GATEWAY, "forge_error"),
        ControlPlaneError::Config(_) | ControlPlaneError::Internal(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "internal")
        }
    };
    api_failure(status, code, err.to_string())
}

fn bearer_token(headers: &HeaderMap) -> Result<String, ApiFailure> {
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| map_error(ControlPlaneError::Unauthorized))?;
    let token = value
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| map_error(ControlPlaneError::Unauthorized))?;
    Ok(token.to_string())
}

fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(value.len() / 2);
    let raw = value.as_bytes();
    for pair in raw.as_chunks::<2>().0 {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        bytes.push(((high << 4) | low) as u8);
    }
    Some(bytes)
}

fn verify_webhook_signature(secret: &str, body: &[u8], signature_header: &str) -> bool {
    let Some(hex) = signature_header.strip_prefix("sha256=") else {
        return false;
    };
    let Some(expected) = decode_hex(hex) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

#[cfg(test)]
fn sign_webhook(secret: &str, body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    let bytes = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    format!("sha256={hex}")
}

async fn run_blocking<T, F>(f: F) -> Result<T, ApiFailure>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ControlPlaneError> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => result.map_err(map_error),
        Err(_) => Err(map_error(ControlPlaneError::Internal(
            "blocking worker task failed".to_string(),
        ))),
    }
}

async fn status_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<WorkerStatus>, ApiFailure> {
    let token = bearer_token(&headers)?;
    let plane = state.plane.clone();
    let status = run_blocking(move || plane.worker_status(&token)).await?;
    Ok(Json(status))
}

async fn pause_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<WorkerStatus>, ApiFailure> {
    let token = bearer_token(&headers)?;
    let plane = state.plane.clone();
    let status = run_blocking(move || plane.pause(&token)).await?;
    Ok(Json(status))
}

async fn resume_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<WorkerStatus>, ApiFailure> {
    let token = bearer_token(&headers)?;
    let plane = state.plane.clone();
    let status = run_blocking(move || plane.resume(&token)).await?;
    Ok(Json(status))
}

async fn next_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<NextTaskResponse>, ApiFailure> {
    let token = bearer_token(&headers)?;
    let request: NextTaskRequest = if body.is_empty() {
        NextTaskRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|_| {
            api_failure(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "invalid request body",
            )
        })?
    };
    let plane = state.plane.clone();
    let kind = request.kind;
    let task = run_blocking(move || plane.next_task_with_kind(&token, kind.as_deref())).await?;
    Ok(Json(NextTaskResponse { task }))
}

async fn submit_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<SubmitRequest>,
) -> Result<Json<zli_factory_worker::SubmitResponse>, ApiFailure> {
    let token = bearer_token(&headers)?;
    let plane = state.plane.clone();
    let response = run_blocking(move || plane.submit_result(&token, request)).await?;
    Ok(Json(response))
}

async fn submit_build_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<BuildSubmitRequest>,
) -> Result<Json<zli_factory_worker::BuildSubmitResponse>, ApiFailure> {
    let token = bearer_token(&headers)?;
    let plane = state.plane.clone();
    let response = run_blocking(move || plane.submit_build_result(&token, request)).await?;
    Ok(Json(response))
}

async fn release_task_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<TaskActionRequest>,
) -> Result<Json<TaskActionResponse>, ApiFailure> {
    let token = bearer_token(&headers)?;
    let plane = state.plane.clone();
    let response =
        run_blocking(move || plane.release_task(&token, &request.task_id, request.fencing_token))
            .await?;
    Ok(Json(response))
}

async fn fail_task_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<TaskActionRequest>,
) -> Result<Json<TaskActionResponse>, ApiFailure> {
    let token = bearer_token(&headers)?;
    let plane = state.plane.clone();
    let response =
        run_blocking(move || plane.fail_task(&token, &request.task_id, request.fencing_token))
            .await?;
    Ok(Json(response))
}

async fn submit_plan_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<SubmitRequest>,
) -> Result<Json<zli_factory_worker::PlanSubmitResponse>, ApiFailure> {
    let token = bearer_token(&headers)?;
    let plane = state.plane.clone();
    let response = run_blocking(move || plane.submit_plan_result(&token, request)).await?;
    Ok(Json(response))
}

async fn submit_verify_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<SubmitRequest>,
) -> Result<Json<zli_factory_worker::SubmitResponse>, ApiFailure> {
    let token = bearer_token(&headers)?;
    let plane = state.plane.clone();
    let response = run_blocking(move || plane.submit_verify_result(&token, request)).await?;
    Ok(Json(response))
}

async fn submit_feedback_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<FeedbackSubmitRequest>,
) -> Result<Json<FeedbackSubmitResponse>, ApiFailure> {
    let token = bearer_token(&headers)?;
    let plane = state.plane.clone();
    let response = run_blocking(move || plane.submit_feedback(&token, request)).await?;
    Ok(Json(response))
}

fn check_admin_token(state: &AppState, headers: &HeaderMap) -> Result<(), ApiFailure> {
    let expected =
        state.options.admin_token.as_deref().ok_or_else(|| {
            api_failure(StatusCode::NOT_FOUND, "not_found", "admin API is disabled")
        })?;
    let provided = bearer_token(headers)?;
    if provided != expected {
        return Err(map_error(ControlPlaneError::Unauthorized));
    }
    Ok(())
}

async fn admin_worker_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<AdminWorkerRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiFailure> {
    check_admin_token(&state, &headers)?;
    let mut limits = WorkerLimits::default();
    if let Some(max) = request.max_concurrent {
        limits.max_concurrent = max;
    }
    if let Some(max) = request.max_tasks_per_day {
        limits.max_tasks_per_day = max;
    }
    let plane = state.plane.clone();
    let worker_id =
        run_blocking(move || plane.register_worker(&request.name, &request.token, limits)).await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "worker_id": worker_id })),
    ))
}

async fn admin_workers_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<WorkerStatus>>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let workers = run_blocking(move || plane.list_workers()).await?;
    Ok(Json(workers))
}

async fn admin_worker_get_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(worker_id): Path<String>,
) -> Result<Json<WorkerStatus>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let status = run_blocking(move || plane.worker_status_by_id(&worker_id)).await?;
    Ok(Json(status))
}

async fn admin_worker_update_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(worker_id): Path<String>,
    Json(request): Json<AdminWorkerUpdateRequest>,
) -> Result<Json<WorkerStatus>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let update = WorkerUpdate {
        max_concurrent: request.max_concurrent,
        max_tasks_per_day: request.max_tasks_per_day,
        daily_tasks: request.daily_tasks,
        paused: request.paused,
        reset_daily_tasks: request.reset_daily_tasks,
    };
    let plane = state.plane.clone();
    let status = run_blocking(move || plane.update_worker(&worker_id, update)).await?;
    Ok(Json(status))
}

async fn admin_queue_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<QueueStatus>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let status = run_blocking(move || plane.queue_status()).await?;
    Ok(Json(status))
}

async fn admin_metrics_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AdminBuildsQuery>,
) -> Result<Json<crate::control_plane::MetricsReport>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let report =
        run_blocking(move || Ok::<_, ControlPlaneError>(plane.metrics(query.repo.as_deref())))
            .await?;
    Ok(Json(report))
}

async fn admin_review_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<AdminReviewRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let task_id =
        run_blocking(move || plane.enqueue_review(&request.repo, request.pull_request)).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "task_id": task_id })),
    ))
}

async fn admin_sweep_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<AdminSweepRequest>,
) -> Result<Json<crate::control_plane::SweepReport>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let report = run_blocking(move || plane.run_sweep(&request.repo)).await?;
    Ok(Json(report))
}

async fn admin_issue_poll_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<AdminIssuePollRequest>,
) -> Result<Json<serde_json::Value>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let task_ids = run_blocking(move || plane.poll_issues(&request.repo)).await?;
    Ok(Json(serde_json::json!({ "task_ids": task_ids })))
}

async fn admin_results_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AdminResultsQuery>,
) -> Result<Json<Vec<crate::control_plane::ReviewRecord>>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let records = run_blocking(move || {
        Ok::<_, ControlPlaneError>(plane.review_records(query.repo.as_deref(), query.pull_request))
    })
    .await?;
    Ok(Json(records))
}

async fn admin_verify_results_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AdminResultsQuery>,
) -> Result<Json<Vec<crate::control_plane::VerifyRecord>>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let records = run_blocking(move || {
        Ok::<_, ControlPlaneError>(plane.verify_records(query.repo.as_deref(), query.pull_request))
    })
    .await?;
    Ok(Json(records))
}

async fn admin_build_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<AdminBuildRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let task_id = run_blocking(move || {
        plane.enqueue_build(
            &request.repo,
            request.base_branch.as_deref().unwrap_or("main"),
            &request.title,
            &request.body,
            request.issue_number,
            request.task_type.as_deref(),
        )
    })
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "task_id": task_id })),
    ))
}

async fn admin_builds_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AdminBuildsQuery>,
) -> Result<Json<Vec<crate::control_plane::BuildRecord>>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let records = run_blocking(move || {
        Ok::<_, ControlPlaneError>(plane.build_records(query.repo.as_deref()))
    })
    .await?;
    Ok(Json(records))
}

async fn admin_cancel_task_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<AdminCancelTaskRequest>,
) -> Result<Json<TaskActionResponse>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let response = run_blocking(move || plane.cancel_task(&request.task_id)).await?;
    Ok(Json(response))
}

async fn admin_cancel_task_path_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> Result<Json<TaskActionResponse>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let response = run_blocking(move || plane.cancel_task(&task_id)).await?;
    Ok(Json(response))
}

async fn admin_plans_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AdminBuildsQuery>,
) -> Result<Json<Vec<crate::control_plane::PlanRecord>>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let records =
        run_blocking(move || Ok::<_, ControlPlaneError>(plane.plan_records(query.repo.as_deref())))
            .await?;
    Ok(Json(records))
}
async fn admin_automerge_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<AdminAutoMergeRequest>,
) -> Result<Json<Vec<crate::control_plane::AutoMergeReport>>, ApiFailure> {
    check_admin_token(&state, &headers)?;
    let plane = state.plane.clone();
    let reports = run_blocking(move || match request.pull_request {
        Some(pull_request) => Ok(vec![
            plane.auto_merge_pull_request(&request.repo, pull_request)?
        ]),
        None => plane.run_auto_merge(&request.repo),
    })
    .await?;
    Ok(Json(reports))
}

async fn github_webhook_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiFailure> {
    let Some(secret) = state.options.github_webhook_secret.as_deref() else {
        return Err(api_failure(
            StatusCode::NOT_FOUND,
            "not_found",
            "webhook is disabled",
        ));
    };
    let signature = headers
        .get("x-hub-signature-256")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            api_failure(
                StatusCode::UNAUTHORIZED,
                "invalid_signature",
                "missing webhook signature",
            )
        })?;
    if !verify_webhook_signature(secret, &body, signature) {
        return Err(api_failure(
            StatusCode::UNAUTHORIZED,
            "invalid_signature",
            "invalid webhook signature",
        ));
    }
    let event = headers
        .get("x-github-event")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let payload: serde_json::Value = serde_json::from_slice(&body).map_err(|_| {
        api_failure(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "invalid webhook payload",
        )
    })?;
    if event == "issues" {
        let action = payload
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let label = payload
            .pointer("/label/name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let should_cancel_issue = payload.pointer("/issue/pull_request").is_none()
            && (action == "closed" || (action == "unlabeled" && label == PLAN_APPROVED_LABEL));
        if should_cancel_issue {
            let repo = payload
                .pointer("/repository/full_name")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    api_failure(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        "missing repository.full_name",
                    )
                })?
                .to_string();
            let issue_number = payload
                .pointer("/issue/number")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| {
                    api_failure(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        "missing issue.number",
                    )
                })?;
            let plane = state.plane.clone();
            let closed = action == "closed";
            let cancelled = run_blocking(move || {
                if closed {
                    plane.cancel_issue_tasks(&repo, issue_number)
                } else {
                    plane.cancel_unapproved_issue_tasks_for_issue(&repo, issue_number)
                }
            })
            .await?;
            return Ok((
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "cancelled_task_ids": cancelled })),
            ));
        }
        if action != "labeled"
            || label != "plan: approved"
            || payload.pointer("/issue/pull_request").is_some()
            || payload
                .pointer("/issue/state")
                .and_then(serde_json::Value::as_str)
                == Some("closed")
        {
            return Ok((
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "ignored": true })),
            ));
        }
        let repo = payload
            .pointer("/repository/full_name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                api_failure(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "missing repository.full_name",
                )
            })?
            .to_string();
        let base_branch = payload
            .pointer("/repository/default_branch")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("main")
            .to_string();
        let issue_number = payload
            .pointer("/issue/number")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                api_failure(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "missing issue.number",
                )
            })?;
        let title = payload
            .pointer("/issue/title")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                api_failure(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "missing issue.title",
                )
            })?
            .to_string();
        let body = payload
            .pointer("/issue/body")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let task_type = payload
            .pointer("/issue/labels")
            .and_then(serde_json::Value::as_array)
            .and_then(|labels| {
                labels.iter().find_map(|label| {
                    label
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|name| name.strip_prefix("task:"))
                        .map(str::to_string)
                })
            })
            .unwrap_or_else(|| "code".to_string());
        let plane = state.plane.clone();
        let task_id = run_blocking(move || {
            plane.enqueue_build(
                &repo,
                &base_branch,
                &title,
                &body,
                Some(issue_number),
                Some(&task_type),
            )
        })
        .await?;
        return Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "task_id": task_id })),
        ));
    }
    if event != "pull_request" {
        return Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "ignored": true })),
        ));
    }
    let action = payload
        .get("action")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if !matches!(action, "opened" | "reopened" | "synchronize") {
        return Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "ignored": true })),
        ));
    }
    let repo = payload
        .pointer("/repository/full_name")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            api_failure(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "missing repository.full_name",
            )
        })?;
    let pull_request = payload
        .pointer("/pull_request/number")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            api_failure(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "missing pull_request.number",
            )
        })?;
    let repo = repo.to_string();
    let plane = state.plane.clone();
    let task_id =
        run_blocking(move || plane.enqueue_review_idempotent(&repo, pull_request)).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "task_id": task_id })),
    ))
}

pub fn router_with_options(plane: Arc<ControlPlane>, options: HttpOptions) -> Router {
    let admin_enabled = options.admin_token.is_some();
    let webhook_enabled = options.github_webhook_secret.is_some();
    let mut router = Router::new()
        .route("/api/status", get(status_handler))
        .route("/api/pause", post(pause_handler))
        .route("/api/resume", post(resume_handler))
        .route("/api/tasks/next", post(next_handler))
        .route("/api/tasks/submit", post(submit_handler))
        .route("/api/tasks/submit-build", post(submit_build_handler))
        .route("/api/tasks/release", post(release_task_handler))
        .route("/api/tasks/fail", post(fail_task_handler))
        .route("/api/tasks/submit-plan", post(submit_plan_handler))
        .route("/api/tasks/submit-verify", post(submit_verify_handler))
        .route("/api/feedback", post(submit_feedback_handler));
    if admin_enabled {
        router = router
            .route(
                "/api/admin/workers",
                post(admin_worker_handler).get(admin_workers_handler),
            )
            .route(
                "/api/admin/workers/{worker_id}",
                get(admin_worker_get_handler)
                    .patch(admin_worker_update_handler)
                    .post(admin_worker_update_handler),
            )
            .route(
                "/api/admin/workers/{worker_id}/limits",
                post(admin_worker_update_handler),
            )
            .route(
                "/api/admin/workers/{worker_id}/daily-count",
                post(admin_worker_update_handler),
            )
            .route("/api/admin/queue", get(admin_queue_handler))
            .route("/api/admin/metrics", get(admin_metrics_handler))
            .route("/api/admin/reviews", post(admin_review_handler))
            .route("/api/admin/sweep", post(admin_sweep_handler))
            .route("/api/admin/issues/poll", post(admin_issue_poll_handler))
            .route("/api/admin/results", get(admin_results_handler))
            .route("/api/admin/verifies", get(admin_verify_results_handler))
            .route(
                "/api/admin/verify-results",
                get(admin_verify_results_handler),
            )
            .route(
                "/api/admin/builds",
                post(admin_build_handler).get(admin_builds_handler),
            )
            .route("/api/admin/tasks/cancel", post(admin_cancel_task_handler))
            .route(
                "/api/admin/tasks/{task_id}/cancel",
                post(admin_cancel_task_path_handler),
            )
            .route("/api/admin/plans", get(admin_plans_handler))
            .route("/api/admin/automerge", post(admin_automerge_handler));
    }
    if webhook_enabled {
        router = router.route("/hooks/github", post(github_webhook_handler));
    }
    router.with_state(AppState { plane, options })
}

pub fn router(plane: Arc<ControlPlane>) -> Router {
    router_with_options(plane, HttpOptions::default())
}

pub async fn serve(
    listener: tokio::net::TcpListener,
    plane: Arc<ControlPlane>,
) -> std::io::Result<()> {
    axum::serve(listener, router(plane)).await
}

pub async fn serve_with_options(
    listener: tokio::net::TcpListener,
    plane: Arc<ControlPlane>,
    options: HttpOptions,
) -> std::io::Result<()> {
    axum::serve(listener, router_with_options(plane, options)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::ControlPlaneConfig;
    use crate::fake::FakeForge;
    use crate::forge::{BuildBase, ForgeIssue, ForgeReview, SweepCheck, SweepSnapshot};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use base64::Engine as _;
    use tower::ServiceExt;
    use zli_factory_core::ChangedFile;
    use zli_factory_worker::{CiStatus, TaskFile};

    fn review() -> ForgeReview {
        ForgeReview {
            repo: "Zli-UoA/zoo2".to_string(),
            pull_request: 42,
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
            merge_base_sha: "a".repeat(40),
            changed_files: vec![ChangedFile {
                status: "M".to_string(),
                path: "src/app.js".to_string(),
                old_path: None,
            }],
            raw_diff: b"diff --git a/src/app.js b/src/app.js\n".to_vec(),
            policy_files: vec![TaskFile {
                path: "AGENTS.md".to_string(),
                content: b"policy\n".to_vec(),
            }],
            repo_files: vec![TaskFile {
                path: "src/app.js".to_string(),
                content: b"const ok = true;\n".to_vec(),
            }],
            ci_status: CiStatus::default(),
        }
    }

    async fn response_json<T: serde::de::DeserializeOwned>(response: Response) -> T {
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn http_flow_rejects_bad_token_and_processes_task() {
        let forge = Arc::new(FakeForge::new());
        forge.put_review(review());
        let plane = Arc::new(ControlPlane::new(
            forge.clone(),
            ControlPlaneConfig::default(),
        ));
        plane
            .register_worker("alice", "alice-token-123", WorkerLimits::default())
            .unwrap();
        let task_id = plane.enqueue_review("Zli-UoA/zoo2", 42).unwrap();
        let app = router(plane);

        let bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .header(header::AUTHORIZATION, "Bearer wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
        let error: zli_factory_worker::ApiError = response_json(bad).await;
        assert_eq!(error.code, "unauthorized");

        let status = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status.status(), StatusCode::OK);
        let worker: zli_factory_worker::WorkerStatus = response_json(status).await;
        assert_eq!(worker.name, "alice");
        assert_eq!(worker.queued_tasks, 1);

        let next = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/next")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(next.status(), StatusCode::OK);
        let envelope: zli_factory_worker::NextTaskResponse = response_json(next).await;
        let task = envelope.task.expect("task");
        assert_eq!(task.task_id, task_id);

        let submit = SubmitRequest {
            task_id: task_id.clone(),
            fencing_token: task.fencing_token,
            result_json: r#"{"verdict":"pass","summary":"ok","findings":[]}"#.to_string(),
            harness: Some("opencode".to_string()),
            harness_version: None,
            model: None,
        };
        let submit_response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/submit")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&submit).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(submit_response.status(), StatusCode::OK);
        let posted: zli_factory_worker::SubmitResponse = response_json(submit_response).await;
        assert_eq!(posted.verdict, "pass");
        assert_eq!(
            posted.posted.check_title,
            "[shadow] zli-factory/review: pass"
        );
        assert!(!posted.posted.comment_posted);
        assert_eq!(forge.posts().len(), 1);
    }

    #[tokio::test]
    async fn admin_worker_registration_and_signed_webhook_enqueue() {
        let forge = Arc::new(FakeForge::new());
        forge.put_review(review());
        let plane = Arc::new(ControlPlane::new(
            forge.clone(),
            ControlPlaneConfig::default(),
        ));
        let app = router_with_options(
            plane.clone(),
            HttpOptions {
                github_webhook_secret: Some("webhook-secret-value".to_string()),
                admin_token: Some("admin-token-value".to_string()),
            },
        );

        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/workers")
                    .header(header::AUTHORIZATION, "Bearer wrong-admin")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"bob","token":"bob-token-123"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/workers")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"name":"bob","token":"bob-token-123","max_concurrent":1,"max_tasks_per_day":2}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let created: serde_json::Value = response_json(created).await;
        assert!(created["worker_id"]
            .as_str()
            .unwrap()
            .starts_with("worker-"));

        let payload = serde_json::json!({
            "action": "opened",
            "repository": {"full_name": "Zli-UoA/zoo2"},
            "pull_request": {"number": 42}
        });
        let body = serde_json::to_vec(&payload).unwrap();
        let signature = sign_webhook("webhook-secret-value", &body);

        let bad_signature = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/hooks/github")
                    .header("x-github-event", "pull_request")
                    .header("x-hub-signature-256", "sha256=deadbeef")
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_signature.status(), StatusCode::UNAUTHORIZED);

        let webhook = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/hooks/github")
                    .header("x-github-event", "pull_request")
                    .header("x-hub-signature-256", signature.clone())
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(webhook.status(), StatusCode::ACCEPTED);
        let body_json: serde_json::Value = response_json(webhook).await;
        let task_id = body_json["task_id"].as_str().unwrap().to_string();

        // 同じ PR/head の再配送では既存タスクを返し、二重登録しない
        let repeated = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/hooks/github")
                    .header("x-github-event", "pull_request")
                    .header("x-hub-signature-256", signature)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(repeated.status(), StatusCode::ACCEPTED);
        let repeated: serde_json::Value = response_json(repeated).await;
        assert_eq!(repeated["task_id"], task_id);
        let status = plane.worker_status("bob-token-123").unwrap();
        assert_eq!(status.queued_tasks, 1);

        // 運用者 API からも同じ契約でタスク投入できる（同じ PR/head は既存を返す）
        let admin_review = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/reviews")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"repo":"Zli-UoA/zoo2","pull_request":42}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(admin_review.status(), StatusCode::ACCEPTED);
        let admin_review: serde_json::Value = response_json(admin_review).await;
        assert_eq!(admin_review["task_id"], task_id);
    }

    #[tokio::test]
    async fn admin_workers_list_update_and_queue_status_are_available() {
        let forge = Arc::new(FakeForge::new());
        forge.put_review(review());
        let mut second = review();
        second.pull_request = 43;
        forge.put_review(second);
        let plane = Arc::new(ControlPlane::new(
            forge.clone(),
            ControlPlaneConfig::default(),
        ));
        plane
            .register_worker(
                "bob",
                "bob-token-123",
                WorkerLimits {
                    max_concurrent: 1,
                    max_tasks_per_day: 1,
                },
            )
            .unwrap();
        let first_task = plane.enqueue_review("Zli-UoA/zoo2", 42).unwrap();
        let envelope = plane.next_task("bob-token-123").unwrap().unwrap();
        plane
            .submit_result(
                "bob-token-123",
                SubmitRequest {
                    task_id: first_task,
                    fencing_token: envelope.fencing_token,
                    result_json: r#"{"verdict":"pass","summary":"ok","findings":[]}"#.to_string(),
                    harness: Some("opencode".to_string()),
                    harness_version: None,
                    model: None,
                },
            )
            .unwrap();
        plane.enqueue_review("Zli-UoA/zoo2", 43).unwrap();
        let app = router_with_options(
            plane.clone(),
            HttpOptions {
                github_webhook_secret: None,
                admin_token: Some("admin-token-value".to_string()),
            },
        );

        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/workers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        let listed = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/workers")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        let workers: Vec<WorkerStatus> = response_json(listed).await;
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].worker_id, "worker-1");
        assert_eq!(workers[0].name, "bob");
        assert_eq!(workers[0].daily_tasks, 1);
        assert_eq!(workers[0].max_tasks_per_day, 1);
        assert!(workers[0].daily_limit_reached);
        assert_eq!(
            workers[0].wait_blocked_reason.as_deref(),
            Some("daily_limit")
        );
        assert_eq!(workers[0].queued_tasks, 1);
        assert_eq!(workers[0].queued_tasks_waiting_for_limit, 1);

        let queue = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/queue")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(queue.status(), StatusCode::OK);
        let queue: QueueStatus = response_json(queue).await;
        assert_eq!(queue.queued_tasks, 1);
        assert_eq!(queue.waiting_for_worker_limit, 1);
        assert_eq!(
            queue.tasks[0].waiting_reason.as_deref(),
            Some("worker_daily_limit")
        );

        let updated = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/admin/workers/worker-1")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"max_tasks_per_day":2}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(updated.status(), StatusCode::OK);
        let updated: WorkerStatus = response_json(updated).await;
        assert_eq!(updated.max_tasks_per_day, 2);
        assert!(!updated.daily_limit_reached);

        let reset = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/workers/worker-1/daily-count")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"reset":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reset.status(), StatusCode::OK);
        let reset: WorkerStatus = response_json(reset).await;
        assert_eq!(reset.daily_tasks, 0);

        let invalid = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/admin/workers/worker-1")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"daily_tasks":1,"reset_daily_tasks":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        let missing = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/admin/workers/worker-999")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"max_tasks_per_day":3}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn admin_sweep_endpoint_requires_admin_token_and_runs_sweep() {
        let forge = Arc::new(FakeForge::new());
        forge.put_sweep_snapshot(SweepSnapshot {
            repo: "Zli-UoA/zoo2".to_string(),
            default_branch: "main".to_string(),
            main_sha: "a".repeat(40),
            main_checks: vec![SweepCheck {
                name: "ci".to_string(),
                status: "completed".to_string(),
                conclusion: Some("failure".to_string()),
            }],
            pull_requests: Vec::new(),
            issues: Vec::new(),
        });
        let plane = Arc::new(ControlPlane::new(
            forge.clone(),
            ControlPlaneConfig::default(),
        ));
        let app = router_with_options(
            plane,
            HttpOptions {
                github_webhook_secret: None,
                admin_token: Some("admin-token-value".to_string()),
            },
        );

        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/sweep")
                    .header(header::AUTHORIZATION, "Bearer wrong-admin")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"repo":"Zli-UoA/zoo2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        assert!(forge.created_issues().is_empty());

        let run = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/sweep")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"repo":"Zli-UoA/zoo2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(run.status(), StatusCode::OK);
        let report: crate::control_plane::SweepReport = response_json(run).await;
        assert_eq!(report.detected, vec!["red-main"]);
        assert_eq!(report.created_issues.len(), 1);
        assert_eq!(forge.created_issues().len(), 1);
        assert!(forge.posts().is_empty());
    }

    #[tokio::test]
    async fn admin_issue_poll_endpoint_requires_admin_and_returns_created_task_ids() {
        let forge = Arc::new(FakeForge::new());
        forge.put_build_base(build_base());
        forge.put_issue(
            "Zli-UoA/zoo2",
            ForgeIssue {
                number: 1,
                title: "Update docs".to_string(),
                body: "Issue body".to_string(),
                state: "open".to_string(),
                labels: vec!["plan: approved".to_string(), "task:docs".to_string()],
            },
        );
        let plane = Arc::new(ControlPlane::new(forge, ControlPlaneConfig::default()));

        let disabled = router(plane.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/issues/poll")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"repo":"Zli-UoA/zoo2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(disabled.status(), StatusCode::NOT_FOUND);

        let app = router_with_options(
            plane.clone(),
            HttpOptions {
                github_webhook_secret: None,
                admin_token: Some("admin-token-value".to_string()),
            },
        );
        let unauthorized = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/issues/poll")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"repo":"Zli-UoA/zoo2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let wrong_token = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/issues/poll")
                    .header(header::AUTHORIZATION, "Bearer wrong-admin")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"repo":"Zli-UoA/zoo2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_token.status(), StatusCode::UNAUTHORIZED);

        let polled = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/issues/poll")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"repo":"Zli-UoA/zoo2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(polled.status(), StatusCode::OK);
        let body: serde_json::Value = response_json(polled).await;
        let task_ids = body["task_ids"].as_array().unwrap();
        assert_eq!(task_ids.len(), 1);
        assert_eq!(task_ids[0].as_str(), Some("task-000001"));

        let repeated = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/issues/poll")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"repo":"Zli-UoA/zoo2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(repeated.status(), StatusCode::OK);
        let repeated_body: serde_json::Value = response_json(repeated).await;
        assert_eq!(repeated_body["task_ids"].as_array().unwrap().len(), 0);

        let records = plane.build_records(Some("Zli-UoA/zoo2"));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].issue_number, Some(1));
        assert_eq!(records[0].task_type, "docs");
    }

    #[tokio::test]
    async fn http_plan_poll_next_submit_and_admin_plans_flow() {
        let forge = Arc::new(FakeForge::new());
        let mut base = build_base();
        base.policy_files[0].content = br#"{
            "version": 1,
            "agents": {"review": true, "build": true, "plan": true},
            "auto_merge": {
                "enabled": true,
                "allow_paths": ["crates/**", "docs/**"],
                "allowed_task_types": ["code"],
                "required_checks": ["ci"]
            },
            "limits": {"max_changed_files": 2}
        }"#
        .to_vec();
        forge.put_build_base(base);
        forge.put_issue(
            "Zli-UoA/zoo2",
            ForgeIssue {
                number: 8,
                title: "Plan from issue".to_string(),
                body: "Issue details".to_string(),
                state: "open".to_string(),
                labels: vec!["task:code".to_string()],
            },
        );
        let plane = Arc::new(ControlPlane::new(
            forge.clone(),
            ControlPlaneConfig::default(),
        ));
        plane
            .register_worker("planner", "planner-token-123", WorkerLimits::default())
            .unwrap();
        let app = router_with_options(
            plane.clone(),
            HttpOptions {
                github_webhook_secret: None,
                admin_token: Some("admin-token-value".to_string()),
            },
        );

        let polled = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/issues/poll")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"repo":"Zli-UoA/zoo2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(polled.status(), StatusCode::OK);
        let body: serde_json::Value = response_json(polled).await;
        let task_id = body["task_ids"][0].as_str().unwrap().to_string();

        let next = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/next")
                    .header(header::AUTHORIZATION, "Bearer planner-token-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(next.status(), StatusCode::OK);
        let next_body: serde_json::Value = response_json(next).await;
        assert_eq!(next_body["task"]["task_id"], task_id);
        assert_eq!(next_body["task"]["task_kind"], "plan");
        let fencing_token = next_body["task"]["fencing_token"].as_u64().unwrap();

        let submit_body = serde_json::json!({
            "task_id": task_id,
            "fencing_token": fencing_token,
            "result_json": "{\"summary\":\"計画です\",\"paths\":[\"crates/app/src/lib.rs\"],\"acceptance_criteria\":[\"完了条件\"]}"
        });
        let submitted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/submit-plan")
                    .header(header::AUTHORIZATION, "Bearer planner-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(submit_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(submitted.status(), StatusCode::OK);
        let response: zli_factory_worker::PlanSubmitResponse = response_json(submitted).await;
        assert_eq!(response.status, "auto_approved");
        assert_eq!(response.issue_number, Some(8));
        assert!(response.comment_id.is_some());
        assert!(response.build_task_id.is_some());
        assert_eq!(forge.issue_comments().len(), 1);
        assert!(forge.issue_comments()[0].body.contains("計画です"));

        let listed = app
            .oneshot(
                Request::builder()
                    .uri("/api/admin/plans?repo=Zli-UoA%2Fzoo2")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        let records: Vec<crate::control_plane::PlanRecord> = response_json(listed).await;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, "auto_approved");
        assert_eq!(records[0].issue_number, Some(8));
        assert_eq!(records[0].request_kind, "implement");
        assert_eq!(records[0].acceptance_criteria, vec!["完了条件"]);
        assert!(records[0].build_task_id.is_some());
    }

    fn build_policy_bytes() -> Vec<u8> {
        br#"{
            "version": 1,
            "agents": {"review": true, "build": true},
            "auto_merge": {
                "enabled": true,
                "allow_paths": ["crates/**", "docs/**"],
                "allowed_task_types": ["code"],
                "required_checks": ["ci", "zli-factory/review"]
            },
            "limits": {"max_changed_files": 2}
        }"#
        .to_vec()
    }

    fn build_base() -> BuildBase {
        BuildBase {
            repo: "Zli-UoA/zoo2".to_string(),
            base_branch: "main".to_string(),
            base_sha: "a".repeat(40),
            policy_files: vec![TaskFile {
                path: ".agents/factory.json".to_string(),
                content: build_policy_bytes(),
            }],
            repo_files: vec![TaskFile {
                path: "crates/app/src/lib.rs".to_string(),
                content: b"pub fn value() -> i32 { 1 }\n".to_vec(),
            }],
        }
    }

    #[tokio::test]
    async fn admin_build_endpoint_and_plan_approved_webhook_enqueue_builds() {
        let forge = Arc::new(FakeForge::new());
        forge.put_build_base(build_base());
        let plane = Arc::new(ControlPlane::new(forge, ControlPlaneConfig::default()));
        let app = router_with_options(
            plane,
            HttpOptions {
                github_webhook_secret: Some("webhook-secret-value".to_string()),
                admin_token: Some("admin-token-value".to_string()),
            },
        );

        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/builds")
                    .header(header::AUTHORIZATION, "Bearer wrong-admin")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"repo":"Zli-UoA/zoo2","title":"t"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/builds")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"repo":"Zli-UoA/zoo2","title":"Implement feature","body":"Details","task_type":"code"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::ACCEPTED);
        let created: serde_json::Value = response_json(created).await;
        assert!(created["task_id"].is_string());

        let listed = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/builds?repo=Zli-UoA%2Fzoo2")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        let records: Vec<crate::control_plane::BuildRecord> = response_json(listed).await;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, "queued");

        let payload = serde_json::json!({
            "action": "labeled",
            "label": {"name": "plan: approved"},
            "repository": {"full_name": "Zli-UoA/zoo2", "default_branch": "main"},
            "issue": {
                "number": 5,
                "title": "Implement from issue",
                "body": "Issue details",
                "state": "open",
                "labels": [{"name": "task:code"}]
            }
        });
        let body = serde_json::to_vec(&payload).unwrap();
        let signature = sign_webhook("webhook-secret-value", &body);
        let webhook = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/hooks/github")
                    .header("x-github-event", "issues")
                    .header("x-hub-signature-256", signature.clone())
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(webhook.status(), StatusCode::ACCEPTED);
        let webhook_json: serde_json::Value = response_json(webhook).await;
        assert!(webhook_json["task_id"].is_string());

        let unapproved = serde_json::json!({
            "action": "labeled",
            "label": {"name": "bug"},
            "repository": {"full_name": "Zli-UoA/zoo2"},
            "issue": {"number": 6, "title": "no", "state": "open"}
        });
        let body = serde_json::to_vec(&unapproved).unwrap();
        let signature = sign_webhook("webhook-secret-value", &body);
        let ignored = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/hooks/github")
                    .header("x-github-event", "issues")
                    .header("x-hub-signature-256", signature)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ignored.status(), StatusCode::ACCEPTED);
        let ignored: serde_json::Value = response_json(ignored).await;
        assert_eq!(ignored["ignored"], true);

        let listed = app
            .oneshot(
                Request::builder()
                    .uri("/api/admin/builds")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let records: Vec<crate::control_plane::BuildRecord> = response_json(listed).await;
        assert_eq!(records.len(), 2);
    }

    #[tokio::test]
    async fn http_build_submit_creates_pr() {
        let forge = Arc::new(FakeForge::new());
        forge.put_build_base(build_base());
        let plane = Arc::new(ControlPlane::new(
            forge.clone(),
            ControlPlaneConfig::default(),
        ));
        plane
            .register_worker("builder", "builder-token-123", WorkerLimits::default())
            .unwrap();
        let task_id = plane
            .enqueue_build(
                "Zli-UoA/zoo2",
                "main",
                "Implement feature",
                "Details",
                None,
                Some("code"),
            )
            .unwrap();
        let app = router(plane);
        let next = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/next")
                    .header(header::AUTHORIZATION, "Bearer builder-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let envelope: zli_factory_worker::NextTaskResponse = response_json(next).await;
        let task = envelope.task.unwrap();
        assert_eq!(task.task_kind, "build");
        let submit = zli_factory_worker::SubmitBuildRequest {
            task_id: task_id.clone(),
            fencing_token: task.fencing_token,
            result_json: r#"{"summary":"implemented"}"#.to_string(),
            changes: vec![zli_factory_worker::FileChange {
                path: "crates/app/src/lib.rs".to_string(),
                status: "M".to_string(),
                content_base64: Some(
                    base64::engine::general_purpose::STANDARD
                        .encode("pub fn value() -> i32 { 2 }\n"),
                ),
            }],
            harness: Some("opencode".to_string()),
            harness_version: Some("2.5.1".to_string()),
            model: Some("deepseek-v4.1-flash".to_string()),
        };
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/submit-build")
                    .header(header::AUTHORIZATION, "Bearer builder-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&submit).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response: zli_factory_worker::BuildSubmitResponse = response_json(response).await;
        assert_eq!(response.status, "pr_created");
        assert_eq!(response.pull_request, Some(100));
        assert_eq!(forge.created_pull_requests().len(), 1);
    }

    #[tokio::test]
    async fn http_next_task_filters_by_kind_and_rejects_invalid_kind() {
        let forge = Arc::new(FakeForge::new());
        forge.put_build_base(build_base());
        forge.put_review(review());
        let plane = Arc::new(ControlPlane::new(forge, ControlPlaneConfig::default()));
        plane
            .register_worker(
                "alice",
                "alice-token-123",
                WorkerLimits {
                    max_concurrent: 2,
                    max_tasks_per_day: 5,
                },
            )
            .unwrap();
        let build_task_id = plane
            .enqueue_build(
                "Zli-UoA/zoo2",
                "main",
                "Implement feature",
                "Details",
                None,
                Some("code"),
            )
            .unwrap();
        let review_task_id = plane.enqueue_review("Zli-UoA/zoo2", 42).unwrap();
        let app = router(plane);

        let invalid = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/next")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"kind":"fix"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        let error: zli_factory_worker::ApiError = response_json(invalid).await;
        assert_eq!(error.code, "invalid_request");

        let review_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/next")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"kind":"review"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(review_response.status(), StatusCode::OK);
        let review_envelope: zli_factory_worker::NextTaskResponse =
            response_json(review_response).await;
        let review_task = review_envelope.task.expect("review task");
        assert_eq!(review_task.task_id, review_task_id);
        assert_eq!(review_task.task_kind, "review");

        let build_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/next")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"kind":"build"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(build_response.status(), StatusCode::OK);
        let build_envelope: zli_factory_worker::NextTaskResponse =
            response_json(build_response).await;
        let build_task = build_envelope.task.expect("build task");
        assert_eq!(build_task.task_id, build_task_id);
        assert_eq!(build_task.task_kind, "build");
    }

    #[tokio::test]
    async fn admin_results_endpoint_returns_recorded_reviews() {
        let forge = Arc::new(FakeForge::new());
        forge.put_review(review());
        let plane = Arc::new(ControlPlane::new(forge, ControlPlaneConfig::default()));
        plane
            .register_worker("alice", "alice-token-123", WorkerLimits::default())
            .unwrap();
        let task_id = plane.enqueue_review("Zli-UoA/zoo2", 42).unwrap();
        let app = router_with_options(
            plane.clone(),
            HttpOptions {
                github_webhook_secret: None,
                admin_token: Some("admin-token-value".to_string()),
            },
        );
        let next = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/next")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let envelope: zli_factory_worker::NextTaskResponse = response_json(next).await;
        let task = envelope.task.unwrap();
        let submit = SubmitRequest {
            task_id: task_id.clone(),
            fencing_token: task.fencing_token,
            result_json: r#"{"verdict":"pass","summary":"ok","findings":[]}"#.to_string(),
            harness: Some("opencode".to_string()),
            harness_version: Some("2.5.1".to_string()),
            model: Some("deepseek-v4.1-flash".to_string()),
        };
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/submit")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&submit).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/results?repo=Zli-UoA%2Fzoo2&pull_request=42")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        let results = app
            .oneshot(
                Request::builder()
                    .uri("/api/admin/results?repo=Zli-UoA%2Fzoo2&pull_request=42")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(results.status(), StatusCode::OK);
        let records: Vec<crate::control_plane::ReviewRecord> = response_json(results).await;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].task_id, task_id);
        assert_eq!(records[0].harness.as_deref(), Some("opencode"));
        assert_eq!(records[0].model.as_deref(), Some("deepseek-v4.1-flash"));
        assert!(records[0].result_json.contains("\"pass\""));
    }

    #[tokio::test]
    async fn http_release_fail_and_admin_cancel_handlers() {
        let forge = Arc::new(FakeForge::new());
        forge.put_build_base(build_base());
        let plane = Arc::new(ControlPlane::new(
            forge.clone(),
            ControlPlaneConfig::default(),
        ));
        plane
            .register_worker("builder", "builder-token-123", WorkerLimits::default())
            .unwrap();
        let task_a = plane
            .enqueue_build("Zli-UoA/zoo2", "main", "A", "Body A", Some(1), Some("code"))
            .unwrap();
        let task_b = plane
            .enqueue_build("Zli-UoA/zoo2", "main", "B", "Body B", Some(2), Some("code"))
            .unwrap();
        let task_c = plane
            .enqueue_build("Zli-UoA/zoo2", "main", "C", "Body C", Some(3), Some("code"))
            .unwrap();
        let app = router_with_options(
            plane.clone(),
            HttpOptions {
                github_webhook_secret: None,
                admin_token: Some("admin-token-value".to_string()),
            },
        );

        let envelope_a = plane.next_task("builder-token-123").unwrap().unwrap();
        assert_eq!(envelope_a.task_id, task_a);
        let release_body = serde_json::json!({
            "task_id": task_a,
            "fencing_token": envelope_a.fencing_token
        });
        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/release")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(release_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        let released = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/release")
                    .header(header::AUTHORIZATION, "Bearer builder-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(release_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(released.status(), StatusCode::OK);
        let released: zli_factory_worker::TaskActionResponse = response_json(released).await;
        assert_eq!(released.status, "queued");

        let envelope_b = plane.next_task("builder-token-123").unwrap().unwrap();
        assert_eq!(envelope_b.task_id, task_b);
        let fail_body = serde_json::json!({
            "task_id": task_b,
            "fencing_token": envelope_b.fencing_token + 1
        });
        let conflict = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/fail")
                    .header(header::AUTHORIZATION, "Bearer builder-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(fail_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);

        let fail_body = serde_json::json!({
            "task_id": task_b,
            "fencing_token": envelope_b.fencing_token
        });
        let failed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/fail")
                    .header(header::AUTHORIZATION, "Bearer builder-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(fail_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(failed.status(), StatusCode::OK);
        let failed: zli_factory_worker::TaskActionResponse = response_json(failed).await;
        assert_eq!(failed.status, "failed");

        let cancel_denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/tasks/cancel")
                    .header(header::AUTHORIZATION, "Bearer builder-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"task_id": task_c}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cancel_denied.status(), StatusCode::UNAUTHORIZED);

        let cancelled = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/tasks/cancel")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"task_id": task_c}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cancelled.status(), StatusCode::OK);
        let cancelled: zli_factory_worker::TaskActionResponse = response_json(cancelled).await;
        assert_eq!(cancelled.status, "cancelled");

        let status = plane.worker_status("builder-token-123").unwrap();
        assert_eq!(status.active_tasks, 0);
        assert_eq!(status.queued_tasks, 1);
        let records = plane.build_records(Some("Zli-UoA/zoo2"));
        assert_eq!(records.len(), 3);
        assert_eq!(
            records
                .iter()
                .find(|record| record.task_id == task_a)
                .unwrap()
                .status,
            "queued"
        );
        assert_eq!(
            records
                .iter()
                .find(|record| record.task_id == task_b)
                .unwrap()
                .status,
            "failed"
        );
        assert_eq!(
            records
                .iter()
                .find(|record| record.task_id == task_c)
                .unwrap()
                .status,
            "cancelled"
        );
    }

    struct BlockingForge;

    impl crate::forge::Forge for BlockingForge {
        fn fetch_review(
            &self,
            _repo: &str,
            _pull_request: u64,
        ) -> Result<ForgeReview, crate::forge::ForgeError> {
            Err(crate::forge::ForgeError("unused".to_string()))
        }

        fn post_review(
            &self,
            _repo: &str,
            _pull_request: u64,
            _head_sha: &str,
            _publication: &crate::publication::ReviewPublication,
        ) -> Result<crate::forge::PostedReview, crate::forge::ForgeError> {
            Err(crate::forge::ForgeError("unused".to_string()))
        }

        fn fetch_sweep_snapshot(
            &self,
            repo: &str,
        ) -> Result<SweepSnapshot, crate::forge::ForgeError> {
            // debug ビルドの reqwest::blocking は非同期ランタイム内で panic するため、
            // ハンドラが blocking スレッドへ逃がしていることをここで確認する。
            let _client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_millis(10))
                .build()
                .map_err(|_| crate::forge::ForgeError("client build failed".to_string()))?;
            Ok(SweepSnapshot {
                repo: repo.to_string(),
                default_branch: "main".to_string(),
                main_sha: "a".repeat(40),
                main_checks: Vec::new(),
                pull_requests: Vec::new(),
                issues: Vec::new(),
            })
        }

        fn create_issue(
            &self,
            _repo: &str,
            _issue: &crate::forge::NewSweepIssue,
        ) -> Result<crate::forge::CreatedSweepIssue, crate::forge::ForgeError> {
            Err(crate::forge::ForgeError("unused".to_string()))
        }

        fn comment_issue(
            &self,
            _repo: &str,
            _issue_number: u64,
            _body: &str,
        ) -> Result<crate::forge::CreatedSweepComment, crate::forge::ForgeError> {
            Err(crate::forge::ForgeError("unused".to_string()))
        }
    }

    #[tokio::test]
    async fn admin_sweep_runs_blocking_forge_off_async_runtime() {
        let plane = Arc::new(ControlPlane::new(
            Arc::new(BlockingForge),
            ControlPlaneConfig::default(),
        ));
        let app = router_with_options(
            plane,
            HttpOptions {
                github_webhook_secret: None,
                admin_token: Some("admin-token-value".to_string()),
            },
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/sweep")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"repo":"Zli-UoA/zoo2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let report: crate::control_plane::SweepReport = response_json(response).await;
        assert!(report.detected.is_empty());
    }

    #[tokio::test]
    async fn admin_task_cancel_endpoints_cancel_tasks_and_reject_submits() {
        let forge = Arc::new(FakeForge::new());
        forge.put_review(review());
        forge.put_build_base(build_base());
        let plane = Arc::new(ControlPlane::new(
            forge.clone(),
            ControlPlaneConfig::default(),
        ));
        plane
            .register_worker("alice", "alice-token-123", WorkerLimits::default())
            .unwrap();
        let build_id = plane
            .enqueue_build(
                "Zli-UoA/zoo2",
                "main",
                "Queued build",
                "body",
                None,
                Some("code"),
            )
            .unwrap();
        let review_id = plane.enqueue_review("Zli-UoA/zoo2", 42).unwrap();
        let app = router_with_options(
            plane.clone(),
            HttpOptions {
                github_webhook_secret: None,
                admin_token: Some("admin-token-value".to_string()),
            },
        );

        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/tasks/cancel")
                    .header(header::AUTHORIZATION, "Bearer wrong-admin")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "task_id": build_id }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        // 先に積んだ build を claim して running にし、review は queued のまま残す
        let next = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/next")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let envelope: zli_factory_worker::NextTaskResponse = response_json(next).await;
        let claimed = envelope.task.expect("task");
        assert_eq!(claimed.task_id, build_id);

        // 認証不要の router では admin API 自体が無効
        let disabled = router(plane.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/tasks/cancel")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "task_id": review_id }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(disabled.status(), StatusCode::NOT_FOUND);

        // running build を JSON エンドポイントでキャンセル
        let cancelled = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/tasks/cancel")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "task_id": build_id }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cancelled.status(), StatusCode::OK);
        let cancelled: zli_factory_worker::CancelTaskResponse = response_json(cancelled).await;
        assert_eq!(cancelled.task_id, build_id);
        assert_eq!(cancelled.status, "cancelled");

        // queued review を path エンドポイントでキャンセル
        let cancelled_review = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/admin/tasks/{review_id}/cancel"))
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cancelled_review.status(), StatusCode::OK);
        let cancelled_review: zli_factory_worker::CancelTaskResponse =
            response_json(cancelled_review).await;
        assert_eq!(cancelled_review.task_id, review_id);
        assert_eq!(cancelled_review.status, "cancelled");

        // 再送は成功し、未知のタスクは 404
        let repeated = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/tasks/cancel")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "task_id": build_id }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(repeated.status(), StatusCode::OK);
        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/tasks/cancel")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"task_id":"task-missing"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // キャンセル済み build の submit は 409 で拒否され PR を作らない
        let submit_build = zli_factory_worker::SubmitBuildRequest {
            task_id: build_id.clone(),
            fencing_token: claimed.fencing_token,
            result_json: r#"{"summary":"implemented"}"#.to_string(),
            changes: vec![zli_factory_worker::FileChange {
                path: "crates/app/src/lib.rs".to_string(),
                status: "M".to_string(),
                content_base64: Some(
                    base64::engine::general_purpose::STANDARD
                        .encode("pub fn value() -> i32 { 2 }\n"),
                ),
            }],
            harness: Some("opencode".to_string()),
            harness_version: None,
            model: None,
        };
        let rejected_build = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/submit-build")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&submit_build).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected_build.status(), StatusCode::CONFLICT);
        let error: zli_factory_worker::ApiError = response_json(rejected_build).await;
        assert_eq!(error.code, "task_cancelled");
        assert!(forge.created_pull_requests().is_empty());

        // キャンセル済み review の submit は拒否され投稿しない
        let submit_review = SubmitRequest {
            task_id: review_id.clone(),
            fencing_token: 1,
            result_json: r#"{"verdict":"pass","summary":"ok","findings":[]}"#.to_string(),
            harness: Some("opencode".to_string()),
            harness_version: None,
            model: None,
        };
        let rejected_review = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks/submit")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&submit_review).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected_review.status(), StatusCode::CONFLICT);
        let error: zli_factory_worker::ApiError = response_json(rejected_review).await;
        assert_eq!(error.code, "task_cancelled");
        assert!(forge.posts().is_empty());
        assert!(plane
            .audit_events()
            .iter()
            .any(|event| event.kind == "task_cancelled"));
    }

    #[tokio::test]
    async fn issues_webhook_closed_and_unlabeled_cancel_unexecuted_build_tasks() {
        let forge = Arc::new(FakeForge::new());
        forge.put_build_base(build_base());
        let plane = Arc::new(ControlPlane::new(forge, ControlPlaneConfig::default()));
        let closed_task = plane
            .enqueue_build(
                "Zli-UoA/zoo2",
                "main",
                "Closed issue",
                "body",
                Some(61),
                Some("code"),
            )
            .unwrap();
        let unlabeled_task = plane
            .enqueue_build(
                "Zli-UoA/zoo2",
                "main",
                "Unlabeled issue",
                "body",
                Some(62),
                Some("code"),
            )
            .unwrap();
        let kept_task = plane
            .enqueue_build(
                "Zli-UoA/zoo2",
                "main",
                "Still approved",
                "body",
                Some(63),
                Some("code"),
            )
            .unwrap();
        let app = router_with_options(
            plane.clone(),
            HttpOptions {
                github_webhook_secret: Some("webhook-secret-value".to_string()),
                admin_token: None,
            },
        );
        for (payload, expected_task) in [
            (
                serde_json::json!({
                    "action": "closed",
                    "repository": {"full_name": "Zli-UoA/zoo2"},
                    "issue": {"number": 61, "state": "closed"}
                }),
                &closed_task,
            ),
            (
                serde_json::json!({
                    "action": "unlabeled",
                    "label": {"name": "plan: approved"},
                    "repository": {"full_name": "Zli-UoA/zoo2"},
                    "issue": {"number": 62, "state": "open"}
                }),
                &unlabeled_task,
            ),
        ] {
            let body = serde_json::to_vec(&payload).unwrap();
            let signature = sign_webhook("webhook-secret-value", &body);
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/hooks/github")
                        .header("x-github-event", "issues")
                        .header("x-hub-signature-256", signature)
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let body: serde_json::Value = response_json(response).await;
            let cancelled = body["cancelled_task_ids"].as_array().unwrap();
            assert_eq!(cancelled.len(), 1);
            assert_eq!(cancelled[0].as_str(), Some(expected_task.as_str()));
        }
        let records = plane.build_records(Some("Zli-UoA/zoo2"));
        let status_of = |task_id: &str| {
            records
                .iter()
                .find(|record| record.task_id == task_id)
                .unwrap()
                .status
                .clone()
        };
        assert_eq!(status_of(&closed_task), "cancelled");
        assert_eq!(status_of(&unlabeled_task), "cancelled");
        assert_eq!(status_of(&kept_task), "queued");
    }

    #[tokio::test]
    async fn admin_metrics_endpoint_requires_admin_and_filters_by_repo() {
        let forge = Arc::new(FakeForge::new());
        forge.put_review(review());
        let mut other_review = review();
        other_review.repo = "Zli-UoA/other".to_string();
        other_review.pull_request = 7;
        forge.put_review(other_review);
        let plane = Arc::new(ControlPlane::new(forge, ControlPlaneConfig::default()));
        plane.enqueue_review("Zli-UoA/zoo2", 42).unwrap();
        plane.enqueue_review("Zli-UoA/other", 7).unwrap();

        let disabled = router(plane.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/admin/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(disabled.status(), StatusCode::NOT_FOUND);

        let app = router_with_options(
            plane.clone(),
            HttpOptions {
                github_webhook_secret: None,
                admin_token: Some("admin-token-value".to_string()),
            },
        );

        let unauthorized = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        let error: zli_factory_worker::ApiError = response_json(unauthorized).await;
        assert_eq!(error.code, "unauthorized");

        let wrong_token = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/metrics")
                    .header(header::AUTHORIZATION, "Bearer wrong-admin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_token.status(), StatusCode::UNAUTHORIZED);

        let all = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/metrics")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(all.status(), StatusCode::OK);
        let all: crate::control_plane::MetricsReport = response_json(all).await;
        assert_eq!(all.repo, None);
        assert_eq!(
            all.ci_failures,
            crate::control_plane::CiFailureMetrics::default()
        );
        assert_eq!(all.reverts, crate::control_plane::RevertMetrics::default());
        assert_eq!(
            all.human_intervention,
            crate::control_plane::HumanInterventionMetrics::default()
        );
        let all_json = serde_json::to_value(&all).unwrap();
        assert!(all_json.get("ci_failures").is_some());
        assert!(all_json.get("reverts").is_some());
        assert!(all_json.get("human_intervention").is_some());
        assert_eq!(all.queue.queued, 2);
        assert_eq!(
            all.queue.waiting_reasons.get("no_eligible_worker"),
            Some(&2)
        );
        let all_audit = all.audit_events;
        assert!(all_audit > 0);

        let filtered = app
            .oneshot(
                Request::builder()
                    .uri("/api/admin/metrics?repo=Zli-UoA%2Fzoo2")
                    .header(header::AUTHORIZATION, "Bearer admin-token-value")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(filtered.status(), StatusCode::OK);
        let filtered: crate::control_plane::MetricsReport = response_json(filtered).await;
        assert_eq!(filtered.repo.as_deref(), Some("Zli-UoA/zoo2"));
        assert_eq!(
            filtered.ci_failures,
            crate::control_plane::CiFailureMetrics::default()
        );
        assert_eq!(
            filtered.reverts,
            crate::control_plane::RevertMetrics::default()
        );
        assert_eq!(
            filtered.human_intervention,
            crate::control_plane::HumanInterventionMetrics::default()
        );
        assert_eq!(filtered.queue.queued, 1);
        assert_eq!(
            filtered.queue.waiting_reasons.get("no_eligible_worker"),
            Some(&1)
        );
        assert!(filtered.audit_events > 0);
        assert!(filtered.audit_events < all_audit);
    }

    #[tokio::test]
    async fn http_feedback_endpoint_works_without_admin_and_returns_issue() {
        let forge = Arc::new(FakeForge::new());
        let plane = Arc::new(ControlPlane::new(
            forge.clone(),
            ControlPlaneConfig::default(),
        ));
        plane
            .register_worker("alice", "alice-token-123", WorkerLimits::default())
            .unwrap();
        // admin 無効のデフォルト router でも利用できる
        let app = router(plane);
        let request_body = r#"{
            "repo":"Zli-UoA/zoo2",
            "category":"question",
            "title":"使い方を教えてください",
            "body":"フィードバックの送り方は？",
            "harness":"opencode",
            "model":"deepseek-v4.1-flash"
        }"#;

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/feedback")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(request_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response: zli_factory_worker::FeedbackSubmitResponse = response_json(response).await;
        assert_eq!(response.repo, "Zli-UoA/zoo2");
        assert_eq!(response.category, "question");
        assert!(!response.duplicate);
        let issues = forge.created_issues();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].number, response.issue_number);
        assert_eq!(issues[0].title, "[feedback] 使い方を教えてください");
        assert!(issues[0].body.contains("<!-- zli-factory-feedback:"));
        assert!(issues[0].body.contains("`question`"));
        assert!(issues[0].body.contains("`opencode`"));
        assert!(issues[0].body.contains("`deepseek-v4.1-flash`"));
        assert!(!issues[0].body.contains("alice-token-123"));
        assert!(!issues[0].body.contains("worker-1"));

        let duplicate = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/feedback")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(request_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(duplicate.status(), StatusCode::OK);
        let duplicate: zli_factory_worker::FeedbackSubmitResponse = response_json(duplicate).await;
        assert!(duplicate.duplicate);
        assert_eq!(duplicate.issue_number, response.issue_number);
        assert_eq!(forge.created_issues().len(), 1);
    }

    #[tokio::test]
    async fn http_feedback_endpoint_rejects_bad_token_and_hides_secret_values() {
        let forge = Arc::new(FakeForge::new());
        let plane = Arc::new(ControlPlane::new(
            forge.clone(),
            ControlPlaneConfig::default(),
        ));
        plane
            .register_worker("alice", "alice-token-123", WorkerLimits::default())
            .unwrap();
        let app = router(plane);
        let body = r#"{
            "repo":"Zli-UoA/zoo2",
            "category":"bug",
            "title":"バグ",
            "body":"本文"
        }"#;

        let unauthorized = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/feedback")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let wrong_token = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/feedback")
                    .header(header::AUTHORIZATION, "Bearer wrong-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_token.status(), StatusCode::UNAUTHORIZED);

        let secret = format!("ghp_{}", "A".repeat(36));
        let secret_body = serde_json::json!({
            "repo": "Zli-UoA/zoo2",
            "category": "bug",
            "title": "バグ",
            "body": format!("秘密 {secret} を含む")
        });
        let rejected = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/feedback")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(secret_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let bytes = axum::body::to_bytes(rejected.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("secret detected"));
        assert!(text.contains("github-token"));
        assert!(!text.contains(&secret));
        assert!(forge.created_issues().is_empty());

        let worker_token_body = serde_json::json!({
            "repo": "Zli-UoA/zoo2",
            "category": "bug",
            "title": "バグ",
            "body": "alice-token-123 を本文に含む"
        });
        let rejected = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/feedback")
                    .header(header::AUTHORIZATION, "Bearer alice-token-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(worker_token_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let bytes = axum::body::to_bytes(rejected.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("known-auth-secret"));
        assert!(!text.contains("alice-token-123"));
        assert!(forge.created_issues().is_empty());
    }
}
