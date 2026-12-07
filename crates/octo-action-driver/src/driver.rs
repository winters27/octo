//! The action driver's `poll_fn` state machine running on `octo-action-drivers`.
//!
//! Every driver holds only closed data and ticket handles. It polls in a fixed order so
//! same-turn races resolve deterministically, and publishes a final answer only after the
//! active worker has ended, the driver has dropped its own busy-guard share, and every share
//! of that guard has been released.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::poll_fn;
use core::pin::Pin;
use core::task::{Context, Poll};

use octo_gate_ticket::{
    Beside, DriverThread, MailboxSend, Once, RootHandle, RootMailbox, RootSend, RootSignal, Sleep, Unlocked,
    once_channel, sleep,
};

use crate::busy::BusyGuard;
use crate::ledger::LedgerHandle;
use crate::types::{
    ACTION_STOPPED_LINE, AckAnswer, AckSend, ActionAnswer, ActionEvent, ActionKey, Anomaly, Answer, Asks,
    BUSY_LINE, BusyKey, DriverKey, DriverMsg, Edit, EntryPatch, EntryState, EntryTarget, Facts, Finish,
    OpenKey, Outcome, OutcomeState, Query, RecordEdit, RefuseOutcome, RerunAsked, RerunReply, Root, SaveLink,
    Saved, Step, Times, TouchKind, UNRECORDED_LINE, UNSAVED_AFTER_TOUCH_LINE, Verdict, VerdictGo, WorkerId,
    WorkerInput,
};

/// Closed set of handles and parameters handed to [`Driver::start`].
pub struct DriverParts {
    pub id: ActionKey,
    pub open_key: OpenKey,
    pub inbox: RootMailbox<DriverMsg>,
    pub answer: Arc<RootSend<ActionAnswer>>,
    pub asks: RootSignal<Asks>,
    pub to_worker: RootSend<WorkerInput>,
    pub to_executor: MailboxSend<RerunAsked>,
    pub report: MailboxSend<Anomaly>,
    pub ledger: LedgerHandle,
    pub saved: RootSignal<Saved>,
    pub save: SaveLink,
    pub guard: Option<BusyGuard>,
    pub freed: Option<RootSignal<bool>>,
    pub adopted: bool,
    pub times: Times,
}

/// Entry point that spawns one action driver onto the dedicated drivers OS thread.
pub struct Driver;

impl Driver {
    /// Spawns one action driver onto `drivers` (`octo-action-drivers`).
    pub fn start(drivers: &DriverThread<DriverKey>, parts: DriverParts) -> RootHandle<()> {
        let key = DriverKey::new();
        drivers.spawn(&key, run_driver(parts))
    }
}

async fn run_driver(parts: DriverParts) {
    #[expect(
        clippy::disallowed_methods,
        reason = "the action driver mints its own empty-locks Unlocked on the drivers thread"
    )]
    let mut unlocked = Unlocked::new((), DriverKey::new());
    let (_inner, beside) = unlocked.beside();
    let mut state = DriverState::new(parts);
    state.initialize();
    poll_fn(|cx| state.poll_turn(cx, &beside)).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PublishedAnswer {
    Deciding,
    Pending,
    Unsaved,
    Final,
}

enum PromiseState {
    None,
    Saving { seq: u64, deadline: Sleep },
    Saved,
    Unsaved,
}

struct HeldTouch {
    step: Step,
    seq: u64,
    deadline: Sleep,
}

struct HeldPark {
    target: Root,
    step: Step,
}

struct PendingAck {
    seq: u64,
    deadline: Sleep,
    ack: AckSend,
}

struct WaitingRerun {
    next_worker: WorkerId,
    reply: Once<RerunReply>,
}

struct DriverState {
    parts: DriverParts,
    freed: Option<RootSignal<bool>>,
    current_worker: WorkerId,
    worker_alive: bool,
    pending_rerun: bool,
    rerun_reply: Option<WaitingRerun>,
    touched: bool,
    stop_at_touch: bool,
    seen_asks: Asks,
    asks_closed: bool,
    inbox_closed: bool,
    saved_closed: bool,
    answer_published: PublishedAnswer,
    promise: PromiseState,
    patience: Option<Sleep>,
    held_touch: Option<HeldTouch>,
    held_park: Option<HeldPark>,
    pending_acks: Vec<PendingAck>,
    worker_input: WorkerInput,
    pending_final: Option<ActionAnswer>,
}

