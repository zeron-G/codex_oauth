use crate::{LlmResponse, Request, ToolCall, Usage};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

pub(crate) fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
fn items(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
pub fn usage(v: &Value) -> Result<Usage> {
    let count = |key: &str, alt: &str, fallback: u64| -> Result<u64> {
        match v.get(key).or_else(|| v.get(alt)) {
            None => Ok(fallback),
            Some(Value::Null) => Ok(0),
            Some(x) => x
                .as_u64()
                .or_else(|| x.as_str()?.parse().ok())
                .context("Invalid usage count"),
        }
    };
    let input_tokens = count("input_tokens", "prompt_tokens", 0)?;
    let output_tokens = count("output_tokens", "completion_tokens", 0)?;
    Ok(Usage {
        input_tokens,
        output_tokens,
        total_tokens: count(
            "total_tokens",
            "total_tokens",
            input_tokens.saturating_add(output_tokens),
        )?,
    })
}

pub fn chat_tools(tools: &[Value]) -> Result<Vec<Value>> {
    tools
        .iter()
        .map(|tool| {
            ensure!(
                tool.get("type").is_none_or(|v| v == "function"),
                "Only function tools are supported"
            );
            let function = if tool["function"].is_object() {
                tool["function"].clone()
            } else {
                let mut f = json!({});
                for key in ["name", "description", "parameters", "strict"] {
                    if let Some(v) = tool.get(key) {
                        f[key] = v.clone();
                    }
                }
                if f.get("parameters").is_none()
                    && let Some(v) = tool.get("input_schema")
                {
                    f["parameters"] = v.clone();
                }
                f
            };
            ensure!(
                !s(&function, "name").trim().is_empty(),
                "Function tool requires a name"
            );
            Ok(json!({"type":"function","function":function}))
        })
        .collect()
}

pub fn history(req: &Request) -> Result<Vec<Value>> {
    match (&req.messages, &req.input) {
        (Some(v), None) if !v.is_empty() => Ok(v.clone()),
        (None, Some(Value::String(v))) => Ok(vec![json!({"role":"user","content":v})]),
        _ => anyhow::bail!("Supply nonempty messages or a single text input"),
    }
}

pub fn grok_payload(req: &Request, default: &str, stream: bool) -> Result<Value> {
    let selected = req.model.as_deref().unwrap_or(default).trim();
    let model = selected.strip_prefix("grok/").unwrap_or(selected);
    ensure!(
        !model.is_empty() && !model.starts_with("gpt-") && !model.starts_with("codex/"),
        "Select a Grok model"
    );
    let mut history = history(req)?;
    if let Some(system) = &req.instructions {
        history.insert(0, json!({"role":"system","content":system}));
    }
    let mut body = json!({"model":model,"messages":history,"stream":stream});
    if let Some(tools) = &req.tools {
        body["tools"] = json!(chat_tools(tools)?);
    }
    for (key, val) in &req.extra_body {
        ensure!(
            !matches!(
                key.as_str(),
                "model" | "messages" | "input" | "instructions" | "tools" | "stream"
            ),
            "Use the named request field {key}"
        );
        ensure!(
            key != "n" || val.as_u64() == Some(1),
            "Only n=1 is supported"
        );
        body[key] = val.clone();
    }
    Ok(body)
}

fn block_text(block: &Value) -> &str {
    block
        .as_str()
        .or_else(|| block["text"].as_str())
        .or_else(|| block["content"].as_str())
        .unwrap_or("")
}

pub fn codex_payload(req: &Request, default: &str, stream: bool) -> Result<Value> {
    let mut system = Vec::new();
    let input = if let Some(history) = &req.messages {
        let mut entries = Vec::new();
        for entry in history {
            let role = entry["role"].as_str().unwrap_or("user");
            let content = &entry["content"];
            let blocks = content
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(content));
            for block in blocks {
                let text = block_text(block);
                if role == "system" {
                    if !text.is_empty() {
                        system.push(text);
                    }
                } else {
                    match s(block, "type") {
                        "tool_use" => entries.push(json!({
                            "type": "function_call",
                            "name": s(block, "name"),
                            "arguments": block.get("input").cloned().unwrap_or(json!({})).to_string(),
                            "call_id": s(block, "id"),
                        })),
                        "tool_result" => entries.push(json!({
                            "type": "function_call_output",
                            "call_id": s(block, "tool_use_id"),
                            "output": s(block, "content"),
                        })),
                        _ if !text.is_empty() => entries.push(json!({"role": role, "content": text})),
                        _ => (),
                    }
                }
            }
        }
        json!(entries)
    } else {
        req.input.clone().context("Supply messages or input")?
    };
    let joined = system.join("\n");
    let instructions = req.instructions.as_deref().unwrap_or(&joined);
    let model = req.model.as_deref().unwrap_or(default);
    let instructions = if instructions.is_empty() {
        "You are a helpful assistant."
    } else {
        instructions
    };
    let mut body = json!({
        "model": model.strip_prefix("codex/").unwrap_or(model).trim(),
        "input": input,
        "stream": stream,
        "store": false,
        "instructions": instructions,
    });
    let mut functions = Vec::new();
    for tool in req.tools.iter().flatten() {
        if tool["type"] == "function" && tool.get("name").is_some() {
            functions.push(tool.clone());
            continue;
        }
        let f = if tool["type"] == "function" && tool["function"].is_object() {
            &tool["function"]
        } else {
            tool
        };
        if let Some(name) = f.get("name") {
            functions.push(json!({
                "type": "function",
                "name": name,
                "description": s(f, "description"),
                "parameters": f.get("input_schema").or_else(||f.get("parameters")).cloned().unwrap_or(json!({})),
            }));
        }
    }
    if !functions.is_empty() {
        body["tools"] = json!(functions);
    }
    body.as_object_mut().unwrap().extend(req.extra_body.clone());
    Ok(body)
}

