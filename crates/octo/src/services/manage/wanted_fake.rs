//! A [`WantedWorld`] for tests: a real `userdata.db` in a temp folder, a settable clock, and every
//! outside answer set by the test, with a log of what Wanted asked.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use async_trait::async_trait;
use octo_store::Store;
use parking_lot::Mutex;

use super::wanted::*;
use crate::services::common::acquisition_tracker::key_of;
use crate::services::fingerprint::music_brainz_client::wanted::{
    ArtistChoice, ArtistNow, GroupFact, MbAnswer,
};
use crate::services::user_data::UserDataService;
use crate::services::user_data::wanted_store::{self as rows, Failure, WantedState};

#[derive(Default)]
pub struct FakeState {
    pub artists_now: HashMap<String, MbAnswer<ArtistNow>>,
    pub groups: HashMap<String, MbAnswer<Vec<GroupFact>>>,
    pub group_lookups: HashMap<String, MbAnswer<GroupFact>>,
    pub choices: Option<MbAnswer<Vec<ArtistChoice>>>,
    pub fresh: Option<Vec<FreshRelease>>,
    pub albums: HashMap<String, Option<Vec<ProviderAlbum>>>,
    pub routes: HashMap<String, Route>,
    pub auto_get_refusal: Option<String>,
    /// What the next Family ask answers; Pending with a new id when None.
    pub family_answer: Option<Result<FamilyAnswer, String>>,
    pub family: HashMap<String, FamilyAnswer>,
    pub here: HashSet<String>,
    /// Every "here" question answers AskAsPerson (the scan account cannot say).
    pub ask_as_person: bool,
    /// Every "here" question: (the requester, the release group).
    pub here_asks: Vec<(String, String)>,
    /// Track counts by release group; a group not listed answers Found(empty), no count known.
    pub track_counts: HashMap<String, MbAnswer<Vec<i32>>>,
    /// Every release group whose track counts were asked.
    pub asked_counts: Vec<String>,
    pub known_users: Option<Vec<String>>,
    pub hearts: Vec<HeartView>,
    pub imports: Vec<ImportView>,
    pub holds: Vec<(String, String, String)>,
    pub leaves: Vec<(String, String, String)>,
    pub running: HashSet<(String, String, String)>,
    pub cancels: Vec<(String, String)>,
    pub rehearts: Vec<(String, String)>,
    pub import_retries: Vec<(String, Vec<String>)>,
    pub asked_groups: Vec<String>,
    /// What happens to the request while the next "here" question runs.
    pub here_race: Option<HereRace>,
    /// What happens to the request right after the next hold is placed.
    pub hold_race: Option<HereRace>,
    /// The pending race, person, and album download to apply on the next store read.
    pub held_race: Option<(HereRace, String, String)>,
}

/// What happens to a request while Wanted asks whether its album is here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HereRace {
    /// The person cancels it.
    Cancel,
    /// Another step settles it here.
    Settle,
}

pub struct FakeWorld {
    pub store: Store,
    pub now: AtomicI64,
    pub wakes: AtomicUsize,
    pub failure_tells: AtomicUsize,
    pub s: Mutex<FakeState>,
    pub person_asks: PersonAsks,
    _dir: tempfile::TempDir,
    _service: Arc<UserDataService>,
}

impl FakeWorld {
    pub async fn new(now: i64) -> Arc<FakeWorld> {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = UserDataService::new(dir.path(), octo_core::common::Clock::system());
        service.open_store().await.expect("userdata opens");
        let store = service.live_store().expect("userdata is open");
        Arc::new(FakeWorld {
            store,
            now: AtomicI64::new(now),
            wakes: AtomicUsize::new(0),
            failure_tells: AtomicUsize::new(0),
            s: Mutex::new(FakeState::default()),
            person_asks: PersonAsks::default(),
            _dir: dir,
            _service: service,
        })
    }

    pub fn set_now(&self, now: i64) {
        self.now.store(now, Ordering::SeqCst);
    }

    pub fn wanted(self: &Arc<Self>) -> Arc<Wanted> {
        Wanted::new(Arc::clone(self) as Arc<dyn WantedWorld>)
    }
}

