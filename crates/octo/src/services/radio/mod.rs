//! Radio's suggestion sources (Last.fm, YouTube Music, ListenBrainz and Sounds alike), the set
//! that asks them together, song radio (getSimilarSongs) and what radio learns from listening
//! (`radio-outcomes.json`). The records and the blend are `octo_core::radio`.

pub mod last_fm_radio_source;
pub mod library_radio;
pub mod listen_brainz_radio_source;
mod open_music_graph_genres;
pub mod open_music_graph_radio_source;
pub mod open_music_graph_store;
pub mod radio_outcome_store;
pub mod radio_source;
pub mod radio_source_set;
#[cfg(test)]
mod radio_speed_bench_tests;
pub mod song_radio_service;
pub mod sounds_alike_radio_source;
pub mod you_tube_music_radio_source;

pub use last_fm_radio_source::LastFmRadioSource;
pub use library_radio::LibraryRadio;
pub use listen_brainz_radio_source::ListenBrainzRadioSource;
pub use open_music_graph_radio_source::{
    OpenMusicGraphRadioSource, OpenMusicGraphUpdater, build_graph_http_client,
};
pub use open_music_graph_store::{
    GraphDeltaPayload, GraphTrackHit, OpenMusicGraphStatus, OpenMusicGraphStore,
};
pub use radio_outcome_store::{OutcomeCounts, OutcomeState, ProviderOutcome, RadioOutcomeStore};
pub use radio_source::IRadioSource;
pub use radio_source_set::RadioSourceSet;
pub use song_radio_service::SongRadioService;
pub use sounds_alike_radio_source::SoundsAlikeRadioSource;
pub use you_tube_music_radio_source::YouTubeMusicRadioSource;
