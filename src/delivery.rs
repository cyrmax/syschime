// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::process::Command;
use tokio::time::timeout;
use zbus::zvariant::Value;

use crate::config::Delivery;
use crate::event::Event;

#[derive(Default)]
pub struct Deliverer {
    session: Option<zbus::Connection>,
}

impl Deliverer {
    pub async fn deliver(&mut self, settings: &Delivery, event: &Event) -> Result<()> {
        let limit = Duration::from_secs(u64::from(settings.timeout_seconds));
        let desktop = async {
            if settings.desktop {
                let result = timeout(limit, notify(&mut self.session, event))
                    .await
                    .with_context(|| format!("timed out after {} seconds", limit.as_secs()))
                    .and_then(|result| result);
                if result.is_err() {
                    self.session = None;
                }
                result?;
            }
            Ok::<(), anyhow::Error>(())
        };
        let script = async {
            if let Some(path) = settings.script() {
                run_script(path, event, limit)
                    .await
                    .with_context(|| format!("{}", path.display()))?;
            }
            Ok::<(), anyhow::Error>(())
        };

        let (desktop, script) = tokio::join!(desktop, script);
        match (desktop, script) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) => Err(error.context("desktop notification")),
            (Ok(()), Err(error)) => Err(error.context("script hook")),
            (Err(desktop), Err(script)) => {
                bail!("desktop notification: {desktop:#}; script hook: {script:#}")
            }
        }
    }
}

async fn notify(session: &mut Option<zbus::Connection>, event: &Event) -> Result<()> {
    if session.is_none() {
        *session = Some(
            zbus::Connection::session()
                .await
                .context("connect to the session bus")?,
        );
    }
    let proxy = zbus::Proxy::new(
        session.as_ref().context("missing session bus connection")?,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .await
    .context("create the Notifications proxy")?;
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
        .context("call org.freedesktop.Notifications.Notify")?;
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

async fn run_script(path: &Path, event: &Event, limit: Duration) -> Result<()> {
    let mut child = Command::new(path)
        .args(hook_arguments(event).iter().map(|arg| &**arg))
        .stdin(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .context("start executable")?;
    // Capture the process group of the unreaped child before waiting for it.
    let group = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw)
        .context("get hook process group ID")?;
    match timeout(limit, child.wait()).await {
        Ok(status) => {
            let status = status.context("wait for hook process")?;
            ensure!(status.success(), "hook exited with {status}");
            Ok(())
        }
        Err(_) => {
            let expired = format!("timed out after {} seconds", limit.as_secs());
            match kill_process_group(group, Signal::KILL) {
                Ok(()) | Err(Errno::SRCH) => {}
                Err(error) => {
                    return Err(error).context(format!("{expired}; kill hook process group"));
                }
            }
            timeout(Duration::from_secs(1), child.wait())
                .await
                .with_context(|| format!("{expired}; timed out reaping hook process"))?
                .with_context(|| format!("{expired}; reap hook process"))?;
            bail!("{expired}");
        }
    }
}

fn hook_arguments(event: &Event) -> [Cow<'_, str>; 4] {
    let urgency = if event.urgent { "critical" } else { "normal" };
    [
        without_controls(event.kind),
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
            "test.critical",
            "title with spaces\0",
            "<b>& $(false)\nΔ\u{1b}",
        )
        .critical();
        run_script(&hook, &event, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(
            fs::read(dir.path().join("critical hook.out")).unwrap(),
            "test.critical\0title with spaces \0<b>& $(false) Δ \0critical\0".as_bytes()
        );
    }
}
