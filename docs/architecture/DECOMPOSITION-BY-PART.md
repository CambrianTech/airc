# airc by part: where each file belongs

airc is meant to be usable on its own: identity, grants, rooms and events, work, media and the daemon are generic;
GitHub, git and any one consumer are optional bindings. This table classifies every file of `airc-lib/src` and
`airc-cli/src` by the part it belongs to and marks which generic files call a binding today. Those files are the
seams to cut before the parts can become crates. The file most worth reading first is the last section.

Method and limits: taken at commit 3a117feb. Line counts from `wc -l`. Parts and flags were found by grep and
spot reads of production code (before `#[cfg(test)]`, comments excluded), not by reading every file, so a row
may be wrong; correct it in place when you touch the file. Re-derive the counts before quoting them for a later
commit.

Flag legend: yes = non-comment, non-test code imports or calls the binding; self = the file is (part of) that binding; self+ = the file is mixed and contains that binding; no = none found.
Only production code (before `#[cfg(test)]`) and non-comment lines were used for the yes/no flags; flags were found by grep plus spot reads, not by reading every file.

## airc-lib/src

| path | lines | part | uses-github | uses-git | uses-continuum | note |
|---|---:|---|---|---|---|---|
| account_registry.rs | 2062 | rooms-and-events | yes | no | no |  |
| account_registry_fs.rs | 352 | rooms-and-events | no | no | no |  |
| adapter.rs | 500 | rooms-and-events | no | no | no |  |
| addressed/daemon.rs | 73 | rooms-and-events | no | no | no |  |
| addressed/heard.rs | 87 | identity | no | no | no |  |
| addressed/mod.rs | 594 | rooms-and-events | no | no | no |  |
| addressed/receive.rs | 316 | rooms-and-events | no | no | no |  |
| addressed/refusals.rs | 157 | rooms-and-events | no | no | no |  |
| addressed/send.rs | 231 | rooms-and-events | no | no | no |  |
| addressed/send_retry_tests.rs | 127 | rooms-and-events | no | no | no |  |
| addressed/sink.rs | 161 | rooms-and-events | no | no | no |  |
| addressing.rs | 159 | rooms-and-events | no | no | no |  |
| agent_delivery/addressed.rs | 145 | rooms-and-events | no | no | no |  |
| agent_delivery/history.rs | 100 | rooms-and-events | no | no | no |  |
| agent_delivery/mod.rs | 688 | rooms-and-events | no | no | no |  |
| agent_delivery/state.rs | 83 | rooms-and-events | no | no | no |  |
| agent_delivery/tests.rs | 1469 | rooms-and-events | no | no | no |  |
| agent_feed.rs | 300 | rooms-and-events | no | no | no |  |
| agent_heartbeat.rs | 1265 | rooms-and-events | no | no | no |  |
| airc.rs | 3857 | mixed | self+ | no | no | Airc facade; inferred from fn names |
| backfill.rs | 933 | rooms-and-events | no | no | no |  |
| backfill/coverage.rs | 713 | rooms-and-events | no | no | no |  |
| backfill/pass.rs | 620 | rooms-and-events | no | no | no |  |
| backfill/reopen.rs | 339 | rooms-and-events | no | no | no |  |
| broadcast_deduper.rs | 63 | rooms-and-events | no | no | no |  |
| capability_registry.rs | 544 | rooms-and-events | no | no | yes | need/offer matcher, not access grants; PersonaCapabilities |
| card_checks.rs | 289 | github-binding | self | no | no | reads PR checks via governed GitHub client |
| command_bus.rs | 357 | rooms-and-events | no | no | no |  |
| coordinator.rs | 811 | daemon-and-cli | no | no | no |  |
| custody.rs | 283 | identity | no | no | no |  |
| daemon.rs | 1254 | daemon-and-cli | no | no | no |  |
| daemon_lifecycle.rs | 461 | daemon-and-cli | no | no | no |  |
| delivery_ack.rs | 294 | rooms-and-events | no | no | no |  |
| diagnostic_event_sink.rs | 346 | daemon-and-cli | no | no | no |  |
| error.rs | 388 | mixed | self+ | no | no | one error enum for every part; inferred |
| external_identity.rs | 380 | identity | no | no | no |  |
| gh/account_registry.rs | 2265 | github-binding | self | no | no |  |
| gh/check_outcome.rs | 133 | github-binding | self | no | no |  |
| gh/client.rs | 779 | github-binding | self | yes | no |  |
| gh/client/merged.rs | 117 | github-binding | self | no | no |  |
| gh/client/mock.rs | 349 | github-binding | self | no | no |  |
| gh/client/tests.rs | 383 | github-binding | self | no | no |  |
| gh/governor.rs | 838 | github-binding | self | no | no |  |
| gh/meter.rs | 55 | github-binding | self | no | no |  |
| gh/mod.rs | 26 | github-binding | self | no | no |  |
| gh/reqwest_client.rs | 586 | github-binding | self | no | no |  |
| gh/reqwest_client/tests.rs | 581 | github-binding | self | yes | no |  |
| gh/reqwest_client/verbs.rs | 223 | github-binding | self | no | no |  |
| gh/scripted_github.rs | 87 | github-binding | self | no | no |  |
| grid_auth.rs | 556 | grants | no | no | no | signed grants over identity |
| join_context.rs | 191 | rooms-and-events | no | yes | no |  |
| lan.rs | 819 | rooms-and-events | no | no | no |  |
| lan/advertise.rs | 140 | rooms-and-events | no | no | no |  |
| lane_coordination.rs | 409 | work | no | no | no |  |
| lib.rs | 274 | mixed | self+ | self+ | self+ | mod decls and re-exports |
| lifecycle.rs | 201 | rooms-and-events | no | no | no |  |
| machine_lease.rs | 157 | work | no | no | no |  |
| machine_lease/tests.rs | 199 | work | no | no | no |  |
| mesh_identity.rs | 727 | mixed | self+ | self+ | no | who-is-us via gh api user / git email |
| messaging.rs | 697 | rooms-and-events | no | no | no |  |
| nat_ice.rs | 171 | rooms-and-events | no | no | no |  |
| peer_route.rs | 71 | rooms-and-events | no | no | no |  |
| peers.rs | 581 | identity | no | no | no |  |
| publish.rs | 392 | rooms-and-events | no | no | no |  |
| read_receipt.rs | 112 | rooms-and-events | no | no | no |  |
| registry.rs | 161 | identity | no | no | no |  |
| registry_refresh.rs | 1107 | rooms-and-events | yes | no | no |  |
| relay.rs | 191 | rooms-and-events | no | no | no |  |
| rendezvous.rs | 265 | mixed | self+ | no | no | provider selection: gist vs shared folder |
| room.rs | 150 | rooms-and-events | no | no | no |  |
| room/tests.rs | 47 | rooms-and-events | no | no | no |  |
| route/delivery_ledger.rs | 293 | rooms-and-events | no | no | no |  |
| route/dial_quarantine.rs | 748 | rooms-and-events | no | no | no |  |
| route/discovery.rs | 1517 | rooms-and-events | no | no | no |  |
| route/execution.rs | 76 | rooms-and-events | yes | no | no |  |
| route/health.rs | 184 | rooms-and-events | yes | no | no |  |
| route/invite.rs | 423 | rooms-and-events | yes | no | no |  |
| route/mod.rs | 32 | rooms-and-events | no | no | no |  |
| route/policy.rs | 544 | rooms-and-events | yes | no | no |  |
| route/proven_reach.rs | 115 | rooms-and-events | no | no | no |  |
| route/resolver.rs | 173 | rooms-and-events | no | no | no |  |
| route/webrtc_dial.rs | 126 | rooms-and-events | yes | no | no |  |
| route_forwarder.rs | 937 | rooms-and-events | no | no | no |  |
| route_forwarder/backfill_owner.rs | 224 | rooms-and-events | no | no | no |  |
| route_source.rs | 22 | rooms-and-events | no | no | no |  |
| router_bridge.rs | 764 | rooms-and-events | no | no | no |  |
| router_port.rs | 266 | rooms-and-events | yes | no | no |  |
| runtime_dir.rs | 157 | daemon-and-cli | no | no | no |  |
| socket_path.rs | 825 | daemon-and-cli | no | no | no |  |
| store_admission.rs | 146 | rooms-and-events | no | no | no |  |
| stream.rs | 324 | rooms-and-events | no | no | no |  |
| stream_chunk.rs | 287 | media | no | no | no | live produced-incrementally stream carrier |
| subscriptions.rs | 1112 | rooms-and-events | no | no | no |  |
| task_negotiation.rs | 91 | work | no | no | no | header conventions for task negotiation; inferred from header |
| time.rs | 5 | rooms-and-events | no | no | no | 5-line now_ms helper; part arbitrary |
| transport.rs | 646 | rooms-and-events | no | no | no |  |
| udp.rs | 106 | rooms-and-events | no | no | no |  |
| webrtc.rs | 695 | rooms-and-events | yes | no | no |  |
| webrtc_gist_signal.rs | 850 | rooms-and-events | yes | no | no | WebRTC setup signals via registry; gist-named |
| webrtc_media.rs | 251 | media | no | no | no |  |
| webrtc_path.rs | 240 | rooms-and-events | no | no | no |  |
| webrtc_signaling.rs | 166 | rooms-and-events | no | no | no |  |
| webrtc_trickle.rs | 234 | rooms-and-events | yes | no | no |  |
| webrtc_verdict.rs | 129 | rooms-and-events | no | no | no |  |
| work.rs | 2346 | work | yes | yes | no |  |
| work/submission.rs | 151 | work | no | yes | no |  |
| work_board_cache.rs | 463 | work | no | no | no |  |
| work_manager.rs | 508 | work | no | no | no |  |
| work_merge.rs | 168 | work | yes | yes | no |  |
| work_merge/tests.rs | 210 | work | yes | yes | no |  |
| work_repository.rs | 103 | mixed | self+ | self+ | self+ | PR base branch pins; hardcodes continuum repo |
| work_roster.rs | 297 | work | no | no | no |  |
| work_subscription.rs | 281 | work | no | no | no |  |
| work_worktree.rs | 920 | git-binding | no | self | no |  |
| work_worktree/allocation.rs | 73 | git-binding | no | self | no |  |
| work_worktree/clone_staging.rs | 229 | git-binding | no | self | no |  |
| work_worktree/default_ref.rs | 47 | git-binding | no | self | no |  |
| work_worktree/default_ref/tests.rs | 154 | git-binding | no | self | no |  |
| work_worktree/history.rs | 25 | git-binding | no | self | no |  |
| work_worktree/resume.rs | 256 | git-binding | yes | self | no |  |
| work_worktree/resume/tests.rs | 379 | git-binding | yes | self | no |  |
| work_worktree/tests.rs | 535 | git-binding | no | self | no |  |
| work_worktree/tests/card_clone.rs | 761 | git-binding | yes | self | no |  |
| work_worktree/unanchored.rs | 87 | git-binding | no | self | no |  |
| work_worktree/use_guard.rs | 113 | git-binding | no | self | no |  |