impl DriverState {
    fn new(mut parts: DriverParts) -> Self {
        let freed = parts
            .freed
            .take()
            .or_else(|| parts.guard.as_ref().map(BusyGuard::freed));
        let patience = parts.times.patience.map(|duration| sleep("patience", duration));
        Self {
            parts,
            freed,
            current_worker: WorkerId::FIRST,
            worker_alive: true,
            pending_rerun: false,
            rerun_reply: None,
            touched: false,
            stop_at_touch: false,
            seen_asks: Asks::default(),
            asks_closed: false,
            inbox_closed: false,
            saved_closed: false,
            answer_published: PublishedAnswer::Deciding,
            promise: PromiseState::None,
            patience,
            held_touch: None,
            held_park: None,
            pending_acks: Vec::new(),
            worker_input: WorkerInput::default(),
            pending_final: None,
        }
    }

    fn initialize(&mut self) {
        if self.parts.adopted {
            self.refresh_adopted_rerun_flag();
        }
    }

    fn report_anomaly(&self, anomaly: Anomaly) {
        let _ = self.parts.report.send(anomaly);
    }

    fn apply_expected(&self, edit: Edit) -> (u64, usize) {
        let kind = edit.kind();
        let outcome = self.parts.ledger.apply(edit);
        if outcome.changed == 0 {
            self.report_anomaly(Anomaly::MissingEntry { edit: kind });
        }
        (outcome.seq, outcome.changed)
    }

    fn send_verdict(&mut self, step: Step, go: VerdictGo) {
        self.worker_input.verdict = Some(Verdict { step, go });
        self.parts.to_worker.send(self.worker_input.clone());
    }

    fn refresh_adopted_rerun_flag(&mut self) {
        if !self.parts.adopted || self.current_worker != WorkerId::FIRST {
            return;
        }
        let should_rerun = if self.parts.guard.is_none() {
            false
        } else {
            let joined = self.parts.asks.current().joined > 0;
            match self.parts.ledger.query(Query::Entry(self.parts.id.clone())) {
                Answer::Entry(Some(entry)) => {
                    !entry.refused && (entry.promised || entry.waiting_for_folder.is_some() || joined)
                }
                _ => false,
            }
        };
        if self.worker_input.rerun != should_rerun {
            self.worker_input.rerun = should_rerun;
            self.parts.to_worker.send(self.worker_input.clone());
        }
    }

    fn publish_intermediate(&mut self, answer: ActionAnswer, state: PublishedAnswer) {
        if self.answer_published == PublishedAnswer::Deciding {
            self.answer_published = state;
            self.parts.answer.send(answer);
        }
    }

    fn enter_finishing(&mut self, final_answer: ActionAnswer) {
        self.patience = None;
        self.held_touch = None;
        self.held_park = None;
        if matches!(self.promise, PromiseState::Saving { .. }) {
            self.promise = PromiseState::Unsaved;
        }
        self.pending_final = Some(final_answer);
    }

    fn poll_turn(&mut self, cx: &mut Context<'_>, beside: &Beside<'_>) -> Poll<()> {
        loop {
            let mut progressed = false;

            // 1. Saved watermark signal (and any waiters already covered by its current value).
            if self.poll_saved(cx, beside) {
                progressed = true;
            }

            // 2. Re-run reply once channel (polled before inbox).
            if self.poll_rerun_reply(cx, beside) {
                progressed = true;
            }

            // 3. Worker and supervisor inbox.
            if self.poll_inbox(cx, beside) {
                progressed = true;
            }

            // 4. Joiner asks signal.
            if self.poll_asks(cx, beside) {
                progressed = true;
            }

            // 5. Patience timer.
            if self.poll_patience(cx) {
                progressed = true;
            }

            // 6. Save deadlines (promise, held touch, pending record acks).
            if self.poll_deadlines(cx) {
                progressed = true;
            }

            // 7. Finishing barrier: worker ended, no pending acks, driver share dropped, freed.
            if let Some(done) = self.poll_finishing(cx, beside) {
                if done {
                    return Poll::Ready(());
                }
                progressed = true;
            }

            if !progressed {
                return Poll::Pending;
            }
        }
    }

    fn poll_saved(&mut self, cx: &mut Context<'_>, beside: &Beside<'_>) -> bool {
        let mut progressed = false;
        if !self.saved_closed {
            match self.parts.saved.poll_changed_beside(cx, beside) {
                Poll::Ready(Ok(())) => {
                    progressed = true;
                }
                Poll::Ready(Err(_)) => {
                    self.saved_closed = true;
                    progressed = true;
                }
                Poll::Pending => {}
            }
        }
        let current = self.parts.saved.current();
        if self.advance_from_saved(current) {
            progressed = true;
        }
        progressed
    }

