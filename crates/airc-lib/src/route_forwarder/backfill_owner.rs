//! The one backfill pass owner per peer: a task that runs passes while they
//! are requested, and waits suspended while nothing can carry one.

use std::sync::Arc;

use airc_core::PeerId;
use airc_diagnostics::{DiagnosticCode, DiagnosticComponent, DiagnosticEvent};

use super::{emit, resolve_link, ForwarderInner};
use crate::Airc;

/// A suspended pass waits here for what can carry it: a requested pass (a
/// transport session came up) or this peer being heard from. It is
/// this peer's one pass owner waiting, never a second task, and it holds no
/// reference to the forwarder: the request signal's sender lives in the
/// forwarder's map, so dropping the forwarder closes it and ends the wait.
/// `Some(requests)` to run again; `None` when the forwarder or identity is gone.
async fn backfill_resumes(
    peer: PeerId,
    requests: &mut tokio::sync::watch::Receiver<u64>,
    seen: u64,
    link: Option<(&Airc, &mut tokio::sync::watch::Receiver<u64>)>,
    silent_since: Option<u64>,
) -> Option<u64> {
    let Some((link, heard)) = link else {
        // No handle reaches the peer: only a requested pass can find one.
        loop {
            let requested = *requests.borrow_and_update();
            if requested != seen {
                return Some(requested);
            }
            requests.changed().await.ok()?;
        }
    };
    loop {
        let requested = *requests.borrow_and_update();
        if requested != seen {
            return Some(requested);
        }
        // After a silent peer the installed route and session are what failed:
        // they count again only once THIS peer has been heard from since. The
        // watch is this peer's own; no other peer's traffic changes it.
        let heard_now = *heard.borrow_and_update();
        if silent_since.is_none_or(|before| heard_now > before)
            && link.has_addressed_session(peer)
            && link.peer_route(peer).await.is_some()
        {
            return Some(seen);
        }
        tokio::select! {
            changed = requests.changed() => changed.ok()?,
            changed = heard.changed() => changed.ok()?,
        }
    }
}

impl super::RoutedForwarder {
    /// Ask that this node's record of `peer`'s history of `channel` be walked
    /// again down to `since_ms` (`None`: with no floor). The request goes to
    /// the peer's one pass owner; nothing is fetched here. Asking again is
    /// safe: it answers `Reopened` once the owner has stored it.
    pub async fn reopen_backfill(
        &self,
        peer: PeerId,
        channel: airc_core::RoomId,
        since_ms: Option<u64>,
    ) -> Result<crate::backfill::BackfillReopen, crate::AircError> {
        use crate::backfill::BackfillReopen;
        let routed = resolve_link(&self.inner, peer).await.map(|(link, _)| link);
        let reader = match &routed {
            Some(link) => Some(link.clone()), // a handle, not the link's state
            None => self.inner.links.read().await.first().cloned(),
        };
        let Some(reader) = reader else {
            return Ok(BackfillReopen::NoHistory);
        };
        use crate::backfill::ReopenStanding;
        let history = match reader
            .backfill_reopen_standing(peer, channel, since_ms)
            .await?
        {
            ReopenStanding::Settled(standing) => return Ok(standing),
            ReopenStanding::Unapplied { history } => history,
            ReopenStanding::RepairVoid {
                history,
                unapplied,
                holes,
            } => {
                // Said once, and this request is not applied with it: the
                // caller decides again, knowing the history is another one.
                if self.inner.reopens.tell_replaced(peer, channel, history) {
                    return Ok(BackfillReopen::HistoryReplaced);
                }
                if !unapplied {
                    return Ok(BackfillReopen::Reopened { holes });
                }
                history
            }
        };
        self.inner
            .reopens
            .ask(peer, channel, crate::backfill::Asked { since_ms, history });
        request_backfill(&self.inner, peer);
        Ok(BackfillReopen::Queued {
            link: routed.is_some(),
        })
    }
}

