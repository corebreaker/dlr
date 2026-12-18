use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    let cli = dlr::Cli::parse();
    if let Err(err) = cli.validate() {
        err.exit();
    }
    match dlr::run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("dlr: {err:#}");
            ExitCode::FAILURE
        }
    }
}