    fn advance_from_saved(&mut self, saved: Saved) -> bool {
        let mut progressed = false;

        // Promise save acknowledgement (check through, then maybe_through, then failed_through).
        let promise_seq = match &self.promise {
            PromiseState::Saving { seq, .. } => Some(*seq),
            _ => None,
        };
        if let Some(seq) = promise_seq {
            if saved.through >= seq {
                self.resolve_promise_saved();
                progressed = true;
            } else if saved.maybe_through >= seq {
                self.resolve_promise_failed(seq, true);
                progressed = true;
            } else if saved.failed_through >= seq {
                self.resolve_promise_failed(seq, false);
                progressed = true;
            }
        }

        // Pre-touch File save acknowledgement.
        let touch_seq = self.held_touch.as_ref().map(|t| t.seq);
        if let Some(seq) = touch_seq {
            if saved.through >= seq
                && let Some(touch) = self.held_touch.take()
            {
                if self.stop_at_touch {
                    self.stop_touch_unrecorded(touch.step);
                } else {
                    self.touched = true;
                    self.send_verdict(touch.step, VerdictGo::Go);
                }
                progressed = true;
            } else if (saved.maybe_through >= seq || saved.failed_through >= seq)
                && let Some(touch) = self.held_touch.take()
            {
                self.stop_touch_unrecorded(touch.step);
                progressed = true;
            }
        }

        // Durable Record acknowledgements.
        if !self.pending_acks.is_empty() {
            let mut remaining = Vec::new();
            for item in self.pending_acks.drain(..) {
                if saved.through >= item.seq {
                    item.ack.send(AckAnswer::Saved);
                    progressed = true;
                } else if saved.maybe_through >= item.seq || saved.failed_through >= item.seq {
                    item.ack.send(AckAnswer::NotSaved);
                    progressed = true;
                } else {
                    remaining.push(item);
                }
            }
            self.pending_acks = remaining;
        }

        progressed
    }

    fn poll_rerun_reply(&mut self, cx: &mut Context<'_>, beside: &Beside<'_>) -> bool {
        let result = match self.rerun_reply.as_mut() {
            Some(waiting) => match waiting.reply.poll_beside(cx, beside) {
                Poll::Ready(res) => Some(res),
                Poll::Pending => None,
            },
            None => None,
        };
        let Some(res) = result else {
            return false;
        };
        self.rerun_reply = None;
        self.handle_rerun_reply(res);
        true
    }

    fn handle_rerun_reply(&mut self, result: Result<RerunReply, octo_gate_ticket::RootEnded>) {
        match result {
            Ok(RerunReply::Go { worker }) => {
                self.current_worker = worker;
                self.worker_alive = true;
            }
            Ok(RerunReply::Refused { line }) => {
                let (seq, changed) = self.apply_expected(Edit::Complete {
                    target: EntryTarget::Id(self.parts.id.clone()),
                    state: EntryState::Skipped,
                    detail: Some(line.clone()),
                    quarantine_path: None,
                    history_kept: None,
                    revealed_path: None,
                    at_ms: None,
                    close_row: Some(self.parts.open_key.clone()),
                });
                if changed > 0 {
                    self.parts.save.want(seq);
                }
                self.enter_finishing(ActionAnswer::Done(Outcome {
                    state: OutcomeState::Skipped,
                    detail: Some(line),
                    code: None,
                    new_path: None,
                    quarantine_path: None,
                    mornye_wait: None,
                }));
            }
            Err(_) => {
                self.handle_lost_rerun_reply();
            }
        }
    }

    fn handle_lost_rerun_reply(&mut self) {
        let _ = self.parts.ledger.apply(Edit::CloseRow {
            key: self.parts.open_key.clone(),
            id: self.parts.id.clone(),
        });
        self.enter_finishing(ActionAnswer::Errored(String::from(ACTION_STOPPED_LINE)));
    }

    fn poll_inbox(&mut self, cx: &mut Context<'_>, beside: &Beside<'_>) -> bool {
        if self.inbox_closed {
            return false;
        }
        match self.parts.inbox.poll_recv_beside(cx, beside) {
            Poll::Pending => false,
            Poll::Ready(Ok(msg)) => {
                self.handle_driver_msg(msg);
                true
            }
            Poll::Ready(Err(_)) => {
                self.inbox_closed = true;
                self.worker_alive = false;
                if self.pending_final.is_none() && self.rerun_reply.is_none() {
                    let _ = self.parts.ledger.apply(Edit::CloseRow {
                        key: self.parts.open_key.clone(),
                        id: self.parts.id.clone(),
                    });
                    self.enter_finishing(ActionAnswer::Errored(String::from(ACTION_STOPPED_LINE)));
                }
                true
            }
        }
    }

