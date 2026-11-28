//! Rust-native OmniContent capability for MITRA.
//!
//! This crate defines the safe job boundary and HTTP API. Media downloading,
//! AI generation, FFmpeg processing, OAuth publishing and durable storage are
//! separate adapters and must be installed/configured explicitly.

pub mod pipeline;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use tokio::sync::RwLock;
use url::Url;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Downloading,
    Analyzing,
    GeneratingAssets,
    ProcessingClips,
    ReadyForReview,
    Publishing,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AtomizeRequest {
    pub source_url: String,
    #[serde(default = "default_outputs")]
    pub outputs: Vec<OutputKind>,
    #[serde(default)]
    pub language: Option<String>,
}

fn default_outputs() -> Vec<OutputKind> {
    vec![
        OutputKind::Transcript,
        OutputKind::Summary,
        OutputKind::Blog,
        OutputKind::ShortClips,
        OutputKind::LinkedInPost,
        OutputKind::XThread,
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    Transcript,
    Summary,
    Blog,
    ShortClips,
    LinkedInPost,
    XThread,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentAsset {
    pub kind: OutputKind,
    pub language: String,
    pub body: String,
    pub approved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentJob {
    pub id: Uuid,
    pub source_url: String,
    pub status: JobStatus,
    pub requested_outputs: Vec<OutputKind>,
    pub language: String,
    pub assets: Vec<ContentAsset>,
    pub error: Option<String>,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
}

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("source URL is invalid: {0}")]
    InvalidUrl(String),
    #[error("source URL must use HTTPS")]
    HttpsRequired,
    #[error("source host is local or private")]
    PrivateHost,
    #[error("job not found")]
    NotFound,
    #[error("invalid job state transition")]
    InvalidTransition,
}

#[derive(Clone, Default)]
pub struct AppState {
    jobs: Arc<RwLock<HashMap<Uuid, ContentJob>>>,
}

impl AppState {
    pub async fn create_job(&self, request: AtomizeRequest) -> Result<ContentJob, AgentError> {
        validate_source_url(&request.source_url)?;
        if request.outputs.is_empty() {
            return Err(AgentError::InvalidUrl("at least one output type is required".into()));
        }

        let now = unix_now();
        let job = ContentJob {
            id: Uuid::new_v4(),
            source_url: request.source_url,
            status: JobStatus::Queued,
            requested_outputs: request.outputs,
            language: request.language.unwrap_or_else(|| "en".to_owned()),
            assets: Vec::new(),
            error: None,
            created_at_unix: now,
            updated_at_unix: now,
        };
        self.jobs.write().await.insert(job.id, job.clone());
        Ok(job)
    }

    pub async fn get_job(&self, id: Uuid) -> Result<ContentJob, AgentError> {
        self.jobs.read().await.get(&id).cloned().ok_or(AgentError::NotFound)
    }

    pub async fn list_jobs(&self) -> Vec<ContentJob> {
        let mut jobs: Vec<_> = self.jobs.read().await.values().cloned().collect();
        jobs.sort_by_key(|job| std::cmp::Reverse(job.created_at_unix));
        jobs
    }

    /// Enforce an explicit, forward-only pipeline. A worker must call this
    /// method rather than mutating status fields directly.
    pub async fn transition(&self, id: Uuid, next: JobStatus) -> Result<ContentJob, AgentError> {
        let mut jobs = self.jobs.write().await;
        let job = jobs.get_mut(&id).ok_or(AgentError::NotFound)?;
        let allowed = matches!(
            (&job.status, &next),
            (JobStatus::Queued, JobStatus::Downloading)
                | (JobStatus::Downloading, JobStatus::Analyzing)
                | (JobStatus::Analyzing, JobStatus::GeneratingAssets)
                | (JobStatus::GeneratingAssets, JobStatus::ProcessingClips)
                | (JobStatus::ProcessingClips, JobStatus::ReadyForReview)
                | (JobStatus::ReadyForReview, JobStatus::Publishing)
                | (JobStatus::ReadyForReview, JobStatus::Completed)
                | (JobStatus::Publishing, JobStatus::Completed)
                | (_, JobStatus::Failed)
        );
        if !allowed {
            return Err(AgentError::InvalidTransition);
        }
        job.status = next;
        job.updated_at_unix = unix_now();
        Ok(job.clone())
    }
}

pub fn validate_source_url(raw: &str) -> Result<Url, AgentError> {
    let url = Url::parse(raw).map_err(|e| AgentError::InvalidUrl(e.to_string()))?;
    if url.scheme() != "https" {
        return Err(AgentError::HttpsRequired);
    }
    let host = url.host_str().ok_or_else(|| AgentError::InvalidUrl("missing host".into()))?;
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    if normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized == "metadata.google.internal"
    {
        return Err(AgentError::PrivateHost);
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_non_public_ip(ip) {
            return Err(AgentError::PrivateHost);
        }
    }
    Ok(url)
}

fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_unspecified()
                || ip.octets()[0] == 0
                || ip.octets()[0] >= 224
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || is_ipv6_unique_local(ip)
                || is_ipv6_link_local(ip)
                || ip.to_ipv4_mapped().is_some_and(|v4| is_non_public_ip(IpAddr::V4(v4)))
        }
    }
}

