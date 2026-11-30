use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use airc_lib::gh::governor::{now_seconds, split_include_output, GhBudget};

use crate::gh_state::reserve_guarded_request;

const GIST_LIST_LIMIT: usize = 100;

pub fn run_resolve(
    channel: &str,
    create_if_missing: bool,
    require_invite: bool,
) -> Result<(), Box<dyn Error>> {
    let Some(gist_id) = resolve(channel, create_if_missing, require_invite)? else {
        return Err("channel gist could not be resolved".into());
    };
    println!("{gist_id}");
    Ok(())
}

pub fn run_find(channel: &str, require_invite: bool) -> Result<(), Box<dyn Error>> {
    if let Some(gist_id) = find_existing(channel, require_invite)? {
        println!("{gist_id}");
        Ok(())
    } else {
        Err("channel gist not found".into())
    }
}

pub fn run_remember_created(
    channel: &str,
    gist_id: &str,
    description: &str,
    payload_file: &Path,
) -> Result<(), Box<dyn Error>> {
    let envelope: Value = serde_json::from_str(&fs::read_to_string(payload_file)?)?;
    remember_created_gist(gist_id, channel, description, envelope)?;
    Ok(())
}

fn resolve(
    channel: &str,
    create_if_missing: bool,
    require_invite: bool,
) -> Result<Option<String>, Box<dyn Error>> {
    if channel.is_empty() {
        return Ok(None);
    }
    let attempts = if env::var("AIRC_RESOLVE_NO_RETRY").ok().as_deref() == Some("1") {
        1
    } else {
        3
    };
    let mut unavailable = false;
    for attempt in 0..attempts {
        match find_existing_with_state(channel, require_invite)? {
            Discovery::Found(gist_id) => return Ok(Some(gist_id)),
            Discovery::Unavailable => unavailable = true,
            Discovery::Missing => {}
        }
        if attempt < attempts - 1 {
            thread::sleep(Duration::from_millis(1500 * (attempt as u64 + 1)));
        }
    }
    if create_if_missing
        && !require_invite
        && !unavailable
        && GhBudget::account_default().backoff_until() <= now_seconds()
    {
        return create_new(channel);
    }
    Ok(None)
}

pub fn run_host_preflight(channel: &str, config: Option<&Path>) -> Result<(), Box<dyn Error>> {
    if let Some(gist_id) = config_channel_gist(config, channel) {
        println!("{gist_id}");
        return Ok(());
    }
    match find_existing_with_state(channel, false)? {
        Discovery::Found(gist_id) => {
            println!("{gist_id}");
            Ok(())
        }
        Discovery::Unavailable => Err(ExitCodeError(2).into()),
        Discovery::Missing => Err(ExitCodeError(1).into()),
    }
}

fn find_existing(channel: &str, require_invite: bool) -> Result<Option<String>, Box<dyn Error>> {
    Ok(match find_existing_with_state(channel, require_invite)? {
        Discovery::Found(gist_id) => Some(gist_id),
        Discovery::Missing | Discovery::Unavailable => None,
    })
}

enum Discovery {
    Found(String),
    Missing,
    Unavailable,
}

fn find_existing_with_state(
    channel: &str,
    require_invite: bool,
) -> Result<Discovery, Box<dyn Error>> {
    let Some(gists) = list_user_gists()? else {
        return Ok(Discovery::Unavailable);
    };
    let candidates: Vec<Value> = gists
        .into_iter()
        .filter(|gist| {
            let desc = gist
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            desc.starts_with("airc mesh") || desc.starts_with("airc room:")
        })
        .collect();

    if let Some(gist_id) = choose_canonical(
        candidates
            .iter()
            .filter(|gist| is_single_channel_match(gist, channel, require_invite)),
        channel,
    ) {
        return Ok(Discovery::Found(gist_id));
    }

    let mut deep_canonical = Vec::new();
    for gist in &candidates {
        let Some(gist_id) = gist.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(mut full) = get_gist(gist_id)? {
            if is_single_channel_match(&full, channel, require_invite) {
                carry_timestamp(gist, &mut full);
                deep_canonical.push(full);
            }
        }
    }
    if let Some(gist_id) = choose_canonical(deep_canonical.iter(), channel) {
        return Ok(Discovery::Found(gist_id));
    }

    if let Some(gist_id) = oldest(
        candidates
            .iter()
            .filter(|gist| gist_describes_channel(gist, channel, require_invite)),
    ) {
        return Ok(Discovery::Found(gist_id));
    }

    let mut deep_legacy = Vec::new();
    for gist in &candidates {
        let Some(gist_id) = gist.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(mut full) = get_gist(gist_id)? {
            if gist_describes_channel(&full, channel, require_invite) {
                carry_timestamp(gist, &mut full);
                deep_legacy.push(full);
            }
        }
    }
    if let Some(gist_id) = oldest(deep_legacy.iter()) {
        return Ok(Discovery::Found(gist_id));
    }
    Ok(Discovery::Missing)
}

