use std::io::{self, Write};
use std::path::PathBuf;
use std::process::exit;

use clap::{CommandFactory, FromArgMatches, Subcommand};
use fragpipe::mobile_lease;
use fragpipe::mobile_target::config::{CliOverrides, EffectiveConfig, MobileConfig};
use fragpipe::mobile_target::schema::{InventoryV1, Platform, SelectionError, SelectionResultV1};
use fragpipe::mobile_target::selector::select_target;

#[derive(Subcommand)]
enum Mobile {
    /// Select a device from a snapshot without acquiring or booting it.
    MobileTarget {
        /// Read the inventory from a file, or "-" for stdin.
        #[arg(long)]
        inventory: PathBuf,
        #[arg(long, default_value = "android")]
        platform: Platform,
        /// Override the default fragpipe/mobile.toml path.
        #[arg(long)]
        config: Option<PathBuf>,
        #[command(flatten)]
        overrides: CliOverrides,
        #[arg(long, required = true)]
        json: bool,
    },
    /// Manage a host-local mobile resource lease.
    #[command(subcommand)]
    MobileLease(mobile_lease::Lease),
}

fn target_reply(result: SelectionResultV1) -> i32 {
    if let SelectionResultV1::Error { code, .. } = &result {
        let _ = writeln!(io::stderr(), "mobile-target: {code:?}");
    }
    if let Err(error) = result.write_json_line(io::stdout().lock()) {
        let _ = writeln!(io::stderr(), "mobile-target: {error}");
        return 1;
    }
    result.exit_code() as i32
}

fn run_mobile(command: Mobile) -> i32 {
    match command {
        Mobile::MobileLease(lease) => mobile_lease::run(lease),
        Mobile::MobileTarget {
            inventory,
            platform,
            config,
            overrides,
            ..
        } => {
            let result = MobileConfig::load(config.as_deref())
                .and_then(|file| EffectiveConfig::resolve(platform, file, overrides))
                .and_then(|request| {
                    let snapshot = InventoryV1::read(&inventory)?;
                    Ok(select_target(&request, &snapshot).0)
                });
            target_reply(result.unwrap_or_else(Into::into))
        }
    }
}

fn parse_error(error: clap::Error) -> ! {
    let mut args = std::env::args_os().skip(1);
    let command = args.next();
    if error.use_stderr() || args.any(|arg| arg == "--json") {
        match command.as_deref().and_then(|s| s.to_str()) {
            Some("mobile-target") => {
                let _ = write!(io::stderr(), "{error}");
                exit(target_reply(SelectionError::InvalidRequest.into()));
            }
            Some("mobile-lease") => {
                let _ = write!(io::stderr(), "{error}");
                exit(mobile_lease::invalid_request());
            }
            _ => {}
        }
    }
    error.exit()
}

fn main() {
    let mut matches = Mobile::augment_subcommands(fragpipe::Cli::command())
        .try_get_matches()
        .unwrap_or_else(|error| parse_error(error));
    if matches
        .subcommand_name()
        .is_some_and(Mobile::has_subcommand)
    {
        let command =
            Mobile::from_arg_matches_mut(&mut matches).unwrap_or_else(|error| parse_error(error));
        exit(run_mobile(command));
    }
    let cli =
        fragpipe::Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|error| error.exit());
    if let Err(err) = fragpipe::run(cli) {
        eprintln!("{err:#}");
        let code = err
            .downcast_ref::<fragpipe::android_worker::AndroidCommandError>()
            .map_or(1, |error| error.exit_code());
        std::process::exit(code);
    }
}
