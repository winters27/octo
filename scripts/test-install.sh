#!/usr/bin/env bash
# Tests that re-running install.sh keeps everything the user had in .env. Runs a copy of the
# installer in a throwaway folder with docker, curl, clear and sleep faked, answering every
# question with Enter, so it runs anywhere bash does (CI runs it beside shellcheck).
#   scripts/test-install.sh
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
installer="$here/../install.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/music"
failures=0

# docker only logs, and fails the pull of any service FAKE_NO_IMAGE names (no network to
# ghcr.io) and the build of any FAKE_NO_BUILD names; its compose config lists FAKE_SERVICES, and
# names the spotiflac service's image octo-mornye:2026.10.28 (FAKE_MORNYE_IMAGE another, none for
# nothing). The local octo-mornye tags are FAKE_MORNYE_TAGS, and FAKE_IN_USE names ones a
# container uses. curl answers 200 to every status code probe and a Last.fm track to the key check,
# so each question takes the default and Octo looks healthy straight away; with
# FAKE_SLOW_SLSKD=N, Octo's status says slskd is not ok for its first N answers, and with
# FAKE_SONIC_DOWN it says octo-sonic is not ok (an empty music folder) every time.
cat > "$work/bin/docker" <<EOF
#!/usr/bin/env bash
echo "docker \$*" >> "$work/docker.log"
if [ "\$1" = compose ]; then
  shift
  # The global --profile flag comes before the verb.
  while [ "\${1:-}" = --profile ]; do shift 2; done
  if [ "\${1:-}" = pull ]; then
    for service in \${FAKE_NO_IMAGE:-}; do [ "\${2:-}" = "\$service" ] && exit 1; done
  fi
  if [ "\${1:-}" = build ]; then
    for service in \${FAKE_NO_BUILD:-}; do [ "\${2:-}" = "\$service" ] && exit 1; done
  fi
  if [ "\${1:-}" = config ] && [ "\${2:-}" = --services ]; then
    printf '%s\n' \${FAKE_SERVICES:-}
  fi
  if [ "\${1:-}" = config ] && [ "\${2:-}" = --images ] && [ "\${3:-}" = spotiflac ]; then
    image="\${FAKE_MORNYE_IMAGE-octo-mornye:2026.10.28}"
    if [ "\$image" != none ]; then
      echo "\$image"
      if [ -n "\${FAKE_EXTRA_IMAGE_LINES:-}" ]; then
        printf 'extra-line-0123456789abcdef0123456789abcdef\n%.0s' \$(seq 1 "\$FAKE_EXTRA_IMAGE_LINES")
      fi
    fi
  fi
  exit 0
fi
if [ "\$1" = image ] && [ "\$2" = inspect ] && [ -n "\${FAKE_NO_LOCAL:-}" ]; then
  exit 1
fi
if [ "\$1" = image ] && [ "\$2" = ls ]; then
  for image in \${FAKE_MORNYE_TAGS:-}; do echo "\$image"; done
fi
if [ "\$1" = image ] && [ "\$2" = rm ]; then
  for image in \${FAKE_IN_USE:-}; do [ "\$3" = "\$image" ] && { echo "conflict: \$3 is in use" >&2; exit 1; }; done
fi
exit 0
EOF
cat > "$work/bin/curl" <<'EOF'
#!/usr/bin/env bash
for arg in "$@"; do
  [ "$arg" = -w ] && { echo 200; exit 0; }
done
case "$*" in
  *audioscrobbler*)
    if [ -n "${FAKE_LASTFM_PAD_LEN:-}" ]; then
      pad="$(printf '%*s' "$FAKE_LASTFM_PAD_LEN" '' | tr ' ' 'x')"
      printf '{"track":{},\n"pad":"%s"}\n' "$pad"
    else
      echo '{"track":{}}'
    fi ;;
  */api/admin/status*)
    calls="$(( $(cat "$FAKE_STATUS_CALLS" 2>/dev/null || echo 0) + 1 ))"
    echo "$calls" > "$FAKE_STATUS_CALLS"
    if [ "$calls" -le "${FAKE_SLOW_SLSKD:-0}" ]; then ok=false; else ok=true; fi
    sonic=true; [ -z "${FAKE_SONIC_DOWN:-}" ] || sonic=false
    sonic_detail=""
    if [ -n "${FAKE_SONIC_DETAIL_LEN:-}" ]; then
      sonic_detail="$(printf '%*s' "$FAKE_SONIC_DETAIL_LEN" '' | tr ' ' 'd')"
    fi
    printf '{"services":{"slskd":{"ok":%s,"detail":"","warning":false,"configured":true},"sonic":{"ok":%s,"detail":"%s","warning":false,"configured":true}}}\n' "$ok" "$sonic" "$sonic_detail" ;;
  *) echo '{}' ;;
esac
EOF
printf '#!/usr/bin/env bash\nexit 0\n' > "$work/bin/clear"
printf '#!/usr/bin/env bash\nexit 0\n' > "$work/bin/sleep"
chmod +x "$work/bin/"*
export PATH="$work/bin:$PATH" FAKE_STATUS_CALLS="$work/status-calls"