#[async_trait]
impl WantedWorld for FakeWorld {
    async fn store(&self) -> Result<Store, WantedError> {
        let held = self.s.lock().held_race.take();
        if let Some((race, user, key)) = held {
            let now = self.now.load(Ordering::SeqCst);
            self.store
                .write(move |tx| {
                    for request in rows::requests_for_key(tx, &user, &key)? {
                        match race {
                            HereRace::Cancel => {
                                rows::delete_request(tx, &user, &request.rg_mbid)?;
                            }
                            HereRace::Settle => {
                                rows::set_state(tx, &user, &request.rg_mbid, WantedState::Here, "", now)?;
                            }
                        }
                    }
                    Ok(())
                })
                .await
                .expect("the race after the hold writes");
        }
        Ok(self.store.clone())
    }

    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    fn wake(&self) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }

    fn failures_changed(&self) {
        self.failure_tells.fetch_add(1, Ordering::SeqCst);
    }

    fn person_asks(&self) -> &PersonAsks {
        &self.person_asks
    }

    async fn find_artists(&self, _name: &str) -> MbAnswer<Vec<ArtistChoice>> {
        self.s
            .lock()
            .choices
            .clone()
            .unwrap_or(MbAnswer::Found(Vec::new()))
    }

    async fn artist_now(&self, mbid: &str, _person_waits: bool) -> MbAnswer<ArtistNow> {
        self.s
            .lock()
            .artists_now
            .get(mbid)
            .cloned()
            .unwrap_or(MbAnswer::Found(ArtistNow {
                mbid: mbid.to_string(),
                name: "Artist".to_string(),
            }))
    }

    async fn release_groups(&self, artist_mbid: &str) -> MbAnswer<Vec<GroupFact>> {
        self.s
            .lock()
            .groups
            .get(artist_mbid)
            .cloned()
            .unwrap_or(MbAnswer::Found(Vec::new()))
    }

    async fn release_group(&self, rg_mbid: &str, _person_waits: bool) -> MbAnswer<GroupFact> {
        let mut s = self.s.lock();
        s.asked_groups.push(rg_mbid.to_string());
        s.group_lookups
            .get(rg_mbid)
            .cloned()
            .unwrap_or(MbAnswer::NotKnown)
    }

    async fn track_counts(&self, rg_mbid: &str) -> MbAnswer<Vec<i32>> {
        let mut s = self.s.lock();
        s.asked_counts.push(rg_mbid.to_string());
        s.track_counts
            .get(rg_mbid)
            .cloned()
            .unwrap_or(MbAnswer::Found(Vec::new()))
    }

    async fn fresh_releases(&self) -> Option<Vec<FreshRelease>> {
        self.s.lock().fresh.clone()
    }

    async fn provider_albums(&self, artist: &str) -> Option<Vec<ProviderAlbum>> {
        self.s
            .lock()
            .albums
            .get(artist)
            .cloned()
            .unwrap_or(Some(Vec::new()))
    }

    fn album_target(&self, album: &ProviderAlbum) -> (String, String) {
        ("soulseek".to_string(), format!("ext-album-{}", album.id))
    }

    fn route_of(&self, user: &str) -> Route {
        self.s.lock().routes.get(user).cloned().unwrap_or(Route::Hold)
    }

    fn may_auto_get(&self, _user: &str) -> Result<(), String> {
        self.s.lock().auto_get_refusal.clone().map_or(Ok(()), Err)
    }

    async fn ask_family(&self, user: &str, target: &str) -> Result<FamilyAnswer, String> {
        let mut s = self.s.lock();
        let answer = s.family_answer.clone().unwrap_or_else(|| {
            Ok(FamilyAnswer {
                id: format!("fr-{user}-{target}"),
                state: FamilyState::Pending,
                why: String::new(),
            })
        });
        if let Ok(made) = &answer {
            s.family.insert(made.id.clone(), made.clone());
        }
        answer
    }

    fn family_request(&self, id: &str) -> Option<FamilyAnswer> {
        self.s.lock().family.get(id).cloned()
    }

    fn cancel_family(&self, id: &str, user: &str) {
        self.s.lock().cancels.push((id.to_string(), user.to_string()));
    }

    fn hold(&self, user: &str, provider: &str, external_id: &str) {
        let mut s = self.s.lock();
        s.holds.push((user.into(), provider.into(), external_id.into()));
        if let Some(race) = s.hold_race.take() {
            s.held_race = Some((race, user.to_string(), key_of(provider, external_id)));
        }
    }

    fn leave(&self, user: &str, provider: &str, external_id: &str) {
        self.s
            .lock()
            .leaves
            .push((user.into(), provider.into(), external_id.into()));
    }

    fn album_running(&self, user: &str, provider: &str, external_id: &str) -> bool {
        self.s
            .lock()
            .running
            .contains(&(user.to_string(), provider.to_string(), external_id.to_string()))
    }

    async fn album_here(
        &self,
        user: &str,
        rg_mbid: &str,
        _artist: &str,
        _title: &str,
        _year: i32,
    ) -> HereAnswer {
        let (answer, race) = {
            let mut s = self.s.lock();
            s.here_asks.push((user.to_string(), rg_mbid.to_string()));
            let answer = if s.ask_as_person {
                HereAnswer::AskAsPerson
            } else if s.here.contains(rg_mbid) {
                HereAnswer::Here
            } else {
                HereAnswer::NotHere
            };
            (answer, s.here_race.take())
        };
        if let Some(race) = race {
            let (user, rg, now) = (
                user.to_string(),
                rg_mbid.to_string(),
                self.now.load(Ordering::SeqCst),
            );
            self.store
                .write(move |tx| {
                    match race {
                        HereRace::Cancel => {
                            rows::delete_request(tx, &user, &rg)?;
                        }
                        HereRace::Settle => {
                            rows::set_state(tx, &user, &rg, WantedState::Here, "", now)?;
                        }
                    }
                    Ok(())
                })
                .await
                .expect("the race writes");
        }
        answer
    }

    async fn known_users(&self) -> Option<Vec<String>> {
        self.s.lock().known_users.clone()
    }

    fn hearts(&self, user: Option<&str>) -> Vec<HeartView> {
        self.s
            .lock()
            .hearts
            .iter()
            .filter(|h| user.is_none_or(|u| h.users.iter().any(|x| x.eq_ignore_ascii_case(u))))
            .cloned()
            .collect()
    }

    fn not_found_imports(&self, user: Option<&str>) -> Vec<ImportView> {
        self.s
            .lock()
            .imports
            .iter()
            .filter(|i| user.is_none_or(|u| i.owner.eq_ignore_ascii_case(u)))
            .cloned()
            .collect()
    }

    fn retry_imports(&self, user: &str, keys: &[String]) -> usize {
        self.s
            .lock()
            .import_retries
            .push((user.to_string(), keys.to_vec()));
        keys.len()
    }

    async fn reheart(&self, user: &str, failure: &Failure) -> Result<(), String> {
        self.s
            .lock()
            .rehearts
            .push((user.to_string(), failure.key.clone()));
        Ok(())
    }
}
