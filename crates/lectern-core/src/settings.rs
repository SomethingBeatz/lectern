//! Which AI service Lectern uses, with a key and model remembered for each one.
//! Saved as `settings.json` in the data folder; keys never go back to the browser.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Claude, via the Anthropic Messages API (reads PDFs directly).
    Anthropic,
    /// Any service speaking the OpenAI chat-completions format (PDF pages sent as images).
    OpenAiCompatible,
}

pub struct ProviderInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    /// Fixed API address; `None` means the user supplies one (Custom).
    pub base_url: Option<&'static str>,
    /// Where to get a key.
    pub key_url: &'static str,
    pub default_model: Option<&'static str>,
    /// Environment variable that can supply the key (self-hosting).
    pub env_key: &'static str,
    pub note: &'static str,
}

pub const PROVIDERS: &[ProviderInfo] = &[
    ProviderInfo {
        id: "anthropic",
        label: "Claude (Anthropic)",
        kind: Kind::Anthropic,
        base_url: Some("https://api.anthropic.com/v1"),
        key_url: "https://console.anthropic.com/settings/keys",
        default_model: Some(crate::claude::MODEL),
        env_key: "ANTHROPIC_API_KEY",
        note: "Best results, especially for maths in PDFs. Paid per use.",
    },
    ProviderInfo {
        id: "openai",
        label: "OpenAI",
        kind: Kind::OpenAiCompatible,
        base_url: Some("https://api.openai.com/v1"),
        key_url: "https://platform.openai.com/api-keys",
        default_model: None,
        env_key: "OPENAI_API_KEY",
        note: "GPT models. Paid per use.",
    },
    ProviderInfo {
        id: "gemini",
        label: "Google Gemini",
        kind: Kind::OpenAiCompatible,
        base_url: Some("https://generativelanguage.googleapis.com/v1beta/openai"),
        key_url: "https://aistudio.google.com/apikey",
        default_model: None,
        env_key: "GEMINI_API_KEY",
        note: "Has a free tier with daily limits. Good at reading pages. Also unlocks Gemini voices for reading aloud.",
    },
    ProviderInfo {
        id: "openrouter",
        label: "OpenRouter",
        kind: Kind::OpenAiCompatible,
        base_url: Some("https://openrouter.ai/api/v1"),
        key_url: "https://openrouter.ai/settings/keys",
        default_model: None,
        env_key: "OPENROUTER_API_KEY",
        note: "One key for many models, including dozens of free ones.",
    },
    ProviderInfo {
        id: "custom",
        label: "Custom (OpenAI-compatible)",
        kind: Kind::OpenAiCompatible,
        base_url: None,
        key_url: "",
        default_model: None,
        env_key: "LECTERN_CUSTOM_API_KEY",
        note: "Any service that uses the OpenAI format, e.g. Groq, DeepSeek, Mistral or your own server.",
    },
];

pub fn provider(id: &str) -> Option<&'static ProviderInfo> {
    PROVIDERS.iter().find(|p| p.id == id)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProviderSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AiSettings {
    #[serde(default)]
    pub active: Option<String>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderSettings>,
}

/// Everything needed to make a request with the chosen service.
#[derive(Clone, Debug)]
pub struct Active {
    pub id: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

fn nonempty(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

impl AiSettings {
    /// Load saved settings, migrating the older `settings.env` (Claude key only),
    /// then fill gaps from environment variables.
    pub fn load(data_dir: &Path) -> Self {
        let mut s: AiSettings = std::fs::read_to_string(data_dir.join("settings.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        if !s.providers.contains_key("anthropic") {
            let legacy = dotenvy::from_path_iter(data_dir.join("settings.env"))
                .ok()
                .and_then(|it| it.flatten().find(|(k, _)| k == "ANTHROPIC_API_KEY").map(|(_, v)| v));
            if let Some(key) = nonempty(legacy) {
                s.providers.entry("anthropic".into()).or_default().api_key = Some(key);
                s.active.get_or_insert_with(|| "anthropic".into());
            }
        }
        s.apply_env();
        s
    }

    fn apply_env(&mut self) {
        let var = |k: &str| nonempty(std::env::var(k).ok());
        for p in PROVIDERS {
            if let Some(key) = var(p.env_key) {
                let entry = self.providers.entry(p.id.into()).or_default();
                entry.api_key.get_or_insert(key);
            }
        }
        if let Some(url) = var("LECTERN_CUSTOM_BASE_URL") {
            self.providers.entry("custom".into()).or_default().base_url.get_or_insert(url);
        }
        if let Some(id) = var("LECTERN_PROVIDER").filter(|id| provider(id).is_some()) {
            self.active.get_or_insert(id.clone());
            if let Some(model) = var("LECTERN_MODEL") {
                self.providers.entry(id).or_default().model.get_or_insert(model);
            }
        }
        // Nothing chosen yet: use the first service that's fully set up.
        if self.active.is_none() {
            self.active = PROVIDERS.iter().find(|p| self.resolve(p.id).is_some()).map(|p| p.id.to_string());
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = data_dir.join("settings.json");
        let tmp = data_dir.join("settings.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    /// The request details for one service, if it has everything it needs.
    pub fn resolve(&self, id: &str) -> Option<Active> {
        let info = provider(id)?;
        let saved = self.providers.get(id).cloned().unwrap_or_default();
        let api_key = nonempty(saved.api_key)?;
        let model = nonempty(saved.model).or(info.default_model.map(str::to_string))?;
        let base_url = nonempty(saved.base_url).or(info.base_url.map(str::to_string))?;
        Some(Active {
            id: info.id,
            label: info.label,
            kind: info.kind,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            model,
        })
    }

    /// A service's key and address, even if no model is chosen (for Gemini voices).
    pub fn key_for(&self, id: &str) -> Option<(String, String)> {
        let info = provider(id)?;
        let saved = self.providers.get(id).cloned().unwrap_or_default();
        let key = nonempty(saved.api_key)?;
        let base = nonempty(saved.base_url).or(info.base_url.map(str::to_string))?;
        Some((key, base))
    }

    pub fn active(&self) -> Option<Active> {
        self.active.as_deref().and_then(|id| self.resolve(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_legacy_claude_key_and_resolves_defaults() {
        let dir = std::env::temp_dir().join(format!("lectern-settings-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.env"), "ANTHROPIC_API_KEY=sk-ant-test\n").unwrap();
        let s = AiSettings::load(&dir);
        let a = s.active().expect("claude should be active");
        assert_eq!((a.id, a.model.as_str(), a.api_key.as_str()), ("anthropic", crate::claude::MODEL, "sk-ant-test"));
    }

    #[test]
    fn openai_compatible_needs_a_model_and_custom_needs_a_url() {
        let mut s = AiSettings::default();
        s.providers.insert("openrouter".into(), ProviderSettings { api_key: Some("k".into()), ..Default::default() });
        assert!(s.resolve("openrouter").is_none(), "no model chosen yet");
        s.providers.get_mut("openrouter").unwrap().model = Some("some/model:free".into());
        assert_eq!(s.resolve("openrouter").unwrap().base_url, "https://openrouter.ai/api/v1");
        s.providers.insert("custom".into(), ProviderSettings { api_key: Some("k".into()), model: Some("m".into()), base_url: None });
        assert!(s.resolve("custom").is_none(), "custom needs an address");
        s.providers.get_mut("custom").unwrap().base_url = Some("http://localhost:1234/v1/".into());
        assert_eq!(s.resolve("custom").unwrap().base_url, "http://localhost:1234/v1");
    }
}
