#!/bin/sh
# Downloads release binaries without a build toolchain. REPOMON_INSTALL_DIR overrides ~/.local/bin;
# REPOMON_VERSION selects a tag instead of latest. The archive is verified against the SHA-256 the
# release publishes beside it; set REPOMON_ALLOW_UNVERIFIED=1 to opt out (for legacy pre-0.11.0
# releases or systems without sha256sum/shasum). REPOMON_REQUIRE_CHECKSUM=1 always enforces
# verification even if REPOMON_ALLOW_UNVERIFIED=1 is set.
set -eu

REPO="AliHamzaAzam/repomon"
DEST="${REPOMON_INSTALL_DIR:-$HOME/.local/bin}"

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Darwin)
    case "$arch" in
      arm64 | aarch64) target="aarch64-apple-darwin" ;;
      x86_64) target="x86_64-apple-darwin" ;;
      *) echo "unsupported macOS architecture: $arch" >&2; exit 1 ;;
    esac ;;
  Linux)
    case "$arch" in
      x86_64) target="x86_64-unknown-linux-gnu" ;;
      arm64 | aarch64) target="aarch64-unknown-linux-gnu" ;;
      *) echo "no prebuilt binary for Linux $arch. Install from source:" >&2
         echo "  cargo install --git https://github.com/$REPO repomon-tui repomon-daemon" >&2
         exit 1 ;;
    esac ;;
  *)
    echo "unsupported OS: $os. See the README for the from-source install." >&2
    exit 1 ;;
esac

if [ "${REPOMON_VERSION:-latest}" = "latest" ]; then
  tag="$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" \
    | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -1)"
else
  tag="$REPOMON_VERSION"
fi
[ -n "${tag:-}" ] || { echo "could not determine release tag" >&2; exit 1; }
ver="${tag#v}"

url="https://github.com/$REPO/releases/download/$tag/repomon-$ver-$target.tar.gz"
echo "Downloading repomon $ver ($target)…"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
curl -fSL --proto '=https' --tlsv1.2 "$url" -o "$tmp/repomon.tar.gz"

# The checksum comes from the same place as the archive, so it catches a truncated or corrupted
# download and a tampered mirror, not a compromised release.
sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1" | awk '{print $1}'
  else return 1
  fi
}
if curl -fsSL --proto '=https' --tlsv1.2 "$url.sha256" -o "$tmp/repomon.tar.gz.sha256" 2>/dev/null; then
  want="$(awk 'NR==1 {print tolower($1)}' "$tmp/repomon.tar.gz.sha256")"
  case "$want" in
    "" | *[!0-9a-f]*) echo "the published checksum for $url is not a SHA-256" >&2; exit 1 ;;
  esac
  [ "${#want}" -eq 64 ] || { echo "the published checksum for $url is not a SHA-256" >&2; exit 1; }
  if got="$(sha256_of "$tmp/repomon.tar.gz")"; then
    if [ "$got" != "$want" ]; then
      echo "checksum mismatch for $url" >&2
      echo "  expected $want" >&2
      echo "  got      $got" >&2
      echo "The download is corrupt or was altered. Nothing was installed." >&2
      exit 1
    fi
    echo "Checksum verified."
  elif [ "${REPOMON_ALLOW_UNVERIFIED:-0}" = "1" ] && [ "${REPOMON_REQUIRE_CHECKSUM:-0}" != "1" ]; then
    echo "Warning: neither sha256sum nor shasum is installed; skipping checksum verification because REPOMON_ALLOW_UNVERIFIED=1 is set." >&2
  else
    echo "Error: neither sha256sum nor shasum is installed, so the download cannot be verified." >&2
    if [ "${REPOMON_REQUIRE_CHECKSUM:-0}" = "1" ]; then
      echo "REPOMON_REQUIRE_CHECKSUM=1 is set; install sha256sum or shasum and retry. Nothing was installed." >&2
    else
      echo "Install sha256sum or shasum and retry, or re-run with REPOMON_ALLOW_UNVERIFIED=1 to opt out. Nothing was installed." >&2
    fi
    exit 1
  fi
elif [ "${REPOMON_ALLOW_UNVERIFIED:-0}" = "1" ] && [ "${REPOMON_REQUIRE_CHECKSUM:-0}" != "1" ]; then
  echo "Warning: could not download checksum for $tag; skipping verification because REPOMON_ALLOW_UNVERIFIED=1 is set." >&2
else
  echo "Error: could not download the SHA-256 checksum for $tag ($url.sha256)." >&2
  if [ "${REPOMON_REQUIRE_CHECKSUM:-0}" = "1" ]; then
    echo "REPOMON_REQUIRE_CHECKSUM=1 is set. Nothing was installed." >&2
  else
    echo "Refusing to install an unverified archive. For legacy pre-0.11.0 releases without published checksums, re-run with REPOMON_ALLOW_UNVERIFIED=1. Nothing was installed." >&2
  fi
  exit 1
fi

tar -xzf "$tmp/repomon.tar.gz" -C "$tmp"

mkdir -p "$DEST"
install -m 0755 "$tmp/repomon" "$tmp/repomond" "$DEST/"
echo "Installed repomon and repomond to $DEST"

case ":$PATH:" in
  *":$DEST:"*) ;;
  *) echo "Note: $DEST is not on your PATH. Add this to your shell rc:"; echo "    export PATH=\"$DEST:\$PATH\"" ;;
esac

install_hint() { # $1 = package; prints the install command for this OS
  case "$os" in
    Darwin) echo "  brew install $1" ;;
    Linux)
      if command -v apt    >/dev/null 2>&1; then echo "  sudo apt install $1"
      elif command -v dnf  >/dev/null 2>&1; then echo "  sudo dnf install $1"
      elif command -v pacman >/dev/null 2>&1; then echo "  sudo pacman -S $1"
      elif command -v zypper >/dev/null 2>&1; then echo "  sudo zypper install $1"
      else echo "  install '$1' with your package manager"; fi ;;
    *) echo "  install '$1' with your package manager" ;;
  esac
}
for dep in tmux git; do
  if ! command -v "$dep" >/dev/null 2>&1; then
    echo "Warning: '$dep' is not installed. repomon needs it. Install it:"
    install_hint "$dep"
  fi
done

echo
echo "Enable cd-on-exit by adding to your ~/.zshrc (or ~/.bashrc):"
echo "    eval \"\$(repomon shell-init zsh)\""
echo "Run 'repomon' to get started."
