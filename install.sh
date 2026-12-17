#!/usr/bin/env bash
# Octo installer.
# Prompts for required configuration, validates inputs, writes .env, and brings
# the stack up. Idempotent — re-running offers to keep existing values.
set -euo pipefail

cd "$(dirname "$0")"

# ─────────────────────────────────────────────────────────────────
# Helpers
# ─────────────────────────────────────────────────────────────────
bold()  { printf "\033[1m%s\033[0m\n" "$*"; }
green() { printf "\033[32m%s\033[0m\n" "$*"; }
red()   { printf "\033[31m%s\033[0m\n" "$*"; }
yellow() { printf "\033[33m%s\033[0m\n" "$*"; }
dim()   { printf "\033[2m%s\033[0m\n" "$*"; }

ask() {
  local prompt="$1" default="${2-}" reply
  if [ -n "$default" ]; then
    read -rp "$prompt [$default]: " reply
    echo "${reply:-$default}"
  else
    read -rp "$prompt: " reply
    echo "$reply"
  fi
}

ask_secret() {
  local prompt="$1" default="${2-}" reply
  if [ -n "$default" ]; then
    read -rsp "$prompt [keep existing]: " reply; echo >&2
    echo "${reply:-$default}"
  else
    read -rsp "$prompt: " reply; echo >&2
    echo "$reply"
  fi
}

ask_yn() {
  local prompt="$1" default="${2:-n}" reply
  while true; do
    read -rp "$prompt [y/n] (default: $default): " reply
    reply="${reply:-$default}"
    case "$reply" in
      [yY]|[yY][eE][sS]) return 0;;
      [nN]|[nN][oO])     return 1;;
      *) red "  please answer y or n";;
    esac
  done
}

random_password() {
  local len="${1:-24}" out="" chunk="" tries=0
  while [ "${#out}" -lt "$len" ]; do
    tries=$((tries + 1))
    if [ "$tries" -gt 32 ]; then
      red "  Couldn't generate a random password." >&2
      return 1
    fi
    if command -v openssl >/dev/null 2>&1; then
      chunk="$(openssl rand -base64 "$len" | LC_ALL=C tr -dc 'A-Za-z0-9')" || return 1
    else
      chunk="$(dd if=/dev/urandom bs=256 count=1 2>/dev/null | LC_ALL=C tr -dc 'A-Za-z0-9')" || return 1
    fi
    out+="$chunk"
  done
  printf '%s\n' "${out:0:$len}"
}

