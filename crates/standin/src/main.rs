//! The `standin` binary. Owner: the integrator.

use clap::Parser;

fn main() -> std::process::ExitCode {
    let cli = standin::cli::Cli::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("standin: could not start the runtime: {err}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let local = tokio::task::LocalSet::new();
    match local.block_on(&runtime, standin::cli::run(cli)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("standin: {err:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
