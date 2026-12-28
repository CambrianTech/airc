//! A card's checkout starts at the work already pushed for it (card b27687f9). A claim used to start every
//! checkout over from the integration base, so a card taken up again, here or on another node, hid its own pushed work.
use std::path::Path;

use airc_work::model::PullRequestRef;

use super::{complete_card_history, git_in, resolve_commit, short_id, WorktreeSpec};

/// What a new card checkout starts from.
#[derive(Debug, Clone, Copy)]
pub enum Start<'a> {
    /// This branch or commit, as the source clone has it.
    At(&'a str),
    /// The repository's integration branch: the configured one, else origin's symbolic default.
    Base,
    /// What origin already holds for the card: its own branches and its linked PR's head. The base when it holds none.
    PushedWork {
        pull_request: Option<&'a PullRequestRef>,
    },
}

/// Pushed work a checkout takes up again.
#[derive(Debug)]
pub(super) struct Resumed {
    /// The branch to check out. Origin's own name for it, or the card's branch when origin has only a PR's head.
    pub(super) branch: String,
    /// The ref on origin that holds `head`.
    pub(super) from: String,
    pub(super) head: String,
    /// Where the work left the integration base.
    pub(super) anchor: String,
}

/// One head origin advertised for the card.
struct Pushed {
    from: String,
    branch: String,
    head: String,
}

/// The card's pushed work that `base` does not hold yet, read from origin alone: a local ref may be stale. Nothing is
/// chosen between heads that disagree, and a remote that cannot be read is an error, never "nothing was pushed".
pub(super) fn pushed_work(
    spec: &WorktreeSpec<'_>,
    pull_request: Option<&PullRequestRef>,
    base: &str,
) -> Result<Option<Resumed>, String> {
    let asked = Asked::of(spec, pull_request.filter(|pr| pr.repo == *spec.repo));
    let seen = asked.refs()?;
    latest(&asked, seen, base)
}

/// The one of the heads in `seen` that holds all the others `base` lacks.
fn latest(asked: &Asked<'_>, seen: Vec<Ref>, base: &str) -> Result<Option<Resumed>, String> {
    let repo = asked.spec.clone_path;
    let advertised = asked.heads(&seen)?;
    if advertised.is_empty() {
        return Ok(None);
    }
    let mut fetch = vec!["fetch", "--quiet", "--no-tags", "origin"];
    fetch.extend(advertised.iter().map(|pushed| pushed.from.as_str()));
    git_in(repo, &fetch)?;
    // Everything asked is asked again, not only what was chosen: a head set aside as another's equal may have moved since,
    // and one may have appeared. Having the object proves nothing: an old head this clone already had would pass.
    let now = asked.refs()?;
    if now != seen {
        let moved = seen.iter().find(|was| !now.contains(was));
        return Err(match moved {
            Some(was) => format!(
                "{} moved from {} while it was read; claim again",
                was.name, was.at
            ),
            None => "a head appeared on origin while its work was read; claim again".to_owned(),
        });
    }
    // In a shallow clone "not contained" can mean only that the history is missing.
    complete_card_history(repo)?;
    let mut ahead = Vec::new();
    for pushed in advertised {
        resolve_commit(repo, &pushed.head)?;
        if !contains(repo, base, &pushed.head)? {
            ahead.push(pushed);
        }
    }
    let mut latest = None;
    for (at, pushed) in ahead.iter().enumerate() {
        let mut holds_all = true;
        for other in &ahead {
            holds_all &= contains(repo, &pushed.head, &other.head)?;
        }
        if holds_all {
            latest = Some(at);
            break;
        }
    }
    let Some(latest) = latest else {
        if ahead.is_empty() {
            return Ok(None);
        }
        let heads: Vec<String> = ahead
            .iter()
            .map(|pushed| format!("{} at {}", pushed.from, pushed.head))
            .collect();
        return Err(format!(
            "the card's pushed work disagrees with itself, so none of it was chosen: {}",
            heads.join(", ")
        ));
    };
    let Pushed { from, branch, head } = ahead.swap_remove(latest);
    let anchors = git_in(repo, &["merge-base", "--all", base, &head])
        .map_err(|error| format!("{from} shares no history with the base {base}: {error}"))?;
    let mut anchors = anchors.lines();
    match (anchors.next(), anchors.next()) {
        (Some(anchor), None) => Ok(Some(Resumed {
            anchor: anchor.to_owned(),
            from,
            branch,
            head,
        })),
        _ => Err(format!(
            "{from} left the base {base} at more than one place, so its work has no single start"
        )),
    }
}

/// One ref as origin says it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ref {
    name: String,
    at: String,
}

