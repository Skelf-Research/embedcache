//! LLM client abstraction for chunking

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// LLM provider type
#[derive(Debug, Clone, PartialEq)]
pub enum LLMProvider {
    Ollama,
    OpenAI,
    Anthropic,
}

impl LLMProvider {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "ollama" => Some(Self::Ollama),
            "openai" => Some(Self::OpenAI),
            "anthropic" => Some(Self::Anthropic),
            _ => None,
        }
    }

    /// Model used when `LLM_MODEL` is not set
    pub fn default_model(&self) -> &'static str {
        match self {
            Self::Ollama | Self::OpenAI => "llama3",
            Self::Anthropic => "claude-opus-5-5",
        }
    }
}

/// Configuration for LLM-based chunking
#[derive(Debug, Clone)]
pub struct LLMConfig {
    pub provider: LLMProvider,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub timeout_secs: u64,
}

impl LLMConfig {
    /// Create LLMConfig from server config if LLM is configured
    pub fn from_server_config(config: &crate::config::ServerConfig) -> Option<Self> {
        let provider_str = config.llm_provider.as_ref()?;
        let provider = LLMProvider::from_str(provider_str)?;

        let model = config
            .llm_model
            .clone()
            .unwrap_or_else(|| provider.default_model().to_string());

        Some(Self {
            provider,
            model,
            base_url: config.llm_base_url.clone(),
            api_key: config.llm_api_key.clone(),
            timeout_secs: config.llm_timeout,
        })
    }
}

/// Trait for LLM client implementations
#[async_trait]
pub trait LLMClient: Send + Sync {
    async fn complete(&self, prompt: &str) -> Result<String>;
}

/// HTTP-based LLM client for Ollama
pub struct OllamaClient {
    base_url: String,
    model: String,
    client: reqwest::Client,
}

impl OllamaClient {
    pub fn new(config: &LLMConfig) -> Self {
        let base_url = config
            .base_url
            .clone()
            .unwrap_or_else(|| "http://localhost:11434".to_string());

        Self {
            base_url,
            model: config.model.clone(),
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(config.timeout_secs))
                .build()
                .expect("Failed to create HTTP client"),
        }
    }
}

#[derive(Serialize)]
struct OllamaRequest {
    model: String,
    prompt: String,
    stream: bool,
}

#[derive(Deserialize)]
struct OllamaResponse {
    response: String,
}

#[async_trait]
impl LLMClient for OllamaClient {
    async fn complete(&self, prompt: &str) -> Result<String> {
        let request = OllamaRequest {
            model: self.model.clone(),
            prompt: prompt.to_string(),
            stream: false,
        };

        let response = self
            .client
            .post(format!("{}/api/generate", self.base_url))
            .json(&request)
            .send()
            .await?;

        let ollama_response: OllamaResponse = response.json().await?;
        Ok(ollama_response.response)
    }
}

/// HTTP-based LLM client for OpenAI-compatible APIs
pub struct OpenAIClient {
    base_url: String,
    model: String,
    api_key: String,
    client: reqwest::Client,
}

impl OpenAIClient {
    pub fn new(config: &LLMConfig) -> Result<Self> {
        let api_key = config
            .api_key
            .clone()
            .ok_or_else(|| anyhow::anyhow!("OpenAI API key is required"))?;

        let base_url = config
            .base_url
            .clone()
            .unwrap_or_else(|| "https://api.openai.com/v1".to_string());

        Ok(Self {
            base_url,
            model: config.model.clone(),
            api_key,
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(config.timeout_secs))
                .build()?,
        })
    }
}

#[derive(Serialize)]
struct OpenAIMessage {
    role: String,
    content: String,
}

#[derive(Serialize)]
struct OpenAIRequest {
    model: String,
    messages: Vec<OpenAIMessage>,
}

#[derive(Deserialize)]
struct OpenAIChoice {
    message: OpenAIMessageResponse,
}

#[derive(Deserialize)]
struct OpenAIMessageResponse {
    content: String,
}

#[derive(Deserialize)]
struct OpenAIResponse {
    choices: Vec<OpenAIChoice>,
}

#[async_trait]
impl LLMClient for OpenAIClient {
    async fn complete(&self, prompt: &str) -> Result<String> {
        let request = OpenAIRequest {
            model: self.model.clone(),
            messages: vec![OpenAIMessage {
                role: "user".to_string(),
                content: prompt.to_string(),
            }],
        };

        let response = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await?;

        let openai_response: OpenAIResponse = response.json().await?;
        openai_response
            .choices
            .first()
            .map(|c| c.message.content.clone())
            .ok_or_else(|| anyhow::anyhow!("No response from OpenAI"))
    }
}

