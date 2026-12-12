//! Plays whose download waits until they have been listened to (DownloadOnPlayAfterSeconds).
//!
//! Each player may hold multiple waits (for preloaded, crossfaded, or queued songs). Players that
//! report playback (OpenSubsonic `reportPlayback`) count real playing time: Octo apps mark their
//! stream requests with `octoBeats=1` and count only reported playing time; third-party reporters
//! count while in `playing` state; players that never report keep the timer from the first byte.

use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
#[allow(
    clippy::disallowed_types,
    reason = "a worker's wake for new work, awaited at its own top"
)]
use tokio::sync::Notify;
use tracing::info;

use octo_core::fingerprint::heart_gate::HeardRecord;

/// A finished scrobble this soon after the play started is a player scrobbling the skip, as
/// radio reads it.
pub const SKIP_WINDOW: Duration = Duration::from_secs(30);

/// Forward position slack added per report interval to cover jitter between clock and decoder.
pub const SLACK_MS: u64 = 2_000;

/// Maximum cap on credited wall time for a backward seek (`dpos < 0`) while beating.
const BACKWARD_SEEK_CAP_MS: f64 = 15_000.0;

/// Maximum concurrent waits kept per listener (work-bounded memory cap).
pub const MAX_WAITS_PER_LISTENER: usize = 8;

/// Maximum unmarked third-party reporter keys remembered in memory.
pub const MAX_REPORTING_KEYS: usize = 256;

/// OpenSubsonic `reportPlayback` states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportState {
    Starting,
    Playing,
    Paused,
    Stopped,
}

impl ReportState {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("starting") {
            Some(ReportState::Starting)
        } else if trimmed.eq_ignore_ascii_case("playing") {
            Some(ReportState::Playing)
        } else if trimmed.eq_ignore_ascii_case("paused") {
            Some(ReportState::Paused)
        } else if trimmed.eq_ignore_ascii_case("stopped") {
            Some(ReportState::Stopped)
        } else {
            None
        }
    }
}

/// Parses `playbackRate`, clamped to `0.25..=4.0`, defaulting to `1.0`.
pub fn parse_playback_rate(raw: Option<&str>) -> f64 {
    raw.and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|rate| rate.is_finite())
        .map(|rate| rate.clamp(0.25, 4.0))
        .unwrap_or(1.0)
}

/// Parses `positionMs` as a non-negative finite number truncated to `u64`.
/// Missing values default to `0` for `starting` and `stopped`, and are rejected for `playing`/`paused`.
pub fn parse_position_ms(raw: Option<&str>, state: ReportState) -> Option<u64> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return matches!(state, ReportState::Starting | ReportState::Stopped).then_some(0);
    };
    if let Ok(whole) = text.parse::<u64>() {
        return Some(whole);
    }
    let float = text.parse::<f64>().ok()?;
    if !float.is_finite() || float < 0.0 || float > u64::MAX as f64 {
        return None;
    }
    Some(float.trunc() as u64)
}

/// The clock the waits run on: tokio's own, or in tests one moved by hand.
#[derive(Clone)]
enum ListeningClock {
    Tokio(tokio::time::Instant),
    #[cfg(test)]
    Hand(Arc<tokio::sync::watch::Sender<Duration>>),
}

impl ListeningClock {
    fn now(&self) -> Duration {
        match self {
            ListeningClock::Tokio(origin) => origin.elapsed(),
            #[cfg(test)]
            ListeningClock::Hand(time) => *time.borrow(),
        }
    }

    async fn sleep_until(&self, at: Duration) {
        match self {
            ListeningClock::Tokio(origin) => tokio::time::sleep_until(*origin + at).await,
            #[cfg(test)]
            #[allow(
                clippy::disallowed_methods,
                reason = "test harness hold points; the test body holds no gate guard at these waits"
            )]
            ListeningClock::Hand(time) => {
                let mut moved = time.subscribe();
                let _ = moved.wait_for(|now| *now >= at).await;
            }
        }
    }
}