pub fn grok_response(raw: Value, model: &str) -> Result<LlmResponse> {
    let msg = raw
        .pointer("/choices/0/message")
        .filter(|v| v.is_object())
        .context("Missing Chat Completion message")?;
    let content = match &msg["content"] {
        Value::Null => String::new(),
        v => v.as_str().context("Invalid message content")?.to_owned(),
    };
    let mut tool_calls = Vec::new();
    ensure!(
        msg["tool_calls"].is_null() || msg["tool_calls"].is_array(),
        "Invalid function calls"
    );
    for call in items(&msg["tool_calls"]) {
        let f = &call["function"];
        let arguments = f
            .get("arguments")
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_else(|| "{}".into());
        tool_calls.push(ToolCall {
            id: call["id"].as_str().context("Missing call ID")?.into(),
            name: f["name"].as_str().context("Missing function name")?.into(),
            arguments,
        });
    }
    Ok(LlmResponse {
        content,
        model: raw["model"].as_str().unwrap_or(model).into(),
        tool_calls,
        usage: usage(&raw["usage"])?,
        raw,
    })
}

#[derive(Default)]
pub struct CodexOutput {
    text: String,
    completed: Option<Value>,
    events: Vec<Value>,
}
impl CodexOutput {
    pub fn push(&mut self, event: &Value) {
        match s(event, "type") {
            "response.output_text.delta" => self.text.push_str(s(event, "delta")),
            "response.output_text.done" if self.text.is_empty() => {
                self.text.push_str(s(event, "text"))
            }
            "response.completed" if event["response"].is_object() => {
                self.completed = Some(event["response"].clone());
                self.events.clear();
            }
            _ => (),
        }
        if self.completed.is_none() {
            self.events.push(event.clone());
        }
    }
    pub fn finish(mut self, model: &str) -> Result<LlmResponse> {
        let raw = self
            .completed
            .unwrap_or_else(|| json!({"events":self.events}));
        let mut tool_calls = Vec::new();
        let extract = self.text.is_empty();
        for item in items(&raw["output"]) {
            match s(item, "type") {
                "message" if extract => {
                    for block in items(&item["content"]) {
                        if block["type"] == "output_text" {
                            self.text.push_str(s(block, "text"));
                        }
                    }
                }
                "function_call" => tool_calls.push(ToolCall {
                    id: item["call_id"].as_str().unwrap_or(s(item, "id")).into(),
                    name: s(item, "name").into(),
                    arguments: item["arguments"].as_str().unwrap_or("{}").into(),
                }),
                _ => (),
            }
        }
        Ok(LlmResponse {
            content: self.text,
            model: raw["model"].as_str().unwrap_or(model).into(),
            tool_calls,
            usage: usage(&raw["usage"])?,
            raw,
        })
    }
}

#[cfg(test)]
#[path = "protocol_tests.rs"]
mod tests;
