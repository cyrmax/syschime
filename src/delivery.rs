// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use zbus::zvariant::Value;

use crate::config::Delivery;
use crate::event::Event;

#[derive(Default)]
pub struct Deliverer {
    session: Option<zbus::Connection>,
}

#[derive(Default)]
pub struct Outcomes {
    pub desktop: Option<Result<()>>,
    pub script: Option<Result<()>>,
}

impl Outcomes {
    pub fn into_result(self) -> Result<()> {
        match (
            self.desktop.and_then(Result::err),
            self.script.and_then(Result::err),
        ) {
            (None, None) => Ok(()),
            (Some(error), None) | (None, Some(error)) => Err(error),
            (Some(desktop), Some(script)) => bail!("{desktop:#}; {script:#}"),
        }
    }
}

impl Deliverer {
    pub async fn deliver(&mut self, settings: &Delivery, event: &Event) -> Outcomes {
        let show_desktop = settings.desktop_for(event.kind);
        let script_path = settings.script_for(event.kind);
        let limit = Duration::from_secs(u64::from(settings.timeout_seconds));
        let desktop = async {
            if show_desktop {
                Some(self.desktop(event, limit).await)
            } else {
                None
            }
        };
        let script = async {
            let path = script_path?;
            Some(
                run_script(path, event, limit)
                    .await
                    .map_err(|error| error.into_inner(path)),
            )
        };

        let (desktop, script) = tokio::join!(desktop, script);
        Outcomes { desktop, script }
    }

    async fn desktop(&mut self, event: &Event, limit: Duration) -> Result<()> {
        let result = timeout(limit, notify(&mut self.session, event))
            .await
            .with_context(|| format!("timed out after {} seconds", limit.as_secs()))
            .and_then(|result| result);
        if result.is_err() {
            self.session = None;
        }
        result.context("desktop notification")
    }
}

// Let each output absorb a short burst without duplicating the 32-event source
// buffer. A full output deliberately backpressures the router and the sources.
const OUTPUT_CAPACITY: usize = 8;

pub async fn dispatch(settings: Delivery, rx: mpsc::Receiver<Event>, stop: watch::Receiver<()>) {
    let limit = Duration::from_secs(u64::from(settings.timeout_seconds));
    let (desktop, desktop_rx) = mpsc::channel(OUTPUT_CAPACITY);
    let (script, script_rx) = mpsc::channel(OUTPUT_CAPACITY);
    tokio::join!(
        route(&settings, rx, desktop, script, stop.clone()),
        desktop_worker(desktop_rx, limit, stop.clone()),
        script_worker(script_rx, &settings.script, limit, stop),
    );
}

async fn route(
    settings: &Delivery,
    mut rx: mpsc::Receiver<Event>,
    desktop: mpsc::Sender<Arc<Event>>,
    script: mpsc::Sender<Arc<Event>>,
    mut stop: watch::Receiver<()>,
) {
    let forward = async {
        while let Some(event) = rx.recv().await {
            let show_desktop = settings.desktop_for(event.kind);
            let run_script = settings.script_for(event.kind).is_some();
            if !show_desktop && !run_script {
                continue;
            }
            let event = Arc::new(event);
            tokio::join!(
                enqueue(&desktop, show_desktop, &event),
                enqueue(&script, run_script, &event),
            );
        }
    };
    tokio::select! {
        biased;
        _ = stop.changed() => {},
        () = forward => {},
    }
}

async fn enqueue(tx: &mpsc::Sender<Arc<Event>>, enabled: bool, event: &Arc<Event>) {
    if enabled {
        // A closed queue means its worker was stopped; other outputs still run.
        let _ = tx.send(Arc::clone(event)).await;
    }
}

async fn next_event(
    rx: &mut mpsc::Receiver<Arc<Event>>,
    stop: &mut watch::Receiver<()>,
) -> Option<Arc<Event>> {
    tokio::select! {
        biased;
        _ = stop.changed() => None,
        event = rx.recv() => event,
    }
}

async fn desktop_worker(
    mut rx: mpsc::Receiver<Arc<Event>>,
    limit: Duration,
    mut stop: watch::Receiver<()>,
) {
    let mut deliverer = Deliverer::default();
    let mut errors = ErrorLog::default();
    while let Some(event) = next_event(&mut rx, &mut stop).await {
        errors.report(deliverer.desktop(&event, limit).await);
    }
}

async fn script_worker(
    mut rx: mpsc::Receiver<Arc<Event>>,
    path: &Path,
    limit: Duration,
    mut stop: watch::Receiver<()>,
) {
    let mut errors = ErrorLog::default();
    while let Some(event) = next_event(&mut rx, &mut stop).await {
        let result = run_script(path, &event, limit).await;
        let cleanup_unconfirmed = matches!(result, Err(HookError::Cleanup(_)));
        errors.report(result.map_err(|error| error.into_inner(path)));
        if cleanup_unconfirmed {
            break;
        }
    }
}