/// A clock a test moves by hand, in seconds or milliseconds.
#[cfg(test)]
#[derive(Clone)]
pub struct HandClock(Arc<tokio::sync::watch::Sender<Duration>>);

#[cfg(test)]
impl HandClock {
    pub fn advance(&self, seconds: u64) {
        self.0.send_modify(|now| *now += Duration::from_secs(seconds));
    }

    pub fn advance_ms(&self, millis: u64) {
        self.0.send_modify(|now| *now += Duration::from_millis(millis));
    }
}

#[derive(Debug, Clone, Copy)]
struct Reported {
    state: ReportState,
    position_ms: u64,
    at: Duration,
    rate: f64,
}

#[derive(Debug, Clone, Copy)]
enum Counting {
    Timer,
    Reports {
        heard_ms: u64,
        last: Option<Reported>,
        beats: bool,
    },
}

struct Waiting {
    id: u64,
    player: String,
    who: String,
    song: String,
    play: Option<String>,
    heard: Option<HeardRecord>,
    wait: Duration,
    started: Duration,
    counting: Counting,
    last_seq: u64,
    reported: bool,
    ready: bool,
    #[allow(
        clippy::disallowed_types,
        reason = "a worker's wake for new work, awaited at its own top"
    )]
    wake: Arc<Notify>,
}

#[derive(Default)]
struct State {
    waiting: Vec<Waiting>,
    reporting_keys: VecDeque<String>,
}

impl State {
    fn has_reporter(&self, player: &str) -> bool {
        self.reporting_keys.iter().any(|k| k == player)
    }

    fn record_reporter(&mut self, player: &str) {
        if player.trim().is_empty() {
            return;
        }
        if let Some(pos) = self.reporting_keys.iter().position(|k| k == player) {
            self.reporting_keys.remove(pos);
        }
        if self.reporting_keys.len() >= MAX_REPORTING_KEYS {
            self.reporting_keys.pop_front();
        }
        self.reporting_keys.push_back(player.to_string());
    }
}

/// The plays waiting to be listened to.
pub struct ListeningPlays {
    state: Mutex<State>,
    next: AtomicU64,
    next_seq: AtomicU64,
    clock: Mutex<ListeningClock>,
}

impl Default for ListeningPlays {
    fn default() -> Self {
        ListeningPlays {
            state: Mutex::new(State::default()),
            next: AtomicU64::new(1),
            next_seq: AtomicU64::new(1),
            clock: Mutex::new(ListeningClock::Tokio(tokio::time::Instant::now())),
        }
    }
}

enum TicketStep {
    Done(Option<Option<HeardRecord>>),
    WaitUntil(Duration),
    WaitWake,
}

/// One play's wait, awaited by the task that starts its download.
pub struct ListeningTicket {
    plays: Arc<ListeningPlays>,
    id: u64,
    #[allow(
        clippy::disallowed_types,
        reason = "a worker's wake for new work, awaited at its own top"
    )]
    wake: Arc<Notify>,
    clock: ListeningClock,
}

impl Drop for ListeningTicket {
    fn drop(&mut self) {
        let mut state = self.plays.state.lock();
        if let Some(pos) = state.waiting.iter().position(|w| w.id == self.id) {
            state.waiting.remove(pos);
        }
    }
}

impl ListeningTicket {
    /// Waits out the play. True when its download should start now; false when it was dropped.
    pub async fn listened(self) -> bool {
        self.listened_heard().await.is_some()
    }

