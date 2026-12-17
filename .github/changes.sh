#!/bin/bash
# Print which jobs of ci.yaml have something to check in what changed since
# BASE, as a JSON list. Without BASE, or if a file isn't known here: all of them.
# Usage: changes.sh [BASE]
set -euo pipefail

all=(lint msrv test build zfs pack workloads systemd alert-rules workflows dependencies)
jobs=()
list() { jq -cn '$ARGS.positional|unique' --args "$@"; }

if [ -z "${1:-}" ]; then
  echo "nothing to compare with" >&2
  list "${all[@]}"
  exit
fi
files=$(git diff --name-only --no-renames "$1" HEAD)
echo "$files" >&2

changed() { grep -qE "^($1)" <<<"$files"; }

# image/, stagex/ and packaging/ have workflows of their own.
known='crates/|Cargo\.(toml|lock)$|dist/|tests/|stagex/|image/|packaging/|docs/|README\.md$|renovate\.json$|\.gitignore$|\.github/'
if grep -vE "^($known)" <<<"$files" | grep . >&2 || changed '\.github/(actions/|changes\.sh$|workflows/ci\.yaml$)'; then
  list "${all[@]}"
  exit
fi

# The changed crates, and those that use them.
if changed 'Cargo\.(toml|lock)$'; then
  crates=$(ls crates)
else
  crates=$(sed -nE 's|^crates/([^/]+)/.*|\1|p' <<<"$files" | sort -u)
  if [ -n "$crates" ]; then
    crates=$(cargo metadata --no-deps --format-version 1 | jq -r --arg changed "$crates" '
      [.packages[] | { name, uses: [.dependencies[] | select(.path) | .name] }] as $all
      | def widen: . as $have | [$all[] | select(.name as $n | any($have[]; . == $n) or any(.uses[]; . as $u | any($have[]; . == $u))) | .name];
      $changed | split("\n") | until(. as $x | (widen | length) <= ($x | length); widen) | .[]')
  fi
fi
# uses CRATE...: whether any of them is affected.
uses() {
  local c found=1
  for c in "$@"; do
    [ -d "crates/$c" ] || { echo "there is no crate $c" >&2; exit 1; }
    if grep -qx "$c" <<<"$crates"; then found=0; fi
  done
  return $found
}

if [ -n "$crates" ]; then jobs+=(lint msrv test build); fi
if changed 'stagex/nook\.Containerfile$|\.github/workflows/build\.yaml$'; then jobs+=(build); fi
if uses nookd; then jobs+=(zfs); fi
if uses nook-oci; then jobs+=(pack); fi
if uses nook-workload || changed 'dist/systemd/|tests/(install-workloads|sign-images|workloads)\.sh$'; then jobs+=(workloads); fi
if uses nookd nook-helper nookctl nook-workload nook-target nook-csi || changed 'dist/systemd/|tests/(install-host|iscsi|nvme)\.sh$'; then jobs+=(systemd); fi
if changed 'dist/prometheus/'; then jobs+=(alert-rules); fi
if changed '\.github/'; then jobs+=(workflows); fi
if changed '\.github/|Cargo\.lock$'; then jobs+=(dependencies); fi
list ${jobs[@]+"${jobs[@]}"}