# Resolve a path argument to absolute (handle ~, relative, missing-trailing-slash).
abs_path() {
  local p="$1"
  # Expand leading ~
  case "$p" in "~"*) p="${HOME}${p#~}";; esac
  # If it exists, use realpath; otherwise compose with $PWD.
  if [ -e "$p" ]; then
    (cd "$p" 2>/dev/null && pwd) || readlink -f "$p" 2>/dev/null || echo "$p"
  else
    case "$p" in /*) echo "$p";; *) echo "$PWD/${p#./}";; esac
  fi
}

# ─────────────────────────────────────────────────────────────────
# Prereq: Docker + Compose v2
# ─────────────────────────────────────────────────────────────────
require_docker() {
  if ! command -v docker >/dev/null 2>&1; then
    red "Docker isn't installed. Install Docker Engine first:"
    echo "    https://docs.docker.com/engine/install/"
    exit 1
  fi
  if ! docker info >/dev/null 2>&1; then
    red "Docker is installed but the daemon isn't running, or your user can't reach it."
    echo "  • Linux: start the daemon:   sudo systemctl start docker"
    echo "  • Linux: add yourself to the docker group:   sudo usermod -aG docker \$USER  (then log out + back in)"
    echo "  • Mac/Win: open Docker Desktop and wait for it to finish starting"
    exit 1
  fi
  if ! docker compose version >/dev/null 2>&1; then
    red "Docker Compose v2 isn't available."
    if command -v docker-compose >/dev/null 2>&1; then
      yellow "  You have the old 'docker-compose' (v1). Octo needs the integrated 'docker compose' (v2)."
      echo  "  Update Docker Engine — v2 ships built in:   https://docs.docker.com/compose/install/"
    else
      echo "  Install instructions:   https://docs.docker.com/compose/install/"
    fi
    exit 1
  fi
}

# ─────────────────────────────────────────────────────────────────
# Validation probes (non-fatal — warn but continue)
# ─────────────────────────────────────────────────────────────────
probe_navidrome() {
  local url="$1"
  local code
  code=$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "${url%/}/rest/ping?u=probe&p=probe&v=1.16.1&c=octo-installer&f=json" 2>/dev/null || echo "000")
  if [ "$code" = "200" ]; then
    green "  ✓ reached Navidrome at $url"
    return 0
  elif [ "$code" = "000" ]; then
    yellow "  ⚠ couldn't reach $url — check the URL is right and Navidrome is running"
    return 1
  else
    yellow "  ⚠ got HTTP $code from $url — URL is reachable but doesn't look like Navidrome"
    return 1
  fi
}

probe_lastfm() {
  local key="$1"
  [ -z "$key" ] && return 0
  local body
  body=$(curl -sS -m 5 "https://ws.audioscrobbler.com/2.0/?method=track.getInfo&artist=cher&track=believe&api_key=$key&format=json" 2>/dev/null || echo "")
  if grep -q '"track"' <<< "$body"; then
    green "  ✓ Last.fm API key works"
    return 0
  elif grep -qE '"error":(10|26)' <<< "$body"; then
    yellow "  ⚠ Last.fm rejected that key (invalid, suspended, or the account has no Last.fm Pro). Search will use Deezer; Last.fm radio and scrobbling stay off."
    return 1
  else
    yellow "  ⚠ couldn't validate Last.fm key (network issue?). Continuing anyway."
    return 1
  fi
}

# ─────────────────────────────────────────────────────────────────
# Load existing .env if present so re-runs preserve values
# ─────────────────────────────────────────────────────────────────
# EXISTING holds each value with its quotes taken off, for the questions below.
# OLD_LINE holds each line exactly as it was, so the rewrite can put it back.
declare -A EXISTING OLD_LINE
OLD_KEYS=()
# Whether this run updates an install: set here, because `cat > .env` below empties the file
# before its $(...) parts run.
HAD_ENV=false
if [ -f .env ]; then
  HAD_ENV=true
  while IFS= read -r line || [ -n "$line" ]; do
    line="${line%$'\r'}"
    [[ "$line" =~ ^([A-Za-z_][A-Za-z0-9_]*)=(.*)$ ]] || continue
    k="${BASH_REMATCH[1]}"; v="${BASH_REMATCH[2]}"
    v="${v%\"}"; v="${v#\"}"
    [ -n "${OLD_LINE[$k]+set}" ] || OLD_KEYS+=("$k")
    EXISTING[$k]="$v"
    OLD_LINE[$k]="$line"
  done < .env
fi
# The old value of a setting, or the default given when the old .env had none.
existing() { local v="${EXISTING[$1]-}"; echo "${v:-${2-}}"; }
# A whole .env line for a setting the installer does not ask about: the old line
# when there was one, so a value changed by hand survives a re-run.
setting() {
  if [ -n "${OLD_LINE[$1]+set}" ]; then echo "${OLD_LINE[$1]}"; else echo "$1=$2"; fi
}
# Lyrics for downloads: the old line when there was one; on a first install, on; on an update
# with no line, nothing, so lyrics keep working as they did (unset follows LYRICS_FETCH).
lyrics_block() {
  local line
  if [ -n "${OLD_LINE[LYRICS_BESIDE_DOWNLOADS]+set}" ]; then
    line="${OLD_LINE[LYRICS_BESIDE_DOWNLOADS]}"
  elif [ "$HAD_ENV" = false ]; then
    line="LYRICS_BESIDE_DOWNLOADS=true"
  else
    return 0
  fi
  printf '\n# === Lyrics ===\n%s\n' "$line"
}

# ─────────────────────────────────────────────────────────────────
# Run
# ─────────────────────────────────────────────────────────────────
clear 2>/dev/null || true   # a terminal without the capability (TERM=dumb, CI) must not end the install
bold "═══════════════════════════════════════════════════════════"
bold "  Octo · installer"
bold "═══════════════════════════════════════════════════════════"
echo
echo "Sets up your own music service in one Docker Compose stack: Octo"
echo "(built-in OpenSubsonic music server, web player, search, radio and"
echo "downloads), a yt-dlp shim, and slskd."
echo
echo "What you'll need handy:"
echo "  • Your music directory on this machine"
echo "  • Optionally, an existing Navidrome address (if you want Octo in front of it)"
echo "  • Optionally, a free Last.fm API key: https://www.last.fm/api/account/create"
echo "  • Optionally, a free Soulseek (slsknet.org) account; without one, hearts download from YouTube"
echo "  • Optionally, an existing Lidarr server"
echo
require_docker
green "✓ Docker + Compose v2 ready"
echo

# ─────────────────────────────────────────────────────────────────
# Music server mode (Octo built-in by default; existing Navidrome preserved)
# ─────────────────────────────────────────────────────────────────
bold "─── Your music server ──────────────────────────────────────"
echo "  Octo includes its own OpenSubsonic music server, accounts, and web player."
echo "  New installs run standalone with no separate Navidrome container needed."
EXISTING_MODE="$(existing SERVER_MODE)"
EXISTING_URL="$(existing SUBSONIC_URL)"
EXISTING_PROFILES="$(existing COMPOSE_PROFILES)"
STARTER=false
NAVIDROME_ADMIN_PASSWORD="$(existing NAVIDROME_ADMIN_PASSWORD)"
SUBSONIC_ADMIN_USERNAME="$(existing SUBSONIC_ADMIN_USERNAME)"
SUBSONIC_ADMIN_PASSWORD="$(existing SUBSONIC_ADMIN_PASSWORD)"
SUBSONIC_URL=""
SERVER_MODE="Octo"

if [ "$EXISTING_URL" = "http://navidrome:4533" ] || [[ ",$EXISTING_PROFILES," == *",navidrome,"* ]]; then
  if ask_yn "  Keep your existing starter-stack Navidrome container?" "y"; then
    STARTER=true
    SERVER_MODE="Navidrome"
    SUBSONIC_URL="http://navidrome:4533"
    if [ -z "$NAVIDROME_ADMIN_PASSWORD" ]; then
      NAVIDROME_ADMIN_PASSWORD="$(random_password)"
      green "  ✓ generated a password for Navidrome's admin user (saved in .env)"
    fi
    SUBSONIC_ADMIN_USERNAME="admin"
    SUBSONIC_ADMIN_PASSWORD="$NAVIDROME_ADMIN_PASSWORD"
    green "  ✓ Keeping starter-stack Navidrome beside Octo"
  else
    green "  ✓ Using Octo's built-in music server (you can migrate navidrome.db in the Admin Dashboard)"
  fi
elif [ "$HAD_ENV" = true ] && [ -z "$EXISTING_MODE" ] && [ -z "$EXISTING_URL" ]; then
  SERVER_MODE="Navidrome"
  green "  ✓ Keeping Navidrome mode, as this install had it (its .env names no music server yet)"
  echo "    Enter your Navidrome address on the dashboard's Music server page, or move to Octo's own server from it."
else
  HAVE_NAVIDROME_DEFAULT="n"
  if [ "$EXISTING_MODE" = "Navidrome" ] || { [ -n "$EXISTING_URL" ] && [ "$EXISTING_URL" != "http://navidrome:4533" ]; }; then
    HAVE_NAVIDROME_DEFAULT="y"
  fi
  if ask_yn "  Do you want to connect to an existing Navidrome server instead?" "$HAVE_NAVIDROME_DEFAULT"; then
    SERVER_MODE="Navidrome"
    echo
    while true; do
      SUBSONIC_URL=$(ask "Navidrome URL" "$(existing SUBSONIC_URL "http://192.168.1.10:4533")")
      # localhost trap: containers can't reach the host's loopback by default
      if [[ "$SUBSONIC_URL" =~ ^https?://(localhost|127\.0\.0\.1) ]]; then
        yellow "  ⚠ 'localhost' inside the Octo container won't reach Navidrome on the host."
        echo  "    Use your machine's LAN IP (e.g. http://192.168.1.10:4533) or the special host:"
        echo  "      • Mac/Windows: http://host.docker.internal:4533"
        echo  "      • Linux:       use the LAN IP, or add 'extra_hosts' to compose"
        if ask_yn "  Continue with that URL anyway?" "n"; then break; fi
        echo
        continue
      fi
      if probe_navidrome "$SUBSONIC_URL"; then break; fi
      if ask_yn "  Continue with this URL anyway?" "n"; then break; fi
      echo
    done
  else
    SERVER_MODE="Octo"
    green "  ✓ Using Octo's built-in music server and web player (no Navidrome required)"
  fi
fi
# The answer above decides only the navidrome profile, and the Mornye question below the
# spotiflac one; any other profile the old .env named stays (an old sonic is harmless:
# octo-sonic needs no profile any more).
profiles=()
MORNYE_WAS_ON=false
IFS=',' read -r -a old_profiles <<< "$(existing COMPOSE_PROFILES)"
for p in "${old_profiles[@]}"; do
  p="${p// /}"
  [ "$p" = spotiflac ] && MORNYE_WAS_ON=true
  if [ -n "$p" ] && [ "$p" != navidrome ] && [ "$p" != spotiflac ]; then profiles+=("$p"); fi
done
[ "$STARTER" = true ] && profiles+=(navidrome)
echo

DOWNLOAD_PATH_RAW=$(ask "Music directory on this host (where downloads will land)" \
  "$(existing DOWNLOAD_PATH "./downloads")")
DOWNLOAD_PATH=$(abs_path "$DOWNLOAD_PATH_RAW")
if [ "$DOWNLOAD_PATH" != "$DOWNLOAD_PATH_RAW" ]; then
  dim "  resolved to absolute: $DOWNLOAD_PATH"
fi
mkdir -p "$DOWNLOAD_PATH" 2>/dev/null || {
  red "  Couldn't create $DOWNLOAD_PATH — pick a location you can write to (or run with sudo)."
  exit 1
}
if [ ! -w "$DOWNLOAD_PATH" ]; then
  red "  $DOWNLOAD_PATH isn't writable. Pick a different location or fix permissions."
  exit 1
fi
green "  ✓ $DOWNLOAD_PATH is ready"
echo

# ─────────────────────────────────────────────────────────────────
# Last.fm
# ─────────────────────────────────────────────────────────────────
bold "─── Last.fm (powers radio + discovery) ─────────────────────"
echo "  Get a key at https://www.last.fm/api/account/create (from Dec 1, 2026 it needs Last.fm Pro)"
echo "  (leave blank to skip: search uses Deezer, Last.fm radio and scrobbling stay off)"
LASTFM_API_KEY=$(ask_secret "Last.fm API key" "$(existing LASTFM_API_KEY)")
[ -n "$LASTFM_API_KEY" ] && probe_lastfm "$LASTFM_API_KEY" || true
echo

# ─────────────────────────────────────────────────────────────────
# Soulseek
# ─────────────────────────────────────────────────────────────────
bold "─── Soulseek (downloads when you heart a song) ─────────────"
echo "  Sign up free at https://www.slsknet.org/news/node/1"
echo "  These are your Soulseek-network credentials; slskd uses them to log in."
if [ -z "$(existing SLSKD_SOULSEEK_USERNAME)" ]; then
  echo "  (leave the username blank to skip Soulseek: hearts then download from YouTube)"
fi
SLSKD_SOULSEEK_USERNAME=$(ask "Your Soulseek username" "$(existing SLSKD_SOULSEEK_USERNAME)")
# A login slskd keeps in its own settings counts too: slskd reads its yml before the environment.
SLSKD_YML="$(existing SLSKD_STATE_DIR slskd-state)/slskd.yml"
YML_NAME=""
YML_UNREADABLE=false
if [ -e "$SLSKD_YML" ]; then
  if [ -r "$SLSKD_YML" ]; then
    YML_NAME="$(awk '/^soulseek:/{s=1;next} /^[^[:space:]#]/{s=0} s && /^  username:/{sub(/^  username:[[:space:]]*/,""); gsub(/["'\'']/,""); print; exit}' "$SLSKD_YML" || true)"
    [ -n "${YML_NAME#\~}" ] || YML_NAME=""
  else
    YML_UNREADABLE=true
  fi
fi
HAS_LOGIN=false
if [ -n "$SLSKD_SOULSEEK_USERNAME" ] || [ -n "$YML_NAME" ] || [ "$YML_UNREADABLE" = true ]; then
  HAS_LOGIN=true
fi
if [ "$YML_UNREADABLE" = true ] && [ -z "$SLSKD_SOULSEEK_USERNAME" ]; then
  dim "  slskd's own settings ($SLSKD_YML) could not be read, so Soulseek stays on."
fi
SLSKD_SOULSEEK_PASSWORD="$(existing SLSKD_SOULSEEK_PASSWORD)"
if [ -n "$SLSKD_SOULSEEK_USERNAME" ]; then
  SLSKD_SOULSEEK_PASSWORD=$(ask_secret "Your Soulseek password" "$SLSKD_SOULSEEK_PASSWORD")
fi
SLSKD_SHARE_LIBRARY="$(existing SLSKD_SHARE_LIBRARY false)"
if [ "$HAS_LOGIN" = true ]; then
  echo
  echo "  Soulseek runs on sharing: many users will not send files to someone who"
  echo "  shares nothing. slskd can share your music folder back, read-only, with"
  echo "  4 uploads at a time. You can turn it on or off later on the dashboard's"
  echo "  Soulseek page."
  SHARE_DEFAULT="y"
  [ "$(existing SLSKD_SHARE_LIBRARY)" = "false" ] && SHARE_DEFAULT="n"
  if ask_yn "  Share your music library on Soulseek?" "$SHARE_DEFAULT"; then
    SLSKD_SHARE_LIBRARY=true
    echo "  Forward TCP port 50300 on your router to this machine so people can"
    echo "  connect. Never forward 5030."
  else
    SLSKD_SHARE_LIBRARY=false
  fi
fi
# Soulseek on or off: off with no login; one switched off by hand while it had a login stays off.
if [ "$HAS_LOGIN" = false ]; then
  SLSKD_ENABLED=false
elif [ "$(existing SLSKD_ENABLED)" = "false" ] && [ -n "$(existing SLSKD_SOULSEEK_USERNAME)$YML_NAME" ]; then
  SLSKD_ENABLED=false
else
  SLSKD_ENABLED=true
fi
echo

# ─────────────────────────────────────────────────────────────────
# Optional Mornye (SpotiFLAC)
# ─────────────────────────────────────────────────────────────────
bold "─── Mornye (optional: songs Soulseek does not have) ────────"
echo "  Octo can ask a Mornye server (formerly SpotiFLAC) of your own, started"
echo "  beside Octo. Mornye brings no extensions: it installs the ones your"
echo "  extension registry lists. Its image is about 2 GB to download the first time."
MORNYE_DEFAULT="n"
[ "$MORNYE_WAS_ON" = true ] && MORNYE_DEFAULT="y"
MORNYE_ON=false
if ask_yn "  Set up Mornye?" "$MORNYE_DEFAULT"; then MORNYE_ON=true; fi
MORNYE_LINES=""
if [ "$MORNYE_ON" = true ]; then
  profiles+=(spotiflac)
  if [ "$MORNYE_WAS_ON" = true ]; then
    # Already set up: its lines stay exactly as they were.
    MORNYE_LINES="$(setting SPOTIFLAC_ENABLED true)
$(setting SPOTIFLAC_URL http://spotiflac:8000)
$(setting SPOTIFLAC_WEB_TOKEN "")
$(setting SPOTIFLAC_REGISTRIES "")"
  else
    SPOTIFLAC_REGISTRIES=$(ask "Your extension registry's address (blank: set SPOTIFLAC_REGISTRIES in .env later)" "$(existing SPOTIFLAC_REGISTRIES)")
    [ -n "$SPOTIFLAC_REGISTRIES" ] || yellow "  Mornye installs no extensions until SPOTIFLAC_REGISTRIES is set in .env."
    SPOTIFLAC_WEB_TOKEN="$(existing SPOTIFLAC_WEB_TOKEN)"
    if [ -z "$SPOTIFLAC_WEB_TOKEN" ]; then
      SPOTIFLAC_WEB_TOKEN="$(random_password 48)"
      green "  ✓ generated Mornye's web token (saved in .env as SPOTIFLAC_WEB_TOKEN)"
    fi
    MORNYE_LINES="SPOTIFLAC_ENABLED=true
SPOTIFLAC_URL=http://spotiflac:8000
SPOTIFLAC_WEB_TOKEN=\"$SPOTIFLAC_WEB_TOKEN\"
SPOTIFLAC_REGISTRIES=\"$SPOTIFLAC_REGISTRIES\""
  fi
elif [ "$MORNYE_WAS_ON" = true ]; then
  # Off now: Octo stops asking the Mornye this stack ran; one running elsewhere stays as set.
  old_url="$(existing SPOTIFLAC_URL)"
  old_host="${old_url#*://}"
  old_host="${old_host%%[:/]*}"
  if [ "${old_host,,}" = spotiflac ]; then
    MORNYE_LINES="SPOTIFLAC_ENABLED=false"
  fi
fi
COMPOSE_PROFILES="$(IFS=,; echo "${profiles[*]}")"
echo

# ─────────────────────────────────────────────────────────────────
# Optional Lidarr heart source
# ─────────────────────────────────────────────────────────────────
bold "─── Heart download source ──────────────────────────────────"
# The dashboard's own settings file outranks .env: what it manages is changed there.
CFG_JSON="$(existing OCTO_CONFIG_DIR octo-config)/settings.json"
dashboard_has() { [ -r "$CFG_JSON" ] && grep -q "\"$1\"" "$CFG_JSON"; }
# One of the four sources, from 1-4 or a name in any case, with or without spaces, - or _.
normalize_source() {
  local v="${1,,}"
  v="${v//[_ -]/}"
  case "$v" in
    1|soulseek) echo Soulseek ;;
    2|youtube) echo YouTube ;;
    3|soulseekthenyoutube) echo SoulseekThenYouTube ;;
    4|lidarr) echo Lidarr ;;
    *) echo "" ;;
  esac
}
needs_soulseek() { [ "$1" = Soulseek ] || [ "$1" = SoulseekThenYouTube ]; }
# With Soulseek off, the Soulseek step is Mornye alone; with neither, nothing.
SOULSEEK_USABLE=false
{ [ "$SLSKD_ENABLED" = true ] || [ "$MORNYE_ON" = true ]; } && SOULSEEK_USABLE=true
OLD_SOURCE="$(normalize_source "$(existing DOWNLOAD_SOURCE)")"
SOURCE_DEFAULT="$OLD_SOURCE"
if [ -z "$SOURCE_DEFAULT" ] || { [ "$SLSKD_ENABLED" = false ] && needs_soulseek "$SOURCE_DEFAULT"; }; then
  if [ "$SLSKD_ENABLED" = true ]; then
    SOURCE_DEFAULT=Soulseek
  elif [ "$MORNYE_ON" = true ]; then
    SOURCE_DEFAULT=SoulseekThenYouTube
  else
    SOURCE_DEFAULT=YouTube
  fi
  if [ -n "$OLD_SOURCE" ] && [ "$OLD_SOURCE" != "$SOURCE_DEFAULT" ]; then
    yellow "  Soulseek is off, so the default is now $SOURCE_DEFAULT instead of $OLD_SOURCE."
  fi
