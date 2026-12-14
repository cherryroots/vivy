#!/usr/bin/env bash
# Bootstrap an isolated Ubuntu Server Hyper-V VM as Cherry's personal Antigravity worker
# (`vivy-agyd`) reachable by Vivy on the VPS over Tailscale.
#
# Run as root inside the Ubuntu VM (after cloning the repo and signing into Tailscale):
#   sudo bash antigravity/setup-vm.sh
#
# Optional flags:
#   --with-devtools      Also install `chrome-devtools-plugin` alongside `modern-web-guidance` and `context7`
#   --owner-id <id>      Your Discord user ID for the printed config.toml snippet (otherwise prompted)
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
  echo "Run as root: sudo bash antigravity/setup-vm.sh" >&2
  exit 1
fi

WITH_DEVTOOLS=0
OWNER_ID=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --with-devtools)
      WITH_DEVTOOLS=1
      shift
      ;;
    --owner-id)
      OWNER_ID="${2:?--owner-id requires a Discord user ID}"
      shift 2
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

echo "==> 1/7 Installing OS dependencies..."
apt-get update -qq
DEBIAN_FRONTEND=noninteractive apt-get install -y -qq \
  curl git jq ffmpeg ripgrep bubblewrap \
  build-essential pkg-config libssl-dev ca-certificates \
  fonts-dejavu-core fonts-noto-core fonts-noto-color-emoji

# chrome-devtools-mcp requires Node.js 20.19+ (Ubuntu 24.04 apt defaults to Node 18).
NODE_MAJOR="$(node -v 2>/dev/null | sed -E 's/^v([0-9]+).*/\1/' || echo 0)"
if [[ "${NODE_MAJOR:-0}" -lt 22 ]]; then
  curl -fsSL https://deb.nodesource.com/setup_22.x | bash -
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq nodejs
fi

echo "==> 2/7 Creating isolated vivy-agy user & state directories..."
id vivy-agy >/dev/null 2>&1 || useradd --system --user-group --create-home --home-dir /home/vivy-agy --shell /bin/bash vivy-agy
chmod 0750 /home/vivy-agy
mkdir -p /var/lib/vivy-agy/workspace /var/lib/vivy-agy/jobs /run/vivy-agy /etc/vivy-agy
chown -R vivy-agy:vivy-agy /var/lib/vivy-agy /run/vivy-agy
chmod 0750 /var/lib/vivy-agy /var/lib/vivy-agy/workspace /var/lib/vivy-agy/jobs /run/vivy-agy

# Disable gnome-keyring / Secret Service for the passwordless headless `vivy-agy` user
# so D-Bus never spawns a locked keyring collection that breaks `agy` token storage.
mkdir -p /home/vivy-agy/.config/systemd/user /home/vivy-agy/.local/share/dbus-1/services
ln -sf /dev/null /home/vivy-agy/.config/systemd/user/gnome-keyring-daemon.service
ln -sf /dev/null /home/vivy-agy/.config/systemd/user/gnome-keyring-daemon.socket
cat >/home/vivy-agy/.local/share/dbus-1/services/org.freedesktop.secrets.service <<'EOF'
[D-BUS Service]
Name=org.freedesktop.secrets
Exec=/bin/false
EOF
chown -R vivy-agy:vivy-agy /home/vivy-agy/.config /home/vivy-agy/.local
pkill -u vivy-agy gnome-keyring-d 2>/dev/null || true

echo "==> 3/7 Installing AppArmor userns profile for agy --sandbox..."
cat >/etc/apparmor.d/vivy-agy <<'EOF'
abi <abi/4.0>,
include <tunables/global>

profile vivy-agy /home/vivy-agy/.local/bin/agy flags=(unconfined) {
  userns,
  include if exists <local/vivy-agy>
}
EOF
if command -v apparmor_parser >/dev/null 2>&1; then
  apparmor_parser -r /etc/apparmor.d/vivy-agy || true
fi