## airc-cli/src

| path | lines | part | uses-github | uses-git | uses-continuum | note |
|---|---:|---|---|---|---|---|
| addressed_bridge.rs | 198 | rooms-and-events | no | no | no |  |
| addressed_bridge_tests.rs | 593 | rooms-and-events | no | no | no |  |
| agent_resume.rs | 489 | daemon-and-cli | no | yes | no |  |
| build_info.rs | 51 | daemon-and-cli | no | no | no |  |
| channel_gist_cli.rs | 50 | github-binding | self | no | no |  |
| channel_gist_commands.rs | 618 | github-binding | self | no | no |  |
| checkout_steward.rs | 138 | git-binding | yes | self | no | keeps card checkouts healthy |
| checkout_steward/merged_elsewhere.rs | 245 | github-binding | self | no | no | detects PR merged outside airc |
| cli/home.rs | 381 | daemon-and-cli | no | yes | no |  |
| cli/mod.rs | 845 | daemon-and-cli | yes | yes | no |  |
| cli/peer.rs | 132 | identity | no | no | no |  |
| client_id.rs | 220 | daemon-and-cli | no | no | no |  |
| collaboration_cli.rs | 33 | identity | no | no | no |  |
| collaboration_commands.rs | 171 | identity | no | no | no |  |
| collaboration_peers.rs | 182 | identity | no | no | no |  |
| commands.rs | 3939 | mixed | self+ | yes | no | daemon/join + dial/inbox + peer trust; inferred from fn spans |
| daemon_drain/mod.rs | 147 | daemon-and-cli | no | no | no |  |
| daemon_drain/unix.rs | 50 | daemon-and-cli | no | no | no |  |
| daemon_drain/windows.rs | 49 | daemon-and-cli | no | no | no |  |
| daemon_replacement.rs | 88 | daemon-and-cli | no | yes | no |  |
| discovery.rs | 262 | daemon-and-cli | no | no | no |  |
| doctor/binary.rs | 467 | daemon-and-cli | no | yes | no |  |
| doctor/daemon.rs | 256 | daemon-and-cli | no | no | no |  |
| doctor/delivery.rs | 358 | daemon-and-cli | no | no | no |  |
| doctor/diagnostics.rs | 205 | daemon-and-cli | no | no | no |  |
| doctor/health.rs | 97 | daemon-and-cli | no | no | no |  |
| doctor/identity.rs | 139 | daemon-and-cli | no | no | no |  |
| doctor/mod.rs | 578 | daemon-and-cli | no | no | no |  |
| doctor/store.rs | 77 | daemon-and-cli | no | no | no |  |
| elevated_owner.rs | 416 | daemon-and-cli | no | no | no |  |
| envelope_cli.rs | 30 | identity | no | no | no |  |
| event_render.rs | 580 | rooms-and-events | no | no | no |  |
| events_cli.rs | 68 | rooms-and-events | no | no | no |  |
| events_commands.rs | 266 | rooms-and-events | no | no | no |  |
| gh_backend.rs | 227 | github-binding | self | no | no |  |
| gh_cli.rs | 48 | github-binding | self | no | no |  |
| gh_client.rs | 605 | github-binding | self | no | no |  |
| gh_commands.rs | 362 | github-binding | self | no | no |  |
| gh_state.rs | 185 | github-binding | self | no | no |  |
| gist_cli.rs | 55 | github-binding | self | no | no |  |
| gist_commands.rs | 293 | github-binding | self | no | no |  |
| handshake_cli.rs | 98 | identity | no | no | no |  |
| handshake_commands.rs | 312 | identity | no | no | no |  |
| hygiene_cli.rs | 32 | daemon-and-cli | no | no | no |  |
| hygiene_commands.rs | 595 | git-binding | no | self | no |  |
| identity_cli.rs | 177 | identity | no | no | yes |  |
| identity_commands.rs | 658 | mixed | no | no | self+ | import-continuum / push-continuum verbs; work-session names |
| integrations/agent_hook/args.rs | 39 | daemon-and-cli | no | no | no |  |
| integrations/agent_hook/io.rs | 173 | daemon-and-cli | no | no | no |  |
| integrations/agent_hook/mod.rs | 382 | daemon-and-cli | no | no | no |  |
| integrations/agent_hook/render.rs | 258 | daemon-and-cli | no | no | no |  |
| integrations/agent_hook/settings.rs | 298 | daemon-and-cli | no | no | no |  |
| integrations/agent_hook/tests.rs | 662 | daemon-and-cli | no | no | no |  |
| integrations/agent_hook/wake.rs | 199 | daemon-and-cli | no | no | no |  |
| integrations/claude/mod.rs | 249 | daemon-and-cli | no | no | no |  |
| integrations/codex/cli.rs | 102 | daemon-and-cli | no | no | no |  |
| integrations/codex/config.rs | 375 | daemon-and-cli | no | no | no |  |
| integrations/codex/hook.rs | 11 | daemon-and-cli | no | no | no |  |
| integrations/codex/install.rs | 158 | daemon-and-cli | no | no | no |  |
| integrations/codex/mod.rs | 14 | daemon-and-cli | no | no | no |  |
| integrations/codex/start.rs | 84 | daemon-and-cli | no | no | no |  |
| integrations/mod.rs | 3 | daemon-and-cli | no | no | no |  |
| join_feed.rs | 735 | rooms-and-events | no | no | no |  |
| json_path.rs | 85 | daemon-and-cli | no | no | no |  |
| knock_cli.rs | 49 | identity | no | no | no |  |
| knock_commands.rs | 379 | identity | yes | no | no |  |
| lane_cli.rs | 82 | work | no | no | no |  |
| lane_commands.rs | 144 | work | no | no | no |  |
| lease.rs | 191 | git-binding | no | self | no |  |
| legacy_envelope.rs | 251 | identity | no | no | no |  |
| legacy_identity.rs | 190 | identity | no | no | no |  |
| machine_lease_cli.rs | 47 | work | no | no | no |  |
| machine_lease_commands.rs | 158 | work | no | no | no |  |
| machine_lease_commands/tests.rs | 98 | work | no | no | no |  |
| main.rs | 995 | daemon-and-cli | yes | yes | yes |  |
| merger.rs | 315 | github-binding | self | no | no | PR merge gate |
| merger/gate.rs | 301 | github-binding | self | no | no | PR merge gate |
| merger/review_gate.rs | 230 | mixed | self+ | yes | no | verdict half of PR merge gate; inferred |
| merger/review_gate/tests.rs | 277 | mixed | self+ | yes | no | verdict half of PR merge gate; inferred |
| merger/tests.rs | 868 | github-binding | self | yes | no | PR merge gate |
| monitor/attach.rs | 408 | rooms-and-events | no | no | no |  |
| monitor/cli.rs | 93 | rooms-and-events | no | no | no |  |
| monitor/formatter.rs | 290 | rooms-and-events | no | no | no |  |
| monitor/mod.rs | 34 | rooms-and-events | no | no | no |  |
| monitor/rename.rs | 90 | rooms-and-events | no | no | no |  |
| monitor/render.rs | 121 | rooms-and-events | no | no | no |  |
| monitor/scope.rs | 86 | rooms-and-events | no | no | no |  |
| network_commands.rs | 650 | rooms-and-events | no | no | no |  |
| pending_cli.rs | 22 | github-binding | self | no | no | gist fallback config; inferred |
| pending_commands.rs | 95 | github-binding | self | no | no | gist fallback config; inferred |
| publish_commands.rs | 431 | rooms-and-events | no | no | no |  |
| publish_target.rs | 383 | rooms-and-events | no | no | no |  |
| queue_card_cli.rs | 442 | work | no | no | no |  |
| queue_card_commands.rs | 761 | work | no | no | no |  |
| queue_card_plan.rs | 1095 | work | no | no | no |  |
| queue_card_projection.rs | 586 | work | no | no | no |  |
| queue_card_runtime.rs | 826 | work | no | no | no |  |
| queue_card_staleness.rs | 428 | work | yes | yes | no |  |
| registry_cli.rs | 50 | rooms-and-events | yes | no | no |  |
| registry_commands.rs | 401 | rooms-and-events | yes | no | no |  |
| route_cli.rs | 101 | rooms-and-events | yes | no | no |  |
| route_commands.rs | 164 | rooms-and-events | yes | no | no |  |
| route_proof_commands.rs | 299 | rooms-and-events | no | no | no |  |
| runtime_context.rs | 307 | daemon-and-cli | no | no | no |  |
| runtime_dir.rs | 6 | daemon-and-cli | no | no | no |  |
| send_commands.rs | 773 | rooms-and-events | no | no | no |  |
| send_commands/addressed.rs | 177 | rooms-and-events | no | no | no |  |
| sos_commands.rs | 822 | github-binding | self | no | no |  |
| staleness.rs | 315 | daemon-and-cli | no | yes | no |  |
| state_cli.rs | 59 | rooms-and-events | no | no | no |  |
| state_commands.rs | 67 | rooms-and-events | no | no | no |  |
| store_commands.rs | 26 | rooms-and-events | no | no | no |  |
| test_env.rs | 15 | daemon-and-cli | no | no | no |  |
| transport_cli.rs | 31 | rooms-and-events | no | no | no |  |
| transport_commands.rs | 92 | rooms-and-events | no | no | no |  |
| update_artifact.rs | 158 | daemon-and-cli | no | no | no |  |
| update_commands.rs | 1680 | mixed | no | self+ | no | updater builds from a git checkout |
| update_legacy.rs | 212 | daemon-and-cli | no | no | no |  |
| update_rollback.rs | 387 | daemon-and-cli | no | no | no |  |
| update_session.rs | 98 | daemon-and-cli | no | no | no |  |
| update_shutdown.rs | 216 | daemon-and-cli | no | no | no |  |
| update_shutdown/process_exit.rs | 55 | daemon-and-cli | no | no | no |  |
| update_target.rs | 135 | daemon-and-cli | no | yes | no |  |
| work_cli.rs | 763 | work | no | yes | no |  |
| work_commands.rs | 4224 | mixed | self+ | self+ | no | cleanup/checkout probes are git; inferred from fn spans |
| work_commands/merge.rs | 208 | github-binding | self | yes | no | work merge via gate |
| work_commands/submission.rs | 256 | work | no | yes | no |  |
| work_commands/swept.rs | 114 | git-binding | no | self | no | checkout cleanup summary |
| work_commands_gh.rs | 683 | github-binding | self | yes | no | PR create/link |
| work_commands_git.rs | 741 | git-binding | yes | self | no |  |
| work_in/mod.rs | 74 | git-binding | no | self | no | tool run holding checkout use guard |
| work_in/unix.rs | 20 | git-binding | no | self | no | tool run holding checkout use guard |
| work_in/windows.rs | 25 | git-binding | no | self | no | tool run holding checkout use guard |
| work_show.rs | 210 | work | yes | no | no |  |
| work_suggestions.rs | 224 | work | no | no | no |  |
| workspace_cli.rs | 61 | work | no | no | no |  |
| workspace_commands.rs | 135 | work | no | yes | no |  |
| worktree_lane_cli.rs | 49 | git-binding | no | self | no |  |
| worktree_lane_commands.rs | 223 | git-binding | no | self | no |  |
| worktree_retirement.rs | 1473 | git-binding | no | self | no |  |

