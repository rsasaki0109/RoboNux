#!/usr/bin/env bash
# Hang the lidar driver while the motor is driving, under baseline.yaml and config.yaml,
# and report what the motor did. Usage: ./compare.sh [path/to/robonux] [runs]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
bin=${1:-$here/../../target/release/robonux}
runs=${2:-5}
ms() { date +%s%3N; }

run_once() {  # $1 = config file; prints: hang_ms safe_stop_ms resume_ms drive_after_hang_ms lidar_status
  local ws; ws=$(mktemp -d)
  cp "$here"/{lidar.sh,localization.sh,motor.sh,"$1"} "$ws"/
  (cd "$ws" && "$bin" start -d "$1" >/dev/null)   # tasks run in the current directory
  sleep 1
  touch "$ws/hang"
  sleep 0.45
  local status; status=$("$bin" --cwd "$ws" task list | awk -F'\t' '$1=="lidar"{print $2}')
  sleep 2.05
  "$bin" --cwd "$ws" stop >/dev/null
  local hang stop resume drive
  hang=$(awk '/^HANG/{print $2; exit}' "$ws/.robonux/logs/lidar.log")
  stop=$(awk '/^SAFE_STOP/{print $2; exit}' "$ws/.robonux/logs/motor.log")
  resume=$(awk '/^RESUME/{print $2; exit}' "$ws/.robonux/logs/motor.log")
  # how long the motor kept commanding DRIVE after the lidar went silent
  drive=$(awk -v h="$hang" '$1=="cmd_vel" && $2=="DRIVE" && $3>h && (s=="" ) {last=$3} /^SAFE_STOP/{s=1} END{print (last? last-h : 0)}' "$ws/.robonux/logs/motor.log")
  echo "${hang:-?} ${stop:--} ${resume:--} ${drive} ${status}"
  rm -rf "$ws"
}

for cfg in baseline.yaml config.yaml; do
  echo "== $cfg"
  for i in $(seq 1 "$runs"); do
    read -r hang stop resume drive status < <(run_once "$cfg")
    if [ "$stop" = "-" ]; then
      echo "run $i: lidar status after hang=$status  motor: never stopped (drove ${drive}ms blind until the test ended)"
    else
      echo "run $i: lidar status after hang=$status  motor SAFE_STOP after $((stop - hang))ms, RESUME after $((resume - hang))ms"
    fi
  done
done
