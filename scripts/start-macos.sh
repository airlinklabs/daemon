#!/usr/bin/env sh
# Start the Airlink node daemon on macOS.
# Usage: ./scripts/start-macos.sh [dev] [airlinkd flags]
exec sh "$(dirname -- "$0")/start.sh" "$@"