## Summary (files / lines, by file label)

| part | airc-lib files | airc-lib lines | airc-cli files | airc-cli lines | total files | total lines |
|---|---:|---:|---:|---:|---:|---:|
| identity | 5 | 1492 | 12 | 2004 | 17 | 3496 |
| grants | 1 | 556 | 0 | 0 | 1 | 556 |
| work | 12 | 5280 | 17 | 6316 | 29 | 11596 |
| rooms-and-events | 67 | 28031 | 28 | 7266 | 95 | 35297 |
| media | 2 | 538 | 0 | 0 | 2 | 538 |
| room-contract | 0 | 0 | 0 | 0 | 0 | 0 |
| daemon-and-cli | 6 | 3854 | 48 | 11198 | 54 | 15052 |
| github-binding | 14 | 6711 | 18 | 6002 | 32 | 12713 |
| git-binding | 12 | 3579 | 11 | 3643 | 23 | 7222 |
| continuum-binding | 0 | 0 | 0 | 0 | 0 | 0 |
| mixed | 6 | 5614 | 6 | 11008 | 12 | 16622 |

Share-weighted lines (mixed files apportioned by their rough shares):

| part | approx lines |
|---|---:|
| identity | 5954 |
| grants | 556 |
| work | 14324 |
| rooms-and-events | 38791 |
| media | 731 |
| room-contract | 0 |
| daemon-and-cli | 18881 |
| github-binding | 14153 |
| git-binding | 9578 |
| continuum-binding | 124 |

