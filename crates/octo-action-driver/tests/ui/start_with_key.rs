use core::time::Duration;
use std::sync::Arc;

use octo_action_driver::{
    ActionAnswer, ActionKey, ActionKind, Asks, Driver, DriverKey, DriverParts, LedgerHandle, OpenKey,
    SaveLink, Saved, Times, WorkerInput,
};
use octo_gate_ticket::{DriverThread, RootSend, root_channel, root_mailbox, want_channel};

fn main() {
    let drivers = DriverThread::<DriverKey>::start().unwrap();
    let (_inbox_tx, inbox) = root_mailbox();
    let (answer_tx, _answer_rx) = root_channel(ActionAnswer::Deciding);
    let asks = RootSend::new(Asks::default()).subscribe();
    let (to_worker, _worker_rx) = root_channel(WorkerInput::default());
    let (to_executor, _exec_rx) = root_mailbox();
    let (report, _report_rx) = root_mailbox();
    let (_saved_tx, saved) = root_channel(Saved::default());
    let (want_tx, _want_rx) = want_channel();

    let _handle = Driver::start(
        &drivers,
        DriverParts {
            id: ActionKey::new("act-1".to_string()),
            open_key: OpenKey {
                action: ActionKind::Delete,
                navidrome_id: "song-1".to_string(),
                picked_id: None,
                anyway: None,
                only_source: None,
            },
            inbox,
            answer: Arc::new(answer_tx),
            asks,
            to_worker,
            to_executor,
            report,
            ledger: LedgerHandle::new(),
            saved,
            save: SaveLink::Flusher(want_tx),
            guard: None,
            freed: None,
            adopted: false,
            times: Times {
                patience: Some(Duration::from_millis(20_000)),
                promise_save: Duration::from_millis(5_000),
                ack: Duration::from_millis(60_000),
            },
        },
    );
    drivers.shutdown();
}