fi
if dashboard_has HeartDownloadSources; then
  DOWNLOAD_SOURCE="$(existing DOWNLOAD_SOURCE "$SOURCE_DEFAULT")"
  dim "  Heart download priority is managed on the dashboard (Streams & hearts); change it there."
  [ "$SOULSEEK_USABLE" = true ] || yellow "  Soulseek is off: make sure YouTube is on in Heart download priority."
else
  if [ "$SLSKD_ENABLED" = true ] && [ "$MORNYE_ON" = true ]; then
    first="Soulseek, with your Mornye"
  elif [ "$SLSKD_ENABLED" = true ]; then
    first="Soulseek"
  elif [ "$MORNYE_ON" = true ]; then
    first="Mornye alone (Soulseek is off)"
  else
    first="Soulseek (off: no Soulseek username)"
  fi
  echo "  1  $first"
  echo "  2  YouTube: YouTube's own audio, needs no account"
  echo "  3  Soulseek then YouTube: the first, then YouTube when it has nothing"
  echo "  4  Lidarr: your existing Lidarr server; always fetches the full album"
  echo "  Change the order later on the dashboard (Streams & hearts, Heart download priority)."
  while true; do
    DOWNLOAD_SOURCE="$(normalize_source "$(ask "Heart download source (1-4)" "$SOURCE_DEFAULT")")"
    if [ -z "$DOWNLOAD_SOURCE" ]; then
      red "  please answer 1, 2, 3 or 4"
      continue
    fi
    if [ "$SOULSEEK_USABLE" = false ] && needs_soulseek "$DOWNLOAD_SOURCE"; then
      yellow "  Soulseek is off (no Soulseek username was given): pick 2 or 4, or re-run with a username."
      continue
    fi
    break
  done
