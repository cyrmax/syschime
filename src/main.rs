// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

mod bluetooth;
mod bus;
mod config;
mod delivery;
mod event;
mod hardware;
mod network;
mod power;

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::pin::pin;
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot};
use tokio::task::LocalSet;

use crate::config::{Config, Delivery};
use crate::event::{Event, EventKind};

const HELP: &str = "Monitor Linux hardware, network and battery changes and report them
through desktop notifications or scripts.

Usage: syschime [--config PATH] [--check-config | --test-notification]

Options:
  --config PATH        Read PATH instead of $XDG_CONFIG_HOME/syschime/config.toml
                       (fallback: $HOME/.config/syschime/config.toml).
  --check-config       Validate the config without starting sources or outputs.
  --test-notification  Deliver a test event to every configured output and exit.
  --version            Print the version and exit.
  --help               Print this help and exit.

Exit status: 0 success, 1 runtime or delivery failure, 2 invalid arguments or config.";

#[derive(PartialEq, Eq)]
enum Mode {
    Run,
    Check,
    Test,
    Help,
    Version,
}

struct Args {
    mode: Mode,
    config: Option<PathBuf>,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Args> {
    let mut args = args.into_iter();
    let mut mode = None;
    let mut config = None;
    while let Some(arg) = args.next() {
        let next_mode = match arg.as_bytes() {
            b"--check-config" => Mode::Check,
            b"--test-notification" => Mode::Test,
            b"--help" => Mode::Help,
            b"--version" => Mode::Version,
            b"--config" => {
                let path = args
                    .next()
                    .filter(|value| !value.as_bytes().starts_with(b"--"))
                    .context("--config requires a path")?;
                set_config_path(&mut config, &path)?;
                continue;
            }
            arg if arg.starts_with(b"--config=") => {
                set_config_path(&mut config, OsStr::from_bytes(&arg[b"--config=".len()..]))?;
                continue;
            }
            _ => bail!("unrecognized argument {:?}", arg),
        };
        ensure!(
            mode.is_none(),
            "specify only one of --check-config, --test-notification, --help, or --version"
        );
        mode = Some(next_mode);
    }
    Ok(Args {
        mode: mode.unwrap_or(Mode::Run),
        config,
    })
}

fn set_config_path(config: &mut Option<PathBuf>, path: &OsStr) -> Result<()> {
    ensure!(config.is_none(), "specify --config only once");
    ensure!(!path.is_empty(), "--config requires a path");
    *config = Some(path.into());
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = match parse_args(std::env::args_os().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("syschime: {error:#}. See --help for usage.");
            return ExitCode::from(2);
        }
    };
    match args.mode {
        Mode::Help => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Mode::Version => {
            println!("syschime {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    let explicit = args.config.is_some();
    let config = match args
        .config
        .map_or_else(config::default_path, Ok)
        .and_then(|path| config::load(&path, explicit))
    {
        Ok(config) => config,
        Err(error) => {
            eprintln!("syschime: {error:#}");
            return ExitCode::from(2);
        }
    };
    let result = match args.mode {
        Mode::Check => {
            println!("Configuration is valid.");
            Ok(())
        }
        Mode::Test => {
            let event = Event::new(
                EventKind::SyschimeTest,
                "Syschime test notification",
                "This is a test notification from Syschime.",
            );
            delivery::Deliverer::default()
                .deliver(&config.delivery, &event)
                .await
                .into_result()
        }
        Mode::Run => LocalSet::new().run_until(run(config)).await,
        Mode::Help | Mode::Version => unreachable!(),
    };
    if let Err(error) = result {
        eprintln!("syschime: {error:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn run(config: Config) -> Result<()> {
    let mut terminate = signal(SignalKind::terminate()).context("listen for SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("listen for SIGINT")?;
    let (tx, rx) = mpsc::channel(32);
    let (stop, stop_rx) = oneshot::channel();
    let delivery = dispatch(config.delivery, rx, stop_rx);
    let mut delivery = pin!(delivery);

    let result = {
        let sources = FuturesUnordered::new();
        let settings = config.battery;
        for (name, enabled) in [
            ("hardware", config.sources.hardware),
            ("network", config.sources.network),
            ("bluetooth", config.sources.bluetooth),
            ("power", config.sources.power),
        ] {
            if enabled {
                let tx = tx.clone();
                sources.push(async move {
                    let result = match name {
                        "hardware" => hardware::run(tx).await,
                        "network" => network::run(tx).await,
                        "bluetooth" => bluetooth::run(tx).await,
                        "power" => power::run(tx, settings).await,
                        _ => unreachable!(),
                    };
                    result.with_context(|| format!("{name} source failed"))?;
                    bail!("{name} source stopped unexpectedly");
                });
            }
        }
        let mut sources = sources;
        tokio::select! {
            _ = terminate.recv() => Ok(()),
            _ = interrupt.recv() => Ok(()),
            result = sources.next() => result.context("no active sources")?,
            () = &mut delivery => bail!("event dispatcher stopped unexpectedly"),
        }
    };
    // Drop queued events, but allow an in-flight hook to be reaped.
    stop.send(())
        .map_err(|()| anyhow::anyhow!("event dispatcher stopped unexpectedly"))?;
    delivery.await;
    result
}

async fn dispatch(
    settings: Delivery,
    mut rx: mpsc::Receiver<Event>,
    mut stop: oneshot::Receiver<()>,
) {
    let mut deliverer = delivery::Deliverer::default();
    let mut last_errors = [None, None];
    loop {
        let event = tokio::select! {
            biased;
            _ = &mut stop => break,
            event = rx.recv() => match event {
                Some(event) => event,
                None => break,
            },
        };
        let outcomes = deliverer.deliver(&settings, &event).await;
        for (result, last_error) in [outcomes.desktop, outcomes.script]
            .into_iter()
            .zip(&mut last_errors)
        {
            let Some(result) = result else { continue };
            let error = result.err().map(|error| format!("{error:#}"));
            if let Some(message) = &error
                && error != *last_error
            {
                eprintln!("syschime: delivery failed: {message}");
            }
            *last_error = error;
        }
    }
}
