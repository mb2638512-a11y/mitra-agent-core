//! Rust-native OmniContent capability for MITRA.
pub mod captions;
pub mod gemini;
pub mod media;
pub mod media_processing;
pub mod pipeline;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    SqlitePool,
};
use std::{
    net::IpAddr,
    path::PathBuf,
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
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
    #[error("database error: {0}")]
    Database(String),
    #[error("content provider error: {0}")]
    Provider(String),
    #[error("media acquisition error: {0}")]
    Media(String),
}

#[derive(Clone)]
pub struct AppState {
    pool: SqlitePool,
    media_root: PathBuf,
}

impl AppState {
    /// Open a SQLite database. Use sqlite::memory: for isolated tests.
    pub async fn open(database_url: &str) -> Result<Self, AgentError> {
        Self::open_with_media_root(database_url, "data/media").await
    }

    pub async fn open_with_media_root(
        database_url: &str,
        media_root: impl Into<PathBuf>,
    ) -> Result<Self, AgentError> {
        let options = SqliteConnectOptions::from_str(database_url)
            .map_err(|error| AgentError::Database(error.to_string()))?
            .create_if_missing(true);
        let max_connections = if database_url.contains(":memory:") {
            1
        } else {
            5
        };
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_with(options)
            .await
            .map_err(|error| AgentError::Database(error.to_string()))?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS content_jobs (
                id TEXT PRIMARY KEY NOT NULL,
                created_at_unix INTEGER NOT NULL,
                payload TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .map_err(|error| AgentError::Database(error.to_string()))?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS content_media (
                id TEXT PRIMARY KEY NOT NULL,
                job_id TEXT NOT NULL,
                storage_path TEXT NOT NULL,
                content_type TEXT NOT NULL,
                bytes INTEGER NOT NULL,
                created_at_unix INTEGER NOT NULL,
                FOREIGN KEY(job_id) REFERENCES content_jobs(id)
            )",
        )
        .execute(&pool)
        .await
        .map_err(|error| AgentError::Database(error.to_string()))?;
        Ok(Self {
            pool,
            media_root: media_root.into(),
        })
    }

    pub async fn create_job(&self, request: AtomizeRequest) -> Result<ContentJob, AgentError> {
        validate_source_url(&request.source_url)?;
        if request.outputs.is_empty() {
            return Err(AgentError::InvalidUrl(
                "at least one output type is required".into(),
            ));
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
        let payload =
            serde_json::to_string(&job).map_err(|error| AgentError::Database(error.to_string()))?;
        sqlx::query("INSERT INTO content_jobs (id, created_at_unix, payload) VALUES (?, ?, ?)")
            .bind(job.id.to_string())
            .bind(job.created_at_unix as i64)
            .bind(payload)
            .execute(&self.pool)
            .await
            .map_err(|error| AgentError::Database(error.to_string()))?;
        Ok(job)
    }

    pub async fn get_job(&self, id: Uuid) -> Result<ContentJob, AgentError> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT payload FROM content_jobs WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(&self.pool)
                .await
                .map_err(|error| AgentError::Database(error.to_string()))?;
        let (payload,) = row.ok_or(AgentError::NotFound)?;
        serde_json::from_str(&payload).map_err(|error| AgentError::Database(error.to_string()))
    }