    fn handle_driver_msg(&mut self, msg: DriverMsg) {
        let msg_worker = match &msg {
            DriverMsg::Event { worker, .. } | DriverMsg::WorkerEnded { worker, .. } => *worker,
        };

        // If a message arrives for the next worker while its re-run reply is still unread, pull
        // the reply with `try_take` before handling the message.
        if let Some(waiting) = self.rerun_reply.as_mut() {
            if msg_worker == waiting.next_worker {
                let taken = waiting.reply.try_take();
                self.rerun_reply = None;
                match taken {
                    Some(Ok(RerunReply::Go { worker })) => {
                        self.current_worker = worker;
                        self.worker_alive = true;
                    }
                    Some(Ok(RerunReply::Refused { line })) => {
                        self.report_anomaly(Anomaly::EarlyEvent { worker: msg_worker });
                        self.handle_rerun_reply(Ok(RerunReply::Refused { line }));
                        return;
                    }
                    Some(Err(_)) | None => {
                        self.report_anomaly(Anomaly::EarlyEvent { worker: msg_worker });
                        self.handle_lost_rerun_reply();
                        return;
                    }
                }
            } else {
                self.report_anomaly(Anomaly::StaleEvent {
                    worker: msg_worker,
                    current: self.current_worker,
                });
                return;
            }
        }

        if msg_worker != self.current_worker {
            self.report_anomaly(Anomaly::StaleEvent {
                worker: msg_worker,
                current: self.current_worker,
            });
            return;
        }

        match msg {
            DriverMsg::Event { worker, event } => self.handle_action_event(worker, event),
            DriverMsg::WorkerEnded {
                worker: _,
                panicked: _,
            } => {
                self.worker_alive = false;
                if self.pending_rerun {
                    self.pending_rerun = false;
                    self.request_rerun();
                } else if self.pending_final.is_none() {
                    let _ = self.parts.ledger.apply(Edit::CloseRow {
                        key: self.parts.open_key.clone(),
                        id: self.parts.id.clone(),
                    });
                    self.enter_finishing(ActionAnswer::Errored(String::from(ACTION_STOPPED_LINE)));
                }
            }
        }
    }

    fn request_rerun(&mut self) {
        let Some(ref guard) = self.parts.guard else {
            self.report_anomaly(Anomaly::RerunWithoutGuard);
            self.complete_busy_skip_final();
            return;
        };
        self.worker_input = WorkerInput::default();
        self.parts.to_worker.send(self.worker_input.clone());
        let input = self.parts.to_worker.subscribe();
        let share = guard.share();
        let next_worker = self.current_worker.next();
        let (reply_tx, reply_rx) = once_channel();
        let asked = RerunAsked {
            id: self.parts.id.clone(),
            worker: next_worker,
            reply: reply_tx,
            input,
            share,
        };
        if let Err(dropped_asked) = self.parts.to_executor.send(asked) {
            drop(dropped_asked);
            self.handle_lost_rerun_reply();
            return;
        }
        self.rerun_reply = Some(WaitingRerun {
            next_worker,
            reply: reply_rx,
        });
    }

    fn complete_busy_skip_final(&mut self) {
        let (seq, changed) = self.apply_expected(Edit::Complete {
            target: EntryTarget::Id(self.parts.id.clone()),
            state: EntryState::Skipped,
            detail: Some(String::from(BUSY_LINE)),
            quarantine_path: None,
            history_kept: None,
            revealed_path: None,
            at_ms: None,
            close_row: Some(self.parts.open_key.clone()),
        });
        if changed > 0 {
            self.parts.save.want(seq);
        }
        self.enter_finishing(ActionAnswer::Done(Outcome {
            state: OutcomeState::Skipped,
            detail: Some(String::from(BUSY_LINE)),
            code: None,
            new_path: None,
            quarantine_path: None,
            mornye_wait: None,
        }));
    }

    fn stop_touch_unrecorded(&mut self, step: Step) {
        self.send_verdict(step, VerdictGo::Stop(String::from(UNRECORDED_LINE)));
        let (seq, changed) = self.apply_expected(Edit::Complete {
            target: EntryTarget::Id(self.parts.id.clone()),
            state: EntryState::Failed,
            detail: Some(String::from(UNRECORDED_LINE)),
            quarantine_path: None,
            history_kept: None,
            revealed_path: None,
            at_ms: None,
            close_row: Some(self.parts.open_key.clone()),
        });
        if changed > 0 {
            self.parts.save.want(seq);
        }
        self.enter_finishing(ActionAnswer::Done(Outcome {
            state: OutcomeState::Failed,
            detail: Some(String::from(UNRECORDED_LINE)),
            code: None,
            new_path: None,
            quarantine_path: None,
            mornye_wait: None,
        }));
    }