fi
LIDARR_URL="$(existing LIDARR_URL)"
LIDARR_API_KEY="$(existing LIDARR_API_KEY)"
LIDARR_ROOT_FOLDER_PATH="$(existing LIDARR_ROOT_FOLDER_PATH)"
LIDARR_QUALITY_PROFILE_ID="$(existing LIDARR_QUALITY_PROFILE_ID "0")"
LIDARR_METADATA_PROFILE_ID="$(existing LIDARR_METADATA_PROFILE_ID "0")"
LIDARR_COMPLETION_MODE="$(existing LIDARR_COMPLETION_MODE "Accepted")"
LIDARR_IMPORT_TIMEOUT_SECONDS="$(existing LIDARR_IMPORT_TIMEOUT_SECONDS "1800")"
LIDARR_KEEPS_ALBUMS="$(existing LIDARR_KEEPS_ALBUMS "false")"
if [ "${DOWNLOAD_SOURCE,,}" = "lidarr" ]; then
  echo "  Lidarr must already have working indexers and a download client."
  LIDARR_URL=$(ask "Lidarr URL (reachable from the Octo container)" "$LIDARR_URL")
  LIDARR_API_KEY=$(ask_secret "Lidarr API key" "$LIDARR_API_KEY")
  dim "  Choose the Lidarr root folder and profiles in Octo's admin UI after startup."
