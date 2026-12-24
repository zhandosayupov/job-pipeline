"""Configuration: YAML files in $JOBPIPE_HOME/config plus secrets.env.

Every file is optional; a missing file means defaults. Secrets never appear in reprs or logs.
"""
from __future__ import annotations

import os
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Literal

import yaml
from pydantic import BaseModel, ConfigDict, Field, model_validator

REPO_ROOT = Path(__file__).resolve().parents[3]


class _Model(BaseModel):
    model_config = ConfigDict(extra="forbid")


# --- settings.yaml -------------------------------------------------------------------


class TelegramCfg(_Model):
    owner_id: int | None = None
    token_env: str = "TELEGRAM_BOT_TOKEN"


class TaskTypeCfg(_Model):
    max_attempts: int = 5
    backoff_base_s: float = 30
    backoff_cap_s: float = 3600


class QueueCfg(_Model):
    # Must exceed runner.hard_timeout_s, or a task still running legitimately could be reclaimed.
    lease_seconds: int = 600
    max_reclaims: int = 3
    default: TaskTypeCfg = TaskTypeCfg()
    types: dict[str, TaskTypeCfg] = Field(default_factory=dict)

    def for_type(self, task_type: str) -> TaskTypeCfg:
        return self.types.get(task_type, self.default)


class RunnerCfg(_Model):
    max_seconds: int = 240        # stop taking new tasks after this
    hard_timeout_s: int = 300     # must equal TimeoutStartSec in ops/systemd/jobpipe-queue.service
    kill_grace_s: float = 8.0


class RetentionCfg(_Model):
    """ADR 0018. Days after which old rows are deleted or compacted to their resolution."""

    tasks_done_days: int = 7
    tasks_dead_days: int = 30
    runs_days: int = 14
    llm_calls_days: int = 35          # rolled up into llm_daily before deletion
    events_days: int = 60             # application/conversation events are kept: they are the funnel
    jobs_compact_days: int = 30       # finished jobs keep only `keep_fields`
    applications_compact_days: int = 180
    side_effects_compact_days: int = 90   # keys are kept forever (idempotency); payload dropped
    messages_compact_days: int = 120      # recruiter mail keeps headers and category; the text goes
    screenshots_days: int = 14            # form screenshots on disk; Telegram keeps the ones it was sent
    keep_fields: dict[str, list[str]] = Field(default_factory=lambda: {
        "job": ["company", "title", "url", "fingerprint", "source"],
        "application": ["company", "title", "url", "platform"],
    })


class BackupCfg(_Model):
    keep: int = 7
    # Optional command run after a backup, with {path} replaced, e.g. an age + gcloud upload script.
    upload_cmd: list[str] | None = None


class HttpCfg(_Model):
    host: str = "127.0.0.1"
    port: int = 8080


class LabelCfg(_Model):
    batch_size: int = 10                 # jobs per LLM request: 20 cut the JSON answer at ~3000 tokens (2026-12)
    max_jobs_per_run: int = 200
    daily_max_jobs: int = 600            # budget guard: labeling stops for the day after this many
    shortlist_threshold: int = 60        # score at or above, and action != skip -> shortlisted
    alert_threshold: int = 80            # instant Telegram card (legacy; the bot now sends one summary)
    todo_min_score: int = 60             # /todo: shortlisted jobs from this score wait for the owner
    protected_min_score: int = 35        # /protected: below this a protected company's job is noise (owner)
    max_cards_per_run: int = 10          # the rest stay on the shortlist (/shortlist, digest)
    # Hard gates after scoring; a job that fails one is skipped whatever its score (protected
    # companies still go to the owner). null = gate off.
    # senior_tracks: a job labeled senior or staff is kept only in these tracks, e.g. [hft].
    senior_tracks: list[str] | None = None
    # min_legal: the label's legal points (0-25) must reach this; 9 drops "unknown" (8), an office in
    # US/CA/AU with no visa word (3) and refused sponsorship (0), and keeps an office in Europe (10).
    min_legal: int | None = None
    # Who the labels are for. Keep personal details here only, never in the repo.
    profile: str = ("Software engineer, about 3 years of C++ and backend experience. Prefers low-latency, "
                    "trading, search, infrastructure and distributed-systems roles.")



