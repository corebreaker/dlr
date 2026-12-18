use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    let cli = dlr::Cli::parse();
    let urls = match cli.all_urls() {
        Ok(urls) => urls,
        Err(err) => {
            eprintln!("dlr: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = cli.validate(&urls) {
        err.exit();
    }
    match dlr::run(&cli, &urls) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("dlr: {err:#}");
            ExitCode::FAILURE
        }
    }
}
