//! Retire managed, terminal worktrees without losing their branch history.
use std::path::Path;

fn git(path: &Path, args: &[&str]) -> Result<String, String> {
    let out = airc_core::process::background("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    String::from_utf8(out.stdout)
        .map(|s| s.trim().to_owned())
        .map_err(|e| e.to_string())
}

/// Why a checkout is still there. The two are never one word: a pass that keeps what it should keep did its
/// work, and one that could not judge or remove a checkout did not (Codex, b8945f5c).
#[derive(Debug)]
pub(crate) enum NotRetired {
    /// Kept on purpose. `why` is counted, `detail` is said beside the checkout.
    Kept { why: &'static str, detail: String },
    /// Git or the filesystem failed: whether it could have gone is unknown.
    Failed(String),
}

impl NotRetired {
    pub(crate) fn kept(why: &'static str, detail: impl Into<String>) -> Self {
        Self::Kept {
            why,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for NotRetired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Kept { detail, .. } | Self::Failed(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for NotRetired {}

/// Every error `git` and the filesystem hand back is a failure. Keeping is always said with [`NotRetired::kept`].
impl From<String> for NotRetired {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

#[derive(Debug)]
pub(crate) struct Retirement {
    /// The checkout was removed, but Git refused branch deletion. Preserve the
    /// diagnostic and recovery ref; this is partial completion, not a retryable checkout.
    pub(crate) retained_branch: Option<String>,
}

pub(crate) fn attached_branch(path: &Path) -> Result<Option<String>, String> {
    let out = airc_core::process::background("git")
        .arg("-C")
        .arg(path)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.code() == Some(1) {
        return Ok(None);
    }
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    let branch = String::from_utf8(out.stdout).map_err(|e| e.to_string())?;
    let branch = branch.trim();
    if branch.is_empty() {
        return Err("empty branch identity; retained".into());
    }
    Ok(Some(branch.to_owned()))
}

/// What a retirement must prove about the commits a checkout holds, by what its card says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Proof {
    /// A finished card: every commit is pushed. The branch goes; a recovery ref keeps it.
    Pushed,
    /// A card nobody holds: the checkout has no commit of its own, so a later claim starting
    /// again from the base has lost nothing (a claim resumes pushed work only through a pull
    /// request: Codex's review of airc#1775).
    Unworked,
}

/// How far a retirement pass may reach: it decides what may be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    /// Finished cards only: the daemon on its own (the steward, a merge) and a plain
    /// `airc work cleanup --force`. A claim released on another node says nothing about a
    /// tool still running in the checkout here, and nothing excludes one (Codex's review of
    /// airc#1775).
    FinishedOnly,
    /// `airc work cleanup --force --include-unheld`, typed by an operator who knows nobody
    /// is in the checkouts (a node stopped): an unheld card's unworked checkout too.
    IncludeUnheld,
}

impl Proof {
    /// The proof for a card's checkout; `None` when it stays whatever it holds: someone can
    /// be working in it, or nobody who can answer for that asked.
    pub(crate) fn of(checkout_use: airc_work::CheckoutUse, asked: Asked) -> Option<Self> {
        match (checkout_use, asked) {
            (airc_work::CheckoutUse::Finished, _) => Some(Self::Pushed),
            (airc_work::CheckoutUse::Unheld, Asked::IncludeUnheld) => Some(Self::Unworked),
            (airc_work::CheckoutUse::Unheld, Asked::FinishedOnly)
            | (airc_work::CheckoutUse::Held, _) => None,
        }
    }
}

/// The branches work is integrated into: never a card's own, and what "no commit of its own"
/// is measured against.
const INTEGRATION_BRANCHES: [&str; 3] = ["main", "master", "canary"];

/// HEAD is reachable from an integration branch as this checkout last fetched it: no commit
/// here is the card's own. A branch that moved on since only makes the proof harder to give.
pub(crate) fn unworked(path: &Path) -> Result<(), NotRetired> {
    let reached = INTEGRATION_BRANCHES.iter().any(|branch| {
        let remote = format!("refs/remotes/origin/{branch}");
        // Exit 1 (not an ancestor) and a missing ref both leave it unproven: it is kept.
        git(path, &["merge-base", "--is-ancestor", "HEAD", &remote]).is_ok()
    });
    if reached {
        return Ok(());
    }
    Err(NotRetired::kept(
        "own commits",
        "nobody holds the card, but the checkout has commits of its own; retained",
    ))
}

/// Caller must establish from the card what may be removed (`proof`). This function checks the
/// filesystem again immediately before removing anything. A recovery ref keeps
/// the exact history available even after a squash merge removes the remote ref.
pub(crate) fn retire(
    path: &Path,
    managed_root: &Path,
    proof: Proof,
) -> Result<Retirement, NotRetired> {
    let root = managed_root.canonicalize().map_err(|e| e.to_string())?;
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    if path == root || !path.starts_with(&root) {
        return Err(NotRetired::kept(
            "not managed",
            "refusing non-managed or primary checkout",
        ));
    }
    let mirrors = root.parent().map(|airc| airc.join("mirrors"));
    match Checkout::of(&path, mirrors.as_deref())? {
        Checkout::Worktree => retire_worktree(&path, proof),
        Checkout::CardClone { mirror } => retire_card_clone(&path, &mirror, proof),
    }
}

/// The two shapes airc gives a card (`airc_lib::work_worktree`): a worktree of the operator's
/// checkout, or a citizen's card clone whose objects come from airc's mirror. One retirement
/// serves both; before, a clone was "non-managed" and every one stayed (the M5: 254 of 438
/// checkouts, 2026-11-27).
#[derive(Debug, PartialEq, Eq)]
enum Checkout {
    Worktree,
    CardClone { mirror: std::path::PathBuf },
}

impl Checkout {
    /// `mirrors` is airc's mirror directory beside the managed root (`~/.airc/mirrors`).
    fn of(path: &Path, mirrors: Option<&Path>) -> Result<Self, NotRetired> {
        let dot_git = path.join(".git");
        if dot_git.is_file() {
            return Ok(Self::Worktree);
        }
        let alternates = dot_git.join("objects").join("info").join("alternates");
        let objects = std::fs::read_to_string(&alternates).map_err(|_| {
            NotRetired::kept(
                "not managed",
                "refusing a checkout that is neither a worktree nor a card clone",
            )
        })?;
        let mut sources = objects
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty());
        let (Some(source), None) = (sources.next(), sources.next()) else {
            return Err(NotRetired::kept(
                "not managed",
                "refusing a card clone whose objects come from other than one mirror",
            ));
        };
        let mirror = Path::new(source)
            .parent()
            .ok_or_else(|| "card clone's alternates name no repository".to_string())?
            .canonicalize()
            .map_err(|e| format!("card clone's mirror: {e}"))?;
        let mirrors = mirrors
            .ok_or_else(|| "the managed root has no parent, so no mirror directory".to_string())?
            .canonicalize()
            .map_err(|e| format!("airc mirrors: {e}"))?;
        if !mirror.starts_with(&mirrors) {
            return Err(NotRetired::kept(
                "not managed",
                "refusing a card clone whose objects are not airc's mirror",
            ));
        }
        Ok(Self::CardClone { mirror })
    }
}

/// The proofs every shape keeps before anything is removed: a card branch, nothing uncommitted
/// or unpushed, no ignored files. Returns the branch and the HEAD they were proven at.
fn proven_terminal(path: &Path, proof: Proof) -> Result<(String, String), NotRetired> {
    let branch = attached_branch(path)?
        .ok_or_else(|| NotRetired::kept("detached", "detached HEAD; checkout retained"))?;
    if INTEGRATION_BRANCHES.contains(&branch.as_str()) {
        return Err(NotRetired::kept(
            "integration branch",
            format!("refusing integration branch {branch}"),
        ));
    }
    match crate::work_commands::probe_dirty_status_at(path) {
        crate::work_commands::DirtyStatus::Clean => {}
        crate::work_commands::DirtyStatus::Dirty => {
            return Err(NotRetired::kept(
                "local work",
                "worktree has uncommitted or unpushed work",
            ))
        }
        crate::work_commands::DirtyStatus::Unknown => {
            return Err(NotRetired::Failed(
                "git could not say whether the worktree is clean".into(),
            ))
        }
    }
    // Ignored files can contain valuable local artifacts too. Keep them rather
    // than relying on removal's willingness to discard ignored files. The card's
    // own airc scope is not one: airc wrote it when an agent worked the card, and
    // it is the card's alone (the M5 2026-12-06: 97 of 114 Merged or Closed
    // checkouts retained for their `.airc/events.sqlite` and `identity.key`).
    let ignored = git(
        path,
        &["ls-files", "--others", "--ignored", "--exclude-standard"],
    )?;
    if ignored.lines().any(|file| !is_own_scope(file)) {
        return Err(NotRetired::kept(
            "ignored files",
            "worktree contains ignored files; retain until reviewed",
        ));
    }
    scope_authored_nothing(path)?;
    if proof == Proof::Unworked {
        unworked(path)?;
    }
    let head = git(path, &["rev-parse", "HEAD"])?;
    Ok((branch, head))
}

/// Whether `file` (as `git ls-files` names it, relative to the checkout's root) is
/// in the checkout's own airc scope, the `.airc` directory at its root.
fn is_own_scope(file: &str) -> bool {
    file.starts_with(".airc/")
}

/// The checkout's own scope holds no event. A message published while no peer is reachable is not
/// queued anywhere else: the author's store is its only copy until a peer pulls it, and a finished
/// card proves nothing about that (Cormac's review of #1721). So a scope whose store holds an event,
/// or cannot be read without writing it, keeps its checkout; a scope that authored nothing takes its
/// unused key with it.
fn scope_authored_nothing(path: &Path) -> Result<(), NotRetired> {
    let store = path.join(".airc").join(SCOPE_STORE);
    if !store.exists() {
        return Ok(());
    }
    let held = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("reading the checkout's airc scope: {e}"))?
        .block_on(airc_store::scope_contents::holds_events(&store))
        .map_err(|e| format!("the checkout's airc scope could not be read; retained: {e}"))?;
    if held {
        return Err(NotRetired::kept(
            "own events",
            "the checkout's airc scope holds events; retained until they are pulled",
        ));
    }
    Ok(())
}

/// The store file of a scope, as `airc-identity` and `airc-trust` name it.
const SCOPE_STORE: &str = "events.sqlite";

/// A card clone: its recovery ref is written into the mirror its objects come from, then the
/// clone (a directory that is only this card's) is removed. Proven again just before removal.
fn retire_card_clone(path: &Path, mirror: &Path, proof: Proof) -> Result<Retirement, NotRetired> {
    let (branch, head) = proven_terminal(path, proof)?;
    let recovery = format!("refs/airc/retired/{branch}/{head}");
    git(
        path,
        &[
            "push",
            "--quiet",
            // Git emits a local push destination it can parse on this platform.
            &git(mirror, &["--git-dir=.", "rev-parse", "--absolute-git-dir"])?,
            &format!("{head}:{recovery}"),
        ],
    )?;
    release_submodules(path)?;
    if proven_terminal(path, proof)? != (branch.clone(), head) {
        return Err(NotRetired::kept(
            "in use",
            "branch or HEAD changed during retirement; checkout retained",
        ));
    }
    std::fs::remove_dir_all(path).map_err(|e| format!("card clone removal: {e}"))?;
    println!(
        "retired: {branch}; recovery: {recovery} in {}",
        mirror.display()
    );
    Ok(Retirement {
        retained_branch: None,
    })
}

fn retire_worktree(path: &Path, proof: Proof) -> Result<Retirement, NotRetired> {
    let path = path.to_path_buf();
    let (branch, head) = proven_terminal(&path, proof)?;
    let common = git(
        &path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let repo = Path::new(&common);
    let branch_line = format!("branch refs/heads/{branch}");
    if git(repo, &["worktree", "list", "--porcelain"])?
        .lines()
        .filter(|line| *line == branch_line)
        .count()
        != 1
    {
        return Err(NotRetired::kept(
            "shared branch",
            format!("branch {branch} is shared or its worktree registration is ambiguous"),
        ));
    }
    let recovery = format!("refs/airc/retired/{branch}/{head}");
    git(&path, &["update-ref", &recovery, &head])?;
    if attached_branch(&path)?.as_deref() != Some(branch.as_str())
        || git(&path, &["rev-parse", "HEAD"])? != head
    {
        return Err(NotRetired::kept(
            "in use",
            "branch or HEAD changed during retirement; checkout retained",
        ));
    }
    release_submodules(&path)?;
    // No --force or recursive deletion. Git protects locked checkouts and dirty
    // races; submodules were released above only if they held nothing unique.
    // Failure retains branch.
    git(
        repo,
        &[
            "worktree",
            "remove",
            path.to_str()
                .ok_or_else(|| "non-UTF8 worktree path".to_string())?,
        ],
    )?;
    let retained_branch = retire_branch(repo, &branch, &head).err().map(|error| {
        format!("checkout removed; branch {branch} retained: {error}; recovery: {recovery}")
    });
    if retained_branch.is_none() {
        println!("retired: {branch}; recovery: {recovery}");
    }
    Ok(Retirement { retained_branch })
}

/// Let `worktree remove` retire a worktree that initialized submodules. Git keeps
/// each submodule's repository in the worktree's own gitdir (`modules/`) and
/// refuses to remove the worktree while that directory exists, even after a
/// clean `deinit`, so every repo with a submodule (continuum's vendored engine)
/// left each merged card's checkout behind for a human.
///
/// `modules/` is deleted only when every repository in it was examined and holds
/// nothing that exists nowhere else (Codex on #1602: never infer safety from
/// what a scan skipped). Every repository on disk must belong to an initialized
/// submodule at its recorded commit, including present checkouts whose shared
/// registration was cleared by a sibling. A genuinely deinitialized or unmapped
/// repository remains unexamined, so the worktree is kept. Each examined
/// repository must have no stash, no commit (local branches, HEAD or reflog) reachable from neither its remotes
/// nor the recorded commit, and no ignored files in its checkout. Every git call
/// is checked; a failure keeps the worktree. `deinit` runs WITHOUT --force, so
/// git itself refuses a checkout that changed since.
fn release_submodules(path: &Path) -> Result<(), NotRetired> {
    let git_dir = git(path, &["rev-parse", "--path-format=absolute", "--git-dir"])?;
    let modules = Path::new(&git_dir).join("modules");
    if !modules.is_dir() {
        return Ok(());
    }
    let mut examined = Vec::new();
    // Registration lives in shared superproject config: deinit in one worktree
    // clears it for siblings too. Command-local activity discovers their actual
    // checkouts without initializing anything or rewriting that shared config.
    for line in git(
        path,
        &[
            "-c",
            "submodule.active=.",
            "submodule",
            "status",
            "--recursive",
        ],
    )?
    .lines()
    {
        // `submodule status` leads each line with its state (' ' at the recorded
        // commit, '-' not initialized, '+' elsewhere, 'U' conflicted). `git()` trims
        // the output, which strips the first line's leading ' ', so a line that
        // starts with the commit itself is a ' ' line.
        let (state, rest) = match line.chars().next() {
            Some(mark @ (' ' | '-' | '+' | 'U')) => (mark, &line[1..]),
            Some(c) if c.is_ascii_hexdigit() => (' ', line),
            _ => return Err(format!("unreadable submodule status line: {line}").into()),
        };
        let mut fields = rest.split_whitespace();
        let (Some(recorded), Some(sub)) = (fields.next(), fields.next()) else {
            return Err(format!("unreadable submodule status line: {line}").into());
        };
        match state {
            ' ' => {}
            '-' => continue, // not initialized here: its repository, if any, stays unexamined
            _ => {
                return Err(NotRetired::kept(
                    "submodule work",
                    format!("submodule {sub} is not at its recorded commit ({state})"),
                ))
            }
        }
        let checkout = path.join(sub);
        let repo = git(&checkout, &["rev-parse", "--absolute-git-dir"])?;
        verify_submodule_contents(&checkout, recorded, &checkout)?;
        examined.push(
            Path::new(&repo)
                .canonicalize()
                .map_err(|e| format!("submodule {sub} repository: {e}"))?,
        );
    }
    for repo in repositories_under(&modules)? {
        if !examined.contains(&repo) {
            return Err(NotRetired::kept(
                "submodule work",
                format!(
                    "unexamined submodule repository retained: {}",
                    repo.display()
                ),
            ));
        }
    }
    git(
        path,
        &["-c", "submodule.active=.", "submodule", "deinit", "--all"],
    )?;
    std::fs::remove_dir_all(&modules)
        .map_err(|e| format!("submodule repositories retained: {e}").into())
}

/// Validate submodule content and prevent retiring storage used by another checkout.
fn verify_submodule_contents(
    checkout: &Path,
    recorded: &str,
    expected_checkout: &Path,
) -> Result<(), NotRetired> {
    let kept = |detail: String| Err(NotRetired::kept("submodule work", detail));
    let sub = checkout.display();
    let registrations = git(checkout, &["worktree", "list", "--porcelain", "-z"])?;
    let paths: Vec<_> = registrations
        .split('\0')
        .filter_map(|field| field.strip_prefix("worktree "))
        .collect();
    let repository = git(checkout, &["rev-parse", "--absolute-git-dir"])?;
    if paths.len() != 1 {
        return kept(format!("submodule {sub} has other worktree registrations"));
    }
    // Submodules report their gitdir as the main registration on some Git
    // versions; neither spelling permits additional linked worktrees.
    let registered = Path::new(paths[0])
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if registered
        != expected_checkout
            .canonicalize()
            .map_err(|e| e.to_string())?
        && registered
            != Path::new(&repository)
                .canonicalize()
                .map_err(|e| e.to_string())?
    {
        return kept(format!("submodule {sub} has other worktree registrations"));
    }
    if !git(
        checkout,
        &["status", "--porcelain", "--untracked-files=all"],
    )?
    .is_empty()
    {
        return kept(format!("submodule {sub} has uncommitted work"));
    }
    let unique = git(
        checkout,
        // Every ref but tags (branches, the stash, custom refs such as refs/keep/*),
        // HEAD and every reflog. Tags are judged against the origin instead
        // (`unverified_tags`): a submodule fetches its upstream's tags (llama.cpp:
        // 6,282) whose commits no remote branch reaches (card fb048121).
        &[
            "rev-list",
            "--exclude=refs/tags/*",
            "--all",
            "--reflog",
            "HEAD",
            "--not",
            "--remotes",
            recorded,
        ],
    )?;
    if !unique.is_empty() {
        return kept(format!("submodule {sub} holds commits found nowhere else"));
    }
    let unverified = unverified_tags(checkout, recorded)?;
    if !unverified.is_empty() {
        return kept(format!(
            "submodule {sub} has tags its origin does not hold, reaching commits found nowhere else: {}",
            unverified.join(", ")
        ));
    }
    if !git(checkout, &["stash", "list"])?.is_empty() {
        return kept(format!("submodule {sub} holds a stash"));
    }
    if !git(
        checkout,
        &["ls-files", "--others", "--ignored", "--exclude-standard"],
    )?
    .is_empty()
    {
        return kept(format!(
            "submodule {sub} contains ignored files; retain until reviewed"
        ));
    }
    Ok(())
}

/// The tags in `checkout` that reach commits nothing else here reaches (no local branch,
/// HEAD, reflog, remote branch or the recorded commit) and that are not the origin's own:
/// the origin has no tag of that name, or it names another object. Empty when no commit is
/// reachable only through tags, the common case, which asks the origin nothing. Otherwise
/// the origin's tags are read (`ls-remote`), and failing to read them is an error, so the
/// worktree is kept (Codex on #1606: a fetched upstream tag is the origin's; a tag made here,
/// or one that diverged, is work).
fn unverified_tags(checkout: &Path, recorded: &str) -> Result<Vec<String>, String> {
    let elsewhere = [
        "--not",
        "--exclude=refs/tags/*",
        "--all",
        "--reflog",
        "HEAD",
        "--remotes",
        recorded,
    ];
    let only_tagged = git(
        checkout,
        &[&["rev-list", "--tags"][..], &elsewhere[..]].concat(),
    )?;
    if only_tagged.is_empty() {
        return Ok(Vec::new());
    }
    let origin = git(checkout, &["ls-remote", "--tags", "origin"])?;
    let origin: std::collections::HashMap<&str, &str> = origin
        .lines()
        .filter_map(|line| {
            let (object, name) = line.split_once('\t')?;
            let name = name.strip_prefix("refs/tags/")?;
            (!name.ends_with("^{}")).then_some((name, object))
        })
        .collect();
    let local = git(
        checkout,
        &[
            "for-each-ref",
            "refs/tags",
            "--format=%(refname:strip=2) %(objectname)",
        ],
    )?;
    let mut unverified = Vec::new();
    for line in local.lines() {
        let (name, object) = line
            .split_once(' ')
            .ok_or_else(|| format!("unreadable tag line: {line}"))?;
        if origin.get(name) != Some(&object) {
            unverified.push(name.to_owned());
        }
    }
    if unverified.is_empty() {
        return Ok(Vec::new());
    }
    let refs: Vec<String> = unverified
        .iter()
        .map(|name| format!("refs/tags/{name}"))
        .collect();
    let mut args: Vec<&str> = vec!["rev-list"];
    args.extend(refs.iter().map(String::as_str));
    args.extend(elsewhere);
    if git(checkout, &args)?.is_empty() {
        return Ok(Vec::new());
    }
    Ok(unverified)
}

/// Every git repository under `dir`: a directory holding `HEAD` and `objects/`,
/// and the nested submodules in its own `modules/`. Canonical paths, so they
/// compare with what `rev-parse --absolute-git-dir` reports.
fn repositories_under(dir: &Path) -> Result<Vec<std::path::PathBuf>, String> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        if next.join("HEAD").is_file() && next.join("objects").is_dir() {
            found.push(next.canonicalize().map_err(|e| e.to_string())?);
            let nested = next.join("modules");
            if nested.is_dir() {
                pending.push(nested);
            }
            continue;
        }
        for entry in std::fs::read_dir(&next).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(found)
}

/// Use Git's branch operation, not raw ref deletion: a checkout can appear
/// after the earlier registration probe. Git also retains histories it cannot
/// prove merged (including squash histories without a suitable upstream).
fn retire_branch(repo: &Path, branch: &str, expected_head: &str) -> Result<(), String> {
    if git(repo, &["rev-parse", &format!("refs/heads/{branch}")])? != expected_head {
        return Err("branch advanced since recovery snapshot".into());
    }
    git(repo, &["branch", "-d", "--", branch])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture {
        _temp: tempfile::TempDir,
        repo: std::path::PathBuf,
        root: std::path::PathBuf,
        tree: std::path::PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let repo = temp.path().join("repo");
            let root = temp.path().join("managed");
            std::fs::create_dir_all(&repo).unwrap();
            std::fs::create_dir_all(&root).unwrap();
            git(&repo, &["init", "-b", "main"]).unwrap();
            git(&repo, &["config", "user.email", "fixture@example.test"]).unwrap();
            git(&repo, &["config", "user.name", "Fixture"]).unwrap();
            git(&repo, &["commit", "--allow-empty", "-m", "base"]).unwrap();
            git(&repo, &["update-ref", "refs/remotes/origin/canary", "HEAD"]).unwrap();
            let tree = root.join("aabbccdd");
            git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "aabbccdd/fix",
                    tree.to_str().unwrap(),
                ],
            )
            .unwrap();
            Self {
                _temp: temp,
                repo,
                root,
                tree,
            }
        }
    }

    /// A citizen's card clone, shaped as `airc_lib::work_worktree::ensure_card_clone` makes it: a
    /// shared clone of airc's mirror (`<airc>/mirrors/...`) under the managed root, on its card
    /// branch, pushed to the mirror it tracks.
    fn card_clone() -> (Fixture, std::path::PathBuf, std::path::PathBuf) {
        let f = Fixture::new();
        let airc = f.root.parent().unwrap().to_path_buf();
        let mirror = airc.join("mirrors").join("acme").join("widgets.git");
        std::fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        git(
            &airc,
            &[
                "clone",
                "--quiet",
                "--mirror",
                f.repo.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        )
        .unwrap();
        let clone = f.root.join("eeff0011");
        git(
            &airc,
            &[
                "clone",
                "--quiet",
                "--shared",
                mirror.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        )
        .unwrap();
        git(&clone, &["config", "user.email", "fixture@example.test"]).unwrap();
        git(&clone, &["config", "user.name", "Fixture"]).unwrap();
        git(&clone, &["checkout", "-q", "-b", "eeff0011/fix"]).unwrap();
        git(
            &clone,
            &["commit", "--allow-empty", "-q", "-m", "card work"],
        )
        .unwrap();
        git(&clone, &["push", "-q", "-u", "origin", "eeff0011/fix"]).unwrap();
        (f, clone, mirror)
    }

    // what this catches (the M5, 2026-11-27: 254 of 438 managed checkouts were card clones and
    // every one was refused as "non-managed", so they filled the disk): a terminal card clone
    // retires like a worktree, and its exact history survives as a recovery ref in the mirror its
    // objects came from.
    #[test]
    fn retires_a_pushed_card_clone_and_keeps_its_recovery_ref_in_the_mirror() {
        let (f, clone, mirror) = card_clone();
        let head = git(&clone, &["rev-parse", "HEAD"]).unwrap();
        retire(&clone, &f.root, Proof::Pushed).unwrap();
        assert!(!clone.exists());
        // The mirror's next refresh keeps it (Cormac: a plain --prune deleted every one).
        airc_lib::work_worktree::refresh_mirror(&mirror).unwrap();
        assert_eq!(
            git(
                &mirror,
                &[
                    "rev-parse",
                    &format!("refs/airc/retired/eeff0011/fix/{head}")
                ]
            )
            .unwrap(),
            head
        );
    }

    // what this catches: retiring a card clone that holds a commit pushed nowhere (her work lost
    // with the directory). An unpushed commit keeps the clone, untouched.
    #[test]
    fn keeps_a_card_clone_with_an_unpushed_commit() {
        let (f, clone, _mirror) = card_clone();
        git(
            &clone,
            &["commit", "--allow-empty", "-q", "-m", "not pushed"],
        )
        .unwrap();
        let refused = retire(&clone, &f.root, Proof::Pushed)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("unpushed"), "{refused}");
        assert!(clone.exists());
    }
    #[test]
    fn retires_branch_and_preserves_exact_recovery_commit() {
        let f = Fixture::new();
        let head = git(&f.tree, &["rev-parse", "HEAD"]).unwrap();
        retire(&f.tree, &f.root, Proof::Pushed).unwrap();
        assert!(!f.tree.exists());
        assert!(git(
            &f.repo,
            &["rev-parse", "--verify", "refs/heads/aabbccdd/fix"]
        )
        .is_err());
        assert_eq!(
            git(
                &f.repo,
                &[
                    "rev-parse",
                    &format!("refs/airc/retired/aabbccdd/fix/{head}")
                ]
            )
            .unwrap(),
            head
        );
    }
    // what this catches: the M5, 2026-12-28: 84 clean checkouts of Open cards held no commit of
    // their own and stayed for good. A checkout at its base is retired for a card nobody holds.
    #[test]
    fn an_unheld_cards_unworked_checkout_is_retired() {
        let f = Fixture::new();
        retire(&f.tree, &f.root, Proof::Unworked).unwrap();
        assert!(!f.tree.exists());
    }

    // what this catches: Codex's review of airc#1775. A later claim resumes pushed work only
    // through a pull request, so retiring an unheld card's checkout that holds a commit of its
    // own, even a pushed one, would start her again from the base. It is kept, untouched; the
    // same checkout of a finished card is retired.
    #[test]
    fn an_unheld_cards_checkout_with_a_commit_of_its_own_is_kept() {
        let f = Fixture::new();
        git(
            &f.tree,
            &["commit", "--allow-empty", "-q", "-m", "her work"],
        )
        .unwrap();
        let head = git(&f.tree, &["rev-parse", "HEAD"]).unwrap();
        // Pushed: her branch's upstream holds this commit.
        git(
            &f.repo,
            &["update-ref", "refs/remotes/origin/aabbccdd/fix", &head],
        )
        .unwrap();
        for (key, value) in [
            ("branch.aabbccdd/fix.remote", "."),
            (
                "branch.aabbccdd/fix.merge",
                "refs/remotes/origin/aabbccdd/fix",
            ),
        ] {
            git(&f.repo, &["config", key, value]).unwrap();
        }
        let kept = retire(&f.tree, &f.root, Proof::Unworked)
            .unwrap_err()
            .to_string();
        assert!(kept.contains("commits of its own"), "{kept}");
        assert!(f.tree.exists());
        assert_eq!(git(&f.tree, &["rev-parse", "HEAD"]).unwrap(), head);
        retire(&f.tree, &f.root, Proof::Pushed).unwrap();
        assert!(!f.tree.exists());
    }

    #[test]
    fn retains_squash_branch_without_upstream_and_keeps_original_history() {
        let f = Fixture::new();
        std::fs::write(f.tree.join("change"), "fix").unwrap();
        git(&f.tree, &["add", "change"]).unwrap();
        git(&f.tree, &["commit", "-m", "original fix"]).unwrap();
        let original = git(&f.tree, &["rev-parse", "HEAD"]).unwrap();
        git(&f.repo, &["merge", "--squash", "aabbccdd/fix"]).unwrap();
        git(&f.repo, &["commit", "-m", "squashed fix"]).unwrap();
        git(
            &f.repo,
            &["update-ref", "refs/remotes/origin/canary", "HEAD"],
        )
        .unwrap();
        assert_ne!(original, git(&f.repo, &["rev-parse", "HEAD"]).unwrap());
        let outcome = retire(&f.tree, &f.root, Proof::Pushed).unwrap();
        let retained = outcome.retained_branch.unwrap();
        assert!(
            retained.contains("branch aabbccdd/fix retained"),
            "{retained}"
        );
        assert!(!f.tree.exists());
        assert_eq!(
            git(&f.repo, &["rev-parse", "refs/heads/aabbccdd/fix"]).unwrap(),
            original
        );
        assert_eq!(
            git(
                &f.repo,
                &[
                    "rev-parse",
                    &format!("refs/airc/retired/aabbccdd/fix/{original}")
                ]
            )
            .unwrap(),
            original
        );
    }

    #[test]
    fn detached_checkout_is_classified_and_retained_before_mutation() {
        let f = Fixture::new();
        git(&f.tree, &["checkout", "--detach"]).unwrap();
        let head = git(&f.tree, &["rev-parse", "HEAD"]).unwrap();
        let (_, _, disposition) = crate::work_commands::classify_worktree_path(
            &f.tree,
            Some(airc_work::CheckoutUse::Finished),
        );
        assert_eq!(disposition, crate::work_commands::Disposition::SkipDetached);
        assert!(retire(&f.tree, &f.root, Proof::Pushed)
            .unwrap_err()
            .to_string()
            .contains("detached HEAD"));
        assert_eq!(git(&f.tree, &["rev-parse", "HEAD"]).unwrap(), head);
        assert!(git(&f.repo, &["for-each-ref", "refs/airc/retired"])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn preserves_branch_checked_out_after_original_worktree_removal() {
        let f = Fixture::new();
        let head = git(&f.tree, &["rev-parse", "HEAD"]).unwrap();
        git(&f.repo, &["worktree", "remove", f.tree.to_str().unwrap()]).unwrap();
        // Deterministically model another agent taking the branch between the
        // checkout removal / registration probe and the final branch operation.
        let other = f.root.join("late-checkout");
        git(
            &f.repo,
            &["worktree", "add", other.to_str().unwrap(), "aabbccdd/fix"],
        )
        .unwrap();
        assert!(retire_branch(&f.repo, "aabbccdd/fix", &head).is_err());
        assert_eq!(git(&other, &["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(
            git(&f.repo, &["rev-parse", "refs/heads/aabbccdd/fix"]).unwrap(),
            head
        );
    }

    /// A worktree with an initialized submodule pinned at the recorded commit, the
    /// shape of every continuum card checkout (core/vendor/llama.cpp).
    fn with_submodule(f: &Fixture) -> std::path::PathBuf {
        let source = f.root.parent().unwrap().join("submodule-source");
        std::fs::create_dir_all(&source).unwrap();
        git(&source, &["init"]).unwrap();
        git(
            &source,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--allow-empty",
                "-m",
                "submodule",
            ],
        )
        .unwrap();
        git(
            &f.tree,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.to_str().unwrap(),
                "child",
            ],
        )
        .unwrap();
        git(&f.tree, &["commit", "-am", "submodule"]).unwrap();
        git(
            &f.tree,
            &["update-ref", "refs/remotes/origin/canary", "HEAD"],
        )
        .unwrap();
        f.tree.join("child")
    }

    // what this catches: `git worktree remove` refusing every worktree that
    // initialized a submodule, which left each merged card's checkout behind
    // (continuum, 2026-10-22: 20b4f33b and c180de5d removed by hand).
    #[test]
    fn retires_a_clean_worktree_with_an_initialized_submodule() {
        let f = Fixture::new();
        with_submodule(&f);
        // merged, as a retired card's branch is, so the branch itself retires too
        git(&f.repo, &["merge", "--ff-only", "aabbccdd/fix"]).unwrap();
        retire(&f.tree, &f.root, Proof::Pushed).unwrap();
        assert!(!f.tree.exists());
        assert!(git(
            &f.repo,
            &["rev-parse", "--verify", "refs/heads/aabbccdd/fix"]
        )
        .is_err());
    }

    // Deinitializing one sibling clears shared submodule registration, while
    // other worktrees still contain initialized checkouts and their repositories.
    #[test]
    fn examines_present_submodules_after_shared_registration_is_cleared() {
        for case in ["clean", "linked", "index"] {
            let f = Fixture::new();
            let child = with_submodule(&f);
            let repo = git(&child, &["rev-parse", "--absolute-git-dir"]).unwrap();
            let recorded = git(&child, &["rev-parse", "HEAD"]).unwrap();
            git(&f.tree, &["config", "--remove-section", "submodule.child"]).unwrap();
            assert!(git(&f.tree, &["submodule", "status"])
                .unwrap()
                .starts_with('-'));
            match case {
                "linked" => {
                    let other = f.root.parent().unwrap().join("external-child");
                    git(
                        &child,
                        &[
                            "worktree",
                            "add",
                            "--detach",
                            other.to_str().unwrap(),
                            &recorded,
                        ],
                    )
                    .unwrap();
                }
                "index" => {
                    let blob = git(
                        &child,
                        &[
                            "hash-object",
                            "-w",
                            f.repo.join(".git/config").to_str().unwrap(),
                        ],
                    )
                    .unwrap();
                    git(
                        &child,
                        &[
                            "update-index",
                            "--add",
                            "--cacheinfo",
                            "100644",
                            &blob,
                            "staged-only",
                        ],
                    )
                    .unwrap();
                }
                _ => {}
            }
            git(&f.repo, &["merge", "--ff-only", "aabbccdd/fix"]).unwrap();
            let result = retire(&f.tree, &f.root, Proof::Pushed);
            if case == "clean" {
                result.unwrap();
                assert!(!f.tree.exists());
            } else {
                assert!(result.is_err(), "{case}");
                assert!(Path::new(&repo).join("HEAD").exists());
                assert!(child.join(".git").exists());
                if case == "linked" {
                    assert!(f
                        .root
                        .parent()
                        .unwrap()
                        .join("external-child/.git")
                        .exists());
                }
            }
        }
    }
    // what this catches: releasing a submodule repository that holds the only
    // copy of a commit. The commit sits on the submodule's branch while its
    // checkout is back at the recorded commit, so the superproject reads clean
    // and only the release check can see it; the worktree, its submodule and
    // the branch are all kept.
    #[test]
    fn preserves_a_submodule_holding_a_commit_found_nowhere_else() {
        let f = Fixture::new();
        let child = with_submodule(&f);
        let recorded = git(&f.tree, &["rev-parse", "HEAD:child"]).unwrap();
        git(
            &child,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--allow-empty",
                "-m",
                "only here",
            ],
        )
        .unwrap();
        git(&child, &["checkout", "--quiet", "--detach", &recorded]).unwrap();
        assert!(git(&f.tree, &["status", "--porcelain"]).unwrap().is_empty());
        let error = retire(&f.tree, &f.root, Proof::Pushed)
            .unwrap_err()
            .to_string();
        assert!(error.contains("found nowhere else"), "{error}");
        assert!(child.join(".git").exists());
        assert!(git(
            &f.repo,
            &["rev-parse", "--verify", "refs/heads/aabbccdd/fix"]
        )
        .is_ok());
    }

    // what this catches (Codex on #1602): a scan of initialized submodules only,
    // then deleting every repository under modules/. A submodule deinitialized
    // after a commit landed only on its branch keeps its repository on disk but
    // is skipped by any initialized-only scan; it must keep the worktree.
    #[test]
    fn preserves_a_deinitialized_submodule_repository_it_could_not_examine() {
        let f = Fixture::new();
        let child = with_submodule(&f);
        let recorded = git(&f.tree, &["rev-parse", "HEAD:child"]).unwrap();
        git(
            &child,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--allow-empty",
                "-m",
                "only here",
            ],
        )
        .unwrap();
        git(&child, &["checkout", "--quiet", "--detach", &recorded]).unwrap();
        let repo = git(&child, &["rev-parse", "--absolute-git-dir"]).unwrap();
        git(&f.tree, &["submodule", "deinit", "child"]).unwrap();
        let error = retire(&f.tree, &f.root, Proof::Pushed)
            .unwrap_err()
            .to_string();
        assert!(error.contains("unexamined"), "{error}");
        assert!(
            Path::new(&repo).join("HEAD").is_file(),
            "the repository is kept"
        );
        assert!(git(
            &f.repo,
            &["rev-parse", "--verify", "refs/heads/aabbccdd/fix"]
        )
        .is_ok());
    }

    // what this catches (card fb048121): a submodule's fetched upstream tags read as work
    // found nowhere else. llama.cpp's 6,282 tags reach commits no remote branch does, so
    // every continuum worktree was refused. A tag fetched from the submodule's origin is the
    // origin's, not this checkout's: a clean worktree holding one retires.
    #[test]
    fn retires_a_submodule_holding_only_a_fetched_upstream_tag() {
        let f = Fixture::new();
        let child = with_submodule(&f);
        let source = f.root.parent().unwrap().join("submodule-source");
        let head = git(&source, &["symbolic-ref", "--short", "HEAD"]).unwrap();
        git(&source, &["checkout", "--quiet", "-b", "side"]).unwrap();
        git(
            &source,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--allow-empty",
                "-m",
                "tagged only",
            ],
        )
        .unwrap();
        git(&source, &["tag", "upstream-tag"]).unwrap();
        git(&source, &["checkout", "--quiet", &head]).unwrap();
        git(&source, &["branch", "--quiet", "-D", "side"]).unwrap();
        git(
            &child,
            &["fetch", "--quiet", "origin", "tag", "upstream-tag"],
        )
        .unwrap();
        git(&f.repo, &["merge", "--ff-only", "aabbccdd/fix"]).unwrap();
        retire(&f.tree, &f.root, Proof::Pushed).unwrap();
        assert!(!f.tree.exists());
    }

    // what this catches (Codex on #1606): narrowing `--all` to `--branches` to leave tags
    // out also left out custom refs (refs/keep/*, notes) that `--all` protected. A commit
    // only such a ref reaches, with its reflogs expired, keeps the worktree.
    #[test]
    fn preserves_a_submodule_commit_only_a_custom_ref_reaches() {
        let f = Fixture::new();
        let child = with_submodule(&f);
        let recorded = git(&f.tree, &["rev-parse", "HEAD:child"]).unwrap();
        git(&child, &["checkout", "--quiet", "--detach", &recorded]).unwrap();
        git(
            &child,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--allow-empty",
                "-m",
                "kept by a custom ref",
            ],
        )
        .unwrap();
        git(&child, &["update-ref", "refs/keep/work", "HEAD"]).unwrap();
        git(&child, &["checkout", "--quiet", "--detach", &recorded]).unwrap();
        git(&child, &["reflog", "expire", "--expire=now", "--all"]).unwrap();
        git(&f.repo, &["merge", "--ff-only", "aabbccdd/fix"]).unwrap();
        let error = retire(&f.tree, &f.root, Proof::Pushed)
            .unwrap_err()
            .to_string();
        assert!(error.contains("found nowhere else"), "{error}");
        assert!(child.join(".git").exists());
    }

    // what this catches (Codex on #1606): ignoring every tag would delete history a tag
    // alone keeps. A tag made in the submodule on a commit made there, once its reflog has
    // expired, and a tag that took the upstream's name but points elsewhere, are both work:
    // the origin does not hold that tag at that object, so the worktree is kept.
    #[test]
    fn preserves_a_submodule_tag_its_origin_does_not_hold() {
        for case in ["local-only", "divergent"] {
            let f = Fixture::new();
            let child = with_submodule(&f);
            let recorded = git(&f.tree, &["rev-parse", "HEAD:child"]).unwrap();
            let source = f.root.parent().unwrap().join("submodule-source");
            git(&source, &["tag", "upstream-tag"]).unwrap();
            git(
                &child,
                &["fetch", "--quiet", "origin", "tag", "upstream-tag"],
            )
            .unwrap();
            git(&child, &["checkout", "--quiet", "--detach", &recorded]).unwrap();
            git(
                &child,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.test",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "only here",
                ],
            )
            .unwrap();
            match case {
                "local-only" => git(&child, &["tag", "mine"]).unwrap(),
                "divergent" => git(&child, &["tag", "-f", "upstream-tag"]).unwrap(),
                _ => unreachable!(),
            };
            git(&child, &["checkout", "--quiet", "--detach", &recorded]).unwrap();
            git(&child, &["reflog", "expire", "--expire=now", "--all"]).unwrap();
            git(&f.repo, &["merge", "--ff-only", "aabbccdd/fix"]).unwrap();
            let error = retire(&f.tree, &f.root, Proof::Pushed)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("tags its origin does not hold"),
                "{case}: {error}"
            );
            assert!(child.join(".git").exists(), "{case}");
        }
    }

    // what this catches (Codex on #1602): a commit made on a detached HEAD and left behind
    // when the checkout returned to the recorded commit. No ref names it, so `--all` alone
    // misses it; only the reflog still reaches it, and that keeps the repository.
    #[test]
    fn preserves_a_submodule_commit_only_its_reflog_reaches() {
        let f = Fixture::new();
        let child = with_submodule(&f);
        let recorded = git(&f.tree, &["rev-parse", "HEAD:child"]).unwrap();
        git(&child, &["checkout", "--quiet", "--detach", &recorded]).unwrap();
        git(
            &child,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--allow-empty",
                "-m",
                "detached only",
            ],
        )
        .unwrap();
        git(&child, &["checkout", "--quiet", "--detach", &recorded]).unwrap();
        assert!(git(&f.tree, &["status", "--porcelain"]).unwrap().is_empty());
        let error = retire(&f.tree, &f.root, Proof::Pushed)
            .unwrap_err()
            .to_string();
        assert!(error.contains("found nowhere else"), "{error}");
        assert!(child.join(".git").exists());
    }

    // what this catches (Codex on #1602): the superproject's ignored-files check
    // does not recurse, so an ignored artifact inside a submodule checkout would
    // be deleted with the worktree.
    #[test]
    fn preserves_an_ignored_artifact_inside_a_submodule() {
        let f = Fixture::new();
        let child = with_submodule(&f);
        let exclude = git(&child, &["rev-parse", "--git-path", "info/exclude"]).unwrap();
        let exclude = child.join(exclude);
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&exclude, "artifact\n").unwrap();
        std::fs::write(child.join("artifact"), "valuable").unwrap();
        let error = retire(&f.tree, &f.root, Proof::Pushed)
            .unwrap_err()
            .to_string();
        assert!(error.contains("ignored files"), "{error}");
        assert!(child.join("artifact").is_file());
    }

    // what this catches (the M5 2026-12-06): the card's own airc scope, which airc
    // writes whenever an agent works the card, read as an ignored artifact, so 97 of
    // 114 Merged or Closed checkouts were retained. Its scope goes with it; any other
    // ignored file beside it still keeps the checkout.
    #[test]
    fn retains_a_checkout_for_another_ignored_file_or_a_scope_that_holds_events() {
        let f = Fixture::new();
        let exclude = f
            .tree
            .join(git(&f.tree, &["rev-parse", "--git-path", "info/exclude"]).unwrap());
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&exclude, ".airc/\nartifact\n").unwrap();
        std::fs::create_dir_all(f.tree.join(".airc")).unwrap();
        let store = f.tree.join(".airc/events.sqlite");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let opened = runtime
            .block_on(airc_store::SqliteEventStore::open_path(&store))
            .unwrap();
        std::fs::write(f.tree.join(".airc/identity.key"), "key").unwrap();
        std::fs::write(f.tree.join("artifact"), "valuable").unwrap();
        let error = retire(&f.tree, &f.root, Proof::Pushed)
            .unwrap_err()
            .to_string();
        assert!(error.contains("ignored files"), "{error}");
        std::fs::remove_file(f.tree.join("artifact")).unwrap();
        // what this catches (Cormac, #1721): a scope's store is the only copy of what was
        // published from the checkout while no peer was reachable; a finished card does not
        // prove a peer pulled it, so a scope holding an event keeps its checkout.
        use airc_store::EventStore as _;
        runtime
            .block_on(opened.append(airc_core::TranscriptEvent {
                event_id: airc_core::EventId::new(),
                room_id: airc_core::RoomId::new(),
                peer_id: airc_core::PeerId::new(),
                client_id: airc_core::ClientId::new(),
                kind: airc_core::TranscriptKind::Message,
                occurred_at_ms: 1,
                lamport: 1,
                target: airc_core::MentionTarget::All,
                headers: airc_core::Headers::new(),
                body: Some(airc_core::Body::text("unpulled")),
                attachment: None,
                receipt: None,
                metadata: serde_json::Value::Null,
            }))
            .unwrap();
        drop(opened);
        drop(runtime);
        let error = retire(&f.tree, &f.root, Proof::Pushed)
            .unwrap_err()
            .to_string();
        assert!(error.contains("holds events"), "{error}");
        assert!(store.exists());
    }

    #[test]
    fn retires_a_checkout_whose_scope_authored_nothing() {
        let f = Fixture::new();
        let exclude = f
            .tree
            .join(git(&f.tree, &["rev-parse", "--git-path", "info/exclude"]).unwrap());
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&exclude, ".airc/\n").unwrap();
        std::fs::create_dir_all(f.tree.join(".airc")).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        drop(
            runtime
                .block_on(airc_store::SqliteEventStore::open_path(
                    &f.tree.join(".airc/events.sqlite"),
                ))
                .unwrap(),
        );
        drop(runtime);
        std::fs::write(f.tree.join(".airc/identity.key"), "key").unwrap();
        retire(&f.tree, &f.root, Proof::Pushed).unwrap();
        assert!(!f.tree.exists());
    }

    #[test]
    fn preserves_branch_shared_by_another_worktree() {
        let f = Fixture::new();
        let other = f.root.join("other");
        git(
            &f.repo,
            &[
                "worktree",
                "add",
                "--force",
                other.to_str().unwrap(),
                "aabbccdd/fix",
            ],
        )
        .unwrap();
        assert!(retire(&f.tree, &f.root, Proof::Pushed).is_err());
        assert!(f.tree.exists());
        assert!(other.exists());
    }

    #[test]
    fn preserves_dirty_unpushed_locked_and_primary_checkouts() {
        for case in ["dirty", "unpushed", "locked", "ignored"] {
            let f = Fixture::new();
            match case {
                "dirty" => std::fs::write(f.tree.join("work"), "valuable").unwrap(),
                "unpushed" => {
                    git(&f.tree, &["commit", "--allow-empty", "-m", "local"]).unwrap();
                }
                "locked" => {
                    git(&f.repo, &["worktree", "lock", f.tree.to_str().unwrap()]).unwrap();
                }
                "ignored" => {
                    std::fs::write(f.repo.join(".git/info/exclude"), "artifact\n").unwrap();
                    std::fs::write(f.tree.join("artifact"), "valuable").unwrap();
                }
                _ => unreachable!(),
            }
            assert!(retire(&f.tree, &f.root, Proof::Pushed).is_err(), "{case}");
            assert!(f.tree.exists());
            assert!(git(
                &f.repo,
                &["rev-parse", "--verify", "refs/heads/aabbccdd/fix"]
            )
            .is_ok());
        }
        let f = Fixture::new();
        assert!(retire(&f.repo, f.repo.parent().unwrap(), Proof::Pushed).is_err());
    }

    // what this catches (b8945f5c): a checkout kept on purpose failing the whole pass, or a broken one passing as kept.
    #[test]
    fn a_checkout_kept_on_purpose_is_not_a_failure_and_a_broken_one_is() {
        let f = Fixture::new();
        std::fs::write(f.repo.join(".git/info/exclude"), "*.log\n").unwrap();
        std::fs::write(f.tree.join("mine.log"), "hers").unwrap();
        assert!(matches!(
            retire(&f.tree, &f.root, Proof::Pushed),
            Err(NotRetired::Kept {
                why: "ignored files",
                ..
            })
        ));
        std::fs::write(f.tree.join(".git"), "gitdir: /nowhere").unwrap();
        assert!(matches!(
            retire(&f.tree, &f.root, Proof::Pushed),
            Err(NotRetired::Failed(_))
        ));
        assert!(f.tree.join("mine.log").exists());
    }
}
