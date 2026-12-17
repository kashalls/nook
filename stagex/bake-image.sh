#!/bin/bash
# Build the image in a workflow:  stagex/bake-image.sh [CACHE]
# CACHE is the repository with the packages' build caches; without it, nothing
# is cached. IMAGE_VERSION and the NOOK_* keys are docker-bake.hcl's variables.
#
# docker/bake-action can't do this: it hands the resolved definition to its
# clean-up step in one environment variable, and the image's is over the
# 128 KiB that Linux allows.
set -euo pipefail
cd "$(dirname "$0")/.."
args=(--no-cache)
if [[ -n ${1:-} ]]; then
    args=()
    for package in crun erofs-utils gpu-firmware linux nfs-utils rpcbind smartmontools systemd zfs; do
        args+=(--set "*.cache-from=type=registry,ref=$1:$package")
    done
fi
docker buildx bake --allow "fs.read=$RUNNER_TEMP" \
    -f stagex/docker-bake.hcl -f stagex/pins.hcl "${args[@]}" image