fresh() { # a copy of the installer with no .env yet
  rm -rf "$work/octo"
  mkdir -p "$work/octo/scripts/updater"
  tr -d '\r' < "$installer" > "$work/octo/install.sh"
  # Where systemd runs (CI does), the installer offers the update helper; never install it here.
  printf '#!/usr/bin/env bash\nexit 0\n' > "$work/octo/scripts/updater/install-updater.sh"
  chmod +x "$work/octo/install.sh" "$work/octo/scripts/updater/install-updater.sh"
}
printf '\n%.0s' $(seq 1 50) > "$work/answers"
run() { # answers every question with Enter
  : > "$work/docker.log"
  rm -f "$FAKE_STATUS_CALLS"
  "$BASH" "$work/octo/install.sh" < "$work/answers" > "$work/out.log" 2>&1
}
run_with() { # answers the questions with the lines given, then Enter
  printf '%s\n' "$@" > "$work/typed"
  printf '\n%.0s' $(seq 1 50) >> "$work/typed"
  : > "$work/docker.log"
  rm -f "$FAKE_STATUS_CALLS"
  "$BASH" "$work/octo/install.sh" < "$work/typed" > "$work/out.log" 2>&1
}
# The questions before the Soulseek username on an install that already has Navidrome at
# SUBSONIC_URL: Navidrome yes, its URL, the music folder, the Last.fm key.
BEFORE_SOULSEEK=("" "" "" "")
known_navidrome() { # an .env with Navidrome and the music folder set, plus the lines given
  printf 'SUBSONIC_URL=http://192.168.1.20:4533\nDOWNLOAD_PATH=%s\n' "$work/music" > "$work/octo/.env"
  printf '%s\n' "$@" >> "$work/octo/.env"
}
# What the run pulled and built, as "pull a b | build c d".
images() {
  printf '%s | %s' "$(sed -n 's/^docker compose pull //p' "$work/docker.log" | paste -sd ' ' -)" \
    "$(sed -n 's/^docker compose \(--profile source \)\{0,1\}build //p' "$work/docker.log")"
}
expect_images() { # name, wanted images line
  [ "$(images)" = "$2" ] && pass "$1" || fail "$1: $(images) (want $2)"
}
# A setting's value as Compose reads it: the last line wins, surrounding quotes come off.
value_of() {
  local line
  line="$(tr -d '\r' < "$1" | grep "^$2=" | tail -n 1)" || return 1
  line="${line#*=}"; line="${line%\"}"; echo "${line#\"}"
}
pass() { echo "ok    $1"; }
fail() { echo "FAIL  $1"; failures=$((failures + 1)); }

# An .env the way a user who has been running Octo a while might have it: everything the
# installer asks about, a default changed by hand, settings the installer has never written,
# an empty value, a value with = in it, quotes, a Windows line ending and no final newline.
fresh
cat > "$work/octo/.env" <<EOF
# Generated by install.sh, then edited by hand.
SUBSONIC_URL=http://192.168.1.20:4533
DOWNLOAD_PATH=$work/music
LASTFM_API_KEY=abc123
LASTFM_API_SECRET=s3cret=with=equals
LASTFM_ENABLE_DISCOVERY_MIX=false
LASTFM_ENABLE_YOUR_MIX=false
LASTFM_DISCOVERY_STATION_COUNT=4
LASTFM_PERSONALIZED_STATION_COUNT=6
LASTFM_RADIO_TRACK_COUNT=80
SLSKD_USERNAME=octoadmin
SLSKD_PASSWORD=webpass
SLSKD_SEARCH_WAIT_SECONDS="12"
SLSKD_SOULSEEK_USERNAME=someone
SLSKD_SOULSEEK_PASSWORD="pass word"
DOWNLOAD_SOURCE=Soulseek
STORAGE_MODE=Permanent
FOLDER_STRUCTURE=Organized
EXPLICIT_FILTER=Clean
YTDLP_GATE_RESERVE=2
YTDLP_BG_GATE_WAIT_SEC=45
OCTO_CONFIG_DIR=$work/octo-config
MEMBERS_DIR=$work/family-members
FAMILY_ENABLED=true
UPDATES_CHECK=false
UPDATES_REPO=
COMPOSE_PROFILES=sonic,spotiflac
SPOTIFLAC_ENABLED=true
SPOTIFLAC_URL=http://spotiflac:8000
SPOTIFLAC_WEB_TOKEN="a long token"
SPOTIFLAC_DATA_DIR=$work/spotiflac-data
EOF
printf 'Custom_Key2=kept\r\nLAST_LINE=no-newline' >> "$work/octo/.env"
cp "$work/octo/.env" "$work/before.env"

run && pass "the installer finishes" || { fail "the installer stopped early:"; tail -n 20 "$work/out.log"; }

lost=()
for key in $(grep -oE '^[A-Za-z_][A-Za-z0-9_]*=' "$work/before.env" | tr -d '=' | sort -u); do
  want="$(value_of "$work/before.env" "$key")"
  got="$(value_of "$work/octo/.env" "$key")" || got="(missing)"
  [ "$got" = "$want" ] || lost+=("$key: had '$want', now '$got'")
done
[ "${#lost[@]}" = 0 ] && pass "every setting in the old .env keeps its value" || {
  fail "settings lost or changed:"; printf '        %s\n' "${lost[@]}"; }

grep -qx 'EXPLICIT_FILTER=Clean' "$work/octo/.env" && grep -qx 'LASTFM_RADIO_TRACK_COUNT=80' "$work/octo/.env" \
  && pass "a default changed by hand stays changed" || fail "a hand-changed default went back"
grep -qx 'SLSKD_SEARCH_WAIT_SECONDS="12"' "$work/octo/.env" \
  && pass "a kept line keeps its quotes" || fail "a kept line lost its quotes"
grep -qx 'UPDATES_REPO=' "$work/octo/.env" \
  && pass "an empty value is kept" || fail "an empty value was dropped"
grep -q $'\r' "$work/octo/.env" \
  && fail "a Windows line ending was copied" || pass "no Windows line endings are copied"
[ "$(grep -c '^EXPLICIT_FILTER=' "$work/octo/.env")" = 1 ] \
  && pass "no setting is written twice" || fail "a setting is written twice"
grep -q '^YTDLP_MAX_CONCURRENT=5$' "$work/octo/.env" \
  && pass "defaults the old .env lacked are added" || fail "a missing default was not added"
# Only where the file system keeps Unix permissions at all.
touch "$work/probe" && chmod 600 "$work/probe"
if [ "$(stat -c %a "$work/probe" 2>/dev/null)" = 600 ]; then
  [ "$(stat -c %a "$work/octo/.env")" = 600 ] && pass ".env is readable by its owner only" || fail ".env is not chmod 600"
fi

