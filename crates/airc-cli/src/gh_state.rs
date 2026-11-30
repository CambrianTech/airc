use std::env;
use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use airc_lib::gh::governor::{GhBudget, GhClass, Reservation};
use serde_json::Value;

pub(crate) fn reserve_guarded_request(
    args: &[String],
    now: f64,
) -> Result<(bool, String), Box<dyn Error>> {
    reserve_request(args, now, GhClass::Beacon)
}

pub(crate) fn reserve_recovery_request(
    args: &[String],
    now: f64,
) -> Result<(bool, String), Box<dyn Error>> {
    reserve_request(args, now, GhClass::Recovery)
}

fn reserve_request(
    args: &[String],
    now: f64,
    class: GhClass,
) -> Result<(bool, String), Box<dyn Error>> {
    match GhBudget::account_default().reserve_class(args, now, class)? {
        Reservation::Allowed => Ok((true, "allowed".into())),
        Reservation::Denied {
            retry_after_secs,
            reason,
        } => Ok((false, format!("{reason}; retry in {retry_after_secs}s"))),
    }
}

pub(crate) fn budget_snapshot(now: f64) -> Result<(usize, usize), Box<dyn Error>> {
    Ok(GhBudget::account_default().snapshot(now)?)
}
pub(crate) fn command_class(args: &[String]) -> String {
    match args {
        [] => "unknown".to_string(),
        [first, rest @ ..] if first == "api" => rest
            .iter()
            .find(|part| !part.starts_with('-'))
            .map(|part| format!("api:{}", part.split('?').next().unwrap_or(part)))
            .unwrap_or_else(|| "api".to_string()),
        // every other command's class is its subcommand too (`pr:checks`, `run:view`), so the
        // audit says which calls spend the budget (card 73e67eb6)
        [first, second, ..] if !second.starts_with('-') => format!("{first}:{second}"),
        [first, ..] => first.clone(),
    }
}

pub(crate) fn safe_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut redact_next = false;
    for arg in args {
        if redact_next {
            out.push("<redacted>".to_string());
            redact_next = false;
            continue;
        }
        if matches!(
            arg.as_str(),
            "--input" | "-F" | "--field" | "-f" | "--raw-field"
        ) {
            out.push(arg.clone());
            if arg != "--input" {
                redact_next = true;
            }
            continue;
        }
        if arg.to_ascii_lowercase().contains("token")
            || arg.to_ascii_lowercase().contains("authorization:")
        {
            out.push("<redacted>".to_string());
        } else {
            out.push(arg.chars().take(180).collect());
        }
    }
    out
}

pub(crate) fn append_audit(event: &Value) {
    let path = audit_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if path
        .metadata()
        .map(|meta| meta.len() > audit_max_bytes())
        .unwrap_or(false)
    {
        let rotated = path.with_extension("jsonl.1");
        let _ = fs::remove_file(&rotated);
        let _ = fs::rename(&path, rotated);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{}", serde_json::to_string(event).unwrap_or_default());
    }
}

pub(crate) fn recent_events(count: usize) -> Vec<Value> {
    let mut rows: Vec<Value> = fs::read_to_string(audit_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    if rows.len() > count {
        rows.drain(0..rows.len() - count);
    }
    rows
}

fn audit_max_bytes() -> u64 {
    env::var("AIRC_GH_AUDIT_MAX_BYTES")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(262_144)
}

pub(crate) fn cwd() -> String {
    env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_default()
}

/// Per-account GitHub guard state lives under the machine-account home
/// (`~/.airc/gh/`), not a temp dir — same "all state under `.airc`"
/// discipline as the daemon socket. `.airc` is already per-user, so no
/// uid prefix is needed. The directory is created on demand.
fn gh_state_dir() -> PathBuf {
    let account_home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".airc"))
        // No home env at all (headless/broken env): fall back to a temp
        // `.airc` so the guard still functions rather than panicking.
        .unwrap_or_else(|| env::temp_dir().join(".airc"));
    let dir = account_home.join("gh");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub(crate) fn audit_path() -> PathBuf {
    env::var_os("AIRC_GH_AUDIT_LOG")
        .map(PathBuf::from)
        .unwrap_or_else(|| gh_state_dir().join("requests.jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_classes_match_legacy_shapes() {
        assert_eq!(
            command_class(&["api".into(), "/rate_limit".into()]),
            "api:/rate_limit"
        );
        assert_eq!(command_class(&["gist".into(), "edit".into()]), "gist:edit");
        assert_eq!(
            command_class(&["auth".into(), "status".into()]),
            "auth:status"
        );
        // what this catches (card 73e67eb6): the audit naming a pr/run call only by its command,
        // so which subcommand spent the budget could not be read
        assert_eq!(
            command_class(&["pr".into(), "checks".into(), "6322".into()]),
            "pr:checks"
        );
        assert_eq!(
            command_class(&["run".into(), "view".into(), "1".into()]),
            "run:view"
        );
        assert_eq!(command_class(&["--version".into()]), "--version");
    }

    #[test]
    fn safe_args_redacts_token_like_values() {
        let args = safe_args(&["api".into(), "--raw-field".into(), "token=abc".into()]);
        assert_eq!(args, vec!["api", "--raw-field", "<redacted>"]);
    }
}
