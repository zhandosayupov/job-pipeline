# Later: parked on purpose

Ideas and decisions parked on purpose. Each item becomes an ADR or a sprint task when picked up.

## Further decisions

- **Salary expectation statistics.** Collect salary data per role, level and country (from the
  ranges published in postings we already collect, plus public salary sources) and build a
  reference table. With it, `policy.yaml: sensitive_answers.compensation` could move from `ask`
  to a market-based answer instead of asking the owner every time. Until then: always ask
  (ADR 0016), or `posting_range` for postings that publish a range.

## Failed applications (ADR 0038)

- **Pause a platform after N failures in a row** (a site where every application fails the same way would stop being
  tried until the owner looks). The digest already shows such a site as one line with a count; nothing pauses it.
- **Links to Telegram posts straight to the manual list.** A post with no form ends as `no form fields found` three
  times before `/pending`; recognising `t.me` links up front would skip the tries.

## Sources not in S1

- **Sites rendered by JavaScript: parse later in the browser worker** (the laptop, Playwright, ADR 0006).
  These are read-only page loads, paced like `Http`, honouring robots.txt; a captcha or 403/429 still
  stops the site. Planned as a `worker.scrape` task type with one small parser per site:
  * Big tech: Apple (jobs.apple.com), Microsoft (careers.microsoft.com), Netflix (jobs.netflix.com),
    ByteDance/TikTok (jobs.bytedance.com).
  * AI: Mistral (mistral.ai/careers).
  * Quant and crypto: D. E. Shaw, QRT, Wintermute, Auros.
  * Kazakhstan: inDrive (careers.indrive.com), Halyk Bank, Halyk Finance.
  * Boards: getmatch, Remowork; Booking.com, SIG and Spotify (their sitemaps have no vacancy pages).
- **dsml.kz/jobs** (KZ data/ML board): robots.txt allows it, and its sitemap lists 54 job category
  pages, but `/jobs` and the category pages answered 429 on 2026-11-27. Retry later from the laptop
  worker at a slow pace; if it still answers 429, ask the site for access.
- **Owner's list, checked on 2026-11-27, not collected** (the reason in brackets):
  * 403 to our requests, so we stop (ADR 0012): Citadel, Citadel Securities, Two Sigma, Astana Hub.
  * No vacancy pages with JobPosting in the sitemap: Booking.com, SIG, Spotify, Halyk Bank, Halyk Finance, Nebius careers (Nebius is collected through Greenhouse instead).
  * No sitemap, or the job pages are rendered by JavaScript: Apple, Microsoft, Netflix, ByteDance/TikTok, Mistral, D. E. Shaw, QRT, Wintermute, Auros.
  * Uber: the sitemap leads to rider and driver pages (HTTP 406).
  * Yandex: there is no jobs sitemap.
  * KZ banks and telcos (Kcell, Beeline/QazCode, ForteBank, Bereke, Sergek): they post through hh.kz, so turn on the `hh` source.
- **Career sites checked on 2026-11-27 and left out**:
  * Google: robots.txt disallows `/about/careers/applications/jobs/results`.
  * careers.indrive.com: vacancy pages came back empty (rendered by JavaScript), so they need the worker.
  * kolesa.group: no vacancy sitemap.
  * getmatch and relocate.me search pages are rendered by JavaScript (relocate.me is collected through its jobs sitemap instead).
  * EPAM: `/api` is disallowed; check its sitemap.
  * Workday tenants beyond Nvidia: find each company's host, tenant and site.

- **LinkedIn** (discovery only, ADR 0011): `python-jobspy` pulls in pandas, too heavy for the 1 GB VM.
  Options: run it on the laptop worker (S4), or a small own client for the public guest search.
- **relocate.me**: HTML listing pages (robots.txt allows them; `/api/` is disallowed).
- ~~Habr Career~~: S8 (its page JSON). **getmatch, Remowork**: rendered by JavaScript, need the browser worker.
- ~~hh.kz search~~: S8 through the official API (needs your contact in `HH-User-Agent`); when the API
  refuses the VM (403), `params.via: worker` reads the search pages in the laptop worker's browser
  (`scan.web`, ADR 0026). The same path can carry the JavaScript-rendered sites above.

## Tailoring (after S3)

- ~~KB extraction helper~~: done in S7 (`jobpipe kb extract`).
- **Owner's LaTeX templates**: adapt `cv_*_hft.tex` / `cv_*_generic.tex` to the placeholders of
  `templates/cv.tex` and pick the template by `resume_variant`.
- ~~tectonic on the VM~~: installed by `provision.sh` (static binary; 30 GB disk has room for the
  bundle cache). The CV template follows the owner's layout (Projects, Achievements, two-line education).
- **Open technology list in the truth gate**: also treat capitalised product-like words outside `TECH`
  as claims, or compare against the job's tech list (S3 review).
- **Re-label with the full text** before tailoring (labels use a 700-character excerpt).

## Applying (after S4)