/// What origin is asked of one card: every branch of its own, and its linked PR's head and branch.
struct Asked<'a> {
    spec: &'a WorktreeSpec<'a>,
    /// The start of its branches' names. By id, not by title: retitling a card changes the rest.
    own: String,
    /// Its PR's head, and the branch the PR says it is from.
    linked: Option<(String, String)>,
}

impl<'a> Asked<'a> {
    fn of(spec: &'a WorktreeSpec<'a>, pull_request: Option<&PullRequestRef>) -> Self {
        Self {
            spec,
            own: format!("refs/heads/{}/", short_id(spec.card_id)),
            linked: pull_request.map(|pr| {
                (
                    format!("refs/pull/{}/head", pr.number),
                    format!("refs/heads/{}", pr.head),
                )
            }),
        }
    }

    /// What origin holds of it now, in one answer.
    fn refs(&self) -> Result<Vec<Ref>, String> {
        let own = format!("{}*", self.own);
        let mut ask = vec!["ls-remote", "origin", own.as_str()];
        if let Some((pull, branch)) = &self.linked {
            ask.extend([pull.as_str(), branch.as_str()]);
        }
        let is_asked = |name: &str| {
            name.starts_with(&self.own)
                || self
                    .linked
                    .as_ref()
                    .is_some_and(|(pull, branch)| name == pull || name == branch)
        };
        Ok(git_in(self.spec.clone_path, &ask)?
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(_, name)| is_asked(name))
            .map(|(at, name)| Ref {
                name: name.to_owned(),
                at: at.to_owned(),
            })
            .collect())
    }

    /// Every head in `refs` that is the card's work, its own branches first.
    fn heads(&self, refs: &[Ref]) -> Result<Vec<Pushed>, String> {
        let mut found: Vec<Pushed> = refs
            .iter()
            .filter(|found| found.name.starts_with(&self.own))
            .map(|found| Pushed {
                from: found.name.clone(),
                branch: found.name.trim_start_matches("refs/heads/").to_owned(),
                head: found.at.clone(),
            })
            .collect();
        if let Some((pull, branch)) = &self.linked {
            let at = |wanted: &str| {
                refs.iter()
                    .find(|found| found.name == wanted)
                    .map(|found| found.at.as_str())
            };
            let head = at(pull).ok_or_else(|| format!("origin advertises no {pull}"))?;
            // A fork's PR, or a deleted branch, leaves no branch here to continue. A branch of that name with another
            // head is someone else's, so the card's own branch takes the PR's head.
            let from_branch = at(branch) == Some(head);
            // Only the same commit is the same work. One name at two heads is both, for containment to settle or refuse.
            if !found.iter().any(|pushed| pushed.head == head) {
                found.push(Pushed {
                    branch: match from_branch {
                        true => branch.trim_start_matches("refs/heads/").to_owned(),
                        false => self.spec.branch.to_owned(),
                    },
                    from: if from_branch {
                        branch.clone()
                    } else {
                        pull.clone()
                    },
                    head: head.to_owned(),
                });
            }
        }
        Ok(found)
    }
}

/// Whether everything `head` reaches is reached by `whole`.
fn contains(repo: &Path, whole: &str, head: &str) -> Result<bool, String> {
    git_in(repo, &["rev-list", "--max-count=1", head, "--not", whole]).map(|rest| rest.is_empty())
}

impl Resumed {
    /// How `git worktree add` makes the branch in `repo`: anew, or moved up to the pushed head when all that a local
    /// one of the name holds is in it. Local commits origin never had are never moved off their branch.
    pub(super) fn branch_flag(&self, repo: &Path) -> Result<&'static str, String> {
        let name = format!("refs/heads/{}", self.branch);
        let local = git_in(repo, &["for-each-ref", "--format=%(objectname)", &name])?;
        if local.is_empty() {
            return Ok("-b");
        }
        if contains(repo, &self.head, &local)? {
            return Ok("-B");
        }
        Err(format!(
            "the local branch {} at {local} holds commits that {} does not; push or rename it first",
            self.branch, self.from
        ))
    }

    /// Tell the checkout what origin holds of its branch, so its next push is measured from there.
    pub(super) fn track(&self, checkout: &Path) -> Result<(), String> {
        let Some(branch) = self.from.strip_prefix("refs/heads/") else {
            return Ok(()); // a PR's head without a branch here has nothing to track
        };
        let tracking = format!("refs/remotes/origin/{branch}");
        git_in(checkout, &["update-ref", &tracking, &self.head]).map(|_| ())
    }
}

#[cfg(test)]
mod tests;
