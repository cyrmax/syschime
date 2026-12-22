// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const EXAMPLE: &str = include_str!("../config.toml");

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_syschime"));
    command.env_remove("XDG_CONFIG_HOME").env_remove("HOME");
    command
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn check_config(path: &Path) -> Output {
    cli()
        .arg("--check-config")
        .arg("--config")
        .arg(path)
        .output()
        .unwrap()
}

#[test]
fn help_and_version_need_no_config() {
    let help = cli().arg("--help").output().unwrap();
    assert!(help.status.success(), "{}", stderr(&help));
    let help = String::from_utf8(help.stdout).unwrap();
    let purpose = help.split("\n\n").next().unwrap();
    assert!(
        purpose.contains("Linux hardware, network and battery")
            && purpose.contains("desktop notifications or scripts"),
        "help should describe the monitored changes and outputs: {purpose}"
    );
    for flag in [
        "--config",
        "--check-config",
        "--test-notification",
        "--version",
        "--help",
    ] {
        assert!(help.contains(flag), "missing {flag}: {help}");
    }
    let version = cli().arg("--version").output().unwrap();
    assert!(version.status.success(), "{}", stderr(&version));
    assert_eq!(
        version.stdout,
        concat!("syschime ", env!("CARGO_PKG_VERSION"), "\n").as_bytes()
    );
}

#[test]
fn rejects_invalid_arguments_with_exit_two_and_usage_hint() {
    for args in [
        &["--unknown"][..],
        &["--config"],
        &["--config", "--help"],
        &["--config="],
        &["--config=a", "--config=b"],
        &["--check-config", "--test-notification"],
    ] {
        let output = cli().args(args).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains("See --help"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn validates_example_and_compatibility_fixtures() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    for config in ["config.toml", "tests/compat/0.1-delivery-filters.toml"] {
        let output = check_config(&base.join(config));
        assert!(output.status.success(), "{config}: {}", stderr(&output));
        assert!(output.stderr.is_empty(), "{config}: {}", stderr(&output));
    }
    let output = check_config(&base.join("tests/compat/0.1.toml"));
    let report = stderr(&output);
    assert!(output.status.success(), "{report}");
    assert_eq!(report.matches("warning:").count(), 2, "{report}");
    for field in ["desktop_exclude", "script_exclude"] {
        assert!(report.contains(&format!("missing delivery.{field}; using its default")));
    }
}

#[test]
fn xdg_precedes_home_and_relative_xdg_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let xdg = dir.path().join("xdg");
    for base in [home.join(".config"), xdg.clone()] {
        fs::create_dir_all(base.join("syschime")).unwrap();
    }
    let home_config = home.join(".config/syschime/config.toml");
    fs::write(&home_config, EXAMPLE).unwrap();
    fs::write(
        xdg.join("syschime/config.toml"),
        "[delivery]\ndesktop = 'wrong'\n",
    )
    .unwrap();

    let check = |xdg_value: &Path, override_config: bool| {
        let mut command = cli();
        command
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", xdg_value)
            .arg("--check-config");
        if override_config {
            command.arg(format!("--config={}", home_config.display()));
        }
        command.output().unwrap()
    };
    let invalid = check(&xdg, false);
    assert_eq!(invalid.status.code(), Some(2), "{}", stderr(&invalid));
    assert!(stderr(&invalid).contains(&*xdg.display().to_string()));
    assert!(check(Path::new("relative"), false).status.success());
    assert!(check(&xdg, true).status.success());
}

#[test]
fn defaults_each_missing_key_including_absent_sections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("incomplete.toml");
    fs::write(&path, "[sources]\nhardware = true\n").unwrap();
    let output = check_config(&path);
    assert!(output.status.success(), "{}", stderr(&output));
    let diagnostic = stderr(&output);
    for key in [
        "sources.network",
        "sources.bluetooth",
        "sources.power",
        "battery.critical",
        "battery.low",
        "battery.full",
        "delivery.desktop",
        "delivery.script",
        "delivery.timeout_seconds",
        "delivery.desktop_exclude",
        "delivery.script_exclude",
    ] {
        assert!(
            diagnostic.contains(key),
            "missing diagnostic for {key}: {diagnostic}"
        );
    }
    assert!(!diagnostic.contains("sources.hardware"), "{diagnostic}");
    assert_eq!(diagnostic.matches("warning:").count(), 11);
}

#[test]
fn empty_and_uninstalled_default_configs_warn_for_all_keys_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let default = dir.path().join("syschime/config.toml");
    let output = cli()
        .env("XDG_CONFIG_HOME", dir.path())
        .arg("--check-config")
        .output()
        .unwrap();
    assert!(!default.exists());

    let empty = dir.path().join("empty.toml");
    fs::write(&empty, "").unwrap();
    for (path, output) in [(default, output), (empty.clone(), check_config(&empty))] {
        let report = stderr(&output);
        assert!(output.status.success(), "{}: {report}", path.display());
        assert_eq!(report.matches("warning:").count(), 12, "{report}");
        assert!(report.contains("missing sources.hardware; using its default"));
    }
    assert!(fs::read(&empty).unwrap().is_empty());
}