    /// Waits out the play, returning `Some(heard)` (with the latest restart's `HeardRecord`) when
    /// the download should start now, or `None` when the wait was dropped.
    #[allow(
        clippy::disallowed_methods,
        reason = "a worker's own wake, awaited at its top holding nothing"
    )]
    pub async fn listened_heard(self) -> Option<Option<HeardRecord>> {
        loop {
            let step = {
                let mut state = self.plays.state.lock();
                let pos = state.waiting.iter().position(|w| w.id == self.id)?;
                let now = self.clock.now();
                let wait = &state.waiting[pos];
                if wait.ready {
                    let removed = state.waiting.remove(pos);
                    TicketStep::Done(Some(removed.heard))
                } else {
                    match wait.counting {
                        Counting::Timer => {
                            let deadline = wait.started.saturating_add(wait.wait);
                            if now >= deadline {
                                let removed = state.waiting.remove(pos);
                                TicketStep::Done(Some(removed.heard))
                            } else {
                                TicketStep::WaitUntil(deadline)
                            }
                        }
                        Counting::Reports {
                            beats: false,
                            heard_ms,
                            last: Some(last),
                        } if last.state == ReportState::Playing => {
                            let wait_ms = duration_ms(wait.wait);
                            let remaining = wait_ms.saturating_sub(heard_ms);
                            let delta_ms = (remaining as f64 / last.rate).ceil() as u64;
                            let deadline = last.at.saturating_add(Duration::from_millis(delta_ms));
                            if now >= deadline {
                                let removed = state.waiting.remove(pos);
                                TicketStep::Done(Some(removed.heard))
                            } else {
                                TicketStep::WaitUntil(deadline)
                            }
                        }
                        _ => TicketStep::WaitWake,
                    }
                }
            };
            match step {
                TicketStep::Done(outcome) => return outcome,
                TicketStep::WaitUntil(deadline) => {
                    tokio::select! {
                        () = self.clock.sleep_until(deadline) => {}
                        () = self.wake.notified() => {}
                    }
                }
                TicketStep::WaitWake => {
                    self.wake.notified().await;
                }
            }
        }
    }
}

fn duration_ms(d: Duration) -> u64 {
    d.as_millis().min(u64::MAX as u128) as u64
}

