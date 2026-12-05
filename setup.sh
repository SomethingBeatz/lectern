#!/usr/bin/env bash
# Development setup (macOS or Linux): downloads pandoc into tools/ and, for the
# desktop app, into desktop/binaries/ with the name Tauri expects.
set -euo pipefail
cd "$(dirname "$0")"
PANDOC_VERSION=3.14

command -v cargo >/dev/null || { echo "Install Rust first: https://rustup.rs"; exit 1; }

if [ ! -x tools/pandoc ]; then
  os=$(uname -s); arch=$(uname -m)
  case "$os-$arch" in
    Darwin-arm64)  asset="pandoc-$PANDOC_VERSION-arm64-macOS.zip" ;;
    Darwin-x86_64) asset="pandoc-$PANDOC_VERSION-x86_64-macOS.zip" ;;
    Linux-x86_64)  asset="pandoc-$PANDOC_VERSION-linux-amd64.tar.gz" ;;
    Linux-aarch64) asset="pandoc-$PANDOC_VERSION-linux-arm64.tar.gz" ;;
    *) echo "Unsupported platform: install pandoc yourself (https://pandoc.org/installing.html)"; exit 1 ;;
  esac
  echo "Downloading pandoc $PANDOC_VERSION…"
  mkdir -p tools/dl
  curl -fsSL "https://github.com/jgm/pandoc/releases/download/$PANDOC_VERSION/$asset" -o "tools/dl/$asset"
  case "$asset" in *.zip) unzip -q -o "tools/dl/$asset" -d tools/dl ;; *) tar xzf "tools/dl/$asset" -C tools/dl ;; esac
  cp "$(find tools/dl -name pandoc -type f -perm -u+x | head -1)" tools/pandoc
  rm -rf tools/dl
fi

triple=$(rustc -vV | sed -n 's/host: //p')
mkdir -p desktop/binaries
cp tools/pandoc "desktop/binaries/pandoc-$triple"
echo "Setup complete. Run the server with ./run.sh, or the desktop app with: cd desktop && cargo tauri dev"
