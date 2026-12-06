//! Gemini voices for read-aloud. Text goes to Gemini's speech models and comes back as
//! audio, which is saved so the same passage is never paid for (or counted) twice.
//!
//! Free tiers allow only a few speech requests a day, and each speech model has its own
//! allowance, so when one model says "limit reached" the next one is tried.

use std::path::Path;
use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::claude::ApiError;
use crate::openai::rate_limit_error;

/// The longest passage sent in one request (characters).
pub const MAX_CHARS: usize = 6000;

pub struct Tts {
    http: reqwest::Client,
    /// Speech models this key can use, best first (looked up once).
    models: Mutex<Option<Vec<String>>>,
}

/// Gemini's own API sits next to its OpenAI-compatible one.
fn native_base(base_url: &str) -> String {
    base_url.trim_end_matches('/').trim_end_matches("/openai").to_string()
}

/// Order speech models: released before preview, full before lite, newest first.
fn rank(models: &mut [String]) {
    let version = |m: &str| -> f64 {
        m.split('-').find_map(|p| p.parse::<f64>().ok()).unwrap_or(0.0)
    };
    models.sort_by(|a, b| {
        let key = |m: &str| (m.contains("preview"), m.contains("lite"));
        key(a).cmp(&key(b)).then(version(b).total_cmp(&version(a)))
    });
}

/// A stable name for a cached clip (FNV-1a; the same text and voice always give the same file).
pub fn cache_name(voice: &str, text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in voice.bytes().chain([0u8]).chain(text.bytes()) {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("gemini-{voice}-{h:016x}-{}.wav", text.len())
}

/// 16-bit mono PCM -> WAV file.
pub fn wav(pcm: &[u8], rate: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + pcm.len());
    let len = pcm.len() as u32;
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

impl Tts {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(240))
            .build()
            .expect("HTTP client");
        Tts { http, models: Mutex::new(None) }
    }

    async fn speech_models(&self, base: &str, key: &str) -> Result<Vec<String>, ApiError> {
        let mut cached = self.models.lock().await;
        if let Some(m) = cached.as_ref() {
            return Ok(m.clone());
        }
        let resp = self
            .http
            .get(format!("{base}/models?pageSize=1000"))
            .header("x-goog-api-key", key)
            .send()
            .await
            .map_err(|_| ApiError::Connection)?;
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.map_err(|_| ApiError::Connection)?;
        if status == 400 || status == 401 || status == 403 {
            return Err(ApiError::Auth);
        }
        let mut models: Vec<String> = body["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["name"].as_str())
            .map(|n| n.trim_start_matches("models/").to_string())
            .filter(|n| n.contains("tts"))
            .collect();
        if models.is_empty() {
            return Err(ApiError::Other("This Gemini key can't use any speech models.".into()));
        }
        rank(&mut models);
        *cached = Some(models.clone());
        Ok(models)
    }

    /// Speak `text` in a Gemini voice; returns a WAV file. Uses the saved copy if there is one.
    pub async fn speak(&self, base_url: &str, key: &str, voice: &str, text: &str, cache_dir: &Path) -> Result<Vec<u8>, ApiError> {
        let path = cache_dir.join(cache_name(voice, text));
        if let Ok(bytes) = std::fs::read(&path) {
            return Ok(bytes);
        }
        let base = native_base(base_url);
        let models = self.speech_models(&base, key).await?;
        let mut last = ApiError::RateLimited;
        for model in &models {
            match self.request(&base, key, model, voice, text).await {
                Ok(audio) => {
                    let _ = std::fs::create_dir_all(cache_dir);
                    let tmp = path.with_extension("tmp");
                    if std::fs::write(&tmp, &audio).is_ok() {
                        let _ = std::fs::rename(&tmp, &path);
                    }
                    return Ok(audio);
                }
                // This model's allowance is used up (or it isn't available): try the next one.
                Err(e @ (ApiError::RateLimited | ApiError::Other(_))) if is_quota(&e) => last = e,
                Err(e) => return Err(e),
            }
        }
        Err(match last {
            ApiError::RateLimited => ApiError::RateLimited,
            _ => ApiError::Other(
                "Today's free Gemini speech is used up (Google allows only a few requests a day). \
                 Parts already heard are saved and replay for free. Try again tomorrow, or switch to an offline natural voice."
                    .into(),
            ),
        })
    }

    async fn request(&self, base: &str, key: &str, model: &str, voice: &str, text: &str) -> Result<Vec<u8>, ApiError> {
        let body = json!({
            "contents": [{"parts": [{"text": text}]}],
            "generationConfig": {
                "responseModalities": ["AUDIO"],
                "speechConfig": {"voiceConfig": {"prebuiltVoiceConfig": {"voiceName": voice}}}
            }
        });
        let resp = self
            .http
            .post(format!("{base}/models/{model}:generateContent"))
            .header("x-goog-api-key", key)
            .json(&body)
            .send()
            .await
            .map_err(|_| ApiError::Connection)?;
        let status = resp.status().as_u16();
        let text_body = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text_body).unwrap_or(Value::Null);
        if status != 200 {
            let msg = v["error"]["message"].as_str().unwrap_or(text_body.trim()).to_string();
            return Err(match status {
                401 | 403 => ApiError::Auth,
                429 => rate_limit_error(&msg),
                404 => ApiError::Other(format!("not found: {model}")),
                _ => ApiError::Other(msg.chars().take(300).collect()),
            });
        }
        let parts = v["candidates"][0]["content"]["parts"].as_array().cloned().unwrap_or_default();
        let mut pcm = Vec::new();
        let mut rate = 24000;
        for p in &parts {
            let Some(data) = p["inlineData"]["data"].as_str() else { continue };
            let mime = p["inlineData"]["mimeType"].as_str().unwrap_or("");
            if let Some(r) = mime.split(';').find_map(|s| s.trim().strip_prefix("rate=")) {
                rate = r.parse().unwrap_or(rate);
            }
            pcm.extend(base64::engine::general_purpose::STANDARD.decode(data).map_err(|_| ApiError::Other("Gemini sent audio Lectern couldn't read.".into()))?);
        }
        if pcm.is_empty() {
            let why = v["candidates"][0]["finishReason"].as_str().unwrap_or("no audio");
            return Err(ApiError::Other(format!("Gemini didn't return any speech ({why}).")));
        }
        Ok(wav(&pcm, rate))
    }
}

