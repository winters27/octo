//! The one answer to "may this server save a song it found online?", and the words every
//! refusal uses.

use octo_core::settings::{AppSettings, OutsideMusic};

pub const STREAM_ONLY_SAVES: &str = "This server plays songs found online but doesn't save them.";
pub const OUTSIDE_OFF: &str = "Songs found online are off on this server.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutsideMusicRefused(pub OutsideMusic);

impl OutsideMusicRefused {
    pub fn words(self) -> &'static str {
        match self.0 {
            OutsideMusic::Off => OUTSIDE_OFF,
            OutsideMusic::StreamOnly | OutsideMusic::StreamAndSave => STREAM_ONLY_SAVES,
        }
    }
}

pub fn outside_saves(settings: &AppSettings) -> Result<(), OutsideMusicRefused> {
    let mode = settings.subsonic.outside_music;
    if mode.saves_outside() {
        Ok(())
    } else {
        Err(OutsideMusicRefused(mode))
    }
}
