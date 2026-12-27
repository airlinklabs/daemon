#!/usr/bin/env sh
# Start the Airlink node daemon on Linux.
# Usage: ./scripts/start-linux.sh [dev] [airlinkd flags]
exec sh "$(dirname -- "$0")/start.sh" "$@"