fi
echo

# ─────────────────────────────────────────────────────────────────
# AcoustID user key
# ─────────────────────────────────────────────────────────────────
bold "─── AcoustID (proves each download is the song you heard) ─"
ACOUSTID_USER_KEY="$(existing ACOUSTID_USER_KEY)"
if dashboard_has AcoustIdUserApiKey; then
  dim "  Your AcoustID key is managed on the dashboard (Soulseek, Verify downloads): paste a key or use Connect AcoustID there."
else
  echo "  From January 1, 2027 AcoustID needs your own free key. Sign in at"
  echo "  https://acoustid.org/api-key to get one, or connect your account later on"
  echo "  the dashboard: Soulseek, Verify downloads, Connect AcoustID."
  ACOUSTID_USER_KEY=$(ask_secret "AcoustID user key (blank: connect AcoustID on the dashboard later)" "$ACOUSTID_USER_KEY")
fi
echo

# ─────────────────────────────────────────────────────────────────
# Storage / layout (keep the simple defaults visible)
# ─────────────────────────────────────────────────────────────────
bold "─── Storage / layout ───────────────────────────────────────"
normalize_storage_mode() {
  local v="${1,,}"
  v="${v//[[:space:]_-]/}"
  case "$v" in
    1|stream) echo Stream ;;
    2|permanent) echo Permanent ;;
    3|cache) echo Cache ;;
    *) echo "" ;;
  esac
}
normalize_folder_structure() {
  local v="${1,,}"
  v="${v//[[:space:]_-]/}"
  case "$v" in
    1|flat) echo Flat ;;
    2|byartist) echo ByArtist ;;
    3|organized) echo Organized ;;
    4|custom) echo Custom ;;
    *) echo "" ;;
  esac
}
STORAGE_DEFAULT="$(normalize_storage_mode "$(existing STORAGE_MODE)")"
STORAGE_DEFAULT="${STORAGE_DEFAULT:-Stream}"
echo "  1  Stream: plays songs from outside your library; star one to download it (recommended)"
echo "  2  Permanent: downloads every song you play"
echo "  3  Cache: keeps songs you play for a while, then cleans them up"
while true; do
  STORAGE_MODE="$(normalize_storage_mode "$(ask "Storage mode (1-3)" "$STORAGE_DEFAULT")")"
  if [ -z "$STORAGE_MODE" ]; then
    red "  please answer 1, 2 or 3"
    continue
  fi
  break
done
echo
FOLDER_DEFAULT="$(normalize_folder_structure "$(existing FOLDER_STRUCTURE)")"
FOLDER_DEFAULT="${FOLDER_DEFAULT:-Flat}"
echo "  1  Flat: Artist - Title.flac, all in one folder (easier to browse)"
echo "  2  ByArtist: Artist/Title.flac, a folder per artist"
echo "  3  Organized: Artist/Album/01 - Title.flac"
echo "  4  Custom: your own layout, set later on the dashboard (Library folder, File layout)"
while true; do
  FOLDER_STRUCTURE="$(normalize_folder_structure "$(ask "Folder layout (1-4)" "$FOLDER_DEFAULT")")"
  if [ -z "$FOLDER_STRUCTURE" ]; then
    red "  please answer 1, 2, 3 or 4"
    continue
  fi
  break
done
echo

# slskd web UI admin — auto-generate on first run, preserve on re-run
SLSKD_USERNAME="$(existing SLSKD_USERNAME "admin")"
SLSKD_PASSWORD="$(existing SLSKD_PASSWORD)"
if [ -z "$SLSKD_PASSWORD" ]; then
  SLSKD_PASSWORD="$(random_password)"
  green "  ✓ generated random slskd web admin password (saved in .env)"
fi

# The ports .env sets: the one the music apps use, and the dashboard's own (blank or 0: it
# shares Octo's port). Both lines are kept on a re-run like any line not asked about.
OCTO_PORT="$(existing OCTO_PORT 5274)"
ADMIN_PORT="$(existing ADMIN_PORT 0)"
SPLIT=false
if [[ "$ADMIN_PORT" =~ ^[0-9]+$ ]] && [ "$ADMIN_PORT" -gt 0 ]; then SPLIT=true; fi
DASHBOARD_PORT="$OCTO_PORT"
[ "$SPLIT" = false ] || DASHBOARD_PORT="$ADMIN_PORT"

# ─────────────────────────────────────────────────────────────────
# Write .env
# ─────────────────────────────────────────────────────────────────
echo
bold "─── Writing .env ───────────────────────────────────────────"
cat > .env <<EOF
# Generated by install.sh — re-run the script to update values.
# The admin UI at http://<host>:${DASHBOARD_PORT}/admin/ can also edit settings live.
# A re-run keeps every line here it does not ask about, including ones you add.

# === Required ===
SERVER_MODE=$SERVER_MODE
SUBSONIC_URL=$SUBSONIC_URL
DOWNLOAD_PATH=$DOWNLOAD_PATH
# Navidrome admin login Octo uses for rescans and its own checks.
SUBSONIC_ADMIN_USERNAME=$SUBSONIC_ADMIN_USERNAME
SUBSONIC_ADMIN_PASSWORD="$SUBSONIC_ADMIN_PASSWORD"