## Mixed files (need splitting)

| file | parts (rough % of file) | lines | note |
|---|---|---:|---|
| airc-lib/src/airc.rs | rooms-and-events 50%, identity 25%, daemon-and-cli 15%, media 5%, github-binding 5% | 3857 | Airc facade; inferred from fn names |
| airc-lib/src/error.rs | rooms-and-events 40%, work 25%, identity 15%, github-binding 10%, daemon-and-cli 10% | 388 | one error enum for every part; inferred |
| airc-lib/src/lib.rs | rooms-and-events 35%, work 20%, identity 10%, github-binding 15%, git-binding 10%, continuum-binding 5%, daemon-and-cli 5% | 274 | mod decls and re-exports |
| airc-lib/src/mesh_identity.rs | identity 40%, github-binding 45%, git-binding 15% | 727 | who-is-us via gh api user / git email |
| airc-lib/src/rendezvous.rs | rooms-and-events 50%, github-binding 50% | 265 | provider selection: gist vs shared folder |
| airc-lib/src/work_repository.rs | github-binding 45%, continuum-binding 30%, git-binding 25% | 103 | PR base branch pins; hardcodes continuum repo |
| airc-cli/src/commands.rs | daemon-and-cli 50%, rooms-and-events 30%, identity 15%, github-binding 5% | 3939 | daemon/join + dial/inbox + peer trust; inferred from fn spans |
| airc-cli/src/identity_commands.rs | identity 80%, continuum-binding 12%, daemon-and-cli 8% | 658 | import-continuum / push-continuum verbs; work-session names |
| airc-cli/src/merger/review_gate.rs | work 50%, github-binding 50% | 230 | verdict half of PR merge gate; inferred |
| airc-cli/src/merger/review_gate/tests.rs | work 50%, github-binding 50% | 277 | verdict half of PR merge gate; inferred |
| airc-cli/src/update_commands.rs | daemon-and-cli 70%, git-binding 30% | 1680 | updater builds from a git checkout |
| airc-cli/src/work_commands.rs | work 55%, git-binding 40%, github-binding 5% | 4224 | cleanup/checkout probes are git; inferred from fn spans |

