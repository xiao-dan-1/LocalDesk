#!/usr/bin/env bash

# Workspace totals exclude nested --exact subprocesses. The native hardware
# gate is itself filtered, so its "filtered out" column is expected to be nonzero.
assert_tests_ran() {
  local scope=$1
  awk -v scope="$scope" '
    BEGIN {
      split("localdesk-app architecture display_watchdog viewer_control localdesk-capture-linux localdesk-capture-windows localdesk-cli observe localdesk-control localdesk-core localdesk-desktop localdesk-ffi ffi_lifecycle localdesk-media localdesk-proto localdesk-session localdesk-transport loopback localdesk-web gateway tls_lan web_js", bins)
      for (i in bins) required[bins[i]] = 1
    }
    $1 == "Doc-tests" { suite = ""; next }
    $1 == "Running" {
      suite = $2
      if (suite == "unittests") {
        suite = $0
        sub(/^.*\//, "", suite)
        sub(/-[[:xdigit:]]+\)$/, "", suite)
        gsub(/_/, "-", suite)
        if (suite == "localdesk") suite = "localdesk-app"
        if (suite == "localdesk-ctl") suite = "localdesk-cli"
        if (suite == "localdesk-web" && $3 == "src/main.rs") suite = ""
      } else {
        sub(/^tests\//, "", suite)
        sub(/\.rs$/, "", suite)
      }
      next
    }
    /^test result: ok\. [0-9]+ passed; 0 failed;/ {
      if (scope == "workspace") {
        if (/; [1-9][0-9]* filtered out;/ || !(suite in required)) next
        counts[suite] = $4
        suite = ""
      } else passed += $4
    }
    END {
      if (scope == "workspace") {
        for (name in required) {
          if (!counts[name]) {
            printf "ERROR: %s passed=0 (missing or empty suite)\n", name > "/dev/stderr"
            bad = 1
          }
          passed += counts[name]
        }
      }
      minimum = scope == "workspace" ? 860 : 1
      if (bad || passed < minimum) {
        printf "ERROR: %s passed=%d (required >= %d)\n", scope, passed, minimum > "/dev/stderr"
        exit 1
      }
      printf "PASS: %s passed=%d\n", scope, passed
    }
  '
}

run_checked_tests() {
  local scope=$1
  shift
  cargo test "$@" 2>&1 | tee "$work/$scope.log" || return $?
  assert_tests_ran "$scope" < "$work/$scope.log"
}

# Read a single logical CPU's package counter, never sum sibling copies.
package_throttle_count() {
  local value
  if read -r value 2>/dev/null < /sys/devices/system/cpu/cpu0/thermal_throttle/package_throttle_count &&
      [[ $value =~ ^[0-9]+$ ]]; then
    echo "$value"
  else
    echo n/a
  fi
}

package_temperature() {
  local file label value
  for file in /sys/class/hwmon/hwmon*/temp*_label; do
    read -r label 2>/dev/null < "$file" || continue
    case "$label" in
      'Package id 0'|Tctl|Tdie) ;;
      *) continue ;;
    esac
    read -r value 2>/dev/null < "${file%_label}_input" || continue
    [[ $value =~ ^[0-9]+$ ]] || continue
    printf '%d.%03dC\n' "$((value / 1000))" "$((value % 1000))"
    return
  done
  echo n/a
}

print_cpu_snapshot() {
  local phase=$1 count=$2 before=${3:-} delta=n/a load
  read -r load _ 2>/dev/null < /proc/loadavg || load=n/a
  if [[ $phase == after && $count =~ ^[0-9]+$ && $before =~ ^[0-9]+$ ]] && (( count >= before )); then
    delta=$((count - before))
  fi
  printf '[cpu %s] package_temp=%s package_throttle_count=%s load1=%s' \
    "$phase" "$(package_temperature)" "$count" "$load"
  if [[ $phase == after ]]; then printf ' package_throttle_count_delta=%s' "$delta"; fi
  printf '\n'
}

verify_hw() {
  local before rc=0
  echo "verify ${1}x${2} --require-hw"
  before=$(package_throttle_count)
  print_cpu_snapshot before "$before"
  XDG_CONFIG_HOME="$work/config" "$CARGO_TARGET_DIR/release/localdesk" \
    --log-dir "$work/verify-$2" verify --width "$1" --height "$2" --require-hw || rc=$?
  print_cpu_snapshot after "$(package_throttle_count)" "$before"
  return "$rc"
}