pub(super) fn request_backfill(inner: &Arc<ForwarderInner>, peer: PeerId) {
    let mut requests = {
        let mut active = inner.backfills.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(requested) = active.get(&peer) {
            requested.send_modify(|count| *count += 1);
            return;
        }
        let (requested, requests) = tokio::sync::watch::channel(0u64);
        active.insert(peer, requested);
        requests
    };
    let weak = Arc::downgrade(inner);
    tokio::spawn(async move {
        let mut seen = 0u64;
        loop {
            let Some(inner) = weak.upgrade() else { return };
            let link = resolve_link(&inner, peer).await.map(|(link, _)| link);
            let reply_within = inner.config.backfill_reply_within;
            let reopens = Arc::clone(&inner.reopens);
            drop(inner);
            // Watched before the pass checks for a session, so whatever is heard
            // from the peer during the pass is seen by the wait below.
            let mut heard = link.as_ref().map(|link| link.addressed_heard(peer));
            let end = match (&link, &heard) {
                (Some(link), Some(heard)) => {
                    link.backfill_all_from_peer(peer, reply_within, heard, &reopens)
                        .await
                }
                _ => crate::backfill::PassEnd::Suspended,
            };
            if end != crate::backfill::PassEnd::Walked {
                if let Some(inner) = weak.upgrade() {
                    emit(
                        &inner,
                        DiagnosticEvent::new(
                            airc_diagnostics::DiagnosticSeverity::Debug,
                            DiagnosticComponent::Daemon,
                            DiagnosticCode::RoutedBackfillSuspended,
                            "recovery owner waits for a session that can carry its pass",
                        )
                        .with_field("peer", peer),
                    );
                }
                let silent_since = match end {
                    crate::backfill::PassEnd::Silent { heard_before } => Some(heard_before),
                    crate::backfill::PassEnd::Suspended | crate::backfill::PassEnd::Walked => None,
                };
                match backfill_resumes(
                    peer,
                    &mut requests,
                    seen,
                    link.as_ref().zip(heard.as_mut()),
                    silent_since,
                )
                .await
                {
                    Some(requested) => {
                        seen = requested;
                        continue;
                    }
                    None => return,
                }
            }
            let Some(inner) = weak.upgrade() else { return };
            let mut active = inner.backfills.lock().unwrap_or_else(|e| e.into_inner());
            let requested = *requests.borrow_and_update();
            if requested != seen {
                seen = requested;
                continue;
            }
            active.remove(&peer);
            drop(active);
            emit(
                &inner,
                DiagnosticEvent::new(
                    airc_diagnostics::DiagnosticSeverity::Debug,
                    DiagnosticComponent::Daemon,
                    DiagnosticCode::RoutedBackfillSettled,
                    "recovery owner settled its active pass and queued reruns",
                )
                .with_field("peer", peer),
            );
            return;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a suspended owner outliving its forwarder (Codex's
    // review of #1759 at 60baa880). The request signal's sender lives in the
    // forwarder's map; dropping it must end the wait, with no route at all
    // (link None). A request, by contrast, resumes it with the new count.
    #[tokio::test]
    async fn a_suspended_owner_ends_when_its_request_sender_is_dropped() {
        let peer = PeerId::from_u128(7);
        let (requested, mut requests) = tokio::sync::watch::channel(0u64);
        let waiting = tokio::spawn(async move {
            let first = backfill_resumes(peer, &mut requests, 0, None, None).await;
            let second = match first {
                Some(seen) => backfill_resumes(peer, &mut requests, seen, None, None).await,
                None => Some(u64::MAX),
            };
            (first, second)
        });
        requested.send_modify(|count| *count += 1);
        tokio::task::yield_now().await;
        drop(requested);
        let (first, second) = waiting.await.expect("owner task");
        assert_eq!(first, Some(1), "a request resumes the owner");
        assert_eq!(second, None, "a dropped sender ends it");
    }
}