- **Mini App** for the approval queue (filter by `needs_human`, approve in a batch).
- ~~Answering a question from Telegram~~: done (`/questions`, ADR 0030; answers saved to the KB).
- **LinkedIn Easy-Apply-only** postings: notification only (ADR 0011); **Workday**: not attempted.
- **Ashby comboboxes** and other custom widgets may need platform-specific fill code.
- **Live selector check**: a weekly dry run per platform that alerts when a selector stops matching.

## Inbox (after S5)

- **hh.kz chat** read in the browser worker (today: hh e-mail notifications are triaged, replies go on hh).
- ~~LinkedIn job-alert e-mails as postings~~: done (source `linkedin_email`, from the plain-text part).
- ~~Answer a placeholder from Telegram~~, ~~calendar slots~~: done in S7 (ADR 0025).
- **Recurring calendar events (RRULE)**: only the first occurrence counts as busy today.
- **WhatsApp Web reader** on the laptop (read-only, no auto-send); ToS/ban risk, so opt-in only.
- **Save a filled placeholder to answers.yaml** (one tap: reuse the answer next time).

## Performance (seen on the VM, 2026-11-27)

The rewrite in Rust (ADR 0049) has its own [plan](plan-rust.md); an item here is worth doing in Python when it is small
or its part is ported late. New, one line: `_close_missing` reads the whole `jobs` table once per board (`substr` on the
key); a key range took a Greenhouse run from 7.1 to 3.1 s of CPU on a laptop (2026-12-22).

- **arbeitnow and visas** (Python bug, copied in Rust so that the two stay comparable; fix both together): jobs of the
  API's first page are stored before the visa listing is read, so they never get the visa note, and because they stay
  "wanted" the run reads API pages to the last one (up to 25 pages, one in 3 s).
- **A cut label answer loses the whole batch** (Python bug, copied in Rust): `services/label.py` looks for `invalid_output`
  in the router's error to label each half on its own, but the router writes "invalid output after repair", so the halves
  are never tried. Only the test raises the expected text. Fix both versions together.
- **Greenhouse memory**: a run over 109 boards peaks at ~336 MB RSS (systemd reports 450M with
  page cache). Most of it is one big board's JSON with `content=true`. Option: list jobs without
  content and fetch descriptions only for postings that pass the title rules and are new.
- **VM memory, next steps (ADR 0040)**: the resident bot is ~330 MB, of which importing aiogram is 163 MB:
  talk to the Bot API with httpx (already a dependency) and drop aiogram (~-140 MB; `bot/app.py`, ~965 lines).
  The 410 MB peak of `collect` is the Greenhouse item above. ~~A watchdog for the laptop's ssh tunnel~~:
  done (ADR 0048).

## Production

- ~~Production checks~~: done in S6 (`jobpipe selfcheck`, ADR 0024). Still open: a daily LLM ping per
  provider inside selfcheck.
- **`uv sync` runs as root during provisioning.** It builds the project from `pyproject.toml`,
  so a build backend from the cloned repo runs as root. Fine while the repo is ours; harden later
  by deploying a pinned commit or signed tag instead of a branch head, and note it in
  `docs/infra.md`.
- ~~Rollback copy during provisioning~~: done in S6 (the old tree stays until `uv sync` passes).

## Doc nits

- ~~ADR 0018 provider_state, architecture provider_state~~: done in S7.

## Tooling

- **Security review workflow** (`anthropics/claude-code-security-review`): needs an Anthropic API
  key (`CLAUDE_API_KEY`), not the subscription token. Worth adding before S4/S5, when code starts
  acting on the owner's behalf.
- **CI failure auto-fix workflow** (`ci-failure-auto-fix.yml` from the claude-code-action
  examples).
- **Stricter review for risky paths** (`pr-review-filtered-paths.yml`) on `adapters/appliers/` and
  `adapters/inbox/`.

## v1.0: self-install for a non-programmer (week of 2026-12-07; full plan: `docs/plan-v1.md`)
- **One machine mode**: collect, LLM, bot and browser worker in one process on the user's computer;
  the VM stays optional for 24/7. Needs an ADR before any code.
- **Installer**: Windows `.exe` (and maybe macOS `.dmg`) that brings Python, Playwright and a browser;
  tray icon (start / pause / settings); self-update.
- **First-run wizard** (local web page, a "Check" button per step): Telegram bot token from
  BotFather, LLM key, Gmail app password, CV upload -> KB draft the user reviews, search
  preferences, signing in to hh / LinkedIn by hand.
- **Settings UI** instead of YAML (policy, filters, sources, answers) and a dashboard of outcomes.
- **Secrets** in the OS store (Credential Manager / Keychain), not a text file. The first N
  applications need Approve; the truth gate, autonomy gate and "no captcha bypass" cannot be
  switched off from the UI.
- **No personal data anywhere in the repo**: audit code, tests, prompts and docs; `config.example/`
  holds empty templates only (no sample CV facts that look like a real person).