fn non_blank(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn who_from_player(player: &str) -> String {
    player.split('|').next().unwrap_or("").trim().to_lowercase()
}

impl ListeningPlays {
    /// Who is playing, on which device and in which app, as one key: the signed-in listener, the
    /// address the request came from and the app's `c`.
    pub fn player_key(who: &str, address: Option<IpAddr>, client: &str) -> String {
        format!(
            "{}|{}|{}",
            who.trim().to_lowercase(),
            address.map(|a| a.to_string()).unwrap_or_default(),
            client.trim().to_lowercase()
        )
    }

    /// Current time on the waits' clock (tokio or test `HandClock`).
    pub fn now(&self) -> Duration {
        self.clock.lock().now()
    }

    /// Monotonic arrival sequence number captured before any `.await` in `report_playback`.
    pub fn next_seq(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Whether any play waits; with none, nothing a player does needs looking at.
    pub fn is_empty(&self) -> bool {
        self.state.lock().waiting.is_empty()
    }

    /// The most recently held waiting song on `player`, if any.
    pub fn waiting_song(&self, player: &str) -> Option<String> {
        self.state
            .lock()
            .waiting
            .iter()
            .rev()
            .find(|w| w.player == player)
            .map(|w| w.song.clone())
    }

    /// Records `player` as an unmarked third-party client that sends `reportPlayback`.
    /// Marked (`octoBeats=1`) reports never call this so older apps sharing an IP keep timers.
    pub fn note_reporter(&self, player: &str) {
        self.state.lock().record_reporter(player);
    }

    /// Lock-only precheck for `report_playback`: whether a report could affect any wait.
    pub fn could_match(
        &self,
        song: &str,
        report_state: ReportState,
        play: Option<&str>,
        marked: bool,
    ) -> bool {
        let state = self.state.lock();
        if state.waiting.is_empty() {
            return false;
        }
        if state.waiting.iter().any(|w| w.song == song) {
            return true;
        }
        if !marked && play.is_none() && report_state == ReportState::Starting {
            return state.waiting.iter().any(|w| {
                !w.ready
                    && (matches!(w.counting, Counting::Timer)
                        || (matches!(w.counting, Counting::Reports { .. }) && w.play.is_none()))
            });
        }
        false
    }

    /// Starts a Timer-compatible wait for `song` on `player` (convenience wrapper for tests).
    pub fn hold(self: &Arc<Self>, player: &str, song: &str, wait: Duration) -> Option<ListeningTicket> {
        let who = who_from_player(player);
        self.hold_play(player, &who, song, None, None, wait, false)
    }

    /// Starts or refreshes a wait for `song` on `player`.
    /// Returns `None` when a not-ready wait for this song already exists on `player`, or across
    /// player keys with the same non-empty `(who, song, play)` token (Cast / network handoff).
    #[allow(clippy::too_many_arguments)]
    pub fn hold_play(
        self: &Arc<Self>,
        player: &str,
        who: &str,
        song: &str,
        play: Option<&str>,
        heard: Option<HeardRecord>,
        wait: Duration,
        octo_beats: bool,
    ) -> Option<ListeningTicket> {
        let clock = self.clock.lock().clone();
        let started = clock.now();
        let who_norm = who.trim().to_lowercase();
        let play_norm = non_blank(play);
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        #[allow(
            clippy::disallowed_types,
            clippy::disallowed_methods,
            reason = "a worker's wake for new work, awaited at its own top"
        )]
        let wake = Arc::new(Notify::new());
        #[allow(
            clippy::disallowed_types,
            reason = "a worker's wake for new work, awaited at its own top"
        )]
        let mut to_wake: Vec<Arc<Notify>> = Vec::new();
        {
            let mut state = self.state.lock();
            // Match an existing not-ready wait on the same (player, song), or cross-IP handoff
            // matching non-empty (who, song, Some(tok)).
            let existing = state.waiting.iter_mut().find(|w| {
                !w.ready
                    && ((w.player == player && w.song == song)
                        || (!who_norm.is_empty()
                            && play_norm.is_some()
                            && w.who == who_norm
                            && w.song == song
                            && w.play == play_norm))
            });
            if let Some(existing) = existing {
                if existing.player != player {
                    existing.player = player.to_string();
                }
                if let Some(new_tok) = play_norm
                    && existing.play.as_deref() != Some(new_tok.as_str())
                {
                    existing.play = Some(new_tok);
                    if let Counting::Reports { last, .. } = &mut existing.counting {
                        *last = None;
                    }
                }
                if heard.is_some() {
                    existing.heard = heard;
                }
                if octo_beats && !who_norm.is_empty() && matches!(existing.counting, Counting::Timer) {
                    existing.counting = Counting::Reports {
                        heard_ms: 0,
                        last: None,
                        beats: true,
                    };
                    existing.wake.notify_one();
                }
                return None;
            }

            let counting = if who_norm.is_empty() {
                Counting::Timer
            } else if octo_beats {
                Counting::Reports {
                    heard_ms: 0,
                    last: None,
                    beats: true,
                }
            } else if state.has_reporter(player) {
                Counting::Reports {
                    heard_ms: 0,
                    last: None,
                    beats: false,
                }
            } else {
                Counting::Timer
            };

            if matches!(counting, Counting::Timer) {
                let mut i = 0;
                while i < state.waiting.len() {
                    let drop_it = !state.waiting[i].ready
                        && state.waiting[i].player == player
                        && matches!(state.waiting[i].counting, Counting::Timer);
                    if drop_it {
                        let before = state.waiting.remove(i);
                        info!(
                            "Download on play: {} was not listened to long enough; another song started",
                            before.song
                        );
                        to_wake.push(before.wake);
                    } else {
                        i += 1;
                    }
                }
            }

            state.waiting.push(Waiting {
                id,
                player: player.to_string(),
                who: who_norm.clone(),
                song: song.to_string(),
                play: play_norm,
                heard,
                wait,
                started,
                counting,
                last_seq: 0,
                reported: false,
                ready: false,
                wake: Arc::clone(&wake),
            });

            if !who_norm.is_empty() {
                while state.waiting.iter().filter(|w| w.who == who_norm).count() > MAX_WAITS_PER_LISTENER {
                    let Some(oldest) = state.waiting.iter().position(|w| !w.ready && w.who == who_norm)
                    else {
                        break;
                    };
                    let evicted = state.waiting.remove(oldest);
                    info!(
                        "Download on play: {} dropped because {who_norm} reached the {MAX_WAITS_PER_LISTENER}-wait cap",
                        evicted.song
                    );
                    to_wake.push(evicted.wake);
                }
            }
        }
        for notify in to_wake {
            notify.notify_one();
        }
        Some(ListeningTicket {
            plays: Arc::clone(self),
            id,
            wake,
            clock,
        })
    }

    /// The player started `song` (a stream from its first byte without `octoBeats`, or a
    /// now-playing scrobble): not-ready Timer waits of other songs on `player` are dropped.
    pub fn started(&self, player: &str, song: &str) {
        #[allow(
            clippy::disallowed_types,
            reason = "a worker's wake for new work, awaited at its own top"
        )]
        let mut to_wake: Vec<Arc<Notify>> = Vec::new();
        {
            let mut state = self.state.lock();
            let mut i = 0;
            while i < state.waiting.len() {
                let drop_it = !state.waiting[i].ready
                    && state.waiting[i].player == player
                    && state.waiting[i].song != song
                    && matches!(state.waiting[i].counting, Counting::Timer);
                if drop_it {
                    let dropped = state.waiting.remove(i);
                    info!(
                        "Download on play: {} was not listened to long enough; {song} started",
                        dropped.song
                    );
                    to_wake.push(dropped.wake);
                } else {
                    i += 1;
                }
            }
        }
        for notify in to_wake {
            notify.notify_one();
        }
    }

    /// The player scrobbled `song`, `finished` or as now playing. A finish within
    /// [`SKIP_WINDOW`] of the play's start is a skip and drops not-ready waits; a later one marks
    /// matching waits ready at once.
    pub fn scrobbled(&self, player: &str, song: &str, finished: bool) {
        if !finished {
            self.started(player, song);
            return;
        }
        let now = self.clock.lock().now();
        #[allow(
            clippy::disallowed_types,
            reason = "a worker's wake for new work, awaited at its own top"
        )]
        let mut to_wake: Vec<Arc<Notify>> = Vec::new();
        {
            let mut state = self.state.lock();
            let mut i = 0;
            while i < state.waiting.len() {
                let matches = state.waiting[i].player == player && state.waiting[i].song == song;
                if !matches {
                    i += 1;
                    continue;
                }
                if state.waiting[i].ready {
                    i += 1;
                    continue;
                }
                if now.saturating_sub(state.waiting[i].started) < SKIP_WINDOW {
                    let dropped = state.waiting.remove(i);
                    info!("Download on play: {song} was skipped");
                    to_wake.push(dropped.wake);
                } else {
                    state.waiting[i].ready = true;
                    to_wake.push(Arc::clone(&state.waiting[i].wake));
                    i += 1;
                }
            }
        }
        for notify in to_wake {
            notify.notify_one();
        }
    }

    /// Processes one `reportPlayback` event. Returns `true` iff it matched a wait that is still
    /// actively counting (`!ready`) after applying the report (`octoListening`).
    #[allow(clippy::too_many_arguments)]
    pub fn reported(
        &self,
        player: &str,
        who: &str,
        song: &str,
        report_state: ReportState,
        position_ms: u64,
        rate: f64,
        play: Option<&str>,
        marked: bool,
        now: Duration,
        seq: u64,
    ) -> bool {
        let who_norm = who.trim().to_lowercase();
        let play_norm = non_blank(play);
        let rate = if rate.is_finite() {
            rate.clamp(0.25, 4.0)
        } else {
            1.0
        };
        #[allow(
            clippy::disallowed_types,
            reason = "a worker's wake for new work, awaited at its own top"
        )]
        let mut to_wake: Vec<Arc<Notify>> = Vec::new();
        let active = {
            let mut state = self.state.lock();

            // Unmarked, token-less `starting` report of another song on key K drops not-ready
            // Timer waits and token-less Reports waits on K whose `last_seq <= seq`.
            if !marked && play_norm.is_none() && report_state == ReportState::Starting {
                let mut i = 0;
                while i < state.waiting.len() {
                    let w = &state.waiting[i];
                    let drop_it = !w.ready
                        && w.player == player
                        && w.song != song
                        && w.last_seq <= seq
                        && (matches!(w.counting, Counting::Timer)
                            || (matches!(w.counting, Counting::Reports { .. }) && w.play.is_none()));
                    if drop_it {
                        let dropped = state.waiting.remove(i);
                        info!(
                            "Download on play: {} ended by starting report of {song}",
                            dropped.song
                        );
                        to_wake.push(dropped.wake);
                    } else {
                        i += 1;
                    }
                }
            }

            // Locate matching not-ready wait.
            let matched_idx =
                find_matching_wait(&state.waiting, player, &who_norm, song, play_norm.as_deref());
            let Some(idx) = matched_idx else {
                drop(state);
                for notify in to_wake {
                    notify.notify_one();
                }
                return false;
            };

            let w = &mut state.waiting[idx];
            // Stale arrival guard: ignore out-of-order requests without mutating state.
            let stale = seq < w.last_seq
                || match w.counting {
                    Counting::Reports { last: Some(l), .. } => now < l.at,
                    _ => false,
                };
            if stale {
                let still_active = !w.ready;
                drop(state);
                for notify in to_wake {
                    notify.notify_one();
                }
                return still_active;
            }

            w.reported = true;
            let upgraded_from_timer = matches!(w.counting, Counting::Timer);
            if upgraded_from_timer {
                w.counting = Counting::Reports {
                    heard_ms: 0,
                    last: None,
                    beats: marked,
                };
            }

            let wait_ms = duration_ms(w.wait);
            let (reached, is_beats) = match &mut w.counting {
                Counting::Reports {
                    heard_ms,
                    last,
                    beats,
                } => {
                    let gain = match *last {
                        None => 0,
                        Some(prev) if prev.state == ReportState::Playing => {
                            let elapsed_secs = now.saturating_sub(prev.at).as_secs_f64();
                            let dwall_ms = (elapsed_secs * 1000.0 * prev.rate).floor() as u64;
                            let dpos = position_ms as i128 - prev.position_ms as i128;
                            if dpos >= 0 {
                                dwall_ms.min((dpos as u64).saturating_add(SLACK_MS))
                            } else if *beats {
                                let cap = (BACKWARD_SEEK_CAP_MS * prev.rate).ceil() as u64;
                                dwall_ms.min(cap)
                            } else {
                                dwall_ms
                            }
                        }
                        Some(_) => 0,
                    };
                    *heard_ms = heard_ms.saturating_add(gain);
                    *last = Some(Reported {
                        state: report_state,
                        position_ms,
                        at: now,
                        rate,
                    });
                    (*heard_ms >= wait_ms, *beats)
                }
                Counting::Timer => unreachable!("Timer upgraded above"),
            };
            w.last_seq = seq;

            if reached {
                w.ready = true;
                to_wake.push(Arc::clone(&w.wake));
                false
            } else if report_state == ReportState::Stopped {
                let dropped = state.waiting.remove(idx);
                info!(
                    "Download on play: {} stopped before reaching {} s",
                    dropped.song,
                    dropped.wait.as_secs()
                );
                to_wake.push(dropped.wake);
                false
            } else {
                if !is_beats || upgraded_from_timer {
                    to_wake.push(Arc::clone(&w.wake));
                }
                true
            }
        };
        for notify in to_wake {
            notify.notify_one();
        }
        active
    }

    /// Runs the waits on a clock the test moves by hand.
    #[cfg(test)]
    #[allow(
        clippy::disallowed_methods,
        reason = "test harness hold points; the test body holds no gate guard at these waits"
    )]
    pub fn hand_clock(&self) -> HandClock {
        let time = Arc::new(tokio::sync::watch::channel(Duration::ZERO).0);
        *self.clock.lock() = ListeningClock::Hand(Arc::clone(&time));
        HandClock(time)
    }

    /// Inserts a second raw wait in unit tests to verify Step 2's defensive uniqueness guard.
    #[cfg(test)]
    pub(crate) fn push_raw_wait_for_test(
        self: &Arc<Self>,
        player: &str,
        who: &str,
        song: &str,
        play: Option<&str>,
        wait: Duration,
    ) -> ListeningTicket {
        let clock = self.clock.lock().clone();
        let started = clock.now();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        #[allow(
            clippy::disallowed_types,
            clippy::disallowed_methods,
            reason = "a worker's wake for new work, awaited at its own top"
        )]
        let wake = Arc::new(Notify::new());
        self.state.lock().waiting.push(Waiting {
            id,
            player: player.to_string(),
            who: who.trim().to_lowercase(),
            song: song.to_string(),
            play: non_blank(play),
            heard: None,
            wait,
            started,
            counting: Counting::Reports {
                heard_ms: 0,
                last: None,
                beats: true,
            },
            last_seq: 0,
            reported: false,
            ready: false,
            wake: Arc::clone(&wake),
        });
        ListeningTicket {
            plays: Arc::clone(self),
            id,
            wake,
            clock,
        }
    }
}

