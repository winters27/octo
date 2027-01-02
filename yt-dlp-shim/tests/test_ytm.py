"""YouTube Music search and radio for Octo's radio: the row shape Octo reads, the endpoints, the
cache, and what a failure answers."""
import sys
import threading
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
app = pytest.importorskip("app")
ytm = pytest.importorskip("ytm")


@pytest.mark.parametrize("text,expected", [
    ("2:26", 146), ("1:02:03", 3723), ("0:45", 45), ("", None), (None, None), ("live", None), (180, None),
])
def test_seconds(text, expected):
    assert ytm.seconds(text) == expected


def test_a_watch_track_becomes_a_row():
    row = ytm._row({
        "videoId": "v1", "title": "Murder In My Mind", "length": "2:26",
        "artists": [{"name": "Kordhell", "id": "UC1"}, {"name": None}], "album": {"name": "A Million Ways", "id": "MP"},
        "videoType": "MUSIC_VIDEO_TYPE_ATV",
        "thumbnails": [
            {"url": "https://yt3.googleusercontent.com/a=w60-h60", "width": 60, "height": 60},
            {"url": "https://yt3.googleusercontent.com/a=w544-h544", "width": 544, "height": 544},
        ],
    })
    assert row == {"videoId": "v1", "title": "Murder In My Mind", "artists": ["Kordhell"],
                   "artistRef": "ytm:artist:UC1",
                   "album": "A Million Ways", "durationSeconds": 146,
                   "videoType": "MUSIC_VIDEO_TYPE_ATV",
                   "artworkUrl": "https://yt3.googleusercontent.com/a=w544-h544"}


def test_a_song_search_row_is_a_release_and_keeps_its_seconds():
    row = ytm._row({"videoId": "v2", "title": "Roads", "resultType": "song", "duration": "5:05",
                    "duration_seconds": 305, "artists": [{"name": "Portishead"}], "album": None})
    assert row["durationSeconds"] == 305
    assert row["videoType"] == "MUSIC_VIDEO_TYPE_ATV"
    assert row["album"] is None


def test_a_row_without_an_id_is_dropped():
    assert ytm._row({"title": "No id"}) is None


def test_each_thread_has_its_own_client(monkeypatch):
    made = []
    monkeypatch.setattr(ytm, "YTMusic", lambda: made.append(object()) or made[-1])
    monkeypatch.setattr(ytm, "_local", threading.local())
    first = ytm.client()
    assert ytm.client() is first
    other = []
    worker = threading.Thread(target=lambda: other.append(ytm.client()))
    worker.start()
    worker.join()
    assert other[0] is not first
    assert len(made) == 2


@pytest.fixture
def client(monkeypatch):
    with app._YTM_LOCK:
        for cache in app._YTM_CACHE.values():
            cache.clear()
    return app.app.test_client()


def test_a_burst_of_radios_never_pushes_the_searches_out(client, monkeypatch):
    monkeypatch.setattr(ytm, "search", lambda q, f, n: [{"videoId": "s", "title": q}])
    monkeypatch.setattr(ytm, "radio", lambda v, n: [])
    monkeypatch.setitem(app._YTM_LIMIT, "radio", 3)
    client.get("/ytm/search?q=kept")
    for i in range(10):
        client.get(f"/ytm/radio?videoId=v{i}")
    assert len(app._YTM_CACHE["radio"]) == 3
    assert len(app._YTM_CACHE["search"]) == 1


def test_a_full_gate_answers_busy_quickly(client, monkeypatch):
    monkeypatch.setattr(app, "_YTM_GATE_WAIT", 0.05)
    held = [app._YTM_GATE.acquire(timeout=1) for _ in range(3)]
    try:
        assert client.get("/ytm/radio?videoId=v").status_code == 503
    finally:
        for got in held:
            if got:
                app._YTM_GATE.release()


def test_search_needs_a_query_and_a_known_filter(client):
    assert client.get("/ytm/search").status_code == 400
    assert client.get("/ytm/search?q=x&filter=playlists").status_code == 400


