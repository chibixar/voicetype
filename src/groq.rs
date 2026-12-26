use crate::config::Config;
use anyhow::{anyhow, Context, Result};
use reqwest::blocking::{multipart, Client};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

#[derive(Deserialize)]
struct WhisperResponse {
    text: Option<String>,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[derive(Deserialize)]
struct ChatMessage {
    content: Option<String>,
}

#[derive(Deserialize)]
struct ApiErrorWrap {
    error: Option<ApiError>,
}

#[derive(Deserialize)]
struct ApiError {
    message: Option<String>,
}

pub struct GroqClient {
    client: Client,
    proxy: String,
}

impl GroqClient {
    pub fn new(proxy: &str) -> Result<Self> {
        let mut builder = Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30));

        if !proxy.is_empty() {
            builder = builder.proxy(reqwest::Proxy::all(proxy).context("Invalid PROXY URL")?);
        }

        let client = builder.build().context("Failed to build HTTP client")?;
        Ok(Self {
            client,
            proxy: proxy.to_string(),
        })
    }

    pub fn ensure_proxy(&mut self, proxy: &str) -> Result<()> {
        if self.proxy != proxy {
            *self = Self::new(proxy)?;
        }
        Ok(())
    }

    pub fn transcribe(&self, cfg: &Config, wav_bytes: Vec<u8>) -> Result<String> {
        match self.transcribe_with_model(cfg, &cfg.whisper_model, &wav_bytes) {
            Ok(text) => Ok(text),
            Err(TranscribeError::RateLimited(msg)) => {
                if let Some(fallback) = fallback_whisper_model(&cfg.whisper_model) {
                    eprintln!(
                        "[voicetype] {} hit 429 ({msg}), retrying with {fallback}",
                        cfg.whisper_model
                    );
                    self.transcribe_with_model(cfg, fallback, &wav_bytes)
                        .map_err(|e| anyhow!(e.into_message()))
                } else {
                    Err(anyhow!(msg))
                }
            }
            Err(TranscribeError::Other(e)) => Err(e),
        }
    }

    fn transcribe_with_model(
        &self,
        cfg: &Config,
        model: &str,
        wav_bytes: &[u8],
    ) -> std::result::Result<String, TranscribeError> {
        let file_part = multipart::Part::bytes(wav_bytes.to_vec())
            .file_name("audio.wav")
            .mime_str("audio/wav")
            .map_err(|e| TranscribeError::Other(e.into()))?;

        let mut form = multipart::Form::new()
            .part("file", file_part)
            .text("model", model.to_string())
            .text("temperature", "0")
            .text("response_format", "json");

        if !cfg.language.is_empty() {
            form = form.text("language", cfg.language.clone());
        }
        if !cfg.whisper_prompt.is_empty() {
            form = form.text("prompt", cfg.whisper_prompt.clone());
        }

        let resp = self
            .client
            .post("https://api.groq.com/openai/v1/audio/transcriptions")
            .bearer_auth(&cfg.groq_api_key)
            .multipart(form)
            .send()
            .context("Network/proxy request to Groq failed")
            .map_err(TranscribeError::Other)?;

        let status = resp.status();
        let body = resp.text().unwrap_or_default();

        if !status.is_success() {
            let msg = serde_json::from_str::<ApiErrorWrap>(&body)
                .ok()
                .and_then(|e| e.error)
                .and_then(|e| e.message)
                .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
            if status.as_u16() == 429 {
                return Err(TranscribeError::RateLimited(msg));
            }
            return Err(TranscribeError::Other(anyhow!(msg)));
        }

        let parsed: WhisperResponse = serde_json::from_str(&body)
            .context("Invalid Whisper JSON response")
            .map_err(TranscribeError::Other)?;
        Ok(parsed.text.unwrap_or_default().trim().to_string())
    }

    pub fn cleanup(&self, cfg: &Config, raw_text: &str) -> String {
        let payload = json!({
            "model": cfg.llm_model,
            "temperature": 0,
            "reasoning_effort": "low",
            "messages": [
                {
                    "role": "system",
                    "content": "You are a strict, minimal dictation cleaner. Fix ONLY punctuation, capitalization, filler words (um, uh), explicit mid-sentence self-corrections, and obvious phonetic transcription typos. NEVER paraphrase, reword grammar, or substitute words with different meanings. Preserve the speaker's exact words and language. Output ONLY the cleaned text with no quotes, preamble, or trailing newline."
                },
                {
                    "role": "user",
                    "content": raw_text
                }
            ]
        });

        let resp = match self
            .client
            .post("https://api.groq.com/openai/v1/chat/completions")
            .bearer_auth(&cfg.groq_api_key)
            .json(&payload)
            .send()
        {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[voicetype] LLM cleanup request failed: {e}");
                return raw_text.to_string();
            }
        };

        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            let body = resp.text().unwrap_or_default();
            eprintln!("[voicetype] LLM cleanup skipped ({code}): {body}");
            return raw_text.to_string();
        }

        if let Ok(parsed) = resp.json::<ChatResponse>() {
            if let Some(cleaned) = parsed
                .choices
                .into_iter()
                .next()
                .and_then(|c| c.message.content)
            {
                let trimmed = cleaned.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }

        raw_text.to_string()
    }
}

enum TranscribeError {
    RateLimited(String),
    Other(anyhow::Error),
}

impl TranscribeError {
    fn into_message(self) -> String {
        match self {
            Self::RateLimited(m) => m,
            Self::Other(e) => e.to_string(),
        }
    }
}

fn fallback_whisper_model(current: &str) -> Option<&'static str> {
    match current {
        "whisper-large-v3" => Some("whisper-large-v3-turbo"),
        "whisper-large-v3-turbo" => Some("whisper-large-v3"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_alternate_whisper_model_on_rate_limit() {
        assert_eq!(
            fallback_whisper_model("whisper-large-v3"),
            Some("whisper-large-v3-turbo")
        );
        assert_eq!(
            fallback_whisper_model("whisper-large-v3-turbo"),
            Some("whisper-large-v3")
        );
        assert_eq!(fallback_whisper_model("custom-model"), None);
    }
}
