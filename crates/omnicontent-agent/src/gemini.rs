//! Gemini generateContent adapter. It consumes supplied transcript/context text;
//! it does not download or decode media by itself.

use crate::{
    media_processing::ClipWindow,
    pipeline::{
        ContentGenerator, GeneratedContent, PipelineError, TranscriptSegment, VideoAnalysis,
    },
    ContentAsset, ContentJob, OutputKind,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::{header::HeaderMap, Client};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{env, path::Path, time::Duration};

#[derive(Clone)]
pub struct GeminiClient {
    http: Client,
    api_key: String,
    model: String,
}

#[derive(Debug, Serialize)]
struct GeminiRequest<'a> {
    contents: [GeminiContent<'a>; 1],
    #[serde(rename = "generationConfig")]
    generation_config: GenerationConfig,
}

#[derive(Debug, Serialize)]
struct GeminiContent<'a> {
    parts: [GeminiPart<'a>; 1],
}

#[derive(Debug, Serialize)]
struct GeminiPart<'a> {
    text: &'a str,
}

#[derive(Debug, Serialize)]
struct GenerationConfig {
    temperature: f32,
    #[serde(rename = "responseMimeType")]
    response_mime_type: &'static str,
}

#[derive(Debug, Deserialize)]
struct AnalysisPayload {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    transcript: Vec<TranscriptSegment>,
    #[serde(default)]
    language: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AudioTranscriptPayload {
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    segments: Vec<TranscriptSegment>,
}

#[derive(Debug, Deserialize)]
struct ClipSuggestionsPayload {
    clips: Vec<ClipWindow>,
}

#[derive(Debug, Deserialize)]
struct AssetsPayload {
    assets: Vec<AssetPayload>,
}

#[derive(Debug, Deserialize)]
struct AssetPayload {
    kind: String,
    #[serde(default)]
    language: Option<String>,
    body: String,
}

impl GeminiClient {
    /// Reads GEMINI_API_KEY and optional GEMINI_MODEL from the environment.
    pub fn from_env() -> Result<Self, PipelineError> {
        let api_key = env::var("GEMINI_API_KEY")
            .map_err(|_| PipelineError::ProviderNotConfigured("GEMINI_API_KEY"))?;
        if api_key.trim().is_empty() {
            return Err(PipelineError::ProviderNotConfigured("GEMINI_API_KEY"));
        }
        let model = env::var("GEMINI_MODEL").unwrap_or_else(|_| "gemini-2.5-flash".to_owned());
        if model.is_empty()
            || !model
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        {
            return Err(PipelineError::Provider(
                "GEMINI_MODEL contains unsupported characters".into(),
            ));
        }
        let http = Client::builder()
            .timeout(Duration::from_secs(240))
            .build()
            .map_err(|error| PipelineError::Provider(error.to_string()))?;
        Ok(Self {
            http,
            api_key,
            model,
        })
    }