class InboxCfg(_Model):
    """S5: Gmail over IMAP (ADR 0010) and recruiter messages from the Telegram userbot."""

    gmail_user: str | None = None          # the mailbox to read; defaults to kb/profile.yaml email
    imap_host: str = "imap.gmail.com"
    first_run_days: int = 14               # the first run reads this far back, never the whole mailbox
    max_per_run: int = 200
    body_chars: int = 6000                 # stored and triaged text per message
    ghosted_after_days: int = 21           # applied with no reply this long -> ghosted
    # Senders whose mail is a job alert (vacancy links become postings), matched on the address or domain.
    alert_senders: list[str] = Field(default_factory=lambda: ["hh.kz", "hh.ru", "jobalerts-noreply@linkedin.com"])
    # Domains of hiring platforms: their mail is always job-related.
    ats_domains: list[str] = Field(default_factory=lambda: [
        "greenhouse.io", "greenhouse-mail.io", "lever.co", "hire.lever.co", "ashbyhq.com", "workablemail.com",
        "smartrecruiters.com", "myworkday.com", "hh.kz", "hh.ru", "linkedin.com", "teamtailor.com",
        "recruitee.com", "breezy.hr", "jobvite.com", "icims.com"])
    ignore_senders: list[str] = Field(default_factory=list)   # never read, e.g. a noisy newsletter


class SelfcheckCfg(_Model):
    """S6: `jobpipe selfcheck` hourly. Limits are hours since the last finished `jobpipe run <x>`."""

    ping_url: str | None = None          # dead-man's switch (e.g. healthchecks.io), pinged when all ok
    task_overdue_min: int = 30
    worker_stale_hours: float = 24       # the laptop sleeps at night; a day without it is worth a word
    source_stale_hours: float = 30
    max_age_hours: dict[str, float] = Field(default_factory=lambda: {
        "queue": 0.5, "collect": 10, "label": 10, "tailor": 10, "inbox": 10, "digest": 26,
        "retention": 26, "backup": 26})


class TailorCfg(_Model):
    per_run: int = 10                    # drafts per `run tailor`
    # The LLM plan (which CV bullets fit the job) costs ~7k tokens a draft; free Groq allows ~200k a day
    # per model. False: the bullets are ranked by overlap with the job (the fallback it used anyway),
    # and only the letter goes to the LLM (~1.5k tokens).
    llm_plan: bool = True


class Settings(_Model):
    timezone: str = "Asia/Almaty"
    telegram: TelegramCfg = TelegramCfg()
    queue: QueueCfg = QueueCfg()
    runner: RunnerCfg = RunnerCfg()
    backup: BackupCfg = BackupCfg()
    retention: RetentionCfg = RetentionCfg()
    label: LabelCfg = LabelCfg()
    tailor: TailorCfg = TailorCfg()
    http: HttpCfg = HttpCfg()
    inbox: InboxCfg = InboxCfg()
    selfcheck: SelfcheckCfg = SelfcheckCfg()
    log_level: str = "INFO"

    @model_validator(mode="after")
    def _lease_outlives_runner(self) -> Settings:
        if self.queue.lease_seconds <= self.runner.hard_timeout_s:
            raise ValueError(
                f"queue.lease_seconds ({self.queue.lease_seconds}) must exceed runner.hard_timeout_s "
                f"({self.runner.hard_timeout_s}), or running tasks get reclaimed"
            )
        if self.runner.max_seconds >= self.runner.hard_timeout_s:
            raise ValueError("runner.max_seconds must be below runner.hard_timeout_s")
        return self


# --- policy.yaml ---------------------------------------------------------------------

Level = Literal["L0", "L1", "L2"]
AnswerMode = Literal["ask", "preapproved", "posting_range", "work_authorization", "salary_rule"]


