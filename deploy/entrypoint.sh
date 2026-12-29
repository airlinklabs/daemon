#!/bin/sh
set -eu
if [ ! -f /etc/airlink/daemon.toml ]; then
  if [ -z "${AIRLINK_TOKEN:-}" ]; then
    echo "This node is not connected yet. Set AIRLINK_TOKEN. Get one with: docker compose exec panel airlink-panel node add NAME --address IP" >&2
    sleep 30
    exit 1
  fi
  /opt/airlink/airlinkd enroll --panel "$AIRLINK_PANEL" --token "$AIRLINK_TOKEN" --data /var/lib/airlink
fi
exec /opt/airlink/airlinkd run
