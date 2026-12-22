// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn command(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_syschime"));
    command.env(
        "DBUS_SESSION_BUS_ADDRESS",
        format!("unix:path={}/missing-bus", dir.display()),
    );
    command.arg("--config").arg(dir.join("config.toml"));
    command
}

fn create_hook(dir: &Path, text: &str, mode: u32) -> PathBuf {
    let hook = dir.join("my test hook");
    fs::write(&hook, text).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(mode)).unwrap();
    hook
}

fn configure(dir: &Path, hook: &Path, desktop: bool, seconds: u32) {
    let base = include_str!("../config.toml");
    let path_value = toml::Value::String(hook.to_str().unwrap().to_owned());
    let text = base
        .replace("desktop = true", &format!("desktop = {desktop}"))
        .replace("script = ''", &format!("script = {path_value}"))
        .replace(
            "timeout_seconds = 5",
            &format!("timeout_seconds = {seconds}"),
        );
    fs::write(dir.join("config.toml"), text).unwrap();
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn check_config_does_not_run_hook_and_test_delivers_four_arguments_without_stdin() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let hook = create_hook(
        dir,
        "#!/bin/sh\nif read -r line; then exit 23; fi\nprintf '%s\\000' \"$@\" > \"$0.out\"\n",
        0o700,
    );
    configure(dir, &hook, false, 5);
    let marker = dir.join("my test hook.out");
    let check = command(dir).arg("--check-config").output().unwrap();
    assert!(check.status.success(), "{}", stderr(&check));
    assert!(!marker.exists());

    let mut app = command(dir)
        .arg("--test-notification")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(error) = app
        .stdin
        .take()
        .unwrap()
        .write_all(b"This goes to the CLI, not to the hook.\n")
    {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }
    let output = app.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let data = fs::read(marker).unwrap();
    let args: Vec<_> = data.split(|byte| *byte == 0).collect();
    assert_eq!(args.len(), 5, "expected four NUL-terminated arguments");
    assert_eq!(args[0], b"syschime.test");
    assert!(!args[1].is_empty(), "missing title");
    assert!(!args[2].is_empty(), "missing body");
    assert_eq!(args[3], b"normal");
    assert!(args[4].is_empty(), "missing final terminator");
}

#[test]
fn test_notification_tries_both_outputs_even_with_filters_and_a_desktop_error() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let hook = create_hook(dir, "#!/bin/sh\nprintf '%s' \"$1\" > \"$0.out\"\n", 0o700);
    configure(dir, &hook, true, 5);
    let config = dir.join("config.toml");
    let text = fs::read_to_string(&config)
        .unwrap()
        .replace(
            "desktop_exclude = []",
            "desktop_exclude = ['network.ip.assigned']",
        )
        .replace("script_exclude = []", "script_exclude = ['usb.added']");
    fs::write(config, text).unwrap();
    let output = command(dir).arg("--test-notification").output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("desktop notification"),
        "{}",
        stderr(&output)
    );
    assert_eq!(
        fs::read(dir.join("my test hook.out")).unwrap(),
        b"syschime.test"
    );
}

#[test]
fn rejects_non_executable_hook_at_configuration_time() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let hook = create_hook(dir, "#!/bin/sh\nexit 0\n", 0o600);
    configure(dir, &hook, false, 5);
    let output = command(dir).arg("--test-notification").output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("not executable"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn hook_nonzero_exit_is_reported() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let hook = create_hook(dir, "#!/bin/sh\nexit 23\n", 0o700);
    configure(dir, &hook, false, 5);
    let output = command(dir).arg("--test-notification").output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("exit status: 23"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn executable_without_shebang_is_not_run_through_a_shell() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let hook = create_hook(dir, "echo fallback > \"$0.out\"\n", 0o700);
    configure(dir, &hook, false, 5);
    let output = command(dir).arg("--test-notification").output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(!dir.join("my test hook.out").exists());
}

#[test]
fn timeout_kills_hook_and_descendants_in_its_process_group() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let hook = create_hook(
        dir,
        "#!/bin/sh\nsleep 15 &\nprintf '%s' \"$!\" > \"$0.pid\"\nwait\n",
        0o700,
    );
    configure(dir, &hook, false, 1);
    let start = Instant::now();
    let output = command(dir).arg("--test-notification").output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("timed out after 1 seconds"),
        "{}",
        stderr(&output)
    );
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "hook did not terminate promptly"
    );

    let pid = fs::read_to_string(dir.join("my test hook.pid")).unwrap();
    let stat = format!("/proc/{pid}/stat");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match fs::read_to_string(&stat) {
            Ok(text)
                if text
                    .rsplit_once(") ")
                    .is_some_and(|(_, fields)| fields.starts_with('Z')) =>
            {
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => panic!("read {stat}: {error}"),
            _ => {}
        }
        assert!(
            Instant::now() < deadline,
            "hook descendant {pid} is still running"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