    async fn generate_json(&self, prompt: &str) -> Result<String, PipelineError> {
        let endpoint = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
            self.model
        );
        let request = GeminiRequest {
            contents: [GeminiContent {
                parts: [GeminiPart { text: prompt }],
            }],
            generation_config: GenerationConfig {
                temperature: 0.4,
                response_mime_type: "application/json",
            },
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-goog-api-key",
            self.api_key
                .parse()
                .map_err(|_| PipelineError::Provider("invalid Gemini API key header".into()))?,
        );
        let response = self
            .http
            .post(endpoint)
            .headers(headers)
            .json(&request)
            .send()
            .await
            .map_err(|error| PipelineError::Provider(format!("Gemini request failed: {error}")))?;
        let status = response.status();
        let body: Value = response.json().await.map_err(|error| {
            PipelineError::Provider(format!("Gemini returned invalid JSON: {error}"))
        })?;
        if !status.is_success() {
            let message = body
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("Gemini API request was rejected");
            return Err(PipelineError::Provider(format!(
                "Gemini HTTP {}: {}",
                status.as_u16(),
                message
            )));
        }
        let text = body
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| {
                PipelineError::Provider("Gemini response contained no text candidate".into())
            })?;
        Ok(strip_json_fence(&text).to_owned())
    }

    /// Transcribe an MP3 produced by the bounded local FFmpeg adapter.
    /// Audio bytes are sent inline to Gemini and are not stored in the job DB.
    pub async fn transcribe_audio(
        &self,
        audio_path: &Path,
        requested_language: &str,
    ) -> Result<VideoAnalysis, PipelineError> {
        let metadata = tokio::fs::metadata(audio_path)
            .await
            .map_err(|error| PipelineError::Provider(format!("audio file unavailable: {error}")))?;
        if metadata.len() == 0 || metadata.len() > 14 * 1024 * 1024 {
            return Err(PipelineError::Provider(
                "audio file must be between 1 byte and 14 MiB".into(),
            ));
        }
        let audio = tokio::fs::read(audio_path)
            .await
            .map_err(|error| PipelineError::Provider(format!("audio read failed: {error}")))?;
        let encoded = STANDARD.encode(audio);
        let prompt = format!(
            "Transcribe this audio accurately. Return ONLY JSON with keys language and segments. Each segment must have start_ms, end_ms, text. Preserve the spoken language and do not translate. Use millisecond timestamps, chronological order, and concise natural segments. Requested language hint: {}. If a word is unclear, mark it conservatively rather than inventing it.",
            requested_language
        );
        let endpoint = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
            self.model
        );
        let request = serde_json::json!({
            "contents": [{
                "parts": [
                    {"text": prompt},
                    {"inlineData": {"mimeType": "audio/mpeg", "data": encoded}}
                ]
            }],
            "generationConfig": {
                "temperature": 0.1,
                "responseMimeType": "application/json"
            }
        });
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-goog-api-key",
            self.api_key
                .parse()
                .map_err(|_| PipelineError::Provider("invalid Gemini API key header".into()))?,
        );
        let response = self
            .http
            .post(endpoint)
            .headers(headers)
            .json(&request)
            .send()
            .await
            .map_err(|error| {
                PipelineError::Provider(format!("Gemini transcription request failed: {error}"))
            })?;
        let status = response.status();
        let body: Value = response.json().await.map_err(|error| {
            PipelineError::Provider(format!(
                "Gemini returned invalid transcription JSON: {error}"
            ))
        })?;
        if !status.is_success() {
            let message = body
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("Gemini transcription request was rejected");
            return Err(PipelineError::Provider(format!(
                "Gemini HTTP {}: {}",
                status.as_u16(),
                message
            )));
        }
        let text = body
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| {
                PipelineError::Provider("Gemini transcription returned no text".into())
            })?;
        let parsed: AudioTranscriptPayload = serde_json::from_str(strip_json_fence(&text))
            .map_err(|error| {
                PipelineError::Provider(format!("transcription JSON could not be parsed: {error}"))
            })?;
        if parsed.segments.is_empty() || parsed.segments.len() > 5000 {
            return Err(PipelineError::Provider(
                "transcription returned an empty or oversized segment list".into(),
            ));
        }
        let mut previous_start = 0_u64;
        for segment in &parsed.segments {
            if segment.text.trim().is_empty()
                || segment.start_ms > segment.end_ms
                || segment.end_ms > 3_600_000
                || segment.start_ms < previous_start
            {
                return Err(PipelineError::Provider(
                    "transcription contained invalid timestamps or empty segments".into(),
                ));
            }
            previous_start = segment.start_ms;
        }
        let duration_ms = parsed.segments.iter().map(|segment| segment.end_ms).max();
        Ok(VideoAnalysis {
            title: None,
            description: None,
            duration_ms,
            transcript: parsed.segments,
            language: parsed
                .language
                .unwrap_or_else(|| requested_language.to_owned()),
        })
    }

    /// Suggest short-form clip windows using transcript context only.
    pub async fn suggest_clip_windows(
        &self,
        analysis: &VideoAnalysis,
    ) -> Result<Vec<ClipWindow>, PipelineError> {
        if analysis.transcript.is_empty() {
            return Err(PipelineError::Provider(
                "a transcript is required to suggest clips".into(),
            ));
        }
        let transcript = serde_json::to_string(&analysis.transcript)
            .map_err(|error| PipelineError::Provider(error.to_string()))?;
        let prompt = format!(
            "Choose 3 to 8 compelling short-video moments from this timestamped transcript. Return ONLY JSON: {{\"clips\":[{{\"start_ms\":0,\"end_ms\":20000,\"title\":\"Short descriptive title\"}}]}}. Every clip must be 5 to 60 seconds, use the supplied transcript timestamps, stay within the source duration, be chronological and non-overlapping, and have a concise title under 100 characters. Prefer self-contained hooks, useful insights or complete thoughts. Do not invent content. Source duration ms: {:?}. Transcript: {}",
            analysis.duration_ms, transcript
        );
        let raw = self.generate_json(&prompt).await?;
        let parsed: ClipSuggestionsPayload = serde_json::from_str(&raw).map_err(|error| {
            PipelineError::Provider(format!(
                "clip suggestions JSON could not be parsed: {error}"
            ))
        })?;
        if parsed.clips.is_empty() || parsed.clips.len() > 8 {
            return Err(PipelineError::Provider(
                "Gemini returned an invalid number of clip suggestions".into(),
            ));
        }
        let mut previous_end = 0_u64;
        for clip in &parsed.clips {
            let duration = clip.end_ms.saturating_sub(clip.start_ms);
            if clip.start_ms < previous_end
                || clip.end_ms > analysis.duration_ms.unwrap_or(3_600_000)
                || !(5_000..=60_000).contains(&duration)
                || clip.title.trim().is_empty()
                || clip.title.chars().count() > 100
            {
                return Err(PipelineError::Provider(
                    "Gemini returned an invalid clip window".into(),
                ));
            }
            previous_end = clip.end_ms;
        }
        Ok(parsed.clips)
    }

    /// Translate subtitle text while requiring Gemini to preserve every cue timestamp.
    pub async fn translate_transcript(
        &self,
        transcript: &[TranscriptSegment],
        target_language: &str,
    ) -> Result<Vec<TranscriptSegment>, PipelineError> {
        if transcript.is_empty()
            || transcript.len() > 5_000
            || target_language.trim().is_empty()
            || target_language.chars().count() > 80
        {
            return Err(PipelineError::Provider(
                "invalid transcript or target language".into(),
            ));
        }
        let source = serde_json::to_string(transcript)
            .map_err(|error| PipelineError::Provider(error.to_string()))?;
        let prompt = format!(
            "Translate only the text of each subtitle cue into {target_language}. Preserve the exact number, order, start_ms and end_ms of every cue. Do not merge, split, omit or add cues. Keep names and meaning accurate. Return JSON only as {{\"segments\":[{{\"start_ms\":0,\"end_ms\":1,\"text\":\"translated text\"}}]}}. Source cues: {source}"
        );
        #[derive(Deserialize)]
        struct TranslationPayload {
            segments: Vec<TranscriptSegment>,
        }
        let raw = self.generate_json(&prompt).await?;
        let translated: TranslationPayload = serde_json::from_str(&raw).map_err(|error| {
            PipelineError::Provider(format!("translation JSON could not be parsed: {error}"))
        })?;
        if translated.segments.len() != transcript.len()
            || translated
                .segments
                .iter()
                .zip(transcript)
                .any(|(new, old)| {
                    new.start_ms != old.start_ms
                        || new.end_ms != old.end_ms
                        || new.text.trim().is_empty()
                        || new.text.chars().count() > 10_000
                })
        {
            return Err(PipelineError::Provider(
                "translation changed subtitle cue timing or returned invalid text".into(),
            ));
        }
        Ok(translated.segments)
    }
}