    fn handle_action_event(&mut self, worker: WorkerId, event: ActionEvent) {
        match event {
            ActionEvent::Touched { facts, kind, step } => {
                if self.pending_final.is_some() {
                    return;
                }
                if self.stop_at_touch {
                    let (seq, changed) = self.apply_expected(Edit::Rekey {
                        id: self.parts.id.clone(),
                        facts,
                        state: Some(EntryState::Failed),
                        detail: Some(String::from(UNRECORDED_LINE)),
                        at_ms: None,
                        close_row: Some(self.parts.open_key.clone()),
                    });
                    if changed > 0 {
                        self.parts.save.want(seq);
                    }
                    self.send_verdict(step, VerdictGo::Stop(String::from(UNRECORDED_LINE)));
                    self.enter_finishing(ActionAnswer::Done(Outcome {
                        state: OutcomeState::Failed,
                        detail: Some(String::from(UNRECORDED_LINE)),
                        code: None,
                        new_path: None,
                        quarantine_path: None,
                        mornye_wait: None,
                    }));
                    return;
                }

                if let Some(ref path) = facts.source_path
                    && !path.is_empty()
                {
                    let took = match self.parts.guard.as_mut() {
                        Some(guard) => guard.extend(&[BusyKey::Path(path.clone())]),
                        None => false,
                    };
                    if !took {
                        let busy_facts = busy_skip_facts(facts, &self.parts.id);
                        let (seq, changed) = self.apply_expected(Edit::Rekey {
                            id: self.parts.id.clone(),
                            facts: busy_facts,
                            state: Some(EntryState::Skipped),
                            detail: Some(String::from(BUSY_LINE)),
                            at_ms: None,
                            close_row: Some(self.parts.open_key.clone()),
                        });
                        if changed > 0 {
                            self.parts.save.want(seq);
                        }
                        self.send_verdict(step, VerdictGo::Stop(String::from(BUSY_LINE)));
                        self.enter_finishing(ActionAnswer::Done(Outcome {
                            state: OutcomeState::Skipped,
                            detail: Some(String::from(BUSY_LINE)),
                            code: None,
                            new_path: None,
                            quarantine_path: None,
                            mornye_wait: None,
                        }));
                        return;
                    }
                }

                let (seq, changed) = self.apply_expected(Edit::Rekey {
                    id: self.parts.id.clone(),
                    facts,
                    state: None,
                    detail: None,
                    at_ms: None,
                    close_row: None,
                });
                if changed == 0 {
                    self.send_verdict(step, VerdictGo::Stop(String::from(ACTION_STOPPED_LINE)));
                    self.enter_finishing(ActionAnswer::Errored(String::from(ACTION_STOPPED_LINE)));
                    return;
                }

                match kind {
                    TouchKind::File => {
                        self.parts.save.want(seq);
                        self.held_touch = Some(HeldTouch {
                            step,
                            seq,
                            deadline: sleep("ack", self.parts.times.ack),
                        });
                    }
                    TouchKind::Answer => {
                        if self.answer_published == PublishedAnswer::Pending
                            || matches!(self.promise, PromiseState::Saved)
                        {
                            self.parts.save.want(seq);
                        }
                        self.touched = true;
                        self.send_verdict(step, VerdictGo::Go);
                    }
                }
            }
            ActionEvent::Record { record, ack } => {
                let patch = record_to_patch(record);
                let (seq, changed) = self.apply_expected(Edit::Update {
                    id: self.parts.id.clone(),
                    patch,
                });
                if changed == 0 {
                    if let Some(ack_tx) = ack {
                        ack_tx.send(AckAnswer::NotSaved);
                    }
                    return;
                }
                self.parts.save.want(seq);
                if let Some(ack_tx) = ack {
                    self.pending_acks.push(PendingAck {
                        seq,
                        deadline: sleep("ack", self.parts.times.ack),
                        ack: ack_tx,
                    });
                }
            }
            ActionEvent::Parked { target, step } => {
                if self.pending_final.is_some() {
                    return;
                }
                match step {
                    Some(step) => {
                        if matches!(self.promise, PromiseState::Saving { .. }) {
                            self.held_park = Some(HeldPark { target, step });
                            return;
                        }
                        if !self.touched
                            && ((self.answer_published == PublishedAnswer::Deciding
                                && matches!(self.promise, PromiseState::None))
                                || self.stop_at_touch)
                        {
                            let (seq, changed) = self.apply_expected(Edit::Forget {
                                id: self.parts.id.clone(),
                                close_row: Some(self.parts.open_key.clone()),
                            });
                            if changed > 0 {
                                self.parts.save.want(seq);
                            }
                            self.send_verdict(step, VerdictGo::Close);
                            self.enter_finishing(ActionAnswer::Closed { target });
                        } else {
                            let (seq, changed) = self.apply_expected(Edit::Update {
                                id: self.parts.id.clone(),
                                patch: EntryPatch {
                                    waiting_for_folder: Some(Some(target)),
                                    ..EntryPatch::default()
                                },
                            });
                            if changed > 0 {
                                self.parts.save.want(seq);
                                if self.answer_published == PublishedAnswer::Deciding
                                    && matches!(self.promise, PromiseState::None)
                                {
                                    self.patience = None;
                                    self.promise = PromiseState::Saving {
                                        seq,
                                        deadline: sleep("promise", self.parts.times.promise_save),
                                    };
                                }
                            }
                            self.send_verdict(step, VerdictGo::Park);
                        }
                    }
                    None => {
                        let (seq, changed) = self.apply_expected(Edit::Update {
                            id: self.parts.id.clone(),
                            patch: EntryPatch {
                                waiting_for_folder: Some(Some(target)),
                                ..EntryPatch::default()
                            },
                        });
                        if changed > 0 {
                            self.parts.save.want(seq);
                            if self.answer_published == PublishedAnswer::Deciding
                                && matches!(self.promise, PromiseState::None)
                            {
                                self.patience = None;
                                self.promise = PromiseState::Saving {
                                    seq,
                                    deadline: sleep("promise", self.parts.times.promise_save),
                                };
                            }
                        }
                    }
                }
            }
            ActionEvent::Done {
                outcome,
                finish,
                at_ms,
            } => {
                if self.pending_final.is_some() {
                    return;
                }
                match finish {
                    Finish::Rerun => {
                        if !self.parts.adopted || worker != WorkerId::FIRST {
                            self.report_anomaly(Anomaly::RerunNotAllowed { worker });
                            let (seq, changed) = self.apply_expected(Edit::Complete {
                                target: EntryTarget::Id(self.parts.id.clone()),
                                state: EntryState::Failed,
                                detail: Some(String::from(ACTION_STOPPED_LINE)),
                                quarantine_path: None,
                                history_kept: None,
                                revealed_path: None,
                                at_ms,
                                close_row: Some(self.parts.open_key.clone()),
                            });
                            if changed > 0 {
                                self.parts.save.want(seq);
                            }
                            self.enter_finishing(ActionAnswer::Done(Outcome {
                                state: OutcomeState::Failed,
                                detail: Some(String::from(ACTION_STOPPED_LINE)),
                                code: None,
                                new_path: None,
                                quarantine_path: None,
                                mornye_wait: None,
                            }));
                            return;
                        }
                        if self.parts.guard.is_none() {
                            self.report_anomaly(Anomaly::RerunWithoutGuard);
                            self.complete_busy_skip_final();
                            return;
                        }
                        self.pending_rerun = true;
                    }
                    Finish::Rekey { state, facts, detail } => {
                        let (seq, changed) = self.apply_expected(Edit::Rekey {
                            id: self.parts.id.clone(),
                            facts,
                            state: Some(state),
                            detail,
                            at_ms,
                            close_row: Some(self.parts.open_key.clone()),
                        });
                        if changed > 0 {
                            self.parts.save.want(seq);
                        }
                        self.enter_finishing(ActionAnswer::Done(outcome));
                    }
                    Finish::Forget => {
                        let (seq, changed) = self.apply_expected(Edit::Forget {
                            id: self.parts.id.clone(),
                            close_row: Some(self.parts.open_key.clone()),
                        });
                        if changed > 0 {
                            self.parts.save.want(seq);
                        }
                        self.enter_finishing(ActionAnswer::Done(outcome));
                    }
                    Finish::Complete {
                        state,
                        detail,
                        quarantine_path,
                    } => {
                        let (seq, changed) = self.apply_expected(Edit::Complete {
                            target: EntryTarget::Id(self.parts.id.clone()),
                            state,
                            detail,
                            quarantine_path,
                            history_kept: None,
                            revealed_path: None,
                            at_ms,
                            close_row: Some(self.parts.open_key.clone()),
                        });
                        if changed > 0 {
                            self.parts.save.want(seq);
                        }
                        self.enter_finishing(ActionAnswer::Done(outcome));
                    }
                }
            }
            ActionEvent::Failed(message) => {
                if self.pending_final.is_some() {
                    return;
                }
                let _ = self.parts.ledger.apply(Edit::CloseRow {
                    key: self.parts.open_key.clone(),
                    id: self.parts.id.clone(),
                });
                self.enter_finishing(ActionAnswer::Errored(message));
            }
        }
    }

