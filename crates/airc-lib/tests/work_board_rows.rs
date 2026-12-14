//! Integration: an attached scope's work board is the daemon's rows (#1731), selected, never
//! replayed, through the REAL daemon path (in-process owner-core, real socket, isolated temp
//! homes, never the operator's `~/.airc`). Pins:
//!
//! - once the room's rows are live, the board comes from them, whole;
//! - a write is on the board the next read (the router writes behind its ring; the read waits
//!   for the sink, so a `work close` is never read back open);
//! - a card followed by any amount of chat is still on the board (continuum #154).
//!
//! The projection cache the log replay keeps (while rows rebuild, or with no daemon) is the
//! shared one; its resume, rewound-log and corrupt-snapshot rules are pinned in
//! `wall_cache_resumes.rs`.

mod common;

use airc_lib::{
    Airc, CardState, ChangeWorkCardState, CreateWorkCard, Priority, RepoId, WorkBoardSource,
};
use common::Machine;

async fn create_card(airc: &Airc, title: &str) -> airc_lib::WorkCardId {
    airc.create_work_card(CreateWorkCard {
        repo: RepoId::new("test-org/test-repo").unwrap(),
        title: title.to_string(),
        body: None,
        priority: Priority::P1,
        lane_id: None,
        reviews: None,
    })
    .await
    .expect("create work card")
}

fn card_titles(board: &airc_lib::WorkBoardProjection) -> Vec<String> {
    let mut titles: Vec<String> = board
        .snapshot()
        .cards
        .into_iter()
        .map(|card| card.title)
        .collect();
    titles.sort();
    titles
}

/// The board once the daemon's rebuild driver has taken the room's rows live (it is woken by
/// the room's first work event). Bounded so a driver that never runs fails loud.
async fn board_from_rows(airc: &Airc) -> airc_lib::WorkBoardProjection {
    let room = airc.current_room().await.expect("room");
    for _ in 0..400 {
        let (board, source) = airc
            .read_room_work_board(&room, airc_lib::WORK_BOARD_PROJECTION_PAGE_SIZE)
            .await
            .expect("board");
        if source == WorkBoardSource::Rows {
            return board;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the room's rows never went live");
}

// what this catches: an attached board that never reads the daemon's rows (the IPC op unwired,
// or the rebuild driver never run), or rows that lose a card the log holds.
#[tokio::test]
async fn an_attached_board_answers_from_the_daemons_rows_once_live() {
    let machine = Machine::boot().await;
    let airc = machine.solo("board-rows").await;
    create_card(&airc, "first").await;
    create_card(&airc, "second").await;
    assert_eq!(
        card_titles(&board_from_rows(&airc).await),
        vec!["first".to_string(), "second".to_string()]
    );
}

// what this catches: a read of the rows that answered before the reader's own write reached the
// sink (the router writes behind its ring): a closed card read back open.
#[tokio::test]
async fn a_state_change_is_on_the_rows_the_next_read() {
    let machine = Machine::boot().await;
    let airc = machine.solo("board-rows-read-your-writes").await;
    let card = create_card(&airc, "to close").await;
    board_from_rows(&airc).await;
    airc.change_work_card_state(ChangeWorkCardState {
        card_id: card,
        state: CardState::Closed,
    })
    .await
    .expect("close");
    let room = airc.current_room().await.expect("room");
    let (board, source) = airc
        .read_room_work_board(&room, airc_lib::WORK_BOARD_PROJECTION_PAGE_SIZE)
        .await
        .expect("board");
    assert_eq!(source, WorkBoardSource::Rows);
    let states: Vec<CardState> = board
        .snapshot()
        .cards
        .into_iter()
        .map(|c| c.state)
        .collect();
    assert_eq!(states, vec![CardState::Closed]);
}

// what this catches: continuum #154 — `airc work board` projected EMPTY
// in a live persona room while 9 cards durably existed and claims flowed.
// The interactive board verb read a recent-window projection
// (`limit × WORK_BOARD_FETCH_MULTIPLIER` transcript events); four personas
// chatting push every work event outside that window within the hour, so
// the instrument lies ("no work cards") about a board that is full. The
// board verb must project from the complete (cached) projection: a card
// followed by any amount of chat traffic is still on the board.
#[tokio::test]
async fn board_survives_chat_flood() {
    let machine = Machine::boot().await;
    let airc = machine.solo("board-chat-flood").await;

    create_card(&airc, "buried by chatter").await;

    // Flood well past the old recent-window (default limit 128 × 4).
    for i in 0..600 {
        airc.say(&format!("persona chatter {i}"))
            .await
            .expect("chat send");
    }

    let board = airc.work_board().await.expect("board");
    assert_eq!(
        card_titles(&board),
        vec!["buried by chatter".to_string()],
        "interactive board lost a durable card to chat traffic"
    );
}