# === Starter stack (Navidrome started beside Octo) ===
COMPOSE_PROFILES=$COMPOSE_PROFILES
NAVIDROME_ADMIN_PASSWORD="$NAVIDROME_ADMIN_PASSWORD"

# === Last.fm ===
LASTFM_API_KEY=$LASTFM_API_KEY
$(setting LASTFM_ENABLE_RADIO true)
$(setting LASTFM_RADIO_TRACK_COUNT 50)
$(setting LASTFM_RADIO_CACHE_HOURS 24)
$(setting LASTFM_ENABLE_PERSONALIZED_STATIONS true)
$(setting LASTFM_ENABLE_DISCOVERY_STATIONS true)
$(setting LASTFM_EXPOSE_AS_PLAYLISTS true)
$(setting LASTFM_EXPOSE_AS_STREAMS true)
$(setting LASTFM_RADIO_STREAM_BITRATE_KBPS 192)
$(setting LASTFM_HISTORY_RETENTION_DAYS 90)
$(setting LASTFM_DISCOVERY_PERCENT 35)
$(setting LASTFM_REFRESH_INTERVAL_HOURS 12)
$(setting LASTFM_MINIMUM_PLAYS 10)

# === Soulseek (slskd) ===
SLSKD_USERNAME=$SLSKD_USERNAME
SLSKD_PASSWORD=$SLSKD_PASSWORD
$(setting SLSKD_SEARCH_WAIT_SECONDS 6)
$(setting SLSKD_MIN_FILE_SIZE_BYTES 5242880)
$(setting SLSKD_PREFERRED_EXTENSION flac)
$(setting SLSKD_DOWNLOAD_TIMEOUT_SECONDS 180)
SLSKD_SOULSEEK_USERNAME=$SLSKD_SOULSEEK_USERNAME
SLSKD_SOULSEEK_PASSWORD="$SLSKD_SOULSEEK_PASSWORD"
SLSKD_SHARE_LIBRARY=$SLSKD_SHARE_LIBRARY
# Soulseek on or off; off when no Soulseek login is set.
SLSKD_ENABLED=$SLSKD_ENABLED

# === Existing Lidarr (optional) ===
LIDARR_URL=$LIDARR_URL
LIDARR_API_KEY=$LIDARR_API_KEY
LIDARR_ROOT_FOLDER_PATH=$LIDARR_ROOT_FOLDER_PATH
LIDARR_QUALITY_PROFILE_ID=$LIDARR_QUALITY_PROFILE_ID
LIDARR_METADATA_PROFILE_ID=$LIDARR_METADATA_PROFILE_ID
LIDARR_COMPLETION_MODE=$LIDARR_COMPLETION_MODE
LIDARR_IMPORT_TIMEOUT_SECONDS=$LIDARR_IMPORT_TIMEOUT_SECONDS
LIDARR_KEEPS_ALBUMS=$LIDARR_KEEPS_ALBUMS

# === Storage / layout ===
STORAGE_MODE=$STORAGE_MODE
$(setting DOWNLOAD_MODE Track)
DOWNLOAD_SOURCE=$DOWNLOAD_SOURCE
$(setting DOWNLOAD_ON_STAR true)
$(setting DOWNLOAD_ALBUM_ON_STAR true)
$(setting DOWNLOAD_ALBUM_ON_SONG_STAR false)
$(setting WAIT_FOR_LOSSLESS_ON_PLAY false)
FOLDER_STRUCTURE=$FOLDER_STRUCTURE
$(setting USE_LOCAL_STAGING false)
$(setting EXPLICIT_FILTER All)
$(setting CACHE_DURATION_HOURS 1)
$(setting ENABLE_EXTERNAL_PLAYLISTS false)

# === AcoustID (your user key; or Connect AcoustID on the dashboard) ===
ACOUSTID_USER_KEY="$ACOUSTID_USER_KEY"

# === Mornye (optional) ===
$MORNYE_LINES

# === yt-dlp shim (defaults are fine) ===
$(setting YTDLP_MAX_CONCURRENT 5)
$(setting YTDLP_SEARCH_CACHE_MAX 1024)
$(setting YTDLP_URL_CACHE_MAX 512)
$(setting YTDLP_URL_CACHE_TTL 3600)
$(setting YTDLP_PLAYER_CLIENT visionos)
$(lyrics_block)
EOF
# Every other line the old .env had goes back in as it was: settings this installer
# never writes (LASTFM_API_SECRET, OCTO_CONFIG_DIR, one added by a later release),
# so a re-run never drops something the user set.
kept=()
for key in "${OLD_KEYS[@]}"; do
  grep -q "^$key=" .env || kept+=("${OLD_LINE[$key]}")
done
if [ "${#kept[@]}" -gt 0 ]; then
  printf '\n# === Kept from your earlier .env ===\n' >> .env
  printf '%s\n' "${kept[@]}" >> .env
fi
chmod 600 .env
green "✓ wrote .env (chmod 600)"
# Mornye turned off: its container and image go (a profile left out is not stopped by up -d).
if [ "$MORNYE_WAS_ON" = true ] && [ "$MORNYE_ON" = false ]; then
  mornye_image="$({ docker compose --profile spotiflac config --images spotiflac 2>/dev/null || true; } | awk 'NR==1{print}')"
  docker compose --profile spotiflac rm -sf spotiflac >/dev/null 2>&1 \
    || yellow "  ⚠ Mornye's container was not removed; run: docker compose --profile spotiflac rm -sf spotiflac"
  if [ -n "$mornye_image" ]; then
    docker image rm "$mornye_image" >/dev/null 2>&1 \
      || dim "  Mornye's image $mornye_image stays; docker image rm it to free about 2 GB."
  fi
fi

# Make sure the bind-mount targets exist so docker doesn't create them root-owned.
mkdir -p "$(existing OCTO_CONFIG_DIR octo-config)" "$(existing SLSKD_STATE_DIR slskd-state)"
# Family members' music needs no folder here: Octo keeps it in the music folder.
if [ "$STARTER" = true ]; then
  mkdir -p "$(existing NAVIDROME_DATA_DIR navidrome-data)"