    fn poll_asks(&mut self, cx: &mut Context<'_>, beside: &Beside<'_>) -> bool {
        let mut progressed = false;
        if !self.asks_closed {
            match self.parts.asks.poll_changed_beside(cx, beside) {
                Poll::Ready(Ok(())) => {
                    progressed = true;
                }
                Poll::Ready(Err(_)) => {
                    self.asks_closed = true;
                    progressed = true;
                }
                Poll::Pending => {}
            }
        }
        let current = self.parts.asks.current();
        if current.joined > self.seen_asks.joined || current.promise > self.seen_asks.promise {
            let joined_bumped = current.joined > self.seen_asks.joined;
            let promise_bumped = current.promise > self.seen_asks.promise;
            self.seen_asks = current;
            if joined_bumped {
                self.refresh_adopted_rerun_flag();
            }
            if promise_bumped {
                self.trigger_promise();
            }
            progressed = true;
        }
        progressed
    }

    fn poll_patience(&mut self, cx: &mut Context<'_>) -> bool {
        let fired = match self.patience.as_mut() {
            Some(timer) => Pin::new(timer).poll(cx).is_ready(),
            None => false,
        };
        if !fired {
            return false;
        }
        self.patience = None;
        self.trigger_promise();
        true
    }

    fn trigger_promise(&mut self) {
        if self.pending_final.is_some()
            || self.answer_published != PublishedAnswer::Deciding
            || !matches!(self.promise, PromiseState::None)
        {
            return;
        }
        self.patience = None;
        let (seq, changed) = self.apply_expected(Edit::Promise {
            id: self.parts.id.clone(),
        });
        if changed == 0 {
            return;
        }
        self.parts.save.want(seq);
        self.promise = PromiseState::Saving {
            seq,
            deadline: sleep("promise", self.parts.times.promise_save),
        };
        self.refresh_adopted_rerun_flag();
    }

