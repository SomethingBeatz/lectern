//! Claude API over HTTP (there is no official Rust SDK): PDF maths transcription and
//! the study-assistant chat, both streamed as server-sent events.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
use serde_json::{Value, json};

pub const MODEL: &str = "claude-opus-5-5";
const API: &str = "https://api.anthropic.com/v1";
const VERSION: &str = "2026-10-21";
/// On a safety-classifier refusal, the API re-runs the request on a fallback model.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// Models that accept `fallbacks: "default"`.
const FALLBACK_MODELS: &[&str] = &["claude-opus-5-5", "claude-opus-5", "claude-sonnet-5-5", "claude-fable-5-2", "claude-fable-5-1"];

#[derive(Debug, Clone)]
pub enum ApiError {
    Auth,
    RateLimited,
    Connection,
    Refused,
    NoVision,
    Other(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Auth => write!(f, "Your API key was rejected. Update it in Settings."),
            ApiError::RateLimited => write!(f, "The AI service is rate-limiting requests (free tiers allow only a few per minute). Wait a moment and try again."),
            ApiError::Connection => write!(f, "Couldn't reach the AI service. Check your internet connection and the address in Settings."),
            ApiError::Refused => write!(f, "The assistant declined to answer that request."),
            ApiError::NoVision => write!(f, "This model can't read images of pages. Choose a model that supports images (vision) in Settings."),
            ApiError::Other(m) => write!(f, "AI service error: {m}"),
        }
    }
}

impl std::error::Error for ApiError {}

pub enum Chunk {
    Text(String),
}

#[derive(Clone)]
pub struct Claude {
    http: reqwest::Client,
}

impl Default for Claude {
    fn default() -> Self {
        Self::new()
    }
}

impl Claude {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(20))
            .build()
            .expect("HTTP client");
        Self { http }
    }

    fn req(&self, key: &str, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{API}{path}"))
            .header("x-api-key", key)
            .header("anthropic-version", VERSION)
    }

    async fn error_from(resp: reqwest::Response) -> ApiError {
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let msg = body["error"]["message"].as_str().unwrap_or("unknown error").to_string();
        match status {
            401 | 403 => ApiError::Auth,
            429 => ApiError::RateLimited,
            _ => ApiError::Other(msg),
        }
    }

    /// List Claude models (also validates the key).
    pub async fn list_models(&self, key: &str) -> Result<Vec<crate::openai::ModelInfo>, ApiError> {
        let resp = self
            .req(key, reqwest::Method::GET, "/models?limit=100")
            .send()
            .await
            .map_err(|_| ApiError::Connection)?;
        if !resp.status().is_success() {
            return Err(Self::error_from(resp).await);
        }
        let body: Value = resp.json().await.map_err(|e| ApiError::Other(e.to_string()))?;
        let mut models: Vec<_> = body["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let id = m["id"].as_str()?.to_string();
                let name = m["display_name"].as_str().unwrap_or(&id).to_string();
                Some(crate::openai::ModelInfo { id, name, price: crate::openai::Price::Paid, vision: Some(true) })
            })
            .collect();
        // Recommended model first.
        models.sort_by_key(|m| m.id != MODEL);
        Ok(models)
    }

    /// Stream a Messages request, yielding text as it arrives. Ends with an error item on
    /// a refusal, an API error mid-stream, or a dropped connection.
    pub async fn stream(
        &self,
        key: &str,
        model: &str,
        mut body: Value,
    ) -> Result<impl Stream<Item = Result<Chunk, ApiError>> + Send + 'static, ApiError> {
        body["model"] = json!(model);
        body["stream"] = json!(true);
        let mut req = self.req(key, reqwest::Method::POST, "/messages");
        if FALLBACK_MODELS.contains(&model) {
            body["fallbacks"] = json!("default");
            req = req.header("anthropic-beta", FALLBACK_BETA);
        }
        let resp = req.json(&body).send().await.map_err(|_| ApiError::Connection)?;
        if !resp.status().is_success() {
            return Err(Self::error_from(resp).await);
        }
        let events = resp.bytes_stream().eventsource();
        Ok(events.filter_map(|ev| async move {
            let ev = match ev {
                Ok(ev) => ev,
                Err(_) => return Some(Err(ApiError::Connection)),
            };
            let data: Value = serde_json::from_str(&ev.data).ok()?;
            match data["type"].as_str()? {
                "content_block_delta" if data["delta"]["type"] == "text_delta" => {
                    Some(Ok(Chunk::Text(data["delta"]["text"].as_str()?.to_string())))
                }
                "message_delta" if data["delta"]["stop_reason"] == "refusal" => Some(Err(ApiError::Refused)),
                "message_delta" if data["delta"]["stop_reason"] == "max_tokens" => {
                    Some(Ok(Chunk::Text("\n\n*[Answer cut off: it reached the length limit.]*".into())))
                }
                "error" => {
                    let kind = data["error"]["type"].as_str().unwrap_or("");
                    Some(Err(match kind {
                        "rate_limit_error" | "overloaded_error" => ApiError::RateLimited,
                        _ => ApiError::Other(data["error"]["message"].as_str().unwrap_or("stream error").into()),
                    }))
                }
                _ => None,
            }
        }))
    }

    pub async fn transcribe_pdf(&self, key: &str, model: &str, pdf: &[u8], first: usize, last: usize) -> Result<String, ApiError> {
        let body = json!({
            "max_tokens": 64000,
            "system": TRANSCRIBE_SYSTEM,
            "output_config": {"effort": "low"},
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": B64.encode(pdf)}},
                    {"type": "text", "text": format!("These are pages {first} to {last} of the document. Transcribe them.")}
                ]
            }]
        });
        let mut stream = Box::pin(self.stream(key, model, body).await?);
        let mut text = String::new();
        while let Some(item) = stream.next().await {
            match item? {
                Chunk::Text(t) => text.push_str(&t),
            }
        }
        Ok(text)
    }

    /// The study assistant. `docs` go in front of the first user turn and are cached.
    pub async fn chat(
        &self,
        key: &str,
        model: &str,
        docs: Vec<DocInput>,
        history: Vec<(String, String)>,
    ) -> Result<impl Stream<Item = Result<Chunk, ApiError>> + Send + 'static, ApiError> {
        let mut blocks: Vec<Value> = docs
            .into_iter()
            .map(|d| match d {
                DocInput::Pdf { name, bytes, .. } => json!({
                    "type": "document", "title": name,
                    "source": {"type": "base64", "media_type": "application/pdf", "data": B64.encode(bytes)}
                }),
                DocInput::Text { name, markdown } => json!({
                    "type": "text",
                    "text": format!("<document name=\"{}\">\n{}\n</document>", name.replace('"', "'"), markdown)
                }),
            })
            .collect();
        if let Some(last) = blocks.last_mut() {
            last["cache_control"] = json!({"type": "ephemeral"}); // re-sent every turn
        }
        let messages: Vec<Value> = history
            .into_iter()
            .enumerate()
            .map(|(i, (role, content))| {
                if i == 0 && role == "user" {
                    let mut content_blocks = std::mem::take(&mut blocks);
                    content_blocks.push(json!({"type": "text", "text": content}));
                    json!({"role": "user", "content": content_blocks})
                } else {
                    json!({"role": role, "content": content})
                }
            })
            .collect();
        let body = json!({
            "max_tokens": 64000,
            "system": TUTOR_SYSTEM,
            "output_config": {"effort": "medium"},
            "cache_control": {"type": "ephemeral"},
            "messages": messages,
        });
        self.stream(key, model, body).await
    }
}