def test_song_and_video_rows_carry_artwork_and_artist_ref():
    row = ytm._row({
        "videoId": "v2", "title": "Roads", "resultType": "song",
        "artists": [{"name": "Portishead", "id": "UC9"}, {"name": "Guest", "id": "UC10"}],
        "thumbnails": [{"url": "https://i/60", "width": 60},
                       {"url": "https://i/226", "width": 226}],
    })
    assert row["artists"] == ["Portishead", "Guest"]
    assert row["artistRef"] == "ytm:artist:UC9"
    assert row["artworkUrl"] == "https://i/226"


def test_search_albums_maps_rows_and_largest_thumbnail():
    class Fake:
        def search(self, q, filter=None, limit=None):
            assert filter == "albums"
            return [{
                "browseId": "MPREb_1", "title": "Syro", "type": "Album", "year": "2014",
                "playlistId": "OLAK5uy_1",
                "artists": [{"name": "Aphex Twin", "id": "UC_aphex"}],
                "thumbnails": [{"url": "https://i/60", "width": 60},
                               {"url": "https://i/544", "width": 544}],
            }, {"browseId": None, "title": "Bad"}]

    monkeypatch = pytest.MonkeyPatch()
    monkeypatch.setattr(ytm, "client", lambda: Fake())
    try:
        rows = ytm.search("Syro", "albums", 5)
    finally:
        monkeypatch.undo()
    assert rows == [{
        "albumRef": "ytm:album:MPREb_1", "title": "Syro", "artists": ["Aphex Twin"],
        "artistRef": "ytm:artist:UC_aphex", "coverArtUrl": "https://i/544",
        "year": 2014, "releaseType": "album",
        "url": "https://music.youtube.com/playlist?list=OLAK5uy_1",
    }]


def test_search_artists_maps_rows():
    class Fake:
        def search(self, q, filter=None, limit=None):
            assert filter == "artists"
            return [{"browseId": "UC_ling", "artist": "Linguistics",
                     "thumbnails": [{"url": "https://i/60", "width": 60},
                                    {"url": "https://i/120", "width": 120}]},
                    {"browseId": "UC_empty", "artist": "Nobody", "thumbnails": []},
                    {"browseId": None, "artist": "Bad"}]

    monkeypatch = pytest.MonkeyPatch()
    monkeypatch.setattr(ytm, "client", lambda: Fake())
    try:
        rows = ytm.search("Linguistics", "artists", 5)
    finally:
        monkeypatch.undo()
    assert rows == [
        {"artistRef": "ytm:artist:UC_ling", "name": "Linguistics",
         "imageUrl": "https://i/120"},
        {"artistRef": "ytm:artist:UC_empty", "name": "Nobody", "imageUrl": None},
    ]


def test_album_returns_ordered_tracks_and_artist_refs():
    class Fake:
        def get_album(self, browse_id):
            assert browse_id == "MPREb_1"
            return {
                "title": "Syro", "type": "Album", "year": "2014",
                "artists": [{"name": "Aphex Twin", "id": "UC_aphex"}],
                "thumbnails": [{"url": "https://i/544", "width": 544}],
                "tracks": [
                    {"videoId": "v1", "title": "minipops", "duration_seconds": 288,
                     "trackNumber": 1,
                     "artists": [{"name": "Aphex Twin", "id": "UC_aphex"}],
                     "album": {"name": "Syro"}, "thumbnails": None},
                    {"videoId": "v2", "title": "XMAS_EVET10", "duration": "10:32",
                     "trackNumber": 2,
                     "artists": [{"name": "Aphex Twin", "id": "UC_aphex"}],
                     "album": {"name": "Syro"},
                     "thumbnails": [{"url": "https://i/t2", "width": 120}]},
                ],
            }

    monkeypatch = pytest.MonkeyPatch()
    monkeypatch.setattr(ytm, "client", lambda: Fake())
    try:
        album = ytm.album("ytm:album:MPREb_1")
    finally:
        monkeypatch.undo()
    assert album == {
        "title": "Syro", "artists": ["Aphex Twin"],
        "artistRef": "ytm:artist:UC_aphex", "coverArtUrl": "https://i/544",
        "year": 2014, "releaseType": "album",
        "tracks": [
            {"youTubeId": "v1", "title": "minipops", "artists": ["Aphex Twin"],
             "artistRef": "ytm:artist:UC_aphex", "album": "Syro",
             "durationSeconds": 288, "trackNumber": 1,
             "artworkUrl": "https://i/544", "videoType": "MUSIC_VIDEO_TYPE_ATV"},
            {"youTubeId": "v2", "title": "XMAS_EVET10", "artists": ["Aphex Twin"],
             "artistRef": "ytm:artist:UC_aphex", "album": "Syro",
             "durationSeconds": 632, "trackNumber": 2,
             "artworkUrl": "https://i/t2", "videoType": "MUSIC_VIDEO_TYPE_ATV"},
        ],
    }


