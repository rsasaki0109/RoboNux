#!/usr/bin/env bash
# Dummy lidar driver: one "scan" line every 50ms.
# When the file ./hang appears it hangs: the process stays alive but prints nothing
# (like a driver stuck on a dead USB link). A restarted instance runs normally again.
while true; do
  if [ -e hang ]; then
    rm -f hang
    echo "HANG $(date +%s%3N)"
    exec sleep 3600
  fi
  echo "scan $(date +%s%3N)"
  sleep 0.05
done