fn list_user_gists() -> Result<Option<Vec<Value>>, Box<dyn Error>> {
    let fresh_sec = env_f64("AIRC_GIST_LIST_CACHE_SEC", 60.0);
    if let Some(cached) = load_cached_gist_list(fresh_sec) {
        return Ok(Some(cached));
    }
    if GhBudget::account_default().backoff_until() > now_seconds() {
        return Ok(load_cached_gist_list(env_f64(
            "AIRC_GIST_LIST_STALE_SEC",
            900.0,
        )));
    }
    let args = vec![
        "api".to_string(),
        "--include".to_string(),
        format!("gists?per_page={GIST_LIST_LIMIT}"),
    ];
    let (allowed, _) = reserve_guarded_request(&args, now_seconds())?;
    if !allowed {
        return Ok(load_cached_gist_list(env_f64(
            "AIRC_GIST_LIST_STALE_SEC",
            900.0,
        )));
    }
    let gh = airc_core::gh_executable::resolve();
    let Ok(output) = airc_core::process::background(gh).args(&args).output() else {
        return Ok(load_cached_gist_list(env_f64(
            "AIRC_GIST_LIST_STALE_SEC",
            900.0,
        )));
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        GhBudget::account_default().note_rate_limit(&format!("{stderr}{stdout}"));
        return Ok(load_cached_gist_list(env_f64(
            "AIRC_GIST_LIST_STALE_SEC",
            900.0,
        )));
    }
    let (headers, body) = split_include_output(&stdout);
    GhBudget::account_default().note_rate_limit(&headers);
    let loaded: Value = serde_json::from_str(body.trim())?;
    let Some(items) = loaded.as_array() else {
        return Ok(None);
    };
    let gists = items.clone();
    save_cached_gist_list(&gists);
    Ok(Some(gists))
}

fn get_gist(gist_id: &str) -> Result<Option<Value>, Box<dyn Error>> {
    if GhBudget::account_default().backoff_until() > now_seconds() {
        return Ok(None);
    }
    let args = vec![
        "api".to_string(),
        "--include".to_string(),
        format!("gists/{gist_id}"),
    ];
    let (allowed, _) = reserve_guarded_request(&args, now_seconds())?;
    if !allowed {
        return Ok(None);
    }
    let gh = airc_core::gh_executable::resolve();
    let Ok(output) = airc_core::process::background(gh).args(&args).output() else {
        return Ok(None);
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        GhBudget::account_default().note_rate_limit(&format!("{stderr}{stdout}"));
        return Ok(None);
    }
    let (headers, body) = split_include_output(&stdout);
    GhBudget::account_default().note_rate_limit(&headers);
    Ok(serde_json::from_str(body.trim()).ok())
}

fn create_new(channel: &str) -> Result<Option<String>, Box<dyn Error>> {
    if GhBudget::account_default().backoff_until() > now_seconds() {
        return Ok(None);
    }
    let envelope = json!({
        "airc": 1,
        "kind": "mesh",
        "channels": [channel],
    });
    let tmpdir = env::temp_dir().join(format!(
        "airc-channel-gist-{}-{}",
        std::process::id(),
        now_seconds() as u64
    ));
    fs::create_dir_all(&tmpdir)?;
    let seed_path = tmpdir.join(format!("airc-room-{channel}.json"));
    fs::write(&seed_path, serde_json::to_vec(&envelope)?)?;
    let description = format!("airc room: #{channel} (post-3c per-channel gist)");
    let args = vec![
        "gist".to_string(),
        "create".to_string(),
        "-d".to_string(),
        description.clone(),
        seed_path.display().to_string(),
    ];
    let result = create_new_with_args(&args);
    let _ = fs::remove_dir_all(&tmpdir);
    let gist_id = result?;
    if let Some(gist_id) = gist_id.as_deref() {
        remember_created_gist(gist_id, channel, &description, envelope)?;
    }
    Ok(gist_id)
}