def test_album_caps_tracks_at_100():
    class Fake:
        def get_album(self, browse_id):
            return {
                "title": "Long Player", "artists": [{"name": "Artist"}],
                "tracks": [
                    {"videoId": f"v{i}", "title": f"Track {i}", "duration_seconds": 100}
                    for i in range(105)
                ],
            }

    monkeypatch = pytest.MonkeyPatch()
    monkeypatch.setattr(ytm, "client", lambda: Fake())
    try:
        album = ytm.album("ytm:album:MPREb_long")
    finally:
        monkeypatch.undo()
    assert len(album["tracks"]) == 100
    assert album["tracks"][0]["youTubeId"] == "v0"
    assert album["tracks"][99]["trackNumber"] == 100


def test_album_top_songs_uses_get_artist_songs():
    class Fake:
        def get_artist(self, browse_id):
            assert browse_id == "UC_ling"
            return {
                "name": "Linguistics",
                "thumbnails": [{"url": "https://i/artist", "width": 544}],
                "songs": {"results": [
                    {"videoId": "s1", "title": "Roads", "length": "3:24",
                     "artists": [{"name": "Linguistics", "id": "UC_ling"}],
                     "album": {"name": "Self Medicated EP"}},
                ]},
            }

    monkeypatch = pytest.MonkeyPatch()
    monkeypatch.setattr(ytm, "client", lambda: Fake())
    try:
        album = ytm.album("ytm:top:UC_ling")
    finally:
        monkeypatch.undo()
    assert album["title"] == "Top songs"
    assert album["artistRef"] == "ytm:artist:UC_ling"
    assert album["coverArtUrl"] == "https://i/artist"
    assert len(album["tracks"]) == 1
    assert album["tracks"][0]["youTubeId"] == "s1"
    assert album["tracks"][0]["album"] == "Self Medicated EP"


def test_album_empty_answers_no_tracks():
    class Fake:
        def get_album(self, browse_id):
            return {"title": "Empty", "artists": [], "tracks": []}

    monkeypatch = pytest.MonkeyPatch()
    monkeypatch.setattr(ytm, "client", lambda: Fake())
    try:
        with pytest.raises(ytm.NoTracks):
            ytm.album("ytm:album:MPREb_empty")
    finally:
        monkeypatch.undo()


