//! Which scope (`<home>`) a command uses: `--home`/`--here`, `$AIRC_HOME`, the
//! enclosing `.airc`, the git project root, then the machine-account home.

use std::path::{Path, PathBuf};

/// Default home directory for persisted identity + IPC state.
///
/// Resolution:
///   1. `$AIRC_HOME` → explicit scope override (takes all).
///   2. Machine-account default: `$HOME/.airc` — a rootless cwd
///      uses the user's real identity, never a throwaway `./.airc`
///      scratch scope. Only falls back to `cwd/.airc` when no
///      `$HOME`/`$USERPROFILE` exists.
///
/// This is the consumer/project scope. Account-wide state still lives
/// under the canonical machine-account home (`$HOME/.airc`) inside
/// `airc-lib`. CWD-derived ancestor walking and git-project resolution
/// were removed (card 52984cb0): scope is no longer a function of where
/// you stand.
pub fn default_home_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("AIRC_HOME") {
        return PathBuf::from(home);
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    default_home_dir_for(&cwd)
}

/// Resolve the explicit home override from the global `--home` / `--here`
/// flags. `--home <path>` wins (and clap forbids passing both). `--here`
/// is the ergonomic shortcut for `AIRC_HOME=$PWD/.airc` (seam #1): the
/// intentional opt-in to a cwd-LOCAL scope. Returns `None` when neither
/// is set — the caller then falls back to [`default_home_dir`] (which
/// itself honours `$AIRC_HOME`, then the machine-account / git-project
/// resolution). Pure: `cwd` is injected so tests need no real `$PWD`.
pub fn explicit_home_override(
    home_flag: Option<PathBuf>,
    here_flag: bool,
    cwd: &Path,
) -> Option<PathBuf> {
    if let Some(home) = home_flag {
        return Some(home);
    }
    if here_flag {
        return Some(cwd.join(".airc"));
    }
    None
}

/// Card 52984cb0: scope resolves from an explicit source — `$AIRC_HOME`,
/// `--home`, or the machine-account default. CWD is NOT consulted.
pub fn default_home_dir_for(cwd: &Path) -> PathBuf {
    let _cwd = cwd; // kept for backward-compat signature
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".airc"))
        .unwrap_or_else(|| cwd.join(".airc"))
}

#[cfg(test)]
mod tests {
    use super::{default_home_dir_for, explicit_home_override};
    use std::path::{Path, PathBuf};

    /// what this catches (seam #1 `--here`): the override precedence.
    /// `--home` wins; `--here` resolves to the cwd-LOCAL `.airc` (the
    /// `AIRC_HOME=$PWD/.airc` shortcut); neither set returns None so the
    /// caller falls through to the machine-account / git-project default.
    /// If `--here` ever resolved to the machine-account home instead of
    /// `$PWD/.airc`, the whole point of the flag (an explicit local
    /// scope) would be lost — this pins it.
    #[test]
    fn explicit_home_override_precedence() {
        let cwd = Path::new("/work/project");

        // --home wins outright.
        assert_eq!(
            explicit_home_override(Some(PathBuf::from("/custom/home")), false, cwd),
            Some(PathBuf::from("/custom/home"))
        );
        // (and still wins even if --here were somehow also set; clap
        // forbids the combination, but the resolver is unambiguous.)
        assert_eq!(
            explicit_home_override(Some(PathBuf::from("/custom/home")), true, cwd),
            Some(PathBuf::from("/custom/home"))
        );
        // --here → cwd-local .airc, NOT the machine-account home.
        assert_eq!(
            explicit_home_override(None, true, cwd),
            Some(PathBuf::from("/work/project/.airc"))
        );
        // neither → None (caller falls back to default_home_dir).
        assert_eq!(explicit_home_override(None, false, cwd), None);
    }

    /// Card 52984cb0: `default_home_dir_for` ignores cwd entirely — it returns
    /// `$HOME/.airc` regardless of where the caller stands. The cwd parameter is
    /// backward-compat noise only; the function never walks ancestors or checks
    /// for enclosing `.airc`.
    #[test]
    fn default_home_ignores_cwd_returns_machine_account() {
        let tmp = tempfile::TempDir::new().unwrap();
        let saved = std::env::var("HOME").ok();
        std::env::set_var("HOME", tmp.path());

        // Even a deeply nested cwd that sits inside the temp dir: we should NOT
        // return anything under it. We always get TMP/.airc.
        let nested = tmp.path().join(".airc/debug/");
        let resolved = default_home_dir_for(&nested);
        assert_eq!(resolved, tmp.path().join(".airc"));

        match saved {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    /// When HOME is absent (and USERPROFILE too), `default_home_dir_for` falls
    /// back to `cwd/.airc`. This is the only cwd-dependent path — a last-resort,
    /// not ancestor walking.
    #[test]
    fn default_home_fallback_to_cwd_dot_airc() {
        let tmp = tempfile::TempDir::new().unwrap();
        let saved_home = std::env::var("HOME").ok();
        let saved_up = std::env::var("USERPROFILE").ok();
        std::env::remove_var("HOME");
        std::env::remove_var("USERPROFILE");

        let cwd = tmp.path().join("work/project");
        let resolved = default_home_dir_for(&cwd);
        assert_eq!(resolved, cwd.join(".airc"));

        match saved_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
        match saved_up {
            Some(u) => std::env::set_var("USERPROFILE", u),
            None => std::env::remove_var("USERPROFILE"),
        }
    }
}
