//! Which commit of its channel an unpinned update installs: the newest one whose release is published.
//!
//! The channel's tip is published only when its release run ends, minutes after the merge. An update that asked for the
//! tip failed for that whole time, and for as long as merges kept landing (a node sat four commits behind for hours on
//! 2026-12-29). A release is created with every platform's build attached and its tag names the commit, so the remote's
//! release tags are the list of what can be installed.
use std::collections::HashSet;
use std::path::Path;

type Error = Box<dyn std::error::Error>;

/// The commit an unpinned update installs, and how many commits the channel's tip is ahead of it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Selected {
    pub(crate) commit: String,
    pub(crate) behind_tip: usize,
}

/// The newest published commit on `channel_ref`'s first-parent history. A channel with nothing published is refused by
/// name: there is no build to install, and the tip is never taken on faith.
pub(crate) fn select(source: &Path, channel_ref: &str) -> Result<Selected, Error> {
    let listed = git(
        source,
        &[
            "ls-remote",
            "--tags",
            "origin",
            "refs/tags/canary-*",
            "refs/tags/v*",
        ],
    )?;
    let history = git(source, &["rev-list", "--first-parent", channel_ref])?;
    let chain: Vec<&str> = history.lines().collect();
    newest_published(&chain, &published_commits(&listed)).ok_or_else(|| {
        format!("no commit of {channel_ref} has a published release; nothing can be installed")
            .into()
    })
}

/// PURE: the commits the remote's release tags point at. An annotated tag lists its commit on a second, peeled line.
fn published_commits(ls_remote: &str) -> HashSet<&str> {
    ls_remote
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(object, _tag)| object)
        .collect()
}

/// PURE: the first commit of `chain` (tip first) that is published.
fn newest_published(chain: &[&str], published: &HashSet<&str>) -> Option<Selected> {
    chain
        .iter()
        .position(|commit| published.contains(commit))
        .map(|behind_tip| Selected {
            commit: chain[behind_tip].to_owned(),
            behind_tip,
        })
}

fn git(source: &Path, args: &[&str]) -> Result<String, Error> {
    let output = airc_core::process::background("git")
        .arg("-C")
        .arg(source)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or("?"), // unwrap_or: only names the verb in the message
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIP: &str = "3333333333333333333333333333333333333333";
    const MIDDLE: &str = "2222222222222222222222222222222222222222";
    const OLDEST: &str = "1111111111111111111111111111111111111111";

    // what this catches (the M5, 2026-12-29): an update that asked for the channel's tip while its release was still
    // building failed, four times in 80 minutes, though an older commit's build was published each time.
    #[test]
    fn the_newest_published_commit_is_installed_when_the_tip_is_still_building() {
        let chain = [TIP, MIDDLE, OLDEST];
        let listed =
            format!("{OLDEST}\trefs/tags/canary-{OLDEST}\n{MIDDLE}\trefs/tags/canary-{MIDDLE}\n");
        assert_eq!(
            newest_published(&chain, &published_commits(&listed)),
            Some(Selected {
                commit: MIDDLE.to_owned(),
                behind_tip: 1
            })
        );
    }

    // what this catches: a published tip passed over, an annotated tag read by its tag object and so never matched, and
    // a channel with no release answered with its tip anyway.
    #[test]
    fn a_published_tip_wins_an_annotated_tag_is_read_peeled_and_nothing_published_selects_nothing()
    {
        let chain = [TIP, MIDDLE, OLDEST];
        let annotated = format!(
            "4444444444444444444444444444444444444444\trefs/tags/v1.2.0\n{TIP}\trefs/tags/v1.2.0^{{}}\n{OLDEST}\trefs/tags/canary-{OLDEST}\n"
        );
        assert_eq!(
            newest_published(&chain, &published_commits(&annotated)),
            Some(Selected {
                commit: TIP.to_owned(),
                behind_tip: 0
            })
        );
        assert_eq!(newest_published(&chain, &published_commits("")), None);
        let elsewhere = "5555555555555555555555555555555555555555\trefs/tags/canary-5555555555555555555555555555555555555555\n";
        assert_eq!(
            newest_published(&chain, &published_commits(elsewhere)),
            None
        );
    }
}