fn find_matching_wait(
    waiting: &[Waiting],
    player: &str,
    who_norm: &str,
    song: &str,
    play_norm: Option<&str>,
) -> Option<usize> {
    let same_listener = |w: &Waiting| -> bool {
        if w.who.is_empty() {
            who_norm.is_empty()
        } else {
            !who_norm.is_empty() && w.who == who_norm
        }
    };
    if let Some(tok) = play_norm {
        // 1. Exact (player, who, song, Some(tok)): requires non-empty listener.
        if !who_norm.is_empty()
            && let Some(idx) = waiting.iter().position(|w| {
                !w.ready
                    && w.player == player
                    && w.who == who_norm
                    && w.song == song
                    && w.play.as_deref() == Some(tok)
            })
        {
            return Some(idx);
        }
        // 2. Unique (who, song, Some(tok)) across any player key (Cast / IP change).
        if !who_norm.is_empty() {
            let mut matches = waiting.iter().enumerate().filter(|(_, w)| {
                !w.ready && w.who == who_norm && w.song == song && w.play.as_deref() == Some(tok)
            });
            if let Some((first_idx, _)) = matches.next() {
                if matches.next().is_none() {
                    return Some(first_idx);
                }
                return None;
            }
        }
        // 3. Token-less (player, same_listener, song, None) fallback.
        return waiting.iter().position(|w| {
            !w.ready && w.player == player && same_listener(w) && w.song == song && w.play.is_none()
        });
    }
    // Report has no token: match (player, same_listener, song), preferring a token-less wait.
    waiting
        .iter()
        .position(|w| {
            !w.ready && w.player == player && same_listener(w) && w.song == song && w.play.is_none()
        })
        .or_else(|| {
            waiting
                .iter()
                .position(|w| !w.ready && w.player == player && same_listener(w) && w.song == song)
        })
}

#[cfg(test)]
#[path = "listening_plays_tests.rs"]
mod tests;
