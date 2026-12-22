// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rustix::fs::{Access, AtFlags, CWD, accessat};
use serde::Deserialize;

use crate::event::EventKind;

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub sources: Sources,
    pub battery: Battery,
    pub delivery: Delivery,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Sources {
    pub hardware: bool,
    pub network: bool,
    pub bluetooth: bool,
    pub power: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Battery {
    pub low: u8,
    pub critical: u8,
    pub full: u8,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Delivery {
    pub desktop: bool,
    pub script: PathBuf,
    pub timeout_seconds: u32,
    desktop_exclude: Vec<String>,
    script_exclude: Vec<String>,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            hardware: true,
            network: true,
            bluetooth: true,
            power: true,
        }
    }
}

impl Default for Battery {
    fn default() -> Self {
        Self {
            low: 15,
            critical: 5,
            full: 100,
        }
    }
}

impl Default for Delivery {
    fn default() -> Self {
        Self {
            desktop: true,
            script: PathBuf::new(),
            timeout_seconds: 5,
            desktop_exclude: Vec::new(),
            script_exclude: Vec::new(),
        }
    }
}

impl Delivery {
    fn script(&self) -> Option<&Path> {
        (!self.script.as_os_str().is_empty()).then_some(self.script.as_path())
    }

    pub fn desktop_for(&self, kind: EventKind) -> bool {
        self.desktop && !self.desktop_exclude.iter().any(|id| id == kind.id())
    }

    pub fn script_for(&self, kind: EventKind) -> Option<&Path> {
        self.script()
            .filter(|_| !self.script_exclude.iter().any(|id| id == kind.id()))
    }
}

pub fn default_path() -> Result<PathBuf> {
    if let Some(base) = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(base.join("syschime/config.toml"));
    }
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .context("no absolute XDG_CONFIG_HOME or HOME; specify --config PATH")?;
    Ok(home.join(".config/syschime/config.toml"))
}

pub fn load(path: &Path, explicit: bool) -> Result<Config> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if !explicit && error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read config {}", path.display()));
        }
    };
    parse(&text, |key| {
        eprintln!(
            "syschime: warning: {}: missing {key}; using its default",
            path.display()
        );
    })
    .with_context(|| format!("invalid config {}", path.display()))
}

fn parse(text: &str, mut warn: impl FnMut(&str)) -> Result<Config> {
    let table = toml::from_str::<toml::Table>(text)?;
    check_sections(&table, &mut warn)?;
    let config = toml::from_str::<Config>(text)?;
    config.validate()?;
    Ok(config)
}

fn check_sections(table: &toml::Table, warn: &mut impl FnMut(&str)) -> Result<()> {
    const SECTIONS: &[(&str, &[&str])] = &[
        ("sources", &["hardware", "network", "bluetooth", "power"]),
        ("battery", &["critical", "low", "full"]),
        (
            "delivery",
            &[
                "desktop",
                "script",
                "timeout_seconds",
                "desktop_exclude",
                "script_exclude",
            ],
        ),
    ];
    // Serde can also deserialize a struct from a positional array.
    for (name, _) in SECTIONS {
        if let Some(value) = table.get(*name) {
            ensure!(
                value.is_table(),
                "config section [{name}] must be a TOML table, found {}",
                value.type_str()
            );
        }
    }
    for (name, keys) in SECTIONS {
        let section = table.get(*name).and_then(toml::Value::as_table);
        for key in *keys {
            if !section.is_some_and(|section| section.contains_key(*key)) {
                warn(&format!("{name}.{key}"));
            }
        }
    }
    Ok(())
}

impl Config {
    fn validate(&self) -> Result<()> {
        let sources = &self.sources;
        ensure!(
            sources.hardware || sources.network || sources.bluetooth || sources.power,
            "enable at least one source in [sources]"
        );
        let Battery {
            critical,
            low,
            full,
        } = self.battery;
        ensure!(
            critical < low && low < full && full <= 100,
            "[battery] must satisfy 0 <= critical < low < full <= 100"
        );
        let delivery = &self.delivery;
        ensure!(
            delivery.desktop || delivery.script().is_some(),
            "enable at least one output in [delivery]: desktop or script"
        );
        ensure!(
            (1..=60).contains(&delivery.timeout_seconds),
            "delivery.timeout_seconds must be between 1 and 60"
        );
        validate_excludes("desktop_exclude", &delivery.desktop_exclude)?;
        validate_excludes("script_exclude", &delivery.script_exclude)?;
        if let Some(script) = delivery.script() {
            validate_script(script)?;
        }
        Ok(())
    }
}

fn validate_excludes(field: &str, ids: &[String]) -> Result<()> {
    let mut seen = HashSet::new();
    for id in ids {
        ensure!(
            id != EventKind::SyschimeTest.id(),
            "delivery.{field} cannot exclude syschime.test; --test-notification checks every enabled output"
        );
        ensure!(
            EventKind::is_known(id),
            "delivery.{field}: unknown event identifier {id:?}; use an exact identifier from the README"
        );
        ensure!(
            seen.insert(id),
            "delivery.{field}: duplicate event identifier {id:?}"
        );
    }
    Ok(())
}

fn validate_script(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute(),
        "delivery.script must be an absolute path or empty"
    );
    let metadata = fs::metadata(path)
        .with_context(|| format!("could not access delivery.script {}", path.display()))?;
    ensure!(
        metadata.is_file(),
        "delivery.script must be an executable file: {}",
        path.display()
    );
    accessat(CWD, path, Access::EXEC_OK, AtFlags::EACCESS)
        .with_context(|| format!("delivery.script is not executable: {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v01_config_preserves_default_semantics() {
        let defaults = Config {
            sources: Sources {
                hardware: true,
                network: true,
                bluetooth: true,
                power: true,
            },
            battery: Battery {
                critical: 5,
                low: 15,
                full: 100,
            },
            delivery: Delivery {
                desktop: true,
                script: PathBuf::new(),
                timeout_seconds: 5,
                desktop_exclude: Vec::new(),
                script_exclude: Vec::new(),
            },
        };
        assert_eq!(Config::default(), defaults);
        let no_warning = |key: &str| panic!("unexpected missing key {key}");
        let mut warnings = Vec::new();
        assert_eq!(
            parse(include_str!("../tests/compat/0.1.toml"), |key| {
                warnings.push(key.to_owned());
            })
            .unwrap(),
            defaults
        );
        assert_eq!(
            warnings,
            ["delivery.desktop_exclude", "delivery.script_exclude"]
        );
        assert_eq!(
            parse(include_str!("../config.toml"), no_warning).unwrap(),
            defaults
        );
        warnings.clear();
        assert_eq!(
            parse("", |key| warnings.push(key.to_owned())).unwrap(),
            defaults
        );
        assert_eq!(warnings.len(), 12);
    }
}