    pub async fn list_jobs(&self) -> Result<Vec<ContentJob>, AgentError> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT payload FROM content_jobs ORDER BY created_at_unix DESC")
                .fetch_all(&self.pool)
                .await
                .map_err(|error| AgentError::Database(error.to_string()))?;
        rows.into_iter()
            .map(|(payload,)| {
                serde_json::from_str(&payload)
                    .map_err(|error| AgentError::Database(error.to_string()))
            })
            .collect()
    }

    pub async fn download_source(&self, id: Uuid) -> Result<MediaRecord, AgentError> {
        let job = self.get_job(id).await?;
        if job.status != JobStatus::Queued {
            return Err(AgentError::InvalidTransition);
        }
        self.transition(id, JobStatus::Downloading).await?;
        let downloader = crate::media::MediaDownloader::new(self.media_root.clone());
        let downloaded = match downloader.download(&job.source_url).await {
            Ok(media) => media,
            Err(error) => {
                let _ = self.transition(id, JobStatus::Failed).await;
                return Err(AgentError::Media(error.to_string()));
            }
        };
        let record = MediaRecord {
            id: downloaded.id,
            job_id: id,
            content_type: downloaded.content_type,
            bytes: downloaded.bytes,
        };
        let result = sqlx::query(
            "INSERT INTO content_media (id, job_id, storage_path, content_type, bytes, created_at_unix) VALUES (?, ?, ?, ?, ?, ?)"
        )
        .bind(record.id.to_string())
        .bind(id.to_string())
        .bind(downloaded.path.to_string_lossy().to_string())
        .bind(&record.content_type)
        .bind(record.bytes as i64)
        .bind(unix_now() as i64)
        .execute(&self.pool).await;
        if let Err(error) = result {
            let _ = tokio::fs::remove_file(downloaded.path).await;
            let _ = self.transition(id, JobStatus::Failed).await;
            return Err(AgentError::Database(error.to_string()));
        }
        Ok(record)
    }

    pub async fn transcribe_source(
        &self,
        id: Uuid,
    ) -> Result<crate::pipeline::VideoAnalysis, AgentError> {
        let job = self.get_job(id).await?;
        if job.status != JobStatus::Downloading {
            return Err(AgentError::InvalidTransition);
        }
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT storage_path, content_type FROM content_media WHERE job_id = ? ORDER BY created_at_unix DESC LIMIT 1"
        ).bind(id.to_string()).fetch_optional(&self.pool).await
            .map_err(|error| AgentError::Database(error.to_string()))?;
        let (stored_path, content_type) = row.ok_or(AgentError::NotFound)?;
        if !content_type.starts_with("video/") && !content_type.starts_with("audio/") {
            return Err(AgentError::Media(
                "stored source is not an audio/video media type".into(),
            ));
        }
        let generator = crate::gemini::GeminiClient::from_env()
            .map_err(|error| AgentError::Provider(error.to_string()))?;
        let ffmpeg = std::env::var("MITRA_FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".to_owned());
        let processor =
            crate::media_processing::FfmpegProcessor::new(self.media_root.clone(), ffmpeg);
        let source_path = PathBuf::from(stored_path);
        let audio_path = processor
            .extract_speech_audio(&source_path)
            .await
            .map_err(|error| AgentError::Media(error.to_string()))?;
        let result = generator
            .transcribe_audio(&audio_path, &job.language)
            .await
            .map_err(|error| AgentError::Provider(error.to_string()));
        let _ = tokio::fs::remove_file(audio_path).await;
        result
    }

    pub async fn generate_from_context(
        &self,
        id: Uuid,
        source_context: &str,
    ) -> Result<ContentJob, AgentError> {
        if source_context.trim().is_empty() {
            return Err(AgentError::InvalidUrl(
                "source_context cannot be empty".into(),
            ));
        }
        let job = self.get_job(id).await?;
        if job.status != JobStatus::Queued && job.status != JobStatus::Downloading {
            return Err(AgentError::InvalidTransition);
        }
        let generator = crate::gemini::GeminiClient::from_env()
            .map_err(|error| AgentError::Provider(error.to_string()))?;
        self.transition(id, JobStatus::Analyzing).await?;
        let analysis = match crate::pipeline::ContentGenerator::analyze(
            &generator,
            &job,
            source_context,
        )
        .await
        {
            Ok(analysis) => analysis,
            Err(error) => {
                let _ = self.transition(id, JobStatus::Failed).await;
                return Err(AgentError::Provider(error.to_string()));
            }
        };
        self.transition(id, JobStatus::GeneratingAssets).await?;
        let generated =
            match crate::pipeline::ContentGenerator::generate(&generator, &job, &analysis).await {
                Ok(generated) => generated,
                Err(error) => {
                    let _ = self.transition(id, JobStatus::Failed).await;
                    return Err(AgentError::Provider(error.to_string()));
                }
            };
        self.save_generated_assets(id, generated.assets).await
    }

    pub async fn render_source_clips(
        &self,
        id: Uuid,
        transcript: Vec<crate::pipeline::TranscriptSegment>,
    ) -> Result<Vec<RenderedClipRecord>, AgentError> {
        let job = self.get_job(id).await?;
        if job.status != JobStatus::Downloading || transcript.is_empty() || transcript.len() > 5000
        {
            return Err(AgentError::InvalidTransition);
        }
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT storage_path FROM content_media WHERE job_id = ? AND content_type LIKE 'video/%' ORDER BY created_at_unix ASC, rowid ASC LIMIT 1"
        ).bind(id.to_string()).fetch_optional(&self.pool).await
            .map_err(|error| AgentError::Database(error.to_string()))?;
        let (stored_path,) = row.ok_or(AgentError::NotFound)?;
        let duration_ms = transcript.iter().map(|segment| segment.end_ms).max();
        let analysis = crate::pipeline::VideoAnalysis {
            title: None,
            description: None,
            duration_ms,
            transcript,
            language: job.language.clone(),
        };
        let generator = crate::gemini::GeminiClient::from_env()
            .map_err(|error| AgentError::Provider(error.to_string()))?;
        let windows = generator
            .suggest_clip_windows(&analysis)
            .await
            .map_err(|error| AgentError::Provider(error.to_string()))?;
        let ffmpeg = std::env::var("MITRA_FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".to_owned());
        let processor =
            crate::media_processing::FfmpegProcessor::new(self.media_root.clone(), ffmpeg);
        let source_path = PathBuf::from(stored_path);
        let rendered = processor
            .render_clips(&source_path, &windows)
            .await
            .map_err(|error| AgentError::Media(error.to_string()))?;

        let mut transaction = match self.pool.begin().await {
            Ok(transaction) => transaction,
            Err(error) => {
                for item in &rendered {
                    let _ = tokio::fs::remove_file(&item.path).await;
                }
                return Err(AgentError::Database(error.to_string()));
            }
        };
        let mut records = Vec::with_capacity(rendered.len());
        for clip in &rendered {
            let record = RenderedClipRecord {
                id: clip.id,
                job_id: id,
                title: clip.title.clone(),
                start_ms: clip.start_ms,
                end_ms: clip.end_ms,
                bytes: clip.bytes,
            };
            let result = sqlx::query(
                "INSERT INTO content_media (id, job_id, storage_path, content_type, bytes, created_at_unix) VALUES (?, ?, ?, ?, ?, ?)"
            )
            .bind(record.id.to_string())
            .bind(id.to_string())
            .bind(clip.path.to_string_lossy().to_string())
            .bind("video/mp4")
            .bind(record.bytes as i64)
            .bind(unix_now() as i64)
            .execute(&mut *transaction).await;
            if let Err(error) = result {
                let _ = transaction.rollback().await;
                for item in &rendered {
                    let _ = tokio::fs::remove_file(&item.path).await;
                }
                return Err(AgentError::Database(error.to_string()));
            }
            records.push(record);
        }
        if let Err(error) = transaction.commit().await {
            for item in &rendered {
                let _ = tokio::fs::remove_file(&item.path).await;
            }
            return Err(AgentError::Database(error.to_string()));
        }
        Ok(records)
    }

    pub async fn get_media_path(&self, id: Uuid) -> Result<PathBuf, AgentError> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT storage_path FROM content_media WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(&self.pool)
                .await
                .map_err(|error| AgentError::Database(error.to_string()))?;
        row.map(|(path,)| PathBuf::from(path))
            .ok_or(AgentError::NotFound)
    }

    pub async fn save_generated_assets(
        &self,
        id: Uuid,
        assets: Vec<ContentAsset>,
    ) -> Result<ContentJob, AgentError> {
        let mut job = self.get_job(id).await?;
        if job.status != JobStatus::GeneratingAssets {
            return Err(AgentError::InvalidTransition);
        }
        job.assets = assets;
        job.status = JobStatus::ReadyForReview;
        job.updated_at_unix = unix_now();
        let payload =
            serde_json::to_string(&job).map_err(|error| AgentError::Database(error.to_string()))?;
        let result = sqlx::query("UPDATE content_jobs SET payload = ? WHERE id = ?")
            .bind(payload)
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(|error| AgentError::Database(error.to_string()))?;
        if result.rows_affected() == 0 {
            return Err(AgentError::NotFound);
        }
        Ok(job)
    }

    /// Enforce a forward-only lifecycle and persist every accepted transition.
    pub async fn transition(&self, id: Uuid, next: JobStatus) -> Result<ContentJob, AgentError> {
        let mut job = self.get_job(id).await?;
        let allowed = matches!(
            (&job.status, &next),
            (JobStatus::Queued, JobStatus::Downloading)
                | (JobStatus::Queued, JobStatus::Analyzing)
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
        let payload =
            serde_json::to_string(&job).map_err(|error| AgentError::Database(error.to_string()))?;
        let result = sqlx::query("UPDATE content_jobs SET payload = ? WHERE id = ?")
            .bind(payload)
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(|error| AgentError::Database(error.to_string()))?;
        if result.rows_affected() == 0 {
            return Err(AgentError::NotFound);
        }
        Ok(job)
    }
}

