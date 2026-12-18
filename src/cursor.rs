use crate::{
    Config, LlmResponse, Provider, Request, ToolCall,
    protocol::{self, s},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::HashSet, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    time::timeout,
};

struct Bridge {
    child: Child,
    output: Lines<BufReader<ChildStdout>>,
}
impl Bridge {
    async fn start(msg: &Value, sdk_dir: Option<&std::path::Path>) -> Result<Self> {
        // Embed the same SDK adapter as the Python wheel so installed binaries are relocatable.
        let mut cmd = Command::new("node");
        if let Some(dir) = sdk_dir {
            cmd.env("CODEX_OAUTH_CURSOR_SDK_DIR", dir);
        }
        let mut child = cmd
            .arg("-e")
            .arg(include_str!("codex_oauth/cursor_bridge.cjs"))
            .env_remove("CURSOR_API_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if msg["action"] == "login" {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .kill_on_drop(true)
            .spawn()
            .context("Cannot start the Cursor bridge. Check the Node installation")?;
        let output = BufReader::new(child.stdout.take().context("Missing bridge stdout")?).lines();
        let mut bridge = Self { child, output };
        bridge.write(msg).await?;
        Ok(bridge)
    }
    async fn write(&mut self, msg: &Value) -> Result<()> {
        let stdin = self
            .child
            .stdin
            .as_mut()
            .context("Cursor bridge input is closed")?;
        let mut line = serde_json::to_vec(msg)?;
        line.push(b'\n');
        stdin.write_all(&line).await?;
        stdin.flush().await?;
        Ok(())
    }
    async fn event(&mut self, limit: Duration) -> Result<Value> {
        let line = timeout(limit, self.output.next_line())
            .await
            .context("Cursor SDK timed out")??
            .context("Cursor SDK bridge exited before responding")?;
        let event: Value = serde_json::from_str(&line).context("Invalid Cursor SDK event")?;
        if event["type"] == "error" {
            bail!(
                "{}",
                match s(&event, "code") {
                    "sdk_unavailable" => "Install @cursor/sdk in the configured SDK directory",
                    "login_required" => "Run codex-oauth --provider cursor --login to sign in",
                    "run_failed" => "Cursor did not finish the run",
                    _ => "Cursor SDK request failed",
                }
            );
        }
        Ok(event)
    }
    async fn close(mut self) {
        drop(self.child.stdin.take());
        if timeout(Duration::from_secs(3), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }
}
struct Pending {
    bridge: Bridge,
    id: String,
    model: String,
}
pub struct Cursor {
    model: String,
    timeout: Duration,
    sdk_dir: Option<std::path::PathBuf>,
    pending: Option<Pending>,
}
impl Cursor {
    pub fn new(cfg: Config) -> Self {
        Self {
            model: cfg
                .model
                .unwrap_or_else(|| Provider::Cursor.default_model().into()),
            timeout: cfg.timeout.unwrap_or(Duration::from_secs(180)),
            sdk_dir: cfg.cursor_sdk_dir,
            pending: None,
        }
    }
    pub async fn close(&mut self) {
        if let Some(p) = self.pending.take() {
            p.bridge.close().await;
        }
    }
    async fn account(&mut self, action: &str) -> Result<Value> {
        ensure!(
            self.pending.is_none(),
            "Finish the pending Cursor tool call first"
        );
        let mut bridge = Bridge::start(&json!({"action":action}), self.sdk_dir.as_deref()).await?;
        let event = bridge.event(self.timeout).await;
        bridge.close().await;
        event
    }
    pub async fn login(&mut self) -> Result<()> {
        ensure!(
            self.account("login").await?["type"] == "done",
            "Unexpected login response"
        );
        Ok(())
    }
    pub async fn models(&mut self) -> Result<Value> {
        let event = self.account("models").await?;
        ensure!(
            event["type"] == "models" && event["data"].is_array(),
            "Unexpected model list"
        );
        Ok(json!({"data":event["data"]}))
    }
    pub async fn turn(
        &mut self,
        req: &Request,
        mut emit: impl FnMut(&Value) -> Result<()>,
    ) -> Result<LlmResponse> {
        ensure!(
            req.extra_body.is_empty(),
            "Cursor does not accept extra inference parameters"
        );
        let history = protocol::history(req)?;
        let last = history.last().context("Empty Cursor history")?;
        let model = req
            .model
            .clone()
            .or_else(|| self.pending.as_ref().map(|p| p.model.clone()))
            .unwrap_or_else(|| self.model.clone());
        let mut bridge = if let Some(p) = &self.pending {
            ensure!(
                model == p.model
                    && last["role"] == "tool"
                    && last["tool_call_id"] == p.id
                    && last["content"].is_string(),
                "Return the pending Cursor tool ID and a text result on the same client and model"
            );
            let mut pending = self.pending.take().unwrap();
            pending
                .bridge
                .write(&json!({"id":pending.id,"content":last["content"]}))
                .await?;
            pending.bridge
        } else {
            let message = start_message(req, &model, &history)?;
            Bridge::start(&message, self.sdk_dir.as_deref()).await?
        };
        let mut content = String::new();
        // Keep ownership on the future while reading. Cancellation drops the child.
        let result = loop {
            let event = match bridge.event(self.timeout).await {
                Ok(e) => e,
                Err(e) => break Err(e),
            };
            match s(&event, "type") {
                "text" => {
                    let delta = event["delta"]
                        .as_str()
                        .context("Invalid Cursor text event")?;
                    content.push_str(delta);
                    emit(&json!({"type":"response.output_text.delta","delta":delta}))?;
                }
                "tool" => {
                    let id = event["id"]
                        .as_str()
                        .context("Missing Cursor tool ID")?
                        .to_owned();
                    let call = ToolCall {
                        id: id.clone(),
                        name: event["name"].as_str().context("Missing tool name")?.into(),
                        arguments: event["arguments"]
                            .as_str()
                            .context("Missing tool arguments")?
                            .into(),
                    };
                    emit(
                        &json!({"type":"function_call","call_id":id,"name":call.name,"arguments":call.arguments}),
                    )?;
                    self.pending = Some(Pending {
                        bridge,
                        id,
                        model: model.clone(),
                    });
                    return Ok(LlmResponse {
                        content,
                        model,
                        tool_calls: vec![call],
                        usage: Default::default(),
                        raw: event,
                    });
                }
                "done" => {
                    let terminal = s(&event, "content");
                    if content.is_empty() && !terminal.is_empty() {
                        emit(&json!({"type":"response.output_text.delta","delta":terminal}))?;
                    }
                    if !terminal.is_empty() {
                        content = terminal.into();
                    }
                    let model = event["model"].as_str().unwrap_or(&model).to_owned();
                    emit(
                        &json!({"type":"response.completed","model":model,"usage":event["usage"]}),
                    )?;
                    break Ok(LlmResponse {
                        content,
                        model,
                        tool_calls: vec![],
                        usage: protocol::usage(&event["usage"])?,
                        raw: event,
                    });
                }
                _ => break Err(anyhow::anyhow!("Unexpected Cursor SDK event")),
            }
        };
        bridge.close().await;
        result
    }
}
fn start_message(req: &Request, model: &str, history: &[Value]) -> Result<Value> {
    let last = history.last().context("Empty Cursor history")?;
    ensure!(
        last["role"] == "user" && !s(last, "content").trim().is_empty(),
        "A new Cursor run must end with a nonempty user prompt"
    );
    let mut system: Vec<&str> = req
        .instructions
        .as_deref()
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    let mut turns = Vec::new();
    for msg in history {
        match s(msg, "role") {
            "system" | "developer" => system.push(
                msg["content"]
                    .as_str()
                    .context("Cursor requires text instructions")?,
            ),
            "user" | "assistant" | "tool"
                if msg["content"].is_null() || msg["content"].is_string() =>
            {
                turns.push(msg)
            }
            _ => bail!("Cursor supports text messages and tool history"),
        }
    }
    let tools = protocol::chat_tools(req.tools.as_deref().unwrap_or_default())?;
    let mut names = HashSet::new();
    ensure!(
        tools
            .iter()
            .all(|t| names.insert(s(&t["function"], "name"))),
        "Duplicate function name"
    );
    let prompt = if turns.len() == 1 {
        s(last, "content").into()
    } else {
        format!(
            "Continue this conversation from its last user message:\n{}",
            serde_json::to_string(&turns)?
        )
    };
    Ok(
        json!({"action":"run","model":model,"tools":tools,"system":system.join("\n\n"),"prompt":prompt}),
    )
}
