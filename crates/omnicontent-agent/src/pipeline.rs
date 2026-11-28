//! Provider-independent content pipeline contracts.
//!
//! Concrete AI, media and publishing adapters are intentionally injected by
//! the host. This module never reads secrets or publishes without approval.

use crate::{ContentAsset, ContentJob, JobStatus, OutputKind};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoAnalysis {
    pub title: Option<String>,
    pub description: Option<String>,
    pub duration_ms: Option<u64>,
    pub transcript: Vec<TranscriptSegment>,
    pub language: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratedContent {
    pub job_id: Uuid,
    pub assets: Vec<ContentAsset>,
}

#[derive(Debug, Error)]
pub enum PipelineError {
    #[error("provider is not configured: {0}")]
    ProviderNotConfigured(&'static str),
    #[error("provider operation failed: {0}")]
    Provider(String),
    #[error("requested output was not generated: {0:?}")]
    MissingOutput(OutputKind),
    #[error("publishing requires explicit user approval")]
    ApprovalRequired,
    #[error("content is not ready for publishing")]
    ContentNotReady,
}

/// Implemented by an explicitly configured AI provider (for example Gemini).
/// Implementations must enforce request timeouts and avoid logging secrets.
#[async_trait::async_trait]
pub trait ContentGenerator: Send + Sync {
    async fn analyze(
        &self,
        job: &ContentJob,
        media_reference: &str,
    ) -> Result<VideoAnalysis, PipelineError>;

    async fn generate(
        &self,
        job: &ContentJob,
        analysis: &VideoAnalysis,
    ) -> Result<GeneratedContent, PipelineError>;
}

/// Implemented by an explicitly configured media backend (for example FFmpeg).
#[async_trait::async_trait]
pub trait MediaProcessor: Send + Sync {
    async fn create_short_clips(
        &self,
        job: &ContentJob,
        analysis: &VideoAnalysis,
    ) -> Result<Vec<ContentAsset>, PipelineError>;
}

/// Publishing adapter contract. A concrete adapter must use scoped OAuth,
/// provider-side idempotency and bounded timeouts.
#[async_trait::async_trait]
pub trait Publisher: Send + Sync {
    async fn publish(
        &self,
        asset: &ContentAsset,
        idempotency_key: &str,
    ) -> Result<String, PipelineError>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishApproval {
    pub job_id: Uuid,
    pub approved_asset_kinds: Vec<OutputKind>,
    pub approved: bool,
    pub approved_by: String,
    pub approved_at_unix: u64,
}

pub fn ensure_publish_approval(
    job: &ContentJob,
    approval: Option<&PublishApproval>,
    asset: &ContentAsset,
) -> Result<(), PipelineError> {
    if job.status != JobStatus::ReadyForReview && job.status != JobStatus::Publishing {
        return Err(PipelineError::ContentNotReady);
    }
    let approval = approval.ok_or(PipelineError::ApprovalRequired)?;
    if !approval.approved
        || approval.job_id != job.id
        || approval.approved_by.trim().is_empty()
        || !approval.approved_asset_kinds.contains(&asset.kind)
        || !asset.approved
    {
        return Err(PipelineError::ApprovalRequired);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppState, AtomizeRequest};

    #[tokio::test]
    async fn publishing_requires_matching_explicit_approval() {
        let state = AppState::open("sqlite::memory:").await.unwrap();
        let job = state
            .create_job(AtomizeRequest {
                source_url: "https://example.com/source.mp4".into(),
                outputs: vec![OutputKind::Blog],
                language: None,
            })
            .await
            .unwrap();

        let asset = ContentAsset {
            kind: OutputKind::Blog,
            language: "en".into(),
            body: "Draft article".into(),
            approved: true,
        };

        let mut ready_job = job.clone();
        ready_job.status = JobStatus::ReadyForReview;
        assert!(matches!(
            ensure_publish_approval(&ready_job, None, &asset),
            Err(PipelineError::ApprovalRequired)
        ));

        let approval = PublishApproval {
            job_id: ready_job.id,
            approved_asset_kinds: vec![OutputKind::Blog],
            approved: true,
            approved_by: "user-123".into(),
            approved_at_unix: 1,
        };
        assert!(ensure_publish_approval(&ready_job, Some(&approval), &asset).is_ok());

        let wrong_job_approval = PublishApproval {
            job_id: Uuid::new_v4(),
            ..approval
        };
        assert!(matches!(
            ensure_publish_approval(&ready_job, Some(&wrong_job_approval), &asset),
            Err(PipelineError::ApprovalRequired)
        ));
    }
}
