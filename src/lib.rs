//! Async clients for account-backed Codex, Grok and Cursor sessions.
//! Each client owns its authentication state or live Cursor conversation.
mod auth;
mod cursor;
mod http;
mod protocol;

use anyhow::{Result, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{path::PathBuf, time::Duration};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Provider {
    #[default]
    Codex,
    Grok,
    Cursor,
}

impl Provider {
    pub fn default_model(self) -> &'static str {
        match self {
            Self::Codex => "gpt-5.5",
            Self::Grok => "grok-build",
            Self::Cursor => "composer-2.5",
        }
    }
}

#[derive(Default)]
pub struct Config {
    pub provider: Provider,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub auth_path: Option<PathBuf>,
    pub refresh_url: Option<String>,
    pub grok_client_version: Option<String>,
    pub timeout: Option<Duration>,
    /// Directory containing node_modules/@cursor/sdk.
    pub cursor_sdk_dir: Option<PathBuf>,
    /// Keep rotated credentials only in this client.
    pub memory_only_refresh: bool,
    /// Additional non-credential request headers for HTTP providers.
    pub extra_headers: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Request {
    pub input: Option<Value>,
    pub messages: Option<Vec<Value>>,
    pub instructions: Option<String>,
    pub model: Option<String>,
    pub tools: Option<Vec<Value>>,
    pub extra_body: Map<String, Value>,
}

impl Request {
    pub fn text(prompt: impl Into<String>) -> Self {
        Self {
            input: Some(Value::String(prompt.into())),
            ..Self::default()
        }
    }
}

#[derive(Default, Debug, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Serialize)]
pub struct LlmResponse {
    pub content: String,
    pub model: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    #[serde(skip_serializing)]
    pub raw: Value,
}

enum Backend {
    Http(http::Transport),
    Cursor(cursor::Cursor),
}

/// An HTTP status returned by an inference or model-list endpoint.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hint = match self.status {
            401 => "Sign in again",
            403 => "Account or model access denied",
            426 => "Update the Grok CLI version",
            429 => "Quota or rate limit reached",
            _ => "Request failed",
        };
        write!(f, "Provider HTTP {}. {hint}", self.status)
    }
}
impl std::error::Error for ApiError {}

pub struct Client(Backend);

impl Client {
    pub fn new(config: Config) -> Result<Self> {
        ensure!(
            config.timeout.is_none_or(|v| !v.is_zero()),
            "timeout must be positive"
        );
        ensure!(
            config.grok_client_version.is_none() || config.provider == Provider::Grok,
            "--grok-client-version requires Grok"
        );
        let backend = if config.provider == Provider::Cursor {
            ensure!(
                config.base_url.is_none()
                    && config.auth_path.is_none()
                    && config.refresh_url.is_none(),
                "Cursor browser credentials and upstream are managed by the SDK"
            );
            Backend::Cursor(cursor::Cursor::new(config))
        } else {
            Backend::Http(http::Transport::new(config)?)
        };
        Ok(Self(backend))
    }

    pub async fn complete(&mut self, request: &Request) -> Result<LlmResponse> {
        match &mut self.0 {
            Backend::Http(client) => client.complete(request).await,
            Backend::Cursor(client) => client.turn(request, |_| Ok(())).await,
        }
    }

    pub async fn create_response(&mut self, request: &Request) -> Result<Value> {
        match &mut self.0 {
            Backend::Http(client) => client.raw(request).await,
            Backend::Cursor(client) => Ok(client.turn(request, |_| Ok(())).await?.raw),
        }
    }

    /// Delivers events as they arrive. Return an error to stop consuming.
    pub async fn stream_events(
        &mut self,
        request: &Request,
        emit: impl FnMut(&Value) -> Result<()>,
    ) -> Result<()> {
        match &mut self.0 {
            Backend::Http(client) => client.stream(request, emit).await,
            Backend::Cursor(client) => client.turn(request, emit).await.map(|_| ()),
        }
    }

    pub async fn list_models(&mut self) -> Result<Value> {
        match &mut self.0 {
            Backend::Http(client) => client.models().await,
            Backend::Cursor(client) => client.models().await,
        }
    }

    pub async fn login(&mut self) -> Result<()> {
        match &mut self.0 {
            Backend::Cursor(client) => client.login().await,
            _ => anyhow::bail!("--login requires Cursor"),
        }
    }
    /// Cancel any pending Cursor tool turn and release the bridge process.
    pub async fn close(&mut self) {
        if let Backend::Cursor(client) = &mut self.0 {
            client.close().await
        }
    }
}
