//! `Services/Soulseek`: the parts with I/O or shared state. The pure parts (the routing model,
//! song lengths, search profiles, slskd's records, the candidate matching and the album folder
//! picker) are in `octo_core::soulseek`.

pub mod external_id_registry;
#[cfg(test)]
#[path = "external_id_registry_facts_tests.rs"]
mod external_id_registry_facts_tests;
#[cfg(test)]
#[path = "mint_golden_tests.rs"]
mod mint_golden_tests;
pub mod next_up_lists;
pub mod other_takes;
pub mod radio_queue_store;
pub mod rejected_peer_registry;
pub mod song_video_pick;
pub mod soulseek_candidates;
pub mod soulseek_client;
pub mod soulseek_download_service;
pub mod soulseek_link;
pub mod soulseek_metadata_service;
pub mod soulseek_share_switch;
pub mod soulseek_sharing;
pub mod soulseek_startup_validator;
pub mod stream_choices;

pub use external_id_registry::{
    ChooseError, ExternalIdRegistry, GoneCheck, LiveGuard, NextFrom, NextVideo, PickState, RoutingFacts,
    SharedRouting, TakeOffer,
};
pub use next_up_lists::{ListKind, NextUpLists};
pub use octo_core::soulseek::{AlbumFolderChoice, AlbumFolderPicker, AlbumTrack};
pub use other_takes::{OtherTakes, Takes};
pub use radio_queue_store::RadioQueueStore;
pub use rejected_peer_registry::RejectedPeerRegistry;
pub use soulseek_client::{SoulseekClient, SoulseekClientError};
pub use soulseek_link::{ISoulseekLink, SoulseekLink};
pub use soulseek_metadata_service::{LastFmTrackLengths, SoulseekMetadataService};
pub use soulseek_share_switch::{ISlskdShares, SoulseekShareSwitch};
pub use soulseek_sharing::{SoulseekPortCheck, SoulseekSharing};
pub use soulseek_startup_validator::SoulseekStartupValidator;
pub use stream_choices::{ChangeFeed, ChangePage, StreamChoice, StreamChoices, StreamVersionKind};