class PolicyCfg(_Model):
    """Autonomy per action (ADR 0016). L0 notify, L1 draft + owner Approve, L2 act + report."""

    autonomy: dict[str, Level] = Field(default_factory=lambda: {
        "apply": "L2",
        "reply": "L1",
        "email_draft": "L1",
    })
    # Applications per platform per day; reaching it defers the rest to tomorrow.
    daily_caps: dict[str, int] = Field(default_factory=lambda: {"hh": 20, "greenhouse": 10, "lever": 10,
                                                                 "ashby": 10, "generic": 10})
    # Companies that limit applications per candidate: at most `max` in `days` (OpenAI refuses a 6th
    # within 180 days, seen 2026-12-06). Key: the company name, lower case. The best-scored jobs go first.
    company_caps: dict[str, dict[str, int]] = Field(default_factory=lambda: {
        "openai": {"max": 5, "days": 180},
        "ramp": {"max": 2, "days": 60},       # "2 over a span of 60 days" for engineering roles (2026-12-06)
        # "can only process a limited number of applications per candidate within a 180-day period" (e-mails
        # 2026-12-06, after 59 sent; the number is not given)
        "anthropic": {"max": 5, "days": 180},
        # every other company: Supabase, ClickHouse and Canonical got 21-29 each before any cap (2026-12-07)
        "default": {"max": 5, "days": 180},
    })
    # Messages touching these never go out without Approve, whatever the configured level.
    sensitive_topics: list[str] = Field(default_factory=lambda: [
        "compensation", "start_date", "notice_period", "visa", "citizenship", "reason_for_leaving",
        "references", "interview_scheduling", "offer",
    ])
    # How an application form answers each sensitive topic. Modes:
    #   ask                 always an approval card
    #   preapproved         verbatim entry from kb/answers.yaml, else a card
    #   posting_range       derive from the salary range the employer published, else a card
    #   work_authorization  derived from work_authorized_countries and the job's country
    #                       (sponsorship asked everywhere else), unknown country = card
    sensitive_answers: dict[str, AnswerMode] = Field(default_factory=lambda: {
        "compensation": "ask",
        "visa": "work_authorization",
        "citizenship": "work_authorization",
        "default": "preapproved",
    })
    # Where the owner may work without sponsorship: Kazakhstan, and the EAEU states, whose
    # citizens need no work permit in each other's countries.
    work_authorized_countries: list[str] = Field(default_factory=lambda: ["KZ", "AM", "KG", "BY", "RU"])
    # A form asks about experience the KB does not hold (a tool, a domain): "ask" leaves it to the owner,
    # "no" answers No/None (ADR 0033). The KB is the source of claims; "no" assumes it is complete.
    absent_experience: str = "ask"
    # «🤖 LLM» on a question: after this many failed LLM answers the button is not offered again.
    question_llm_max_fails: int = 2
    # sensitive_answers.compensation: salary_rule: the upper bound of the posting's own range, in its currency
    # (owner, 2026-12-23). This floor (owner, 2026-12-05) only when the posting names no salary. In
    # salary_market_countries a posting without a range is asked (no market figure is made up).
    salary_floor_usd_year: int = 200_000
    salary_market_countries: list[str] = Field(default_factory=lambda: ["KZ"])
    # What to answer instead of the floor for a job in this country whose posting names no salary, as written:
    # {"DE": "90,000 EUR per year"} (ADR 0058).
    salary_by_country: dict[str, str] = Field(default_factory=dict)
    # Shortlisted jobs scoring at least this (label score 0-100) on an auto-apply platform, at a
    # company that is not protected, go to work and get their CV approved without the owner's tap.
    # The submit itself still goes through decide_apply() (dry run, caps, truth gate). None = off.
    auto_approve_min_score: int | None = None
    auto_approve_per_run: int = 10        # new applications per tailor run (LLM quota)
    # A visa question for a job whose country is unknown: "ask" (a card) or "needs_sponsorship"
    # (answer as for a country outside work_authorized_countries). Questions naming a country decide alone.
    visa_when_country_unknown: Literal["ask", "needs_sponsorship"] = "ask"
    # Another application to the same company and a similar role: "ask" (a card) or "allow".
    similar_roles: Literal["ask", "allow"] = "ask"
    # A submit whose outcome is unknown (the worker vanished, no confirmation seen): "ask" the owner, or
    # "retry" it once (fill and submit again; at worst a duplicate application).
    interrupted_submits: Literal["ask", "retry"] = "ask"
    # A site where this many applications in a row failed for the same reason of the site's own (its captcha, its
    # sign-in, a broken page) gets no new ones for a day after the last failure. null = off.
    pause_site_after_failures: int | None = 5
    # With apply at L2, an application that cannot go out alone (a required question without an answer)
    # waits quietly for /questions instead of an «Отправить / Не отправлять» card.
    approval_cards: bool = True
    # Messages (not applications) may be raised to L2 only after this many clean approvals.
    l2_min_clean_approvals: int = 20
    # S4: an application goes to the browser only after the owner approved its CV and letter (S3 card).
    require_cv_approval: bool = True
    # Platforms jobpipe may apply on; others get a "apply manually" note with the link.
    apply_platforms: list[str] = Field(default_factory=lambda: [
        "greenhouse", "lever", "ashby", "hh", "generic", "email"])


