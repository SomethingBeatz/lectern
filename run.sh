#!/usr/bin/env bash
# Run the Lectern web server locally at http://127.0.0.1:8000
set -euo pipefail
cd "$(dirname "$0")"
[ -x tools/pandoc ] || ./setup.sh
exec cargo run --release -p lectern-server