echo "==> 4/7 Installing official agy CLI, Python 3.12 venv, skills, and plugins..."
su - vivy-agy -c '
  set -euo pipefail
  if [[ ! -x ~/.local/bin/agy ]]; then
    curl -fsSL https://antigravity.google/cli/install.sh | bash
  else
    echo "agy already installed ($(~/.local/bin/agy --version)); skipping download."
  fi
  if [[ ! -x ~/.local/bin/uv ]]; then
    curl -LsSf https://astral.sh/uv/install.sh | sh
  fi
  ~/.local/bin/uv venv /var/lib/vivy-agy/venv --python 3.12 --clear
  ~/.local/bin/uv pip install --python /var/lib/vivy-agy/venv/bin/python \
    numpy pandas duckdb scipy matplotlib seaborn pillow openpyxl \
    pypdf pymupdf pdfplumber python-docx beautifulsoup4 lxml \
    httpx requests pyyaml qrcode playwright
  /var/lib/vivy-agy/venv/bin/python -c "import matplotlib.font_manager as fm; fm._load_fontmanager(try_read_cache=False)"
'
# Install Playwright Chromium + OS deps, plus global chrome-devtools-mcp for interactive headless browsing.
/var/lib/vivy-agy/venv/bin/playwright install-deps chromium
su - vivy-agy -c '/var/lib/vivy-agy/venv/bin/playwright install chromium'
npm install -g chrome-devtools-mcp@latest
CHROMIUM_PATH="$(su - vivy-agy -c '/var/lib/vivy-agy/venv/bin/python -c "from playwright.sync_api import sync_playwright; p = sync_playwright().start(); print(p.chromium.executable_path); p.stop()"')"

mkdir -p /home/vivy-agy/.gemini/antigravity-cli /home/vivy-agy/.gemini/antigravity
install -o vivy-agy -g vivy-agy -m 0640 "$SCRIPT_DIR/settings.json" /home/vivy-agy/.gemini/antigravity-cli/settings.json
rm -rf /home/vivy-agy/.gemini/antigravity/skills
cp -r "$SCRIPT_DIR/skills" /home/vivy-agy/.gemini/antigravity/skills
chown -R vivy-agy:vivy-agy /home/vivy-agy/.gemini

# Always configure the headless Chrome DevTools MCP server (doesn't require OAuth login).
su - vivy-agy -c "~/.local/bin/agy mcp add chrome-devtools -- chrome-devtools-mcp --headless --isolated --executablePath '${CHROMIUM_PATH}'"

# Marketplace plugin installs require an active Antigravity login so the marketplace catalog is loaded.
SIGNED_IN=0
if su - vivy-agy -c '~/.local/bin/agy login --status >/dev/null 2>&1'; then
  SIGNED_IN=1
elif [[ -t 0 ]]; then
  echo "==> Signing into Antigravity so marketplace plugins can be installed..."
  if su - vivy-agy -c '~/.local/bin/agy login --no-browser'; then
    SIGNED_IN=1
  fi
fi

if [[ $SIGNED_IN -eq 1 ]]; then
  su - vivy-agy -c '
    set -euo pipefail
    INSTALLED="$(~/.local/bin/agy plugin list 2>/dev/null || true)"
    install_if_missing() {
      local name="$1" target="$2"
      if grep -qE "^- ${name}\b" <<<"$INSTALLED"; then
        echo "Plugin ${name} already installed."
      else
        ~/.local/bin/agy plugin install "$target"
      fi
    }
    install_if_missing modern-web-guidance-plugin modern-web-guidance-plugin@antigravity-plugins-official
    install_if_missing context7 context7@antigravity-plugins-partners
  '
  if [[ $WITH_DEVTOOLS -eq 1 ]]; then
    su - vivy-agy -c '
      INSTALLED="$(~/.local/bin/agy plugin list 2>/dev/null || true)"
      grep -qE "^- chrome-devtools-plugin\b" <<<"$INSTALLED" || ~/.local/bin/agy plugin install chrome-devtools-plugin@antigravity-plugins-official
    '
  fi
