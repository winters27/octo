# Navidrome 0.64 answers for the album rule, the scan status and edits

What a real Navidrome answered on 2026-11-21 for the build-start spikes S4, S5, S8, S10, S11, S13,
S14 and S15 of round R1a (#162 + #159). Each file is one request: `request`, the user it ran
`as`, the HTTP `status` and the parsed `body` (a body that is not JSON is kept as text). Tokens,
salts and passwords are replaced with `<scrubbed>`.

## How they were made

- Scratch containers in Docker in WSL, never a real server: `deluan/navidrome:0.64.2` (the
  deployed version) and `deluan/navidrome:0.54.5` (for S8), each on its own empty data volume.
- A tiny music folder made with ffmpeg (3-second sine tones, FLAC and MP3), mounted at `/music`:
  - `Artist A/Split Album (part 1)` and `(part 2)`: one album split across two folders, same album
    tags, no MusicBrainz ids.
  - `Artist B/Tagged Album`: one FLAC and one MP3 carrying every album-level tag S10 asks about
    (`ALBUMVERSION`, `CATALOGNUMBER`, `ORIGINALDATE`, `RELEASEDATE`, `DATE`, the MusicBrainz album,
    release group and album artist ids, `ALBUMSORT`, `ALBUMARTISTSORT`, `DISCNUMBER`, `DISCTOTAL`).
  - `Artist C/Retag Album`: the songs retagged in place for S13 and S14 (only the comment changes,
    so the song id stays; the file is truncated and rewritten at the same path and inode).
- A second library over `/members/alex` (`Alex's library`, `defaultNewUsers: false`), as Octo's
  family service makes one, with one album.
- The admin was made through Navidrome's own first run (`POST /auth/createAdmin`); a non-admin
  `listener` through `POST /api/user`, then limited to library 1. The passwords were throwaway
  values for these scratch containers only (`spike-admin-162`, `spike-listener-162`).
- Four runs of 0.64.2 on the same data volume: defaults with the watcher off; `ND_DEVUISHOWCONFIG=false`
  with the watcher on (`ND_SCANNER_WATCHERWAIT=2s`); `ND_PID_ALBUM=musicbrainz_albumid|folder`; and a
  last run for the artist rows. Scheduled scans were off in every run.
- Requests were made with curl from inside WSL; Subsonic calls with `v=1.16.1&f=json`, native
  calls with `X-ND-Authorization: Bearer`.

## The files

| File | What it shows |
| --- | --- |
| `setup-*.json` | The first-run admin, the second library, the listener and its library list. |
| `s4-config-default.json` | `GET /api/config/config` as admin: 200, `config.PID.Album` nested under `config`. |
| `s4-config-listener.json` | The same as a non-admin: 403. |
| `s4-config-devuishowconfig-off.json` | With `DevUIShowConfig` off: 404 as admin (and as the listener, `-listener`). |
| `s4-config-pid-album-folder.json` | A changed `PID.Album` shows in the answer. |
| `s5-library-list.json` | `GET /api/library`: no `pidAlbum` key on any library at 0.64.2. |
| `s5-library-list-pid-album-folder.json` | Still no `pidAlbum` with a changed `PID.Album`. |
| `s8-ping-0.64.2.json`, `s8-ping-0.54.5.json` | `ping` carries `serverVersion` on both. |
| `s8-config-0.54.5.json`, `s8-library-0.54.5.json` | 0.54.5 has neither route: both 404 (`404 page not found`). |
| `s8-songs-0.54.5.json`, `s8-scan-status-0.54.5.json` | 0.54.5 rows (they already carry `libraryId: 1`, no `tags`) and its scan status. |
| `s10-songs.json` | Every native `/api/song` row at 0.64.2. |
| `s10-albums.json`, `s10-artists.json` | The album and artist rows; the album artist's MusicBrainz id is only on the artist row (`mbzArtistId`). |
| `s10-songs-pid-album-folder.json` | The rows again under `musicbrainz_albumid\|folder`: the split album becomes two albums. |
| `s11-getuser-own.json` | `getUser` for the listener's own name: ok, `adminRole: false`. |
| `s11-getuser-other.json` | The listener asking for another user: error 50. |
| `s11-getuser-admin-asks.json` | The admin asking for the listener. |
| `s13-scan-status-idle-0.64.2.json` | `getScanStatus` at rest. |
| `s13-s14-manual-scan.json` | An in-place retag, then `startScan` (quick): the scan status and the row sampled together. |
| `s13-s14-watcher-scan.json` | The same with no `startScan`: the watcher's own scan. |
| `s13-s14-watcher-scan-whole-second-mtime.json` | The watcher case with the file's time set to a whole second. |
| `s15-*.json` | The admin's and the listener's Subsonic catalog with a member library present. |

### The scan traces

Each `s13-s14-*.json` holds the write (`inodeBefore`, `inodeAfter`, `mtimeNs`), the scan status
before the write (`markBeforeWrite`) and at the end (`markAtEnd`), and `trace`: the samples where
anything changed, each a scan status read, the song's row (`comment`, `updatedAt`) and another
scan status read. `stillBracketCount` counts pairs of an earlier sample with the old row and a
later sample with the new row whose statuses `ScanMark::held_still_to` would call still; it is 0
in all three. `s14` compares the row's `updatedAt` after the scan with the file's modification time.

## What the answers say

| Spike | Answer at 0.64.2 |
| --- | --- |
| S4 | 200 with `config.PID.Album` while `DevUIShowConfig` is on (its default); 404 when it is off; 403 for a non-admin. |
| S5 | `/api/library` has no `pidAlbum` (keys: `id`, `name`, `path`, `remotePath`, scan times, totals, `defaultNewUsers`). Rows carry `libraryId` (1 and 2); 0.54.5 rows carry `libraryId` too. |
| S8 | `serverVersion` in `ping` on 0.64.2 and 0.54.5. 0.54.5 has no `/api/config/config` and no `/api/library` route at all: 404. |
| S10 | Row keys `catalogNum`, `originalDate`, `mbzReleaseGroupId`, `sortAlbumName`, `sortAlbumArtistName`, `releaseDate`, `updatedAt` present. No `mbzAlbumArtistId` and no `discTotal` key on song or album rows; disc total is `tags.disctotal`. Tag-map keys are lower case, and the map holds only tags without a column of their own (`albumversion`, `disctotal` here). |
| S11 | A non-admin's `getUser` for their own name answers the user with `adminRole`. |
| S13 | Manual and watcher scans both show `scanning: true` (with `count` and `folderCount` read as 0) while the row changes, then a new `lastScan`. No still bracket held around a changed row. |
| S14 | `updatedAt` equals the file's modification time to the nanosecond after an in-place retag (ext4 under WSL), for manual and watcher scans and for a whole-second time; it is the file's time, not the scan's. The deployed rclone mount was not reproduced. |
| S15 | The admin's `search3`, `getAlbumList2` and `getMusicFolders` include the member library, though it was made with `defaultNewUsers: false` and the admin was never added; the listener limited to library 1 sees none of it (`getSong` error 70). |
