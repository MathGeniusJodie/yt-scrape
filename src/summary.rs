use crate::cache::{fetch_transcript, transcript_from_vtt_file};
use crate::config::Config;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;

// Summarizing a long video can far exceed the app-wide 120s HTTP timeout, so
// provider requests override it per-request.
const SUMMARY_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
// Not "none": models with mandatory reasoning reject that with HTTP 400, and the
// preset can route to one at any time.
const OPENROUTER_REASONING_EFFORT: &str = "minimal";
const SUMMARY_PROMPT: &str = concat!(
    "Summarize this YouTube video with all the relevant information so I don't have to watch. ",
    "Make sure to include the nuggets of useful knowledge/wisdom and any funny quotes.",
);

#[derive(Serialize)]
struct OpenRouterRequest {
    model: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    models: Vec<String>,
    reasoning: OpenRouterReasoning,
    messages: Vec<OpenRouterMessage>,
}

#[derive(Serialize)]
struct OpenRouterReasoning {
    effort: &'static str,
    exclude: bool,
}

#[derive(Serialize)]
struct OpenRouterMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct OpenRouterResponse {
    choices: Option<Vec<OpenRouterChoice>>,
    error: Option<OpenRouterError>,
}

#[derive(Deserialize)]
struct OpenRouterChoice {
    message: OpenRouterMessageResponse,
}

#[derive(Deserialize)]
struct OpenRouterMessageResponse {
    content: serde_json::Value,
}

#[derive(Deserialize)]
struct OpenRouterError {
    message: Option<String>,
}

#[derive(Debug, Error)]
enum ProviderCallError {
    #[error("missing environment variable OPENROUTER_API_KEY")]
    MissingApiKey,
    #[error("HTTP request failed: {0}")]
    Http(reqwest::Error),
    #[error("failed to parse OpenRouter response: {0}")]
    ParseResponse(#[from] serde_json::Error),
    #[error("OpenRouter API error: {0}")]
    Api(String),
    #[error("OpenRouter returned no summary text")]
    MissingSummary,
    #[error("HTTP {status}: {message}")]
    HttpStatus {
        status: reqwest::StatusCode,
        message: String,
    },
    #[error("transcript is empty")]
    EmptyTranscript,
    #[error("no OpenRouter models configured")]
    NoOpenRouterModels,
}

impl From<reqwest::Error> for ProviderCallError {
    // Strip the URL so API keys in query strings never reach logs or the UI.
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error.without_url())
    }
}

/// Result of a successful summarization attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummaryOutcome {
    /// An AI-generated summary. Safe to cache as the video's summary.
    Summary(String),
    /// `OpenRouter` failed but a transcript was fetched. Must NOT be cached
    /// as a summary; callers may cache it as the transcript and display it.
    TranscriptOnly {
        /// Transcript text.
        transcript: String,
        /// Why `OpenRouter` produced no summary.
        openrouter_error: String,
    },
}

/// Errors from a summarization attempt that produced neither a summary nor a transcript.
#[derive(Debug, Error)]
pub enum SummaryError {
    /// No transcript could be resolved, so there was nothing to summarize.
    #[error("could not get a transcript to summarize: {0}")]
    NoTranscript(String),
    /// The background summarization task ended without producing a result.
    #[error("summary task ended without a result")]
    TaskAborted,
}

fn visit_openrouter_content_parts(content: &serde_json::Value, emit: &mut dyn FnMut(&str)) {
    match content {
        serde_json::Value::String(text) => emit(text),
        serde_json::Value::Array(parts) => {
            for part in parts {
                if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                    emit(text);
                }
            }
        }
        _ => {}
    }
}

fn extract_openrouter_text(body: &str) -> Result<String, ProviderCallError> {
    let response: OpenRouterResponse = serde_json::from_str(body)?;

    if let Some(message) = response.error.as_ref().and_then(|e| e.message.as_deref()) {
        return Err(ProviderCallError::Api(message.to_string()));
    }

    let mut merged = String::new();
    if let Some(choice) = response.choices.as_ref().and_then(|c| c.first()) {
        visit_openrouter_content_parts(&choice.message.content, &mut |text| merged.push_str(text));
    }

    (!merged.trim().is_empty())
        .then_some(merged)
        .ok_or(ProviderCallError::MissingSummary)
}

/// Inputs for [`summarize_video`].
#[derive(Debug, Clone)]
pub struct SummarizeRequest {
    /// `YouTube` video identifier.
    pub video_id: String,
    /// Full watch URL used by providers.
    pub video_url: String,
    /// Human-readable video title for prompt context.
    pub video_title: String,
    /// Channel display name for prompt context.
    pub channel_name: String,
    /// Temporary directory for transcript extraction artifacts.
    pub transcripts_work_dir: PathBuf,
    /// Already-downloaded `.vtt` subtitle file, reused before shelling out
    /// another yt-dlp subtitle request.
    pub local_subtitle_path: Option<PathBuf>,
}