def test_artist_lists_albums_then_singles_and_falls_back_to_top_songs():
    class Fake:
        def get_artist(self, browse_id):
            return {
                "name": "Linguistics",
                "thumbnails": [{"url": "https://i/artist", "width": 544}],
                "albums": {"results": [
                    {"browseId": "MPREb_album", "title": "Album", "year": "2020",
                     "type": "Album", "thumbnails": [{"url": "https://i/a", "width": 226}]},
                ]},
                "singles": {"results": [
                    {"browseId": "MPREb_single", "title": "Single", "year": "2021",
                     "type": "Single", "thumbnails": []},
                ]},
                "songs": {"results": []},
            }

    monkeypatch = pytest.MonkeyPatch()
    monkeypatch.setattr(ytm, "client", lambda: Fake())
    try:
        artist = ytm.artist("ytm:artist:UC_ling")
    finally:
        monkeypatch.undo()
    assert artist == {"name": "Linguistics", "imageUrl": "https://i/artist", "albums": [
        {"albumRef": "ytm:album:MPREb_album", "title": "Album", "artists": ["Linguistics"],
         "artistRef": "ytm:artist:UC_ling", "coverArtUrl": "https://i/a",
         "year": 2020, "releaseType": "album", "url": None},
        {"albumRef": "ytm:album:MPREb_single", "title": "Single", "artists": ["Linguistics"],
         "artistRef": "ytm:artist:UC_ling", "coverArtUrl": None,
         "year": 2021, "releaseType": "single", "url": None},
    ]}

    class NoAlbums:
        def get_artist(self, browse_id):
            return {
                "name": "Linguistics",
                "thumbnails": [{"url": "https://i/artist", "width": 544}],
                "albums": {"results": []}, "singles": {"results": []},
                "songs": {"results": [
                    {"videoId": "s1", "title": "Roads",
                     "artists": [{"name": "Linguistics", "id": "UC_ling"}]},
                ]},
            }

    monkeypatch = pytest.MonkeyPatch()
    monkeypatch.setattr(ytm, "client", lambda: NoAlbums())
    try:
        artist = ytm.artist("ytm:artist:UC_ling")
    finally:
        monkeypatch.undo()
    assert artist["albums"] == [{
        "albumRef": "ytm:top:UC_ling", "title": "Top songs", "artists": ["Linguistics"],
        "artistRef": "ytm:artist:UC_ling", "coverArtUrl": "https://i/artist",
        "year": None, "releaseType": None, "url": None, "trackCount": 1,
    }]


def test_ytm_search_album_artist_filters_and_routes(client, monkeypatch):
    calls = []
    monkeypatch.setattr(ytm, "search", lambda q, f, n: calls.append((q, f, n)) or [{"kind": f}])
    assert client.get("/ytm/search?q=Syro&filter=albums&limit=3").get_json() == {"albums": [{"kind": "albums"}]}
    assert client.get("/ytm/search?q=Syro&filter=artists&limit=3").get_json() == {"artists": [{"kind": "artists"}]}
    assert calls == [("Syro", "albums", 3), ("Syro", "artists", 3)]


def test_ytm_album_and_artist_routes_cache_and_errors(client, monkeypatch):
    album_calls = []
    artist_calls = []
    monkeypatch.setattr(ytm, "album", lambda ref: album_calls.append(ref) or {
        "title": "T", "tracks": [{"youTubeId": "v"}],
    })
    assert client.get("/ytm/album?ref=ytm:album:MPREb_1").get_json()["title"] == "T"
    assert client.get("/ytm/album?ref=ytm:album:MPREb_1").get_json()["title"] == "T"
    assert album_calls == ["ytm:album:MPREb_1"]
    assert client.get("/ytm/album").status_code == 400
    monkeypatch.setattr(ytm, "album", lambda ref: (_ for _ in ()).throw(ytm.InvalidRef("bad")))
    assert client.get("/ytm/album?ref=bad").status_code == 400
    for bad in ("ytm:album: MPREb_1", "ytm:album:MPREb_1\n"):
        with pytest.raises(ytm.InvalidRef):
            ytm._ref_id(bad, "ytm:album:")
    monkeypatch.setattr(ytm, "album", lambda ref: (_ for _ in ()).throw(ytm.NoTracks("no_tracks")))
    assert client.get("/ytm/album?ref=ytm:album:empty").status_code == 404
    assert client.get("/ytm/album?ref=ytm:album:empty").get_json() == {"error": "no_tracks"}
    monkeypatch.setattr(ytm, "album", lambda ref: (_ for _ in ()).throw(RuntimeError("boom")))
    assert client.get("/ytm/album?ref=ytm:album:fail").status_code == 502

    monkeypatch.setattr(ytm, "artist", lambda ref: artist_calls.append(ref) or {
        "name": "A", "imageUrl": None, "albums": [],
    })
    assert client.get("/ytm/artist?ref=ytm:artist:UC_1").get_json() == {
        "name": "A", "imageUrl": None, "albums": []}
    assert client.get("/ytm/artist?ref=ytm:artist:UC_1").status_code == 200
    assert artist_calls == ["ytm:artist:UC_1"]
    assert client.get("/ytm/artist").status_code == 400
    monkeypatch.setattr(ytm, "artist", lambda ref: (_ for _ in ()).throw(ytm.InvalidRef("bad")))
    assert client.get("/ytm/artist?ref=bad").status_code == 400
    monkeypatch.setattr(ytm, "artist", lambda ref: (_ for _ in ()).throw(RuntimeError("boom")))
    assert client.get("/ytm/artist?ref=ytm:artist:UC_broken").status_code == 502


