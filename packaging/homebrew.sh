#!/usr/bin/env bash
# Print the Homebrew formula that installs a release's nookctl.
# usage: homebrew.sh VERSION SHA256SUMS.binaries
set -euo pipefail

version=$1
sums=$2

# The URL and checksum of the build for a target, indented for the formula.
build() {
  local file=nookctl-$1.tar.gz sha
  sha=$(awk -v f="$file" '$2 == f {print $1}' "$sums")
  if [[ ! "$sha" =~ ^[0-9a-f]{64}$ ]]; then
    echo "$sums has no checksum for $file" >&2
    return 1
  fi
  printf '      url "https://github.com/kashalls/nook/releases/download/v%s/%s"\n' "$version" "$file"
  printf '      sha256 "%s"' "$sha"
}

mac_arm=$(build aarch64-apple-darwin)
mac_intel=$(build x86_64-apple-darwin)
linux_arm=$(build aarch64-unknown-linux-musl)
linux_intel=$(build x86_64-unknown-linux-musl)

cat <<EOF
# Written by Nook's release workflow, which replaces this file.
class Nookctl < Formula
  desc "Command-line client for Nook, an immutable NAS operating system"
  homepage "https://github.com/kashalls/nook"

  on_macos do
    on_arm do
$mac_arm
    end
    on_intel do
$mac_intel
    end
  end

  on_linux do
    on_arm do
$linux_arm
    end
    on_intel do
$linux_intel
    end
  end

  def install
    bin.install "nookctl"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/nookctl --version")
  end
end
EOF
