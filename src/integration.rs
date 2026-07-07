//! `muster integration install claude`: idempotently wires up Claude Code's
//! `Stop` / `Notification` hooks in `~/.claude/settings.json` to call
//! `muster report`, so pane state stays accurate without any manual
//! configuration. The exact hook JSON shape (an array of `{matcher, hooks:
//! [{type, command}]}` entries per event name) mirrors Claude Code's
//! documented hooks configuration format; the `matcher` field is left empty
//! since `Stop`/`Notification` are not tool-scoped events.
//!
//! Takes `home` as an explicit parameter (rather than reading `$HOME`
//! itself) so tests can point it at a throwaway directory without ever
//! touching a real `~/.claude` and without mutating the process-global
//! `HOME` environment variable.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

const STOP_COMMAND: &str = "muster report --state done";
const NOTIFICATION_COMMAND: &str = "muster report --state blocked";
const BACKUP_FILE_NAME: &str = "settings.json.bak.muster";

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum InstallOutcome {
    Created,
    Updated,
    AlreadyInstalled,
}

impl InstallOutcome {
    pub fn message(self) -> &'static str {
        match self {
            Self::Created => "created ~/.claude/settings.json with muster hooks",
            Self::Updated => "added muster hooks to ~/.claude/settings.json",
            Self::AlreadyInstalled => "muster hooks already installed, nothing to do",
        }
    }
}

pub fn claude_settings_path(home: &Path) -> PathBuf {
    home.join(".claude").join("settings.json")
}

/// Installs (idempotently) the `muster report` hook commands into Claude
/// Code's settings file under `home`.
pub fn install_claude_hooks(home: &Path) -> Result<InstallOutcome> {
    let settings_path = claude_settings_path(home);

    let (mut root, existed, original_contents) = match fs::read_to_string(&settings_path) {
        Ok(contents) => {
            let value: Value = serde_json::from_str(&contents)
                .with_context(|| format!("parse {}", settings_path.display()))?;
            (value, true, Some(contents))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            (Value::Object(Map::new()), false, None)
        }
        Err(error) => {
            return Err(error).with_context(|| format!("read {}", settings_path.display()));
        }
    };

    if !root.is_object() {
        anyhow::bail!(
            "{} does not contain a JSON object at its root",
            settings_path.display()
        );
    }

    let stop_present = event_has_muster_command(&root, "Stop", STOP_COMMAND);
    let notification_present =
        event_has_muster_command(&root, "Notification", NOTIFICATION_COMMAND);
    if stop_present && notification_present {
        return Ok(InstallOutcome::AlreadyInstalled);
    }

    if let Some(contents) = original_contents {
        let backup_path = settings_path.with_file_name(BACKUP_FILE_NAME);
        fs::write(&backup_path, contents)
            .with_context(|| format!("write backup {}", backup_path.display()))?;
    }

    if !stop_present {
        add_muster_hook(&mut root, "Stop", STOP_COMMAND)?;
    }
    if !notification_present {
        add_muster_hook(&mut root, "Notification", NOTIFICATION_COMMAND)?;
    }

    if let Some(parent) = settings_path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let serialized = serde_json::to_string_pretty(&root).context("serialize settings.json")?;
    fs::write(&settings_path, format!("{serialized}\n"))
        .with_context(|| format!("write {}", settings_path.display()))?;

    Ok(if existed {
        InstallOutcome::Updated
    } else {
        InstallOutcome::Created
    })
}

fn event_has_muster_command(root: &Value, event: &str, command: &str) -> bool {
    root.get("hooks")
        .and_then(|hooks| hooks.get(event))
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry
                    .get("hooks")
                    .and_then(Value::as_array)
                    .is_some_and(|inner| {
                        inner.iter().any(|hook| {
                            hook.get("command").and_then(Value::as_str) == Some(command)
                        })
                    })
            })
        })
}

fn add_muster_hook(root: &mut Value, event: &str, command: &str) -> Result<()> {
    let Some(root_obj) = root.as_object_mut() else {
        anyhow::bail!("settings.json root must be an object");
    };
    let hooks = root_obj
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(hooks_obj) = hooks.as_object_mut() else {
        anyhow::bail!("settings.json `hooks` must be an object");
    };
    let event_array = hooks_obj
        .entry(event.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(array) = event_array.as_array_mut() else {
        anyhow::bail!("settings.json `hooks.{event}` must be an array");
    };
    array.push(json!({
        "matcher": "",
        "hooks": [
            { "type": "command", "command": command }
        ]
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempHome {
        path: PathBuf,
    }

    impl TempHome {
        fn new(name: &str) -> Self {
            let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "muster-integration-{name}-{}-{nonce}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp home for test");
            Self { path }
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn creates_settings_when_missing() {
        let home = TempHome::new("create");
        let outcome = install_claude_hooks(&home.path).expect("install");
        assert_eq!(outcome, InstallOutcome::Created);

        let settings_path = claude_settings_path(&home.path);
        let contents = fs::read_to_string(&settings_path).expect("read settings");
        let value: Value = serde_json::from_str(&contents).expect("parse settings");
        assert!(event_has_muster_command(&value, "Stop", STOP_COMMAND));
        assert!(event_has_muster_command(
            &value,
            "Notification",
            NOTIFICATION_COMMAND
        ));
        assert!(!settings_path.with_file_name(BACKUP_FILE_NAME).exists());
    }

    #[test]
    fn appends_to_existing_settings_and_preserves_unrelated_content() {
        let home = TempHome::new("append");
        let settings_path = claude_settings_path(&home.path);
        fs::create_dir_all(settings_path.parent().expect("settings parent")).expect("mkdir");
        fs::write(
            &settings_path,
            r#"{"otherSetting": true, "hooks": {"PreToolUse": []}}"#,
        )
        .expect("write existing settings");

        let outcome = install_claude_hooks(&home.path).expect("install");
        assert_eq!(outcome, InstallOutcome::Updated);

        let contents = fs::read_to_string(&settings_path).expect("read settings");
        let value: Value = serde_json::from_str(&contents).expect("parse settings");
        assert_eq!(
            value.get("otherSetting").and_then(Value::as_bool),
            Some(true)
        );
        assert!(value["hooks"].get("PreToolUse").is_some());
        assert!(event_has_muster_command(&value, "Stop", STOP_COMMAND));
        assert!(event_has_muster_command(
            &value,
            "Notification",
            NOTIFICATION_COMMAND
        ));

        let backup_path = settings_path.with_file_name(BACKUP_FILE_NAME);
        assert!(backup_path.exists());
        let backup_contents = fs::read_to_string(&backup_path).expect("read backup");
        assert!(backup_contents.contains("otherSetting"));
    }

    #[test]
    fn install_is_idempotent() {
        let home = TempHome::new("idempotent");
        install_claude_hooks(&home.path).expect("first install");
        let settings_path = claude_settings_path(&home.path);
        let backup_path = settings_path.with_file_name(BACKUP_FILE_NAME);

        let before = fs::read_to_string(&settings_path).expect("read before");
        let outcome = install_claude_hooks(&home.path).expect("second install");
        assert_eq!(outcome, InstallOutcome::AlreadyInstalled);
        let after = fs::read_to_string(&settings_path).expect("read after");
        assert_eq!(before, after);
        assert!(
            !backup_path.exists(),
            "an idempotent no-op run should not write a backup"
        );
    }
}
