# Infrastructure

## Target (deployed 2026-11-26)

* GCP Compute Engine `e2-micro` (2 shared vCPU, 1 GB), region `us-central1`, Debian 13 (trixie),
  30 GB **standard** persistent disk. Always Free regions: `us-central1`, `us-west1`, `us-east1`.
* 2 GB swap file, journald capped at 200 MB.
* One resident unit (`jobpipe-bot`) and oneshot units on timers: `jobpipe-queue` every minute,
  `jobpipe-tailor` every 5 and `jobpipe-label` every 10 minutes (both `Nice=19`), `jobpipe-collect`
  every 3 h 08–23, `jobpipe-apply` every 20 min on weekdays 10–18, `jobpipe-inbox` every 15 min 08–23,
  `jobpipe-digest` 09:00, `jobpipe-selfcheck` hourly, `jobpipe-backup` 03:00 and `jobpipe-retention`
  04:00 Almaty (22:00 and 23:00 UTC).
* `tectonic` (CV to PDF) is installed by `provision.sh` as a static binary.

## Free Tier terms: verify at deploy time

Free Tier terms change. Check the current
[Google Cloud Free Tier page](https://cloud.google.com/free/docs/free-cloud-features#compute) and
record what it says here, with the date:

| item | expected | verified on / result |
|---|---|---|
| e2-micro instance-hours in the free regions | 1 instance per month | the VM form's estimate shows the list price ($6.11/month); check Billing → Reports a day after creation |
| standard persistent disk | 30 GB-month | 2026-11-26: the form shows $0.00 for 30 GB standard |
| outbound data transfer | Standard network tier: "200 GB / mo free in every region" (shown in the form) | 2026-11-26: Standard tier selected |
| external IPv4 address on the free VM | may be billed separately | _check Billing → Reports_ |
| Cloud Storage for backups | 5 GB-month in US regions | _todo_ |

Keep a budget alert (1 USD) on the billing account so any charge is noticed at once.

## Creating the VM (console choices that matter)

| section | setting | why |
|---|---|---|
| Machine configuration | series E2, `e2-micro` | the only free machine type |
| Advanced → provisioning model | **Standard**, not Spot | Spot VMs can be stopped at any time |
| Advanced → on host maintenance | Migrate VM instance; automatic restart **On** | survives maintenance and crashes |
| OS and storage | Debian 13, **Standard persistent disk**, 30 GB | Balanced is not free |
| Data protection | **No backups** | snapshots are billed; the DB is backed up nightly by jobpipe |
| Networking | no HTTP/HTTPS firewall rules; external IPv4 Ephemeral; **Standard** network tier | nothing listens publicly; Standard tier has the larger free egress |
| Observability | Ops Agent **off** | it uses ~100 MB of the 1 GB |
| Security | default service account, default access scopes | enough for now; GCS write comes with backup upload |

## Install

SSH in from the console, then:

```bash
sudo apt-get update && sudo apt-get install -y git
git clone https://github.com/zhandosayupov/job-pipeline.git /tmp/jp
sudo bash /tmp/jp/ops/provision.sh
```

Then add the secrets and the owner id, and start the bot:

```bash
sudo nano /etc/jobpipe/secrets.env                    # TELEGRAM_BOT_TOKEN=..., GEMINI_API_KEY=...
sudo nano /var/lib/jobpipe/config/settings.yaml       # telegram.owner_id: <your numeric id>
sudo systemctl enable --now jobpipe-bot.service
curl -s localhost:8080/healthz; echo
```

A shell helper for the owner (put it in `~/.bashrc`):

```bash
jp() { sudo -u jobpipe env JOBPIPE_HOME=/var/lib/jobpipe JOBPIPE_SECRETS=/etc/jobpipe/secrets.env \
  /opt/jobpipe/.venv/bin/jobpipe "$@"; }
```

## The Rust version (optional)

The same program for the VM in Rust. It uses much less memory ([measurements](plan-rust.md#on-the-vm)); the laptop worker stays in
Python. Do this after the Python version works: it creates the database, and it is what a unit goes back to.

1. **Get the binary.** Either build it on Linux or WSL (never on the VM: 1 GB is not enough):
   ```bash
   cd rust && cargo build --locked --release         # target/release/jobpipe-rs
   ```
   or take it from the last `rust` workflow run on `main` (kept for 14 days):
   ```bash
   gh run download -n jobpipe-rs-linux-x86_64 $(gh run list -w rust -b main -s success -L 1 --json databaseId --jq '.[0].databaseId')
   ```
2. **Copy it to the VM and install it.** The new binary first checks your config and the database; the old one is kept:
   ```bash
   scp jobpipe-rs <vm>:/tmp/
   sudo bash /opt/jobpipe/ops/rust.sh install /tmp/jobpipe-rs
   ```
3. **Switch.** One unit at a time, or all at once:
   ```bash
   sudo bash /opt/jobpipe/ops/rust.sh on digest      # then label, queue, collect, inbox, tailor, apply, bot
   sudo bash /opt/jobpipe/ops/rust.sh on all
   sudo bash /opt/jobpipe/ops/rust.sh status
   ```
4. **Go back** whenever something looks wrong: `sudo bash /opt/jobpipe/ops/rust.sh off bot` (or `off all`).

A deploy keeps what is switched. After one that changes the database, install a new binary: the old one refuses a schema it does
not know, and `provision.sh` says so at the end.

## Gemini key

Create the key in AI Studio in a project **without** billing: the key list must show "Free tier".
A project linked to a billing account is on a paid tier and needs a prepaid credit balance; with
$0 it does not answer. Free-tier prompts may be used for training, hence `trains_on_data: true`.

Model ids change; list them before editing `llm.yaml`:

```bash
sudo bash -c 'source /etc/jobpipe/secrets.env; printf "url = \"https://generativelanguage.googleapis.com/v1beta/openai/models\"\nsilent\nheader = \"Authorization: Bearer %s\"\n" "$GEMINI_API_KEY" | curl --config -' | grep -o '"id": *"[^"]*flash[^"]*"'
```

The key goes to curl on stdin (`--config -`; `printf` is a bash builtin), never on its command line,
where `ps` would show it to other users of the machine. Use the same pattern for any manual check.

On 2026-11-26 `gemini-flash-latest` answered `503 high demand` or timed out, while
`gemini-flash-lite-latest` answered in about 4 s; the example config tries lite first.
Check: `jp llm ping`.

## S0 demo

```bash
jp task add selftest.fail
# within ~2 minutes: 4 attempts with growing delays, then a dead-letter alert in Telegram
jp task add selftest.sleep --payload '{"seconds": 120}'
# once /status shows it running, send /pause: the reply comes in <= 10 s; then /resume
```

## Collection (S1)

```bash
jp run collect --dry-run                  # live fetch into a copy of the database, prints per-source stats
jp run collect --dry-run --sources hn     # one source
jp run digest --dry-run                   # print what the 09:00 digest would send
jp jobs dropped                           # why jobs were filtered out
```

Timers: `jobpipe-collect.timer` (08, 11, 14, 17, 20, 23 Almaty), `jobpipe-label.timer` (every 10
minutes) and `jobpipe-digest.timer` (09:00). hh.kz is read by the laptop worker's browser
(`params.via: worker`, task `scan.web`, ADR 0026) when its API refuses the VM.

## Labeling (S2)

```bash
jp run label --limit 20                   # one small batch to check the LLM and the prompt
```

Bot: `/todo` (one job at a time, «↩️ Вернуть» undoes the last tap), `/questions`, `/shortlist`,
`/funnel`, `/rate` (rate 30 labels: the S2 done-condition is >= 80% agreement), a pinned dashboard,
`/protect <company>`, `/unprotect <company>`. Copy `config.example/protected.yaml` to
`/var/lib/jobpipe/config/` and add companies you are in a process with.

## Operations

* Logs: `journalctl -u jobpipe-bot -u jobpipe-queue -f -o cat` (JSON lines, secrets masked).
* Update: re-run `sudo bash /tmp/jp/ops/provision.sh` after `git -C /tmp/jp pull` (or a fresh
  clone). It stops the units, swaps in a fresh root-owned clone, syncs, and starts them again. Units switched to Rust
  stay on Rust, with the binary installed earlier: install a new one to update them.
* Backups: `/var/lib/jobpipe/data/backups/`, 7 kept. Off-site upload (age + GCS) is configured with
  `backup.upload_cmd` once the bucket exists.

## Knowledge base and tailoring (S3)

The knowledge base is yours alone and lives in `/var/lib/jobpipe/kb/`. Use `config.example/kb/` as
the format reference (it describes a made-up person: never copy it as is):

```bash
sudo -u jobpipe mkdir -p /var/lib/jobpipe/kb
sudo -u jobpipe nano /var/lib/jobpipe/kb/profile.yaml   # then facts.yaml, answers.yaml
jp kb check                                            # must print no "!" lines
jp run tailor --limit 1                                # one draft, card with CV + letter
```

Tailoring sends your CV facts to the LLM, pseudonymized. With only the free Gemini key (which may
train on prompts) set `personal_on_training_providers: true` in `llm.yaml` to allow it, or add a
provider that does not train on prompts. `settings.tailor.per_run` caps drafts per run and
`settings.tailor.llm_plan: false` ranks CV bullets by overlap instead of an LLM plan (saves ~7k tokens a
draft). Without `tectonic` the card carries the `.tex`.

## Browser worker on the laptop (S4)

**Without Tailscale (what the owner runs):** an SSH tunnel. The VM API stays on `127.0.0.1:8080`;
`worker.env` says `JOBPIPE_CORE_URL=http://127.0.0.1:18080`, and
`ops\worker\install-worker.ps1 -Tunnel jobpipe` registers `jobpipe-tunnel` (a copy of `ssh.exe`) next to
`jobpipe-worker`, both started at logon and every 5 minutes (one instance each), so sleep, a closed lid or
a reboot heal on their own. In Task Manager they show as `jobpipe-tunnel.exe` and `jobpipe-worker.exe`.

**With Tailscale:**

1. **Tailscale** on the VM and the laptop (same account). Note the VM's Tailscale IP (`tailscale ip -4`).
2. **On the VM**: add a token to `/etc/jobpipe/secrets.env` and listen on the Tailscale address:
   ```bash
   python3 -c "import secrets; print('WORKER_TOKEN=' + secrets.token_urlsafe(32))" | sudo -u jobpipe tee -a /etc/jobpipe/secrets.env
   sudo -u jobpipe nano /var/lib/jobpipe/config/settings.yaml   # http.host: <VM tailscale IP>
   sudo systemctl restart jobpipe-bot
   ```
   Never open port 8080 in the GCP firewall: the API is for the tailnet only.
3. **On the laptop** (PowerShell, in the repository folder):
   ```powershell
   uv sync --group worker   # + --group solver for the captcha image solver (ADR 0031)
   mkdir $env:USERPROFILE\.jobpipe-worker
   notepad $env:USERPROFILE\.jobpipe-worker\worker.env   # JOBPIPE_CORE_URL=http://<VM tailscale IP>:8080, WORKER_TOKEN=..., JOBPIPE_BROWSER_CHANNEL=msedge
   uv run jobpipe worker --login hh --login-url https://hh.kz/account/login   # log in once, press Enter
   powershell -ExecutionPolicy Bypass -File ops\worker\install-worker.ps1
   ```
4. **Dry runs first**: every platform starts with DRY_RUN on. Approve a job in `/todo`, wait for
   `jp run apply` (or run it), check the dry-run report and screenshot. After 10 correct dry runs:
   `/dryrun hh off`.

The worker drives the installed Edge (`JOBPIPE_BROWSER_CHANNEL=msedge`; without it Playwright's
Chromium, which then needs `playwright install chromium`) in a normal window placed off the screen
(`--browser offscreen`, the default). The window comes on screen only for a captcha or a code. It
works on battery too and alongside the owner (`--min-idle 0`); `--ac-only` and `--min-idle N`
restore the old behaviour. A Greenhouse security code e-mailed to you is found in the mailbox (only mail newer than
the submit click) and typed in at once; Telegram tells you what was entered.

## Inbox (S5)

1. **Gmail app password**: Google Account → Security → 2-Step Verification → App passwords. Then on the VM:
   ```bash
   sudo -u jobpipe nano /etc/jobpipe/secrets.env      # GMAIL_APP_PASSWORD=<the 16-letter app password>
   sudo -u jobpipe nano /var/lib/jobpipe/config/settings.yaml   # inbox.gmail_user (or the email in kb/profile.yaml)
   jp run inbox                                      # first run reads the last 14 days, job mail only
   ```
   Read `/inbox` after the first runs: rules were checked on synthetic mail only.
2. **Telegram userbot** (laptop, secondary account): get API id/hash at my.telegram.org, add
   `TG_API_ID` and `TG_API_HASH` to `worker.env`, then:
   ```powershell
   uv sync --group userbot
   uv run jobpipe userbot --login
   powershell -ExecutionPolicy Bypass -File ops\worker\install-worker.ps1 -Userbot
   ```

## Self-check and restore test (S6)

* `jp selfcheck` prints every check; the hourly timer alerts once per failure and once on recovery.
* Dead-man's switch: create a free check on healthchecks.io (period 1 h, grace 2 h), put its ping URL
  in `settings.yaml: selfcheck.ping_url`. If the VM dies, that service e-mails you.
* Restore test, e.g. monthly: `jp backup --verify`.

## Scheduling, WhatsApp, KB extract (S7)

* Calendar: Google Calendar → Settings → your calendar → "Secret address in iCal format" →
  `CALENDAR_ICS_URL=...` in `/etc/jobpipe/secrets.env`. Drafts for invites then carry 3 free slots.
* WhatsApp: in the bot, `/wa +77001234567 Name`, new line, paste the recruiter's message. The draft
  comes back; «💬 Ссылка для WhatsApp» opens WhatsApp with the text filled in.
* Fact base from your CV: fill `kb/profile.yaml` first, then `jp kb extract cv.md` and review
  `kb/facts.draft.yaml` before moving lines into `facts.yaml`.
