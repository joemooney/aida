#!/usr/bin/env bash
# Install Debian packages for CI, retrying `apt-get update` + install as a unit.
# An update that warns "Failed to fetch" / "Some index files failed" (or exits
# non-zero) only triggers another update; it never fails the step by itself.
# The last attempt installs regardless; only a failed install fails the step.
# trace:BUG-2916 | ai:claude
# Usage: apt-install.sh [--cached-first] [--keep-downloads] [--no-install-recommends] PACKAGE...
#   --cached-first  first try `install --no-download` from the restored archives.
# Env (tests): APT_GET (default "sudo apt-get"), APT_INSTALL_BACKOFF (default "10 30").
set -uo pipefail
read -r -a apt_get <<< "${APT_GET:-sudo apt-get}"
read -r -a backoff <<< "${APT_INSTALL_BACKOFF:-10 30}"
apt_opts=(-o Acquire::Retries=1 -o Acquire::http::Timeout=15 -o Acquire::https::Timeout=15)
install_opts=(-y)
cached_first=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --cached-first) cached_first=1 ;;
    --keep-downloads) apt_opts+=(-o Binary::apt-get::APT::Keep-Downloaded-Packages=true) ;;
    --no-install-recommends) install_opts+=(--no-install-recommends) ;;
    -*) echo "::error::apt-install.sh: unknown option $1" >&2; exit 2 ;;
    *) break ;;
  esac
  shift
done
[ "$#" -gt 0 ] || { echo "::error::apt-install.sh: no packages given" >&2; exit 2; }
if [ "$cached_first" = 1 ] && "${apt_get[@]}" "${apt_opts[@]}" install --no-download "${install_opts[@]}" "$@"; then
  exit 0
fi
attempts=$(( ${#backoff[@]} + 1 ))
log=$(mktemp) || exit 1
trap 'rm -f "$log"' EXIT
for (( attempt = 1; attempt <= attempts; attempt++ )); do
  delay=${backoff[attempt - 1]:-0}
  "${apt_get[@]}" "${apt_opts[@]}" update 2>&1 | tee "$log"
  if [ "${PIPESTATUS[0]}" -ne 0 ] || grep -qE 'Failed to fetch|Some index files failed' "$log"; then
    if [ "$attempt" -lt "$attempts" ]; then
      echo "::warning::apt-get update was incomplete (attempt $attempt/$attempts); updating again in ${delay}s"
      sleep "$delay"
      continue
    fi
    echo "::warning::apt-get update still incomplete after $attempts attempts; installing anyway"
  fi
  "${apt_get[@]}" "${apt_opts[@]}" install "${install_opts[@]}" "$@" 2>&1 | tee "$log"
  [ "${PIPESTATUS[0]}" -eq 0 ] && exit 0
  if [ "$attempt" -lt "$attempts" ]; then
    echo "::warning::apt-get install failed (attempt $attempt/$attempts); retrying update and install in ${delay}s"
    sleep "$delay"
  fi
done
missing=$(sed -n 's/^E: Unable to locate package \(.*\)$/\1/p' "$log" | sort -u | paste -sd ' ' -)
echo "::error::apt-get install failed after $attempts attempts; could not install: ${missing:-$*}"
exit 1
