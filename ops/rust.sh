#!/usr/bin/env bash
# Which version runs a jobpipe unit on the VM: Python (the unit file) or Rust (a drop-in over it). ADR 0057.
# Usage (as root):
#   bash ops/rust.sh install FILE      put the binary in place (the old one is kept as jobpipe-rs.old)
#   bash ops/rust.sh on NAME...        collect, label, bot ... (jobpipe-NAME.service), or `all`
#   bash ops/rust.sh off NAME...       back to Python
#   bash ops/rust.sh status
# A deploy (provision.sh) replaces the unit files and leaves the drop-ins: what was switched stays switched.
set -euo pipefail

BIN=/opt/jobpipe-rs/jobpipe-rs
PYTHON=/opt/jobpipe/.venv/bin/jobpipe
UNITS=/etc/systemd/system
SOURCES=/var/lib/jobpipe/config/sources.yaml
ALL="selfcheck backup retention digest label queue collect inbox tailor apply bot"

[[ $EUID -eq 0 ]] || { echo "run as root" >&2; exit 1; }

as_service() {
  sudo -u jobpipe env JOBPIPE_HOME=/var/lib/jobpipe JOBPIPE_SECRETS=/etc/jobpipe/secrets.env \
    JOBPIPE_PROMPTS=/opt/jobpipe/prompts "$@"
}

# Each version collects the sources whose `engine` names it (ADR 0050).
engine() {
  local new; new=$(mktemp)
  sed -E -e '/^    engine: (python|rust)$/d' -e 's/(\{|, )engine: (python|rust)(, |\})/\1\3/; s/\{, /{/; s/, \}/}/' \
    "$SOURCES" > "$new"
  if [[ $1 == rust ]]; then
    sed -E -i -e 's/^(  [a-z0-9_]+: *\{)(enabled:)/\1engine: rust, \2/' -e 's/^    (enabled:)/    engine: rust\n    \1/' "$new"
  fi
  cp -p -- "$SOURCES" "$SOURCES.bak-engine"
  cat -- "$new" > "$SOURCES"             # keeps the owner and the mode
  rm -f -- "$new"
}

on() {
  local unit="$UNITS/jobpipe-$1.service" dir="$UNITS/jobpipe-$1.service.d" start
  start=$(grep '^ExecStart=' "$unit")
  [[ $start == *"$PYTHON"* ]] || { echo "$1: no Python command in $unit" >&2; exit 1; }
  mkdir -p "$dir"
  { echo "[Service]"
    echo "Environment=JOBPIPE_PROMPTS=/opt/jobpipe/prompts"
    [[ $1 != bot ]] || echo "Environment=MALLOC_ARENA_MAX=2 MALLOC_MMAP_THRESHOLD_=262144"
    echo "ExecStart="
    echo "${start/"$PYTHON"/$BIN}"
  } > "$dir/rust.conf"
}

off() { rm -f -- "$UNITS/jobpipe-$1.service.d/rust.conf"; }

names() { [[ $* == all ]] && echo "$ALL" || echo "$*"; }

what="${1:-status}"; shift || true
case "$what" in
  install)
    install -d -m 755 "${BIN%/*}"
    [[ ! -f $BIN ]] || cp -p -- "$BIN" "$BIN.old"
    install -m 755 -o root -g root "$1" "$BIN.new"
    as_service "$BIN.new" check           # reads the config and the schema, writes nothing
    mv -- "$BIN.new" "$BIN"
    ;;
  on | off)
    for n in $(names "$@"); do
      [[ " $ALL " == *" $n "* ]] || { echo "unknown: $n" >&2; exit 1; }
    done
    [[ $what == off ]] || as_service "$BIN" check
    for n in $(names "$@"); do
      "$what" "$n"
      if [[ $n == collect ]]; then [[ $what == on ]] && engine rust || engine python; fi
    done
    systemctl daemon-reload
    # a timer job takes the new command at its next start; the bot is running and is started again
    for n in $(names "$@"); do [[ $n != bot ]] || systemctl restart jobpipe-bot.service; done
    ;;
  status)
    for n in $ALL; do
      [[ -f $UNITS/jobpipe-$n.service.d/rust.conf ]] && echo "$n: rust" || echo "$n: python"
    done
    ;;
  *) echo "unknown command: $what" >&2; exit 1 ;;
esac
