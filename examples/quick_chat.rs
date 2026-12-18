use anyhow::Result;
use codex_oauth::{Client, Config, Request};

#[tokio::main]
async fn main() -> Result<()> {
    let mut client = Client::new(Config::default())?;
    let response = client
        .complete(&Request::text("Write a tiny haiku about local tools."))
        .await?;
    println!("{}", response.content);
    Ok(())
}
