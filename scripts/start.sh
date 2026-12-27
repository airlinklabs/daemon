#!/usr/bin/env sh
# Fast start for the Airlink node daemon on Linux and macOS.
#
#   ./scripts/start.sh            build if needed, then run `airlinkd serve`
#   ./scripts/start.sh dev        rebuild and restart on source changes
#   ./scripts/start.sh --port N   extra flags go to `airlinkd serve`
#
# The script creates .env with a random key on the first run.

set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT_DIR=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
cd "$ROOT_DIR"

MODE="serve"
if [ "${1:-}" = "dev" ]; then
  MODE="dev"
  shift
fi

case "${1:-}" in
  -h|--help|help)
    echo "Usage: $0 [dev] [airlinkd flags]"
    echo ""
    echo "  (no args)   Build when no binary exists, then start the daemon."
    echo "  dev         Build, then rebuild and restart on source changes."
    echo "  --port N    Serve flags (--port, --data-dir, --debug, --compat, --skip-docker)."
    echo ""
    echo "The daemon reads its settings from .env in the daemon-v2 folder."
    exit 0
    ;;
esac

OS_NAME=$(uname -s)
case "$OS_NAME" in
  Linux*) PLATFORM="Linux" ;;
  Darwin*) PLATFORM="macOS" ;;
  *)
    echo "Unsupported system: $OS_NAME." >&2
    echo "On Windows, double-click scripts\\start-windows.bat." >&2
    exit 1
    ;;
esac

if [ ! -f ".env" ]; then
  if [ ! -f "example.env" ]; then
    echo "example.env is missing in $ROOT_DIR" >&2
    exit 1
  fi
  KEY=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
  sed "s/^key=.*/key=$KEY/" example.env > .env
  echo "Created .env with a new random key."
fi

need_cargo() {
  if ! command -v cargo >/dev/null 2>&1; then
    echo "$1" >&2
    echo "Install Rust with: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh" >&2
    echo "Then open a new terminal and run this script again." >&2
    exit 1
  fi
}

if [ "$MODE" = "dev" ]; then
  need_cargo "cargo is needed to build the daemon in dev mode."
  echo "Building Airlinkd (debug)..."
  cargo build
  echo "Starting Airlinkd dev watch on $PLATFORM. Press Ctrl+C to stop."
  exec "./target/debug/airlinkd" dev watch
fi

BIN=""
for candidate in "target/release/airlinkd" "target/debug/airlinkd" "./airlinkd"; do
  if [ -x "$candidate" ]; then
    BIN="$candidate"
    break
  fi
done

if [ -z "$BIN" ]; then
  need_cargo "No airlinkd binary was found in $ROOT_DIR."
  echo "Building Airlinkd (debug)..."
  cargo build
  BIN="target/debug/airlinkd"
fi

for dir in volumes backups storage logs; do
  [ -d "$dir" ] || mkdir -p "$dir"
done

echo "Starting Airlinkd on $PLATFORM with $BIN. Press Ctrl+C to stop."
exec "$BIN" serve "$@"