# --- llm.yaml ------------------------------------------------------------------------


class LLMModel(_Model):
    """One model of a provider. Limits left empty fall back to the provider's."""

    id: str
    enabled: bool = True
    rpm: int | None = None
    rpd: int | None = None
    tpm: int | None = None
    tpd: int | None = None
    timeout_s: float | None = None


class LLMProvider(_Model):
    """A provider and its models, tried in order. Either `models` (preferred) or a single `model`.
    Quotas, cooldowns and the breaker are kept per model: free tiers limit each model separately."""

    kind: Literal["openai_compat"] = "openai_compat"
    base_url: str
    key_env: str
    model: str | None = None
    models: list[LLMModel] = Field(default_factory=list)
    # "model": each model has its own quota (its own limits). "provider": one quota shared by all
    # models, counted against the provider-level limits (when the provider limits the whole key).
    quota_scope: Literal["model", "provider"] = "model"
    enabled: bool = True
    rpm: int | None = None
    rpd: int | None = None
    tpm: int | None = None
    tpd: int | None = None
    day_reset_tz: str = "UTC"
    trains_on_data: bool = False
    timeout_s: float = 60
    json_mode: bool = True

    @model_validator(mode="after")
    def _one_way_to_name_models(self) -> LLMProvider:
        if bool(self.model) == bool(self.models):
            raise ValueError("set exactly one of `model` or `models`")
        return self

    def resolved_models(self) -> list[LLMModel]:
        """Models in order, with provider-level limits filled in where a model sets none."""
        base = self.models or [LLMModel(id=self.model or "")]
        out = []
        for m in base:
            out.append(m.model_copy(update={
                "rpm": m.rpm if m.rpm is not None else self.rpm,
                "rpd": m.rpd if m.rpd is not None else self.rpd,
                "tpm": m.tpm if m.tpm is not None else self.tpm,
                "tpd": m.tpd if m.tpd is not None else self.tpd,
                "timeout_s": m.timeout_s if m.timeout_s is not None else self.timeout_s,
            }))
        return out


class LLMTask(_Model):
    # Entries are "provider" (all its models, in order) or "provider/model-id" (just that one).
    chain: list[str]
    prompt_version: str = "v1"
    temperature: float = 0.2
    max_tokens: int = 1024


