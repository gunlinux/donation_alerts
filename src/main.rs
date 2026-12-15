//! CLI entry point for the DonationAlerts consumer.

mod auth;
mod config;
mod publish;
mod stream;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "donationalerts",
    about = "DonationAlerts consumer: OAuth helper + live donation printer"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print the OAuth2 authorization URL to open in a browser.
    #[command(alias = "auth", alias = "url")]
    Login,
    /// Exchange the authorization code from the redirect URL for an access
    /// token and store it in .env.
    #[command(alias = "exchange")]
    Token {
        /// The `code` query parameter from the redirect URL.
        code: String,
    },
    /// Renew the access token using the stored refresh token.
    #[command(alias = "renew")]
    Refresh,
    /// Connect to DonationAlerts and print incoming donations as JSON lines.
    #[command(alias = "run")]
    Listen,
}

fn init_sentry() -> Option<sentry::ClientInitGuard> {
    if std::env::var_os("SENTRY_DSN").is_none() {
        let _ = dotenvy::from_filename(".env");
    }
    let dsn = std::env::var("SENTRY_DSN").ok()?;
    let dsn = dsn.trim();
    if dsn.is_empty() {
        return None;
    }
    let options = sentry::ClientOptions {
        release: sentry::release_name!(),
        ..Default::default()
    };
    Some(sentry::init((dsn, options)))
}

fn flush_sentry() {
    if let Some(client) = sentry::Hub::current().client() {
        client.flush(Some(std::time::Duration::from_secs(2)));
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _sentry = init_sentry();
    let cli = Cli::parse();
    let result = run(cli).await;
    if let Err(err) = &result {
        sentry::integrations::anyhow::capture_anyhow(err);
        flush_sentry();
    }
    result
}

async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Login => {
            let config = config::Config::load()?;
            println!("{}", auth::authorize_url(&config)?);
        }
        Command::Token { code } => {
            let config = config::Config::load()?;
            auth::exchange_and_store(&config, &code).await?;
        }
        Command::Refresh => {
            let mut config = config::Config::load()?;
            auth::refresh_and_store(&mut config).await?;
        }
        Command::Listen => {
            let mut config = config::Config::load()?;
            stream::listen(&mut config).await?;
        }
    }

    Ok(())
}
