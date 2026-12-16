#!/usr/bin/env bash
# Dummy motor controller.
#   SIGUSR1 -> SAFE_STOP (command zero velocity, keep running)
#   SIGUSR2 -> RESUME
state=DRIVE
trap 'state=SAFE_STOP; echo "SAFE_STOP $(date +%s%3N) pid=$$"' USR1
trap 'state=DRIVE; echo "RESUME $(date +%s%3N) pid=$$"' USR2
while true; do
  echo "cmd_vel $state $(date +%s%3N)"
  sleep 0.1 & wait $!   # 'wait' lets the traps run immediately
done
