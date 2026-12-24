#!/usr/bin/env bash
# Idempotent provisioning for a Debian 12 or 13 / Ubuntu 22.04+ VM (GCP e2-micro); tested on Debian 13.
# Usage (as root):  bash ops/provision.sh [REPO_URL] [BRANCH]
# Safe to re-run: every step checks before it changes anything.
set -euo pipefail

# bash reads a script while it runs, and this one replaces /opt/jobpipe (where it usually lives):
# run from a private copy so the steps below are this version's, not a mix (found on the first deploy).
if [[ -z "${JOBPIPE_PROVISION_COPY:-}" ]]; then
  copy="$(mktemp /tmp/jobpipe-provision.XXXXXX)"
  cp -- "$0" "$copy"
  JOBPIPE_PROVISION_COPY="$copy" exec bash "$copy" "$@"
fi
trap 'rm -f -- "${JOBPIPE_PROVISION_COPY:-}"' EXIT

REPO_URL="${1:-https://github.com/zhandosayupov/job-pipeline.git}"
BRANCH="${2:-main}"
APP_DIR=/opt/jobpipe
HOME_DIR=/var/lib/jobpipe
ETC_DIR=/etc/jobpipe
SVC_USER=jobpipe
PY_DIR=/opt/jobpipe-python            # uv-managed CPython, root-owned
UV_CACHE_DIR=/var/cache/jobpipe-uv    # root-owned
UV_VERSION=0.13.8         # pinned; bump deliberately (keep in step with .github/workflows/ci.yml)
PYTHON_VERSION=3.12
SWAP_SIZE=2G

log() { printf '\n==> %s\n' "$*"; }
[[ $EUID -eq 0 ]] || { echo "run as root" >&2; exit 1; }

log "packages"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq git sqlite3 curl ca-certificates >/dev/null

log "swap ($SWAP_SIZE)"
if ! swapon --show=NAME --noheadings | grep -q '^/swapfile$'; then
  [[ -f /swapfile ]] || { fallocate -l "$SWAP_SIZE" /swapfile; chmod 600 /swapfile; mkswap /swapfile >/dev/null; }
  swapon /swapfile
fi
grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab
sysctl -q vm.swappiness=10
echo 'vm.swappiness=10' > /etc/sysctl.d/90-jobpipe.conf

log "journald size limit"
mkdir -p /etc/systemd/journald.conf.d
cat > /etc/systemd/journald.conf.d/jobpipe.conf <<'EOF'
[Journal]
SystemMaxUse=200M
MaxRetentionSec=30day
EOF
systemctl restart systemd-journald

log "service user"
id "$SVC_USER" &>/dev/null || useradd --system --home-dir "$HOME_DIR" --create-home --shell /usr/sbin/nologin "$SVC_USER"
install -d -o "$SVC_USER" -g "$SVC_USER" -m 750 "$HOME_DIR"

log "uv $UV_VERSION"
UV=/usr/local/bin/uv
if ! [[ -x $UV ]] || ! "$UV" --version | grep -q "$UV_VERSION"; then
  curl -LsSf "https://astral.sh/uv/$UV_VERSION/install.sh" | env UV_INSTALL_DIR=/usr/local/bin UV_NO_MODIFY_PATH=1 sh
fi

# tectonic compiles the tailored CV to PDF (one static binary; its TeX bundle is fetched on first use
# into the service user's cache). Without it the cards carry the .tex.
TECTONIC_VERSION=0.15.0
log "tectonic $TECTONIC_VERSION"
if ! tectonic --version 2>/dev/null | grep -q "$TECTONIC_VERSION"; then
  tmp=$(mktemp -d)
  curl -fsSL -o "$tmp/t.tgz" \
    "https://github.com/tectonic-typesetting/tectonic/releases/download/tectonic%40$TECTONIC_VERSION/tectonic-$TECTONIC_VERSION-x86_64-unknown-linux-musl.tar.gz"
  tar -xzf "$tmp/t.tgz" -C "$tmp" && install -m 755 "$tmp/tectonic" /usr/local/bin/tectonic
  rm -rf "$tmp"
fi

# Code, virtualenv and Python runtime are owned by root and read-only to the service user, so a
# compromised service cannot change what root later runs or installs (unit files included).
log "code in $APP_DIR ($BRANCH): fresh root-owned clone"
# Never run git as root inside the old checkout: its .git could have been tampered with.
NEW_DIR=$(mktemp -d /opt/jobpipe.new.XXXXXX)
trap 'rm -rf -- "$NEW_DIR" "${JOBPIPE_PROVISION_COPY:-}"' EXIT   # no stray clone or script copy left behind
git clone --quiet --depth 1 --branch "$BRANCH" "$REPO_URL" "$NEW_DIR"
chown -R root:root "$NEW_DIR"
chmod -R u+rwX,go+rX,go-w "$NEW_DIR"     # mktemp makes 0700: open read access, no write for others

# Nothing may start from /opt/jobpipe while it is being swapped and re-synced.
# Stopping the queue unit waits for a running queue pass to end (SIGTERM, then the kill timeout).
log "stopping jobpipe units for the swap"
systemctl stop 'jobpipe-*.timer' 2>/dev/null || true      # every jobpipe timer, whatever this version ships
# A running stage (collect, label, a submit in the queue) is let finish: stopping it mid-run killed a
# collect with SIGTERM three times in one evening (2026-12-04). No timer starts a new one meanwhile.
DEPLOY_WAIT_S=${JOBPIPE_DEPLOY_WAIT_S:-1500}
deadline=$((SECONDS + DEPLOY_WAIT_S))
while :; do
  busy=$(systemctl list-units 'jobpipe-*.service' --state=activating,active,deactivating --no-legend --plain \
         2>/dev/null | awk '{print $1}' | grep -v '^jobpipe-bot\.service$' || true)
  [[ -z $busy ]] && break
  if (( SECONDS >= deadline )); then
    log "still running after ${DEPLOY_WAIT_S}s, stopping: $(echo $busy)"
    break
  fi
  log "waiting for running stages to finish: $(echo $busy)"
  sleep 10
