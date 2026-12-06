//! Services that use the OpenAI chat-completions format: OpenAI, Google Gemini,
//! OpenRouter and any compatible server. PDFs reach them as page images.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
use serde::Serialize;
use serde_json::{Value, json};

use crate::claude::{ApiError, Chunk, DocInput, TRANSCRIBE_SYSTEM, TUTOR_SYSTEM};
use crate::settings::Active;

/// Whether using a model costs money, as far as Lectern can tell.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Price {
    Free,
    Paid,
    /// The service doesn't say.
    Unknown,
}

#[derive(Serialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub price: Price,
    /// `Some(true)` if the service says the model reads images, `None` if it doesn't say.
    pub vision: Option<bool>,
}

#[derive(Clone)]
pub struct OpenAi {
    http: reqwest::Client,
}

impl Default for OpenAi {
    fn default() -> Self {
        Self::new()
    }
}

/// Model ids that are clearly not chat models (OpenAI lists everything).
fn is_chat_model(id: &str) -> bool {
    let id = id.to_lowercase();
    !["embedding", "tts", "whisper", "dall-e", "moderation", "transcribe", "realtime", "audio", "image", "search", "davinci", "babbage", "aqa", "imagen", "veo", "-live"]
        .iter()
        .any(|bad| id.contains(bad))
}

/// A 429 can mean "slow down", "that's all for today" or "your plan can't use this model".
pub(crate) fn rate_limit_error(msg: &str) -> ApiError {
    let lower = msg.to_lowercase();
    if lower.contains("limit: 0,") || lower.contains("limit: 0\n") || lower.trim_end().ends_with("limit: 0") {
        ApiError::Other("Your plan doesn't include this model (its free limit is 0), so waiting won't help. Choose another model in Settings.".into())
    } else if lower.contains("per day") || lower.contains("perday") {
        ApiError::Other("You've used today's free requests for this model. Try again tomorrow, or choose another model in Settings.".into())
    } else {
        ApiError::RateLimited
    }
}

/// Is a price field zero? OpenRouter sends strings like "0" or "0.0000".
fn zero(v: &Value) -> Option<bool> {
    let n = v.as_f64().or_else(|| v.as_str()?.parse().ok())?;
    Some(n == 0.0)
}

/// Work out the price of a model from what the service lists, or what's known about the service.
fn price_of(provider: &str, id: &str, m: &Value) -> Price {
    let p = &m["pricing"];
    if id.ends_with(":free") {
        return Price::Free;
    }
    if let (Some(a), Some(b)) = (zero(&p["prompt"]), zero(&p["completion"])) {
        return if a && b { Price::Free } else { Price::Paid };
    }
    let lower = id.to_lowercase();
    match provider {
        "openai" => Price::Paid,
        // Google's free tier covers Flash, Flash-Lite and Gemma; Pro has moved in and out of it.
        "gemini" if lower.contains("flash") || lower.contains("gemma") => Price::Free,
        _ => Price::Unknown,
    }
}