# Family keeps members' music in the music folder, so the installer makes no folder for it;
# an old MEMBERS_DIR line is kept like any other (checked above).
[ ! -e "$work/family-members" ] && [ ! -e "$work/octo/members" ] \
  && pass "no Family members folder is made" || fail "a Family members folder was made"
[ -d "$work/spotiflac-data" ] \
  && pass "SpotiFLAC's data folder is made while its profile is on" || fail "SpotiFLAC's data folder was not made"

grep -q '^docker compose build spotiflac$' "$work/docker.log" && grep -qx 'docker compose up -d' "$work/docker.log" \
  && pass "Mornye is built while its profile is on, then everything starts" || fail "Mornye was not built before the start"
grep -q '^docker compose pull spotiflac$' "$work/docker.log" \
  && fail "Mornye was pulled" || pass "Mornye is never pulled"

cp "$work/octo/.env" "$work/first.env"
FAKE_NO_BUILD=spotiflac run
grep -qx 'docker compose up -d' "$work/docker.log" \
  && pass "a Mornye that will not build keeps its image and everything starts" || fail "a Mornye that will not build stopped the start"
FAKE_NO_BUILD=spotiflac FAKE_NO_LOCAL=1 FAKE_SERVICES="octo octo-sonic slskd spotiflac yt-dlp-shim" run \
  && pass "the installer finishes without a Mornye it cannot get" || fail "the installer stopped on Mornye"
grep -qx 'docker compose up -d octo octo-sonic slskd yt-dlp-shim' "$work/docker.log" \
  && pass "Octo starts without Mornye when it can not be built" || fail "Octo was not started without Mornye: $(grep 'up -d' "$work/docker.log")"
grep -q 'Mornye (spotiflac) did not get ready, so Octo starts without it' "$work/out.log" \
  && pass "the installer says Mornye was left out" || fail "the installer did not say Mornye was left out"

run
cmp -s "$work/first.env" "$work/octo/.env" \
  && pass "running it again changes nothing" || { fail "a second run changed .env:"; diff "$work/first.env" "$work/octo/.env"; }

# A first install takes the defaults the questions show: Octo's own music server, no Navidrome.
fresh
run
[ ! -e "$work/octo/spotiflac-data" ] \
  && pass "a first install makes no SpotiFLAC folder" || fail "a first install made a SpotiFLAC folder"
[[ ",$(value_of "$work/octo/.env" COMPOSE_PROFILES)," != *",navidrome,"* ]] \
  && pass "a first install starts no Navidrome" || fail "a first install turned on the navidrome profile"
for want in SERVER_MODE=Octo SUBSONIC_URL= SUBSONIC_ADMIN_USERNAME= "DOWNLOAD_PATH=$work/octo/downloads" \
    DOWNLOAD_SOURCE=YouTube SLSKD_ENABLED=false STORAGE_MODE=Stream FOLDER_STRUCTURE=Flat SLSKD_USERNAME=admin \
    LIDARR_QUALITY_PROFILE_ID=0 LIDARR_COMPLETION_MODE=Accepted LIDARR_KEEPS_ALBUMS=false EXPLICIT_FILTER=All LYRICS_BESIDE_DOWNLOADS=true; do
  grep -qx "$want" "$work/octo/.env" && pass "a first install writes $want" || fail "a first install did not write $want"
done
[ -n "$(value_of "$work/octo/.env" SLSKD_PASSWORD)" ] \
  && pass "a first install makes an slskd password" || fail "no slskd password on a first install"
grep -q 'Kept from your earlier' "$work/octo/.env" \
  && fail "a first install has a kept section" || pass "a first install has nothing to keep"

# A first install run again leaves .env as it was: the lyrics line is the installer's own.
cp "$work/octo/.env" "$work/first-install.env"
run
cmp -s "$work/first-install.env" "$work/octo/.env" \
  && pass "a first install run again changes nothing" || { fail "a first install run again changed .env:"; diff "$work/first-install.env" "$work/octo/.env"; }

# An update leaves Lyrics for downloads as it was: no line stays no line, an owner's false stays false.
fresh
known_navidrome
run
grep -q '^LYRICS_BESIDE_DOWNLOADS=' "$work/octo/.env" \
  && fail "an update wrote a Lyrics for downloads line" || pass "an update with no lyrics line writes none"
fresh
known_navidrome "LYRICS_BESIDE_DOWNLOADS=false"
run
[ "$(grep -c '^LYRICS_BESIDE_DOWNLOADS=' "$work/octo/.env")" = 1 ] && grep -qx 'LYRICS_BESIDE_DOWNLOADS=false' "$work/octo/.env" \
  && ! grep -q 'Kept from your earlier' "$work/octo/.env" \
  && pass "an update keeps Lyrics for downloads off, in its own place" || fail "lyrics line on an update: $(grep LYRICS_BESIDE "$work/octo/.env" | paste -sd ' ' -)"

# An older installer wrote some settings empty; a re-run fills them with their defaults.
fresh
printf 'SUBSONIC_URL=http://192.168.1.20:4533\nDOWNLOAD_PATH=%s\nLIDARR_COMPLETION_MODE=\nSLSKD_USERNAME=\n' \
  "$work/music" > "$work/octo/.env"
run
grep -qx 'LIDARR_COMPLETION_MODE=Accepted' "$work/octo/.env" && grep -qx 'SLSKD_USERNAME=admin' "$work/octo/.env" \
  && pass "settings an older installer left empty get their defaults" || fail "empty settings stayed empty"

# An install from before Octo had its own server keeps Navidrome mode on a re-run.
fresh
known_navidrome
run
grep -qx 'SERVER_MODE=Navidrome' "$work/octo/.env" && grep -qx 'SUBSONIC_URL=http://192.168.1.20:4533' "$work/octo/.env" \
  && pass "an update of a Navidrome install stays in Navidrome mode" || fail "a Navidrome install changed mode: $(grep -E '^(SERVER_MODE|SUBSONIC_URL)=' "$work/octo/.env" | paste -sd ' ' -)"
