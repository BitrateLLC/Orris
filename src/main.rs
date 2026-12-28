use orris::{check, config::Config};
use std::io::IsTerminal;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal())
        .init();

    let command = std::env::args().nth(1);
    let outcome = match (command.as_deref(), Config::from_env()) {
        (Some("--version"), _) => {
            println!("orris {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        (Some(other), _) if other != "check" => Err(format!(
            "unknown command '{other}'; there is only 'check', or none to run the agent"
        )),
        (_, Err(err)) => Err(err),
        (Some(_), Ok(config)) => check::check(&config)
            .await
            .map(|good| println!("{}", good.join("\n")))
            .map_err(|bad| bad.join("\n")),
        (None, Ok(config)) => orris::run(config).await,
    };
    if let Err(err) = outcome {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