pub fn validate_source_url(raw: &str) -> Result<Url, AgentError> {
    let url = Url::parse(raw).map_err(|error| AgentError::InvalidUrl(error.to_string()))?;
    if url.scheme() != "https" {
        return Err(AgentError::HttpsRequired);
    }
    let host = url
        .host_str()
        .ok_or_else(|| AgentError::InvalidUrl("missing host".into()))?;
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
                || (ip.segments()[0] & 0xfe00) == 0xfc00
                || (ip.segments()[0] & 0xffc0) == 0xfe80
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|v4| is_non_public_ip(IpAddr::V4(v4)))
        }
    }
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
        AgentError::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
        AgentError::Provider(_) | AgentError::Media(_) => StatusCode::BAD_GATEWAY,
    };
    (
        status,
        Json(serde_json::json!({ "error": error.to_string() })),
    )
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({"service":"mitra-omnicontent-agent","runtime":"rust","status":"ok"}))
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

#[derive(Debug, Deserialize)]
pub struct GenerateRequest {
    /// Transcript, captions or text context. This endpoint does not fetch video bytes.
    pub source_context: String,
}

async fn generate_content(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<GenerateRequest>,
) -> Result<Json<ContentJob>, (StatusCode, Json<serde_json::Value>)> {
    state
        .generate_from_context(id, &request.source_context)
        .await
        .map(Json)
        .map_err(api_error)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessResult {
    pub job: ContentJob,
    pub transcript: crate::pipeline::VideoAnalysis,
    pub clips: Vec<RenderedClipRecord>,
    pub clip_warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderClipsRequest {
    pub transcript: Vec<crate::pipeline::TranscriptSegment>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CaptionsRequest {
    pub transcript: Vec<crate::pipeline::TranscriptSegment>,
    #[serde(default = "default_caption_format")]
    pub format: String,
    #[serde(default)]
    pub target_language: Option<String>,
}

fn default_caption_format() -> String {
    "srt".to_owned()
}

#[derive(Debug, Clone, Serialize)]
pub struct CaptionsResponse {
    pub format: String,
    pub language: String,
    pub translated: bool,
    pub content: String,
}

async fn create_captions(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<CaptionsRequest>,
) -> Result<Json<CaptionsResponse>, (StatusCode, Json<serde_json::Value>)> {
    state.get_job(id).await.map_err(api_error)?;
    if request.transcript.is_empty() || request.transcript.len() > 5000 {
        return Err(api_error(AgentError::InvalidUrl(
            "transcript must contain 1 to 5000 segments".into(),
        )));
    }
    let language = request
        .target_language
        .clone()
        .unwrap_or_else(|| "original".to_owned());
    let segments = if let Some(target) = request.target_language.as_deref() {
        let generator = crate::gemini::GeminiClient::from_env()
            .map_err(|error| api_error(AgentError::Provider(error.to_string())))?;
        generator
            .translate_transcript(&request.transcript, target)
            .await
            .map_err(|error| api_error(AgentError::Provider(error.to_string())))?
    } else {
        request.transcript
    };
    let content = match request.format.to_ascii_lowercase().as_str() {
        "srt" => crate::captions::to_srt(&segments),
        "vtt" => crate::captions::to_vtt(&segments),
        _ => {
            return Err(api_error(AgentError::InvalidUrl(
                "format must be srt or vtt".into(),
            )))
        }
    }
    .map_err(|error| api_error(AgentError::InvalidUrl(error)))?;
    Ok(Json(CaptionsResponse {
        format: request.format.to_ascii_lowercase(),
        language,
        translated: request.target_language.is_some(),
        content,
    }))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderedClipRecord {
    pub id: Uuid,
    pub job_id: Uuid,
    pub title: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaRecord {
    pub id: Uuid,
    pub job_id: Uuid,
    pub content_type: String,
    pub bytes: u64,
}

async fn process_content_job(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<ProcessResult>), (StatusCode, Json<serde_json::Value>)> {
    let result = async {
        let job = state.get_job(id).await?;
        if job.status != JobStatus::Queued {
            return Err(AgentError::InvalidTransition);
        }
        state.download_source(id).await?;
        let transcript = match state.transcribe_source(id).await {
            Ok(transcript) => transcript,
            Err(error) => {
                let _ = state.transition(id, JobStatus::Failed).await;
                return Err(error);
            }
        };
        let (clips, clip_warning) = match state
            .render_source_clips(id, transcript.transcript.clone())
            .await
        {
            Ok(clips) => (clips, None),
            Err(error) => (Vec::new(), Some(error.to_string())),
        };
        let source_context = serde_json::to_string(&transcript)
            .map_err(|error| AgentError::Provider(error.to_string()))?;
        let job = state.generate_from_context(id, &source_context).await?;
        Ok(ProcessResult {
            job,
            transcript,
            clips,
            clip_warning,
        })
    }
    .await;
    result
        .map(|processed| (StatusCode::ACCEPTED, Json(processed)))
        .map_err(api_error)
}

async fn render_content_clips(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<RenderClipsRequest>,
) -> Result<(StatusCode, Json<Vec<RenderedClipRecord>>), (StatusCode, Json<serde_json::Value>)> {
    state
        .render_source_clips(id, request.transcript)
        .await
        .map(|clips| (StatusCode::CREATED, Json(clips)))
        .map_err(api_error)
}

async fn transcribe_content_source(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<crate::pipeline::VideoAnalysis>, (StatusCode, Json<serde_json::Value>)> {
    state
        .transcribe_source(id)
        .await
        .map(Json)
        .map_err(api_error)
}

async fn download_content_source(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<MediaRecord>), (StatusCode, Json<serde_json::Value>)> {
    state
        .download_source(id)
        .await
        .map(|media| (StatusCode::CREATED, Json(media)))
        .map_err(api_error)
}

async fn list_content_jobs(
    State(state): State<AppState>,
) -> Result<Json<Vec<ContentJob>>, (StatusCode, Json<serde_json::Value>)> {
    state.list_jobs().await.map(Json).map_err(api_error)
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
        .route("/api/v1/content/:id/generate", post(generate_content))
        .route(
            "/api/v1/content/:id/download",
            post(download_content_source),
        )
        .route(
            "/api/v1/content/:id/transcribe",
            post(transcribe_content_source),
        )
        .route("/api/v1/content/:id/clips", post(render_content_clips))
        .route("/api/v1/content/:id/captions", post(create_captions))
        .route("/api/v1/content/:id/process", post(process_content_job))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_state() -> AppState {
        AppState::open("sqlite::memory:").await.unwrap()
    }

    #[test]
    fn rejects_http_and_loopback_sources() {
        assert!(matches!(
            validate_source_url("http://example.com/v.mp4"),
            Err(AgentError::HttpsRequired)
        ));
        assert!(matches!(
            validate_source_url("https://127.0.0.1/video"),
            Err(AgentError::PrivateHost)
        ));
        assert!(matches!(
            validate_source_url("https://localhost/video"),
            Err(AgentError::PrivateHost)
        ));
    }

    #[test]
    fn accepts_public_https_source() {
        assert!(validate_source_url("https://example.com/video.mp4").is_ok());
    }

    #[tokio::test]
    async fn creates_and_lists_persistent_jobs() {
        let state = test_state().await;
        let job = state
            .create_job(AtomizeRequest {
                source_url: "https://example.com/video.mp4".into(),
                outputs: default_outputs(),
                language: Some("en".into()),
            })
            .await
            .unwrap();
        assert_eq!(job.status, JobStatus::Queued);
        assert_eq!(state.list_jobs().await.unwrap().len(), 1);
        assert_eq!(state.get_job(job.id).await.unwrap().id, job.id);
    }

    #[tokio::test]
    async fn jobs_survive_database_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let database_path = directory.path().join("restart-test.db");
        let database_url = format!("sqlite://{}", database_path.display());

        let job_id = {
            let state = AppState::open(&database_url).await.unwrap();
            let job = state
                .create_job(AtomizeRequest {
                    source_url: "https://example.com/persistent.mp4".into(),
                    outputs: default_outputs(),
                    language: Some("en".into()),
                })
                .await
                .unwrap();
            job.id
        };

        let reopened = AppState::open(&database_url).await.unwrap();
        let restored = reopened.get_job(job_id).await.unwrap();
        assert_eq!(restored.id, job_id);
        assert_eq!(restored.status, JobStatus::Queued);
        assert_eq!(reopened.list_jobs().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn rejects_skipped_pipeline_states() {
        let state = test_state().await;
        let job = state
            .create_job(AtomizeRequest {
                source_url: "https://example.com/video.mp4".into(),
                outputs: default_outputs(),
                language: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            state.transition(job.id, JobStatus::Completed).await,
            Err(AgentError::InvalidTransition)
        ));
    }

    #[tokio::test]
    async fn persists_valid_state_transitions() {
        let state = test_state().await;
        let job = state
            .create_job(AtomizeRequest {
                source_url: "https://example.com/video.mp4".into(),
                outputs: default_outputs(),
                language: None,
            })
            .await
            .unwrap();
        let updated = state
            .transition(job.id, JobStatus::Downloading)
            .await
            .unwrap();
        assert_eq!(updated.status, JobStatus::Downloading);
        assert_eq!(
            state.get_job(job.id).await.unwrap().status,
            JobStatus::Downloading
        );
    }
}