fn create_new_with_args(args: &[String]) -> Result<Option<String>, Box<dyn Error>> {
    let (allowed, _) = reserve_guarded_request(args, now_seconds())?;
    if !allowed {
        return Ok(None);
    }
    let gh = airc_core::gh_executable::resolve();
    let Ok(output) = airc_core::process::background(gh).args(args).output() else {
        return Ok(None);
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        GhBudget::account_default().note_rate_limit(&format!("{stderr}{stdout}"));
        return Ok(None);
    }
    let gist_id = stdout
        .lines()
        .rev()
        .find_map(|line| line.rsplit('/').next())
        .map(str::trim)
        .filter(|value| valid_gist_id(value))
        .map(ToOwned::to_owned);
    Ok(gist_id)
}

fn remember_created_gist(
    gist_id: &str,
    channel: &str,
    description: &str,
    envelope: Value,
) -> Result<(), Box<dyn Error>> {
    if !valid_gist_id(gist_id) {
        return Ok(());
    }
    let mut cached = load_cached_gist_list(f64::INFINITY).unwrap_or_default();
    cached.retain(|gist| gist.get("id").and_then(Value::as_str) != Some(gist_id));
    let filename = format!("airc-room-{channel}.json");
    cached.insert(
        0,
        json!({
            "id": gist_id,
            "description": description,
            "created_at": now_iso_utc(),
            "updated_at": now_iso_utc(),
            "files": {
                filename.clone(): {
                    "filename": filename,
                    "content": serde_json::to_string(&envelope)?,
                }
            }
        }),
    );
    cached.truncate(GIST_LIST_LIMIT);
    save_cached_gist_list(&cached);
    Ok(())
}

fn choose_canonical<'a>(matches: impl Iterator<Item = &'a Value>, channel: &str) -> Option<String> {
    let matches: Vec<&Value> = matches.collect();
    let prefix = format!("airc room: #{channel}");
    oldest(matches.iter().copied().filter(|gist| {
        gist.get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .starts_with(&prefix)
    }))
    .or_else(|| oldest(matches.into_iter()))
}

fn oldest<'a>(matches: impl Iterator<Item = &'a Value>) -> Option<String> {
    matches
        .filter_map(|gist| {
            let id = gist.get("id")?.as_str()?.to_string();
            let created = gist
                .get("created_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some((created, id))
        })
        .min_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)))
        .map(|(_, id)| id)
}

fn is_single_channel_match(gist: &Value, channel: &str, require_invite: bool) -> bool {
    let exact_name = format!("airc-room-{channel}.json");
    gist.get("files")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|files| files.iter())
        .any(|(name, entry)| {
            let Some(envelope) = entry
                .get("content")
                .and_then(Value::as_str)
                .and_then(|content| serde_json::from_str::<Value>(content).ok())
            else {
                return false;
            };
            if require_invite
                && !envelope
                    .get("invite")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                return false;
            }
            let channels = envelope.get("channels").and_then(Value::as_array);
            (name == &exact_name
                && channels
                    .into_iter()
                    .flatten()
                    .any(|item| item.as_str() == Some(channel)))
                || channels
                    .map(|items| items.len() == 1 && items[0].as_str() == Some(channel))
                    .unwrap_or(false)
        })
}

fn gist_describes_channel(gist: &Value, channel: &str, require_invite: bool) -> bool {
    gist.get("files")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|files| files.values())
        .any(|entry| {
            let Some(envelope) = entry
                .get("content")
                .and_then(Value::as_str)
                .and_then(|content| serde_json::from_str::<Value>(content).ok())
            else {
                return false;
            };
            if require_invite
                && !envelope
                    .get("invite")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                return false;
            }
            envelope
                .get("channels")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|item| item.as_str() == Some(channel))
        })
}

fn carry_timestamp(source: &Value, target: &mut Value) {
    if let Some(created_at) = source.get("created_at").cloned() {
        target["created_at"] = created_at;
    }
}

fn config_channel_gist(config: Option<&Path>, channel: &str) -> Option<String> {
    let path = config?;
    let raw = fs::read_to_string(path).ok()?;
    let root: Value = serde_json::from_str(&raw).ok()?;
    let gist_id = root
        .get("channel_gists")?
        .get(channel)?
        .as_str()?
        .to_string();
    valid_gist_id(&gist_id).then_some(gist_id)
}