def test_ytm_page_routes_answer_busy_when_gate_is_held(client, monkeypatch):
    gate = threading.BoundedSemaphore(1)
    gate.acquire()
    monkeypatch.setattr(app, "_YTM_GATE", gate)
    monkeypatch.setattr(app, "_YTM_GATE_WAIT", 0.05)
    try:
        for path in ("/ytm/album?ref=ytm:album:MPREb_busy", "/ytm/artist?ref=ytm:artist:UC_busy"):
            response = client.get(path)
            assert response.status_code == 503, path
            assert response.get_json() == {"error": "busy"}
    finally:
        gate.release()


def test_search_answers_rows_and_is_cached(client, monkeypatch):
    calls = []
    monkeypatch.setattr(ytm, "search", lambda q, f, n: calls.append((q, f, n)) or [{"videoId": "v", "title": q}])
    first = client.get("/ytm/search?q=Roads&filter=songs&limit=5").get_json()
    second = client.get("/ytm/search?q=roads&filter=songs&limit=5").get_json()
    assert first == {"tracks": [{"videoId": "v", "title": "Roads"}]}
    assert second == first
    assert calls == [("Roads", "songs", 5)]


def test_a_junk_limit_falls_back_to_the_default(client, monkeypatch):
    seen = []
    monkeypatch.setattr(ytm, "radio", lambda v, n: seen.append(n) or [])
    assert client.get("/ytm/radio?videoId=v&limit=lots").status_code == 200
    assert seen == [50]


def test_radio_answers_rows(client, monkeypatch):
    monkeypatch.setattr(ytm, "radio", lambda v, n: [{"videoId": "next", "title": "Next"}])
    assert client.get("/ytm/radio?videoId=v").get_json() == {"tracks": [{"videoId": "next", "title": "Next"}]}
    assert client.get("/ytm/radio").status_code == 400


def test_a_youtube_music_failure_is_a_502_not_a_crash(client, monkeypatch):
    def broken(*_):
        raise KeyError("contents")
    monkeypatch.setattr(ytm, "radio", broken)
    response = client.get("/ytm/radio?videoId=v")
    assert response.status_code == 502
    assert response.get_json() == {"error": "ytm_failed"}


def test_artist_radio_says_which_artist_it_found(client, monkeypatch):
    monkeypatch.setattr(ytm, "artist_radio", lambda q, n: ("Massive Attack", [{"videoId": "a", "title": "Angel"}]))
    assert client.get("/ytm/artist-radio?q=massive attack").get_json() == {
        "artist": "Massive Attack", "tracks": [{"videoId": "a", "title": "Angel"}]}


def test_artist_radio_uses_the_search_rows_radio_id(monkeypatch):
    class Fake:
        def search(self, name, filter=None, limit=None):
            assert filter == "artists"
            return [{"artist": "Nobody", "radioId": None}, {"artist": "Massive Attack", "radioId": "RDEMx"}]

        def get_watch_playlist(self, playlistId=None, limit=None):
            assert playlistId == "RDEMx"
            return {"tracks": [{"videoId": "a", "title": "Angel", "length": "6:19", "artists": [{"name": "Massive Attack"}]}]}

    monkeypatch.setattr(ytm, "client", lambda: Fake())
    artist, rows = ytm.artist_radio("massive attack", 10)
    assert artist == "Massive Attack"
    assert rows[0]["durationSeconds"] == 379