fn is_ipv6_unique_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xfe00) == 0xfc00
}

fn is_ipv6_link_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn api_error(error: AgentError) -> (StatusCode, Json<serde_json::Value>) {
    let status = match &error {
        AgentError::NotFound => StatusCode::NOT_FOUND,
        AgentError::InvalidTransition | AgentError::InvalidUrl(_) | AgentError::HttpsRequired => {
            StatusCode::BAD_REQUEST
        }
        AgentError::PrivateHost => StatusCode::FORBIDDEN,
    };
    (status, Json(serde_json::json!({ "error": error.to_string() })))
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "service": "mitra-omnicontent-agent",
        "runtime": "rust",
        "status": "ok"
    }))
}

async fn create_content_job(
    State(state): State<AppState>,
    Json(request): Json<AtomizeRequest>,
) -> Result<(StatusCode, Json<ContentJob>), (StatusCode, Json<serde_json::Value>)> {
    state
        .create_job(request)
        .await
        .map(|job| (StatusCode::ACCEPTED, Json(job)))
        .map_err(api_error)
}

async fn list_content_jobs(State(state): State<AppState>) -> Json<Vec<ContentJob>> {
    Json(state.list_jobs().await)
}

async fn get_content_job(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<ContentJob>, (StatusCode, Json<serde_json::Value>)> {
    state.get_job(id).await.map(Json).map_err(api_error)
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/v1/content/atomize", post(create_content_job))
        .route("/api/v1/content", get(list_content_jobs))
        .route("/api/v1/content/:id", get(get_content_job))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_http_and_loopback_sources() {
        assert!(matches!(validate_source_url("http://example.com/v.mp4"), Err(AgentError::HttpsRequired)));
        assert!(matches!(validate_source_url("https://127.0.0.1/video"), Err(AgentError::PrivateHost)));
        assert!(matches!(validate_source_url("https://localhost/video"), Err(AgentError::PrivateHost)));
    }

    #[test]
    fn accepts_public_https_source() {
        assert!(validate_source_url("https://example.com/video.mp4").is_ok());
    }

    #[tokio::test]
    async fn creates_and_lists_jobs() {
        let state = AppState::default();
        let job = state.create_job(AtomizeRequest {
            source_url: "https://example.com/video.mp4".into(),
            outputs: default_outputs(),
            language: Some("en".into()),
        }).await.unwrap();
        assert_eq!(job.status, JobStatus::Queued);
        assert_eq!(state.list_jobs().await.len(), 1);
        assert_eq!(state.get_job(job.id).await.unwrap().id, job.id);
    }

    #[tokio::test]
    async fn rejects_skipped_pipeline_states() {
        let state = AppState::default();
        let job = state.create_job(AtomizeRequest {
            source_url: "https://example.com/video.mp4".into(),
            outputs: default_outputs(),
            language: None,
        }).await.unwrap();
        assert!(matches!(state.transition(job.id, JobStatus::Completed).await, Err(AgentError::InvalidTransition)));
    }
}