impl OpenAi {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .build()
            .expect("HTTP client");
        Self { http }
    }

    fn req(&self, a: &Active, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{}", a.base_url, path))
            .bearer_auth(&a.api_key)
            // OpenRouter shows this app name on its usage page.
            .header("X-Title", "Lectern")
    }

    async fn error_from(resp: reqwest::Response) -> ApiError {
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        // Most services nest the message under "error"; Gemini sometimes returns a list.
        let err = if body.is_array() { &body[0]["error"] } else { &body["error"] };
        let msg = err["message"].as_str().or(err.as_str()).unwrap_or(text.trim()).chars().take(300).collect::<String>();
        let lower = msg.to_lowercase();
        match status {
            401 | 403 => ApiError::Auth,
            429 => rate_limit_error(&text),
            404 => ApiError::Other(format!("model or address not found ({msg})")),
            _ if lower.contains("image") && (lower.contains("support") || lower.contains("modal")) => ApiError::NoVision,
            _ => ApiError::Other(if msg.is_empty() { format!("HTTP {status}") } else { msg }),
        }
    }

    pub async fn list_models(&self, a: &Active) -> Result<Vec<ModelInfo>, ApiError> {
        let resp = self.req(a, reqwest::Method::GET, "/models").send().await.map_err(|_| ApiError::Connection)?;
        if !resp.status().is_success() {
            return Err(Self::error_from(resp).await);
        }
        let body: Value = resp.json().await.map_err(|e| ApiError::Other(e.to_string()))?;
        let list = body["data"].as_array().or(body["models"].as_array()).cloned().unwrap_or_default();
        let mut models: Vec<ModelInfo> = list
            .iter()
            .filter_map(|m| {
                // Gemini lists "models/gemini-…"; chat requests use the bare name.
                let id = m["id"].as_str().or(m["name"].as_str())?.trim_start_matches("models/").to_string();
                if !is_chat_model(&id) {
                    return None;
                }
                let name = m["name"].as_str().filter(|n| !n.starts_with("models/")).unwrap_or(&id).to_string();
                let price = price_of(a.id, &id, m);
                let vision = m["architecture"]["input_modalities"]
                    .as_array()
                    .map(|mods| mods.iter().any(|x| x == "image"));
                Some(ModelInfo { id, name, price, vision })
            })
            .collect();
        models.sort_by(|x, y| x.price.cmp(&y.price).then(x.name.to_lowercase().cmp(&y.name.to_lowercase())));
        models.dedup_by(|x, y| x.id == y.id);
        Ok(models)
    }

    pub async fn stream(
        &self,
        a: &Active,
        messages: Vec<Value>,
    ) -> Result<impl Stream<Item = Result<Chunk, ApiError>> + Send + 'static, ApiError> {
        let body = json!({"model": a.model, "stream": true, "messages": messages});
        let resp = self
            .req(a, reqwest::Method::POST, "/chat/completions")
            .json(&body)
            .send()
            .await
            .map_err(|_| ApiError::Connection)?;
        if !resp.status().is_success() {
            return Err(Self::error_from(resp).await);
        }
        let events = resp.bytes_stream().eventsource();
        Ok(events
            .take_while(|ev| futures::future::ready(!matches!(ev, Ok(e) if e.data.trim() == "[DONE]")))
            .filter_map(|ev| async move {
                let ev = match ev {
                    Ok(ev) => ev,
                    Err(_) => return Some(Err(ApiError::Connection)),
                };
                let data: Value = serde_json::from_str(&ev.data).ok()?;
                if let Some(err) = data.get("error") {
                    let msg = err["message"].as_str().unwrap_or("stream error").to_string();
                    return Some(Err(if err["code"] == 429 { rate_limit_error(&err.to_string()) } else { ApiError::Other(msg) }));
                }
                let choice = &data["choices"][0];
                match choice["finish_reason"].as_str() {
                    Some("content_filter") => return Some(Err(ApiError::Refused)),
                    Some("length") => {
                        let text = choice["delta"]["content"].as_str().unwrap_or("");
                        return Some(Ok(Chunk::Text(format!("{text}\n\n*[Answer cut off: it reached the length limit.]*"))));
                    }
                    _ => {}
                }
                let text = choice["delta"]["content"].as_str()?;
                (!text.is_empty()).then(|| Ok(Chunk::Text(text.to_string())))
            }))
    }

    async fn collect(&self, a: &Active, messages: Vec<Value>) -> Result<String, ApiError> {
        let mut stream = Box::pin(self.stream(a, messages).await?);
        let mut text = String::new();
        while let Some(item) = stream.next().await {
            match item? {
                Chunk::Text(t) => text.push_str(&t),
            }
        }
        Ok(text)
    }

    /// Transcribe one page image. Free tiers rate-limit hard, so wait and retry on 429.
    pub async fn transcribe_page(&self, a: &Active, png: &[u8], page: usize) -> Result<String, ApiError> {
        let messages = vec![
            json!({"role": "system", "content": TRANSCRIBE_SYSTEM}),
            json!({"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", B64.encode(png))}},
                {"type": "text", "text": format!("This is page {page} of the document. Transcribe it.")}
            ]}),
        ];
        let mut wait = Duration::from_secs(8);
        for attempt in 0..6 {
            match self.collect(a, messages.clone()).await {
                Err(ApiError::RateLimited) if attempt < 5 => {
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(Duration::from_secs(90));
                }
                other => return other,
            }
        }
        Err(ApiError::RateLimited)
    }

    pub async fn chat(
        &self,
        a: &Active,
        docs: Vec<DocInput>,
        history: Vec<(String, String)>,
    ) -> Result<impl Stream<Item = Result<Chunk, ApiError>> + Send + 'static, ApiError> {
        let mut context = String::new();
        for d in docs {
            match d {
                DocInput::Text { name, markdown } => {
                    context.push_str(&format!("<document name=\"{}\">\n{}\n</document>\n\n", name.replace('"', "'"), markdown));
                }
                DocInput::Pdf { name, text, .. } => {
                    context.push_str(&format!(
                        "<document name=\"{}\" note=\"raw text extracted from a PDF; equations may be garbled\">\n{}\n</document>\n\n",
                        name.replace('"', "'"),
                        text
                    ));
                }
            }
        }
        let mut messages = vec![json!({"role": "system", "content": TUTOR_SYSTEM})];
        for (i, (role, content)) in history.into_iter().enumerate() {
            let content = if i == 0 && role == "user" && !context.is_empty() { format!("{context}{content}") } else { content };
            messages.push(json!({"role": role, "content": content}));
        }
        self.stream(a, messages).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_non_chat_models() {
        assert!(is_chat_model("gpt-example"));
        assert!(is_chat_model("meta-llama/llama-example:free"));
        assert!(!is_chat_model("text-embedding-3-large"));
        assert!(!is_chat_model("whisper-1"));
        assert!(!is_chat_model("tts-1-hd"));
        assert!(!is_chat_model("gemini-9-flash-image"));
        assert!(!is_chat_model("gemini-9-flash-lite-image"));
    }

    #[test]
    fn explains_why_a_request_was_rate_limited() {
        let no_access = "Quota exceeded for metric: x_free_tier_requests, limit: 0, model: m, description: per minute";
        assert!(matches!(rate_limit_error(no_access), ApiError::Other(m) if m.contains("doesn't include this model")));
        let daily = "Quota exceeded for metric: x_free_tier_requests, limit: 20, model: m, description: Generate content requests per day limit exceeded";
        assert!(matches!(rate_limit_error(daily), ApiError::Other(m) if m.contains("today")));
        assert!(matches!(rate_limit_error("Too many requests, limit: 10"), ApiError::RateLimited));
    }

    #[test]
    fn works_out_which_models_are_free() {
        let none = Value::Null;
        let priced = |a: &str, b: &str| json!({"pricing": {"prompt": a, "completion": b}});
        assert_eq!(price_of("openrouter", "x/y:free", &none), Price::Free);
        assert_eq!(price_of("openrouter", "x/y", &priced("0.0000", "0")), Price::Free);
        assert_eq!(price_of("openrouter", "x/y", &priced("0.000003", "0.000015")), Price::Paid);
        assert_eq!(price_of("openai", "gpt-example", &none), Price::Paid);
        assert_eq!(price_of("gemini", "gemini-flash-lite-example", &none), Price::Free);
        assert_eq!(price_of("gemini", "gemini-pro-example", &none), Price::Unknown);
        assert_eq!(price_of("custom", "some-model", &none), Price::Unknown);
    }
}