fresh
printf 'DOWNLOAD_PATH=%s\n' "$work/music" > "$work/octo/.env"
run
grep -qx 'SERVER_MODE=Navidrome' "$work/octo/.env" && grep -q 'Keeping Navidrome mode' "$work/out.log" \
  && pass "an older .env naming no music server keeps Navidrome mode and says so" || fail "an older .env with no music server became: $(grep '^SERVER_MODE=' "$work/octo/.env")"

# Octo and the sidecars are pulled and nothing is built; one that will not pull is built instead.
fresh
run
expect_images "Octo and the sidecars are pulled, nothing is built" "octo yt-dlp-shim octo-sonic | "
grep -Eq 'compose (build|pull) spotiflac|image inspect' "$work/docker.log" \
  && fail "without its profile Mornye was got ready" || pass "without its profile Mornye is never got ready"
grep -q 'compose up -d' "$work/docker.log" && pass "the stack is started" || fail "the stack was not started"
FAKE_NO_IMAGE=octo run
expect_images "Octo that will not pull is built from the folder" "octo yt-dlp-shim octo-sonic | octo-source"
grep -q 'could not pull octo, so it is built' "$work/out.log" && pass "the installer says Octo is built here" || fail "the installer did not say Octo is built here"
FAKE_NO_IMAGE=octo-sonic run
expect_images "a sidecar that will not pull is built from the folder" "octo yt-dlp-shim octo-sonic | octo-sonic-source"
FAKE_NO_IMAGE="octo yt-dlp-shim octo-sonic" run && pass "without ghcr.io the installer still finishes" || fail "without ghcr.io the installer stopped"
expect_images "without ghcr.io everything is built" "octo yt-dlp-shim octo-sonic | octo-source yt-dlp-shim-source octo-sonic-source"

# In a git checkout, an image whose folder changed since the release the folder names is built,
# because its published image is not what the folder holds: Octo's own code, its Dockerfile, the
# dashboard it serves, or a sidecar. A change to a file no image is built from, such as the docs,
# still pulls Octo. One the user pinned with OCTO_IMAGE_TAG is pulled anyway. The release is the
# VERSION file's; the old C# project's number (octo/octo.csproj, still in folders from 2026.10.05
# and earlier) is read only when there is no VERSION.
fresh
(
  cd "$work/octo" || exit 1
  mkdir -p octo wwwroot crates/octo/src yt-dlp-shim sonic docs
  echo 2026.10.08 > VERSION
  printf '<InformationalVersion>2026.10.05</InformationalVersion>\n' > octo/octo.csproj
  echo one > crates/octo/src/main.rs && echo one > Dockerfile && echo one > wwwroot/admin.js
  echo one > docs/notes.md
  echo one > yt-dlp-shim/app.py && echo one > sonic/main.rs
  git init -q . && git config core.autocrlf false && git add -A && git -c user.email=t@example.com -c user.name=t commit -qm release && git tag 2026.10.08
) || fail "could not make the test checkout"
run
expect_images "a checkout of the release pulls all three" "octo yt-dlp-shim octo-sonic | "
echo two > "$work/octo/yt-dlp-shim/app.py"
run
expect_images "a shim changed since the release is built" "octo octo-sonic | yt-dlp-shim-source"
git -C "$work/octo" checkout -q -- yt-dlp-shim
echo two > "$work/octo/crates/octo/src/main.rs"
run
expect_images "Octo changed since the release is built, never pulled over" "yt-dlp-shim octo-sonic | octo-source"
grep -q 'octo changed since its release, so it is built from this folder' "$work/out.log" \
  && pass "the installer says why Octo is built" || fail "the installer did not say why Octo is built"
git -C "$work/octo" checkout -q -- crates
echo two > "$work/octo/wwwroot/admin.js"
run
expect_images "a changed dashboard builds Octo" "yt-dlp-shim octo-sonic | octo-source"
git -C "$work/octo" checkout -q -- wwwroot
echo two > "$work/octo/docs/notes.md"
run
expect_images "a change to the docs alone still pulls Octo" "octo yt-dlp-shim octo-sonic | "
git -C "$work/octo" checkout -q -- docs
echo two > "$work/octo/Dockerfile"
run
expect_images "a changed Dockerfile builds Octo" "yt-dlp-shim octo-sonic | octo-source"
git -C "$work/octo" checkout -q -- Dockerfile
git -C "$work/octo" rm -q VERSION && git -C "$work/octo" -c user.email=t@example.com -c user.name=t commit -qm "no VERSION"
git -C "$work/octo" tag 2026.10.05
echo two > "$work/octo/yt-dlp-shim/app.py"
run
expect_images "a folder from before VERSION reads its release from octo.csproj" "octo octo-sonic | yt-dlp-shim-source"
git -C "$work/octo" checkout -q -- yt-dlp-shim
echo "OCTO_IMAGE_TAG=latest" >> "$work/octo/.env"
echo two > "$work/octo/Dockerfile"
run
expect_images "a tag the user chose is pulled" "octo yt-dlp-shim octo-sonic | "

# Octo answers within seconds now that it is pulled; a service still starting is waited for.
fresh
FAKE_SLOW_SLSKD=2 run
grep -q 'waiting for the other services to start' "$work/out.log" && grep -Eq 'slskd +.*ok' "$work/out.log"   && pass "a service still starting is waited for, then shown ok" || { fail "slskd still starting:"; grep -E 'waiting|slskd  ' "$work/out.log"; }
fresh
run
grep -q 'waiting for the other services' "$work/out.log"   && fail "the installer waited with every service ok" || pass "with every service ok the installer does not wait"
fresh
FAKE_SONIC_DOWN=1 run
grep -q 'waiting for the other services' "$work/out.log"   && fail "the installer waited for octo-sonic on an empty music folder" || pass "octo-sonic on an empty music folder is not waited for"