## Generic-part files (parts 1-7) that depend on a binding (seams to cut)

### depends on github-binding (23 files)

- airc-lib/src/account_registry.rs (rooms-and-events, 2062 lines)
- airc-lib/src/registry_refresh.rs (rooms-and-events, 1107 lines)
- airc-lib/src/route/execution.rs (rooms-and-events, 76 lines)
- airc-lib/src/route/health.rs (rooms-and-events, 184 lines)
- airc-lib/src/route/invite.rs (rooms-and-events, 423 lines)
- airc-lib/src/route/policy.rs (rooms-and-events, 544 lines)
- airc-lib/src/route/webrtc_dial.rs (rooms-and-events, 126 lines)
- airc-lib/src/router_port.rs (rooms-and-events, 266 lines)
- airc-lib/src/webrtc.rs (rooms-and-events, 695 lines)
- airc-lib/src/webrtc_gist_signal.rs (rooms-and-events, 850 lines)
- airc-lib/src/webrtc_trickle.rs (rooms-and-events, 234 lines)
- airc-lib/src/work.rs (work, 2346 lines)
- airc-lib/src/work_merge.rs (work, 168 lines)
- airc-lib/src/work_merge/tests.rs (work, 210 lines)
- airc-cli/src/cli/mod.rs (daemon-and-cli, 845 lines)
- airc-cli/src/knock_commands.rs (identity, 379 lines)
- airc-cli/src/main.rs (daemon-and-cli, 995 lines)
- airc-cli/src/queue_card_staleness.rs (work, 428 lines)
- airc-cli/src/registry_cli.rs (rooms-and-events, 50 lines)
- airc-cli/src/registry_commands.rs (rooms-and-events, 401 lines)
- airc-cli/src/route_cli.rs (rooms-and-events, 101 lines)
- airc-cli/src/route_commands.rs (rooms-and-events, 164 lines)
- airc-cli/src/work_show.rs (work, 210 lines)

