#![forbid(unsafe_code)]

use anyhow::Result;
use clap::Parser;
use localdesk_web::{cli::GatewayArgs, http::GatewayServer};

#[tokio::main]
async fn main() -> Result<()> {
    let args = GatewayArgs::parse();
    tracing_subscriber::fmt().with_writer(std::io::stderr).with_target(false).with_ansi(false).init();
    let server = GatewayServer::bind(args).await?;
    println!("LOCALDESK_WEB_URL={}", server.url());
    server.run().await
}