#[derive(Default)]
struct ErrorLog(Option<String>);

impl ErrorLog {
    fn report(&mut self, result: Result<()>) {
        let error = result.err().map(|error| format!("{error:#}"));
        if let Some(message) = &error
            && error != self.0
        {
            eprintln!("syschime: delivery failed: {message}");
        }
        self.0 = error;
    }
}

async fn notify(session: &mut Option<zbus::Connection>, event: &Event) -> Result<()> {
    if session.is_none() {
        *session = Some(
            zbus::Connection::session()
                .await
                .map_err(|_| anyhow!("connect to the session bus"))?,
        );
    }
    let proxy = zbus::Proxy::new(
        session.as_ref().context("missing session bus connection")?,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .await
    .map_err(|_| anyhow!("create the Notifications proxy"))?;
    let title = escape_text(&event.title);
    let body = escape_text(&event.body);
    let hints = HashMap::from([(
        "urgency",
        Value::from(if event.urgent { 2_u8 } else { 1_u8 }),
    )]);
    let _: u32 = proxy
        .call(
            "Notify",
            &(
                "syschime",
                0_u32,
                "",
                title,
                body,
                Vec::<&str>::new(),
                hints,
                -1_i32,
            ),
        )
        .await
        .map_err(|_| anyhow!("call org.freedesktop.Notifications.Notify"))?;
    Ok(())
}

fn escape_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => result.push_str("&amp;"),
            '<' => result.push_str("&lt;"),
            '>' => result.push_str("&gt;"),
            c if c.is_control() => result.push(' '),
            c => result.push(c),
        }
    }
    result
}

#[derive(Debug)]
enum HookError {
    Delivery(anyhow::Error),
    Cleanup(anyhow::Error),
}

impl HookError {
    fn into_inner(self, path: &Path) -> anyhow::Error {
        let error = match self {
            Self::Delivery(error) => error,
            Self::Cleanup(error) => {
                error.context("cleanup unconfirmed; no further hooks will start")
            }
        };
        error
            .context(path.display().to_string())
            .context("script hook")
    }
}

async fn run_script(path: &Path, event: &Event, limit: Duration) -> Result<(), HookError> {
    let mut child = Command::new(path)
        .args(hook_arguments(event).iter().map(|arg| &**arg))
        .stdin(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .context("start executable")
        .map_err(HookError::Delivery)?;
    // Capture the process group of the unreaped child before waiting for it.
    let group = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw)
        .context("get hook process group ID")
        .map_err(HookError::Cleanup)?;
    let failure = match timeout(limit, child.wait()).await {
        Ok(Ok(status)) if status.success() => return Ok(()),
        Ok(Ok(status)) => return Err(HookError::Delivery(anyhow!("hook exited with {status}"))),
        // After a wait error the group ID is no longer known to be anchored
        // by our unreaped child. Do not send a group signal using that ID.
        Ok(Err(error)) => {
            return Err(HookError::Cleanup(
                anyhow!(error).context("wait for hook process"),
            ));
        }
        Err(_) => anyhow!("timed out after {} seconds", limit.as_secs()),
    };
    match cleanup_hook(&mut child, group).await {
        Ok(()) => Err(HookError::Delivery(failure)),
        Err(error) => Err(HookError::Cleanup(error.context(format!("{failure:#}")))),
    }
}

async fn cleanup_hook(child: &mut Child, group: Pid) -> Result<()> {
    let killed = match kill_process_group(group, Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => Err(error).context("kill hook process group"),
    };
    let reaped = timeout(Duration::from_secs(1), child.wait())
        .await
        .context("timed out reaping hook process")
        .and_then(|status| status.context("reap hook process"));
    match (killed, reaped) {
        (Ok(()), Ok(_)) => Ok(()),
        (Err(error), Ok(_)) | (Ok(()), Err(error)) => Err(error),
        (Err(kill), Err(reap)) => Err(reap.context(format!("{kill:#}"))),
    }
}

fn hook_arguments(event: &Event) -> [Cow<'_, str>; 4] {
    let urgency = if event.urgent { "critical" } else { "normal" };
    [
        Cow::Borrowed(event.kind.id()),
        without_controls(&event.title),
        without_controls(&event.body),
        Cow::Borrowed(urgency),
    ]
}