### depends on git-binding (17 files)

- airc-lib/src/join_context.rs (rooms-and-events, 191 lines)
- airc-lib/src/work.rs (work, 2346 lines)
- airc-lib/src/work/submission.rs (work, 151 lines)
- airc-lib/src/work_merge.rs (work, 168 lines)
- airc-lib/src/work_merge/tests.rs (work, 210 lines)
- airc-cli/src/agent_resume.rs (daemon-and-cli, 489 lines)
- airc-cli/src/cli/home.rs (daemon-and-cli, 381 lines)
- airc-cli/src/cli/mod.rs (daemon-and-cli, 845 lines)
- airc-cli/src/daemon_replacement.rs (daemon-and-cli, 88 lines)
- airc-cli/src/doctor/binary.rs (daemon-and-cli, 467 lines)
- airc-cli/src/main.rs (daemon-and-cli, 995 lines)
- airc-cli/src/queue_card_staleness.rs (work, 428 lines)
- airc-cli/src/staleness.rs (daemon-and-cli, 315 lines)
- airc-cli/src/update_target.rs (daemon-and-cli, 135 lines)
- airc-cli/src/work_cli.rs (work, 763 lines)
- airc-cli/src/work_commands/submission.rs (work, 256 lines)
- airc-cli/src/workspace_commands.rs (work, 135 lines)

### depends on continuum-binding (3 files)

- airc-lib/src/capability_registry.rs (rooms-and-events, 544 lines)
- airc-cli/src/identity_cli.rs (identity, 177 lines)
- airc-cli/src/main.rs (daemon-and-cli, 995 lines)

## Coverage

Files covered: 265 (airc-lib 125, airc-cli 140); lines covered: 103092.

Mixed files: 12.