fi
# Your own Mornye (SpotiFLAC), when its profile is on (the SPOTIFLAC_* lines are kept as they are).
case ",${COMPOSE_PROFILES// /}," in
  *,spotiflac,*) mkdir -p "$(existing SPOTIFLAC_DATA_DIR spotiflac-data)" ;;
esac

# ─────────────────────────────────────────────────────────────────
# Images + start
# ─────────────────────────────────────────────────────────────────
# Octo, the yt-dlp shim and octo-sonic are published with every release (amd64 and arm64), so
# they are pulled, not built: nothing compiles on a small machine. True when pulling gives what
# a build of this folder would: the folder's copy is the one its release published. On main,
# a branch past the release, or with changes of your own it may differ, so it is built from
# the folder instead, and the installer says so. OCTO_IMAGE_TAG in .env is the user's own
# choice of image, and outside a git checkout there is nothing to compare, so both pull.
published_copy_matches() { # the folders the image is built from
  local release
  [ -z "$(existing OCTO_IMAGE_TAG)" ] || return 0
  release="$(folder_release)"
  [ -n "$release" ] && git rev-parse -q --verify "refs/tags/$release^{commit}" > /dev/null 2>&1 || return 0
  git diff --quiet "refs/tags/$release" -- "$@" 2> /dev/null
}

# The release this folder holds: the VERSION file, or octo/octo.csproj in a folder from before
# there was one.
folder_release() {
  if [ -f VERSION ]; then
    tr -d ' \r\n' < VERSION
  else
    { sed -n 's:.*<InformationalVersion>\(.*\)</InformationalVersion>.*:\1:p' octo/octo.csproj 2>/dev/null || true; } | awk 'NR==1{print}'
  fi
}

# What Octo's image is built from (the Dockerfile's COPY lines): the Rust crates (with the cover
# design and the default settings), the dashboard and the images.
OCTO_FILES=Dockerfile,Cargo.toml,Cargo.lock,crates,VERSION,wwwroot,Assets

echo
bold "─── Getting images ─────────────────────────────────────────"
build=()
for image in "octo:$OCTO_FILES" yt-dlp-shim:yt-dlp-shim octo-sonic:sonic; do
  service="${image%%:*}"
  IFS=, read -r -a folders <<< "${image#*:}"
  if ! published_copy_matches "${folders[@]}"; then
    echo "  $service changed since its release, so it is built from this folder"
    build+=("$service-source")
  elif docker compose pull "$service"; then
    green "  ✓ pulled $service"
  else
    # No network to ghcr.io, or the image is not published: build it from the folder.
    yellow "  ⚠ could not pull $service, so it is built from this folder instead"
    build+=("$service-source")
  fi
done
if [ "${#build[@]}" -gt 0 ]; then
  case " ${build[*]} " in
    *" octo-source "* | *" octo-sonic-source "*)
      dim "  Building ${build[*]}: Octo and octo-sonic are Rust, so this takes 5 to 15 minutes and about 3 GB of memory the first time." ;;
    *) dim "  Building ${build[*]}: 2-3 minutes the first time, ~10 seconds on re-runs." ;;
  esac
  docker compose --profile source build "${build[@]}"
fi

# Octo's Mornye images (the spotiflac service): every octo-mornye tag but the one this folder's
# docker-compose.yml names, and the untagged ones earlier builds left (labeled
# app.octo.mornye=1), whether or not the spotiflac profile is on. An image a container still
# uses stays, and nothing here stops the install.
remove_old_mornye() {
  local current image
  current="$({ docker compose --profile spotiflac config --images spotiflac 2>/dev/null || true; } | awk 'NR==1{print}')"
  [ -n "$current" ] || return 0
  for image in $({ docker image ls --format '{{.Repository}}:{{.Tag}}' octo-mornye 2>/dev/null || true; }); do
    case "$image" in "$current" | *:"<none>") continue ;; esac
    if docker image rm "$image" > /dev/null 2>&1; then
      dim "  removed $image, which this release no longer runs"
    fi
  done
  docker image prune -f --filter label=app.octo.mornye=1 > /dev/null 2>&1 || true
}

echo
bold "─── Starting stack ─────────────────────────────────────────"
# SPOTIFLAC_BUILD_REF once chose the Mornye commit compose built; nothing reads it now.
if [ -n "$(existing SPOTIFLAC_BUILD_REF)" ]; then
  yellow "  ⚠ SPOTIFLAC_BUILD_REF is no longer read; Octo's Mornye is 1.0.5. To run another Mornye, set SPOTIFLAC_IMAGE."
fi
# Mornye (the spotiflac service) is not Octo's: one whose image does not get ready is
# left out, so Octo still starts. Without its profile this is the plain up -d it always was.
case ",${COMPOSE_PROFILES// /}," in
  *,spotiflac,*)
    if docker compose build spotiflac || {
      mornye_image="$({ docker compose config --images spotiflac 2>/dev/null || true; } | awk 'NR==1{print}')"
      [ -n "$mornye_image" ] && docker image inspect "$mornye_image" > /dev/null 2>&1
    }; then
      docker compose up -d
    else
      yellow "  ⚠ Mornye (spotiflac) did not get ready, so Octo starts without it. Run docker compose build spotiflac later."
      read -r -a keep <<< "$({ docker compose config --services || true; } | { grep -vx spotiflac || true; } | tr '\n' ' ')"
      docker compose up -d "${keep[@]}"
    fi ;;
  *) docker compose up -d ;;
esac
remove_old_mornye

# ─────────────────────────────────────────────────────────────────
# Wait for Octo + verify each backend
# ─────────────────────────────────────────────────────────────────
echo
echo -n "Waiting for Octo to come online "
for i in $(seq 1 60); do
  # Any answer means Octo is up: /rest/ping answers on Octo's own port even when the dashboard
  # has a port of its own.
  ping_code=$(curl -s -m 2 -o /dev/null -w '%{http_code}' "http://localhost:${OCTO_PORT}/rest/ping" 2>/dev/null || true)
  if [ -n "$ping_code" ] && [ "$ping_code" != 000 ]; then
    echo
    green "✓ Octo responded on http://localhost:${OCTO_PORT}"
    break
  fi
  echo -n "."
  sleep 2
  if [ "$i" = "60" ]; then
    echo
    red "Octo did not respond within 2 minutes."
    echo "  Inspect:   docker compose logs octo"
    echo "  Restart:   docker compose down && docker compose up -d"
    exit 1
  fi
done