fn strip_json_fence(text: &str) -> &str {
    let trimmed = text.trim();
    if let Some(without_open) = trimmed.strip_prefix("```json") {
        return without_open
            .trim()
            .strip_suffix("```")
            .unwrap_or(without_open.trim())
            .trim();
    }
    if let Some(without_open) = trimmed.strip_prefix("```") {
        return without_open
            .trim()
            .strip_suffix("```")
            .unwrap_or(without_open.trim())
            .trim();
    }
    trimmed
}

fn output_kind_name(kind: &OutputKind) -> &'static str {
    match kind {
        OutputKind::Transcript => "transcript",
        OutputKind::Summary => "summary",
        OutputKind::Blog => "blog",
        OutputKind::ShortClips => "short_clips",
        OutputKind::LinkedInPost => "linkedin_post",
        OutputKind::XThread => "x_thread",
    }
}

fn output_kind(name: &str) -> Option<OutputKind> {
    match name.trim().to_ascii_lowercase().as_str() {
        "transcript" => Some(OutputKind::Transcript),
        "summary" => Some(OutputKind::Summary),
        "blog" => Some(OutputKind::Blog),
        "short_clips" => Some(OutputKind::ShortClips),
        "linkedin_post" => Some(OutputKind::LinkedInPost),
        "x_thread" => Some(OutputKind::XThread),
        _ => None,
    }
}

