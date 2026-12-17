#!/bin/sh
# Install nookctl on Linux or macOS:
#   curl -fsSL https://raw.githubusercontent.com/kashalls/nook/main/docs/install.sh | sh
# Environment:
#   NOOK_VERSION      a version such as 0.3.0 (default: the latest release, or
#                     the latest pre-release while there is no release)
#   NOOK_INSTALL_DIR  where to put it (default: ~/.local/bin)
set -eu

repo=https://github.com/kashalls/nook
dir=${NOOK_INSTALL_DIR:-$HOME/.local/bin}

fail() { echo "nookctl wasn't installed: $1" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }
get() { curl -fsSL --proto '=https' --retry 3 -o "$2" "$1"; }

# Everything is in a function, so that a download of this script that breaks off
# runs nothing.
main() {
  has curl || fail "it needs curl"
  case $(uname -s) in
    Linux) os=unknown-linux-musl ;;
    Darwin) os=apple-darwin ;;
    *) fail "there is no build for $(uname -s). See $repo/releases" ;;
  esac
  case $(uname -m) in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) fail "there is no build for $(uname -m)" ;;
  esac
  # A shell under Rosetta says it is x86_64.
  if [ "$os" = apple-darwin ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ]; then
    arch=aarch64
  fi
  name=nookctl-$arch-$os
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT

  version=${NOOK_VERSION:-}
  version=${version#v}
  if [ -z "$version" ]; then
    version=$(newest) || fail "couldn't find the latest version. Set NOOK_VERSION"
  fi
  from=$repo/releases/download/v$version
  echo "Downloading nookctl $version for $arch-$os"
  get "$from/$name.tar.gz" "$tmp/$name.tar.gz" || fail "couldn't download $from/$name.tar.gz"
  get "$from/SHA256SUMS.binaries" "$tmp/SHA256SUMS.binaries" || fail "couldn't download its checksums"
  check

  tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
  "$tmp/$name/nookctl" --version >/dev/null || fail "it doesn't run on this machine"
  mkdir -p "$dir"
  # Renamed into place, because a running nookctl can't be written to.
  cp "$tmp/$name/nookctl" "$dir/.nookctl.new"
  chmod 755 "$dir/.nookctl.new"
  mv -f "$dir/.nookctl.new" "$dir/nookctl"
  echo "Installed $("$dir/nookctl" --version) as $dir/nookctl"
  case :$PATH: in
    *":$dir:"*) ;;
    *)
      echo
      echo "$dir isn't on your PATH. Add this to your shell's profile:"
      echo "  export PATH=\"$dir:\$PATH\""
      ;;
  esac
}

# The latest release, or if that has no nookctl the latest pre-release.
newest() {
  tag=$(curl -fsSL --proto '=https' --retry 3 -o /dev/null -w '%{url_effective}' "$repo/releases/latest") || return 1
  tag=${tag##*/v}
  if ! curl -fsSL --proto '=https' -o /dev/null -r 0-0 "$repo/releases/download/v$tag/$name.tar.gz" 2>/dev/null; then
    # The feed, newest first, because the API answers only 60 times an hour.
    tag=$(curl -fsSL --proto '=https' --retry 3 "$repo/releases.atom" |
      sed -n 's|.*href="[^"]*/releases/tag/v\([^"]*\)".*|\1|p' | sed -n 1p)
  fi
  [ -n "$tag" ] && echo "$tag"
}

check() {
  if has cosign; then
    get "$from/SHA256SUMS.binaries.sigstore.json" "$tmp/bundle.json" || fail "couldn't download its signature"
    cosign verify-blob --bundle "$tmp/bundle.json" \
      --certificate-identity "$repo/.github/workflows/build.yaml@refs/tags/v$version" \
      --certificate-oidc-issuer https://token.actions.githubusercontent.com \
      "$tmp/SHA256SUMS.binaries" >"$tmp/cosign" 2>&1 || { cat "$tmp/cosign" >&2; fail "the signature is wrong"; }
    echo "The signature is right"
  fi
  want=$(awk -v f="$name.tar.gz" '$2 == f {print $1}' "$tmp/SHA256SUMS.binaries")
  if has sha256sum; then
    got=$(sha256sum "$tmp/$name.tar.gz")
  else
    got=$(shasum -a 256 "$tmp/$name.tar.gz")
  fi
  if [ -z "$want" ] || [ "$want" != "${got%% *}" ]; then
    fail "the checksum is wrong"
  fi
}

main