class LLMConfig(_Model):
    providers: dict[str, LLMProvider] = Field(default_factory=dict)
    tasks: dict[str, LLMTask] = Field(default_factory=dict)
    pii_redaction: Literal["required", "off"] = "required"
    personal_on_training_providers: bool = False
    breaker_threshold: int = 3
    breaker_minutes: float = 15
    default_cooldown_s: float = 60
    retry_backoff_s: float = 2.0
    # Personal values replaced by placeholders before LLM calls marked personal (ADR 0008).
    pii_values: dict[str, list[str]] = Field(default_factory=dict)

    @model_validator(mode="after")
    def _chains_name_known_targets(self) -> LLMConfig:
        """A typo in a chain should fail at startup, not show up later as a skipped target."""
        problems = []
        for task, t in self.tasks.items():
            for entry in t.chain:
                pname, _, model_id = entry.partition("/")
                provider = self.providers.get(pname)
                if provider is None:
                    problems.append(f"tasks.{task}.chain: unknown provider {pname!r}")
                elif model_id and model_id not in {m.id for m in provider.resolved_models()}:
                    problems.append(f"tasks.{task}.chain: provider {pname!r} has no model {model_id!r}")
        if problems:
            raise ValueError("; ".join(problems))
        return self


# --- sources.yaml, companies.yaml, filters.yaml (S1) ----------------------------------


class SourceCfg(_Model):
    enabled: bool = False
    tier: int = 1
    # Which version collects it on the timer: `rust` leaves it to `jobpipe-rs run collect` (ADR 0050). It stays
    # enabled, so the self-check keeps watching its runs.
    engine: Literal["python", "rust"] = "python"
    params: dict[str, Any] = Field(default_factory=dict)


class SourcesHttpCfg(_Model):
    user_agent: str = "jobpipe/0.1 (+https://github.com/zhandosayupov/job-pipeline)"
    min_interval_s: float = 1.0      # per host
    # per-host overrides (seconds between requests); arbeitnow rate-limits deep paging
    host_intervals: dict[str, float] = Field(default_factory=lambda: {"www.arbeitnow.com": 3.0})
    timeout_s: float = 30
    respect_robots: bool = True


class SourcesCfg(_Model):
    sources: dict[str, SourceCfg] = Field(default_factory=dict)
    http: SourcesHttpCfg = SourcesHttpCfg()
    health_alert_after: int = 3      # consecutive non-ok runs before a Telegram alert
    digest_max_items: int = 40       # the rest is counted, not listed


class CompanyCfg(_Model):
    name: str
    ats: Literal["greenhouse", "ashby", "lever", "workable"]
    token: str
    priority: int = 2
    enabled: bool = True


class CompaniesCfg(_Model):
    companies: list[CompanyCfg] = Field(default_factory=list)


class FiltersCfg(_Model):
    """Keyword lists, EN + RU. Plain entries match whole words, case-insensitive; `re:` is a regex."""

    title_include: list[str] = Field(default_factory=list)
    title_exclude: list[str] = Field(default_factory=list)
    title_exclude_exceptions: list[str] = Field(default_factory=list)
    text_exclude: list[str] = Field(default_factory=list)
    onsite_excluded_locations: list[str] = Field(default_factory=list)
    # A posting that requires more years of experience than this is dropped (rule too_many_years)
    # unless its title or company matches years_exceptions. null = no limit. The years are read
    # from the full description ("5+ years of C++", "опыт от 5 лет"); a posting that names none passes.
    max_required_years: int | None = None
    years_exceptions: list[str] = Field(default_factory=list)


# --- protected.yaml, label settings (S2) -----------------------------------------------


class ProtectedEntry(_Model):
    """A company that never gets automatic actions (spec §11)."""

    name: str
    aliases: list[str] = Field(default_factory=list)
    domains: list[str] = Field(default_factory=list)       # careers/ATS hosts, e.g. imc.com
    ats_tokens: list[str] = Field(default_factory=list)    # board tokens, e.g. imc, optiverprivate
    reason: Literal["target_tier1", "active_process", "cooldown", "manual"] = "manual"
    until: str | None = None                                # YYYY-MM-DD; after it the entry is ignored


class ProtectedCfg(_Model):
    companies: list[ProtectedEntry] = Field(default_factory=list)


# --- secrets -------------------------------------------------------------------------