#[test]
fn rejects_unknown_invalid_and_inconsistent_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("invalid.toml");
    for (text, expected) in [
        (format!("extra = true\n{EXAMPLE}"), "unknown field"),
        (
            EXAMPLE.replace("hardware = true", "hardware = true\nextra = false"),
            "unknown field",
        ),
        (
            EXAMPLE.replace("low = 15", "low = 15\nextra = 10"),
            "unknown field",
        ),
        (format!("{EXAMPLE}\nextra = 'key'"), "unknown field"),
        (
            EXAMPLE.replace("hardware = true", "hardware = 'true'"),
            "invalid type",
        ),
        (
            EXAMPLE.replace("low = 15", "low = 5"),
            "critical < low < full",
        ),
        (EXAMPLE.replace("full = 100", "full = 101"), "full <= 100"),
        (
            EXAMPLE.replace("timeout_seconds = 5", "timeout_seconds = 0"),
            "timeout_seconds",
        ),
        (
            EXAMPLE.replace("timeout_seconds = 5", "timeout_seconds = 61"),
            "timeout_seconds",
        ),
        (
            EXAMPLE.replace("desktop = true", "desktop = false"),
            "at least one output",
        ),
        (
            EXAMPLE.replace(" = true", " = false"),
            "at least one source",
        ),
        (
            EXAMPLE.replace("script = ''", "script = 'relative'"),
            "absolute path",
        ),
    ] {
        fs::write(&path, text).unwrap();
        let output = check_config(&path);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{expected}: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains(expected),
            "{expected}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn rejects_invalid_delivery_excludes_before_startup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("excludes.toml");
    let legacy = include_str!("compat/0.1.toml");
    for field in ["desktop_exclude", "script_exclude"] {
        for (invalid, expected) in [
            ("'usb.added'", "invalid type"),
            ("['usb.added', true]", "invalid type"),
            ("['network.dhcp.*']", "unknown event identifier"),
            ("['usb.unknown']", "unknown event identifier"),
            ("['usb.added', 'usb.added']", "duplicate event identifier"),
            ("['syschime.test']", "cannot exclude syschime.test"),
        ] {
            fs::write(&path, format!("{legacy}\n{field} = {invalid}\n")).unwrap();
            let output = check_config(&path);
            let report = stderr(&output);
            assert_eq!(
                output.status.code(),
                Some(2),
                "{field} = {invalid}: {report}"
            );
            assert!(
                report.contains(field) && report.contains(expected),
                "{field} = {invalid}: {report}"
            );
        }
    }
}

#[test]
fn rejects_non_table_config_sections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("non-table.toml");
    for (input, section) in [
        ("sources = []", "sources"),
        ("sources = [true, false, false, true]", "sources"),
        ("battery = [15, 5, 100]", "battery"),
        ("delivery = [true, '', 1]", "delivery"),
        ("[[delivery]]\ndesktop = true", "delivery"),
        ("battery = 100", "battery"),
    ] {
        fs::write(&path, input).unwrap();
        let output = check_config(&path);
        let report = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{input}: {report}");
        assert!(
            report.contains(&format!("[{section}]")) && report.contains("TOML table"),
            "{input}: {report}"
        );
        assert!(!report.contains("using its default"), "{input}: {report}");
    }
}

#[test]
fn accepts_inline_tables_for_config_sections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inline.toml");
    fs::write(
        &path,
        "sources = { hardware = false, network = true, bluetooth = false, power = false }\n\
         battery = { low = 20, critical = 3, full = 90 }\n\
         delivery = { desktop = true, script = '', timeout_seconds = 1, desktop_exclude = [], script_exclude = [] }\n",
    )
    .unwrap();
    let output = check_config(&path);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(output.stderr.is_empty(), "{}", stderr(&output));
}

#[test]
fn rejects_arrays_instead_of_scalar_fields() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("non-scalar.toml");
    for (original, invalid, expected_type) in [
        ("hardware = true", "hardware = [true]", "boolean"),
        ("low = 15", "low = [15]", "u8"),
        ("desktop = true", "desktop = [true]", "boolean"),
        ("script = ''", "script = []", "string"),
        ("script = ''", "script = ['/bin/true']", "string"),
        ("timeout_seconds = 5", "timeout_seconds = [5]", "u32"),
    ] {
        fs::write(&path, EXAMPLE.replace(original, invalid)).unwrap();
        let output = check_config(&path);
        let report = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{invalid}: {report}");
        assert!(
            report.contains(invalid) && report.contains(expected_type),
            "{invalid}: {report}"
        );
    }
}

#[test]
fn missing_config_file_is_an_error_and_is_not_created() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.toml");
    let output = check_config(&path);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("could not read config"));
    assert!(!path.exists());
}
