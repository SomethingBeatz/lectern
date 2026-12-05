#!/usr/bin/env bash
# Start Lectern locally at http://127.0.0.1:8000
set -euo pipefail
cd "$(dirname "$0")"
[ -d .venv ] || ./setup.sh
echo "Lectern is running at http://127.0.0.1:${PORT:-8000}  (Ctrl+C to stop)"
exec .venv/bin/uvicorn app.server:app --host 127.0.0.1 --port "${PORT:-8000}"
