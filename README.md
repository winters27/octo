<div align="center">

<img src="docs/images/octo-banner.webp" alt="Octo" width="100%" />

# Octo

**A self-hosted music service.**
Search any song and play it right away. Keep the ones you love as files on your own server.

[![License: GPL v3](https://img.shields.io/badge/License-GPL_v3-blue.svg)](https://www.gnu.org/licenses/gpl-3.0)
[![Rust](https://img.shields.io/badge/Rust-1.99-B7410E)](https://www.rust-lang.org/)
[![Docker Compose](https://img.shields.io/badge/docker-compose-2496ED)](https://docs.docker.com/compose/)
[![Downloads](https://img.shields.io/github/downloads/winters27/octo/total?label=downloads)](https://github.com/winters27/octo/releases)
[![CI](https://github.com/winters27/octo/actions/workflows/ci.yml/badge.svg)](https://github.com/winters27/octo/actions/workflows/ci.yml)

**[Get the Octo apps](https://github.com/winters27/octo-player/releases/latest)** for Android, iPhone, Windows, Mac and Linux · [Octo Player on GitHub](https://github.com/winters27/octo-player)

</div>

---

Octo gives a home server what a streaming app has: search that reaches past your own library, songs that play the moment you pick them, and radio that learns what you like. When a song is worth keeping, Octo downloads the best copy it can find, tags it and files it in your library, where it stays with no subscription.

**New: Octo is now its own music server, with its own web player.** Library, accounts, playlists, favorites and sharing run in one container, with no other music server to set up. New installs start this way.

**Already using [Navidrome](https://www.navidrome.org/)?** Octo keeps working in front of it exactly as before, and you can [move over](#move-to-octo) when you're ready.

![Searching Fleetwood Mac in the Octo desktop app, playing "Go Your Own Way" from Rumours, pressing + and watching Octo download it into the library](docs/images/demo.gif)

<sub>Recorded in the Octo desktop app on a real server: search, play, press <b>+</b>, and the song is downloaded into the library. The download is shown faster than it ran, and the Soulseek users the copies came from are renamed.</sub>

## What you get

- **Search everything.** Your own music comes first, then the songs and albums you don't have yet. Any of it plays straight away, streamed from YouTube.
- **Radio that learns.** Your Radio, discovery, artist and genre stations grow from what you play, plus optional genre and decade mixes from your own library.
- **Keep what you love.** Press **+** or heart a song and Octo downloads the best copy it can find from Soulseek or your own Lidarr, FLAC first, catches a "lossless" file that was made from an MP3, tags it, adds the cover and lyrics, and files it in your library. Whole albums work too.
- **Bring your music.** Import your liked songs and playlists from Spotify or any other service, see what you already have, and let Octo fetch the rest a few songs an hour. See [Importing your music](#importing-your-music).
- **Listen in any browser.** The [web player](#the-web-player) needs nothing installed, on a computer or a phone.
- **Apps for every device.** [Octo's own apps](#octos-own-apps) for Android, iPhone, Windows, Mac and Linux, and [any Subsonic app](#compatible-apps) everywhere else.
- **Yours to run.** The files are on your disk, everyone in the house gets their own login and their own stations, and there is nothing to pay each month.

## Get started

You need a computer that stays on, such as a home server, a NAS or a Raspberry Pi, with [Docker](https://docs.docker.com/engine/install/) installed.

```bash
git clone https://github.com/winters27/octo.git
cd octo
./install.sh
```

The installer asks a few questions, starts everything, and prints where to go next:

- **Do you want to connect to an existing Navidrome server instead?** Answer **no** (the default) and Octo runs its own music server. Answer **yes** and give Navidrome's address (a LAN IP, not `localhost`), and Octo sits in front of it.
- **Your music folder** on this machine: the music you have, and where downloads land. With Navidrome, choose the folder Navidrome reads.
- **A [Last.fm API key](https://www.last.fm/api/account/create)** adds Last.fm's suggestions to radio, scrobbling to Last.fm and the best ranked search. It's optional: without it, song radio, Discovery Radio, artist, genre and tag stations and artist pages run on Octo's own smart radio, and search finds outside songs through Deezer. From December 1, 2026 Last.fm only lets a key work while the account that owns it has Last.fm Pro.
- **A free [Soulseek account](https://www.slsknet.org/news/node/1)** lets Octo download the songs you keep. It's optional: leave the username blank and hearts download from YouTube. An existing [Lidarr](https://github.com/Lidarr/Lidarr) with working indexers can do the downloading instead.
- **Your heart download source:** Soulseek, YouTube, Soulseek then YouTube, or Lidarr. Change the order later under **Streams & hearts → Heart download priority**.
- **An [AcoustID user key](https://acoustid.org/api-key)** (optional): from January 1, 2027 AcoustID needs your own to name the exact recording of each download. Without one, Octo still checks each download's sound against the catalog's clip of the song. Leave it blank to connect AcoustID on the dashboard instead.
- **Mornye** (optional): your own Mornye server beside Octo, for songs Soulseek does not have (see [Your own Mornye (SpotiFLAC)](#your-own-mornye-spotiflac)).

When it finishes:

1. Open the dashboard at **`http://<your-host>:5274/admin`** and create the first admin, the account that runs this server. Octo then reads your music folder, and every setting is here. See [Admin dashboard](#admin-dashboard).
2. Add the people who listen on the dashboard's **Users** page, or with [Family](#family).
3. Press play in your browser at `http://<your-host>:5274/player/`, or point your music apps at `http://<your-host>:5274` and sign in with an Octo account.

With Navidrome, sign in to the dashboard with your Navidrome admin account and to the apps with your Navidrome login, and add people in Navidrome. Point the apps at Octo, not at Navidrome's own address: an app pointed there gets your library and nothing from Octo. If an app says the server is unreachable, Octo's answer says what to fix (usually the Navidrome address).

<details>
<summary><b>How the pieces fit</b></summary>

```text
   Music apps             Octo
 (Octo, Feishin, ...) ─▶  :5274
   Your browser             ├─▶ your music folder   the library
                            ├─▶ yt-dlp shim         instant streams
                            ├─▶ slskd               downloads
                            └─▶ your Lidarr         optional download source
```

Your apps and the web player talk to Octo. Octo reads your music folder, keeps the accounts, playlists and favorites, and adds search, radio and the songs you don't have, streamed from YouTube. Downloads land in the same folder.

**With Navidrome,** Navidrome keeps the library and the accounts. Octo adds its own parts, passes everything else to Navidrome, and asks it to rescan when a download lands in the music folder it reads.

**By hand, instead of with the installer:** copy `.env.example` to `.env`, set `SERVER_MODE=Octo` and `DOWNLOAD_PATH` (your music folder), and run `docker compose up -d`. For Navidrome, set `SERVER_MODE=Navidrome` and `SUBSONIC_URL` (its address). An install from before this setting has no `SERVER_MODE` line, and a blank one means Navidrome, so it goes on as it was.

**The starter Navidrome,** which earlier installers started beside Octo, still runs from the same `docker-compose.yml`, turned on by `COMPOSE_PROFILES=navidrome` in `.env`. Its own pages, where you add people, are at `http://<your-host>:4533`. Running `./install.sh` again asks whether to keep it.

</details>

## Octo's own music server

This part is new. Octo can serve your music by itself, with nothing else to run beside it:

- **Accounts.** Make them on the dashboard's **Users** page, choose who is an admin, and hand out API keys for apps that take one.
- **Several libraries.** Add folders such as kids' music or a second disk on the **Library folder** page, and choose who can play each one.
- **Library tools,** in the web player, for admins: edit tags and covers, join split albums, merge artists, and undo any of it. **Needs attention** lists what could use a fix.
- **Smart playlists,** whole-album downloads as one zip, and playlist files read from your music folder.
- **Your apps still work.** Octo speaks OpenSubsonic, plus Navidrome's own API, so Feishin connects either way.

## The web player

Open `http://<your-host>:5274/player/` in any browser and press play. Nothing to install, on a computer or a phone. It works with Octo's own music server and with Navidrome. With Octo's own server, your server's bare address opens it too; with Navidrome, that address still opens Navidrome's web app.

- **Your whole library,** plus search and radio that reach past it.
- **Time-synced lyrics,** with a tap on any line to jump there.
- **Gapless playback, crossfade and an equalizer,** with volume leveling and a sleep timer.
- **Press Ctrl+K** to find any song, page or action.
- **Share** an album or playlist with a link, and tune in to live radio stations. With Navidrome, sharing needs `ND_ENABLESHARING=true` there.
- **Wanted:** new and coming releases from the artists you watch.

Editing tags and covers, smart playlists and Needs attention need Octo's own server.

### Play on Music Assistant speakers (Sendspin)

Octo can play into [Music Assistant](https://music-assistant.io/) as one of its audio inputs over [Sendspin](https://www.sendspin-audio.com/). Music Assistant then plays it on any speaker, group or stereo pair. Octo's server decodes the songs itself, so the music keeps playing after you close the browser or lock your phone.

1. Set `OCTO_SENDSPIN_SERVER` to Music Assistant's address (`192.168.1.10` for port 8927, `host:port`, or a whole `ws://host:8927/sendspin` address) and restart Octo.
2. In Music Assistant, find the Sendspin client called **Octo**. Approve it, or pair it with the pairing token below. Then play its input on a speaker.
3. In the Octo player, open the devices list. **Octo** now sits beside your other devices. Move playback there, or control it from any of them.

| Variable | Default | What it does |
|---|---|---|
| `OCTO_SENDSPIN_SERVER` | off | The Sendspin server to connect to. |
| `OCTO_SENDSPIN_NAME` | `Octo` | The name Music Assistant and the device list show. |
| `OCTO_SENDSPIN_UNPAIRED_ACCESS` | `true` | Lets Music Assistant use the input once its operator approves it. Set it to `false` to require pairing. |
| `OCTO_SENDSPIN_USERS` | everyone | Comma-separated usernames that see the input in their device list. |

Octo keeps its Sendspin identity in `sendspin.json` in its config folder, and backups keep it too. To pair, enter its `pairing_token` (it starts with `SP:0`) into Music Assistant. Anyone with that token can pair with Octo's input, so treat it and the file like a password. One person plays to the input at a time: whoever starts playing there last takes it over. Radio stations stay on the device that plays them. The input needs Octo's own music server, not Navidrome.

## Move to Octo

**Move to Octo** on the dashboard takes you from Navidrome to Octo's own server when you're ready. Nothing moves until you ask, and you see what it found before it imports anything.

- **What comes across:** people, libraries, playlists (smart ones too), favorites, ratings, play counts, your plays with their dates, the dates your music was added, play queues, bookmarks, share links, internet radio stations, pictures you uploaded for artists, playlists and stations, and Last.fm and ListenBrainz connections.
- **What doesn't:** rules that keep one app's or some songs' plays from Last.fm. The review and the result name these and anything else Octo couldn't read.
- **You can run it again.** A second import brings what changed in Navidrome since and keeps what you changed in Octo. Afterwards the page lists any song that found no match in your music folder.
- **Your Navidrome database is only ever read.** Octo also saves a backup of its own data first.
- **Passwords:** nearly everyone keeps the password they use now. The review names anyone who needs a new one, and you set it there, so nobody is locked out. If you gave Navidrome its own `ND_PASSWORDENCRYPTIONKEY`, enter it there.
- **Going back:** you can return to Navidrome later, but changes you made inside Octo (playlists, favorites, ratings, shares and accounts) stay in Octo.

Octo has to see the file `navidrome.db`. With Docker, give it Navidrome's data folder, read-only, in a `docker-compose.override.yml` next to `docker-compose.yml`. For the starter Navidrome that is:

```yaml
services:
  octo:
    volumes:
      - ./navidrome-data:/navidrome-data:ro
```

Run `docker compose up -d`, stop Navidrome so its file is complete, and open **Move to Octo** with the path `/navidrome-data/navidrome.db`. After the import, restart Octo when the page offers it. Octo then reads your music folder, with progress on the dashboard.

Coming from somewhere else? It also reads Plex, Jellyfin, Emby, other Subsonic servers, Spotify, Apple Music, YouTube Music, TIDAL, Qobuz, Last.fm, ListenBrainz and playlist files.

## Try it in the cloud

No server at home? Each button below rents you a small server and starts Octo on it. These still start Navidrome beside Octo instead of using Octo's own music server. Octo is free; the host bills you for the server.

[![Deploy on Hostinger](https://assets.hostinger.com/vps/deploy.svg)](https://www.hostinger.com/docker-hosting?compose_url=https://raw.githubusercontent.com/winters27/octo/main/deploy/cloud/docker-compose.yml)
[![Deploy on Elestio](https://docs.elest.io/img/deploy-on-elestio.png)](https://dash.elest.io/deploy?source=cicd&social=dockerCompose&url=https://github.com/winters27/octo)
[![Deploy on RepoCloud](https://d16t0pc4846x52.cloudfront.net/deploylobe.svg)](https://repocloud.io/details/Octo/)

- **Hostinger** runs [`deploy/cloud/docker-compose.yml`](deploy/cloud/docker-compose.yml) on one of its VPS plans.
- **Elestio** runs the same file on a server of its own, with HTTPS in front, and makes up both passwords for you.
- **RepoCloud** has an AI agent read this repository and set Octo up on a VPS for you, billed by RepoCloud. It is not a fixed template, so check what it made.

Before you start:

- **Set the two passwords** in the host's environment settings, unless it makes them up for you: `NAVIDROME_ADMIN_PASSWORD` (the `admin` login for Navidrome, the dashboard and your apps) and `SLSKD_PASSWORD` (Octo's own login for slskd). Without them the deploy stops and says which is missing. Add `LASTFM_API_KEY` and your Soulseek login too, or set them later on the dashboard.
- **The disk fills with music.** Every song you keep is a file on that server, so pick a plan with room to grow.
- **Put HTTPS in front** before you sign in to the dashboard over the public internet. Octo itself serves plain HTTP on port 5274 (Elestio already adds HTTPS).
- **You are responsible** for what you download and for your host's terms of service.

## Octo's own apps

Any Subsonic app works with Octo. Its own apps, [Octo Player](https://github.com/winters27/octo-player) for Android, iPhone, Windows, Mac and Linux, are made for it: the music Octo finds sits beside your library, and keeping a song is just **Add to library**.

| Device | Get it from the [latest Octo Player release](https://github.com/winters27/octo-player/releases/latest) |
| --- | --- |
| Android 10 and newer | the `.apk`, or add [Octo's F-Droid repository](https://winters27.github.io/octo/fdroid/) so it updates through F-Droid, Droid-ify or Neo Store |
| iPhone, iOS 26 and newer | the [public beta on TestFlight](https://octoplayer.app/testflight/), or the `.ipa` with a sideloading app such as AltStore or SideStore |
| Windows | the `.msi` installer or the portable zip |
| Mac with Apple silicon | the `.dmg` |
| Linux | the AppImage, the Flatpak, the `.deb` or `.rpm`, the Arch Linux package or the portable zip |

Each version is one release with every device's file and what changed, and the apps you have installed update themselves.

![Home in the Octo desktop app](docs/images/players/desktop-home.webp)

- **Add songs to your library.** Press **+** on a song, an album or a search result and it joins your library.
- **One search for everything.** Your music comes first, then what Octo found, and all of it plays straight away.
- **Whole albums.** Every track shows, the ones you have are marked, and one press adds the rest.
- **Follow every download.** The downloads drawer lists what Octo is fetching for you and what it fetched lately. Each one opens to its log: what was searched, the copies found with their format, size and peer, the one chosen and why, every check, the tags, the cover and the lyrics.
- **Find songs.** Run a song's search again on your download sources (Soulseek, and Lidarr's releases), see every copy with its details, and pick the one you want. For a song you have, only a lossless copy can take its place.
- **Your stations on Home**, each with its own painted cover.

![An album in the Octo desktop app](docs/images/players/desktop-album.webp)

![A station in the Octo desktop app](docs/images/players/desktop-playlists.webp)

![The player in the Octo desktop app](docs/images/players/desktop-player.webp)

<table>
<tr><td width="33%"><img src="docs/images/players/phone-search.webp" alt="Search in the Octo Android app"></td><td width="33%"><img src="docs/images/players/phone-album.webp" alt="An album in the Octo Android app"></td><td width="33%"><img src="docs/images/players/phone-player.webp" alt="The player in the Octo Android app"></td></tr>
</table>

The apps work with Octo on its own server and with Octo in front of Navidrome, and as regular players with a plain Navidrome too. The newest features (playlist folders, songs found online in your playlists, Try another version) need Octo 2026.11.15 or newer. The source is at [winters27/octo-player](https://github.com/winters27/octo-player).

## Compatible apps

| Works | App | Platform |
|---|---|---|
| ✅ | [Octo's own apps](#octos-own-apps) | Android, iPhone, Windows, Linux |
| ✅ | [Feishin](https://github.com/jeffvli/feishin) | desktop |
| ✅ | [Supersonic](https://github.com/dweymouth/supersonic) | desktop |
| ✅ | [Sublime Music](https://github.com/sublime-music/sublime-music) | Linux |
| ✅ | [Arpeggi](https://www.reddit.com/r/arpeggiApp/) | iOS |
| ✅ | [Narjo](https://www.reddit.com/r/NarjoApp/) | iOS |
| ✅ | [Amperfy](https://github.com/BLeeEZ/amperfy) | iOS |
| ✅ | [DSub](https://github.com/daneren2005/Subsonic) | Android |
| ✅ | [Ultrasonic](https://gitlab.com/ultrasonic/ultrasonic) | Android |
| ✅ | [Tempo](https://github.com/CappielloAntonio/tempo) | Android |
| ✅ | [Audinaut](https://github.com/nvllsvm/Audinaut) | Android |
| ✅ | [SubTracks](https://github.com/austinried/subtracks) | Android / iOS |
| ✅ | [Sonor](https://sonor.fi) | Android, iPhone, iPad, Windows, Mac, Linux |
| ✅ | Tempus | Android |
| ✅ | most other Subsonic apps | |
| 🟡 | [Symfonium](https://symfonium.app/) | your stations' tracks, not free-text search (see below) |

<details>
<summary><b>Symfonium, and apps that search in older ways</b></summary>

**Symfonium** copies your library to the phone and searches only that copy, so a typed search
never reaches Octo. What does reach Octo is the copy itself: Symfonium pages through the whole
library with an empty `search3` query. Octo continues that walk past your last song with
your radio stations' tracks that you don't own yet, so they land on the phone as ordinary
songs. There they search, browse and play straight from YouTube like anything else, the station
playlists find their tracks, and hearting one downloads it exactly as it does from any
other app. What you can't do is search for any song at all: search on the phone only finds
what the stations have suggested.

- Run a full sync in Symfonium to pick up new suggestions. Stations are drawn again every
  `LASTFM_REFRESH_INTERVAL_HOURS` (12 by default), and Octo rebuilds the list when they change,
  or an hour after its last build.
- A song you heart shows up twice for a while: the song as it streams from YouTube, and the
  downloaded copy once it is in your library. The next sync after the list is rebuilt drops
  the streamed one.
- Controlled under **Behavior → Discovery for offline-search apps** in the admin dashboard
  (`ENABLE_SYNC_CATALOG`, `SYNC_CATALOG_CLIENTS`, `SYNC_CATALOG_MAX_SONGS`). Only apps listed
  there get the extra tracks, so apps that search the server keep a clean library view.

**Both search generations are supported.** Subsonic has two search endpoints, `search2` and
`search3`, and Octo answers either. This matters more than it sounds: DSub and Ultrasonic
choose between them based on whether *you* browse by tags or by folders, not on the server
version, so a folder-browsing user talks `search2`. Both formats are supported too: some
clients speak JSON, some (DSub) only XML.

**Amperfy** hides any song that has no file size. A song you don't own has none until Octo
learns the size of its stream, in the background or on the first play, so Amperfy is sent
a stand-in size of 1 until then and every song shows at once. Other apps get no size until
the real one is known. The list of apps treated this way is under **Playing songs you
don't own → Apps that hide songs without a size** in the admin dashboard
(`SIZE_FLAG_CLIENTS`, `Amperfy` by default).

</details>

## Updating

Octo checks GitHub every 6 hours for a newer release. When one is out, the dashboard says so at the top of every page, and **About** shows what's new.

### From the dashboard

On Linux with systemd, the installer offers a small update helper. With it, **About → Update now** installs the new release: the helper fetches it, pulls the Octo, yt-dlp shim and octo-sonic images published for it, and restarts them, and the dashboard shows each step. Nothing is compiled.

- Octo itself never gets access to Docker. It can only ask, by writing a file in its config folder, and only for the newest published release.
- The helper pulls the new release before it stops anything, so a failed pull leaves Octo running as it was. If the new release will not stay up, the helper goes back to the old one.
- An image that cannot be pulled (no network to `ghcr.io`) is built from the folder instead, and the dashboard says so when it was Octo's.
- It leaves the folder alone when Octo's own files have local changes, so it never pulls the published Octo over changes of your own. Your `.env`, `docker-compose.override.yml` and config are not Octo's files, so they never block it.
- In a folder that is not a git clone (`docker-compose.yml` copied by hand), the helper pulls and restarts Octo and every sidecar Octo publishes. Set `OCTO_IMAGE_TAG=latest` in `.env` there: the copied file names the release it came with, and the helper says so rather than pull that same release again. Other images, such as slskd, are left alone.

Each update reinstalls the helper from the new release as its last step. If **About** says the helper is out of date (that step failed, or it came with Octo 2026.10.05 or earlier), Update now stays off until you run the first command below in the Octo folder: an old helper would restart the same Octo and call it an update.

To add the helper to an existing install, reinstall it, or take it off again:

```bash
scripts/updater/install-updater.sh
```

```bash
scripts/updater/install-updater.sh --remove
```

### By hand

Without the helper, **About** shows the command for the new release. From the Octo folder:

```bash
git fetch --tags && git checkout --detach 2026.12.18
docker compose pull octo yt-dlp-shim octo-sonic || docker compose --profile source build octo-source yt-dlp-shim-source octo-sonic-source
docker compose up -d
```

Octo, the yt-dlp shim and octo-sonic are pulled, already built, for the release you have checked out; the part after `||` builds them from the folder only when the pull fails, for example with no network to `ghcr.io`. Re-running `./install.sh` also works: it does the same, and keeps your answers and every other line in `.env`, including ones you added or changed by hand.

Up to 2026.10.05 the last step was `docker compose build octo`. Octo is pulled now, so that builds nothing; if you changed Octo's own files and want them running, build it with `docker compose --profile source build octo-source && docker compose up -d` (see [Published images](#published-images)).

If you track `main` instead of releases, `git checkout main && git pull && ./install.sh` still works.

To turn the release check off, set `UPDATES_CHECK=false`, or switch off **Look for new releases** under **About**.

### Which version am I on

Releases are dated, so `2026.07.29` is the release cut on that day. Your running version is shown under **About** in the admin dashboard, and it is the single most useful thing to include in a bug report.

To pin to a release instead of tracking `main`:

```bash
git checkout 2026.07.29 && ./install.sh
```

### Published images

Every release publishes three images on GitHub's container registry, each for amd64 and arm64 (a Raspberry Pi 4 or 5 included), tagged with the release date and `latest`. Every push to `main` publishes them too, tagged `main` and the commit sha, never `latest`.

| Image | What it is |
| --- | --- |
| `ghcr.io/winters27/octo` | Octo itself |
| `ghcr.io/winters27/octo-yt-dlp-shim` | the yt-dlp shim beside it |
| `ghcr.io/winters27/octo-sonic` | octo-sonic, which reads each song for Sounds alike and transition profiles |

`docker-compose.yml` pulls all three, tagged with the release the folder holds, so no install compiles anything. `OCTO_IMAGE_TAG` in `.env` picks another tag for all three, such as `latest`.

To build one from the folder instead (changes of your own, or no network to `ghcr.io`), build its `-source` service. The build takes the name the running service pulls, so `up -d` then uses it:

```bash
docker compose --profile source build octo-source && docker compose up -d
```

`octo-source` is Octo itself; `yt-dlp-shim-source` and `octo-sonic-source` are the sidecars. A later `docker compose pull`, or Update now, puts the published image back. The update helper and `install.sh` build an image that will not pull by themselves, and `install.sh` also builds one whose folder changed since its release (on `main`, or with changes of your own), and says so.

An override from 2026.10.05 or earlier that made Octo pulled (`build: !reset null` and `image:` under `octo` in `docker-compose.override.yml`) is no longer needed. It does no harm; delete it when you like.

### Run without Docker

Every release also carries native Linux files beside its images, for a server you run under systemd:

| File | What it is |
| --- | --- |
| `octo-<release>-linux-amd64.tar.gz` | Octo for x86-64 |
| `octo-<release>-linux-arm64.tar.gz` | Octo for ARM64 (a Raspberry Pi 4 or 5 on a 64-bit OS included) |
| `octo-yt-dlp-shim-<release>.tar.gz` | the yt-dlp shim's Python source, with its pinned `requirements.txt` |
| `SHA256SUMS` | their checksums: `sha256sum -c --ignore-missing SHA256SUMS` checks the ones you downloaded |

The `octo` binary is copied out of the release's own image, so it is the very file Docker runs. Each Octo file holds `octo` with `wwwroot/`, `Assets/` and `data/` (the place data and the Octo Music Graph) beside it (Octo finds them there), `native-install.txt` (by which Octo knows it runs from these files, not from Docker; keep it), the licenses and an example `octo.service`. The shim's holds an example `octo-yt-dlp-shim.service`.

**What it needs:**

- **glibc 2.35 or newer:** Debian 12, Ubuntu 22.04 or newer, Fedora 36 or newer. RHEL 9 and its rebuilds (glibc 2.34) cannot start it; use Docker there.
- **For Octo:** the system's root certificates (`ca-certificates`; without them Octo stops at start, and its log says to install them), ffmpeg and fpcalc (on Debian and Ubuntu `ffmpeg libchromaprint-tools`), and the fonts covers are drawn with (`fonts-dejavu-core fonts-noto-cjk fonts-symbola`).
- **For the shim:** Python 3 with venv, ffmpeg, [yt-dlp](https://github.com/yt-dlp/yt-dlp) as its own binary (the shim keeps it up to date), and [deno](https://github.com/denoland/deno), which yt-dlp solves YouTube's challenges with.
- **For Octo's own music server,** nothing more: put the line `Server__Mode=Octo` in `/etc/octo/octo.env` before the first start. Without it, the example unit expects **Navidrome**, installed [its own way](https://www.navidrome.org/docs/installation/) and scanning the folder Octo downloads into.
- **slskd** stays optional, as with Docker.

**Install** on Debian or Ubuntu, as root (on ARM64, take the arm64 file and deno's `aarch64` zip):

```bash
apt install ca-certificates ffmpeg libchromaprint-tools fonts-dejavu-core fonts-noto-cjk fonts-symbola python3-venv curl unzip
useradd --system --home-dir /var/lib/octo --shell /usr/sbin/nologin octo
mkdir -p /srv/music && chown octo:octo /srv/music
sha256sum -c --ignore-missing SHA256SUMS

tar -xzf octo-<release>-linux-amd64.tar.gz -C /opt && mv /opt/octo-<release>-linux-amd64 /opt/octo
tar -xzf octo-yt-dlp-shim-<release>.tar.gz -C /opt && mv /opt/octo-yt-dlp-shim-<release> /opt/octo-yt-dlp-shim
python3 -m venv /opt/octo-yt-dlp-shim/venv
/opt/octo-yt-dlp-shim/venv/bin/pip install -r /opt/octo-yt-dlp-shim/requirements.txt
mkdir -p /opt/octo-yt-dlp-shim/bin
curl -fsSL -o /opt/octo-yt-dlp-shim/bin/yt-dlp https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp
chmod +x /opt/octo-yt-dlp-shim/bin/yt-dlp && chown -R octo:octo /opt/octo-yt-dlp-shim/bin
curl -fsSL -o /tmp/deno.zip https://github.com/denoland/deno/releases/latest/download/deno-x86_64-unknown-linux-gnu.zip
unzip -o /tmp/deno.zip -d /usr/local/bin

cp /opt/octo/octo.service /opt/octo-yt-dlp-shim/octo-yt-dlp-shim.service /etc/systemd/system/
mkdir -p /etc/systemd/system/octo.service.d
cd /etc/systemd/system/octo.service.d
t=glibc.malloc.mmap_threshold=131072
printf '[Service]\nEnvironment=GLIBC_TUNABLES=%s\n' "$t" > memory.conf
systemctl daemon-reload && systemctl enable --now octo-yt-dlp-shim octo
```

Then open `http://<server>:5274/admin`. In front of Navidrome, with none at the address in the unit, Octo starts anyway and tells every app it cannot reach Navidrome until it can. With slskd, add its address and login to `/etc/octo/octo.env` (`Soulseek__BaseUrl`, `Soulseek__Username`, `Soulseek__Password`); without it, add `Soulseek__Enabled=false`, so Octo does not look for slskd at start.

**Where things are** (the example units' paths; change them in the units):

| Path | What it is |
| --- | --- |
| `/opt/octo` | the release folder, replaced by the next release |
| `/var/lib/octo/settings.json` | what the dashboard saves (`OCTO_SETTINGS_PATH`). Everything else Octo keeps (caches, stores, held files) goes in the same folder. |
| `/etc/octo/octo.env` | settings of your own, one `Section__Key=value` per line, with the names `docker-compose.yml` passes (for example `Soulseek__BaseUrl=http://127.0.0.1:5030`). An `.env` name in this README, such as `YOUTUBE_DOWNLOAD_FORMAT`, is the variable `docker-compose.yml` maps to one of them. |
| `/srv/music` | your music, where downloads land (`Library__DownloadPath`); Octo's own server, or Navidrome, reads it, and it is the shim's `DOWNLOAD_ROOT` too |
| `/opt/octo-yt-dlp-shim`, `/var/lib/octo-yt-dlp-shim`, `/var/cache/octo-yt-dlp-shim` | the shim, its lookup cache, and yt-dlp's player cache |

Beside `/opt/octo-yt-dlp-shim/bin/yt-dlp` the shim keeps an unpacked copy of it (a `yt-dlp-unpacked-<hash>` folder) and runs that, because it starts faster; the `yt-dlp` file stays what it updates. Leave the folder alone: the shim removes old ones itself.

Octo listens on the port `ASPNETCORE_URLS` names in its unit (5274 there, 8080 when it names none).

**Updating:** when a new release is out, the dashboard's update card (About) shows these steps for this server, with its Octo folder and its CPU's file filled in, and all of them as one command to paste as root:

1. Download the new release's Octo file for your CPU, the shim's file and `SHA256SUMS`.
2. Check them: `sha256sum -c --ignore-missing SHA256SUMS`.
3. Replace `/opt/octo` with the new Octo folder (the card's command keeps the old one as `/opt/octo.previous`, to go back to), and the shim's `*.py` and `requirements.txt` with the new ones, delete the downloaded files (about 120 MB, the Octo Music Graph included), then run its `pip install -r` again.
4. Give Octo its memory setting, a small systemd file (`/etc/systemd/system/octo.service.d/memory.conf`), so memory Octo frees goes back to the system:

   ```bash
   mkdir -p /etc/systemd/system/octo.service.d
   cd /etc/systemd/system/octo.service.d
   t=glibc.malloc.mmap_threshold=131072
   printf '[Service]\nEnvironment=GLIBC_TUNABLES=%s\n' "$t" > memory.conf
   systemctl daemon-reload
   ```

5. Restart both services: `systemctl restart octo-yt-dlp-shim octo`.

`/var/lib/octo` stays as it is. Update now and the helper (`scripts/updater`) are for Docker installs, so a native Octo never offers them.

**Not included:** octo-sonic, which reads songs for Sounds alike radio and the transition profiles, links one FFmpeg version and stays Docker-only for now. Run its image beside a native Octo and point `RadioSources__SonicUrl` at it, or turn Sounds alike off (`RadioSources__SoundsAlike=false`).

If Navidrome's published library is separate from Octo's download folder, set `OCTO_SONIC_LIBRARY_ROOT` in the Octo process environment to the absolute path of the published library. Give Octo and octo-sonic the same read-only mount at that path and set octo-sonic's `MUSIC_ROOT` to match. With Compose, add the variable and mount to the Octo service and replace the sidecar's default music mount in your override. With the override set, Sonic queues indexed tracks and skips raw download arrivals. Leave the variable unset for a shared music folder.

<details>
<summary>The example units</summary>

`octo.service`:

```ini
[Unit]
Description=Octo music server
Wants=network-online.target octo-yt-dlp-shim.service
After=network-online.target octo-yt-dlp-shim.service

[Service]
Type=simple
User=octo
Group=octo
WorkingDirectory=/opt/octo
ExecStart=/opt/octo/octo
Environment=ASPNETCORE_URLS=http://0.0.0.0:5274
Environment=OCTO_SETTINGS_PATH=/var/lib/octo/settings.json
StateDirectory=octo
Environment=Library__DownloadPath=/srv/music
Environment=Subsonic__Url=http://127.0.0.1:4533
Environment=YouTube__ShimUrl=http://127.0.0.1:8080
Environment=GLIBC_TUNABLES=glibc.malloc.mmap_threshold=131072
EnvironmentFile=-/etc/octo/octo.env
Restart=always
RestartSec=5
RestartPreventExitStatus=78

[Install]
WantedBy=multi-user.target
```

`octo-yt-dlp-shim.service`:

```ini
[Unit]
Description=Octo's yt-dlp shim
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
User=octo
Group=octo
WorkingDirectory=/opt/octo-yt-dlp-shim
ExecStart=/opt/octo-yt-dlp-shim/venv/bin/gunicorn -b 127.0.0.1:8080 -w 1 --threads 128 --timeout 120 app:app
Environment=YTDLP_DIST_PATH=/opt/octo-yt-dlp-shim/bin/yt-dlp
Environment=YTDLP_PATH=/opt/octo-yt-dlp-shim/bin/yt-dlp
Environment=DOWNLOAD_ROOT=/srv/music
Environment=XDG_CACHE_HOME=/var/cache/octo-yt-dlp-shim
CacheDirectory=octo-yt-dlp-shim
Environment=META_DB_PATH=/var/lib/octo-yt-dlp-shim/meta.db
StateDirectory=octo-yt-dlp-shim
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

</details>

## Admin dashboard

`http://<your-host>:5274/admin`

Every setting has a form, every backing service has a live status indicator, and the **Raw Config** tab lets you edit the whole effective configuration as a JSON file if you'd rather work that way. Changes hot-reload: no rebuild, and no restart for most settings. The few that only apply after a restart are marked **Restart** where you edit them, and anything saved but still waiting on a restart is listed at the top of every page until you restart Octo.

### Signing in

The dashboard asks for an **Octo admin** account. The first time you open it, you create that
account: the first admin, who runs this server. After that, admins add people on the **Users**
page and choose who else is an admin. Passwords are stored sealed in Octo's config folder.

With Navidrome, the dashboard asks for a **Navidrome admin** account instead. Octo checks it with
your Navidrome and never keeps the password.

A browser stays signed in for 90 days after its last visit, across restarts. **Sign out** at the
bottom of the sidebar ends it now, and **Sign out everywhere** ends every browser and script
signed in as you. Losing the admin role or the account ends them too. With Navidrome that takes up
to an hour, and works as long as Octo has its own Navidrome admin sign-in: the admin login on the
**Music server** page, or a dashboard sign-in in the last day or so.

- **Locked out?** Choose **Use the recovery code** and type the code from `admin-recovery-code`
  in Octo's config folder (`docker exec octo cat /app/config/admin-recovery-code`). Each code
  works once, signs in for an hour, and can change settings but not library files. On Octo's own
  server it can also set a new password for an account, on the **Users** page.
- **Locked out with Navidrome?** The same code gets you in when Navidrome is down or its address
  is wrong. On an install with no Navidrome address yet, the code is also printed in
  `docker logs octo`. Setting the address restarts Octo, which ends a recovery sign-in; sign in
  with Navidrome after that.
- **Scripts** sign in the same way and keep the cookie. Keep the login in a file rather than
  on the command line, where it lands in shell history:

  ```bash
  # octo-login.json holds {"username":"admin","password":"..."}; chmod 600 it.
  curl -c octo.cookies -H 'Content-Type: application/json' -H 'X-Octo-Admin: 1' \
    --data @octo-login.json http://<your-host>:5274/api/admin/browse/auth
  curl -b octo.cookies -c octo.cookies -H 'X-Octo-Admin: 1' -X POST \
    http://<your-host>:5274/api/admin/update/check
  ```

- **Behind a proxy that signs people in** (Authelia, Authentik), set `ADMIN_SIGN_IN=off` to
  skip Octo's own sign-in. The dashboard shows a red banner while it is off, because anyone
  who reaches it can then change Octo.
- **A port of its own:** `ADMIN_PORT=5275` serves the dashboard only on that port and refuses
  it on 5274, so 5274 can face your music apps while 5275 stays at home. Uncomment the
  matching `ports` line in `docker-compose.yml`.
- With Navidrome, your Navidrome decides who is an admin. Left without an address, Octo adopts the
  one Navidrome it finds on your network, so check that the **Music server** page names yours.
- Ten wrong sign-ins from one address in 15 minutes make that address wait.
- Over plain HTTP the password crosses your network unprotected; put an HTTPS proxy in front if
  that matters to you.
- Saving settings, saving the raw config and restarting Octo each write a log line naming who
  did it.

Music apps never need the dashboard; they only use `/rest`. Keeping `/admin` and `/api/admin`
off a public hostname is still a good idea. Writes to the admin API must also carry an
`X-Octo-Admin` header, which a page on another website cannot add, so a site you visit cannot
change Octo through your signed-in browser.

Saved passwords, API keys, tokens and webhook addresses never come back out of the admin API:
they read as "(saved, not shown)", and saving that back keeps what is stored. A saved one is
also never sent to a new server address unless it is typed again with the address.

## Behind a reverse proxy

Octo works out who is really asking on every request, so its sign-in limits, the player keys behind
Listen first and the Lidarr webhook's limit count each person on their own. With Navidrome, Octo
passes that address on, so Navidrome's own sign-in limit counts each person too (and not everyone
as Octo), and its log names the real address in `remoteAddr=`.

**On Octo:** if a reverse proxy or tunnel runs beside Octo, list it under **Music server**,
**Reverse proxy**, **Trusted proxies** (the setting `Family:TrustedProxies`, environment
variable `FAMILY__TRUSTEDPROXIES`). Only a request from a listed proxy may name the person behind
it, through `X-Forwarded-For`; any other header is ignored. The dashboard names the address to
add when it sees a proxy that is not listed. Octo itself and anything else on the same machine
are listed already.

On Octo's own server that is all. The rest of this part is for Navidrome.

**On Navidrome:** Navidrome ignores forwarded addresses unless you opt in. Set
`ND_EXTAUTH_TRUSTEDSOURCES` (named `ReverseProxyWhitelist` before) to Octo's own address as a
single host (`/32`), and make that address one that never changes and that only Octo can use.
A private network that only Octo and Navidrome join does that, with Octo's Subsonic URL at
Navidrome's address on it. Octo stays on the default network too, as the starter does. For the
starter stack, a `docker-compose.override.yml` next to `docker-compose.yml`:

```yaml
services:
  octo:
    networks:
      default: {}
      octo-navidrome:
        ipv4_address: 172.30.0.2
  navidrome-starter:
    environment:
      ND_EXTAUTH_TRUSTEDSOURCES: 172.30.0.2/32
    networks:
      octo-navidrome:
        ipv4_address: 172.30.0.3

networks:
  octo-navidrome:
    internal: true
    ipam:
      config:
        - subnet: 172.30.0.0/24
```

Then set `SUBSONIC_URL=http://172.30.0.3:4533` in `.env` (or the Navidrome URL on the Music server
page, if you set it there), and run `docker compose config` to see that the file reads as you meant
before `docker compose up -d`. To check it works, make a wrong sign-in from a phone and read
Navidrome's log (`docker logs navidrome`): the `API: Invalid login` line ends in `remoteAddr=` and
the phone's address, not Octo's.

- **That setting lets Octo's address sign in as anyone.** Navidrome then trusts a `Remote-User`
  header from that address. Octo never passes such a header on from a client, and only Octo can
  reach Navidrome from that address on the private network. Keep `ND_EXTAUTH_USERHEADER` at its
  default `Remote-User`: set to `X-Nd-Authorization` or `X-Nd-Client-Unique-Id`, which Octo does
  pass on, anyone could sign in as anyone through Octo.
- A proxy in front of Navidrome that sets `X-Real-IP` itself overrides what Octo sends.
- It needs Navidrome and Octo on networks of their own: with `network_mode: host` there is no
  address to trust that only Octo has, so leave `ND_EXTAUTH_TRUSTEDSOURCES` unset there. Nothing
  breaks, Navidrome just sees Octo's address as before.
- The starter `docker-compose.yml` is unchanged: forwarding stays off until you set Navidrome's
  side.

## Family

Octo Family gives the people you share your music with accounts and libraries of their own.
Turn it on from the dashboard's Family entry. Members' music is kept next to yours in your
music folder with no setup, and stays out of your own library; see
[Where members' music lives](docs/family.md#where-members-music-lives). Music on rclone, SMB
or NFS storage: see [Cloud and network storage](docs/family.md#cloud-and-network-storage).

## Notifications

Optional push notifications for the download lifecycle, because Subsonic has no way to
tell you a starred track landed, or quietly settled for a lossy copy.

- **Two transports, either works alone**: [ntfy](https://ntfy.sh/) (paste a topic URL,
  subscribe to the same topic in the ntfy app) and Discord webhooks (rich embed with
  album art). A transport is on when its URL is set.
- **Six events, each with its own toggle** in the dashboard's Notifications tab:
  download started (did it find lossless, or is it settling?), download completed,
  lossless fallback, download failed, one summary per album instead of a ping per
  track, and Mornye could not pass its check (with a link to pass it on the dashboard).
- A **Send test** button verifies your URLs and tokens without waiting for a real
  download, and reports each transport's outcome separately.

---

## Frequently asked questions

### Is Octo a self-hosted Spotify alternative?

Yes, that's what it's for. Octo adds the parts of Spotify that a library player lacks: search across music you don't own, songs that play the moment you pick them, and radio that learns your taste. It stores and serves your library itself, or works in front of the Navidrome you already run. The difference from Spotify is what happens when you like a song: Octo downloads it as a real file into your library instead of renting it.

### Does this work with Plex / Plexamp?

No. Octo speaks the Subsonic API, not the Plex API. If you're a Plex user looking for a self-hosted service with discovery, the move is Octo on its own music server with its web player, or a Subsonic app such as Octo's own, Feishin or Arpeggi. [Move to Octo](#move-to-octo) can bring your Plex people, playlists, ratings and plays across.

### Do I need Navidrome?

No. Octo has its own music server, and new installs use it. If you already run Navidrome, Octo works in front of it exactly as before, and [Move to Octo](#move-to-octo) brings everything across when you're ready.

### How is this different from Navidrome's built-in radio?

Navidrome's radio plays songs from your existing library. Octo's radio reaches *outside* your library: smart radio finds songs that go with the one you picked, YouTube streams them, and Soulseek provides the keep-it-forever path. Navidrome alone gives you a great library player; Octo turns your library into a launchpad for discovery.

### Is my data going anywhere?

Octo's per-user play ledger and station snapshots stay in `/app/config/lastfm-radio-state.json`. It sends Last.fm only the artist, title, and tag lookups needed to build recommendations; it does not send the ledger, sign-ins, usernames, or stream URLs. On Octo's own server, accounts, playlists, favorites and plays stay in the same config folder. Continuous Radio URLs contain opaque, expiring in-memory session tokens rather than your sign-in. Every 6 hours Octo asks GitHub for its own release list, sending nothing but its version in the request's user agent; `UPDATES_CHECK=false` stops it. YouTube and Soulseek receive the ordinary outbound lookups needed for streaming and downloads. Once a listener connects Last.fm on the dashboard, Octo also sends that listener's plays (outside songs, and library songs unless left to Navidrome; artist, title, album and time) to their own Last.fm account, and with a ListenBrainz token set it sends the same plays to ListenBrainz.

### Do downloaded songs get tagged correctly?

Yes. Every download is identified before it is filed: the fingerprint service's answer, the music database and Deezer each offer the releases the song could be from, and every one is weighed against what was asked for and what the file is. A sure match tags the file with the full release set (album, original date, label, catalogue number, barcode, release type and status, the recording and release ids), measures its loudness for ReplayGain, and gives it the largest cover the cover chain can find. A doubtful match keeps the name that was asked for, fills only what is missing, and goes to the Review playlist as before. The Fetched songs page shows, under each row, which release won, by how much, and where each field came from. Octo then organizes the file per your `FolderStructure` setting (`Flat`, `ByArtist`, `Organized` or a `Custom` layout of your own) and has the library look at the folder again, so it appears in your library exactly like everything else you own. The details are under [Tags, covers and lyrics](#tags-covers-and-lyrics).

### Can it run on a Raspberry Pi?

Yes. Every image is published for amd64 and arm64, so a Pi pulls Octo, the yt-dlp shim and octo-sonic instead of compiling them (see [Published images](#published-images)). The yt-dlp sidecar does most of the CPU work; a Pi 4 or Pi 5 handles a single household's listening fine.

### What is the octopus on some covers?

It marks songs, albums and artists that are not in your library yet, so you can tell them apart in any app: a heart on one downloads it. Your own covers never carry it, it is never written into your files, and Octo's own apps mark these songs their own way. To show those covers plain, turn off **Mark outside covers** under Settings, Search and discovery, or set `COVER_BADGE=false` in `.env`. Apps that saved a cover earlier keep their copy until they refresh it.

On a small disk, mind the cover copies: Octo keeps each library cover it has shown in its config folder (`cover-cache/`), up to 1024 MB by default. Set `COVER_CACHE_MB` in `.env` to a smaller number of megabytes, or to 0 to keep none.

### How do I back up Octo?

Open **System → Backup & restore** in the admin dashboard to download a passphrase-encrypted `.octobkp` copy of Octo's own data: settings and saved sign-ins, accounts and Family, playlists Octo holds, imported lists, listening history, the lyrics, covers and song versions people picked, and Octo's own library. Your music files are left out, and so is Navidrome's own data when Octo runs in front of it, undo for library-wide changes, transition profiles (Octo reads them from your music again) and anything Octo can fetch again. To restore, inspect and stage an `.octobkp` file from the same page; Octo swaps it in cleanly on the next startup and keeps your previous files in a `before-restore-<date>` folder.

For file-level backup tools (rsync, Duplicati, Borg, ZFS), Octo also writes consistent automatic SQLite snapshots into `<config>/backups/` (keeping the last 7 by default, plus one right after an update changes a database). Snapshots hold the databases only, so back up `<config>/backups/` instead of the live `.db` files, together with the other files in `<config>/`.

---

<details>
<summary><b>Advanced: architecture, technical details, more FAQ</b></summary>

### What if I don't want to use Soulseek?

You can use YouTube, an existing Lidarr server or a Mornye server of your own, formerly SpotiFLAC (see [Your own Mornye (SpotiFLAC)](#your-own-mornye-spotiflac)), or disable automatic acquisition entirely.

Use **Streams & hearts → Heart download priority** in the admin UI to order Soulseek, YouTube, and Lidarr and independently choose whether each handles song hearts, album hearts, or both. Octo tries eligible sources from top to bottom and stops at the first success. `DOWNLOAD_SOURCE`, `DOWNLOAD_ON_STAR`, and `DOWNLOAD_ALBUM_ON_STAR` remain migration defaults for existing and env-only installations.

A song from YouTube lands as YouTube's own audio, the same for a heart, a play, an import or a family request. `YOUTUBE_DOWNLOAD_FORMAT` (**YouTube format** under **Streams & hearts, Hearts** in the dashboard) picks the file:

| Value | The file | Re-encoded |
| --- | --- | --- |
| `Opus` (default) | YouTube's best audio (Opus, about 160 kbps) as `.opus` | No |
| `M4A` | YouTube's AAC (about 128 kbps) as `.m4a`, for players that cannot play Opus | No |
| `MP3` | An MP3 encoded from YouTube's audio, which sounds a little worse | Yes |

A video that lacks the asked stream keeps its other one, still as it comes. Tags, the cover and lyrics are written into every format. Soulseek and Lidarr files are never changed, and songs already in your library stay as they are.

**Heart a song, get its album** (`DOWNLOAD_ALBUM_ON_SONG_STAR`, off by default) makes a heart on an outside song also fetch the rest of its album, through the album-heart sources, as a heart on the album would. The song itself comes first, and the album follows once the song is in your library. Songs you already have are skipped. When Lidarr takes the song, it brings the album itself. A family member's album songs are not starred for them; only the song they hearted is.

Lidarr works at album level, so enabling it for song hearts still fetches the song's full album. It is last and disabled by default; configure its URL, API key, root folder, and profiles on the Lidarr page, then enable the heart types you want in the priority list.

To stop downloading altogether, turn off both heart types for every source. On an env-only installation, set `Subsonic__DownloadOnStar=false` and `Subsonic__DownloadAlbumOnStar=false`. A heart on a song Octo found for you then downloads nothing and is not kept, because your library has no such song to favorite.

`RECORD_REQUESTED_BY` (on by default; **Show who asked** in Settings) names the Subsonic user who
asked for each download on its entry in **Fetched songs**, on the download notifications and in
the dashboard's In progress list, so on a shared library you can tell one person's acquisitions
from another's. A track that two people star while it is still downloading lists both, because
the second star joins the transfer already running rather than starting a second one.
Acquisitions Octo starts itself are unattributed, as are all entries written before this
existed. Turning it off keeps names out of Fetched songs, the download notifications, the In
progress list, Better quality and the Questions about downloads, entries written while it was on
included; Fetched songs and Questions say Hidden where a name is held back. Downloads that finish
while it is off, and the replacements Octo starts after a download while it is off, stay unnamed
in Fetched songs, Library actions and the trash, even after it is turned on again. Actions a
person took themselves keep their name in Library actions and the trash. Octo still keeps each
person's name with what they ask for, so each heart, hold and follow stays theirs, and the server
log names them.

A heart on a song you already have is a favorite in your library, straight away, and downloads
nothing. A heart on a song you do not have only downloads it; heart it again once it is in your
library to make it a favorite. That second heart may be on the same song the app still shows:
once the download has landed, Octo favorites the library's copy at once and fetches nothing.
`STAR_DOWNLOADS_FOR_REQUESTER` (off by default; **Favorite downloads when they land** on the
dashboard) makes Octo also favorite a download when it lands, for the person who hearted it; an
album heart then favorites the album. With it on, the heart stays on the song in that person's
apps the whole way: in their starred lists and on the song wherever it is listed while it
downloads, and on the song they hearted once its library copy is the favorite, where taking the
heart back takes the copy's favorite back too. Octo's own apps are left out,
because their star button means Add. The person's sign-in is held in memory
with the download until the song arrives (a password is first turned into a token, so the
password itself is never held), and a restart drops it.

### Why is Octo a refactor of [octo-radiostarr](https://github.com/winters27/octo-radiostarr)?

The earlier project leaned on SquidWTF (a public TIDAL proxy) for streaming. In April 2026 Tidal hardened their API and broke every TIDAL proxy at once. Rather than patch around it, Octo was rebuilt on two sources that don't depend on a single fragile vendor API: YouTube via yt-dlp, and Soulseek via slskd. The old repo is archived; new development happens here.


### Background

Octo is a full refactor of [octo-radiostarr](https://github.com/winters27/octo-radiostarr). That earlier project ran on SquidWTF + Tidal and broke when Tidal hardened their API in April 2026. Octo pivots to **YouTube via yt-dlp** for streaming and **Soulseek via slskd** for downloads, neither of which depends on a single fragile public API.

### Architecture

Four Docker containers in one `docker compose` stack (the diagram leaves out octo-sonic, the song reader for Sounds alike and transition profiles beside octo):

```
┌──────────────────────────┐         ┌──────────────────┐
│  Apps and the web player │────────▶│       octo       │──▶  your music folder
│  (Feishin, Arpeggi, …)   │         │   (port 5274)    │     (or your Navidrome)
└──────────────────────────┘         └──┬───────────┬───┘
                                        │           │
                              ┌─────────▼──┐    ┌───▼─────┐
                              │ yt-dlp shim│    │  slskd  │
                              │  sidecar   │    │ Soulseek│
                              └────────────┘    └─────────┘
```

- **`octo`** (port 5274): the music server, web player and dashboard, written in Rust. Personalized Radio, its state store, recommendation queue, and refresh worker all run in this process. On its own server it answers apps itself, from an index of your music folder kept in its config folder. With Navidrome it answers the endpoints that need enrichment and passes everything else through.
- **`yt-dlp-shim`** (internal): wraps `yt-dlp` behind two HTTP endpoints. Process-isolation keeps yt-dlp's frequent extractor breakage from affecting the rest of the stack.
- **`octo-sonic`** (internal): reads each song once for its transition profile, which the Octo apps use to blend one song into the next, and for how it sounds, for Sounds alike radio. `RADIO_SOUNDS_ALIKE=false` turns Sounds alike radio off; octo-sonic keeps making transition profiles.
- **`slskd`** (port 5030 for its web page, 50300 for other Soulseek users): Soulseek client with REST API. Octo authenticates and queues downloads, and slskd shares your library back, read-only (see [Sharing back on Soulseek](#sharing-back-on-soulseek)).

Navidrome is **not** one of them. `SERVER_MODE` says which library Octo uses: `Octo` is its own server, `Navidrome` (or blank) is the Navidrome you already have. Some details below are about Navidrome itself and only matter when Octo runs in front of it.

### Configuration sources

Octo reads from three sources, highest priority first:

1. `settings.json` (admin UI writes here, hot-reloads in ~500ms).
2. Environment variables in `.env` / `docker-compose.yml`.
3. `appsettings.json` shipped with the image.

The admin UI's "Config sources" tab shows the merged effective value for every key.

Last.fm Radio is enabled by default. `LASTFM_EXPOSE_AS_PLAYLISTS` and
`LASTFM_EXPOSE_AS_STREAMS` independently publish Octo stations in those two client
surfaces; both default to true. Playlist tracks retain normal playback quality.
Continuous streams are normalized to `LASTFM_RADIO_STREAM_BITRATE_KBPS` (96, 128, 192,
256, or 320; default 192). Octo warms persisted stations at startup, publishes only
stations with a complete starter track, and maintains a three-track runway in its
bounded 24-hour/512 MiB temporary cache. Unplayable tracks are rejected for 24 hours
and replaced through the normal refresh path; no prepared track is added to the music
library. **Start radio from this song** remains a one-time `getSimilarSongs[2]` queue.

#### Radio sources

That queue, and every station, draws on five sources and blends their answers:

| Source | What it gives |
| --- | --- |
| Octo Music Graph | songs and artists people play together, from Octo's own music catalog for smart radio and recommendations, built in; works offline, and nothing is sent anywhere |
| Last.fm | songs like the seed, by its artist and title; similar artists; tag charts |
| YouTube Music | YouTube Music's radio for the song, which knows uploads Last.fm never heard of (nightcore and phonk channels included); for an artist, the artist's radio |
| ListenBrainz | recordings people play alongside it, from ListenBrainz's open listening data; with a ListenBrainz token, LB Radio for artist and genre stations |
| Sounds alike | library songs that sound like it (tempo, timbre, loudness, harmony), from Octo's own analysis of every file |

Each song scores its source's weight, times how closely that source matched the seed itself,
times its place in the source's list; a song more than one source suggests adds up. A source
with only a few songs counts less. When the catalogs have fewer than 20 songs like the seed
itself, as with a YouTube upload tagged with its uploader for the artist, the seed's own tags
lead: the rest of its album (for a library downloaded from playlists, the playlist), library
songs with its genre, and the top songs for that genre. Similar artists to the seed's artist
join only when the source knows the artist, so an uploader's name never picks the music. A
nightcore, sped up or remixed seed whose original is known gets songs like the original too,
behind its album and genre. A title written "Artist - Title" is also looked up under the artist
it names. An album id starts from its first song, an artist id from artists like them. In song
radio a library song that sounds far from the seed slips down and one that sounds close moves
up.

Every radio song carries `octoSuggestedBy`, the source that counted most for it, and the Octo
apps show it in the song's info. Radio also learns from listening: a radio song played through
counts for its source and one skipped counts against it, per listener, and each listener's
weights lean on the sources they keep (never below 0.3 or above 1.5). The dashboard's Radio page
has the switches, the base weights (YouTube Music 1.0, Octo Music Graph 1.0, Last.fm 0.9, ListenBrainz 0.7, Sounds
alike 0.4), what radio has learned, and "Forget what radio learned". `RADIO_YOUTUBE_MUSIC`,
`RADIO_LISTENBRAINZ`, `RADIO_SOUNDS_ALIKE` and `RADIO_LEARN_FROM_LISTENING` switch them in `.env`.
YouTube Music and ListenBrainz receive the artist and title of the song a radio starts from.

Sounds alike runs in the `octo-sonic` service (bliss-rs). The same reading makes each song's
transition profile, which the Octo apps use to blend one song into the next, so octo-sonic runs
whether or not Sounds alike is on. It reads each song once, one at a time
with `RADIO_SONIC_PAUSE_SECONDS` between, only while nothing downloads, then keeps up with new
and changed songs; a damaged file costs only that file. On a network mount the first pass takes
a while, and the dashboard shows how far it is, with Pause and Start over. When an update changes
how transition profiles are measured, it reads each song once more, in the same way; the apps
keep the song's older profile until then, and the dashboard shows "Updating song profiles" with
how many are done. `SONIC_CPUS` (default
1) caps the CPUs it may use; never set it above the machine's count, or Docker will not start it.
It starts with the rest of the stack, so an update brings it without any change to `.env`. It is
pulled already built, like the yt-dlp shim; only without access to `ghcr.io` is it compiled
here, which takes several minutes and more memory than a small machine may have. `RADIO_SOUNDS_ALIKE=false` (or the switch on the Radio page)
turns Sounds alike radio off: octo-sonic then makes transition profiles only, and no longer works
out how songs sound. It reads the music as `nobody` (`SONIC_USER`, e.g. `1000:1000`
for a folder only its owner can read), on a read-only filesystem with a 2 GB memory limit. An
older `.env` with `COMPOSE_PROFILES=sonic` keeps working; the profile is no longer needed.

`GENRE_NORMALIZE` collapses the genres downloads arrive with into a list you can browse.
Rules are a pattern-to-genre table applied **in order, first match wins**, edited in the
dashboard (or as `Genre.Mappings` in settings JSON) because encoding structured rows in
`.env` is brittle; a broad-genre preset is one click away. A built-in blocklist drops
YouTube categories, format tags and years, and `GENRE_BLOCKLIST` (comma separated) adds to it; a list saved in the dashboard, even an empty one, wins. `GENRE_MAX`
caps how many genres a track keeps, and defaults to keeping what is already there so
switching normalisation on is not itself destructive; set it to 1 for one broad genre per
track. `GENRE_ON_EMPTY` decides what happens when nothing
survives: `Clear` removes the genre and is the default, because genre was previously only
ever written when non-empty and never cleared, so junk like "People & Blogs" survived
forever; `Leave` keeps it and `Unknown` writes `GENRE_UNKNOWN_LABEL`. A file that had no
genre and resolved to none is left untouched either way. `GENRE_FALLBACK=LastFm` fills a
blank genre from Last.fm's top tags, which needs `LASTFM_API_KEY` but not radio. This
applies to new downloads. To apply it to files already in the library, the **Tags & genres** page
has a re-tag tool: pick a scope, **Preview changes** walks every file and writes nothing, and only
then can you apply. Apply is withheld if you change the scope or the rules after previewing,
because it would write something other than what the preview showed. An undo that is cancelled
or cannot reach a file keeps that file's entry, so running Undo again finishes the job. Every one of its endpoints requires signing in with an admin
account (not the recovery code), because this rewrites tags.

Applying records each changed genre frame in `/app/config/genre-backfill-journal.jsonl`, which
backs a one-click undo. **Undo restores the genre and nothing else**: writing a tag rewrites the
whole tag block, so an unusual field the tag library does not model is lost on the first save;
entries are matched by file path, so a file moved afterwards stays changed; and if that journal
is gone there is no undo at all. Keep your own backup of the music folder. A run that is
interrupted by a restart is never resumed automatically, since restarting may be how you
stopped it.

Library actions let a user fix a wrong download from the player they are already using, by
adding the track to an action playlist Octo keeps (`LIBRARY_ACTIONS_PLAYLISTS`) or, if they
turn it on, by rating it (`LIBRARY_ACTIONS_RATINGS`). `LIBRARY_ACTIONS_ENABLED` is off by
default, and the feature stays inert even when on until at least one username is added to the
allowlist in the dashboard: **an empty allowlist means nobody, never everybody.** The action
names, which actions exist, and which star count maps to which action are all editable, and
five stars means Keep, which removes nothing, so the top of the scale is never destructive.
A replacement (Better quality, Wrong version, Wrong song) takes the original's place in
your library: it keeps the original's file name, title, album and album artist tags, so its plays,
favorites and playlist places stay with it. With Navidrome, the action history says whether
Navidrome kept it.

`LIBRARY_ACTIONS_DRY_RUN` is on by default, so the first run of a newly enabled install is a
rehearsal you can read before anything is real. Nothing is ever deleted outright: removed files
move to `LIBRARY_ACTIONS_TRASH_DIR` under the music folder, with a sidecar manifest so a restore
works even if the action journal is lost. On Octo's own server the trash keeps everything until you
empty it, from **Trash** in the web player; with Navidrome, only the retention sweep
(`LIBRARY_ACTIONS_TRASH_DAYS`, 0 to keep forever) really deletes. `LIBRARY_ACTIONS_POLL_SECONDS`
and `LIBRARY_ACTIONS_MAX_PER_CYCLE` bound how fast actions are noticed and applied.

`LIBRARY_ACTIONS_UPGRADE_PER_WEEK` (0, the default, is off) has Octo upgrade that many lossy
songs a week to lossless by itself, through Better quality, spread evenly across the week and
one at a time. It needs library actions on, Better quality switched on, someone on the
allowlist (it acts as the first person there) and, with Navidrome, Octo's Navidrome admin login to
read the library. It waits while anything else is downloading, takes songs it has never tried first, and
leaves a song alone for four weeks after trying it. With dry run on it only rehearses. Better
quality and this weekly upgrade search Soulseek for up to `SLSKD_UPGRADE_SEARCH_WAIT_SECONDS`
(default 90, 30 to 300) instead of the usual `SLSKD_SEARCH_WAIT_SECONDS`, because they look for
songs the quick search did not find. A change to it applies after a restart.

Two things to know before turning ratings on. Clearing a rating afterwards needs the rating
owner's own credentials, because Subsonic ratings are per user, so **Octo caches a replayable
Subsonic auth triplet per user in memory** for as long as it runs. And because no client asks
for confirmation before setting a star, a mis-tap is a request. The playlists carry no such
risk, which is why they are the default.

An app can also remove a song directly, without a playlist or a rating, through the
`octoLibraryActions` extension, which is only listed while library actions are on.
`getLibraryActions` tells the caller whether actions are on, whether they are on the allowlist,
whether it is a dry run, and how many days a removed file is kept. `libraryAction` with an `id`
and `action=remove` does exactly what the Delete playlist does, with the same allowlist, dry run
and quarantine, as the user whose credentials it carries, and answers with what happened. The
Delete action has to be on for it to do anything, and the caller has to be an admin.
The library is told right after (Navidrome by a scan), so the song leaves the library in seconds rather
than at the next scheduled scan. With `copy=true` (Library health removing a second copy of a song the library
keeps) the song is not refused when it is asked for again, since only that copy was unwanted. Both always answer in JSON.

Version 3 of the extension is what the apps' Library health fixes with. Every one of these needs
library actions on, the caller on the allowlist and an admin, and only rehearses while
dry run is on. `libraryAction` takes `action=` one of:

| Action | What it does |
| --- | --- |
| `restore` | puts a removed song back where it was, from the trash; `getLibraryTrash` lists the songs there and when each goes for good |
| `retag` | writes the tags sent (`title`, `artist`, `album`, `albumArtist`, `year`, `genre`, `track`, `disc`, `isrc`; an empty one clears it, except title, artist and album) into the file, in place, so your library keeps the song's id, plays and playlist places |
| `joinAlbum` | with `like=` another song's id, gives the song that song's album tags (title, album artists, release date, MusicBrainz album id, compilation, year), which mends an album your library shows as two |
| `cover` | finds the album's cover the way the Cover art page does and puts it inside a file that has no picture; `preview=true` only says what it found |
| `lookup` | the tags a download of the song would get, beside what the file says now; writes nothing |
| `undo` | puts back the last `retag`, `joinAlbum` or `cover` of the song, unless the file has changed since |

Each edit is kept in `tag-edits.json` beside the settings, with the tags before and after. With
Navidrome, one scan follows a few seconds later (a normal scan, never a full one).

`LIBRARY_ACTIONS_REVIEW` gives each allowed user a Review playlist, where Octo asks about the
downloads a person can settle by listening: AcoustID had never heard the recording, was not
sure of it, or heard another take of the song in a YouTube download. A YouTube
download AcoustID firmly hears as another recording (another song, a cover by another artist,
another version, or a live or other take nobody asked for) is not kept: the file is thrown away,
that video is never used for the song again, and Octo tries the next video, up to three. Names in
another script, an AcoustID link that does not hold up, or a same-artist or same-title recording
at the song's own length are kept and asked about instead. A download is asked about in the
playlist of the person who requested it when they are on the allowlist, and of every allowed
user otherwise. Answer by adding the track to an action playlist, by Keep (a fifth action that
removes nothing, on five stars by default), or by removing it from Review, which means "fine,
stop asking". Nothing in Review is ever acted on by itself, and a settled track is not asked
about again. `LIBRARY_ACTIONS_NOTICE_PREFIX` (`▸ ` by default) sets Octo's playlists apart
from the action playlists, since in one Octo asks you something and in the other you tell Octo
something, and `LIBRARY_ACTIONS_NOTICE_MAX` (default 100) is how many questions one playlist
holds at once; the rest wait their turn. `LIBRARY_ACTIONS_RATINGS_SCOPE` says where a star
counts as a command: `NoticeOnly` only on a track in Review or Duplicates, where the only
reason to rate it is to answer, and `Global` on any track. `Auto`, the default, is
`NoticeOnly` while either playlist is on and `Global` otherwise, which is how ratings behaved
before they existed.

`LIBRARY_ACTIONS_REVIEW_SWEEP_PER_HOUR` (0, the default, is off) has Review check music that
was already in the library too, that many songs an hour, and only while nothing is
downloading. It needs download verification on (`SLSKD_VERIFY_DOWNLOADS`) and AcoustID usable
(from January 1, 2027, your connected AcoustID account). It asks one person, the library keeper: the admin when they are
on the allowlist, otherwise the first allowed user. Besides the usual questions it asks when AcoustID
is sure a song is something else, or when a song runs much longer or shorter than the
recording it matched; those are questions too, never acted on by themselves. It stops while 50
of its questions wait for an answer, and a Keep on one sends nothing to AcoustID, since its
tags were never confirmed. Octo's own downloads are skipped, since each was checked when it
arrived if verification was on at the time; `LIBRARY_ACTIONS_REVIEW_SWEEP_OCTO_DOWNLOADS` checks
them too.

A sound AcoustID has never heard, or one only one person ever linked to the song in AcoustID, is
not left to you while the song as it streams from YouTube can say, the same question a new
download is asked. If the file sounds like a YouTube Music row with the song's title, artist and
length from the file's own album, it is counted as fine and nothing is asked. If it sounds nothing
like such a stream, Review gets a question that says so ("it sounds nothing like its YouTube
stream (47% of its bits differ)"). Anything the YouTube stream cannot settle (another version, a
video that may not be the song, no video) stays the question it was, so Review still decides
those. When the YouTube shim does not answer, or is busy with plays, the song waits instead of
becoming a question. When it finds the video but does not send it, the song is tried three times in
all, then it becomes the question it was. By default nothing is replaced because of the YouTube
stream, not even with the sweep's replacing on.

`LIBRARY_ACTIONS_REVIEW_SWEEP_AUTO_REPLACE_PREVIEW` (off by default) lets the sweep replace such a
song through Wrong song instead of asking, for when there are too many questions to go through by
hand. It acts only on the clearest case: the video is a YouTube Music row with the song's title,
artist and length, from the same album as the file's album tag and not a live album, and at least
42% of the file's bits differ from it (from 38% to 42% it is still asked about). It never acts on a
song with no tags, an ISRC tag, a star or a rating, on anything the YouTube stream cannot settle, or on the
re-check of Octo's own downloads; those stay questions. It needs what the replacing below needs
(Wrong song on, dry run off, the keeper on the allowlist), a download source other than YouTube
alone (`DOWNLOAD_SOURCE` Soulseek, Lidarr, or SoulseekThenYouTube, whose replacement then comes
from Soulseek only, never the YouTube fallback), so the replacement is held to the song's YouTube
stream like any download, and `LIBRARY_ACTIONS_KEEP_REPLACED` on, so the old file can be put back from
the trash (for `LIBRARY_ACTIONS_TRASH_DAYS` days with Navidrome). It counts toward the same
`LIBRARY_ACTIONS_REVIEW_SWEEP_AUTO_REPLACE_PER_DAY` and the same stop after three failures as the
replacing below. Review keeps a note of each replacement ("Octo replaced this: it
sounded nothing like its YouTube stream (47% of its bits differ)").

`LIBRARY_ACTIONS_REVIEW_SWEEP_AUTO_REPLACE` (off by default) lets the check replace a song that
clearly is another one instead of asking: AcoustID names a different song, by another title, at
least as sure as `SLSKD_MIN_MATCH_SCORE`. It goes through Wrong song as the library keeper, so
Wrong song must be on, dry run must be off and the keeper must be on the allowlist, and Review
keeps a note of what Octo heard ("Octo replaced this: AcoustID heard Artist - Title, 97% sure
(needs 85%)"). Another take or a remaster of the same song, a song of the wrong length and anything
AcoustID is not sure of are still asked about. So is a song anyone starred or rated: the admin's
marks and each Family member's are read with their own sign-in, and while anyone else has an account
on the server, or a member's marks cannot be read, the song is asked about too. At most
`LIBRARY_ACTIONS_REVIEW_SWEEP_AUTO_REPLACE_PER_DAY` (10) a day are replaced; past that, or after
three replacements fail in a day, the rest of the day's are asked about. "Re-check Octo's
downloads" on the dashboard checks every song Octo downloaded once more, at least 60 an hour even
with the hourly rate at 0, and then stops: the way to go over earlier downloads after changing the
match score.

`LIBRARY_ACTIONS_TAG_CHECK_PER_HOUR` (default 60, 0 is off) checks that many library songs an
hour against their audio, only while nothing is downloading, in AcoustID's spare lane. Each file
is fingerprinted and its one recording decided by its exact length; then its tags are held
against it: an album that names another take ("(Instrumentals)" on the vocal song), a live or
instrumental take whose title does not say so, a recording id or release track id from another
recording, and a live copy kept beside the studio copy under the same title. What disagrees is
listed in Library health under "Tags that disagree with the audio", with "Use the audio's tags"
per song and "Fix all sure ones" for songs whose recording the length or a single match decided.
Fixes are written in place and can be undone. Stray spaces in titles and albums are taken off by
the check itself when library actions may change files. Needs AcoustID usable; its place is kept
in `identity-sweep.json` beside the settings, so a restart carries on where it was.

"Check every song against YouTube" (Library actions, Review) compares each song already in the
library with its YouTube stream, once, the way a new download is compared when AcoustID cannot
place it. Songs downloaded before that check, or kept from before Octo, never had it. A song
AcoustID vouches for (by the tag check's last answer, or a lookup of its own) is passed over
quickly. A song that sounds nothing like a YouTube video whose title, artist and length are the
song's becomes a Review question, or is added to an open question AcoustID could not settle, whose
fingerprint is then never sent to AcoustID; one that may be another version, or has no YouTube
video, is left alone. Nothing is changed or removed. It compares `LIBRARY_ACTIONS_YOUTUBE_CHECK_PER_HOUR`
(default 30, 0 is off) songs an hour, one at a time and only while nothing is downloading, pauses while 50 library questions wait in Review,
and rests an hour when the shim stops answering. It needs library actions and Review on and
someone on the allowed list to ask. Where it is is kept in `youtube-check.json` beside the
settings, so a restart carries on; pressing the button again starts over.

`LIBRARY_ACTIONS_DUPLICATES` adds a Duplicates playlist per allowed user: recordings the
library holds more than once, side by side, the copy worth keeping first (lossless before
lossy, then the higher bitrate). Two files are copies only when they carry the same
MusicBrainz recording id and are the same version, so a live take, a remix, a radio edit or a
second part never is, and a file without a recording id is never grouped; Octo writes that id
on every download it confirms, and Picard does too. Octo only points copies out. Remove the
one you do not want with an action playlist; Keep, or taking a copy out of the playlist, says
the copies are on purpose and stops Octo asking about them. The library is walked every
`LIBRARY_ACTIONS_DUPLICATES_SCAN_HOURS` (default 24), with Navidrome through Octo's Navidrome admin login,
and the dashboard can start a walk at once.

`SLSKD_VERIFY_DOWNLOADS` (on by default) fingerprints each finished download with Chromaprint
and identifies it through AcoustID before it joins the library. From January 1, 2027 AcoustID
answers only for a person's AcoustID account: connect your free account once on the dashboard
(Soulseek, Verify downloads, AcoustID account, Connect AcoustID), approve Octo on acoustid.org,
and Octo keeps the key it is given in `/app/config/acoustid-link.json`, readable only by Octo's
own user. Disconnecting there forgets it; remove it at acoustid.org/my-keys too. A user key from
acoustid.org/api-key pasted under Paste a user key instead (`ACOUSTID_USER_KEY`) works in its
place. Until one is connected after that date, AcoustID is off and the Downloads card says so;
nothing is refused for it, and Octo checks each download's sound against the catalog's clip of the song instead. A
clip match proves the song, not the exact recording, so such a file is marked version not proven, and Tag from
MusicBrainz, Name files from the match and Find songs' which take wait for an account (the dashboard says so beside
each). When you connect, Octo re-checks the songs it downloaded without one. With Verify downloads off none of
that runs. Octo's published images bring Octo's own AcoustID application key,
which a blank `ACOUSTID_API_KEY` uses; a server built from source without one has AcoustID off
until an application key is set (the dashboard's Use your own AcoustID application says which
yours is). An application key of your own in `ACOUSTID_API_KEY` (or Settings) takes its place,
and `ACOUSTID_API_KEY=off` turns AcoustID off. A file identified as a different recording is
deleted and its peer and filename are remembered in `/app/config/rejected-peers.json`, so that
exact file is never downloaded again; entries lapse after 30 days and the Soulseek admin page
can forget them all at once. `SLSKD_MIN_MATCH_SCORE` (50-99, default 85) is how sure AcoustID
must be before its answer may reject anything, so raising it makes Octo *more* permissive,
because weaker matches are ignored rather than acted on. For hearts and plays, a file is kept
only when its sound proves it is the recording you heard; otherwise Octo keeps the version you
heard. For other downloads, a track AcoustID has never heard of is kept and marked not proven.
`SLSKD_TAG_FROM_MUSICBRAINZ` writes the matched recording's MusicBrainz title, artist, album
and year over the peer's own tags. `NAME_FROM_MATCH` goes one step further and names the file
from the match as well (artist folder, title, album and track number), so the path and the
tags come from one decision; it is off by default because a canonical name is not always the
one you file under, and it only ever names files Octo downloads and confirms. A YouTube
download that AcoustID names as another recording is thrown away, that video is never used for
the song again, and the next video is tried. Verification needs `fpcalc` in the runtime image
(`libchromaprint-tools`); without it the feature logs once and accepts everything. For hearts
and plays none of this decides: a heart's file is kept only when AcoustID is certain it is the
recording you heard, or when it is the very master you played, moment by moment; a file's own
tags can only rule it out. A song asked for with an ISRC (an album track Deezer listed) is also
held to that code: a file whose own tags carry it is confirmed even with no AcoustID key or
entry, and a fingerprint that names a recording spelled differently (a title in its own script,
or translated) is confirmed when MusicBrainz lists the ISRC on it. A different ISRC never
rejects a file, since re-releases are often given new codes. A recording only one person ever
linked to the sound is not proof on its own: it is confirmed when the song's own YouTube stream
sounds like the file, refused when a stream that can be believed sounds nothing like it, and
asked about otherwise.

The dashboard's Status page says when a check cannot run, in its Downloads card: "Octo is not
checking imported downloads by their sound. Turn it on" while verification is off, with a
switch that turns it on (an install whose `.env` was written from an older example may still
say `SLSKD_VERIFY_DOWNLOADS=false`); "AcoustID is off: Octo checks what played against the
catalog's own clip of each song, and keeps a copy only when it is the very master you played";
"AcoustID is not answering; hearts wait for it" while a heart holds for it; one line about the
AcoustID account while none is in use ("Connect your AcoustID account before January 1, 2027,
so Octo keeps checking downloads by their sound", with a Connect button, or "AcoustID is off
until you connect your AcoustID account" once lookups need one); and "AcoustID does not accept
the user key you pasted" once a pasted `ACOUSTID_USER_KEY` is refused, until another is pasted. The
yt-dlp shim's card says "Update the yt-dlp shim so Octo can check YouTube" for a shim too old to
answer the fresh lookups hearts check what played with, and Lidarr's card says "Waiting for
Lidarr's indexers" while hearts hold for them, and "Lidarr has no indexer that can search" when
none has automatic search on.

"Catch fake lossless files" on the Soulseek admin page (on by default) checks every download
that claims to be lossless for a lossy file converted to it. Octo decodes a few seconds from
several points in the track with ffmpeg and looks for the cutoff a lossy encoder leaves: about
17 kHz for a 128 kbps MP3, 19 kHz for 192, 20 kHz for 256 and 320. It needs a steep drop that
stays at the floor, so a recording that is simply quiet up high is never called fake. A likely
transcode is held back while the next lossless copy is tried, and kept when no peer has a
genuine one: it is still the right song, and the download record notes what it was likely
made from. The better-quality library action refuses a transcode as a replacement, and the
Duplicates playlist never suggests one over a genuine lossless copy.

`ACOUSTID_SUBMIT` sends answers back. When someone Keeps a track from Review that AcoustID had
never heard or was not sure of, Octo submits its fingerprint with the MusicBrainz recording it
belongs to, so the next lookup of that recording is a confident one. It needs your connected
AcoustID account, or a user key pasted in `ACOUSTID_USER_KEY` (from acoustid.org/api-key once
signed in), and sends the fingerprint, its length, the recording id and the file
format, never a file name, a path or a username. Nothing is sent in rehearsal mode, for a
track AcoustID named as something else, for a fingerprint other than the standard 120 seconds
(`SLSKD_FINGERPRINT_SECONDS`), or when no single MusicBrainz recording fits the track's title,
artist and length.

Each kind of dynamic station is configured on its own, so a listener can keep Your Radio
without collecting an artist radio per favorite band. `LASTFM_ENABLE_YOUR_MIX` and
`LASTFM_ENABLE_DISCOVERY_MIX` (both default true) switch those two stations,
`LASTFM_ARTIST_STATION_COUNT` (default 2) and `LASTFM_GENRE_STATION_COUNT` (default 3)
say how many of each to build, and 0 builds none. The defaults are what Octo has always
produced. All four take effect without a restart, and switching one off removes those
stations from clients on the next request.

Other Radio defaults use
`LASTFM_ENABLE_PERSONALIZED_STATIONS`, `LASTFM_ENABLE_DISCOVERY_STATIONS`,
`LASTFM_HISTORY_RETENTION_DAYS`, `LASTFM_DISCOVERY_PERCENT`,
`LASTFM_RADIO_TRACK_COUNT`, `LASTFM_REFRESH_INTERVAL_HOURS`, and
`LASTFM_MINIMUM_PLAYS`. Pinned categories are managed as
`LastFm.DiscoveryStations` in the existing Last.fm admin tab or settings JSON because
encoding structured rows in `.env` is brittle.

The in-process worker refreshes stale snapshots in the background while retaining the
last good version. Stations are drawn again every `LASTFM_REFRESH_INTERVAL_HOURS` (12 by
default), whether or not anyone is listening; plays never draw a station again early, so an app
that holds a station as a playlist keeps the same songs between refreshes. A listener's first
stations, and Your Radio once `LASTFM_MINIMUM_PLAYS` plays have taught it, come as soon as
there is something to build them from. When Last.fm gives no answer for one of a listener's
stations during a refresh (no connection, a rate limit, its time running out), that station keeps
its songs instead of dropping off the list, and Octo tries it again every 15 minutes until it can
be made or is no longer wanted; the dashboard's Radio page says when stations were kept this way. A
station Last.fm answered with too few songs goes as before. State is bounded and versioned in
`/app/config/lastfm-radio-state.json`; do not share that file across Octo instances
because cross-process locking is not supported.

### Made for you

Every listener gets three lists, made again every day from their own plays, on the Octo apps'
Home under **Made for you** and as read-only playlists in every other app:

- **New Releases:** albums, EPs and singles from the `NEW_RELEASE_ARTISTS` artists they play
  most (default 50), released in the last `NEW_RELEASE_WEEKS` (default 8), newest first, a few
  songs from each. Songs they already have are their own copies; the rest play right away and
  can be added with **+**. Release dates come from Deezer, which needs no key.
- **Rediscover:** songs they loved (played three times or more, hearted, or rated 4 or more)
  and have not played for `REDISCOVER_MONTHS` (default 6).
- **Deep Cuts:** songs played once or never, from the 15 artists they play most.

They are on by default; `FOR_YOU_NEW_RELEASES`, `FOR_YOU_REDISCOVER` and `FOR_YOU_DEEP_CUTS`
switch each off, as does the dashboard's Mixes page. Plays, hearts and ratings are your library's,
read as that listener, so a list is made the next time their app lists playlists. A library
bigger than 40,000 songs is read as far as its first 40,000.

### Mixes

`MIXES_ENABLED` adds genre and decade mixes drawn from each listener's own library, listed
beside the radio stations and served by Octo in the same way: per listener, read-only, and
never saved as ordinary playlists, so a rescan cannot empty one and nobody edits one by accident.
`MIXES_GENRES` and `MIXES_DECADES` choose the kinds. A genre or decade gets a mix once it has
`MIX_CREATE_AT` tracks (default 20) and loses it only below `MIX_REMOVE_BELOW` (default 10),
so one at the edge does not come and go, and `MIX_MAX_PLAYLISTS` (default 20) shows the
largest first. Genre tags that are years, and anything on the genre blocklist, never get a
genre mix of their own.

Each mix holds `MIX_TRACK_COUNT` tracks (default 100) with at most `MIX_MAX_PER_ARTIST` (3)
by one artist; the cap is never relaxed, so a mix that cannot be filled without breaking it
is shorter. A mix is a seeded draw that holds still for `MIX_REFRESH_HOURS` (24), so every
client shows the same tracks, and is then drawn again. `MIX_NEW_SHARE` keeps that percentage
of each mix, and of the Discovery Radio station, for tracks new to the listener: never played,
or added in the last `MIX_NEW_DAYS`. It is 0 by default, which changes nothing.
`MIX_NAME_FORMAT` names every mix, `{0}` being the genre, decade, year, country or artist
("{0} Mix" when empty).

`MIXES_YEARS` (off by default) adds a mix per year ("1994 Mix"), counted from the same read
of each listener's library as Made for you (up to 40,000 songs), with the same thresholds and
at most `MIX_MAX_YEAR_PLAYLISTS` (10) on top of `MIX_MAX_PLAYLISTS`, the years with the most
songs first. `MIXES_ARTISTS` (off by default) adds a mix for each of the listener's
`MIX_ARTIST_COUNT` (5) most played artists ("Radiohead Mix"): half the artist's own songs,
half songs in the library by similar artists (Last.fm's with a key, else the ones Octo's smart
radio knows), drawn again every `MIX_REFRESH_HOURS`. The artist cap holds for the similar
artists, never for the artist themself. An artist keeps their mix while they rank within
three places past the count, and one that falls further keeps it until it is a week old.

Every Octo list row in getPlaylists and getPlaylist carries `octoGroup` (octoLists version 2),
so an app can group Octo's lists: `genre`, `decade`, `year`, `country`, `artist`, `chart`,
`forYou`, `liked` or `station`.

Mix and station covers are drawn by Octo in the same design as the Octo apps' playlist
covers: the list's name in white over one of 48 painted backgrounds, picked to match the
colours of the covers of its first songs (a station's seed artist first), or its genre's or
decade's colour when those give none. The same list keeps the same background while its
music does. Under the words the background is darkened only as far as white needs, keeping
its colour. Names are set in [Inter](https://github.com/rsms/inter) 4.1 (SIL Open Font
License, shipped as `licenses/Inter-OFL.txt`); names in scripts Inter lacks use Noto CJK,
DejaVu or Symbola from the image. No cover carries an Octo mark. A picture in
`/app/config/covers` named after a mix or station (`Rock Mix.jpg`), or after its genre or
decade (`Rock.png`), replaces its cover, and replacing the picture shows without a restart.

### Charts

Every listener also gets read-only playlists of what is popular and new, in every app, read
from Apple Music's public web pages for the country Octo's server is in:

- **Popular right now**: the 50 most played songs (Deezer's chart, then Last.fm's, when Apple's
  cannot be read). The Octo apps show the same chart in search before anything is typed.
- **Best New Songs**: Apple Music's 100 picks of the week.
- **Trending Songs**: what is catching on this week.
- **Top Hip-Hop/Rap**, **Top Pop** and **Top Country**: the 50 most played songs of a genre.
  Any of Apple's genres can be added.

Songs the listener has are their own library copies; the rest play right away and are added
with a heart, like any outside song. A list is made with the listener's own sign-in and holds
still for 6 hours, so every app shows the same songs. A source or library that does not answer
keeps the last list rather than emptying it. Outside songs are left out while
`ENABLE_SEARCH_DISCOVERY` is off and follow `EXPLICIT_FILTER`, as the stations do. Covers are
drawn like a mix's, from each list's first songs. Apps that copy the library to the device
(Symfonium) get the lists' outside songs in their sync catalog, so the playlists find them there.

They are on by default, whether or not the mixes are. The dashboard's Mixes page picks them, or:
`POPULAR_NOW=false` turns Popular right now off; `CHARTS` lists the others in order (`new`,
`trending` and Apple genre numbers, default `new,trending,18,14,6`; empty for none);
`CHART_COUNTRY` is `auto` or a two-letter country such as `gb`.

Each listener can pick their own chart country and pin up to three more in the Octo apps' Charts
page; the dashboard's Charts card sets them for anyone. A pinned country adds every chart list
that is on, named after its country, such as `Popular right now · Japan`.

### Importing your music

To listen before downloading, import a list and turn on **Stream without downloading** on the
dashboard's **Import** page. The list then shows as a private, read-only playlist in apps
connected to Octo: songs you have play from your library, and the rest play straight from
YouTube. Heart one to keep it, the same way as any outside song. Once the copy is in your library,
the playlist plays it in the same spot.

The switch never downloads anything by itself. **Keep as playlist** and **Get missing songs** work
as before, and a list with either of them on still follows its link for songs added later. To
listen by streaming and hearts only, leave **Get missing songs** and download on play off.

The dashboard's **Import** page, and the same view in the Octo apps, shows what your library
has of the playlists and liked songs you bring from another service. A list can be kept as an
ordinary playlist of the songs you have, in the list's order, and filled in as the rest
arrive; its missing songs can go to the trickle, which fetches them a few an hour through the
same chain a heart uses (your library first, then each heart download source in order,
Soulseek's outage hold, Lidarr). It never starts a song while anyone's own download runs, and
waits out a Soulseek outage instead of taking a YouTube copy. Lists and the trickle live in
`/app/config/imports.json` and `imports-trickle.json` (and the recordings the music database named for each list's ISRCs in `imports-isrc.json`), so a restart carries on.

A file or pasted list called Liked Songs (or Loved Tracks, Liked Music and the like) is read as
that person's likes: the songs your library has become their favorites, with the day each was
liked when the file says it, and the rest join them as they arrive. The albums and artists saved
in Spotify's own export are liked too. A like never starts a download, one you take back in Octo
stays taken back however often you import the list, and any other playlist likes nothing. On
Navidrome, the likes go in signed in as their owner, so someone outside the family may have to
open a music app connected to Octo first (`imports-likes.json` remembers which likes were given).

No account, app or key is needed. For Spotify, Apple Music, YouTube Music, Amazon Music, TIDAL,
Deezer, Qobuz, SoundCloud, Pandora and YouTube, the page walks you through TuneMyMusic's free
export to a file, private playlists and liked songs included, and the file comes back to
Octo. Octo also reads every song of a public Spotify playlist or album by its link (if Spotify
gives only part of it, the list says so and what to do), a CSV from Exportify or Soundiiz (any
CSV with a title and an artist column), the zip from Spotify's own **Download your data**, and
a plain list of one Artist - Title a line, from a file or pasted. `IMPORTS_SONGS_PER_HOUR` (20) paces the trickle and `IMPORTS_REFRESH_HOURS` (6)
reads lists from a link that are kept or fetching again, so new songs there reach them.

Lists an earlier version saved from a Spotify account sign-in stay, matched and fetched like any
other list, but are not read again; import a TuneMyMusic file to bring one up to date, or
remove it. Old `IMPORTS_SPOTIFY_CLIENT_ID` and `IMPORTS_SPOTIFY_REDIRECT_URI` lines in `.env`
are ignored and can be deleted.

### Download path on Windows and manual installs

`DOWNLOAD_PATH` in `.env` is a HOST path: it is bind-mounted as `/music` into the octo, yt-dlp-shim, and slskd containers, and it is the only path you change to move the library. Container-side settings (Octo's `Library__DownloadPath`, slskd's downloads dir) stay `/music`.

- **Windows (Docker Desktop)**: use forward slashes, e.g. `DOWNLOAD_PATH=E:/Media/Music`. Do not put a drive-letter path in the admin UI's download path field; that field is a path inside the container.
- **Manual installs** (not using the bundled compose file): slskd's `directories.downloads` must resolve to the same directory Octo's `Library:DownloadPath` points at, or Octo will never see finished downloads. Set it with the `SLSKD_DOWNLOADS_DIR` environment variable, and note that a value set in `slskd.yml` overrides that env var (slskd precedence: env vars < yaml).

### Existing Lidarr setup

Set `LIDARR_URL` and `LIDARR_API_KEY`, restart Octo, then open the **Lidarr** admin tab to test the connection and choose its root folder and profiles. Enable and position Lidarr under **Downloads → Heart download priority**. Octo does not install or configure Lidarr's indexers or download client.

The selected Lidarr root and Octo's music folder (with Navidrome, the library root Octo uses) must expose the same underlying files. Their container paths may differ: Octo translates the imported path relative to the selected Lidarr root. For example, Lidarr `/data/music/Artist/Album/file.flac` can map to Octo `/music/Artist/Album/file.flac` when both mounts point at the same host directory.

A heart downloads the song you heard. When the artist has no music in your Lidarr yet, Octo asks Lidarr for the album you were listening from; otherwise your other sources look for it. A download is kept only when its sound proves it is the recording you heard: AcoustID must be certain, or it must be the very master you played, moment by moment. A file's own tags can rule it out but never prove it. When nothing can be proven yet, Octo keeps the version you heard and keeps looking for a better copy it can prove. A song you heart without playing waits for one play. Hearting a whole album keeps the tracks Octo can prove and holds the rest until you play them, or until you choose Keep these anyway. Octo's published images bring Octo's own AcoustID application key; from January 1, 2027 AcoustID also needs your free AcoustID account, connected once under Soulseek, Verify downloads (a server built from source without Octo's application key needs one of your own). Tick On Grab and On Health Restored in Lidarr's webhook.

Those two webhook events (beside On Release Import, in Lidarr's Settings, Connect, on the webhook pointed at Octo) let a heart waiting for Lidarr's indexers go on the moment they search again; without them Octo still reads Lidarr's health at the import poll pace. Such a heart needs nothing from you: it goes on by itself once the indexers search again. A kept copy waiting for Lidarr's download needs nothing from you either: it plays from where it waits, and joins your library once Lidarr's download for that artist is over. A song held while AcoustID is off and a hearted album's held tracks are listed under In progress on the dashboard's Fetched songs page, with Keep anyway or Keep these anyway for the person they wait for. While Show who asked is off, the dashboard lists those people as Listener 1, Listener 2 and so on, never by name.

When a download Octo asked Lidarr for leaves Lidarr's queue while its download client lists nothing else, Lidarr gives no proof that it is gone, so Octo keeps following it, and taking every heart back does not settle it either. The dashboard's Lidarr card then lists it ("Octo is still following a Lidarr download it cannot see: Artist - Album") with **Put Lidarr back**: once you have checked the download client, that counts the download gone, ends the follow and gives Lidarr back what Octo changed for that album.

Octo compares times on Lidarr's own clock, read only from what Lidarr stamps itself (its commands, its history and its queue), so the clock of a reverse proxy in front of Lidarr never counts.

A heart through Lidarr keeps the same promises as one through Soulseek. Lidarr brings the whole album, so a song already in your library is deleted from what it brought (an MP3 you own is queued for Better quality instead), a song removed with a library action stays removed, and what Octo adds to Lidarr stays unmonitored, so Lidarr does not fetch the songs Octo moved into its own layout again; when Octo's search brings nothing it keeps, what Octo added is taken back out of Lidarr, never off the disk. Every song Lidarr imports then goes through the same pipeline as a Soulseek download: the checks by sound above, the spectrum check, release matching, tags, ReplayGain, lyrics and your folder layout.

A heart waits for Lidarr's import, up to `LIDARR_IMPORT_TIMEOUT_SECONDS` (default 1800), and any song that did not land (Lidarr found nothing in time, or the file failed a check) goes to the next source in **Heart download priority**, which skips the songs that did. The wait never blocks playback or later hearts. `LIDARR_COMPLETION_MODE=Accepted` (default) sends a notice when Lidarr accepts the search and one for the album when an album heart lands; `Imported` also sends one when a track heart's album lands, and one when an import fails or times out.

#### Leave hearted albums to Lidarr

Turn on **Leave hearted albums to Lidarr** on the Lidarr page (`LIDARR_KEEPS_ALBUMS=true`, off by default) when Lidarr should own the albums you heart: find them, name them, judge their quality and keep track of them. What the rest of this section says about Octo checking, moving and taking out what Lidarr brings is for the setting off.

- A hearted album goes to Lidarr first, whatever your order of sources. Octo adds the album when Lidarr lacks it (and its artist, with none of their other albums monitored), monitors that album, and has Lidarr search. It works the same for an artist you already have in Lidarr: an unmonitored album is turned on, and a partly there one is completed.
- The other sources only get albums Lidarr doesn't know. While Lidarr looks, nothing else fetches the album or a song on it, so no second copy turns up.
- The album's row says where Lidarr is: searching, downloading, waiting for you in Lidarr's Activity page, or nothing found yet. When nothing is found Octo has Lidarr look again each day for a week, then once a week. Restarts and missed webhooks don't matter.
- Once the files are in, the row is done and the album becomes a favorite for everyone who hearted it in an app whose heart means favorite. If Octo no longer has that person's sign-in, it happens the next time their app talks to Octo, within 30 days.
- A hearted song still follows your order of sources. When it is Lidarr's turn, Lidarr gets the song's whole album and keeps it.
- Taking a heart back leaves the album in Lidarr. If nothing was found or downloading yet, Octo turns off the monitoring it turned on. It never deletes anything from Lidarr.
- Octo never moves, renames, retags, replaces or deletes a song in one of Lidarr's artist folders, except songs Octo put there itself. Tag edits, better-quality replacements, the file layout, covers, explicit marks and the library checks all leave those songs alone and say so.
- Turning the setting on or off counts for new hearts. Hearts already on their way finish the way they started.

### Your own Mornye (SpotiFLAC)

For songs Soulseek does not have, Octo can ask a Mornye server you run yourself. Mornye is the SpotiFLAC Python module under its new name (since October 2026), and an older SpotiFLAC (5.x) still works the same way. It is off by default. Octo includes no Mornye, no extensions and no places to download from: Mornye (its Python module, `pip install mornye`, or its Docker image) loads the extension registry you choose, it installs every extension your registry lists by itself, and what it can find depends on them. Octo finds the song in Mornye's catalog (by ISRC first, then by artist, title, version and length), asks Mornye to save it into a hidden folder of the music folder, and checks the file like a Soulseek download: its length, the version its own title names, AcoustID and the spectrum. A file that fails is thrown away and the next source is asked. A file that passes is tagged by Octo, never by Mornye's tags alone.

1. In `.env`, add `spotiflac` to `COMPOSE_PROFILES` (`COMPOSE_PROFILES=spotiflac`, or `COMPOSE_PROFILES=navidrome,spotiflac` with the starter Navidrome), set `SPOTIFLAC_REGISTRIES` to your registry's address and `SPOTIFLAC_WEB_TOKEN` to a long random string, then run `docker compose up -d`. This gets Octo's Mornye image ready (Mornye's own published 1.0.5 image, pinned by digest, with Octo's small helper added; about 2 GB to download the first time, cached afterwards) and starts it beside Octo, with the music folder mounted at the same path.
2. Mornye installs every extension your registry lists by itself, when it starts and again every hour. Its page on port 8010 (`SPOTIFLAC_PORT`, opened with `?token=` and your token) shows them.
3. In Octo's dashboard, open **Mornye (SpotiFLAC)**, set the address to `http://spotiflac:8000` and the same token, press **Test connection**, turn on **Download with Mornye** and save. (Or set `SPOTIFLAC_ENABLED=true` and `SPOTIFLAC_URL=http://spotiflac:8000` in `.env`.)

Mornye takes Soulseek's place in **Heart download priority**: after Soulseek finds nothing (the default), before it, or before it only for songs written in Chinese, Japanese, Korean or Thai script. With Soulseek off, Mornye is asked alone. A Mornye running elsewhere works too (`mornye --web --host 0.0.0.0 --web-token <token>`): it must see Octo's music folder, and **Music folder in Mornye** says where when its path differs. Multi-user mode (`--web-multiuser`) is not supported, since it saves into each account's own folder.

**Pass Mornye's check:** some extensions reach their downloads through a gateway that first checks a person is there. Mornye passes that check by itself; when it cannot, it pauses that gateway for a while, and songs only Mornye could bring fail until it passes (Octo says so on the download, and sends one push with a link). On the dashboard's Mornye page, **Pass Mornye's check** ends Mornye's own pause, asks Mornye again for the last song it could not get so that Mornye opens its check, and shows you Mornye's own check browser, live, to pass with your own mouse or finger. Octo never clicks or types into it by itself, and keeps a pause the gateway itself asked for. It needs `SPOTIFLAC_WEB_TOKEN`, and Octo's `spotiflac` service (or `SPOTIFLAC_ASSIST_URL` pointing at a Mornye running Octo's image). Once it passes, songs ask Mornye again; the ones it could not get during the pause need a heart again.

**Coming from SpotiFLAC:** the `spotiflac` service now runs Mornye, at the same address, with your `.env` unchanged. Mornye keeps its own settings folder (`spotiflac-data/mornye`) and installs your registry's extensions into it by itself on its first start. Your old SpotiFLAC folder is left as it was.

**Which Mornye:** the `spotiflac` service runs Mornye 1.0.5, Mornye's release with its dependencies pinned. `SPOTIFLAC_BUILD_REF` is no longer read; to run another Mornye, set `SPOTIFLAC_IMAGE` to its image (for Mornye 1.1.0, `ghcr.io/mornyeapp/mornye-python@sha256:4a63ebef218f02cd2072a3e683641565cdaa87b2f4d1764bb960d977dcbee862`, which also needs the utilities extension in your registry), then run `docker compose build spotiflac && docker compose up -d spotiflac`. Each release gets its own Mornye image ready, and an update removes the ones before it.

Mornye is not part of Octo, so it never holds Octo back: when its image can't be got ready, `install.sh` and **Update now** start Octo without it and say so. A plain `docker compose pull` leaves it alone, since it is never pulled.

| `.env` | Default | What it does |
| --- | --- | --- |
| `SPOTIFLAC_ENABLED` | `false` | Downloads ask Mornye |
| `SPOTIFLAC_URL` | blank | Mornye's address, as Octo's container reaches it |
| `SPOTIFLAC_WEB_TOKEN` | blank | Mornye's web token; the `spotiflac` service starts with the same one, and Octo needs it to pass Mornye's check |
| `SPOTIFLAC_PLACEMENT` | `AfterSoulseek` | `AfterSoulseek`, `BeforeSoulseek` or `BeforeSoulseekForAsianScripts` |
| `SPOTIFLAC_QUALITY` | `LOSSLESS` | `LOSSLESS`, or `HI_RES_LOSSLESS` for hi-res where there is one |
| `SPOTIFLAC_SERVICES` | blank | Your extension ids to try, in order, separated by commas; blank leaves the order to Mornye |
| `SPOTIFLAC_FOLDER` | blank | Octo's music folder as Mornye sees it, when that path differs |
| `SPOTIFLAC_TIMEOUT_SECONDS` | `600` | How long one song may take (60 to 3600) |
| `SPOTIFLAC_AT_ONCE` | `2` | Songs Mornye is asked for at once (1 to 4) |
| `SPOTIFLAC_REGISTRIES` | blank | For the `spotiflac` service: your extension registry addresses, separated by commas |
| `SPOTIFLAC_PORT` | `8010` | For the `spotiflac` service: the port of Mornye's page |
| `SPOTIFLAC_WEB_URL` | blank | Mornye's page as your browser reaches it, for the dashboard's **Open Mornye**; blank is this machine at `SPOTIFLAC_PORT` with the `spotiflac` service, else `SPOTIFLAC_URL` |
| `SPOTIFLAC_ASSIST_URL` | blank | Octo's helper beside Mornye, for **Pass Mornye's check**; blank is `http://spotiflac:8011` with the `spotiflac` service |
| `SPOTIFLAC_IMAGE` | blank (Mornye 1.0.5) | For the `spotiflac` service: another Mornye image to run with Octo's helper; then `docker compose build spotiflac && docker compose up -d spotiflac` |
| `NOTIFY_MORNYE_CHECK` | `true` | A push when Mornye could not pass its check, once until it passes again, with a link to pass it |
| `SPOTIFLAC_DATA_DIR` | `./spotiflac-data` | For the `spotiflac` service: Mornye's settings and the extensions it installed, in its `mornye` folder |
| `SPOTIFLAC_PUID`, `SPOTIFLAC_PGID` | `1000` | For the `spotiflac` service: the user Mornye runs as |

### Playback and acquisition

Tracks already in your library play from your own files. Missing external results stream from YouTube. Playback does not acquire a permanent copy unless one of the two settings below is on; heart the song or album to run the configured source priority.

Set `WAIT_FOR_LOSSLESS_ON_PLAY=true` if you would rather the first play wait for the lossless file. It is off by default because a Soulseek fetch routinely takes minutes and most clients time out long before that, which looks like the play failing. The setting also changes what searches advertise for external tracks, so it needs a restart, and clients that cached earlier results should re-search after you change it.

`WAIT_FOR_SEARCH_DURATIONS` (on by default) has a search wait for the YouTube lengths of the top rows from outside your library before it answers, and has getSong and the Navidrome API song lookup (an app looking a song up when it starts) wait for the song's next play to be settled, so the length shown is the length of what plays. `SEARCH_DURATION_WAIT_MS` (1000 by default, up to 10000) caps those waits: rows whose length arrives in time show it, and the others show Deezer's length while Octo finds the YouTube one in the background. Turned off, neither a search nor a song lookup waits. Either way, the next answer that lists the song, and the next search for the same words within 10 minutes, show the length of what plays. Both changes take effect without a restart. `SEARCH_LASTFM_WAIT_MS` (1000 by default, up to 10000, 0 waits however long it takes) is how long a search waits for Last.fm: past it, the songs from outside your library come from Deezer's own search for the words instead, and Last.fm's answer, once it arrives, is used by the next search for the same words.

`SEARCH_LIBRARY_ONLY_UP_TO` (12 by default, 0 to 100) is the song count up to which a search looks only in your library. A search that small is taken for an app searching as you type, where asking Last.fm, Deezer and YouTube on every keystroke would be wasted. Some apps ask for few songs on a finished search too, such as the Music Assistant app, which asks for 10 in its search overview, and never show a song from outside your library there; set it below their count (0 searches outside at any count). For Octo's apps it is also how many places of a small page your library keeps for itself. It takes effect without a restart and is under **Music server** in the dashboard.

Set `DOWNLOAD_ON_PLAY=true` to keep a copy of every song played from outside your library, radio included. The copy comes from the first song source in the heart download priority that Octo fetches itself (Soulseek or YouTube, never Lidarr), and playback still starts from YouTube at once. Only the start of a play counts, not a seek. Hearts always go ahead of these downloads, and at most one played song waits its turn: a song played while another is waiting is skipped, and tried again the next time it is played. Each one shows in the app's download list like a heart, and hearting a song that is already downloading this way makes it a heart. `LIDARR_ALBUM_ON_PLAY=true` hands the album of every played song to Lidarr, once per song until Octo restarts; one Lidarr turns down is tried again on the next play. Every hand-off makes Lidarr search all its indexers, so on radio it pulls in an album per song. Both are off by default and have switches under **Streams & hearts, Playing songs you don't own**.

`DOWNLOAD_ON_PLAY_AFTER_SECONDS` (0 by default, which downloads at once) makes Download on play wait until a song has played that many seconds, so a song you skip in the first half minute leaves nothing behind. In Octo's apps and other players that report playback, only time spent playing counts, so pausing keeps nothing and preloaded songs wait until you listen to them. In other players, the wait runs on a timer that drops when another song starts or when a skip is reported (a finished scrobble within 30 seconds of the start). An app that reports the song finished later than that starts the download right away, and a song shorter than twice the wait downloads once half of it has played. Buffered bytes never count as listening, since players read ahead. While it is set, songs coming up are fetched ahead as usual but only kept once they have been listened to. It is the **Listen first** field under **Keep what is played** in the dashboard.

Octo sends plays to Last.fm itself: songs from outside your library, and your library songs too (with Navidrome, the dashboard's "Also send library plays" decides that, on by default). Octo also sends both outside plays and library plays to ListenBrainz when a token is set ("Also send library plays" on the ListenBrainz page, on for new installs and kept off automatically for existing setups that previously linked ListenBrainz in Navidrome). ListenBrainz plays are queued per listener in memory (batched and paced to respect rate limits, up to 500 per listener), so queued plays still waiting during an outage are not preserved across a restart. Plays can go to a listen server of your own instead, such as Koito or Maloja: type its address (`http://192.168.1.5:4110`, say) under **Server address** on the ListenBrainz page, and an API key from its settings as the token. A listener with a token of their own can have their own server too, under "Listeners with their own token"; family members then pick your server by name on their own page, and only an admin types an address. These servers only take plays, so radio's ListenBrainz artist and genre stations still need a token from listenbrainz.org. For Last.fm, paste your API key and its shared secret on the dashboard's Last.fm page (or set `LASTFM_API_KEY` and `LASTFM_API_SECRET`); Save checks both with Last.fm. Then press **Connect** next to a listener and allow access on last.fm while signed in as that person. The dashboard notices by itself when that is done, and for someone else you can copy the link and send it to them. Each listener has their own connection. If Navidrome is also linked to the same Last.fm or ListenBrainz account, or an app scrobbles itself, turn that off (or turn off "Also send library plays") or plays count twice.

### Folder layouts

- `Flat` *(default)*: `Artist - Title.flac`.
- `ByArtist`: `Artist/Title.flac`.
- `Organized`: `Artist/Album/01 - Title.flac`. A track with no known album falls back to its own title as the folder.
- `Custom`: your own layout, typed on the dashboard (**Library folder, File layout**) or set with `FOLDER_TEMPLATE`. Names in braces are filled in for each song and a `/` starts a folder, so `{Artist}/{Album} ({Year})/{Track:00} - {Title}` files `Daft Punk/Discovery (2001)/01 - One More Time.flac`. The names are `{Artist}`, `{Album Artist}`, `{Track Artist}`, `{Album}`, `{Title}`, `{Track}` (`{Track:00}` for two digits), `{Disc}`, `{Year}` and `{Album Type}`; Lidarr's names (`{Artist Name}`, `{Album Title}`, `{Release Year}`, `{track:00}`, `{Track Title}`) work too, so a Lidarr layout can be pasted as its artist folder, a `/`, then its track format. A name with no value takes the brackets around it with it (`({Year})` disappears when the year is unknown). `FOLDER_TEMPLATE_SINGLES` and `FOLDER_TEMPLATE_COMPILATIONS` give singles and compilations their own layout; blank, they use the albums one. The dashboard shows where three sample songs would go as you type, and refuses a layout with a mistake, saying how to fix it.

Every layout makes names safe for Windows and network shares: `: * ? " < > |` become their full-width look-alikes (`Are You Ready?` is filed as `Are You Ready？`, which Windows shows as typed), a name never ends in a dot or a space, a name starting with a dot gets a full-width one (Navidrome and Samba hide names that start with a dot), and Windows' device names such as `CON` get a `_`. Folder names are kept short enough for Windows' path length. A new song joins the folder its album already has, even when that folder was named by an older rule or with other capitals.

Changing the layout files new downloads only; songs already in the library stay where they are. To move them into the layout, use **Tidy the library**, **File layout**: it previews every folder and file it would move, moves what you keep ticked with the same scan safety as the tidy's other task, and **Undo** puts them back. Songs Lidarr keeps are left to Lidarr.

A download is filed once it has been tagged, so the album Deezer finds for a track that arrived without one names its folder. When no album turns up anywhere (the source, Deezer or the file's own tags), the track is filed as a single under its title (`ALBUM_FROM_TITLE`, on by default) rather than joining the one `[Unknown Album]` Navidrome gives every album-less track; a compilation is left alone, since a hundred one-track albums would be worse. A collaboration's folder is named after its first artist, and only when MusicBrainz or Deezer says who that is: `Bizarrap, Rauw Alejandro` is filed under `Bizarrap/`, while `Earth, Wind & Fire` and `Tyler, The Creator` stay whole because every source names them whole. The full credit stays in the artist tag, and each artist also gets a value of their own in the `ARTISTS` tag, so Navidrome lists the track under every one of them. File names keep annotations that name a different recording, such as `(Live)`, `[Remix]` and `(feat. X)`, and drop only upload noise like `(Official Video)`. A file already at the chosen path is replaced only when it is provably the same song; anything else keeps both.

### Tags, covers and lyrics

`OWN_LANGUAGE_NAMES` (off by default, **Names in their own language** under **Tags on new downloads**) files new downloads under the names their artists use: 派對動物 by 五月天, not Party Animal by Mayday. Octo only uses a name the music database or the catalog lists for that very song, album or artist, written in the script of the place the artist is from. It never translates one, and a song whose own name isn't listed keeps the one it has. The English names go into the sort tags (`TITLESORT`, `ALBUMSORT`, `ARTISTSORT`, `ALBUMARTISTSORT`), so searching for either finds the song, and hearting it again under its English name doesn't download a second copy. An album or artist already in your library keeps its names, so neither is ever split in two, and files you have are never renamed. Turning it off changes new albums only: one that Octo started in its own language is finished that way.

Every download is matched before it is tagged. The fingerprint service (with verification on), the music database and Deezer each offer the releases the song could be from, and every candidate is scored against what was asked for and what the file is: the title and artist, the length, the album when the request named one, the file's own album and year when a peer tagged it, the ISRC and barcode, the fingerprint, the kind of release (a studio album over a single, a single over a compilation), how long after the recording's first release the pressing came out, and where the candidate came from. The result is a distance from 0 (the same) to 1 (nothing agrees), and three levels of confidence:

- **Strong** sets the album-level tags from the release that won, whatever the file or the catalog said.
- **Medium** does the same only when the fingerprint service or the music database backs the release; a Deezer or file-tag candidate only fills blanks, the way Deezer always did.
- **Low** fills blanks only and keeps the name that was asked for. Two pressings of different albums too close to call leave the recording certain and the album as it was.

A song whose request named an album (an album fetched whole, a Deezer album listing) keeps that album, its track number and its disc; the release only confirms it and lends its facts. A song that arrived without one goes under the first release of its recording (`PREFER_ORIGINAL_ALBUM`, on by default), even when the file was ripped from a compilation; off keeps the file's own album when it names one. The year is the recording's first release (`YEAR_FROM_ORIGINAL_RELEASE`, on), so a 2011 remaster of a 1991 album reads 1991, and `PREFERRED_COUNTRIES` (empty by default, for example `US, XW, GB`) breaks ties between pressings. `RELEASE_DETAILS_LOOKUP` (on) asks the music database once per download for the release's label, catalogue number, barcode, status and track ids, and searches it by name when the fingerprint named nothing; it needs no key.

The tag set a sure match writes is the one Picard writes and Navidrome reads, named per container: `ALBUM`, `DATE` (the year), `ORIGINALDATE` and `ORIGINALYEAR`, `LABEL`, `CATALOGNUMBER`, `BARCODE`, `ISRC`, `RELEASETYPE`, `RELEASESTATUS`, `RELEASECOUNTRY`, `MUSICBRAINZ_TRACKID` (the recording), `MUSICBRAINZ_RELEASETRACKID`, `MUSICBRAINZ_RELEASEGROUPID`, `MUSICBRAINZ_ARTISTID` for every credited artist, `MUSICBRAINZ_ALBUMARTISTID`, and `ACOUSTID_ID`. The ISRC has its own field now rather than a comment, and a comment the file arrived with is left alone. The album id is deliberately not written, because Navidrome groups albums by it before the album name and a track carrying it beside one without it splits an album; nor is `RELEASEDATE`, which would split an album whose tracks matched different pressings. A new ID3 tag is version 2.4; a tag a file arrived with keeps its version. Every track of an album fetched whole shares the release the first track settled on, so the album shows one label, one catalogue number and one year.

A file named for another format than it holds (a FLAC named `.mp3`, an M4A named `.flac`) is renamed to the extension its first bytes call for before anything is tagged, since the tagger writes by the extension; the download's log and its tag report both say so.

A peer tags a file for the release it ripped, so Octo cleans what the file arrived with before writing its own. The album id, `RELEASEDATE` (and a Vorbis `YEAR`, which Navidrome also reads as one) and `ALBUMVERSION` never stay on a download, for the same reason Octo never writes them; the one exception is a song joining an album folder that already carries them (`Organized`, or a `Custom` layout with an album folder), which gets that album's exact values so it lands in the same album. When the song is filed under another album than the one the file named (a compilation rip filed under the studio album, say), everything else the peer wrote about that release goes too: its barcode, label, catalog number, release ids, original date, album gain and its track and disc numbers. A field Octo writes is the only value under any of its names, so a peer's `ORGANIZATION` or `UPC` cannot stand beside Octo's `LABEL` or `BARCODE` as a second label or barcode. `DISCTOTAL` is written when the release says how many discs it has. Whether the words are explicit goes into `ITUNESADVISORY` (the `rtng` atom on MP4: 1 explicit, 2 the clean edit, 0 neither), which Navidrome shows as each song's explicit status; it comes from the Deezer hit whose ISRC is the downloaded file's (the one asked for stands in only when neither the file nor the fingerprint names one), and a file name that says clean always wins.

`REPLAYGAIN` (on) measures each download's loudness once, beside the lookups, and writes `REPLAYGAIN_TRACK_GAIN` and `REPLAYGAIN_TRACK_PEAK` by the ReplayGain 2.0 convention (-18 LUFS, true peak), which the Octo apps and most players use to even out volume; an album fetched whole gets `REPLAYGAIN_ALBUM_GAIN` and `REPLAYGAIN_ALBUM_PEAK` once the walk ends. `REPLAYGAIN_TIMEOUT_SECONDS` (45) caps the measurement; past it the download goes on without ReplayGain. Every lookup has its own cap too, and a timeout costs fields, never the download.

Under each row of **Fetched songs**, "How it was tagged" shows the release that won and how sure Octo is, every candidate it weighed with its biggest penalties, what each field was set to and from, the notes (a catalog that did not answer, a release lookup that timed out), the seconds each stage took and the measured loudness. **Try it on a song** (Tags & genres) runs the same identification on a file in the music folder (fingerprint and loudness included) or on an artist and title alone, and shows the same report without writing anything, including whether the song is explicit and what a download would take off the file. `TAG_REHEARSAL` (off) runs the matching on every real download and shows the report, but writes only what Octo wrote before, plus ReplayGain, the ISRC and the fingerprint id, which do not depend on the match: a way to watch it on real downloads before trusting it.

Cover art comes from a chain, and the largest cover found wins: Apple's full-size master of the same album (often 3000 px, taken only when the artist and album name match), the Cover Art Archive when a fingerprint named the release (`COVER_ART_ARCHIVE`), then the catalog's own cover, then Deezer, iTunes and Last.fm by name, and last the file's own art. A cover that is not square is a video thumbnail and counts as missing (`REPLACE_VIDEO_COVERS`); when nothing better turns up its centre square is used, which for a YouTube "Topic" upload is the real cover inside the letterbox. Each song carries the cover at 1500 px, or at the full size it was found with `FULL_SIZE_COVERS=true`. `COVER_FILE` also writes a full-size `cover.jpg` beside the file, only in a folder the layout gives each album alone (`Organized`, or a `Custom` layout with an album folder) and only in a folder the download created, because Navidrome ranks `cover.*` above embedded art and a new file in an existing album folder would change that album's cover. A `cover.jpg` Octo wrote itself gives way to a larger one later; one you put there never changes.

**Soft covers** (dashboard, Cover art) finds soft covers and replaces the ones you pick. A scan reads your songs only (album by album, using your library's own song list), Octo's downloads or the whole library, and shows every album whose cover is smaller than the size you choose (or missing) as a wall of covers. Pick all of them or just some and find better covers: albums are matched at Apple in bulk by barcode (from the song's own tag, or from Deezer), 20 to 40 per request, and each tile then shows the larger cover found, with its true size, without downloading it yet. A cover that does not look like the album's current one (another edition, or another album with the same name) is marked Different art and left unpicked. Replace downloads Apple's master at up to 5000 px and puts it in every song and, if you ask, in a JPEG `cover.jpg` or `folder.jpg` beside it. A cover is replaced only when the new one is clearly larger, and every cover replaced is kept so Undo puts them all back.

**Animated art.** Where an album has it on Apple Music, the Octo apps can play its animated art: a square loop in place of the cover, and often a tall one that fills a full-screen player. Octo matches the album to its Apple release (by barcode when it knows one, otherwise by artist and title, the same strict way it matches covers), reads the album's Apple Music page once and keeps what it found for a month (a week when there was none). An app opening an album gets the artwork with the album if it is already known; the first time, Octo looks it up in the background and the app asks again with `getAnimatedArt`. `ANIMATED_ART` sets how it plays: `direct` (the default) from Apple's own video network, `relay` through Octo so the apps reach nothing but your server, or `off`. Other Subsonic apps see no difference.

`LYRICS_BESIDE_DOWNLOADS` saves lyrics for each download where `LYRICS_SAVE_TO` says, looked up in the background so a slow service never holds up the next download; the installer turns it on for a first install, and left out it follows `LYRICS_FETCH`, so an install from before the two switches keeps what it had. `LYRICS_FETCH` (off by default) answers `getLyricsBySongId` live for any song as it plays, external songs included; those lyrics are shown, not saved. The dashboard's Better lyrics tools run while either is on. Synced lyrics go in a `.lrc` and plain ones in a `.txt` with the audio file's name, both read at request time without a rescan; an instrumental gets nothing, and a file that already has lyrics is never touched. `LYRICS_SOURCES` sets the order: `song` (the lyrics a song already has, in its tags or a file beside it, which cannot be switched off and comes first when it is not listed), `kugou` (timed word by word for most songs, but an unofficial API that can change without notice), `lrclib` (open, timed line by line), `lyricsovh` (plain text), and `netease`, which goes much deeper on non-Western and older music but is also an unofficial API, so it only runs when you list it. Leave a source out and it is never contacted. A song's own lyrics rank like any source, so with `kugou` above `song`, a song whose tags hold line-timed lyrics plays KuGou's word-timed ones; with `LYRICS_PREFER_WORD_TIMED` on, word timing wins wherever it ranks. `LYRICS_SAVE_TO` says where found lyrics are saved: `beside` (the default), `inside` the song's tags (which rewrites the audio file, and shows once the library has read the file again), or `both`. What Octo writes is marked `[re:Octo]`, and lyrics Octo did not write are never replaced. The order was chosen by measurement. Every source is held to the same rule before its lyrics are used: the same title (a remix or a live take never stands in for the original), the same artist, and a length within three seconds. Credits at the top of a lyric are stripped.

Word timing reaches every client that can use it. A `.lrc` with word timing is enhanced LRC: each line keeps its standard `[mm:ss.xx]` tag, so any player shows it line by line, and `<mm:ss.xx>` tags time the words, which become OpenSubsonic word cues. `getLyricsBySongId` answers with the same cues for the songs Octo answers itself, but only when the client asks for them with `enhanced=true`; a client that does not ask gets exactly the lines it always got. `LYRICS_PREFER_WORD_TIMED` (on by default) lets a later source with word timing win over an earlier one with only line timing. The legacy `getLyrics` call (artist and title) gets the same lookup as plain text.

The dashboard's **Lyrics** page works like the soft covers wall. **Scan** reads your songs (Octo's downloads or the whole library) and lists the ones with no lyrics, plain lyrics, or lyrics timed only by line; it looks nothing up and changes nothing. **Find better lyrics** looks the picked songs up in the source order, a second and a half apart, and shows what it found with its first lines; a match the sources were not sure of is shown but not picked. **Save** writes them where `LYRICS_SAVE_TO` says. Octo replaces only lyrics it wrote: better lyrics for a song with someone else's go beside it as a `.lrc`, which is served ahead of the tags, and the originals stay. Everything Save writes over is kept, so **Undo** puts it back. A lyrics pin follows its song by artist and title, so it survives a file being replaced by a better copy. **Fix a song's lyrics** chooses other lyrics for one song, hides them, or goes back to automatic, for every app at once. The Octo app does the same through the `octoLyrics` extension (`getLyricsCandidates`, `setLyricsChoice`).

### Subsonic API surface

On its own server Octo answers apps itself, with nothing behind it. These are the endpoints where it does more than a library server would; with Navidrome, everything else passes through to Navidrome unchanged:

| Endpoint | Why |
|---|---|
| `search3` | merge local + Last.fm-driven external songs and Deezer-driven external albums; later pages carry on through the outside songs page one started; an outside album the library holds whole (by its songs, under any album name) or by its very name is listed as the library's album, and one held in part carries `ownedCount` beside `songCount` |
| `getSimilarSongs2` | radio queue blended from the Octo Music Graph, Last.fm, YouTube Music, ListenBrainz and Sounds alike, local first; a song the catalogs cannot place is led by its album and genre; each song carries `octoSuggestedBy` |
| `getPlaylists`, `getPlaylist` | append authenticated per-user read-only Radio snapshots, mixes and Popular right now, and materialize tracks local-first |
| `createPlaylist`, `updatePlaylist`, `deletePlaylist` | protect reserved Radio IDs while relaying ordinary mutations |
| `getInternetRadioStations` | append startup-warmed authenticated Octo stations immediately, with a one-starter same-request fallback, while preserving ordinary internet radio |
| `createInternetRadioStation`, `updateInternetRadioStation`, `deleteInternetRadioStation` | protect Octo stations while relaying ordinary internet-radio mutations |
| `/radio/stream/{token}` | consume the ready MP3 pool, optionally frame its existing artist/title as client-requested ICY metadata, and replenish it until disconnect |
| `stream` | YouTube proxy with Range support, mp4/m4a passthrough |
| `getCoverArt` | Deezer → iTunes → Last.fm aggregator; outside covers carry the Octo octopus unless `COVER_BADGE=false` |
| `getArtist` | an artist's albums, EPs and singles from Deezer beside the ones you own, each with its OpenSubsonic `releaseTypes` and, when counted, `ownedCount` |
| `getAlbum` | external album tracklists, with the songs you already have given as your library's copies (and `ownedCount`), and fills in tracks you're missing from an album you own |
| `star` | try enabled heart sources in priority order and stop after the first successful track/album acquisition |
| `scrobble` | count library plays (Navidrome counts them when Octo is in front of it), send plays to Last.fm and ListenBrainz (library ones too unless left to Navidrome), prewarm the next 8, and learn deduplicated completed plays for the authenticated user |
| `getTranscodeDecision` | OpenSubsonic: return direct-play for Octo IDs |
| `getLyricsBySongId`, `getLyrics` | lyrics for outside songs and for library songs that have none; chosen or hidden lyrics for every client; word cues with `enhanced=true` |
| `getLyricsCandidates`, `setLyricsChoice` | the `octoLyrics` extension: every lyrics entry for a song, and pinning one, hiding lyrics, or going back to automatic |
| `getStreamVersions`, `setStreamVersion` | the `octoStreamVersions` extension: the YouTube videos a song found online can stream from (title, channel, length and kind, the one playing marked with who picked it), and choosing the one it plays for everyone on the server, on every device and in every app, from each play's next start; `video=auto` goes back to Octo's own pick. A play already under way keeps its video to its end. A family's Listener and Kid accounts cannot choose (error 50); while the chooser's own heart or request of the song is being added to their library, its version waits until that finishes |
| `getStreamVersionChanges` | the `octoStreamVersionChanges` extension: the songs found online whose chosen version changed after a cursor (`epoch`, `since`), with every id each has, so an app drops its saved copies of them; `complete: false` means drop every saved song found online |
| `getLibraryActions`, `libraryAction`, `getLibraryTrash` | the `octoLibraryActions` extension: what the caller may do to library files, removing one song the way the Delete playlist does, putting it back, and the tag, album and cover fixes of Library health |
| `getAcquisitions`, `getAcquisition`, `clearAcquisitions` | the `octoAcquisitions` extension: the caller's downloads; version 2 adds each one's log and clearing finished ones; version 4 adds `keepAnyway: true` on a row the caller may keep anyway (a song held while AcoustID is off, or a hearted album's held tracks; only for someone waiting in its hold, and dropped once they asked), and `heldTracks` (how many tracks a hearted album's row holds: the button reads Keep these anyway at 2 or more, else Keep anyway); each is left out otherwise; version 5: a done row carries `libraryId` whenever your library showed its file while Octo watched for it after the import (looked for by the file's own artist and title, then the request's), and null otherwise, so an app keeps its own match for that; version 6: a row carries `removable: true` while the caller has a heart on it that can be taken back (a song's or a hearted album's row that still waits; never a replacement, a picked copy, a play, a request or a finished row), left out otherwise |
| `keepAcquisitionAnyway` | `octoAcquisitions` 4, by the row's `key`: keeps a held row for the caller (a song keeps the version they heard, a hearted album lands its held tracks, each marked "kept by you, version not proven", and a copy proven later still replaces it). It acts for the caller alone: a hearted album's held tracks land in the caller's library, and stay held for the others who hearted it. It answers a plain `ok` only once the keep is saved, so a restart in the middle still finishes it. An admin may add `user` to keep for someone. Errors: 10 for a missing `key`, and "Name the person whose copy to keep" for an admin who named nobody on a row others wait in; 50 "Only someone who hearted this can keep it" for someone the row is not theirs; 70 "Nothing is waiting to be kept" when nothing waits for the caller (or, for the admin, nothing waits at all) |
| `removeAcquisition` | `octoAcquisitions` 6, by the row's `key`: takes the caller's own heart on a row that still waits back, as un-hearting it does (a song's held copy and its file go, a hearted album's held tracks are deleted, songs already in the library stay), for the caller alone: another person who hearted it keeps theirs and the row stays for them. Errors: 10 for a missing `key`; 50 "Sign in with a username to remove a download"; 70 "Nothing to remove" when no heart of the caller's on the row can be taken back or the row is not theirs |
| `findSongs`, `getFoundSongs`, `pickFoundSong` | `octoAcquisitions` 2: a song's search run again on the caller's download sources, every copy found, and fetching the one picked; version 3 adds `anyway` to `pickFoundSong`, so a pick asked about first can replace the library song anyway |
| `getImports`, `getImport`, `importAction` | the `octoImports` extension: the caller's imported lists with what the library has of each, and the trickle |
| `getTopSongs` | the standard top songs of an artist (by name, or by id as Navidrome's `topSongsByArtistId`), for every app: ranked as `getArtistTopSongs` ranks them, songs you have as your library's own and the rest as outside songs (only yours while search discovery is off); your library's answer when there is no ranking |
| `getArtistTopSongs`, `getTopChart`, `getCharts` | the `octoTopSongs` extension: an artist's most played songs and the chart of the moment, each marked in the caller's library or playable from outside it, and the charts a country has; `getTopChart` and `getCharts` take `country` (any Apple Music country, the caller's own when not sent or `auto`; error 10 for one Apple does not have, error 0 "Still loading your other countries. Try again in a moment." while two other countries are already loading for the caller; it frees as they finish) |
| `setChartCountry`, `pinChartCountry` | `octoTopSongs` 3: the caller's own chart country (`country`, or `auto` to follow the server's), and pinning (`pinned=true` or `1`) or unpinning (`pinned=false` or `0`) one more `country`, at most 3; error 10 for a country Apple does not have, error 0 while two other countries are already loading for the caller, which frees as they finish; each answers like `getCharts`, which then says the caller's `setting`, `pinned`, the `serverCountry`, Apple's `countries` and `maxPinned` |
| `getPlace` | the `octoPlaces` extension, for the apps' Live radio near you: a postal code (`code` and `country`, any case or spacing, `UK` for `GB`; a full UK, Canadian or Dutch code finds the part GeoNames keeps, and a ZIP+4 its five digits), a city (`name`, optional `state` by name or code, and `country`; of the towns with that name, and that state when one is sent, the one with the most postal codes, at the postal code nearest its others) or a coordinate (`latitude` and `longitude` in decimal degrees: the nearest place within 30 km), in that order when several are sent, answered as `place` with `code`, `name`, `state` (when known), `country`, `latitude` and `longitude` (2 decimals). Error 70 for a place Octo does not know, error 10 for missing parameters or coordinates that are not decimal degrees. Answered from GeoNames' postal codes, built into the image; nothing is sent anywhere |
| `/api/artist/{id}`, `/api/album?artist_id=` | Navidrome's own API, for clients that use it (Feishin): an outside artist's page and its albums |
| `getOpenSubsonicExtensions` | the server's own list (Octo's, or Navidrome's) plus `octoAcquisitions` 1 to 6, `octoLyrics` (while lyrics lookups are on), `octoLibraryActions` (while library actions are on), `octoTopSongs` 1 to 3 (while search discovery is on), `octoImports`, `octoRadioSources` (while radio can answer: radio songs carry `octoSuggestedBy`), `octoPlaces` (while the place data can be read, so an app without it keeps to its own lookup), `octoStreamVersions` (for every account but a family's Listener and Kid accounts), `octoStreamVersionChanges` and `songLyrics` 1 and 2 |

### Soulseek download details

When a song is starred, Octo:

1. Searches Soulseek for `<artist> <title>` (cleaned of `[brackets]` and redundant `Artist - ` prefixes), reading up to 2,000 files, as Better quality does. A popular song can fill that with its fastest peers' MP3s in a second; when nothing usable came back and the search stopped at its limit, the same search runs once more, four times as wide.
2. Falls back to title-only search if the first query returns nothing usable, then to `<artist> <album>` for peers who name files by number and title only.
   When every query finds the song only lossy (an MP3 where FLAC is preferred), Octo asks the best three of those peers for the folder that MP3 sits in, and takes a FLAC of the same song from beside it: albums are often shared in both formats, and only one answered the search. Those files go through every check below, like any search hit.
3. Keeps only the version you asked for and ranks the rest by queue depth, upload speed, file size. A file name needs the song's title, not its guest credit or version tag, so "Take Care (feat. Rihanna)" finds a plain `04 - Take Care.flac`. The song itself never takes a radio edit, clean, sped up, extended, remix or live copy, whether the file name or its album folder says so ("Too Close (Radio Edit) - Single"). A request for a version gets that version: a copy named for it goes first, and a radio edit may also be a plainly named file of its length.
4. Tries the top 5 peers in sequence. A peer that keeps sending is waited for however slow it is (up to an hour); one that sends nothing for 180 seconds by default (`SLSKD_DOWNLOAD_TIMEOUT_SECONDS`) is cancelled in slskd, so its file can never land later as a second copy, and the next peer is tried.
5. Verifies the file landed on disk (slskd's polling endpoint sometimes drops successful transfers between polls).
6. Renames per `FolderStructure` setting and has the library look at the folder again.

Around 30 to 50% of Soulseek peer requests get rejected ("overwhelmed", queue full, banned). Single-peer-try downloads were too fragile; multi-peer is the difference between "downloads sometimes work" and "downloads reliably work."

Before any of that, Octo checks whether the song is already in your library (the library's own search, the same artist and title in the same version, a length within 8 seconds or the same album). A lossless copy is kept and nothing is downloaded; a lossy one is kept and queued for a higher quality copy when Soulseek or Lidarr can look for one and Better quality is on for you (`SKIP_OWNED_SONGS`, on by default). A heart through Lidarr follows the same rule: Lidarr brings the whole album, and the songs you already have are deleted from what it brought.

Each Soulseek download lands in a hidden folder of its own (`.octo-incoming/slskd/<id>` in slskd's downloads folder), so Octo always finds exactly its own file. Once slskd has shown it honours that folder, up to `SLSKD_PARALLEL_DOWNLOADS` (default 3, at most 6) downloads transfer at once; moving files into your library stays one at a time. An slskd without batch downloads, or one whose download subfolder setting is `{}`, keeps Octo at one at a time.

Starring an album searches the album once and takes one person's folder of it in a single batch, matched to the tracklist by title, length and track number. Songs that folder lacks, or whose file fails a check, are searched one by one, side by side (`SLSKD_ALBUM_FOLDERS`, on by default).

When slskd is up but not logged in to the Soulseek network (Soulseek's server has maintenance now and then), the dashboard shows it as a warning, and hearts wait up to `SLSKD_OUTAGE_HOLD_HOURS` (default 6) for it before using the next source, so a maintenance window does not turn everything you heart into YouTube copies. Waiting hearts survive a restart.

The dashboard's **Better quality** page lists every song in your library that is not lossless, including the ones Octo got from YouTube, and finds a higher quality copy of the ones you pick, several at a time. Octo's apps offer the same as **Find higher quality** on a song or an album. Both go through the Better quality library action, so they need library actions on, the Better quality action on, you on the allowed list, and rehearsal mode off.

Copies come from Soulseek, from Lidarr, or from both: **Library actions → Where to look for a higher quality copy** (`LIBRARY_ACTIONS_UPGRADE_SOURCE`). Automatic, the default, asks Soulseek first and Lidarr for what Soulseek cannot find, using whichever is set up, and asks Lidarr alone while Soulseek is offline. Lidarr only fetches whole albums, so Octo borrows the album: it copies out the one song, which then goes through the same checks and the same in-place swap as a Soulseek copy, deletes the other files that search brought in, and puts the album's monitoring back as it was. A song whose file Lidarr itself manages is left to Lidarr, which upgrades it in place when its quality profile asks for lossless.

> **A heart is "fetch" for a song you do not have, and "favorite" for one you do.** Octo checks your library first. A song you already have, even the copy Octo found outside your library, becomes your favorite straight away and downloads nothing (an MP3 is queued for Better quality). A song you do not have is downloaded and nothing more: once it is in your library, heart it again (the song the app still shows will do) to make it a favorite. `STAR_DOWNLOADS_FOR_REQUESTER` makes Octo favorite downloads when they land instead. Octo's own apps are left out of both, since their heart means Add.

### Sharing back on Soulseek

Soulseek only works because people share. Many users will not send files to someone who shares nothing. So Octo can have slskd share your music library back, and it is your choice: **Share my library on Soulseek**, a switch on the dashboard's **Soulseek** page, turns it on or off within seconds, with no restart and no editing. The installer asks, suggesting yes, and `SLSKD_SHARE_LIBRARY` in `.env` sets where the switch starts (`.env.example` has it on). Left out of `.env` it is off, so updating an existing install never starts sharing by itself. Off means nothing is shared at all: slskd forgets your folders, and uploads still waiting or under way are cancelled.

How the switch works: Octo signs in to slskd as its administrator and writes the share list into slskd's own settings file, `slskd-state/slskd.yml`, in a part marked as Octo's, through slskd's API. The compose file's `SLSKD_REMOTE_CONFIGURATION: "true"` allows that, and slskd keeps the old file as `slskd.yml.bak`. slskd picks the new file up by itself; Octo waits until slskd reports the new list, then has slskd look through the folders again. Every 10 minutes Octo checks that slskd still matches the switch. A `shares:` section you wrote in `slskd.yml` yourself, or shares set on the slskd container's environment, are yours: Octo leaves them alone, and the card says the switch stands aside.

While sharing is on:

- **Read-only.** `DOWNLOAD_PATH` is mounted into slskd a second time, at `/share`, read-only, and that is the folder slskd shares. An upload only ever reads a file. Other people see it as a folder named `Music`, never your own path.
- **Nothing private.** Octo's working folders (`.octo-incoming`, `.octo-trash`) are hidden folders, which slskd skips, and a share filter keeps out Octo's temporary and partial files. slskd's own unfinished downloads live in `slskd-state/incomplete`, which is not shared. What is shared is `SLSKD_SHARED_DIR` (Octo hands it to slskd). To keep a folder of your own out, add it there with a `!` in front, for example `[Music]/share;!/share/Voice Memos`.
- **Polite limits.** 4 uploads at a time and 2048 KiB/s (about 16 Mbit/s) in all, so sharing never crowds out streaming from your server (`SLSKD_UPLOAD_SLOTS`, `SLSKD_UPLOAD_SPEED_LIMIT`). Raise them if you have upload to spare.
- **New songs are shared too.** slskd looks through the shared folders once a day (`SLSKD_SHARE_RESCAN_MINUTES`, 60 or more). Every look reads each file's header, so a library on a cloud drive is better at 10080, once a week. The dashboard's **Rescan shared folders** button looks straight away.

**Forward TCP port 50300** on your router to the machine running Octo. That is the port other people connect to, to download from you; without it only people whose own port is open can reach you, and some of your own downloads fail too. Never forward 5030: that is slskd's own web page. If you change slskd's listening port, forward that port instead, and publish the same number in the compose file.

The dashboard's **Soulseek** page has a **Sharing** card: the folders and files shared, uploads now and over the last 7 days, the upload limits, and whether the port is open. With the switch on it warns when you still share nothing, when a shared folder turns out empty, when the port is closed, and when slskd still has its default sign-in. The port test is Soulseek's own (`tools.slsknet.org`): Octo sends it the port number and nothing else, at most every 6 hours unless you press **Test the port**, and `SLSKD_CHECK_PORT=false` stops it. The test checks the address Octo's request comes from, so it is only right when slskd reaches the internet the same way, not through a VPN of its own.

**Open slskd** at the top of that page opens slskd's own web page in a new tab, at this server's name on port 5030, or at `SLSKD_WEB_URL` when you reach slskd some other way. slskd asks for its own sign-in (`SLSKD_USERNAME` and `SLSKD_PASSWORD` in `.env`). Octo never hands its slskd login to the browser: the dashboard shows the slskd password as a placeholder, like the Navidrome admin password.

### Cover art aggregator

Three sources tried in order; first hit wins:

1. **Deezer**: broad international catalog, picks 1000×1000 covers.
2. **iTunes**: limit=5, scored by artist match (avoids "Karaoke Version" hits).
3. **Last.fm**: track-level images, skips the deprecated artist-image placeholder.

Cached cross-source so a queue scroll doesn't trigger N external API calls per visible song.

### FAQ

**Do downloaded songs get tagged?**
Yes. Every download is matched against the fingerprint service, the music database and Deezer, tagged with the full release set and ReplayGain, given the largest cover found, and filed per `FolderStructure` before your library picks it up. See [Do downloaded songs get tagged correctly?](#do-downloaded-songs-get-tagged-correctly) above.

**What if all 5 Soulseek peers reject?**
The next source in your heart order is tried. If every one fails and notifications are set up, you get a **Download failed** message; your music app itself hears nothing, because the heart was answered straight away. The heart may clear on the app's next sync, since your library stores no favorite for a song it doesn't have. Try again later or grab the file by hand.

**Can it run without Soulseek?**
Yes. Enable YouTube for lossy downloads (Opus by default, see `YOUTUBE_DOWNLOAD_FORMAT`), Lidarr for album-level heart acquisition, or disable every song-heart source to keep discovery without automatic acquisition.

**Can it run without Last.fm?**
Yes. Song and artist radio and stations draw on the built-in Octo Music Graph, YouTube Music and ListenBrainz without any key; Last.fm adds its own suggestions and scrobbling. The Last.fm pane says when its key is missing or refused.

### Development

Octo is written in Rust (the workspace in `Cargo.toml`, under `crates/`). `rust-toolchain.toml` picks the toolchain, so `rustup` installs it on first use. Build and test on Linux or WSL; `cargo check` also works on Windows:

```bash
cargo build
cargo test --workspace
cargo clippy --workspace --tests -- -D warnings
cargo fmt --all
```

A debug build serves the dashboard and images from `wwwroot/` and `Assets/` in the repository, the same layout the image has beside the binary. `OCTO_WWWROOT` and `OCTO_ASSETS` point it at other folders.

`getPlace` reads `data/places.bin` beside the binary (in the image, `/app/data/places.bin`), else `places.bin` in the config folder; `OCTO_PLACES_FILE` names another file. Without one, every place answers error 70, `octoPlaces` is not listed and the log says so once. The image build makes it from GeoNames' postal codes, downloaded once per release (`PLACES_REFRESH` downloads them again; `PLACES_DOWNLOAD=0` builds without them, and the build log warns when an image has none); to make one by hand:

```bash
curl -O https://download.geonames.org/export/zip/allCountries.zip && unzip allCountries.zip allCountries.txt
cargo run --release -p octo-core --bin octo-places -- allCountries.txt places.bin
```

Radio's Octo Music Graph is `data/music-graph/octo-music-graph-v1.octograph` beside the binary (in the image, `/app/data/music-graph/`), read where it lies and never copied. `OCTO_MUSIC_GRAPH_FILE` names another file instead: in Docker, `.env` passes it through `docker-compose.yml`, as a path inside the container such as `/app/config/my-graph.octograph`. A path that is missing or damaged is not used: the built-in graph takes its place, and the dashboard and log say so. A graph in the config folder (from the catalog update address, or put there by hand) is used instead when it was built later, and a damaged one gives way to the built-in graph. The image build takes the graph `music-graph.pin` names and checks its SHA-256 (`MUSIC_GRAPH_DOWNLOAD=0` builds without it, and the build log warns when an image has none). A debug build has none beside `target/debug/octo`: `curl -LO` the address in `music-graph.pin` and point `OCTO_MUSIC_GRAPH_FILE` at the file. The graph is licensed CC BY-NC 4.0 (see [License](#license)).

To run your changes in the stack, build Octo from the folder; `docker-compose.yml` otherwise pulls the published image:

```bash
docker compose --profile source build octo-source && docker compose up -d
```

To build and preview the admin UI locally in an isolated Docker container:

```bash
./scripts/preview-admin.sh
```

The script opens `http://localhost:5277/admin/index.html` and uses temporary in-container settings and music directories. Run `./scripts/preview-admin.sh stop` when finished. Pass a different port as the first argument if needed.

Project layout:

| Path | What's there |
|---|---|
| `crates/octo/src/controllers/` | Subsonic API surface, admin API |
| `crates/octo/src/services/soulseek/` | slskd client, multi-peer download logic |
| `crates/octo/src/services/lidarr/` | Lidarr API, album submission, import reconciliation |
| `crates/octo/src/services/you_tube/` | shim HTTP client |
| `crates/octo/src/services/cover_art/` | Deezer / iTunes / Last.fm aggregator |
| `crates/octo/src/services/last_fm/`, `services/radio/` | Last.fm client, Radio state/recommendations, in-process refresh queue and worker |
| `crates/octo/src/workers/` | the background workers |
| `crates/octo-core/` | settings, models, tagging rules and the logic the server and its tests share |
| `crates/octo-core/appsettings.json` | the default settings, compiled into the binary |
| `crates/octo-media/` | tags (lofty), audio checks, list covers (their design in `design/`) |
| `crates/octo-subsonic/` | request parsing, response building |
| `wwwroot/admin/` | the admin UI (vanilla JS, hand-rolled CSS, no build step) |
| `wwwroot/family/` | the Family pages |
| `wwwroot/player/` | the web player |
| `crates/octo/src/services/library_server/` | Octo's own music server |
| `crates/octo/src/services/migration/` | Move to Octo |
| `Assets/` | the logo and social images |
| `yt-dlp-shim/` | Python/Flask sidecar (~200 lines) |
| `sonic/` | octo-sonic, the Sounds alike and transition profile reader (Rust) |

</details>

---

## License

[GPL-3.0](LICENSE)

"Octo" and the octopus logo are trademarks of Brandon Winters. The license covers the code,
not the name: an app, build or service of your own needs a name of its own. Forking to send
changes back is welcome and needs no renaming. See [TRADEMARK.md](TRADEMARK.md) and
[CONTRIBUTING.md](CONTRIBUTING.md).

Octo ships [Inter](https://github.com/rsms/inter) 4.1 under the SIL Open Font License: the
dashboard and Family pages load it from Octo itself (`wwwroot/fonts/`, license in
`wwwroot/fonts/OFL.txt`), and list covers are drawn with it (`licenses/Inter-OFL.txt` in the
image).

The Octo Music Graph, Octo's own music catalog that powers smart radio and recommendations, is
built by the Octo project and licensed
[CC BY-NC 4.0](https://creativecommons.org/licenses/by-nc/4.0/): free for noncommercial use with
credit to Octo (`licenses/Octo-Music-Graph.txt` in the image and the Linux files).

## Acknowledgments

- [**Navidrome**](https://www.navidrome.org/): the music server Octo was first built in front of, and still works with. Octo's own server speaks its API too.
- [**slskd**](https://github.com/slskd/slskd): Soulseek with a REST API.
- [**GeoNames**](https://www.geonames.org/): place data from GeoNames ([CC BY 4.0](https://creativecommons.org/licenses/by/4.0/)), converted and simplified by Octo, behind `getPlace`; the image carries GeoNames' readme as `licenses/GeoNames-postal-codes.txt`.
- [**Lidarr**](https://github.com/Lidarr/Lidarr): optional album acquisition and import manager.
- [**yt-dlp**](https://github.com/yt-dlp/yt-dlp): makes streaming from YouTube feasible.
- [**Last.fm**](https://www.last.fm/api): similar-tracks API.