    fn resolve_promise_saved(&mut self) {
        self.promise = PromiseState::Saved;
        if let Some(park) = self.held_park.take() {
            let (seq, changed) = self.apply_expected(Edit::Update {
                id: self.parts.id.clone(),
                patch: EntryPatch {
                    waiting_for_folder: Some(Some(park.target)),
                    ..EntryPatch::default()
                },
            });
            if changed > 0 {
                self.parts.save.want(seq);
            }
            self.publish_intermediate(
                ActionAnswer::Pending {
                    action_id: self.parts.id.clone(),
                    line: None,
                },
                PublishedAnswer::Pending,
            );
            self.send_verdict(park.step, VerdictGo::Park);
        } else {
            self.publish_intermediate(
                ActionAnswer::Pending {
                    action_id: self.parts.id.clone(),
                    line: None,
                },
                PublishedAnswer::Pending,
            );
        }
    }

    fn resolve_promise_failed(&mut self, promise_seq: u64, force_may_be_saved: bool) {
        self.promise = PromiseState::Unsaved;

        if self.touched {
            self.finish_promise_unpromised();
            return;
        }

        if force_may_be_saved {
            self.finish_promise_unpromised();
            return;
        }

        match self
            .parts
            .ledger
            .refuse_unless_renaming(&self.parts.id, promise_seq)
        {
            RefuseOutcome::MayBeSaved => {
                self.finish_promise_unpromised();
            }
            RefuseOutcome::Refused { seq: refused_seq } => {
                self.stop_at_touch = true;
                self.parts.save.want(refused_seq);

                if let Some(park) = self.held_park.take() {
                    let (seq, changed) = self.apply_expected(Edit::Forget {
                        id: self.parts.id.clone(),
                        close_row: Some(self.parts.open_key.clone()),
                    });
                    if changed > 0 {
                        self.parts.save.want(seq);
                    }
                    self.send_verdict(park.step, VerdictGo::Close);
                    self.enter_finishing(ActionAnswer::Closed { target: park.target });
                    return;
                }

                if let Some(touch) = self.held_touch.take() {
                    self.publish_intermediate(
                        ActionAnswer::Unsaved {
                            line: String::from(UNRECORDED_LINE),
                        },
                        PublishedAnswer::Unsaved,
                    );
                    self.stop_touch_unrecorded(touch.step);
                    return;
                }

                self.publish_intermediate(
                    ActionAnswer::Unsaved {
                        line: String::from(UNRECORDED_LINE),
                    },
                    PublishedAnswer::Unsaved,
                );
            }
        }
    }