/// Resolves a transcript, preferring a local subtitle file over a fresh yt-dlp fetch.
async fn resolve_transcript(request: &SummarizeRequest) -> Result<String, String> {
    if let Some(subtitle_path) = request.local_subtitle_path.as_deref()
        && let Some(transcript) = transcript_from_vtt_file(subtitle_path).await
    {
        return Ok(transcript);
    }

    match fetch_transcript(&request.video_id, &request.transcripts_work_dir).await {
        Ok(transcript) if !transcript.trim().is_empty() => Ok(transcript),
        Ok(_) => Err(ProviderCallError::EmptyTranscript.to_string()),
        Err(transcript_error) => Err(transcript_error.to_string()),
    }
}

/// Generates an AI summary for a video.
///
/// Resolves the transcript (preferring a local subtitle file) and sends it to
/// `OpenRouter`. If `OpenRouter` fails, returns the transcript itself as
/// [`SummaryOutcome::TranscriptOnly`] so callers can still show something useful
/// without mistaking it for an AI summary.
///
/// # Arguments
///
/// * `client` - HTTP client used for provider requests.
/// * `request` - Video metadata and transcript sources (see [`SummarizeRequest`]).
///
/// # Errors
///
/// Returns [`SummaryError`] when no transcript can be resolved.
pub async fn summarize_video(
    client: &reqwest::Client,
    config: &Config,
    request: &SummarizeRequest,
) -> Result<SummaryOutcome, SummaryError> {
    let transcript = resolve_transcript(request)
        .await
        .map_err(SummaryError::NoTranscript)?;

    match call_openrouter_with_transcript(client, config, request, SUMMARY_PROMPT, &transcript)
        .await
    {
        Ok(summary) => Ok(SummaryOutcome::Summary(summary)),
        Err(openrouter_error) => {
            log::warn!(
                "OpenRouter summary failed for {} (falling back to transcript): \
                 {openrouter_error}",
                request.video_id
            );
            Ok(SummaryOutcome::TranscriptOnly {
                transcript: transcript.trim().to_string(),
                openrouter_error: openrouter_error.to_string(),
            })
        }
    }
}

async fn call_openrouter_with_transcript(
    client: &reqwest::Client,
    config: &Config,
    request: &SummarizeRequest,
    prompt: &str,
    transcript: &str,
) -> Result<String, ProviderCallError> {
    let api_key = config
        .openrouter_api_key
        .as_deref()
        .ok_or(ProviderCallError::MissingApiKey)?;

    if transcript.trim().is_empty() {
        return Err(ProviderCallError::EmptyTranscript);
    }

    let openrouter_models = &config.openrouter_models;
    if openrouter_models.is_empty() {
        return Err(ProviderCallError::NoOpenRouterModels);
    }

    let request = OpenRouterRequest {
        model: openrouter_models[0].clone(),
        models: openrouter_models.iter().skip(1).cloned().collect(),
        reasoning: OpenRouterReasoning {
            effort: OPENROUTER_REASONING_EFFORT,
            exclude: true,
        },
        messages: vec![OpenRouterMessage {
            role: "user".to_string(),
            content: format!(
                "{prompt}\n\nVideo title: {}\nChannel: {}\nVideo URL: {}\n\nTranscript:\n{transcript}",
                request.video_title, request.channel_name, request.video_url
            ),
        }],
    };

    let response = client
        .post(OPENROUTER_URL)
        .timeout(SUMMARY_REQUEST_TIMEOUT)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {api_key}"))
        .json(&request)
        .send()
        .await?;

    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        let message = serde_json::from_str::<OpenRouterResponse>(&body)
            .ok()
            .and_then(|r| r.error.and_then(|e| e.message))
            .unwrap_or(body);
        return Err(ProviderCallError::HttpStatus { status, message });
    }
    Ok(extract_openrouter_text(&body)?.trim().to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn openrouter_request_minimizes_reasoning_without_disabling_it() {
        let request = super::OpenRouterRequest {
            model: "@preset/cheap".to_string(),
            models: Vec::new(),
            reasoning: super::OpenRouterReasoning {
                effort: super::OPENROUTER_REASONING_EFFORT,
                exclude: true,
            },
            messages: Vec::new(),
        };

        let payload = serde_json::to_value(request).expect("request should serialize");

        assert_eq!(payload["reasoning"]["effort"], serde_json::json!("minimal"));
        assert_eq!(payload["reasoning"]["exclude"], serde_json::json!(true));
    }

    #[test]
    fn extract_openrouter_content_reads_string_payload() {
        let payload = serde_json::json!({
            "choices": [{"message": {"content": "summary text"}}]
        });
        let result = super::extract_openrouter_text(&payload.to_string());
        assert_eq!(result.expect("payload should parse"), "summary text");
    }

    #[test]
    fn extract_openrouter_content_reads_text_parts_array() {
        let payload = serde_json::json!({
            "choices": [{"message": {"content": [
                {"type": "text", "text": "Hello "},
                {"type": "text", "text": "world"}
            ]}}]
        });
        let result = super::extract_openrouter_text(&payload.to_string());
        assert_eq!(result.expect("payload should parse"), "Hello world");
    }

    #[test]
    fn extract_openrouter_content_rejects_empty_text_parts() {
        let payload = serde_json::json!({
            "choices": [{"message": {"content": [{"type": "text", "text": "   "}]}}]
        });
        let result = super::extract_openrouter_text(&payload.to_string());
        assert!(result.is_err());
    }
}
