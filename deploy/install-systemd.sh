#!/usr/bin/env bash
# Installs and starts the user-level systemd units for the API, render
# worker and named Cloudflare tunnel. User units are used because the
# stack runs inside WSL (systemd=true, linger enabled); they start at
# boot and restart automatically after crashes.
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
SERVICES=(scoreline-api.service scoreline-worker.service scoreline-tunnel.service scoreline-feedback-agent.service)

if [[ "$(id -u)" -eq 0 ]]; then
  echo "Run this as the normal scoreline user, not root (user systemd units)." >&2
  exit 1
fi
if [[ ! -f "$REPO_DIR/.env" ]]; then
  echo "Missing $REPO_DIR/.env — create it first (see .env.example)." >&2
  exit 1
fi
if [[ "$REPO_DIR" != "$HOME/scoreline" ]]; then
  echo "Note: units reference %h/scoreline; this checkout is $REPO_DIR." >&2
  echo "      Keep the repo at ~/scoreline or edit the unit files after install." >&2
fi
if [[ ! -x "$HOME/.local/bin/cloudflared" ]]; then
  echo "Warning: $HOME/.local/bin/cloudflared is not executable; tunnel unit will fail." >&2
fi
if [[ ! -x "$HOME/.opencode/bin/opencode" ]] && ! command -v opencode >/dev/null 2>&1; then
  echo "Warning: opencode is not installed; scoreline-feedback-agent cannot screen or work on feedback." >&2
fi

mkdir -p "$UNIT_DIR"
for unit in "${SERVICES[@]}"; do
  install -m 0644 "$REPO_DIR/deploy/systemd/$unit" "$UNIT_DIR/$unit"
done

# Linger lets user services start at boot before/without an interactive
# login. Needs no root when already enabled by an admin.
if command -v loginctl >/dev/null 2>&1; then
  loginctl enable-linger "$USER" 2>/dev/null || true
fi

systemctl --user daemon-reload
systemctl --user enable --now "${SERVICES[@]}"

# If units were already running, pick up a freshly rebuilt binary/config.
systemctl --user restart "${SERVICES[@]}"

sleep 1
for unit in "${SERVICES[@]}"; do
  state="$(systemctl --user is-active "$unit" 2>/dev/null || true)"
  printf '%-28s %s\n' "$unit" "$state"
done
echo
echo "Logs: journalctl --user -u scoreline-api -u scoreline-worker -u scoreline-tunnel -u scoreline-feedback-agent -f"
echo "If a manually started api/worker/tunnel still holds port 8080 or the tunnel, stop it and rerun."
