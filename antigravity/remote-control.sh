#!/usr/bin/env bash
# Manage Antigravity's built-in Remote Control daemon for the headless `vivy-agy`
# user inside the Ubuntu VM so you can inspect Vivy's delegated conversations,
# browse /var/lib/vivy-agy/workspace, and run tasks from https://antigravity.google.com.
#
# Usage:
#   sudo bash antigravity/remote-control.sh start [--name vivy-agy]
#   sudo bash antigravity/remote-control.sh status
#   sudo bash antigravity/remote-control.sh stop
#   sudo bash antigravity/remote-control.sh session   # one-off interactive session (stops on exit)
set -euo pipefail

usage() {
  echo "Usage: sudo bash antigravity/remote-control.sh [start [--name <name>] | status | stop | session | -h | --help]"
}

for arg in "$@"; do
  case "$arg" in
    -h|--help)
      usage
      exit 0
      ;;
  esac
done

if [[ $EUID -ne 0 ]]; then
  echo "Run as root: sudo bash antigravity/remote-control.sh [start|status|stop|session]" >&2
  exit 1
fi

ACTION="start"
if [[ $# -gt 0 && "$1" != -* ]]; then
  ACTION="$1"
  shift
fi

INSTANCE_NAME="vivy-agy"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --name)
      INSTANCE_NAME="${2:?--name requires a value}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

AGY_USER="vivy-agy"
AGY_HOME="/home/${AGY_USER}"
AGY_BIN="${AGY_HOME}/.local/bin/agy"
AGY_WORKSPACE="/var/lib/vivy-agy/workspace"
AGY_PATH="/var/lib/vivy-agy/venv/bin:${AGY_HOME}/.local/bin:/usr/local/bin:/usr/bin:/bin"

if ! id "$AGY_USER" >/dev/null 2>&1; then
  echo "Error: user '${AGY_USER}' does not exist. Run antigravity/setup-vm.sh first." >&2
  exit 1
fi
if [[ ! -x "$AGY_BIN" ]]; then
  echo "Error: '${AGY_BIN}' not found. Run antigravity/setup-vm.sh first." >&2
  exit 1
fi

AGY_UID="$(id -u "$AGY_USER")"
RUNTIME_DIR="/run/user/${AGY_UID}"
DBUS_ADDR="unix:path=${RUNTIME_DIR}/bus"

disable_headless_keyring() {
  # Prevent systemd/D-Bus from spawning a locked gnome-keyring-daemon for the
  # passwordless headless `vivy-agy` user, which otherwise intercepts `agy` token loads.
  mkdir -p "${AGY_HOME}/.config/systemd/user" "${AGY_HOME}/.local/share/dbus-1/services"
  ln -sf /dev/null "${AGY_HOME}/.config/systemd/user/gnome-keyring-daemon.service"
  ln -sf /dev/null "${AGY_HOME}/.config/systemd/user/gnome-keyring-daemon.socket"
  cat >"${AGY_HOME}/.local/share/dbus-1/services/org.freedesktop.secrets.service" <<'EOF'
[D-BUS Service]
Name=org.freedesktop.secrets
Exec=/bin/false
EOF
  chown -R "${AGY_USER}:${AGY_USER}" "${AGY_HOME}/.config/systemd" "${AGY_HOME}/.local/share/dbus-1"
  pkill -u "$AGY_USER" gnome-keyring-d 2>/dev/null || true
}

ensure_user_bus() {
  disable_headless_keyring
  loginctl enable-linger "$AGY_USER"
  systemctl start "user@${AGY_UID}.service" >/dev/null 2>&1 || true
  for _ in $(seq 1 20); do
    if [[ -S "${RUNTIME_DIR}/bus" ]]; then
      break
    fi
    sleep 0.25
  done
  if [[ -S "${RUNTIME_DIR}/bus" ]]; then
    sudo -Hu "$AGY_USER" env \
      HOME="$AGY_HOME" \
      XDG_RUNTIME_DIR="$RUNTIME_DIR" \
      DBUS_SESSION_BUS_ADDRESS="$DBUS_ADDR" \
      systemctl --user daemon-reload >/dev/null 2>&1 || true
    sudo -Hu "$AGY_USER" env \
      HOME="$AGY_HOME" \
      XDG_RUNTIME_DIR="$RUNTIME_DIR" \
      DBUS_SESSION_BUS_ADDRESS="$DBUS_ADDR" \
      systemctl --user stop gnome-keyring-daemon.service gnome-keyring-daemon.socket >/dev/null 2>&1 || true
    pkill -u "$AGY_USER" gnome-keyring-d 2>/dev/null || true
    return 0
  fi
  echo "Warning: ${RUNTIME_DIR}/bus did not appear; continuing anyway." >&2
}

run_agy() {
  sudo -Hu "$AGY_USER" env \
    HOME="$AGY_HOME" \
    PATH="$AGY_PATH" \
    XDG_RUNTIME_DIR="$RUNTIME_DIR" \
    DBUS_SESSION_BUS_ADDRESS="$DBUS_ADDR" \
    "$AGY_BIN" "$@"
}

is_logged_in() {
  su - "$AGY_USER" -c "'${AGY_BIN}' login --status >/dev/null 2>&1"
}

case "$ACTION" in
  start)
    disable_headless_keyring
    if ! is_logged_in; then
      echo "Error: '${AGY_USER}' is not signed into Antigravity yet." >&2
      echo "Run: sudo su - ${AGY_USER} -c '~/.local/bin/agy login --no-browser'" >&2
      exit 1
    fi
    echo "==> Enabling persistent user systemd session (linger) for ${AGY_USER}..."
    ensure_user_bus
    echo "==> Starting Antigravity Remote Control daemon (--name ${INSTANCE_NAME})..."
    (cd "$AGY_WORKSPACE" && run_agy remote-control start --name "$INSTANCE_NAME")
    echo "==> Verifying status..."
    run_agy remote-control status
    echo
    echo "Open https://antigravity.google.com (signed into the same Google account)"
    echo "and select '${INSTANCE_NAME}' in the instance switcher."
    echo "To stop later: sudo bash antigravity/remote-control.sh stop"
    ;;
  status)
    ensure_user_bus
    run_agy remote-control status
    ;;
  stop)
    ensure_user_bus
    run_agy remote-control stop
    ;;
  session)
    disable_headless_keyring
    if ! is_logged_in; then
      echo "Error: '${AGY_USER}' is not signed into Antigravity yet." >&2
      echo "Run: sudo su - ${AGY_USER} -c '~/.local/bin/agy login --no-browser'" >&2
      exit 1
    fi
    exec su - "$AGY_USER" -c "cd '${AGY_WORKSPACE}' && PATH='${AGY_PATH}' '${AGY_BIN}' --remote-control"
    ;;
  *)
    echo "Unknown subcommand: ${ACTION} (expected: start, status, stop, or session)" >&2
    exit 1
    ;;
esac