fn without_controls(text: &str) -> Cow<'_, str> {
    if text.chars().any(char::is_control) {
        Cow::Owned(
            text.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::EventKind;

    fn routing_input(count: usize) -> (mpsc::Sender<Event>, mpsc::Receiver<Event>) {
        let (tx, rx) = mpsc::channel(32);
        for index in 0..count {
            tx.try_send(Event::new(
                EventKind::BatteryLow,
                index.to_string(),
                "routing test",
            ))
            .unwrap();
        }
        (tx, rx)
    }

    #[tokio::test]
    async fn full_output_backpressures_the_router_without_dropping_or_reordering_events() {
        use futures_util::poll;
        use std::{pin::pin, task::Poll};

        let settings = toml::from_str("script = '/bin/true'").unwrap();
        let (source, rx) = routing_input(OUTPUT_CAPACITY + 2);
        drop(source);
        let (_stop, stopped) = watch::channel(());
        let (desktop, mut desktop_rx) = mpsc::channel(OUTPUT_CAPACITY);
        let (script, mut script_rx) = mpsc::channel(OUTPUT_CAPACITY);
        let mut router = pin!(route(&settings, rx, desktop, script, stopped));

        assert_eq!(poll!(&mut router), Poll::Pending);
        let mut script_events = Vec::new();
        for index in 0..OUTPUT_CAPACITY {
            let event = script_rx.try_recv().unwrap();
            assert_eq!(event.title, index.to_string());
            script_events.push(event);
        }

        // While desktop is full, the script can receive the same pending event
        // but the router must not skip ahead to submit any later event.
        assert_eq!(poll!(&mut router), Poll::Pending);
        let event = script_rx.try_recv().unwrap();
        assert_eq!(event.title, OUTPUT_CAPACITY.to_string());
        script_events.push(event);
        assert!(matches!(
            script_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        assert!(Arc::ptr_eq(
            &script_events[0],
            &desktop_rx.try_recv().unwrap()
        ));
        assert_eq!(poll!(&mut router), Poll::Pending);
        let event = script_rx.try_recv().unwrap();
        assert_eq!(event.title, (OUTPUT_CAPACITY + 1).to_string());
        script_events.push(event);

        for event in &script_events[1..=OUTPUT_CAPACITY] {
            assert!(Arc::ptr_eq(event, &desktop_rx.try_recv().unwrap()));
        }
        assert_eq!(poll!(&mut router), Poll::Ready(()));
        assert!(Arc::ptr_eq(
            script_events.last().unwrap(),
            &desktop_rx.try_recv().unwrap()
        ));
        assert!(desktop_rx.recv().await.is_none());
        assert!(script_rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn stop_cancels_a_blocked_send_and_takes_priority_over_buffered_work() {
        use futures_util::poll;
        use std::{pin::pin, task::Poll};

        let settings = Delivery::default();
        let (source, rx) = routing_input(OUTPUT_CAPACITY + 1);
        let (stop, mut stopped) = watch::channel(());
        let (desktop, mut desktop_rx) = mpsc::channel(OUTPUT_CAPACITY);
        let (script, _script_rx) = mpsc::channel(OUTPUT_CAPACITY);
        let mut router = pin!(route(&settings, rx, desktop, script, stopped.clone()));

        assert_eq!(poll!(&mut router), Poll::Pending);
        assert_eq!(desktop_rx.len(), OUTPUT_CAPACITY);
        drop(stop);
        assert_eq!(poll!(&mut router), Poll::Ready(()));
        assert!(source.is_closed());
        assert!(next_event(&mut desktop_rx, &mut stopped).await.is_none());
        assert_eq!(desktop_rx.len(), OUTPUT_CAPACITY, "nothing was dequeued");
    }

    #[test]
    fn desktop_text_cannot_supply_markup_or_control_characters() {
        assert_eq!(
            escape_text("<b>Δ & x</b>\0\n\u{1b}\u{85}>"),
            "&lt;b&gt;Δ &amp; x&lt;/b&gt;    &gt;"
        );
    }

    #[tokio::test]
    async fn critical_hook_receives_sanitized_text_as_separate_arguments() {
        use std::{fs, os::unix::fs::symlink};

        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join("critical hook");
        // Avoid ETXTBSY if a parallel fork inherits a writable hook descriptor.
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/capture-hook-arguments.sh");
        symlink(fixture, &hook).unwrap();
        let event = Event::new(
            EventKind::BatteryCritical,
            "title with spaces\0",
            "<b>& $(false)\nΔ\u{1b}",
        )
        .critical();
        run_script(&hook, &event, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(
            fs::read(dir.path().join("critical hook.out")).unwrap(),
            "battery.critical\0title with spaces \0<b>& $(false) Δ \0critical\0".as_bytes()
        );
    }
}
