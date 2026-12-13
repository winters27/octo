#!/usr/bin/env bash
# Adds swap before the octo crate is compiled, on the disk with the most room, next to the swap
# the runner came with, and keeps swapped memory compressed in RAM first: a build that swaps much
# to the disk alone can stall the whole runner. Building the unit tests needs this; for the other
# builds it is a margin. A runner that cannot have it gets a warning and the job goes on.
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

zswap=/sys/module/zswap/parameters
set_zswap() {
  echo "$2" | sudo tee "$zswap/$1" > /dev/null 2>&1
}
sudo modprobe -a zstd lz4 2> /dev/null || true
set_zswap zpool zsmalloc || true
set_zswap compressor zstd || set_zswap compressor lz4 || true
set_zswap max_pool_percent 45 || true
if set_zswap enabled Y && [ "$(cat "$zswap/enabled")" = Y ]; then
  echo "Swapped memory is compressed in RAM first ($(cat "$zswap/compressor"), $(cat "$zswap/zpool" 2> /dev/null || echo zsmalloc), up to $(cat "$zswap/max_pool_percent") percent)."
else
  echo "::warning::Swapped memory could not be compressed; it goes straight to the disk."
fi

free -h || true
exit 0