fn valid_gist_id(gist_id: &str) -> bool {
    (8..=64).contains(&gist_id.len()) && gist_id.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn cache_path() -> PathBuf {
    if let Some(path) = env::var_os("AIRC_GH_GIST_LIST_CACHE_PATH") {
        return PathBuf::from(path);
    }
    let suffix = state_suffix();
    env::temp_dir().join(format!("airc-gh-gist-list-{suffix}.json"))
}

fn state_suffix() -> String {
    #[cfg(unix)]
    {
        // SAFETY: `getuid` has no preconditions, does not dereference pointers,
        // and returns the numeric user id for the current process.
        unsafe { libc::getuid().to_string() }
    }
    #[cfg(not(unix))]
    {
        env::var("USERNAME").unwrap_or_else(|_| "user".to_string())
    }
}

fn load_cached_gist_list(max_age: f64) -> Option<Vec<Value>> {
    let path = cache_path();
    let age = fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .map(|elapsed| elapsed.as_secs_f64())?;
    if age > max_age {
        return None;
    }
    serde_json::from_str::<Vec<Value>>(&fs::read_to_string(path).ok()?).ok()
}

fn save_cached_gist_list(gists: &[Value]) {
    let path = cache_path();
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if fs::write(&tmp, serde_json::to_vec(gists).unwrap_or_default()).is_ok() {
        let _ = fs::rename(tmp, path);
    }
}

fn now_iso_utc() -> String {
    let seconds = now_seconds() as i64;
    let Some(datetime) = chrono::DateTime::from_timestamp(seconds, 0) else {
        return "1970-01-01T00:00:00Z".to_string();
    };
    datetime
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        .replace("+00:00", "Z")
}

fn env_f64(name: &str, default: f64) -> f64 {
    env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[derive(Debug)]
struct ExitCodeError(u8);

impl std::fmt::Display for ExitCodeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "exit {}", self.0)
    }
}

impl Error for ExitCodeError {}

pub fn command_exit_code(error: &(dyn Error + 'static)) -> Option<u8> {
    error.downcast_ref::<ExitCodeError>().map(|error| error.0)
}

#[cfg(test)]
fn scoped_cache_path(suffix: &str) -> PathBuf {
    env::temp_dir().join(format!(
        "airc-channel-gist-test-{}-{suffix}.json",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn single_channel_exact_file_matches() {
        let gist = json!({
            "files": {
                "airc-room-general.json": {"content": r#"{"channels":["general"]}"#}
            }
        });

        assert!(is_single_channel_match(&gist, "general", false));
    }

    #[test]
    fn require_invite_rejects_uninvited_gist() {
        let gist = json!({
            "files": {
                "airc-room-general.json": {"content": r#"{"channels":["general"]}"#}
            }
        });

        assert!(!is_single_channel_match(&gist, "general", true));
    }

    #[test]
    fn canonical_description_wins_before_oldest_fallback() {
        let generic = json!({
            "id": "bbbbbbbb",
            "description": "airc mesh",
            "created_at": "2026-01-01T00:00:00Z"
        });
        let room = json!({
            "id": "aaaaaaaa",
            "description": "airc room: #general",
            "created_at": "2026-02-01T00:00:00Z"
        });

        assert_eq!(
            choose_canonical([generic, room].iter(), "general"),
            Some("aaaaaaaa".to_string())
        );
    }

    #[test]
    fn remember_created_updates_discovery_cache() {
        let path = scoped_cache_path("remember");
        temp_env::with_var(
            "AIRC_GH_GIST_LIST_CACHE_PATH",
            Some(path.as_os_str()),
            || {
                let _ = fs::remove_file(&path);
                remember_created_gist(
                    "0123456789abcdef",
                    "general",
                    "airc room: #general",
                    json!({"channels":["general"]}),
                )
                .unwrap();

                let cached = load_cached_gist_list(f64::INFINITY).unwrap();
                assert_eq!(cached[0]["id"], "0123456789abcdef");
                assert_eq!(
                    cached[0]["files"]["airc-room-general.json"]["filename"],
                    "airc-room-general.json"
                );
                let _ = fs::remove_file(&path);
            },
        );
    }
}
