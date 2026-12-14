use super::*;

#[cfg(test)]
mod shared_frame_cancellation_tests {
    use super::*;
    use airc_core::{ClientId, PeerId, RoomId};
    use airc_protocol::{PeerKeyRegistry, PeerKeypair, VerificationPolicy};
    use airc_store::InMemoryEventStore;

    #[tokio::test]
    async fn saturated_attach_admission_observes_client_hangup_and_shutdown() {
        let home = tempfile::tempdir().unwrap();
        let mut state = DaemonState::build(
            PeerId::new(),
            PeerKeypair::generate(),
            Arc::new(PeerKeyRegistry::new()),
            VerificationPolicy::Strict,
            home.path().to_owned(),
            &home.path().join("events.sqlite"),
            Arc::new(InMemoryEventStore::new()),
            crate::DaemonRuntimeInfo::unknown(),
        )
        .await
        .unwrap();
        state.shared_frames = crate::shared_frames::SharedFrames::new(
            1,
            2 * airc_ipc::codec::MAX_FRAME_BYTES as usize,
        );
        let state = Arc::new(state);
        let held_envelope = Arc::new(Envelope::new(
            RoomId::new(),
            (PeerId::new(), ClientId::new()),
            Kind::StreamChunk,
            DeliveryClass::StreamChunk,
            bytes::Bytes::from_static(b"held by another writer"),
        ));
        let held = state.shared_frames.get(&held_envelope).await.unwrap();
        for shutdown in [false, true] {
            let channel = RoomId::new();
            let (mut client, daemon) = tokio::io::duplex(1024);
            let (reader, writer) = tokio::io::split(daemon);
            let task = tokio::spawn(stream_attach(
                reader,
                writer,
                state.clone(),
                AttachRequest::new(channel, AttachStart::Live),
            ));
            assert!(matches!(
                read_frame::<_, Response>(&mut client).await.unwrap(),
                Some(Response::Ok)
            ));
            let waiting = state.shared_frames.admission_waiting.notified();
            tokio::pin!(waiting);
            waiting.as_mut().enable();
            state
                .router
                .publish(Envelope::new(
                    channel,
                    (PeerId::new(), ClientId::new()),
                    Kind::StreamChunk,
                    DeliveryClass::StreamChunk,
                    bytes::Bytes::from_static(b"must await entry budget"),
                ))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), waiting)
                .await
                .expect("actual cache admission must be saturated");
            let mut client = Some(client);
            if shutdown {
                state.shutdown.notify_waiters();
            } else {
                drop(client.take());
            }
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("existing cancellation must interrupt admission")
                .unwrap()
                .unwrap();
            drop(client);
        }
        drop(held);
        // No cancelled waiter can retain the admission slot after its writer is
        // gone. This uses a fresh allocation and the real cache path.
        tokio::time::timeout(
            Duration::from_secs(2),
            state.shared_frames.get(&Arc::new((*held_envelope).clone())),
        )
        .await
        .expect("cancelled attach must release admission state")
        .unwrap();
    }

    mod channel_set {
        use super::*;
        use airc_ipc::ChannelAttach;

        async fn state() -> Arc<DaemonState> {
            let home = tempfile::tempdir().unwrap();
            let state = DaemonState::build(
                PeerId::new(),
                PeerKeypair::generate(),
                Arc::new(PeerKeyRegistry::new()),
                VerificationPolicy::Strict,
                home.path().to_owned(),
                &home.path().join("events.sqlite"),
                Arc::new(InMemoryEventStore::new()),
                crate::DaemonRuntimeInfo::unknown(),
            )
            .await
            .unwrap();
            // Keep the tempdir alive for the test by leaking it into the state's lifetime.
            std::mem::forget(home);
            Arc::new(state)
        }

        fn chat(channel: RoomId, text: &'static str) -> Envelope {
            Envelope::new(
                channel,
                (PeerId::new(), ClientId::new()),
                Kind::Message,
                DeliveryClass::Durable,
                bytes::Bytes::from_static(text.as_bytes()),
            )
        }

        // Durable lines, so a resume can replay what a lag dropped. The
        // write-behind sink is bounded too: when it reports saturation the
        // publish yields and retries, which is backpressure, not a failure.
        async fn publish_durable(state: &DaemonState, env: Envelope) {
            loop {
                match state.router.publish(env.clone()).await {
                    Ok(_) => return,
                    Err(airc_bus::BusError::WriteBehindSaturated) => tokio::task::yield_now().await,
                    Err(e) => panic!("publish failed: {e:?}"),
                }
            }
        }

        async fn next_event<C: AsyncReadExt + Unpin>(client: &mut C) -> Envelope {
            match tokio::time::timeout(Duration::from_secs(2), read_frame::<_, Response>(client))
                .await
                .expect("an event frame within 2 s")
                .unwrap()
            {
                Some(Response::Event { envelope }) => {
                    airc_wire::decode(bytes::Bytes::from(envelope)).unwrap()
                }
                other => panic!("expected an Event frame, got {other:?}"),
            }
        }

        // what this catches (2026-10-04, ~960 sockets on one daemon): a set attach
        // serves N rooms on ONE stream, each frame carrying its own room so the
        // client can route it, with the order inside a room preserved — the
        // contract that lets airc-lib hold one socket per subscriber instead of
        // one per room. Also: a resume cursor is honoured per room (B replays
        // only what came after its cursor while A is live), and the client's
        // hang-up ends the stream exactly as it does for a single channel.
        #[tokio::test]
        async fn a_channel_set_streams_every_room_on_one_socket_routed_by_room() {
            let state = state().await;
            let a = RoomId::new();
            let b = RoomId::new();
            // B has history: the attach resumes after its first line. The cursor
            // is read the way a client gets it — off the delivered event — through
            // a throwaway single-channel attach from the transcript start.
            state.router.publish(chat(b, "b-old")).await.unwrap();
            state
                .router
                .publish(chat(b, "b-after-cursor"))
                .await
                .unwrap();
            let b_cursor = {
                let (mut probe, daemon) = tokio::io::duplex(64 * 1024);
                let (reader, writer) = tokio::io::split(daemon);
                let task = tokio::spawn(stream_attach(
                    reader,
                    writer,
                    state.clone(),
                    AttachRequest::new(b, AttachStart::FromTranscriptStart),
                ));
                assert!(matches!(
                    read_frame::<_, Response>(&mut probe).await.unwrap(),
                    Some(Response::Ok)
                ));
                let first = next_event(&mut probe).await;
                assert_eq!(&first.payload[..], b"b-old");
                let c = first.cursor();
                drop(probe);
                task.await.unwrap().unwrap();
                airc_ipc::IpcCursor {
                    epoch: c.seq.epoch,
                    counter: c.seq.counter,
                    event_id: c.event_id,
                }
            };
            let (mut client, daemon) = tokio::io::duplex(64 * 1024);
            let (reader, writer) = tokio::io::split(daemon);
            let request = AttachRequest::channel_set(vec![
                ChannelAttach {
                    channel: a,
                    from: None,
                },
                ChannelAttach {
                    channel: b,
                    from: Some(b_cursor),
                },
            ]);
            let task = tokio::spawn(stream_attach(reader, writer, state.clone(), request));
            assert!(matches!(
                read_frame::<_, Response>(&mut client).await.unwrap(),
                Some(Response::Ok)
            ));

            // B's resume replays the one line after its cursor, nothing older.
            let replayed = next_event(&mut client).await;
            assert_eq!(replayed.channel, b);
            assert_eq!(&replayed.payload[..], b"b-after-cursor");

            for (room, text) in [(a, "a-1"), (b, "b-1"), (a, "a-2")] {
                state.router.publish(chat(room, text)).await.unwrap();
            }
            let mut per_room: std::collections::HashMap<RoomId, Vec<Vec<u8>>> = Default::default();
            for _ in 0..3 {
                let env = next_event(&mut client).await;
                per_room
                    .entry(env.channel)
                    .or_default()
                    .push(env.payload.to_vec());
            }
            assert_eq!(
                per_room[&a],
                vec![b"a-1".to_vec(), b"a-2".to_vec()],
                "A's order is kept"
            );
            assert_eq!(per_room[&b], vec![b"b-1".to_vec()]);

            drop(client);
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("client hang-up ends the set stream")
                .unwrap()
                .unwrap();
        }

        // what this catches (2026-10-04, Kimi on the 5090): a persona's channel-set
        // attach (40 rooms) received durable events only when she authored them;
        // other nodes' durable events, which enter through the inbound bridge's
        // publish_if_new_from, never reached her live stream. A live set subscriber
        // must receive a durable event from another peer arriving by that path, in
        // a set as large as hers.
        #[tokio::test]
        async fn a_live_channel_set_receives_another_nodes_durable_event_via_the_bridge_path() {
            let state = state().await;
            let rooms: Vec<RoomId> = (0..40).map(|_| RoomId::new()).collect();
            let target = rooms[37];
            let (mut client, daemon) = tokio::io::duplex(64 * 1024);
            let (reader, writer) = tokio::io::split(daemon);
            let request = AttachRequest::channel_set(
                rooms
                    .iter()
                    .map(|room| ChannelAttach {
                        channel: *room,
                        from: None,
                    })
                    .collect(),
            );
            let task = tokio::spawn(stream_attach(reader, writer, state.clone(), request));
            assert!(matches!(
                read_frame::<_, Response>(&mut client).await.unwrap(),
                Some(Response::Ok)
            ));
            let remote_link = PeerId::new();
            let outcome = state
                .router
                .publish_if_new_from(chat(target, "from-another-node"), Some(remote_link))
                .await
                .unwrap();
            assert!(
                matches!(outcome, airc_bus::PublishIfNew::Published(_)),
                "{outcome:?}"
            );
            let got = next_event(&mut client).await;
            assert_eq!(got.channel, target);
            assert_eq!(&got.payload[..], b"from-another-node");
            drop(client);
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }

        // what this catches (Astra's review of #1523): a lag on ONE room must not
        // touch its siblings. The writer is held (the client does not read), A's
        // router buffer overflows so A lags, and a B line is queued meanwhile.
        // Rebuilding the whole set re-subscribed B live and dropped that queued
        // line. Now only A is re-subscribed from its own resume point: B's line
        // arrives exactly once, A's lines stay in order with no duplicate, and
        // A keeps delivering after the lag.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_lag_on_one_room_leaves_its_siblings_queued_events_untouched() {
            let state = state().await;
            let a = RoomId::new();
            let b = RoomId::new();
            let (mut client, daemon) = tokio::io::duplex(1024);
            let (reader, writer) = tokio::io::split(daemon);
            let request = AttachRequest::channel_set(vec![
                ChannelAttach {
                    channel: a,
                    from: None,
                },
                ChannelAttach {
                    channel: b,
                    from: None,
                },
            ]);
            let task = tokio::spawn(stream_attach(reader, writer, state.clone(), request));
            assert!(matches!(
                read_frame::<_, Response>(&mut client).await.unwrap(),
                Some(Response::Ok)
            ));
            // Nobody reads the client: the daemon's writer blocks on the duplex,
            // A's 1024-slot subscriber buffer fills, and the rest is dropped (lag).
            let flood = 1600usize;
            for i in 0..flood {
                let text: &'static str = Box::leak(format!("a-{i:04}").into_boxed_str());
                publish_durable(&state, chat(a, text)).await;
            }
            publish_durable(&state, chat(b, "b-queued-during-lag")).await;
            publish_durable(&state, chat(a, "a-final")).await;

            let mut a_seen: Vec<String> = Vec::new();
            let mut b_seen = 0usize;
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                let env = next_event(&mut client).await;
                let text = String::from_utf8(env.payload.to_vec()).unwrap();
                if env.channel == b {
                    assert_eq!(text, "b-queued-during-lag");
                    b_seen += 1;
                } else {
                    a_seen.push(text);
                }
                if b_seen == 1 && a_seen.last().is_some_and(|t| t == "a-final") {
                    break;
                }
            }
            assert_eq!(b_seen, 1, "the sibling's queued line arrives exactly once");
            assert_eq!(
                a_seen.last().map(String::as_str),
                Some("a-final"),
                "A resumed after its lag"
            );
            let mut sorted = a_seen.clone();
            sorted.sort();
            sorted.dedup();
            assert_eq!(
                sorted.len(),
                a_seen.len(),
                "A never repeats a line across its resume"
            );
            let numbered: Vec<&String> = a_seen.iter().filter(|t| t.starts_with("a-")).collect();
            assert!(
                numbered.windows(2).all(|w| w[0] <= w[1]),
                "A's order is kept across the resume"
            );
            // The lag is certain by construction: the daemon is blocked writing
            // into a 1 KiB duplex while A's 1024-slot buffer takes 1601 pushes.
            // Gap-free delivery is the resume replaying the dropped lines from
            // the durable sink, which is the single-channel contract kept per room.
            assert_eq!(
                a_seen.len(),
                flood + 1,
                "A's resume replays every dropped line"
            );

            drop(client);
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }

        // what this catches (Astra's re-review of #1523): the ring is RAM, so a
        // daemon that restarted over a durable transcript has an EMPTY ring and a
        // full store. A room's pre-first-delivery resume point read from the ring
        // alone is None, and a lag on that room before its first delivery then
        // replays the room's whole history into a live subscriber. The shape that
        // exercises the baseline is two rooms: A delivers and drives the loop, B
        // overflows before delivering anything, so B is re-subscribed from its
        // BASELINE, not from a delivered cursor. (A one-room version cannot tell
        // the baselines apart: a room's resume point is set from its first event
        // before any lag is judged. Mutation-checked: the ring-only baseline
        // fails this test.)
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cold_ring_over_a_durable_transcript_never_replays_history_on_a_first_lag() {
            let home = tempfile::tempdir().unwrap();
            let store = Arc::new(InMemoryEventStore::new());
            let build = |home: std::path::PathBuf, store: Arc<InMemoryEventStore>| async move {
                DaemonState::build(
                    PeerId::new(),
                    PeerKeypair::generate(),
                    Arc::new(PeerKeyRegistry::new()),
                    VerificationPolicy::Strict,
                    home.clone(),
                    &home.join("events.sqlite"),
                    store,
                    crate::DaemonRuntimeInfo::unknown(),
                )
                .await
                .unwrap()
            };
            let a = RoomId::new();
            let b = RoomId::new();
            // The first daemon generation writes B's durable history through its router.
            let warm = Arc::new(build(home.path().to_owned(), store.clone()).await);
            for i in 0..20 {
                let text: &'static str = Box::leak(format!("b-old-{i:02}").into_boxed_str());
                publish_durable(&warm, chat(b, text)).await;
            }
            // The write-behind must have landed in the store before the "restart",
            // or the second generation has no durable history and the test proves nothing.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while warm.router.sink_head_cursor(b).await.is_none() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the durable sink never received the history"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            drop(warm);
            // The second generation: same store, cold ring, durable history present.
            let state = Arc::new(build(home.path().to_owned(), store).await);
            assert!(
                state.router.head_cursor(b).is_none(),
                "the ring is cold after a restart"
            );
            assert!(
                state.router.sink_head_cursor(b).await.is_some(),
                "the durable transcript survives the restart"
            );

            let (mut client, daemon) = tokio::io::duplex(1024);
            let (reader, writer) = tokio::io::split(daemon);
            let request = AttachRequest::channel_set(vec![
                ChannelAttach {
                    channel: a,
                    from: None,
                },
                ChannelAttach {
                    channel: b,
                    from: None,
                },
            ]);
            let task = tokio::spawn(stream_attach(reader, writer, state.clone(), request));
            assert!(matches!(
                read_frame::<_, Response>(&mut client).await.unwrap(),
                Some(Response::Ok)
            ));
            // The writer is held (nobody reads). A gets a few lines; B overflows its
            // 1024-slot buffer before any of its lines could be written. When the
            // client drains, A's lines drive the loop, B is seen lagged with nothing
            // delivered, and B is re-subscribed from its baseline.
            // A's lines are bigger than the 1 KiB pipe, so the writer blocks on A's
            // FIRST frame and no B frame is written before B overflows; otherwise B's
            // resume point would come from a delivered line and the baseline would be
            // unused (the one-room version of this test passed its own mutation).
            for i in 0..3 {
                let text: &'static str =
                    Box::leak(format!("a-{i}-{}", "x".repeat(700)).into_boxed_str());
                publish_durable(&state, chat(a, text)).await;
            }
            let b_new = 1300usize;
            for i in 0..b_new {
                let text: &'static str = Box::leak(format!("b-new-{i:04}").into_boxed_str());
                publish_durable(&state, chat(b, text)).await;
            }
            publish_durable(&state, chat(b, "b-final")).await;

            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut b_seen: Vec<String> = Vec::new();
            loop {
                assert!(
                    std::time::Instant::now() < deadline,
                    "b-final never arrived"
                );
                let env = next_event(&mut client).await;
                if env.channel != b {
                    continue;
                }
                let text = String::from_utf8(env.payload.to_vec()).unwrap();
                assert!(
                    !text.starts_with("b-old-"),
                    "history from before the attach was replayed into a live subscriber: {text}"
                );
                b_seen.push(text);
                if b_seen.last().is_some_and(|t| t == "b-final") {
                    break;
                }
            }
            let mut dedup = b_seen.clone();
            dedup.sort();
            dedup.dedup();
            assert_eq!(
                dedup.len(),
                b_seen.len(),
                "B never repeats a line across its resume"
            );
            assert_eq!(
                b_seen.len(),
                b_new + 1,
                "every post-attach B line, gap-free across the resume"
            );
            drop(client);
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }

        // what this catches (IntelMac 2026-10-04, mixed-state daemon at ~2 cores):
        // a slow set consumer that lags again right after its resume replay must
        // not be re-subscribed in a tight loop (each re-subscription is a deep
        // replay from the sink). The first lag, and any lag after a quiet
        // window, resumes at once; a quick re-lag waits, doubling per re-lag,
        // capped.
        #[test]
        fn a_quick_re_lag_is_paced_and_a_quiet_one_is_not() {
            assert_eq!(
                lag_resubscribe_delay(0, None),
                Duration::ZERO,
                "first lag: resume now"
            );
            assert_eq!(
                lag_resubscribe_delay(3, Some(Duration::from_secs(30))),
                Duration::ZERO,
                "a lag after a quiet window resumes now"
            );
            assert_eq!(
                lag_resubscribe_delay(0, Some(Duration::from_millis(100))),
                Duration::from_millis(250)
            );
            assert_eq!(
                lag_resubscribe_delay(1, Some(Duration::from_millis(100))),
                Duration::from_millis(500)
            );
            assert_eq!(
                lag_resubscribe_delay(3, Some(Duration::from_millis(100))),
                Duration::from_secs(2)
            );
            assert_eq!(
                lag_resubscribe_delay(40, Some(Duration::from_millis(100))),
                LAG_RESUBSCRIBE_BACKOFF_MAX,
                "capped, and no overflow at a high count"
            );
        }

        // what this catches (Astra's review of #1524): the router flags a lagged
        // subscriber but does not fence it, so while a paced room waits, its
        // stale stream can still deliver a push from AFTER the dropped one; a
        // resume point advanced past the gap then omits the dropped line for
        // good. The paced room's stream is removed when the pause is armed and
        // its resume point frozen. Here: the writer is held, A overflows, its
        // immediate resume replay overflows again (a quick re-lag, so a pause),
        // more lines land during the pause, then the client drains everything:
        // every line published arrives exactly once.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_paced_room_replays_the_gap_it_dropped_and_never_skips_it() {
            let state = state().await;
            let a = RoomId::new();
            let (mut client, daemon) = tokio::io::duplex(1024);
            let (reader, writer) = tokio::io::split(daemon);
            let request = AttachRequest::channel_set(vec![ChannelAttach {
                channel: a,
                from: None,
            }]);
            let task = tokio::spawn(stream_attach(reader, writer, state.clone(), request));
            assert!(matches!(
                read_frame::<_, Response>(&mut client).await.unwrap(),
                Some(Response::Ok)
            ));
            // Three buffers' worth while the writer is held: the first lag's
            // resume replay overflows again, which is the quick re-lag.
            let total = 3200usize;
            for i in 0..total {
                let text: &'static str = Box::leak(format!("a-{i:05}").into_boxed_str());
                publish_durable(&state, chat(a, text)).await;
            }
            // Let the write-behind land every line so a deep replay can find them.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let tip = state.router.sink_head_cursor(a).await;
                let ring = state.router.head_cursor(a);
                if tip.is_some() && tip == ring {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the sink never caught up"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // The client drains; the daemon lags, resumes, re-lags, pauses, resumes.
            let mut seen: Vec<String> = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while seen.len() < total && std::time::Instant::now() < deadline {
                match tokio::time::timeout(
                    Duration::from_secs(3),
                    read_frame::<_, Response>(&mut client),
                )
                .await
                {
                    Ok(Ok(Some(Response::Event { envelope }))) => {
                        let env = airc_wire::decode(bytes::Bytes::from(envelope)).unwrap();
                        seen.push(String::from_utf8(env.payload.to_vec()).unwrap());
                    }
                    Ok(Ok(Some(_))) => {}
                    other => panic!("stream ended early after {} lines: {other:?}", seen.len()),
                }
            }
            let mut dedup = seen.clone();
            dedup.sort();
            dedup.dedup();
            assert_eq!(dedup.len(), seen.len(), "a line was delivered twice");
            assert_eq!(
                seen.len(),
                total,
                "a dropped line was never replayed (a gap)"
            );
            drop(client);
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }

        // what this catches (Astra's review of #1524, the fence itself): when a
        // pause is armed for a quick re-lag, the room's stale stream must be OUT
        // of the merge and its resume point frozen. The router flags a lagged
        // subscriber but does not fence it, so a stream left in the map could
        // deliver a push from after the gap and advance the resume point past
        // the dropped line. Pinned at the function, because the timing of a
        // live reproduction is a race no test should depend on.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn arming_a_pause_removes_the_rooms_stream_and_freezes_its_resume_point() {
            let state = state().await;
            let room = RoomId::new();
            let filter_for = |room: RoomId| Filter::channel(room);
            // A subscription nobody polls: 1100 pushes overflow its 1024 slots,
            // which sets its lag flag the way a slow client does.
            let (stream, lag) = state.router.subscribe_live_with_lag(filter_for(room));
            let mut merged: tokio_stream::StreamMap<
                RoomId,
                futures::stream::BoxStream<'static, Arc<Envelope>>,
            > = tokio_stream::StreamMap::new();
            merged.insert(room, stream.boxed());
            for i in 0..1100 {
                let text: &'static str = Box::leak(format!("p-{i:04}").into_boxed_str());
                publish_durable(&state, chat(room, text)).await;
            }
            assert!(
                lag.is_lagged(),
                "the unpolled subscription must have lagged"
            );
            let frozen = state.router.head_cursor(room);
            let mut subs = std::collections::HashMap::new();
            subs.insert(
                room,
                RoomSub {
                    resume: frozen,
                    lag,
                    lagged: 1,
                    last_resubscribe: Some(Instant::now()), // a quick re-lag
                    not_before: None,
                    seen_through: None,
                },
            );
            resubscribe_lagged(&state, &filter_for, &mut subs, &mut merged);
            let sub = &subs[&room];
            assert!(sub.not_before.is_some(), "a quick re-lag arms a pause");
            assert!(
                !merged.contains_key(&room),
                "the stale stream is fenced out of the merge"
            );
            assert_eq!(
                sub.resume, frozen,
                "the resume point is frozen through the pause"
            );
            assert_eq!(sub.lagged, 1, "no re-subscription happened yet");

            // A lag after a quiet window is not paced: it re-subscribes at once.
            let (stream, lag) = state.router.subscribe_live_with_lag(filter_for(room));
            merged.insert(room, stream.boxed());
            for i in 0..1100 {
                let text: &'static str = Box::leak(format!("q-{i:04}").into_boxed_str());
                publish_durable(&state, chat(room, text)).await;
            }
            assert!(lag.is_lagged());
            subs.insert(
                room,
                RoomSub {
                    resume: frozen,
                    lag,
                    lagged: 1,
                    last_resubscribe: Some(Instant::now() - Duration::from_secs(30)),
                    not_before: None,
                    seen_through: None,
                },
            );
            resubscribe_lagged(&state, &filter_for, &mut subs, &mut merged);
            let sub = &subs[&room];
            assert!(sub.not_before.is_none());
            assert!(merged.contains_key(&room), "re-subscribed in place");
            assert_eq!(sub.lagged, 2);
        }

        // what this catches: the shapes a set does not serve are refused BEFORE
        // the ack, loudly, so a client never waits on a silently narrowed
        // stream: an empty set, and the single-channel-only backlog/heartbeat
        // frames (their cursor frame names no channel yet).
        #[tokio::test]
        async fn a_set_refuses_before_the_ack_what_it_does_not_serve() {
            let state = state().await;
            let room = RoomId::new();
            let shapes = [
                AttachRequest::channel_set(vec![]),
                // `coalesce_backlog` on a set is no longer refused: every
                // past start is served as one page, so the flag is implied.
                AttachRequest::channel_set(vec![ChannelAttach {
                    channel: room,
                    from: None,
                }])
                .with_cursor_heartbeat(),
            ];
            for request in shapes {
                let (mut client, daemon) = tokio::io::duplex(4096);
                let (reader, writer) = tokio::io::split(daemon);
                let task = tokio::spawn(stream_attach(
                    reader,
                    writer,
                    state.clone(),
                    request.clone(),
                ));
                match read_frame::<_, Response>(&mut client).await.unwrap() {
                    Some(Response::Error { message }) => {
                        assert!(message.starts_with("attach:"), "{message}")
                    }
                    other => panic!("{request:?} must be refused, got {other:?}"),
                }
                tokio::time::timeout(Duration::from_secs(2), task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            }
        }
    }
}
