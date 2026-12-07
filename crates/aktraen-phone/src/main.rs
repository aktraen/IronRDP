#![allow(unused_crate_dependencies)] // The library holds the dependencies; the binary only dispatches.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

use aktraen_phone::{config, init_logging, selftest, serve, trust};
use tracing::{error, info, warn};

const USAGE: &str = "usage: aktraen-phone trust-mount | serve | selftest | send <AKTPHONE JSON header>";

fn trust_mount() -> ExitCode {
    init_logging("trust-mount.log", false);
    match trust::trust_mount() {
        Ok(count) => info!(count, "trust store mounted"),
        Err(error) => warn!(error = format!("{error:#}"), "trust mount"),
    }
    match config::read_cidata_and_save() {
        Ok(config) => info!(?config, "cidata config saved"),
        Err(error) => warn!(error = format!("{error:#}"), "cidata"),
    }
    ExitCode::SUCCESS
}

fn serve() -> ExitCode {
    init_logging("serve.log", true);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            error!(error = %e, "runtime");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(serve::serve()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            error!(error = format!("{error:#}"), "serve stopped");
            ExitCode::FAILURE
        }
    }
}

fn selftest() -> ExitCode {
    let report = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime.block_on(selftest::run()),
        Err(e) => selftest::Report::all_failed(&format!("runtime: {e}")),
    };
    println!("{}", report.line());
    for failure in report.failures() {
        eprintln!("{failure}");
    }
    if report.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn send() -> ExitCode {
    let Some(json) = std::env::args().nth(2) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let result = serde_json::from_str::<aktraen_phone::channel::ClientMessage>(&json)
        .map_err(anyhow::Error::from)
        .and_then(|message| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(aktraen_phone::helper::send(message))
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("send: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("trust-mount") => trust_mount(),
        Some("serve") => serve(),
        Some("selftest") => selftest(),
        Some("send") => send(),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