# A dashboard on a port of its own: Octo is checked and printed on the .env ports, and the
# service health, which only the dashboard's port answers, is left to the dashboard.
fresh
known_navidrome "OCTO_PORT=6000" "ADMIN_PORT=6001"
run
grep -q 'Octo responded on http://localhost:6000' "$work/out.log" && grep -q 'http://localhost:6001/admin' "$work/out.log" \
  && grep -q 'http://<this-host>:6000' "$work/out.log" && ! grep -q 'Service health' "$work/out.log" \
  && pass "a split install checks and prints its own ports" || fail "split install: $(grep -E 'responded|/admin|this-host|Service health' "$work/out.log" | paste -sd ' ' -)"
[ -s "$FAKE_STATUS_CALLS" ] && fail "a split install asked Octo's port for the dashboard's status" || pass "a split install leaves service health to the dashboard"

# The installer's answer decides only the navidrome profile; any other profile stays.
fresh
printf 'SUBSONIC_URL=http://navidrome:4533\nDOWNLOAD_PATH=%s\nCOMPOSE_PROFILES=sonic,navidrome\n' "$work/music" > "$work/octo/.env"
run
grep -qx 'COMPOSE_PROFILES=sonic,navidrome' "$work/octo/.env" \
  && pass "a starter stack keeps its profiles" || fail "starter profiles: $(grep COMPOSE_PROFILES "$work/octo/.env")"

# Old Mornye images go once the stack starts, whether or not the spotiflac profile is on: every
# octo-mornye tag but the one docker-compose.yml names, then the untagged ones Octo's builds left.
MORNYE_103=octo-mornye:5660533bf12592e9de68508cef506f173f58d14f
removed() { sed -n 's/^docker image rm //p' "$work/docker.log" | paste -sd ' ' -; }
fresh
FAKE_MORNYE_TAGS="$MORNYE_103 octo-mornye:2026.10.22 octo-mornye:2026.10.28" run \
  && pass "the installer finishes while removing old Mornye images" || fail "the installer stopped removing old Mornye images"
[ "$(removed)" = "$MORNYE_103 octo-mornye:2026.10.22" ] \
  && pass "every octo-mornye tag but this release's is removed, without the profile too" || fail "removed: $(removed)"
grep -qx 'docker image prune -f --filter label=app.octo.mornye=1' "$work/docker.log" \
  && pass "untagged images Octo's Mornye builds left are pruned" || fail "the untagged Mornye images were not pruned"
[ "$(grep -n -e '^docker compose up -d' -e '^docker image ls' "$work/docker.log" | cut -d: -f2- | awk 'NR==1{print}')" = "docker compose up -d" ] \
  && pass "the removal comes after the stack starts" || fail "the removal came before the start"
FAKE_MORNYE_TAGS="$MORNYE_103" FAKE_IN_USE="$MORNYE_103" run \
  && pass "an old Mornye image still in use never stops the installer" || fail "an image in use stopped the installer"
FAKE_MORNYE_TAGS="" run && [ -z "$(removed)" ] \
  && pass "with no old Mornye images nothing is removed" || fail "with no old images: removed $(removed)"
FAKE_MORNYE_IMAGE=none FAKE_MORNYE_TAGS="$MORNYE_103" run && ! grep -q '^docker image' "$work/docker.log" \
  && pass "a compose file that names no Mornye removes nothing" || fail "it removed images without knowing the current one"

# SPOTIFLAC_BUILD_REF is no longer read; a .env that sets it is told, and the line is kept.
fresh
printf 'SUBSONIC_URL=http://192.168.1.20:4533\nDOWNLOAD_PATH=%s\nSPOTIFLAC_BUILD_REF=5660533b\n' "$work/music" > "$work/octo/.env"
run
grep -q "SPOTIFLAC_BUILD_REF is no longer read; Octo's Mornye is 1.0.5. To run another Mornye, set SPOTIFLAC_IMAGE." "$work/out.log" \
  && pass "a set SPOTIFLAC_BUILD_REF is said to be no longer read" || fail "the installer said nothing about SPOTIFLAC_BUILD_REF"
grep -qx 'SPOTIFLAC_BUILD_REF=5660533b' "$work/octo/.env" \
  && pass "and its line stays in .env" || fail "the SPOTIFLAC_BUILD_REF line was dropped"
printf 'SUBSONIC_URL=http://192.168.1.20:4533\nDOWNLOAD_PATH=%s\nSPOTIFLAC_BUILD_REF=\n' "$work/music" > "$work/octo/.env"
run
grep -q 'SPOTIFLAC_BUILD_REF' "$work/out.log" \
  && fail "a blank SPOTIFLAC_BUILD_REF was mentioned" || pass "a blank SPOTIFLAC_BUILD_REF is not mentioned"

# The heart source: YouTube when Soulseek is off, Soulseek with a login, typed answers normalized.
fresh
known_navidrome "DOWNLOAD_SOURCE=Soulseek"
run
grep -qx 'DOWNLOAD_SOURCE=YouTube' "$work/octo/.env" && grep -q 'Soulseek is off, so the default is now YouTube instead of Soulseek' "$work/out.log" \
  && pass "an old Soulseek default with no Soulseek login becomes YouTube" || fail "source: $(grep DOWNLOAD_SOURCE "$work/octo/.env")"
fresh
known_navidrome "SLSKD_SOULSEEK_USERNAME=someone"
run
grep -qx 'DOWNLOAD_SOURCE=Soulseek' "$work/octo/.env" && grep -qx 'SLSKD_ENABLED=true' "$work/octo/.env" \
  && pass "a Soulseek login keeps Soulseek on and the default" || fail "with a login: $(grep -E 'DOWNLOAD_SOURCE|SLSKD_ENABLED' "$work/octo/.env" | paste -sd ' ' -)"
fresh
known_navidrome "SLSKD_SOULSEEK_USERNAME=someone"
run_with "${BEFORE_SOULSEEK[@]}" "" "" "" "" "bogus" "soulseek then youtube"
grep -q 'please answer 1, 2, 3 or 4' "$work/out.log" && grep -qx 'DOWNLOAD_SOURCE=SoulseekThenYouTube' "$work/octo/.env" \
  && pass "an unknown source is asked again, a typed name is written as the server spells it" || fail "typed source: $(grep DOWNLOAD_SOURCE "$work/octo/.env")"
