#!/bin/bash
# Print the image version for a release version (a tag without its v).
#
# systemd's version order, which sysupdate and systemd-boot use, puts
# 0.3.0-rc.1 above 0.3.0: only a ~ segment sorts lower, and GitHub renames ~ in
# release files. A word segment sorts below a number, so a pre-release of X.Y.0
# becomes X.Y.<label>.N, between X.(Y-1).* and X.Y.0. A pre-release of a patch
# version has no such spelling, so it is refused.
set -euo pipefail

v=${1:?usage: image-version.sh VERSION}
if [[ $v =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "$v"
elif [[ $v =~ ^([0-9]+\.[0-9]+)\.0-(alpha|beta|rc)\.([0-9]+)$ ]]; then
    echo "${BASH_REMATCH[1]}.${BASH_REMATCH[2]}.${BASH_REMATCH[3]}"
else
    echo "$v: a release is X.Y.Z, and a pre-release X.Y.0-alpha.N, -beta.N or -rc.N" >&2
    exit 1
fi
