use std::process::ExitCode;

use clap::Parser;

mod app;

fn main() -> ExitCode {
    let cli = app::run::Cli::parse();
    app::run::init_tracing(cli.verbose, cli.quiet);

    // Size the Tokio runtime to the workload: the long-lived daemon uses a
    // compact 2-worker pool instead of spawning one OS thread per CPU core,
    // while short-lived CLI commands run on a single current-thread runtime.
    let runtime = if cli.is_daemon() {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("axon-worker")
            .enable_all()
            .build()
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    };

    let runtime = match runtime {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("Error: failed to initialize async runtime: {err}");
            return ExitCode::from(1);
        }
    };

    match runtime.block_on(app::run::run(cli)) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::from(1)
        }
    }
}
