use anyhow::{Result, ensure};
use clap::Parser;
use codex_oauth::{Client, Config, Provider, Request};
use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    process::ExitCode,
};

#[derive(Parser)]
#[command(
    name = "codex-oauth",
    version,
    about = "Call an LLM through a local account session"
)]
struct Args {
    #[arg(long, value_enum, default_value = "codex")]
    provider: Provider,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    system: Option<String>,
    #[arg(long)]
    auth_path: Option<PathBuf>,
    /// Trusted upstream override (receives credentials).
    #[arg(long)]
    base_url: Option<String>,
    #[arg(long)]
    grok_client_version: Option<String>,
    #[arg(long)]
    login: bool,
    #[arg(long)]
    list_models: bool,
    #[arg(long)]
    stream: bool,
    #[arg(long)]
    json: bool,
    /// Reads standard input when omitted.
    prompt: Vec<String>,
}
#[tokio::main]
async fn main() -> ExitCode {
    match run(Args::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("codex-oauth: {e}");
            ExitCode::FAILURE
        }
    }
}
async fn run(args: Args) -> Result<ExitCode> {
    ensure!(
        !args.list_models || args.provider != Provider::Codex,
        "--list-models requires Grok or Cursor"
    );
    let mut client = Client::new(Config {
        provider: args.provider,
        model: args.model,
        auth_path: args.auth_path,
        base_url: args.base_url,
        grok_client_version: args.grok_client_version,
        ..Default::default()
    })?;
    if args.login {
        client.login().await?;
        println!("Cursor SDK login completed.");
        return Ok(ExitCode::SUCCESS);
    }
    if args.list_models {
        println!(
            "{}",
            serde_json::to_string_pretty(&client.list_models().await?)?
        );
        return Ok(ExitCode::SUCCESS);
    }
    let mut prompt = args.prompt.join(" ");
    if prompt.trim().is_empty() {
        prompt.clear();
        io::stdin().read_to_string(&mut prompt)?;
    }
    if prompt.trim().is_empty() {
        eprintln!("No prompt provided.");
        return Ok(ExitCode::from(2));
    }
    let mut messages = Vec::new();
    if let Some(sys) = args.system.filter(|v| !v.is_empty()) {
        messages.push(json!({"role":"system","content":sys}));
    }
    messages.push(json!({"role":"user","content":prompt.trim()}));
    let req = Request {
        messages: Some(messages),
        ..Request::default()
    };
    if args.stream && !args.json {
        let mut out = io::stdout().lock();
        client
            .stream_events(&req, |event| {
                if args.provider == Provider::Grok {
                    for choice in event["choices"].as_array().into_iter().flatten() {
                        if choice["index"].as_u64().unwrap_or(0) == 0 {
                            write!(
                                out,
                                "{}",
                                choice
                                    .pointer("/delta/content")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                            )?;
                        }
                    }
                } else if event["type"] == "response.output_text.delta" {
                    write!(out, "{}", event["delta"].as_str().unwrap_or(""))?;
                }
                out.flush()?;
                Ok(())
            })
            .await?;
        writeln!(out)?;
    } else {
        let response = client.complete(&req).await?;
        if args.json {
            println!("{}", serde_json::to_string_pretty(&response)?);
        } else {
            println!("{}", response.content);
        }
    }
    client.close().await;
    Ok(ExitCode::SUCCESS)
}
