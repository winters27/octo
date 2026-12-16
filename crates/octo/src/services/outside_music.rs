//! The one answer to "may this server save a song it found online?", the words every
//! refusal uses, and the one wait the saving path takes while the answer is no.

use octo_core::i18n::words::Words;
use octo_core::key;
use octo_core::settings::{AppSettings, LibraryAction, OutsideMusic, SettingsStore};
use tokio_util::sync::CancellationToken;

pub const STREAM_ONLY_SAVES: &str = "This server plays songs found online but doesn't save them.";
pub const OUTSIDE_OFF: &str = "Songs found online are off on this server.";
pub const SAVES_OFF_WAITING: &str = "Waiting: this server doesn't save songs found online.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutsideMusicRefused(pub OutsideMusic);

impl OutsideMusicRefused {
    pub fn words(self) -> &'static str {
        match self.0 {
            OutsideMusic::Off => OUTSIDE_OFF,
            OutsideMusic::StreamOnly | OutsideMusic::StreamAndSave => STREAM_ONLY_SAVES,
        }
    }

    /// [`Self::words`] in any language.
    pub fn said(self) -> Words {
        match self.0 {
            OutsideMusic::Off => outside_off(),
            OutsideMusic::StreamOnly | OutsideMusic::StreamAndSave => stream_only_saves(),
        }
    }
}

/// [`STREAM_ONLY_SAVES`] in any language.
pub fn stream_only_saves() -> Words {
    Words::new(key!("shared.outside.stream_only"))
}

/// [`OUTSIDE_OFF`] in any language.
pub fn outside_off() -> Words {
    Words::new(key!("shared.outside.off"))
}

/// [`SAVES_OFF_WAITING`] in any language.
pub fn saves_off_waiting() -> Words {
    Words::new(key!("shared.outside.saves_off_waiting"))
}

pub fn outside_saves(settings: &AppSettings) -> Result<(), OutsideMusicRefused> {
    let mode = settings.subsonic.outside_music;
    if mode.saves_outside() {
        Ok(())
    } else {
        Err(OutsideMusicRefused(mode))
    }
}

/// Whether this library action fetches a new copy of a song, which only a server that saves
/// songs found online does.
pub fn action_saves_outside(action: LibraryAction) -> bool {
    matches!(
        action,
        LibraryAction::WrongSong | LibraryAction::WrongVersion | LibraryAction::BetterQuality
    )
}

/// Waits while this server does not save songs found online. True as soon as it does (at once
/// when it already does); false when `cancel` or `also` is canceled first, or the settings are
/// gone. A switch made at any point of the wait is seen: the watch keeps its newest value.
pub async fn until_saves(
    settings: &SettingsStore,
    cancel: &CancellationToken,
    also: Option<&CancellationToken>,
) -> bool {
    until(settings, cancel, also, true).await
}

/// Waits while this server saves songs found online: true once it stops, false when `cancel` is
/// canceled first.
pub async fn until_saves_stop(settings: &SettingsStore, cancel: &CancellationToken) -> bool {
    until(settings, cancel, None, false).await
}

#[allow(clippy::disallowed_methods, reason = "a settings or lookup broadcast")]
async fn until(
    settings: &SettingsStore,
    cancel: &CancellationToken,
    also: Option<&CancellationToken>,
    saves: bool,
) -> bool {
    let mut changes = settings.subscribe();
    let mut first = true;
    loop {
        let now = changes.borrow_and_update().subsonic.outside_music.saves_outside();
        if now == saves {
            return true;
        }
        if first {
            first = false;
            count_wait(saves);
        }
        let also_cancelled = async {
            match also {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return false;
                }
            }
            () = cancel.cancelled() => return false,
            () = also_cancelled => return false,
        }
    }
}

#[cfg(test)]
fn count_wait(saves: bool) {
    if saves {
        counted::note_wait();
    }
}

#[cfg(not(test))]
fn count_wait(_: bool) {}

#[cfg(test)]
pub(crate) mod counted {
    use std::cell::Cell;

