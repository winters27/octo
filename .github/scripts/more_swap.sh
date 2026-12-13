#!/usr/bin/env bash
# Adds swap before the octo crate is compiled, on the disk with the most room, next to the swap
# the runner came with. The builds fit in the runner's memory; this is their margin, so a runner
# with no room for it gets a warning and the job goes on.
set -uo pipefail

want_gb=12
build_needs_gb=12

room_on() {
  local dir="$1" free
  free="$(df --output=avail --block-size=G "$dir" 2>/dev/null | tail -n 1 | tr -dc '0-9')"
  free="${free:-0}"
  if [ "$(stat -c %d "$dir" 2>/dev/null)" = "$(stat -c %d .)" ]; then
    echo $((free - build_needs_gb))
  else
    echo $((free - 1))
  fi
}

dir=/
size_gb="$(room_on /)"
if [ -d /mnt ] && [ "$(room_on /mnt)" -gt "$size_gb" ]; then
  dir=/mnt
  size_gb="$(room_on /mnt)"
fi
if [ "$size_gb" -gt "$want_gb" ]; then
  size_gb="$want_gb"
fi

file="${dir%/}/octo-swapfile"
if [ "$size_gb" -lt 1 ]; then
  echo "::warning::No disk has room for more swap; the build goes on without it."
elif sudo fallocate -l "${size_gb}G" "$file" && sudo chmod 600 "$file" \
  && sudo mkswap "$file" > /dev/null && sudo swapon "$file"; then
  echo "Added ${size_gb} GB of swap at $file."
else
  sudo rm -f "$file"
  echo "::warning::More swap could not be added at $file; the build goes on without it."
fi
free -h || true
exit 0