if [ "$SPLIT" = true ]; then
  # The status route answers only on the dashboard's own port then, which may listen on
  # another address, so each service's state is left to the dashboard.
  echo
  dim "  The dashboard has a port of its own ($ADMIN_PORT): see each service on its Status page."
else
  echo
  bold "─── Service health ─────────────────────────────────────────"
  # Octo answers within seconds of starting, before Navidrome, slskd or the shim may be up, so
  # those get up to a minute (Octo's answer is fresh every 10 seconds). octo-sonic is not waited
  # for: it says it cannot see the music folder for as long as the folder is empty, as on a
  # fresh starter stack.
  waited=false
  for _ in $(seq 1 12); do
    status_json=$(curl -sS -m 5 "http://localhost:${OCTO_PORT}/api/admin/status" 2>/dev/null || echo "{}")
    grep -Eq '"(navidrome|slskd|ytDlpShim)":\{"ok":false' <<< "$status_json" || break
    [ "$waited" = true ] || echo -n "  waiting for the other services to start "
    waited=true
    echo -n "."
    sleep 5
  done
  if [ "$waited" = true ]; then echo; fi
  check_svc() {
    local name="$1" key="$2"
    if grep -Eq "\"$key\":\\{[^}]*\"configured\":false" <<< "$status_json"; then
      printf "  %-14s " "$name"; dim "- off (optional)"
    elif grep -q "\"$key\":{\"ok\":true" <<< "$status_json"; then
      printf "  %-14s " "$name"; green "✓ ok"
    else
      local detail
      detail=$(sed -n "s/.*\"$key\":{[^}]*\"detail\":\"\\([^\"]*\\)\".*/\\1/p" <<< "$status_json")
      detail="${detail%%$'\n'*}"
      detail="${detail:0:100}"
      printf "  %-14s " "$name"; yellow "⚠ ${detail:-not reachable, see the dashboard for why}"
    fi
  }
  check_svc "Navidrome"  "navidrome"
  check_svc "Last.fm"    "lastfm"
  check_svc "yt-dlp shim" "ytDlpShim"
  check_svc "octo-sonic" "sonic"
  check_svc "slskd"      "slskd"
  if [ "${DOWNLOAD_SOURCE,,}" = "lidarr" ]; then
    check_svc "Lidarr" "lidarr"
  fi
fi

# ─────────────────────────────────────────────────────────────────
# Update helper (optional)
# ─────────────────────────────────────────────────────────────────
# Lets the dashboard's About page install a new release with one button. Linux
# with systemd only; elsewhere the dashboard shows the command to run instead.
if [ -d /run/systemd/system ]; then
  echo
  bold "─── Updates ────────────────────────────────────────────────"
  echo "  Octo can install new releases from its dashboard, through a small"
  echo "  service on this machine (scripts/updater). Octo itself never gets"
  echo "  access to Docker; it can only ask for the newest release."
  if ask_yn "  Let the dashboard update Octo?" "y"; then
    scripts/updater/install-updater.sh || yellow "  ⚠ The update helper was not installed; the dashboard will show the command instead."
  fi
fi

# ─────────────────────────────────────────────────────────────────
# Done
# ─────────────────────────────────────────────────────────────────
echo
bold "═══════════════════════════════════════════════════════════"
green "  Done. Three things to do next:"
echo
if [ "$SERVER_MODE" = "Octo" ]; then
  echo "  1. Open the dashboard to create your owner account and scan your library:"
  bold  "       http://localhost:${DASHBOARD_PORT}/admin"
  echo
  echo "  2. Listen right in your browser or point any OpenSubsonic app at:"
  bold  "       http://<this-host>:${OCTO_PORT}"
  echo "     Manage accounts and API keys under Users in the Admin Dashboard."
else
  if [ "$STARTER" = true ]; then
    echo "  Your music server is Navidrome, started beside Octo. Its admin login,"
    echo "  for the dashboard and your music apps:"
    bold  "       admin / $NAVIDROME_ADMIN_PASSWORD"
    echo "     (also in .env as NAVIDROME_ADMIN_PASSWORD)"
    echo
  fi
  echo "  1. Open the dashboard to review settings (sign in with a Navidrome admin):"
  bold  "       http://localhost:${DASHBOARD_PORT}/admin"
  echo
  echo "  2. Point your music apps (Octo's own, Feishin, Arpeggi, Narjo, …) at:"
  bold  "       http://<this-host>:${OCTO_PORT}"
  if [ "$STARTER" = true ]; then
    echo "     Add the people who listen in Navidrome's own pages: http://<this-host>:4533"
  else
    echo "     Sign in with your Navidrome login; Octo passes it through."
  fi
fi
echo
echo "  3. Test it: search for an artist you don't fully own. Owned tracks come"
echo "     up first; recommendations from Last.fm fill the rest. Tap one to hear"
first_source="Soulseek"
[ "$SLSKD_ENABLED" = true ] || first_source="Mornye"
if dashboard_has HeartDownloadSources; then
  echo "     it. Heart it to download it from the sources in Heart download priority."
else
  case "$DOWNLOAD_SOURCE" in
    Lidarr) echo "     it. Heart it to send its full album to Lidarr." ;;
    YouTube) echo "     it. Heart it to download it from YouTube." ;;
    SoulseekThenYouTube) echo "     it. Heart it to download it via $first_source, or YouTube when $first_source has nothing." ;;
    *) echo "     it. Heart it to download it via $first_source." ;;
  esac
fi
echo
if [ "$SLSKD_ENABLED" = true ]; then
  dim "  slskd web UI:    http://<this-host>:5030    (SLSKD_USERNAME and SLSKD_PASSWORD in .env; or Open slskd on the dashboard)"
  dim "  Sharing:         forward TCP 50300 to this machine; the dashboard's Soulseek page tests it"
fi
if [ "$MORNYE_ON" = true ]; then
  dim "  Mornye:          http://<this-host>:$(existing SPOTIFLAC_PORT 8010)   (open it with ?token= and SPOTIFLAC_WEB_TOKEN from .env)"
  dashboard_has Spotiflac && dim "  Download with Mornye is managed on the dashboard's Mornye page; turn it on or off there."
fi
if [ "$STARTER" = true ]; then
  dim "  Navidrome:       http://<this-host>:4533   (add people, change passwords; music apps use ${OCTO_PORT})"
fi
dim "  Stop:            docker compose down"
dim "  Update later:    admin dashboard, About (or see Updating in the README)"
bold "═══════════════════════════════════════════════════════════"
