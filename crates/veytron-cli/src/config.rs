//! `config.toml` registry (docs/05-data/config-and-secrets.md §2):
//! every key has a definition (type, default, range, hot flag);
//! unknown keys warn and are ignored, never silently applied.
//! `main_agent_id`/`fallback_agent_id` are not config keys and are
//! treated as unknown with an audit-worthy warning.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::app::AppError;

/// One registered config key definition.
pub struct ConfigKey {
    /// Dotted key name.
    pub name: &'static str,
    /// Default value.
    pub default: &'static str,
    /// Whether a change applies without restart.
    pub hot: bool,
    /// Human description.
    pub description: &'static str,
}

/// The config registry. Adding a key means adding a row here.
pub const CONFIG_KEYS: &[ConfigKey] = &[
    ConfigKey {
        name: "timezone",
        default: "Asia/Tehran",
        hot: false,
        description: "IANA timezone for schedules and reports",
    },
    ConfigKey {
        name: "log_level",
        default: "info",
        hot: true,
        description: "trace log level (error|warn|info|debug|trace)",
    },
    ConfigKey {
        name: "trace_max_file_mb",
        default: "10",
        hot: true,
        description: "rotating trace file size cap in MiB (1..=1024)",
    },
    ConfigKey {
        name: "trace_keep_files",
        default: "7",
        hot: true,
        description: "rotated trace files to keep (1..=90)",
    },
    ConfigKey {
        name: "backup_retention_daily",
        default: "7",
        hot: true,
        description: "daily backups to retain (0..=365)",
    },
    ConfigKey {
        name: "backup_retention_weekly",
        default: "4",
        hot: true,
        description: "weekly backups to retain (0..=104)",
    },
    ConfigKey {
        name: "activity_window_titles",
        default: "false",
        hot: true,
        description: "record window titles in Activity Tracker (explicit opt-in)",
    },
];

fn validate_value(key: &ConfigKey, value: &str) -> Result<(), AppError> {
    let invalid = |reason: &str| AppError::InvalidInput(format!("config {}: {reason}", key.name));
    match key.name {
        "log_level" if !matches!(value, "error" | "warn" | "info" | "debug" | "trace") => {
            Err(invalid("must be error|warn|info|debug|trace"))
        }
        "trace_max_file_mb" => value
            .parse::<u64>()
            .ok()
            .filter(|n| (1..=1024).contains(n))
            .map(|_| ())
            .ok_or_else(|| invalid("must be 1..=1024")),
        "trace_keep_files" => value
            .parse::<u64>()
            .ok()
            .filter(|n| (1..=90).contains(n))
            .map(|_| ())
            .ok_or_else(|| invalid("must be 1..=90")),
        "backup_retention_daily" => value
            .parse::<u64>()
            .ok()
            .filter(|n| *n <= 365)
            .map(|_| ())
            .ok_or_else(|| invalid("must be 0..=365")),
        "backup_retention_weekly" => value
            .parse::<u64>()
            .ok()
            .filter(|n| *n <= 104)
            .map(|_| ())
            .ok_or_else(|| invalid("must be 0..=104")),
        "activity_window_titles" if !matches!(value, "true" | "false") => {
            Err(invalid("must be true or false"))
        }
        "timezone" if value.is_empty() || value.contains(char::is_whitespace) => {
            Err(invalid("must be an IANA timezone name"))
        }
        _ => Ok(()),
    }
}

/// Effective config: registry defaults overlaid with the user file.
#[derive(Debug, Clone)]
pub struct Config {
    values: BTreeMap<String, String>,
    /// Unknown keys found in the file (warned, ignored).
    pub warnings: Vec<String>,
    path: PathBuf,
}

impl Config {
    /// Loads `<data_dir>/config.toml` when present.
    ///
    /// # Errors
    /// [`AppError`] on unreadable/invalid TOML or invalid values.
    pub fn load(data_dir: &Path) -> Result<Self, AppError> {
        let path = data_dir.join("config.toml");
        let mut values: BTreeMap<String, String> = CONFIG_KEYS
            .iter()
            .map(|key| (key.name.to_owned(), key.default.to_owned()))
            .collect();
        let mut warnings = Vec::new();
        if path.exists() {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| AppError::InvalidInput(format!("read config: {error}")))?;
            let table: toml::Table = text
                .parse()
                .map_err(|error| AppError::InvalidInput(format!("config.toml: {error}")))?;
            for (name, value) in table {
                if let Some(key) = CONFIG_KEYS.iter().find(|key| key.name == name) {
                    let text = match &value {
                        toml::Value::String(text) => text.clone(),
                        toml::Value::Integer(number) => number.to_string(),
                        toml::Value::Boolean(flag) => flag.to_string(),
                        other => {
                            return Err(AppError::InvalidInput(format!(
                                "config {name}: unsupported value type {other}"
                            )));
                        }
                    };
                    validate_value(key, &text)?;
                    values.insert(name, text);
                } else {
                    warnings.push(format!("unknown config key {name:?} ignored (not applied)"));
                }
            }
        }
        Ok(Self {
            values,
            warnings,
            path,
        })
    }

    /// Effective value of one registered key.
    #[must_use]
    pub fn get(&self, name: &str) -> &str {
        self.values.get(name).map_or("", String::as_str)
    }

    /// JSON view with definitions, for `config show`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path.display().to_string(),
            "warnings": self.warnings,
            "keys": CONFIG_KEYS.iter().map(|key| json!({
                "name": key.name,
                "value": self.get(key.name),
                "default": key.default,
                "hot": key.hot,
                "description": key.description,
            })).collect::<Vec<_>>(),
        })
    }

    /// Sets one key: validates, rewrites the file atomically
    /// (temp + rename), returns whether a restart is needed.
    ///
    /// # Errors
    /// [`AppError`] on unknown key, invalid value, or IO failure.
    pub fn set(&mut self, name: &str, value: &str) -> Result<bool, AppError> {
        let key = CONFIG_KEYS
            .iter()
            .find(|key| key.name == name)
            .ok_or_else(|| AppError::InvalidInput(format!("unknown config key {name:?}")))?;
        validate_value(key, value)?;
        self.values.insert(name.to_owned(), value.to_owned());
        let mut table = toml::Table::new();
        for definition in CONFIG_KEYS {
            let current = self.get(definition.name);
            if current != definition.default {
                let parsed: toml::Value = match definition.name {
                    "activity_window_titles" => toml::Value::Boolean(current == "true"),
                    "trace_max_file_mb"
                    | "trace_keep_files"
                    | "backup_retention_daily"
                    | "backup_retention_weekly" => {
                        toml::Value::Integer(current.parse().unwrap_or(0))
                    }
                    _ => toml::Value::String(current.to_owned()),
                };
                table.insert(definition.name.to_owned(), parsed);
            }
        }
        let text = toml::to_string(&table)
            .map_err(|error| AppError::InvalidInput(format!("serialize config: {error}")))?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| AppError::InvalidInput(format!("config dir: {error}")))?;
        }
        let temp = self.path.with_extension("toml.tmp");
        std::fs::write(&temp, text)
            .map_err(|error| AppError::InvalidInput(format!("write config: {error}")))?;
        std::fs::rename(&temp, &self.path)
            .map_err(|error| AppError::InvalidInput(format!("rename config: {error}")))?;
        Ok(!key.hot)
    }
}
