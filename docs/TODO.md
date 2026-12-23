# Later: parked on purpose

Ideas and decisions parked on purpose. Each item becomes an ADR or a sprint task when picked up.

## Further decisions

- **Salary expectation statistics.** Collect salary data per role, level and country (from the
  ranges published in postings we already collect, plus public salary sources) and build a
  reference table. With it, `policy.yaml: sensitive_answers.compensation` could move from `ask`
  to a market-based answer instead of asking the owner every time. Until then: always ask
  (ADR 0016), or `posting_range` for postings that publish a range.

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
- **getmatch, Remowork**: rendered by JavaScript, need the browser worker.
- The path that reads hh.kz search in the laptop worker (`scan.web`, ADR 0026) can carry the JavaScript-rendered sites
  above.

## Tailoring (after S3)

- **Owner's LaTeX templates**: adapt `cv_*_hft.tex` / `cv_*_generic.tex` to the placeholders of
  `templates/cv.tex` and pick the template by `resume_variant`.
- **Open technology list in the truth gate**: also treat capitalised product-like words outside `TECH`
  as claims, or compare against the job's tech list (S3 review).
- **Re-label with the full text** before tailoring (labels use a 700-character excerpt).

## Applying (after S4)

- **Mini App** for the approval queue (filter by `needs_human`, approve in a batch).
- **LinkedIn Easy-Apply-only** postings: notification only (ADR 0011); **Workday**: not attempted.
- **Ashby comboboxes** and other custom widgets may need platform-specific fill code.
- **Live selector check**: a weekly dry run per platform that alerts when a selector stops matching.

## Inbox (after S5)

- **hh.kz chat** read in the browser worker (today: hh e-mail notifications are triaged, replies go on hh).
- **WhatsApp Web reader** on the laptop (read-only, no auto-send); ToS/ban risk, so opt-in only.

## Performance (seen on the VM, 2026-11-27)

The rewrite in Rust (ADR 0049) has its own [plan](plan-rust.md); an item here is worth doing in Python when it is small
or its part is ported late.

- **Greenhouse memory**: a run over 109 boards peaks at ~336 MB RSS (systemd reports 450M with
  page cache). Most of it is one big board's JSON with `content=true`. Option: list jobs without
  content and fetch descriptions only for postings that pass the title rules and are new.
- **VM memory, next steps (ADR 0040)**: the resident bot is ~330 MB, of which importing aiogram is 163 MB:
  talk to the Bot API with httpx (already a dependency) and drop aiogram (~-140 MB; `bot/app.py`, ~965 lines).
  The 410 MB peak of `collect` is the Greenhouse item above.

## Production

- **`uv sync` runs as root during provisioning.** It builds the project from `pyproject.toml`,
  so a build backend from the cloned repo runs as root. Fine while the repo is ours; harden later
  by deploying a pinned commit or signed tag instead of a branch head, and note it in
  `docs/infra.md`.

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
