# Dashboard icons

`make_sprite.py` builds `wwwroot/admin/icons.svg` from two sources.

## Phosphor

UI glyphs are [Phosphor Icons](https://phosphoricons.com) 2.1.1, the `@phosphor-icons/core`
package on npm, the version the Octo apps use. MIT licence, copied to `Phosphor-MIT.txt`.
Regular weight everywhere; Fill only for a state that is on or settled (a finished check, an
error). `icons.json` lists every glyph the dashboard uses.

## Brand marks

Each file in `brands/` is the service's own mark, sized for an icon. Nothing is redrawn except
where noted. The marks belong to their owners and are used only to name their service.

| File | From | Change |
| --- | --- | --- |
| `lastfm.svg` | [Simple Icons](https://simpleicons.org) 16.33.0 `lastdotfm` (CC0) | brand colour `#D51007` |
| `deezer.svg` | Simple Icons `deezer` | brand colour `#A238FF` |
| `discord.svg` | Simple Icons `discord` | brand colour `#5865F2` |
| `ntfy.svg` | Simple Icons `ntfy` | brand colour `#317F6F` |
| `youtube.svg` | Simple Icons `youtube` | brand red, plus the white play triangle YouTube's own mark has |
| `listenbrainz.svg` | [metabrainz/listenbrainz-server](https://github.com/metabrainz/listenbrainz-server) `frontend/img/listenbrainz_logo_icon.svg` | viewBox squared |
| `musicbrainz.svg` | metabrainz/listenbrainz-server `frontend/img/meb-icons/MusicBrainz.svg` | viewBox squared |
| `lidarr.svg` | [Lidarr/Lidarr](https://github.com/Lidarr/Lidarr) `Logo/Lidarr.svg` | the two 2px grey honeycomb textures removed: invisible at icon size, and 98% of the file |
| `slskd.svg` | [slskd/slskd](https://github.com/slskd/slskd) `etc/icon.svg` | editor markup removed |
| `acoustid.svg` | [acoustid/acoustid-server](https://github.com/acoustid/acoustid-server) `misc/favicon.svg` | editor markup removed |
| `navidrome.svg` | [navidrome/navidrome](https://github.com/navidrome/navidrome) `ui/public/safari-pinned-tab.svg` | that file is the outline only; the blue disc and white label of Navidrome's app icon (`ui/public/android-chrome-192x192.png`) are laid under it |

### Service badges

The `svc-*.svg` files are the import page's and Move to Octo's marks: each service's mark alone in
its own color on a 48 x 48 canvas, floating with no tile behind it. Marks are not redrawn, only
placed and colored. The `mig-*.svg` files are Move to Octo's other sources (Plex, Jellyfin, Emby,
any OpenSubsonic server, playlist files), simple marks drawn for Octo in each project's color.

| File | Mark from | Badge |
| --- | --- | --- |
| `svc-spotify.svg` | Simple Icons 16.33.0 `spotify` | black, mark `#1ED760` |
| `svc-apple-music.svg` | Simple Icons `applemusic` | the mark is the icon itself, `#FA243C` over white so the note shows white |
| `svc-youtube-music.svg` | Simple Icons `youtubemusic` | black, red disc `#FF0000` over a white disc so the ring and play show white |
| `svc-amazon-music.svg` | Wikimedia Commons `File:Amazon Music logo.svg` | black, the stacked music and smile emblem in flat `#25D1DA` (its gradients dropped) |
| `svc-tidal.svg` | Simple Icons `tidal` | black, mark in `currentColor`: white on the dashboard, the page's ink on the Family page |
| `svc-deezer.svg` | Simple Icons `deezer` | black, mark `#A238FF` |
| `svc-qobuz.svg` | Wikimedia Commons `File:Qobuz qbz icon.svg` | the icon's own letters in `currentColor` on black, corners rounded like the rest: white on the dashboard, the page's ink on the Family page |
| `svc-soundcloud.svg` | Simple Icons `soundcloud` | `#FF5500`, white mark |
| `svc-pandora.svg` | Simple Icons `pandora` | `#224099`, white mark |
| `svc-youtube.svg` | Simple Icons `youtube` | white, red mark with the white play triangle |
| `svc-yandex-music.svg` | Wikimedia Commons `File:Yandex Music icon 2023.svg` (Yandex LLC; public domain as simple geometry, Yandex's trademark) | black, the 2023 burst in its own `#FFBC0D`; its 22 x 22 path set on the 48 grid (4 to 44) in absolute points, nothing redrawn |

`make_sprite.py` copies `currentColor` as it is, so a mark that is white alone takes the color
of the page it sits on: the dashboard's `.imp-logo`, toast and Move to Octo set white, the
Family page's tiles its ink. `brands/svc-marks.sha256` pins the eleven `svc-*.svg` files (sha256
of each file, LF); the apps' `fixtures/brand-marks.json` is generated from them and records the
same hashes. The Rust tests in `brand_marks_tests.rs` check that every `b-svc-*` symbol is its
file as `make_sprite.py` writes it, and the pin. Change a mark, run `make_sprite.py`, then update
the pin and the apps' fixture together.

Octo's own logo is not in the sprite. It marks what came through Octo, so the dashboard shows it
once, beside the name.

The marks in `wwwroot/apps.js` are drawn straight into the Get the apps lists because the Family
pages do not load the sprite. They are the same files as octoplayer.app (`C:\OctoSite\src\icons`),
used as served:

| Mark | From | Use |
| --- | --- | --- |
| `apple` | Simple Icons `apple` path (`brand-apple.svg`; simple-icons 16.12.0 via `@icons-pack/react-simple-icons` 13.13.0; Simple Icons work CC0 1.0). The mark belongs to Apple Inc. | iPhone and Mac rows and tiles, in the ink color |
| `testflight` (`wwwroot/brand/testflight-40.png`, `testflight-60.png`) | Apple's TestFlight app icon as served at `https://developer.apple.com/assets/elements/icons/testflight/testflight-128x128_2x.png` (256 x 256), used with Brandon's OK (2026-12-11). Copied from octoplayer.app's `src/assets/brand/`, resized only (bicubic, no crop, no recolor). The mark belongs to Apple Inc. | inside the iPhone get pill, a 20 x 20 `<img>` (2x and 3x files) |
| `fdroid` | Simple Icons `fdroid` path, byte for byte (`brand-fdroid.svg`; simple-icons 16.12.0 via `@icons-pack/react-simple-icons` 13.13.0). The F-Droid logo is licensed CC BY-SA 3.0 by its authors (F-Droid). | inside the Android get pill (20 px), `#1976D2` |
| `android`, `ubuntu`, `fedora`, `arch` | Simple Icons paths and brand colors (simple-icons 16.12.0, CC0 1.0) | Android and Linux rows and tiles |
| `windows` | four plain squares drawn for Octo, not Microsoft's artwork | Windows row and tile |
| `clock`, `arrow-up-right` | Phosphor Regular 2.1.1, MIT | Coming soon, links that open outside |

The TestFlight icon is a picture, not a path, so it is an `<img>` beside the drawn marks; its
class carries no tap-target sizing, which would stretch it.
