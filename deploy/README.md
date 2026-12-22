# Reference deployment (systemd)

These user-level systemd units are the reference setup for running Scoreline
on a single Linux or WSL host. `install-systemd.sh` copies them to
`~/.config/systemd/user/`, enables lingering, and starts/restarts:

| Unit | Process |
|---|---|
| `scoreline-api.service` | Web API (`target/release/api`) |
| `scoreline-worker.service` | Render worker (`target/release/worker`) |
| `scoreline-tunnel.service` | Named Cloudflare tunnel (`cloudflared`) |
| `scoreline-feedback-agent.service` | Autonomous feedback worker (`scripts/feedback_agent.py`) |

The unit files assume:

- The checkout is at `~/scoreline`, with release binaries built via
  `cargo build --release -p scoreline-service`. `install-systemd.sh` warns
  if the checkout lives elsewhere; edit the unit paths if needed.
- Configuration is loaded from `~/scoreline/.env` (see `.env.example`).
  Never commit that file.
- `libpdfium.so` lives at `testdata/lib/libpdfium.so`, oemer is installed
  in `~/.venvs/omr`, and Audiveris is at `/opt/audiveris/bin/Audiveris`.
  Point `SCORELINE_PDFIUM_LIB`, `PATH` and `AUDIVERIS_BIN` at your own
  installations if they differ.
- The feedback agent finds `opencode` on `PATH` (add it to the unit's
  `Environment=PATH=...` line) and checks `$SCORELINE_APP_URL/health` after
  a deploy. Set `SCORELINE_AGENT_DEPLOY=0` for local-only fixes.
- The tunnel unit expects `cloudflared` at `~/.local/bin/cloudflared` and a
  tunnel named `scoreline`; skip it if you use Caddy or another proxy.
- On WSL, `systemd=true` in `/etc/wsl.conf` and user lingering
  (`loginctl enable-linger "$USER"`, which the script tries to enable) are
  needed so services start at boot.

Postgres is expected to be running separately (for example a
`scoreline-pg` container with `--restart unless-stopped`). For a
containerized deployment, use `docker compose` from the repository root
instead.