class Secrets:
    """Key/value secrets. Never printed: repr shows only the key names."""

    def __init__(self, values: dict[str, str]):
        self._values = {k: v for k, v in values.items() if v}

    def get(self, key: str) -> str | None:
        return self._values.get(key)

    def values(self) -> list[str]:
        return list(self._values.values())

    def __contains__(self, key: str) -> bool:
        return key in self._values

    def __repr__(self) -> str:
        return f"Secrets(keys={sorted(self._values)})"


def parse_env_file(text: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        if line.startswith("export "):
            line = line[7:]
        key, _, value = line.partition("=")
        value = value.strip()
        if len(value) >= 2 and value[0] == value[-1] and value[0] in "'\"":
            value = value[1:-1]
        out[key.strip()] = value
    return out


# --- paths and loading ---------------------------------------------------------------


@dataclass(frozen=True)
class Paths:
    home: Path
    config_dir: Path
    data_dir: Path
    db_path: Path
    prompts_dir: Path
    secrets_file: Path


@dataclass
class AppConfig:
    paths: Paths
    settings: Settings
    llm: LLMConfig
    secrets: Secrets
    policy: PolicyCfg = field(default_factory=PolicyCfg)
    sources: SourcesCfg = field(default_factory=SourcesCfg)
    companies: CompaniesCfg = field(default_factory=CompaniesCfg)
    filters: FiltersCfg = field(default_factory=FiltersCfg)
    protected: ProtectedCfg = field(default_factory=ProtectedCfg)


def resolve_paths(home: Path | None = None) -> Paths:
    home = Path(home or os.environ.get("JOBPIPE_HOME") or Path.home() / ".jobpipe").expanduser()
    secrets = os.environ.get("JOBPIPE_SECRETS")
    if secrets:
        secrets_file = Path(secrets)
    elif Path("/etc/jobpipe/secrets.env").exists():
        secrets_file = Path("/etc/jobpipe/secrets.env")
    else:
        secrets_file = home / "secrets.env"
    prompts = Path(os.environ.get("JOBPIPE_PROMPTS") or REPO_ROOT / "prompts")
    data = home / "data"
    return Paths(
        home=home,
        config_dir=home / "config",
        data_dir=data,
        db_path=data / "jobpipe.db",
        prompts_dir=prompts,
        secrets_file=secrets_file,
    )


def _read_yaml(path: Path) -> dict:
    if not path.exists():
        return {}
    data = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
    if not isinstance(data, dict):
        raise ValueError(f"{path}: top level must be a mapping")
    return data


def load_config(home: Path | None = None, env: dict[str, str] | None = None) -> AppConfig:
    paths = resolve_paths(home)
    settings = Settings.model_validate(_read_yaml(paths.config_dir / "settings.yaml"))
    llm = LLMConfig.model_validate(_read_yaml(paths.config_dir / "llm.yaml"))
    policy = PolicyCfg.model_validate(_read_yaml(paths.config_dir / "policy.yaml"))
    sources = SourcesCfg.model_validate(_read_yaml(paths.config_dir / "sources.yaml"))
    companies = CompaniesCfg.model_validate(_read_yaml(paths.config_dir / "companies.yaml"))
    filters = FiltersCfg.model_validate(_read_yaml(paths.config_dir / "filters.yaml"))
    protected = ProtectedCfg.model_validate(_read_yaml(paths.config_dir / "protected.yaml"))
    values: dict[str, str] = {}
    if paths.secrets_file.exists():
        values.update(parse_env_file(paths.secrets_file.read_text(encoding="utf-8")))
    environ = os.environ if env is None else env
    wanted = {settings.telegram.token_env, "WORKER_TOKEN", "GMAIL_APP_PASSWORD", "CALENDAR_ICS_URL",
              *(p.key_env for p in llm.providers.values())}
    for key in wanted:
        if environ.get(key):
            values[key] = environ[key]
    return AppConfig(paths=paths, settings=settings, llm=llm, secrets=Secrets(values), policy=policy,
                     sources=sources, companies=companies, filters=filters, protected=protected)