fresh
known_navidrome "SLSKD_SOULSEEK_USERNAME=someone"
run_with "${BEFORE_SOULSEEK[@]}" "" "" "" "" "3"
grep -qx 'DOWNLOAD_SOURCE=SoulseekThenYouTube' "$work/octo/.env" \
  && pass "a source picked by its number" || fail "numbered source: $(grep DOWNLOAD_SOURCE "$work/octo/.env")"
fresh
known_navidrome "SLSKD_ENABLED=false"
run_with "${BEFORE_SOULSEEK[@]}" "newname" "" "" "" "1"
grep -qx 'SLSKD_ENABLED=true' "$work/octo/.env" && grep -qx 'DOWNLOAD_SOURCE=Soulseek' "$work/octo/.env" \
  && pass "a Soulseek login added later turns Soulseek on" || fail "added login: $(grep -E 'DOWNLOAD_SOURCE|SLSKD_ENABLED' "$work/octo/.env" | paste -sd ' ' -)"
fresh
known_navidrome
mkdir -p "$work/octo/slskd-state"
printf 'web:\n  authentication:\n    username: admin\nsoulseek:\n  username: fromyml\n' > "$work/octo/slskd-state/slskd.yml"
run
grep -qx 'SLSKD_ENABLED=true' "$work/octo/.env" && grep -qx 'DOWNLOAD_SOURCE=Soulseek' "$work/octo/.env" \
  && pass "a login in slskd's own settings counts" || fail "yml login: $(grep -E 'DOWNLOAD_SOURCE|SLSKD_ENABLED' "$work/octo/.env" | paste -sd ' ' -)"

# AcoustID: a typed key is written; what the dashboard manages is not asked.
fresh
known_navidrome
run_with "${BEFORE_SOULSEEK[@]}" "" "" "" "akey123"
grep -q 'From January 1, 2027 AcoustID needs your own free key' "$work/out.log" && grep -qx 'ACOUSTID_USER_KEY="akey123"' "$work/octo/.env" \
  && pass "a typed AcoustID user key is written" || fail "AcoustID key: $(grep ACOUSTID_USER_KEY "$work/octo/.env")"
fresh
known_navidrome "DOWNLOAD_SOURCE=YouTube" "ACOUSTID_USER_KEY=kept"
mkdir -p "$work/octo/octo-config"
printf '{"Subsonic":{"HeartDownloadSources":[]},"Soulseek":{"AcoustIdUserApiKey":""}}\n' > "$work/octo/octo-config/settings.json"
run
grep -q 'Your AcoustID key is managed on the dashboard' "$work/out.log" && grep -q 'Heart download priority is managed on the dashboard' "$work/out.log" \
  && ! grep -q 'From January 1, 2027' "$work/out.log" && [ "$(value_of "$work/octo/.env" ACOUSTID_USER_KEY)" = kept ] \
  && grep -qx 'DOWNLOAD_SOURCE=YouTube' "$work/octo/.env" \
  && pass "what the dashboard manages is not asked, and its .env lines stay" || fail "dashboard-managed settings were asked or changed"

# Mornye: yes on a first install sets it up; yes on a re-run changes nothing; no takes it away.
fresh
known_navidrome
run_with "${BEFORE_SOULSEEK[@]}" "" "y" "https://registry.example/index.json"
grep -q 'about 2 GB' "$work/out.log" && grep -qx 'COMPOSE_PROFILES=spotiflac' "$work/octo/.env" \
  && grep -qx 'SPOTIFLAC_ENABLED=true' "$work/octo/.env" && grep -qx 'SPOTIFLAC_URL=http://spotiflac:8000' "$work/octo/.env" \
  && grep -qx 'SPOTIFLAC_REGISTRIES="https://registry.example/index.json"' "$work/octo/.env" \
  && [ -n "$(value_of "$work/octo/.env" SPOTIFLAC_WEB_TOKEN)" ] \
  && grep -qx 'DOWNLOAD_SOURCE=SoulseekThenYouTube' "$work/octo/.env" && grep -qx 'SLSKD_ENABLED=false' "$work/octo/.env" \
  && pass "Mornye yes with no Soulseek login: Mornye alone, then YouTube" || fail "Mornye yes: $(grep -E 'COMPOSE_PROFILES|SPOTIFLAC|DOWNLOAD_SOURCE|SLSKD_ENABLED' "$work/octo/.env" | paste -sd ' ' -)"
fresh
known_navidrome "COMPOSE_PROFILES=spotiflac" "SPOTIFLAC_ENABLED=false" "SPOTIFLAC_URL=http://spotiflac:8000" "SLSKD_SOULSEEK_USERNAME=someone"
run
grep -qx 'SPOTIFLAC_ENABLED=false' "$work/octo/.env" && grep -qx 'COMPOSE_PROFILES=spotiflac' "$work/octo/.env" \
  && pass "a paused Mornye stays paused on a re-run" || fail "paused Mornye: $(grep SPOTIFLAC_ENABLED "$work/octo/.env")"
fresh
known_navidrome "COMPOSE_PROFILES=spotiflac" "SPOTIFLAC_ENABLED=true" "SPOTIFLAC_URL=http://spotiflac:8000" "SLSKD_SOULSEEK_USERNAME=someone"
run_with "${BEFORE_SOULSEEK[@]}" "" "" "" "n"
grep -qx 'COMPOSE_PROFILES=' "$work/octo/.env" && grep -qx 'SPOTIFLAC_ENABLED=false' "$work/octo/.env" \
  && grep -qx 'docker compose --profile spotiflac rm -sf spotiflac' "$work/docker.log" \
  && pass "Mornye no takes its profile, its switch and its container away" || fail "Mornye no: $(grep -E 'COMPOSE_PROFILES|SPOTIFLAC_ENABLED' "$work/octo/.env" | paste -sd ' ' -)"

