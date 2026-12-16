#!/usr/bin/env bash
# Dummy localizer: prints a pose every 100ms.
while true; do echo "pose $(date +%s%3N)"; sleep 0.1; done