pub enum DocInput {
    /// An untranscribed PDF: Claude reads `bytes`; other services get the extracted `text`.
    Pdf { name: String, bytes: Vec<u8>, text: String },
    Text { name: String, markdown: String },
}

pub const TRANSCRIBE_SYSTEM: &str = r#"You transcribe PDF pages from educational material into Markdown so they can be displayed and read aloud.

Rules:
- Reproduce the text faithfully and completely, in reading order. Do not summarise, correct or add commentary.
- Write every mathematical expression in LaTeX: inline maths as $...$ and display maths as $$...$$ on their own lines. Use standard LaTeX that KaTeX supports (align environments go inside $$...$$ as \begin{aligned}...\end{aligned}).
- Use Markdown headings, lists and tables to mirror the document's structure.
- For figures or diagrams, write a short description in italics, e.g. *[Figure: graph of y = x^2 with its vertex at the origin]*.
- Drop running headers, footers and page numbers.
- At the start of each page write a line containing only [[PAGE n]], where n is the page number you are told.
- Do not wrap the output in a code block.
- Output only the transcription."#;

pub const TUTOR_SYSTEM: &str = r#"You are a patient, encouraging study assistant inside a document reader used by students and teachers.

The student has opened one or more documents, given to you inside <document> tags (or as attached PDFs). Ground your answers in them and say which document or section you are drawing on. If something isn't covered by the documents, say so, then help from general knowledge.

How to answer:
- Write all maths in LaTeX: $...$ inline and $$...$$ for display. Never use \( \) or \[ \].
- Explain step by step, defining symbols the first time you use them. Prefer clear, plain language.
- Keep answers focused; use short paragraphs, lists and headings when they help.
- When asked to quiz the student, ask one question at a time and wait for their answer before giving feedback.
- Flashcards: a Markdown table with columns "Front" and "Back", one card per row, each side short. The student can download them for Anki or Quizlet.
- Mock exam papers and worksheets: a title heading, brief instructions, then numbered questions from easier to harder with the marks for each, like [3 marks]. Put the worked answers after a heading "Mark scheme", so the questions can be printed on their own.
- Your replies may be read aloud with text-to-speech, so avoid decorative symbols and ASCII art."#;