# random_password without openssl must not trip pipefail/SIGPIPE and must emit 24 alphanumeric chars.
mkdir -p "$work/no-openssl-bin"
IFS=: read -r -a path_dirs <<< "$PATH"
for bindir in "${path_dirs[@]}"; do
  [ -n "$bindir" ] && [ "$bindir" != "$work/bin" ] && [ -d "$bindir" ] || continue
  for tool in "$bindir"/*; do
    [ -e "$tool" ] || continue
    base="$(basename "$tool")"
    [ "$base" = openssl ] && continue
    [ -e "$work/no-openssl-bin/$base" ] || ln -s "$tool" "$work/no-openssl-bin/$base" 2>/dev/null || true
  done
done
fresh
if PATH="$work/bin:$work/no-openssl-bin" "$BASH" -c '! command -v openssl >/dev/null 2>&1'; then
  PATH="$work/bin:$work/no-openssl-bin" run_with "" "" "" "" "y" "" "" "" "" "" \
    && pass "first install without openssl finishes without Broken pipe" || { fail "first install without openssl failed:"; tail -n 20 "$work/out.log"; }
  grep -qi 'broken pipe' "$work/out.log" \
    && fail "without openssl printed Broken pipe" || pass "without openssl has no Broken pipe output"
  pw="$(value_of "$work/octo/.env" SLSKD_PASSWORD)"
  [[ "$pw" =~ ^[A-Za-z0-9]{24}$ ]] \
    && pass "without openssl generates a 24-char alphanumeric slskd password" || fail "slskd password without openssl: '$pw' (len ${#pw})"
  tok="$(value_of "$work/octo/.env" SPOTIFLAC_WEB_TOKEN)"
  [[ "$tok" =~ ^[A-Za-z0-9]{48}$ ]] \
    && pass "without openssl generates a 48-char alphanumeric Mornye web token" || fail "Mornye web token without openssl: '$tok' (len ${#tok})"
else
  fail "restricted PATH still resolved openssl"
fi

# random_password fails fast instead of hanging when openssl exits non-zero.
mkdir -p "$work/failing-openssl-bin"
printf '#!/usr/bin/env bash\nexit 1\n' > "$work/failing-openssl-bin/openssl"
chmod +x "$work/failing-openssl-bin/openssl"
fresh
fail_rc=0
if command -v timeout >/dev/null 2>&1; then
  PATH="$work/bin:$work/failing-openssl-bin:$work/no-openssl-bin" timeout 5 "$BASH" "$work/octo/install.sh" < "$work/answers" > "$work/out.log" 2>&1 || fail_rc=$?
else
  PATH="$work/bin:$work/failing-openssl-bin:$work/no-openssl-bin" run || fail_rc=$?
fi
if [ "$fail_rc" = 124 ]; then
  fail "a failing openssl hung instead of aborting"
elif [ "$fail_rc" = 0 ]; then
  fail "a failing openssl should abort the installer instead of succeeding"
else
  pass "a failing openssl aborts cleanly instead of hanging"
fi

# random_password with openssl loops until 24 alphanumeric chars even when base64 contains many /+= chars.
mkdir -p "$work/short-openssl-bin"
cat > "$work/short-openssl-bin/openssl" <<'EOF'
#!/usr/bin/env bash
echo "////////////////////++++Ab12===="
EOF
chmod +x "$work/short-openssl-bin/openssl"
fresh
PATH="$work/bin:$work/short-openssl-bin:$work/no-openssl-bin" run \
  && pass "first install with symbol-heavy openssl output finishes" || { fail "symbol-heavy openssl failed:"; tail -n 20 "$work/out.log"; }
pw="$(value_of "$work/octo/.env" SLSKD_PASSWORD)"
[[ "$pw" =~ ^[A-Za-z0-9]{24}$ ]] \
  && pass "symbol-heavy openssl still produces exactly 24 alphanumeric chars" || fail "symbol-heavy openssl password: '$pw' (len ${#pw})"

# Storage mode (1-3) and Folder layout (1-4): numbered picks, normalized names, invalid re-prompt, and re-run defaults.
# Fresh install questions before Storage mode: Navidrome, Music dir, Last.fm, Soulseek user, Mornye, Heart source, AcoustID (7 lines).
BEFORE_STORAGE=("" "" "" "" "" "" "")
fresh
run_with "${BEFORE_STORAGE[@]}" "1" "1"
grep -qx 'STORAGE_MODE=Stream' "$work/octo/.env" && grep -qx 'FOLDER_STRUCTURE=Flat' "$work/octo/.env" \
  && pass "numbered pick 1/1 writes Stream and Flat" || fail "1/1: $(grep -E '^(STORAGE_MODE|FOLDER_STRUCTURE)=' "$work/octo/.env" | paste -sd ' ' -)"
fresh
run_with "${BEFORE_STORAGE[@]}" "2" "2"
grep -qx 'STORAGE_MODE=Permanent' "$work/octo/.env" && grep -qx 'FOLDER_STRUCTURE=ByArtist' "$work/octo/.env" \
  && pass "numbered pick 2/2 writes Permanent and ByArtist" || fail "2/2: $(grep -E '^(STORAGE_MODE|FOLDER_STRUCTURE)=' "$work/octo/.env" | paste -sd ' ' -)"
fresh
run_with "${BEFORE_STORAGE[@]}" "3" "3"
grep -qx 'STORAGE_MODE=Cache' "$work/octo/.env" && grep -qx 'FOLDER_STRUCTURE=Organized' "$work/octo/.env" \
  && pass "numbered pick 3/3 writes Cache and Organized" || fail "3/3: $(grep -E '^(STORAGE_MODE|FOLDER_STRUCTURE)=' "$work/octo/.env" | paste -sd ' ' -)"
fresh
run_with "${BEFORE_STORAGE[@]}" "permanent" "4"
grep -qx 'STORAGE_MODE=Permanent' "$work/octo/.env" && grep -qx 'FOLDER_STRUCTURE=Custom' "$work/octo/.env" \
  && pass "lowercase storage name and numbered 4 write Permanent and Custom" || fail "permanent/4: $(grep -E '^(STORAGE_MODE|FOLDER_STRUCTURE)=' "$work/octo/.env" | paste -sd ' ' -)"
fresh
run_with "${BEFORE_STORAGE[@]}" "CACHE" "by artist"
grep -qx 'STORAGE_MODE=Cache' "$work/octo/.env" && grep -qx 'FOLDER_STRUCTURE=ByArtist' "$work/octo/.env" \
  && pass "uppercase Cache and spaced 'by artist' write canonical PascalCase" || fail "CACHE/by artist: $(grep -E '^(STORAGE_MODE|FOLDER_STRUCTURE)=' "$work/octo/.env" | paste -sd ' ' -)"
fresh
run_with "${BEFORE_STORAGE[@]}" "  stream  " "by_artist"
grep -qx 'STORAGE_MODE=Stream' "$work/octo/.env" && grep -qx 'FOLDER_STRUCTURE=ByArtist' "$work/octo/.env" \
  && pass "trimmed storage name and underscore by_artist normalize cleanly" || fail "stream/by_artist: $(grep -E '^(STORAGE_MODE|FOLDER_STRUCTURE)=' "$work/octo/.env" | paste -sd ' ' -)"
fresh
run_with "${BEFORE_STORAGE[@]}" "0" "4" "bogus" "2" "0" "5" "invalid" "by-artist"
grep -q 'please answer 1, 2 or 3' "$work/out.log" && grep -q 'please answer 1, 2, 3 or 4' "$work/out.log" \
  && grep -qx 'STORAGE_MODE=Permanent' "$work/octo/.env" && grep -qx 'FOLDER_STRUCTURE=ByArtist' "$work/octo/.env" \
  && pass "invalid storage/layout answers re-prompt and accept canonicalized follow-ups" || fail "invalid re-prompt: $(grep -E '^(STORAGE_MODE|FOLDER_STRUCTURE)=' "$work/octo/.env" | paste -sd ' ' -)"
fresh
known_navidrome "STORAGE_MODE=cache" "FOLDER_STRUCTURE=by artist"
run
grep -qx 'STORAGE_MODE=Cache' "$work/octo/.env" && grep -qx 'FOLDER_STRUCTURE=ByArtist' "$work/octo/.env" \
  && pass "re-run normalizes existing lowercase/spaced storage and layout defaults" || fail "normalized rerun: $(grep -E '^(STORAGE_MODE|FOLDER_STRUCTURE)=' "$work/octo/.env" | paste -sd ' ' -)"
fresh
known_navidrome "STORAGE_MODE=bogus" "FOLDER_STRUCTURE=invalid"
run
grep -qx 'STORAGE_MODE=Stream' "$work/octo/.env" && grep -qx 'FOLDER_STRUCTURE=Flat' "$work/octo/.env" \
  && pass "re-run with invalid existing storage/layout falls back to Stream and Flat" || fail "invalid existing fallback: $(grep -E '^(STORAGE_MODE|FOLDER_STRUCTURE)=' "$work/octo/.env" | paste -sd ' ' -)"

# SIGPIPE safety under pipefail: long service detail, large Last.fm response, large octo.csproj, and multi-line compose images.
fresh
FAKE_SONIC_DOWN=1 FAKE_SONIC_DETAIL_LEN=131072 run \
  && pass "check_svc survives >64 KB service detail without SIGPIPE" || { fail "check_svc long detail failed:"; tail -n 20 "$work/out.log"; }
want100="$(printf '%*s' 100 '' | tr ' ' 'd')"
grep -q "$want100" "$work/out.log" && ! grep -q "${want100}d" "$work/out.log" \
  && pass "check_svc truncates long detail to 100 chars" || fail "check_svc did not truncate to 100 chars"

fresh
FAKE_LASTFM_PAD_LEN=131072 run_with "" "" "testkey" \
  && pass "probe_lastfm survives >64 KB response without SIGPIPE" || fail "probe_lastfm large response failed"
grep -q 'Last.fm API key works' "$work/out.log" \
  && pass "probe_lastfm still recognizes valid key on >64 KB response" || fail "probe_lastfm misclassified large response"

fresh
(
  cd "$work/octo" || exit 1
  mkdir -p octo yt-dlp-shim sonic
  printf '<InformationalVersion>2026.10.05</InformationalVersion>\n' > octo/octo.csproj
  printf '<InformationalVersion>2026.10.05-extra-padding-line-0123456789abcdef</InformationalVersion>\n%.0s' $(seq 1 2000) >> octo/octo.csproj
  echo one > yt-dlp-shim/app.py && echo one > sonic/main.rs
  git init -q . && git config core.autocrlf false && git add -A && git -c user.email=t@example.com -c user.name=t commit -qm release && git tag 2026.10.05
) || fail "could not make large csproj checkout"
echo two > "$work/octo/yt-dlp-shim/app.py"
run && pass "folder_release survives >64 KB of matches in octo.csproj without SIGPIPE" || fail "folder_release large csproj failed"
expect_images "folder_release reads the first version on large octo.csproj" "octo octo-sonic | yt-dlp-shim-source"

fresh
FAKE_EXTRA_IMAGE_LINES=2500 FAKE_MORNYE_TAGS="$MORNYE_103 octo-mornye:2026.10.28" run \
  && pass "remove_old_mornye survives >64 KB compose --images output without SIGPIPE" || fail "remove_old_mornye multi-line images failed"
[ "$(removed)" = "$MORNYE_103" ] \
  && pass "remove_old_mornye still keeps the first image line" || fail "remove_old_mornye multi-line removed: $(removed)"

echo
[ "$failures" = 0 ] && echo "All installer tests passed." || echo "$failures installer test(s) failed."
[ "$failures" = 0 ]