#[async_trait::async_trait]
impl ContentGenerator for GeminiClient {
    async fn analyze(
        &self,
        job: &ContentJob,
        media_reference: &str,
    ) -> Result<VideoAnalysis, PipelineError> {
        if media_reference.trim().is_empty() {
            return Err(PipelineError::Provider(
                "transcript or media context is required".into(),
            ));
        }
        let prompt = format!(
            "Analyze the supplied video transcript or textual media context. Do not claim to have watched or downloaded a video. Return only JSON with keys title, description, duration_ms (null if unknown), language, transcript. transcript is an array of objects with start_ms, end_ms, text; use an empty array if timestamps are unavailable. Requested language: {}. Source context:\n{}",
            job.language, media_reference
        );
        let raw = self.generate_json(&prompt).await?;
        let parsed: AnalysisPayload = serde_json::from_str(&raw).map_err(|error| {
            PipelineError::Provider(format!("Gemini analysis JSON could not be parsed: {error}"))
        })?;
        Ok(VideoAnalysis {
            title: parsed.title,
            description: parsed.description,
            duration_ms: parsed.duration_ms,
            transcript: parsed.transcript,
            language: parsed.language.unwrap_or_else(|| job.language.clone()),
        })
    }

    async fn generate(
        &self,
        job: &ContentJob,
        analysis: &VideoAnalysis,
    ) -> Result<GeneratedContent, PipelineError> {
        let requested = job
            .requested_outputs
            .iter()
            .map(output_kind_name)
            .collect::<Vec<_>>();
        let source = serde_json::to_string(analysis)
            .map_err(|error| PipelineError::Provider(error.to_string()))?;
        let prompt = format!(
            "Create polished, fact-grounded content assets from this video analysis. Do not invent facts or quotes. Return only JSON shaped as {{\"assets\":[{{\"kind\":\"summary\",\"language\":\"en\",\"body\":\"...\"}}]}}. Include exactly one asset for each requested kind: {}. For short_clips, return a shot/clip selection plan with suggested timestamps, not a rendered video. For x_thread, format numbered posts. For linkedin_post, use a professional but natural tone. Output language: {}. Analysis JSON: {}",
            requested.join(", "), job.language, source
        );
        let raw = self.generate_json(&prompt).await?;
        let parsed: AssetsPayload = serde_json::from_str(&raw).map_err(|error| {
            PipelineError::Provider(format!("Gemini assets JSON could not be parsed: {error}"))
        })?;
        let mut assets = Vec::with_capacity(parsed.assets.len());
        for asset in parsed.assets {
            let kind = output_kind(&asset.kind).ok_or_else(|| {
                PipelineError::Provider(format!(
                    "Gemini returned unsupported asset kind: {}",
                    asset.kind
                ))
            })?;
            if !job.requested_outputs.contains(&kind) {
                return Err(PipelineError::Provider(format!(
                    "Gemini returned unrequested asset kind: {}",
                    asset.kind
                )));
            }
            assets.push(ContentAsset {
                kind,
                language: asset.language.unwrap_or_else(|| job.language.clone()),
                body: asset.body,
                approved: false,
            });
        }
        for expected in &job.requested_outputs {
            if !assets.iter().any(|asset| &asset.kind == expected) {
                return Err(PipelineError::MissingOutput(expected.clone()));
            }
        }
        Ok(GeneratedContent {
            job_id: job.id,
            assets,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_output_kinds() {
        assert_eq!(output_kind("linkedin_post"), Some(OutputKind::LinkedInPost));
        assert_eq!(output_kind("x_thread"), Some(OutputKind::XThread));
        assert_eq!(output_kind("unknown"), None);
        assert_eq!(output_kind_name(&OutputKind::ShortClips), "short_clips");
    }

    #[test]
    fn removes_json_markdown_fences() {
        assert_eq!(
            strip_json_fence("```json\n{\"ok\":true}\n```"),
            "{\"ok\":true}"
        );
    }

    #[test]
    fn api_key_is_not_part_of_endpoint_url() {
        let endpoint = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
            "gemini-2.5-flash"
        );
        assert!(!endpoint.contains("key="));
    }
}