    thread_local! {
        static ADMITTED: Cell<usize> = const { Cell::new(0) };
        static WAITED: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn admit() {
        ADMITTED.with(|n| n.set(n.get() + 1));
    }

    pub(crate) fn note_wait() {
        WAITED.with(|n| n.set(n.get() + 1));
    }

    pub(crate) fn admitted() -> usize {
        ADMITTED.with(Cell::get)
    }

    pub(crate) fn waited() -> usize {
        WAITED.with(Cell::get)
    }
}

#[cfg(test)]
pub(crate) fn set_outside_music(settings: &SettingsStore, mode: OutsideMusic) {
    let mut changed = (*settings.current()).clone();
    changed.subsonic.outside_music = mode;
    settings.set(changed);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::task::Poll;

    use super::*;

    fn store(mode: OutsideMusic) -> Arc<SettingsStore> {
        let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
        set_outside_music(&settings, mode);
        settings
    }

    #[tokio::test]
    async fn with_saves_on_the_wait_ends_at_once() {
        let settings = store(OutsideMusic::StreamAndSave);
        assert!(until_saves(&settings, &CancellationToken::new(), None).await);
        assert_eq!(counted::waited(), 0);
    }

    #[tokio::test]
    async fn with_saves_off_it_waits_and_ends_when_they_return() {
        for mode in [OutsideMusic::StreamOnly, OutsideMusic::Off] {
            let settings = store(mode);
            let cancel = CancellationToken::new();
            let wait = until_saves(&settings, &cancel, None);
            tokio::pin!(wait);
            assert!(futures::poll!(&mut wait).is_pending(), "{mode:?}");
            set_outside_music(&settings, OutsideMusic::StreamAndSave);
            assert!(wait.await, "{mode:?}");
        }
        assert_eq!(counted::waited(), 2);
    }

    #[tokio::test]
    async fn a_reload_that_leaves_saves_off_keeps_it_waiting_and_the_newest_switch_wins() {
        let settings = store(OutsideMusic::StreamOnly);
        let cancel = CancellationToken::new();
        let wait = until_saves(&settings, &cancel, None);
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
        settings.set((*settings.current()).clone());
        assert!(futures::poll!(&mut wait).is_pending());
        set_outside_music(&settings, OutsideMusic::Off);
        assert!(futures::poll!(&mut wait).is_pending());
        set_outside_music(&settings, OutsideMusic::StreamAndSave);
        set_outside_music(&settings, OutsideMusic::StreamOnly);
        assert!(
            futures::poll!(&mut wait).is_pending(),
            "only the newest value counts"
        );
        set_outside_music(&settings, OutsideMusic::StreamAndSave);
        assert_eq!(futures::poll!(&mut wait), Poll::Ready(true));
        assert_eq!(counted::waited(), 1);
    }

    #[tokio::test]
    async fn a_cancel_or_the_second_stop_ends_the_wait_with_false() {
        let settings = store(OutsideMusic::StreamOnly);
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(!until_saves(&settings, &cancel, None).await);
        let also = CancellationToken::new();
        also.cancel();
        assert!(!until_saves(&settings, &CancellationToken::new(), Some(&also)).await);
    }

    #[tokio::test]
    async fn the_stop_wait_ends_when_saves_stop() {
        let settings = store(OutsideMusic::StreamAndSave);
        let cancel = CancellationToken::new();
        let wait = until_saves_stop(&settings, &cancel);
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
        set_outside_music(&settings, OutsideMusic::StreamOnly);
        assert!(wait.await);
        assert!(until_saves_stop(&store(OutsideMusic::Off), &cancel).await);
        assert_eq!(counted::waited(), 0, "only the saves wait is counted");
        cancel.cancel();
        assert!(!until_saves_stop(&store(OutsideMusic::StreamAndSave), &cancel).await);
    }

    #[test]
    fn only_the_actions_that_fetch_a_copy_need_saves() {
        for action in [
            LibraryAction::WrongSong,
            LibraryAction::WrongVersion,
            LibraryAction::BetterQuality,
        ] {
            assert!(action_saves_outside(action), "{action:?}");
        }
        for action in [
            LibraryAction::Delete,
            LibraryAction::Keep,
            LibraryAction::WrongLyrics,
        ] {
            assert!(!action_saves_outside(action), "{action:?}");
        }
    }
}