else
  echo "Note: not signed in to agy yet; skipping marketplace plugin install."
  echo "      Run: sudo su - vivy-agy -c '~/.local/bin/agy login --no-browser' && sudo bash antigravity/setup-vm.sh"
fi

echo "==> 5/7 Building and installing vivy-agyd..."
if ! command -v cargo >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
  export PATH="$HOME/.cargo/bin:$PATH"
fi
(cd "$REPO_DIR" && cargo build --release --bin vivy-agyd)
install -o root -g root -m 0755 "$REPO_DIR/target/release/vivy-agyd" /usr/local/bin/vivy-agyd

echo "==> 6/7 Configuring /etc/vivy-agy/env and systemd service..."
TS_IP=""
if command -v tailscale >/dev/null 2>&1; then
  TS_IP="$(tailscale ip -4 2>/dev/null | head -n1 || true)"
fi
if [[ -n "$TS_IP" ]]; then
  BIND_ADDR="${TS_IP}:8766"
else
  # Never expose cleartext HTTP on 0.0.0.0 when Tailscale is not yet connected.
  BIND_ADDR="127.0.0.1:8766"
  echo "WARNING: Tailscale IPv4 address not detected; binding to ${BIND_ADDR} (loopback only)." >&2
  echo "         After running 'sudo tailscale up', set VIVY_AGY_HTTP_BIND=<tailscale-ip>:8766" >&2
  echo "         in /etc/vivy-agy/env and run 'sudo systemctl restart vivy-agyd.service'." >&2
fi

chown root:root /etc/vivy-agy
chmod 0700 /etc/vivy-agy
if [[ ! -f /etc/vivy-agy/env ]]; then
  TOKEN="$(openssl rand -hex 32)"
  umask 0077
  cat >/etc/vivy-agy/env <<EOF
VIVY_AGY_SOCKET=off
VIVY_AGY_HTTP_BIND=${BIND_ADDR}
VIVY_AGY_TOKEN=${TOKEN}
EOF
else
  TOKEN="$(grep '^VIVY_AGY_TOKEN=' /etc/vivy-agy/env | cut -d= -f2- || true)"
  BIND_ADDR="$(grep '^VIVY_AGY_HTTP_BIND=' /etc/vivy-agy/env | cut -d= -f2- || echo "$BIND_ADDR")"
fi
# systemd reads EnvironmentFile= as root before dropping to User=vivy-agy, and
# vivy-agyd.service sets InaccessiblePaths=-/etc/vivy-agy so child `agy` runs can never read it.
chown root:root /etc/vivy-agy/env
chmod 0600 /etc/vivy-agy/env

install -o root -g root -m 0644 "$SCRIPT_DIR/vivy-agyd.service" /etc/systemd/system/vivy-agyd.service
systemctl daemon-reload
systemctl enable vivy-agyd.service
systemctl restart vivy-agyd.service

echo "==> 7/7 Done!"
echo
if [[ -z "$OWNER_ID" && -t 0 ]]; then
  read -r -p "Discord owner user ID for config.toml (optional, Enter to skip): " OWNER_ID || true
  OWNER_ID="$(echo "$OWNER_ID" | tr -d '[:space:]')"
fi
if [[ $SIGNED_IN -ne 1 ]]; then
  echo "1) Sign into your personal Antigravity account inside this VM, then re-run setup-vm.sh to install plugins:"
  echo "   sudo su - vivy-agy -c '~/.local/bin/agy login --no-browser'"
  echo "   sudo bash antigravity/setup-vm.sh"
  echo
fi
echo "Add to /opt/vivy/.env on the VPS:"
echo "  VIVY_AGY_TOKEN=${TOKEN}"
echo
echo "Add to /opt/vivy/config.toml on the VPS:"
echo "  [features.antigravity]"
echo "  enabled = true"
if [[ -n "$OWNER_ID" ]]; then
  echo "  owner_id = ${OWNER_ID}"
else
  echo "  # owner_id = <your_discord_user_id>"
fi
echo "  url = \"http://${BIND_ADDR}\""
