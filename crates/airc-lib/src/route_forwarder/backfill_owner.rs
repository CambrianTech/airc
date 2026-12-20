//! The one backfill pass owner per peer: a task that runs passes while they
//! are requested, and waits suspended while nothing can carry one.

use std::sync::Arc;

use airc_core::PeerId;
use airc_diagnostics::{DiagnosticCode, DiagnosticComponent, DiagnosticEvent};

use super::{emit, resolve_link, ForwarderInner};
use crate::Airc;

/// A suspended pass waits here for what can carry it: a requested pass (a
/// transport session came up) or an addressed session being installed. It is
/// this peer's one pass owner waiting, never a second task, and it holds no
/// reference to the forwarder: the request signal's sender lives in the
/// forwarder's map, so dropping the forwarder closes it and ends the wait.
/// `Some(requests)` to run again; `None` when the forwarder or identity is gone.
async fn backfill_resumes(
    peer: PeerId,
    requests: &mut tokio::sync::watch::Receiver<u64>,
    seen: u64,
    link: Option<&Airc>,
    mut established: Option<&mut tokio::sync::watch::Receiver<u64>>,
    silent_since: Option<u64>,
) -> Option<u64> {
    loop {
        let requested = *requests.borrow_and_update();
        if requested != seen {
            return Some(requested);
        }
        // After a silent peer the installed route and session are what failed:
        // they count again only once THIS peer has been heard from since. The
        // watch below wakes on any peer; the count is this peer's own.
        let heard_since =
            |link: &Airc| silent_since.is_none_or(|before| link.addressed_evidence(peer) > before);
        if let Some(link) = link.filter(|link| heard_since(link)) {
            if link.has_addressed_session(peer) && link.peer_route(peer).await.is_some() {
                return Some(seen);
            }
        }
        match established.as_deref_mut() {
            Some(established) => tokio::select! {
                changed = requests.changed() => changed.ok()?,
                changed = established.changed() => changed.ok()?,
            },
            None => requests.changed().await.ok()?,
        }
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
            drop(inner);
            // Subscribed before the pass checks for a session, so an install
            // during the pass is seen by the wait below.
            let mut established = link.as_ref().map(Airc::addressed_established);
            let end = match &link {
                Some(link) => link.backfill_all_from_peer(peer, reply_within).await,
                None => crate::backfill::PassEnd::Suspended,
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
                    link.as_ref(),
                    established.as_mut(),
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
            let first = backfill_resumes(peer, &mut requests, 0, None, None, None).await;
            let second = match first {
                Some(seen) => backfill_resumes(peer, &mut requests, seen, None, None, None).await,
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
