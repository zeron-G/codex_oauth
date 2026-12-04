use anyhow::{Result, anyhow};
use codex_oauth::{Client, Config, Provider, Request};
use serde_json::{Value, json};
use std::fs;

fn cursor_config() -> Result<(tempfile::TempDir, Config)> {
    let sdk = tempfile::tempdir()?;
    let package = sdk.path().join("node_modules/@cursor/sdk");
    fs::create_dir_all(&package)?;
    fs::write(
        package.join("index.js"),
        include_bytes!("fixtures/cursor-sdk.cjs"),
    )?;
    let cfg = Config {
        provider: Provider::Cursor,
        cursor_sdk_dir: Some(sdk.path().into()),
        ..Default::default()
    };
    Ok((sdk, cfg))
}
fn lookup() -> Request {
    Request {
        instructions: Some("Use my tools".into()),
        model: Some("other-model".into()),
        tools: Some(vec![
            json!({"name":"lookup","input_schema":{"type":"object"}}),
        ]),
        ..Request::text("Look up two IDs")
    }
}
fn reply(id: &str, content: &str) -> Request {
    Request {
        messages: Some(vec![
            json!({"role":"tool","tool_call_id":id,"content":content}),
        ]),
        ..Default::default()
    }
}
#[tokio::test]
async fn cursor_preserves_pending_parallel_calls_and_model() -> Result<()> {
    let (_sdk, cfg) = cursor_config()?;
    let mut client = Client::new(cfg)?;
    let first = client.complete(&lookup()).await?;
    let first = &first.tool_calls[0];
    assert_eq!(first.name, "lookup");
    assert!(client.list_models().await.is_err());
    assert!(client.complete(&reply("wrong", "ignored")).await.is_err());
    let next = client.complete(&reply(&first.id, "ONE")).await?;
    let second = &next.tool_calls[0];
    assert_ne!(first.id, second.id);
    assert_eq!(
        serde_json::from_str::<Value>(&second.arguments)?["id"],
        "two"
    );
    let result = client.complete(&reply(&second.id, "TWO")).await?;
    assert_eq!(result.content, "ONE/TWO");
    assert_eq!(result.model, "other-model");
    assert_eq!(result.usage.total_tokens, 7);
    assert!(client.complete(&reply(&second.id, "late")).await.is_err());
    Ok(())
}
#[tokio::test]
async fn cursor_delivers_incremental_events_and_releases_cancelled_runs() -> Result<()> {
    let (_sdk, cfg) = cursor_config()?;
    let mut client = Client::new(cfg)?;
    client.login().await?;
    assert_eq!(
        client.list_models().await?["data"][0]["id"],
        "composer-test"
    );
    let req = Request::text("streaming");
    let mut events = Vec::new();
    client
        .stream_events(&req, |e| {
            events.push(e.clone());
            Ok(())
        })
        .await?;
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["delta"], "one");
    assert_eq!(events[1]["delta"], "two");
    assert_eq!(events[2]["type"], "response.completed");
    assert!(
        client
            .stream_events(&req, |_| Err(anyhow!("stop")))
            .await
            .is_err()
    );
    assert!(client.complete(&Request::text("fail")).await.is_err());
    let call = client.complete(&lookup()).await?;
    client.close().await;
    assert!(
        client
            .complete(&reply(&call.tool_calls[0].id, "late"))
            .await
            .is_err()
    );
    assert_eq!(
        client.create_response(&Request::text("recovered")).await?["content"],
        "recovered"
    );
    Ok(())
}

#[test]
fn providers_reject_unsafe_or_misrouted_configuration() {
    for url in [
        "http://external.example",
        "https://user@localhost",
        "https://localhost/?secret=x",
        "file:///tmp/x",
    ] {
        assert!(
            Client::new(Config {
                provider: Provider::Grok,
                base_url: Some(url.into()),
                ..Default::default()
            })
            .is_err()
        );
    }
    for key in ["Authorization", "Cookie", "Host", "ChatGPT-Account-ID"] {
        assert!(
            Client::new(Config {
                extra_headers: [(key.into(), "fake".into())].into(),
                ..Default::default()
            })
            .is_err()
        );
    }
    assert!(
        Client::new(Config {
            provider: Provider::Cursor,
            auth_path: Some("unused".into()),
            ..Default::default()
        })
        .is_err()
    );
}
