#!/usr/bin/env bash
# One-time setup for running Lectern without Docker (macOS or Linux).
set -euo pipefail
cd "$(dirname "$0")"
PANDOC_VERSION=3.14

python3 -m venv .venv
.venv/bin/pip install -q --upgrade pip
.venv/bin/pip install -q -r requirements.txt

if command -v pandoc >/dev/null; then
  echo "Using pandoc from PATH: $(pandoc --version | head -1)"
elif [ ! -x tools/pandoc ]; then
  os=$(uname -s); arch=$(uname -m)
  case "$os-$arch" in
    Darwin-arm64)  asset="pandoc-$PANDOC_VERSION-arm64-macOS.zip" ;;
    Darwin-x86_64) asset="pandoc-$PANDOC_VERSION-x86_64-macOS.zip" ;;
    Linux-x86_64)  asset="pandoc-$PANDOC_VERSION-linux-amd64.tar.gz" ;;
    Linux-aarch64) asset="pandoc-$PANDOC_VERSION-linux-arm64.tar.gz" ;;
    *) echo "Please install pandoc yourself: https://pandoc.org/installing.html"; exit 1 ;;
  esac
  echo "Downloading pandoc $PANDOC_VERSION…"
  mkdir -p tools/dl
  curl -fsSL "https://github.com/jgm/pandoc/releases/download/$PANDOC_VERSION/$asset" -o "tools/dl/$asset"
  case "$asset" in *.zip) unzip -q -o "tools/dl/$asset" -d tools/dl ;; *) tar xzf "tools/dl/$asset" -C tools/dl ;; esac
  cp "$(find tools/dl -name pandoc -type f -perm -u+x | head -1)" tools/pandoc
  rm -rf tools/dl
fi
echo "Setup complete. Start the app with ./run.sh"
