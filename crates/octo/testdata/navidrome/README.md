# Navidrome databases

Made by running real Navidrome versions and using their API (invented people `mara`, `theo` and
`june`, generated audio). They keep every table and column Move to Octo reads, with the types and
values Navidrome stored; the other tables, the indexes and the unread columns of `media_file`,
`album` and `artist` were dropped to keep them small. The Last.fm and ListenBrainz keys are made up.

| File | Navidrome | What it shows |
| --- | --- | --- |
| `navidrome-0.52.0.db.gz` | 0.52.0 | The oldest Octo moves from: no library table, the queue names its current song |
| `navidrome-0.65.0.db.gz` | 0.65.0 | Two libraries, rules as blobs, the queue counts its current song, a missing song |
| `navidrome-0.52-to-0.65.db.gz` | 0.65.0 | A 0.52.0 database that 0.65.0 upgraded |
| `navidrome-develop.db.gz` | 0.65.0-SNAPSHOT (deb35084) | Every date is a whole number of milliseconds |

A test database for an import comes from the program it imports from. One written by hand only
repeats what the reader already expects.
