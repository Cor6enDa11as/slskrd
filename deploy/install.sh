#!/usr/bin/env bash
# Install slskrd as a systemd service: binary, unit, config and env templates.
#
# Usage: sudo ./deploy/install.sh [--binary /path/to/slskrd]
#
# Copies the binary to /usr/local/bin/slskrd, installs the unit from
# deploy/slskrd.service, creates /etc/slskrd/{slskrd.toml,env} and
# /var/lib/slskrd when missing, and enables the service. It starts the
# service only when the config no longer contains placeholder values.
set -euo pipefail

BIN_DEST=/usr/local/bin/slskrd
ETC_DIR=/etc/slskrd
STATE_DIR=/var/lib/slskrd
REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BINARY=""

while [ $# -gt 0 ]; do
  case "$1" in
    --binary) BINARY="${2:?--binary needs a path}"; shift 2 ;;
    -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 1 ;;
  esac
done

if [ "$(id -u)" -ne 0 ]; then
  echo "run as root: sudo $0" >&2
  exit 1
fi

if [ -z "$BINARY" ]; then
  for cand in "$REPO_DIR/target/release/slskrd" "$REPO_DIR/slskrd"; do
    if [ -x "$cand" ]; then BINARY="$cand"; break; fi
  done
fi
if [ -z "$BINARY" ] || [ ! -x "$BINARY" ]; then
  echo "slskrd binary not found — run 'cargo build --release' or pass --binary /path/to/slskrd" >&2
  exit 1
fi

# Атомарная замена: писать поверх работающего бинарника нельзя — ETXTBSY
# валит апгрейд на середине (а на некоторых ФС повреждает образ процесса).
TMP_DEST="$(dirname "$BIN_DEST")/.slskrd.new.$$"
install -m 0755 "$BINARY" "$TMP_DEST"
mv -f "$TMP_DEST" "$BIN_DEST"
install -d -m 0755 "$ETC_DIR" "$STATE_DIR"

if [ ! -f "$ETC_DIR/slskrd.toml" ]; then
  install -m 0644 "$REPO_DIR/examples/slskrd.toml" "$ETC_DIR/slskrd.toml"
  echo "created $ETC_DIR/slskrd.toml — set username, download_dir and share_dirs"
fi
if [ ! -f "$ETC_DIR/env" ]; then
  install -m 0600 "$REPO_DIR/examples/slskrd.env" "$ETC_DIR/env"
  echo "created $ETC_DIR/env — set SLSKRD_PASSWORD (and SLSKRD_API_TOKEN if needed)"
fi

install -m 0644 "$REPO_DIR/deploy/slskrd.service" /etc/systemd/system/slskrd.service
systemctl daemon-reload
systemctl enable slskrd.service

if grep -q 'your-soulseek-login' "$ETC_DIR/slskrd.toml" || grep -q 'replace-me' "$ETC_DIR/env"; then
  echo
  echo "Configuration still contains placeholder values, so the service was not started."
  echo "Edit $ETC_DIR/slskrd.toml and $ETC_DIR/env, then run: systemctl start slskrd"
else
  systemctl restart slskrd.service
  systemctl --no-pager --lines=0 --full status slskrd.service || true
fi