/// Errors worth trying another speech model for.
fn is_quota(e: &ApiError) -> bool {
    match e {
        ApiError::RateLimited => true,
        ApiError::Other(m) => m.contains("today") || m.contains("doesn't include this model") || m.starts_with("not found"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_speech_models() {
        let mut m: Vec<String> = ["gemini-1.5-flash-preview-tts", "gemini-2.0-flash-lite-tts", "gemini-1.0-flash-tts", "gemini-2.0-flash-tts"]
            .map(String::from)
            .to_vec();
        rank(&mut m);
        assert_eq!(m, ["gemini-2.0-flash-tts", "gemini-1.0-flash-tts", "gemini-2.0-flash-lite-tts", "gemini-1.5-flash-preview-tts"]);
    }

    #[test]
    fn wraps_pcm_as_wav() {
        let w = wav(&[0, 0, 1, 0], 24000);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(&w[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 24000);
        assert_eq!(u32::from_le_bytes(w[40..44].try_into().unwrap()), 4);
        assert_eq!(w.len(), 48);
    }

    #[test]
    fn cache_names_are_stable() {
        assert_eq!(cache_name("Kore", "Hello."), cache_name("Kore", "Hello."));
        assert_ne!(cache_name("Kore", "Hello."), cache_name("Puck", "Hello."));
        assert_eq!(native_base("https://g.example/v1beta/openai/"), "https://g.example/v1beta");
    }
}
