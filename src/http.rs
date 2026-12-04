use crate::{
    Config, LlmResponse, Provider, Request,
    auth::{self, Auth},
    protocol,
};
use anyhow::{Context, Result, ensure};
use futures_util::TryStreamExt;
use reqwest::{
    Client, Method, Response, Url,
    header::{ACCEPT, CONTENT_TYPE},
};
use serde_json::Value;
use std::{io, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};
use tokio_util::io::StreamReader;

pub struct Transport {
    provider: Provider,
    model: String,
    base: Url,
    version: Option<String>,
    http: Client,
    headers: reqwest::header::HeaderMap,
    auth: Auth,
}
impl Transport {
    pub fn new(config: Config) -> Result<Self> {
        let auth = Auth::new(&config)?;
        let (key, default) = match config.provider {
            Provider::Codex => (
                "CODEX_OAUTH_BASE_URL",
                "https://chatgpt.com/backend-api/codex",
            ),
            Provider::Grok => ("GROK_OAUTH_BASE_URL", "https://cli-chat-proxy.grok.com/v1"),
            Provider::Cursor => unreachable!(),
        };
        let base = auth::endpoint(
            &config
                .base_url
                .or_else(|| auth::env_text(key))
                .unwrap_or_else(|| default.into()),
        )?;
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in &config.extra_headers {
            let key = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .context("Invalid header name")?;
            ensure!(
                !matches!(
                    key.as_str(),
                    "authorization"
                        | "proxy-authorization"
                        | "host"
                        | "cookie"
                        | "chatgpt-account-id"
                        | "content-type"
                        | "accept"
                        | "x-xai-token-auth"
                        | "x-authenticateresponse"
                        | "x-grok-client-version"
                        | "x-grok-client-identifier"
                        | "x-grok-client-mode"
                ),
                "Protected provider header"
            );
            headers.insert(key, value.parse().context("Invalid header value")?);
        }
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(config.timeout.unwrap_or(Duration::from_secs(300)))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?;
        Ok(Self {
            provider: config.provider,
            model: config
                .model
                .unwrap_or_else(|| config.provider.default_model().into()),
            base,
            version: config.grok_client_version,
            http,
            headers,
            auth,
        })
    }
    async fn grok_version(&mut self) -> Result<&str> {
        if self.version.is_none() {
            self.version = auth::env_text("GROK_OAUTH_CLIENT_VERSION");
        }
        if self.version.is_none() {
            let mut cmd = Command::new("grok");
            cmd.arg("--version").kill_on_drop(true);
            if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await
                && out.status.success()
            {
                self.version = String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .find(|v| semver::Version::parse(v).is_ok())
                    .map(str::to_owned);
            }
        }
        self.version
            .as_deref()
            .filter(|v| semver::Version::parse(v).is_ok())
            .context("Set GROK_OAUTH_CLIENT_VERSION to the version reported by grok --version")
    }
    fn payload(&self, req: &Request, stream: bool) -> Result<Value> {
        match self.provider {
            Provider::Codex => protocol::codex_payload(req, &self.model, stream),
            _ => protocol::grok_payload(req, &self.model, stream),
        }
    }
    fn path(&self) -> &'static str {
        if self.provider == Provider::Codex {
            "responses"
        } else {
            "chat/completions"
        }
    }
    async fn send(&mut self, path: &str, body: Option<&Value>, stream: bool) -> Result<Response> {
        let url = format!("{}/{}", self.base.as_str().trim_end_matches('/'), path);
        let mut rejected = None;
        loop {
            let tokens = self.auth.tokens(&self.http, rejected.as_deref()).await?;
            let method = if body.is_some() {
                Method::POST
            } else {
                Method::GET
            };
            let mut req = self
                .http
                .request(method, &url)
                .headers(self.headers.clone())
                .bearer_auth(&tokens.access)
                .header(CONTENT_TYPE, "application/json")
                .header(
                    ACCEPT,
                    if stream {
                        "text/event-stream"
                    } else {
                        "application/json"
                    },
                );
            if self.provider == Provider::Codex && !tokens.account.is_empty() {
                req = req.header("ChatGPT-Account-ID", tokens.account);
            }
            if self.provider == Provider::Grok
                && self.base.host_str() == Some("cli-chat-proxy.grok.com")
            {
                req = req
                    .header("x-grok-client-version", self.grok_version().await?)
                    .header("X-XAI-Token-Auth", "xai-grok-cli")
                    .header("x-authenticateresponse", "authenticate-response")
                    .header("x-grok-client-identifier", "codex-oauth")
                    .header("x-grok-client-mode", "headless");
            }
            if let Some(body) = body {
                req = req.json(body);
            }
            let resp = req
                .send()
                .await
                .map_err(|_| anyhow::anyhow!("HTTP transport failed"))?;
            if resp.status() == 401 && rejected.is_none() {
                rejected = Some(tokens.access);
                continue;
            }
            if !resp.status().is_success() {
                return Err(crate::ApiError {
                    status: resp.status().as_u16(),
                }
                .into());
            }
            return Ok(resp);
        }
    }
    pub async fn models(&mut self) -> Result<Value> {
        ensure!(
            self.provider == Provider::Grok,
            "--list-models requires Grok or Cursor"
        );
        json_response(self.send("models", None, false).await?).await
    }
    pub async fn raw(&mut self, req: &Request) -> Result<Value> {
        let body = self.payload(req, false)?;
        let resp = self.send(self.path(), Some(&body), false).await?;
        json_response(resp).await
    }
    pub async fn complete(&mut self, req: &Request) -> Result<LlmResponse> {
        if self.provider == Provider::Grok {
            let data = self.raw(req).await?;
            let model = req.model.as_deref().unwrap_or(&self.model).trim();
            protocol::grok_response(data, model.strip_prefix("grok/").unwrap_or(model))
        } else {
            let mut acc = protocol::CodexOutput::default();
            self.stream(req, |event| {
                acc.push(event);
                Ok(())
            })
            .await?;
            let model = req.model.as_deref().unwrap_or(&self.model);
            acc.finish(model.strip_prefix("codex/").unwrap_or(model))
        }
    }
    pub async fn stream(
        &mut self,
        req: &Request,
        mut emit: impl FnMut(&Value) -> Result<()>,
    ) -> Result<()> {
        let body = self.payload(req, true)?;
        let resp = self.send(self.path(), Some(&body), true).await?;
        let grok = self.provider == Provider::Grok;
        if grok {
            ensure!(
                resp.headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream")),
                "Expected a Grok SSE response"
            );
        }
        let reader = StreamReader::new(
            resp.bytes_stream()
                .map_err(|_| io::Error::other("Interrupted response stream")),
        );
        let mut lines = BufReader::new(reader).lines();
        let mut frame = Vec::new();
        let mut finished = false;
        loop {
            let line = lines.next_line().await?;
            let eof = line.is_none();
            let line = line.as_deref().unwrap_or("").trim_start_matches('\u{feff}');
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.strip_prefix(' ').unwrap_or(data);
                if !grok {
                    if let Ok(event) = serde_json::from_str::<Value>(data)
                        && event.is_object()
                    {
                        ensure!(
                            !matches!(
                                event["type"].as_str(),
                                Some("error" | "response.failed" | "response.incomplete")
                            ),
                            "Codex stream reported a failed or incomplete response"
                        );
                        emit(&event)?;
                    }
                } else {
                    frame.push(data.to_owned());
                }
            } else if line.is_empty() && !frame.is_empty() {
                let data = frame.join("\n");
                frame.clear();
                if data.trim() == "[DONE]" {
                    return Ok(());
                }
                let event: Value =
                    serde_json::from_str(&data).context("Malformed Grok stream JSON")?;
                ensure!(
                    event.is_object()
                        && event.get("error").is_none()
                        && event["type"] != "error"
                        && event.get("choices").is_none_or(Value::is_array),
                    "Invalid Grok stream event"
                );
                finished |= event["choices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|c| !c["finish_reason"].is_null());
                emit(&event)?;
            }
            if eof {
                ensure!(
                    !grok || finished,
                    "Grok stream ended without a completion marker"
                );
                return Ok(());
            }
        }
    }
}
async fn json_response(resp: Response) -> Result<Value> {
    let data: Value = resp
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("Invalid provider JSON"))?;
    ensure!(
        data.is_object() && data.get("error").is_none(),
        "Provider returned an invalid response"
    );
    Ok(data)
}
