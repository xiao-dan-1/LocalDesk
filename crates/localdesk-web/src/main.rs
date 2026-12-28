#![forbid(unsafe_code)]

use anyhow::Result;
use clap::Parser;
use localdesk_web::{cli::GatewayArgs, http::GatewayServer};
use std::io::Write;

#[tokio::main]
async fn main() -> Result<()> {
    let args = GatewayArgs::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_ansi(false)
        .init();
    let server = GatewayServer::bind(args).await?;
    println!("LOCALDESK_WEB_URL={}", server.url());
    if let Some(fp) = server.fingerprint() {
        println!("LOCALDESK_WEB_TLS_FINGERPRINT={fp}");
    }
    if let Some(token) = server.generated_token() {
        println!("LOCALDESK_WEB_ACCESS_TOKEN={token}");
    }
    std::io::stdout().flush()?;
    server.run().await
}