/// HTTP client for the Anthropic Messages API
pub struct AnthropicClient {
    base_url: String,
    model: String,
    api_key: String,
    client: reqwest::Client,
}

const ANTHROPIC_DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_MAX_TOKENS: u32 = 16000;

impl AnthropicClient {
    pub fn new(config: &LLMConfig) -> Result<Self> {
        let api_key = config
            .api_key
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Anthropic API key is required"))?;

        Ok(Self {
            base_url: Self::normalize_base_url(config.base_url.as_deref()),
            model: config.model.clone(),
            api_key,
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(config.timeout_secs))
                .build()?,
        })
    }

    /// Accepts `https://api.anthropic.com` or `https://api.anthropic.com/v1`.
    fn normalize_base_url(base_url: Option<&str>) -> String {
        let base = base_url
            .unwrap_or(ANTHROPIC_DEFAULT_BASE_URL)
            .trim_end_matches('/');
        if base.ends_with("/v1") {
            base.to_string()
        } else {
            format!("{}/v1", base)
        }
    }

    /// Full URL of the Messages endpoint
    pub fn messages_url(&self) -> String {
        format!("{}/messages", self.base_url)
    }
}

#[derive(Serialize)]
struct AnthropicRequest {
    model: String,
    max_tokens: u32,
    messages: Vec<OpenAIMessage>,
}

#[derive(Deserialize)]
struct AnthropicContentBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct AnthropicResponse {
    content: Vec<AnthropicContentBlock>,
}

#[async_trait]
impl LLMClient for AnthropicClient {
    async fn complete(&self, prompt: &str) -> Result<String> {
        let request = AnthropicRequest {
            model: self.model.clone(),
            max_tokens: ANTHROPIC_MAX_TOKENS,
            messages: vec![OpenAIMessage {
                role: "user".to_string(),
                content: prompt.to_string(),
            }],
        };

        let response = self
            .client
            .post(self.messages_url())
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&request)
            .send()
            .await?
            .error_for_status()?;

        let anthropic_response: AnthropicResponse = response.json().await?;
        let text: String = anthropic_response
            .content
            .into_iter()
            .filter(|block| block.kind == "text")
            .filter_map(|block| block.text)
            .collect();
        if text.is_empty() {
            anyhow::bail!("No text in response from Anthropic");
        }
        Ok(text)
    }
}

/// Create an LLM client based on configuration
pub fn create_llm_client(config: &LLMConfig) -> Result<Box<dyn LLMClient>> {
    match config.provider {
        LLMProvider::Ollama => Ok(Box::new(OllamaClient::new(config))),
        LLMProvider::OpenAI => Ok(Box::new(OpenAIClient::new(config)?)),
        LLMProvider::Anthropic => Ok(Box::new(AnthropicClient::new(config)?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn anthropic_config(base_url: Option<&str>) -> LLMConfig {
        LLMConfig {
            provider: LLMProvider::Anthropic,
            model: LLMProvider::Anthropic.default_model().to_string(),
            base_url: base_url.map(str::to_string),
            api_key: Some("test-key".to_string()),
            timeout_secs: 5,
        }
    }

    #[test]
    fn anthropic_uses_anthropic_endpoint_by_default() {
        let client = AnthropicClient::new(&anthropic_config(None)).unwrap();
        assert_eq!(
            client.messages_url(),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn anthropic_base_url_with_or_without_version() {
        for base in ["https://api.anthropic.com", "https://api.anthropic.com/v1/"] {
            let client = AnthropicClient::new(&anthropic_config(Some(base))).unwrap();
            assert_eq!(
                client.messages_url(),
                "https://api.anthropic.com/v1/messages"
            );
        }
    }

    #[test]
    fn anthropic_requires_api_key() {
        let mut config = anthropic_config(None);
        config.api_key = None;
        assert!(AnthropicClient::new(&config).is_err());
    }

    #[test]
    fn default_model_depends_on_provider() {
        assert_eq!(LLMProvider::Ollama.default_model(), "llama3");
        assert!(LLMProvider::Anthropic
            .default_model()
            .starts_with("claude-"));
    }
}
