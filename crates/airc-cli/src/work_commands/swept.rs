//! What one cleanup pass did, in one line a caller can read: the node that asked for room keeps only the last lines.
use super::{Disposition, WorktreeClassification};
use std::collections::BTreeMap;

/// Every checkout the pass met is counted once: removed, kept for a reason, unjudged, or failed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Swept {
    pub(super) removed: usize,
    /// Of those removed, how many left their branch behind because Git would not delete it.
    pub(super) branches_kept: usize,
    pub(super) kept: BTreeMap<&'static str, usize>,
    /// Git could not say what is in it. Said apart from what is kept on purpose, and no failure of the pass: one
    /// broken directory would fail every pass after it for good.
    pub(super) unjudged: usize,
    /// It should have gone and could not be removed or proven.
    pub(super) failed: usize,
}

impl Swept {
    /// The pass as the scan judged it, before anything is removed.
    pub(super) fn judged(scanned: &[WorktreeClassification]) -> Self {
        let mut swept = Self::default();
        for checkout in scanned {
            let why = match checkout.disposition {
                Disposition::Removable => continue,
                Disposition::SkipNotGit => {
                    swept.unjudged += 1;
                    continue;
                }
                Disposition::KeepActive => "active card",
                Disposition::SkipDirty => "local work",
                Disposition::SkipDetached => "detached",
                Disposition::SkipOwnCommits => "own commits",
                Disposition::RemovableUnheld => "unheld, not asked for",
                Disposition::SkipUnknownCard => "unknown card",
                Disposition::SkipAmbiguousCard => "ambiguous card",
            };
            *swept.kept.entry(why).or_default() += 1;
        }
        swept
    }
}

impl std::fmt::Display for Swept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "swept: removed {}, failed {}, unjudged {}, branches kept {}, checkouts kept {}",
            self.removed,
            self.failed,
            self.unjudged,
            self.branches_kept,
            self.kept.values().sum::<usize>()
        )?;
        for (at, (why, count)) in self.kept.iter().enumerate() {
            write!(f, "{}{why} {count}", if at == 0 { " (" } else { ", " })?;
        }
        f.write_str(if self.kept.is_empty() { "" } else { ")" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanned(disposition: Disposition) -> WorktreeClassification {
        WorktreeClassification {
            short: "aabbccdd".into(),
            card_id: None,
            path: "aabbccdd".into(),
            card_state: None,
            pr_number: None,
            repo: None,
            dirty_status: super::super::DirtyStatus::Clean,
            disposition,
        }
    }

    // what this catches (b8945f5c; the M5, 2026-12-28: four drains recorded as failed and no reason kept): a checkout
    // kept on purpose counted with one that failed, a checkout counted nowhere, or a reason lost from the one line.
    #[test]
    fn every_checkout_is_counted_once_and_every_reason_is_in_the_line() {
        use Disposition::*;
        let all = [
            Removable,
            KeepActive,
            KeepActive,
            SkipDirty,
            SkipNotGit,
            SkipDetached,
            SkipOwnCommits,
            RemovableUnheld,
            SkipUnknownCard,
            SkipAmbiguousCard,
        ];
        let mut swept = Swept::judged(&all.map(scanned));
        assert_eq!(
            swept.kept.values().sum::<usize>() + swept.unjudged,
            all.len() - 1,
            "all but the removable one"
        );
        swept.removed = 1;
        *swept.kept.entry("ignored files").or_default() += 1;
        assert_eq!(
            swept.to_string(),
            "swept: removed 1, failed 0, unjudged 1, branches kept 0, checkouts kept 9 (active card 2, ambiguous card 1, \
             detached 1, ignored files 1, local work 1, own commits 1, unheld, not asked for 1, unknown card 1)"
        );
        assert_eq!(
            Swept::default().to_string(),
            "swept: removed 0, failed 0, unjudged 0, branches kept 0, checkouts kept 0"
        );
    }
}