done
systemctl stop 'jobpipe-*.service' 2>/dev/null || true

if [[ -e $APP_DIR ]]; then
  rm -rf -- "$APP_DIR.old"
  mv -- "$APP_DIR" "$APP_DIR.old"
fi
mv -- "$NEW_DIR" "$APP_DIR"
# The old tree (with its working .venv) stays until the new one is synced, so a failed sync can
# be rolled back: the previous code comes back and its units start again.
rollback() {
  echo "sync failed: restoring the previous version" >&2
  if [[ -d $APP_DIR.old ]]; then
    rm -rf -- "$APP_DIR.failed"
    mv -- "$APP_DIR" "$APP_DIR.failed"      # kept for debugging; the next provision replaces it
    mv -- "$APP_DIR.old" "$APP_DIR"
    systemctl start 'jobpipe-*.timer' 2>/dev/null || true
    systemctl start jobpipe-bot.service 2>/dev/null || true
  fi
  exit 1
}

log "python runtime and env (root-owned)"
install -d -m 755 -o root -g root "$PY_DIR" "$UV_CACHE_DIR"
rm -rf -- "$HOME_DIR/.uv-python" "$HOME_DIR/.uv-cache"   # left by older versions of this script
env UV_PYTHON_INSTALL_DIR="$PY_DIR" UV_CACHE_DIR="$UV_CACHE_DIR" \
  "$UV" sync --project "$APP_DIR" --locked --no-dev --python "$PYTHON_VERSION" --quiet || rollback
"$APP_DIR/.venv/bin/jobpipe" --help >/dev/null || rollback     # the new entry point must at least start
rm -rf -- "$APP_DIR.old"
chmod -R go-w "$APP_DIR/.venv" "$PY_DIR"
if sudo -u "$SVC_USER" test -w "$APP_DIR" || sudo -u "$SVC_USER" test -w "$APP_DIR/.venv/bin" \
   || sudo -u "$SVC_USER" test -w "$PY_DIR"; then
  echo "refusing to continue: $SVC_USER can write to the code or the Python runtime" >&2
  exit 1
fi

log "secrets file"
install -d -m 750 -o root -g "$SVC_USER" "$ETC_DIR"
if [[ ! -f $ETC_DIR/secrets.env ]]; then
  install -m 600 -o "$SVC_USER" -g "$SVC_USER" "$APP_DIR/ops/secrets.env.example" "$ETC_DIR/secrets.env"
  echo "   created $ETC_DIR/secrets.env: fill it in (sudo -u $SVC_USER nano $ETC_DIR/secrets.env)"
fi
chown "$SVC_USER:$SVC_USER" "$ETC_DIR/secrets.env"; chmod 600 "$ETC_DIR/secrets.env"

log "JOBPIPE_HOME"
sudo -u "$SVC_USER" env JOBPIPE_HOME="$HOME_DIR" JOBPIPE_SECRETS="$ETC_DIR/secrets.env" \
  "$APP_DIR/.venv/bin/jobpipe" init

log "systemd units"
for unit in "$APP_DIR"/ops/systemd/*.{service,timer}; do
  install -m 644 "$unit" "/etc/systemd/system/$(basename "$unit")"
done
systemctl daemon-reload
for timer in "$APP_DIR"/ops/systemd/*.timer; do       # every timer this version ships
  systemctl enable --now "$(basename "$timer")"
done

if grep -qE '^TELEGRAM_BOT_TOKEN=.+' "$ETC_DIR/secrets.env" \
   && grep -qE '^\s*owner_id:\s*[0-9]+' "$HOME_DIR/config/settings.yaml"; then
  systemctl enable jobpipe-bot.service
  systemctl restart jobpipe-bot.service
  log "bot (re)started"
else
  log "bot NOT started: set TELEGRAM_BOT_TOKEN in $ETC_DIR/secrets.env and telegram.owner_id in $HOME_DIR/config/settings.yaml, then re-run"
fi

if [[ -x /opt/jobpipe-rs/jobpipe-rs ]]; then      # some units may run the Rust version (ops/rust.sh, ADR 0057)
  log "Rust version"
  bash "$APP_DIR/ops/rust.sh" status
  sudo -u "$SVC_USER" env JOBPIPE_HOME="$HOME_DIR" JOBPIPE_SECRETS="$ETC_DIR/secrets.env" \
    JOBPIPE_PROMPTS="$APP_DIR/prompts" /opt/jobpipe-rs/jobpipe-rs check \
    || echo "   the Rust binary does not fit this version: ops/rust.sh install a new one, or ops/rust.sh off all"
fi

log "health"
healthy=""
for _ in $(seq 1 15); do               # the bot needs ~10 s to start on an e2-micro
  if curl -fsS http://127.0.0.1:8080/healthz; then healthy=1; echo; break; fi
  sleep 2
done
[[ -n $healthy ]] || echo "   /healthz not answering after 30 s (bot not running yet?)"
systemctl list-timers 'jobpipe-*' --no-pager