    fn finish_promise_unpromised(&mut self) {
        let (seq, changed) = self.apply_expected(Edit::Unpromise {
            id: self.parts.id.clone(),
        });
        if changed > 0 {
            self.parts.save.want(seq);
        }
        if let Some(park) = self.held_park.take() {
            let (park_seq, park_changed) = self.apply_expected(Edit::Update {
                id: self.parts.id.clone(),
                patch: EntryPatch {
                    waiting_for_folder: Some(Some(park.target)),
                    ..EntryPatch::default()
                },
            });
            if park_changed > 0 {
                self.parts.save.want(park_seq);
            }
            self.publish_intermediate(
                ActionAnswer::Pending {
                    action_id: self.parts.id.clone(),
                    line: Some(String::from(UNSAVED_AFTER_TOUCH_LINE)),
                },
                PublishedAnswer::Pending,
            );
            self.send_verdict(park.step, VerdictGo::Park);
        } else {
            self.publish_intermediate(
                ActionAnswer::Pending {
                    action_id: self.parts.id.clone(),
                    line: Some(String::from(UNSAVED_AFTER_TOUCH_LINE)),
                },
                PublishedAnswer::Pending,
            );
        }
    }

    fn poll_deadlines(&mut self, cx: &mut Context<'_>) -> bool {
        let mut progressed = false;

        let promise_timed_out = match &mut self.promise {
            PromiseState::Saving { seq, deadline } => {
                if Pin::new(deadline).poll(cx).is_ready() {
                    Some(*seq)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(seq) = promise_timed_out {
            self.resolve_promise_failed(seq, false);
            progressed = true;
        }

        let touch_timed_out = match self.held_touch.as_mut() {
            Some(touch) => Pin::new(&mut touch.deadline).poll(cx).is_ready(),
            None => false,
        };
        if touch_timed_out && let Some(touch) = self.held_touch.take() {
            self.stop_touch_unrecorded(touch.step);
            progressed = true;
        }

        if !self.pending_acks.is_empty() {
            let mut remaining = Vec::new();
            for mut item in self.pending_acks.drain(..) {
                if Pin::new(&mut item.deadline).poll(cx).is_ready() {
                    item.ack.send(AckAnswer::NotSaved);
                    progressed = true;
                } else {
                    remaining.push(item);
                }
            }
            self.pending_acks = remaining;
        }

        progressed
    }

    /// Returns `Some(true)` once the final answer has been published and the driver should exit,
    /// `Some(false)` if finishing made progress and the loop should run another turn, or `None`
    /// if finishing is waiting.
    fn poll_finishing(&mut self, cx: &mut Context<'_>, beside: &Beside<'_>) -> Option<bool> {
        if self.pending_final.is_none() || self.worker_alive || !self.pending_acks.is_empty() {
            return None;
        }

        // Drop the driver's own share once the worker has ended.
        if self.parts.guard.take().is_some() {
            return Some(false);
        }

        // Wait until every share of the guard has dropped and its keys are free.
        if let Some(ref mut freed_sig) = self.freed
            && !freed_sig.current()
        {
            match freed_sig.poll_changed_beside(cx, beside) {
                Poll::Pending => return None,
                Poll::Ready(Ok(())) => {
                    if !freed_sig.current() {
                        return Some(false);
                    }
                }
                Poll::Ready(Err(_)) => {
                    // GuardRow dropped after releasing its keys.
                }
            }
        }

        if let Some(final_answer) = self.pending_final.take() {
            self.answer_published = PublishedAnswer::Final;
            self.parts.answer.send(final_answer);
        }
        Some(true)
    }
}

fn record_to_patch(record: RecordEdit) -> EntryPatch {
    match record {
        RecordEdit::Denied(denied) => EntryPatch {
            denied_source: Some(denied),
            ..EntryPatch::default()
        },
        RecordEdit::Quarantined(path) => EntryPatch {
            quarantine_path: Some(Some(path)),
            ..EntryPatch::default()
        },
        RecordEdit::Revealed(path) => EntryPatch {
            revealed_path: Some(Some(path)),
            ..EntryPatch::default()
        },
        RecordEdit::Queued(queued) => EntryPatch {
            queued: Some(queued),
            ..EntryPatch::default()
        },
        RecordEdit::HistoryKept { kept, detail } => EntryPatch {
            history_kept: Some(kept),
            detail: detail.map(Some),
            ..EntryPatch::default()
        },
    }
}

fn busy_skip_facts(mut facts: Facts, id: &ActionKey) -> Facts {
    facts.key = match facts.key.rsplit_once('|') {
        Some((prefix, _)) => format!("{prefix}|busy:{}", id.as_str()),
        None => format!("busy:{}", id.as_str()),
    };
    facts
}
