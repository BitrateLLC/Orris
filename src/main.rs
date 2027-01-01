use orris::{check, config::Config};
use std::io::IsTerminal;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

const USAGE: &str = "Usage: orris [COMMAND] [-c FILE]

  (none)      Run the agent
  check       Look whether the agent can do its work with these settings
  upgrade     Install the latest release; takes the options of install.sh
  template    Make or delete templates; see 'orris template --help'
  uninstall   Remove Orris with its settings, records and account

  -c, --config FILE   Settings (default: config.json next to the program)
  -V, --version";

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal())
        .init();

    if let Err(err) = start(std::env::args().skip(1).collect()).await {
        eprintln!("{err}");
        std::process::exit(1);
    }
}

async fn start(args: Vec<String>) -> Result<(), String> {
    let mut only_check = false;
    let mut file = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-V" | "--version" => {
                println!("orris {}", orris::VERSION);
                return Ok(());
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "upgrade" | "uninstall" | "template" if file.is_none() && !only_check => {
                return installer(&args);
            }
            "check" => only_check = true,
            "-c" | "--config" => {
                let path = rest.next().ok_or(format!("{arg} needs a file"))?;
                file = Some(PathBuf::from(path));
            }
            other => return Err(format!("unknown argument '{other}'\n\n{USAGE}")),
        }
    }
    let file = file.map_or_else(Config::default_path, Ok)?;
    let config = Config::load(&file)?;
    if !only_check {
        return orris::run(config).await;
    }
    let good = check::check(&config).await.map_err(|bad| bad.join("\n"))?;
    println!("{}", good.join("\n"));
    Ok(())
}

/// Hands over to the script that installed the program.
fn installer(args: &[String]) -> Result<(), String> {
    let script = Config::default_path()?.with_file_name("install.sh");
    let err = std::process::Command::new("bash")
        .arg(&script)
        .args(args)
        .exec();
    Err(format!("cannot run {}: {err}", script.display()))
}
