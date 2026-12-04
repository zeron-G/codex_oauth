use super::*;
use serde_json::from_value;

#[test]
fn codex_system_blocks_and_tool_history() -> Result<()> {
    let request = from_value(json!({
        "model": "codex/example",
        "messages": [
            {"role":"system","content":[{"text":"first"},"second"]},
            {"role":"user","content":"start"},
            {"role":"assistant","content":[{"type":"tool_use","name":"f","id":"c","input":{"x":2}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":"four"}]}
        ],
        "tools":[{"name":"f","input_schema":{"type":"object"}}]
    }))?;
    let payload = codex_payload(&request, "fallback", true)?;
    assert_eq!(payload["instructions"], "first\nsecond");
    assert_eq!(payload["model"], "example");
    assert_eq!(payload["input"][1]["call_id"], "c");
    assert_eq!(
        serde_json::from_str::<Value>(s(&payload["input"][1], "arguments"))?,
        json!({"x":2})
    );
    assert_eq!(
        payload["input"][2],
        json!({"type":"function_call_output","call_id":"c","output":"four"})
    );
    assert_eq!(payload["tools"][0]["parameters"]["type"], "object");
    Ok(())
}

#[test]
fn grok_preserves_tool_history_and_rejects_routing_overrides() -> Result<()> {
    let history = json!([
        {"role":"assistant","content":null,"tool_calls":[{"id":"c","type":"function","function":{"name":"f","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"c","content":"four"}
    ]);
    let request = from_value(
        json!({"model":"grok/example","messages":history,"tools":[{"type":"function","function":{"name":"f","strict":true}}]}),
    )?;
    let payload = grok_payload(&request, "other", false)?;
    assert_eq!(payload["messages"], history);
    assert_eq!(payload["tools"][0]["function"]["strict"], true);
    assert_eq!(payload["model"], "example");
    for invalid in [
        json!({}),
        json!({"messages":[]}),
        json!({"messages":[],"input":"x"}),
        json!({"input":[]}),
        json!({"input":"x","model":"gpt-other"}),
        json!({"input":"x","extra_body":{"stream":true}}),
        json!({"input":"x","extra_body":{"n":2}}),
        json!({"input":"x","tools":[{"type":"web_search"}]}),
        json!({"input":"x","tools":[{}]}),
    ] {
        assert!(grok_payload(&from_value(invalid)?, "example", false).is_err());
    }
    Ok(())
}

#[test]
fn codex_collects_terminal_only_and_delta_only_responses() -> Result<()> {
    let mut terminal = CodexOutput::default();
    terminal.push(&json!({"type":"response.completed","response":{"model":"m","output":[
        {"type":"message","content":[{"type":"output_text","text":"one"},{"type":"output_text","text":"two"}]},
        {"type":"function_call","id":"call","name":"f","arguments":"{}"}],"usage":{"input_tokens":"2","output_tokens":3}}}));
    let result = terminal.finish("fallback")?;
    assert_eq!(
        (result.content.as_str(), result.model.as_str()),
        ("onetwo", "m")
    );
    assert_eq!(result.tool_calls[0].id, "call");
    assert_eq!(result.usage.total_tokens, 5);
    let mut partial = CodexOutput::default();
    partial.push(&json!({"type":"response.output_text.delta","delta":"one"}));
    partial.push(&json!({"type":"response.output_text.done","text":"one"}));
    let result = partial.finish("fallback")?;
    assert_eq!(result.content, "one");
    assert_eq!(result.raw["events"].as_array().unwrap().len(), 2);
    Ok(())
}

#[test]
fn grok_malformed_completions_fail() {
    for raw in [
        json!([]),
        json!({"choices":[]}),
        json!({"choices":[{"message":{"tool_calls":[{}]}}]}),
        json!({"choices":[{"message":{"content":42}}]}),
    ] {
        assert!(grok_response(raw, "m").is_err());
    }
}
