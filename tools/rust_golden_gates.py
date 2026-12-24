"""Golden answers of the safety gates and the form answers (truth, policy, derive, forms) for the Rust version.

    uv run python tools/rust_golden_gates.py            # rewrite tests/fixtures/rust_golden_gates.json
    uv run python tools/rust_golden_gates.py --cases 3000 --out /tmp/big.json    # a larger run, not for the repo

Every case of the Python tests, then seeded random mixes. `rust/crates/jobpipe-apply/tests/golden_gates.rs` checks
them; see tools/rust_golden.py. "error" is where Python raises. All people, firms and texts are made up.
"""
from __future__ import annotations

import argparse
import datetime
import random
import sys
from collections.abc import Callable
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import yaml
from pydantic import ValidationError
from rust_golden import dump

from jobpipe.config.settings import PolicyCfg
from jobpipe.services import derive, forms, policy, truth
from jobpipe.services.forms import FormField
from jobpipe.services.kb import KnowledgeBase, Role
from jobpipe.worker.scan import scan_form

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden_gates.json"
FORMS = REPO / "tests" / "fixtures" / "forms"
SEED = 20261224
DAYS = ["2026-12-23", "2026-12-05", "2024-01-31", "2028-02-28", "2026-12-28"]


class _Day(datetime.date):
    fixed = datetime.date(2026, 12, 23)

    @classmethod
    def today(cls):
        return cls.fixed


@contextmanager
def _calendar():
    """The modules import `date` where they use it, so its `today()` can be set from here."""
    real = datetime.date
    datetime.date = _Day        # type: ignore[misc]
    try:
        yield
    finally:
        datetime.date = real    # type: ignore[misc]


def _on(day: str, fn: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
    _Day.fixed = datetime.datetime.strptime(day, "%Y-%m-%d").date()
    try:
        return fn(*args, **kwargs)
    except (ValueError, IndexError):
        return "error"


# --- knowledge bases and policies ----------------------------------------------------------------------------------


def _example_kb() -> dict:
    kb = REPO / "config.example" / "kb"
    y = lambda name: yaml.safe_load((kb / f"{name}.yaml").read_text(encoding="utf-8"))  # noqa: E731
    return {"profile": y("profile"), **y("facts"), **y("answers")}


def _answers(*pairs: tuple[str, str], base: list | None = None) -> list[dict]:
    return [*(base or []), *({"topic": "form", "question_patterns": [p], "answer": a} for p, a in pairs)]


RTW = ["I'm a citizen or have permanent residency", "I have a visa which gives me temporary right to work",
       "I'd need Monzo to sponsor my visa to work in this location"]


def _kbs() -> list[dict]:
    """The example, and the ones the Python tests make of it; then other people."""
    ex = _example_kb()
    saved = ex["answers"]
    projects = {**ex, "roles": [*ex["roles"], {"id": "ob", "kind": "project", "employer": "OrderBook", "start": "2026",
                                               "link": "https://github.com/alex-example/ob"}],
                "profile": {**ex["profile"], "education": [
                    {"institution": "Example University", "degree": "Bachelor of Science in CS", "start": "2020-08",
                     "end": "2025-06", "location": "Almaty", "notes": ["Coursework: Algorithms, top 5%"]},
                    {"institution": "Night School"}]}}
    bare = {"profile": {"name": "Mononym"}}
    other = {
        "profile": {"name": "Ада  Ивановна Тест", "headline": "Lead Data Engineer", "email": "", "phone": "+1 555 0100",
                    "location": "London , United Kingdom", "citizenship": " American ", "languages": ["English"],
                    "links": {"linkedin": "https://linkedin.example/ada", "site": "", "website": "https://ada.example"},
                    "education": ["M.S. Mathematics, 2011; магистр"],
                    "skills": {"languages": ["Python", "Rust", "c++"], "cloud": ["K8s", "Google Cloud", "Node"]}},
        "roles": [{"id": "a", "employer": "Grafana Labs", "title": "Senior Data Engineer", "start": "2015",
                   "end": "2018"},
                  {"id": "b", "employer": "Ёлка и Ко", "title": "", "start": "2018-03", "end": "2024-11"},
                  {"id": "c", "employer": "Side", "kind": "project", "start": "2010", "link": ""},
                  {"id": "d", "employer": "IMC", "title": "Staff Engineer", "start": "2015", "end": "2016-02"}],
        "facts": [{"id": "f1", "statement": "Cut costs 4,5 раза and saved 1.5 million a year", "tech": ["Terraform"]},
                  {"id": "f2", "statement": "Served 200k users and 10x traffic in 2017",
                   "phrasings": ["200 thousand users"],
                   "role": "a", "tech": ["Kafka", "Redis"]}],
        "answers": [
            {"topic": "remote", "question_patterns": ["remote work"], "answer": "Remote, hybrid or on-site: all fine."},
            {"topic": "notice_period", "question_patterns": ["notice period", "start"],
             "answer": "Immediately. I have no notice period.", "answer_ru": "Сразу"},
            {"topic": "salary", "question_patterns": ["salary", "compensation"], "answer": "85k EUR", "answer_ru": ""},
            {"topic": "years", "question_patterns": ["8\\+ years"], "answer": "No"},
            {"topic": "form", "question_patterns": ["^why", "hear about", "linkedin"], "answer": ""}]}
    sick = {**other, "roles": [{"id": "a", "employer": "X", "start": "2020-07", "end": "2021-7"}], "facts": []}
    days = {**other, "roles": [{"id": "a", "employer": "Acme", "title": "Dev", "start": "2020-07-15",
                                "end": "2021-12-05"},
                               {"id": "b", "employer": "Beta", "start": "2021", "end": "2023-01"}], "facts": []}
    return [
        ex, projects, bare, other, sick, days,
        {**ex, "answers": _answers((r"^do\s+you\s+require\s+visa\s+sponsorship\?$", "Yes"), base=saved)},
        {**ex, "answers": _answers(("right to work status", RTW[2]), ("legally authorized", "Yes"), base=saved)},
        {**ex, "answers": _answers(
            (r"^do\s+you\s+have\s+8\+\s+years\s+of\s+experience\s+in\s+a\s+technical", "No"), base=saved)},
        {**ex, "answers": _answers(("notice period", "Immediately. I have no notice period."))},
    ]


POLICIES: list[dict] = [
    {},
    {"visa_when_country_unknown": "needs_sponsorship", "similar_roles": "allow", "absent_experience": "no"},
    {"sensitive_answers": {"compensation": "salary_rule"}, "salary_floor_usd_year": 200000,
     "salary_market_countries": []},
    {"sensitive_answers": {"compensation": "salary_rule", "visa": "ask", "default": "work_authorization"},
     "daily_caps": {}, "salary_floor_usd_year": 95000,
     "salary_by_country": {"us": " 150,000 USD per year ", "KZ": "1 KZT per year", "DE": "",
                           "GB": "130,000 GBP per year"}},
    {"sensitive_answers": {"compensation": "posting_range", "default": "preapproved"}, "autonomy": {"reply": "L2"},
     "work_authorized_countries": ["de", "NL"]},
    {"sensitive_answers": {"notice_period": "preapproved"}, "autonomy": {"apply": "L1", "reply": "L0"},
     "daily_caps": {"hh": 0, "generic": 3}},
    {"sensitive_answers": {"default": "ask", "visa": "work_authorization", "citizenship": "posting_range"},
     "sensitive_topics": ["visa", "offer", "citizenship", "relocation"], "autonomy": {"apply": "L0", "reply": "L2"},
     "work_authorized_countries": []},
]

# --- texts ---------------------------------------------------------------------------------------------------------

JOB = "We run Go services on Kubernetes with Grafana and Terraform. Rated 4.5 by our customers."
GAPS_JOB = "Rust, Java, Scala, AWS, Azure, GCP, TypeScript, Redis and Node.js. We are a Rust team at Grafana Labs."
GAPS = (["Grafana Labs", "Senior Rust Developer"], GAPS_JOB)
# (allowed text, posting) -> the texts the Python tests check with them
TRUTH_TESTS: list[tuple[list[str], str, list[str]]] = [
    (["IMC", "C++ Engineer"], "", [
        "At SearchCo I cut ranking p99 latency by 35% and built an indexer for 2 billion documents a day.",
        "I improved throughput by 50% using Rust.",
        "I have not used Rust in production yet, but I am keen to learn it.",
        "I worked at Google as a Senior Engineer.",
        "I hold a PhD from 2015.",
        "I hold a B.Sc. in Computer Science (2023).",
        "I am excited about the C++ Engineer role at IMC.",
        "I bring 12 years of experience.",
    ]),
    ([], "", [
        "I have never doubted my Rust expertise.",
        "I built low-latency systems in Rust, not Python.",
        "I have not used Rust in production yet.",
        "I have no production experience with Rust.",
        "Я не работал с Rust, но быстро учусь.",
        "I built services in Golang.",
        "I built it in Go.",
        "4.5x faster", "в 4,5 раза быстрее", "4,5\u2011раз", "4.5 times faster",
    ]),
    ([], JOB, [
        "Your team runs Grafana and Terraform at scale.",
        "I would like to improve your Terraform setup.",
        "I have used Terraform in production.",
        "I used Terraform, which your team uses.",
        "Your product is rated 4.5 by customers.",
        "I improved latency 4.5x.",
    ]),
    (*GAPS, [
        "I have not used Kubernetes or major cloud providers like AWS, Azure, or GCP in production yet, but I am keen.",
        "I have not used TypeScript, Node.js, Postgres, or AWS in production yet.",
        "I have not used message brokers such as RabbitMQ or Kafka, nor have I worked with MongoDB or Redis.",
        "Я не использовал FastAPI в продакшене.",
        "Я не имею коммерческого опыта работы с Java, Spring Boot, Vue.js или React, это ключевое.",
        "My C++ background aligns with your requirement for Java, Scala, or C++.",
        "I am eager to bring my C++ experience to a Rust-centric team.",
        "I am applying for the Senior Engineer role at Grafana Labs.",
        "I have not used Ruby on Rails or Java in production yet.",
        "У меня нет коммерческого опыта работы с Terraform, а также с Node.js и TypeScript.",
        "I am eager to bring my C++ experience to a Rust\u2011centric team.",
        "I labeled queries with large language models.",
        "I have not used Java, but Rust is my daily tool.",
        "I have not used AWS, working with GCP every day.",
        "I have no experience with Terraform because my team runs everything on Azure.",
        "As a Rust developer I ship every day.",
        "В предоставленных фактах нет информации о работе с Java.",
    ]),
    (["ITK", "Junior Java Developer"], "", [
        "Меня заинтересовала позиция Junior Java Developer в ITK.",
        "I am applying for the Junior Java Developer position.",
        "As a Java developer I would fit.",
    ]),
]
ABOUT = [([], ""), ([], JOB), GAPS, (["ITK", "Junior Java Developer"], ""), (["IMC", "C++ Engineer"], JOB),
         (["C++", "the Go Developer, Go-based"], GAPS_JOB),
         (["  Spring (AI) ", "Rust/C++ Engineer (R&D)", "35 people"], JOB),
         (["Ёлка", "Разработчик C++", "", "2019"], "Kafka, 4.5 млн пользователей, 100k RPS и Java")]
STARTS = [
    "I", "I'm", "I\u2019ve", "my", "me", "We", "Your team", "your", "Their", "The team's", "the role's", "ваша", "Я",
    "мой", "Мне", "Меня", "the", "a", "an", "this", "In", "As a", "as an", "I am a", "I'm a", "currently a", "And",
    "The", "Мы",
]
GAP_BITS = [
    "have not used", "haven't used", "have not yet worked with", "didn't written", "never used", "never worked in",
    "nor have I used", "no experience with", "no production experience in", "no hands-on experience with",
    "yet to learn", "currently learning", "new to", "не работал с", "не использовала", "нет опыта работы с",
    "не имею коммерческого опыта в", "не могу похвастаться", "изучаю", "not", "never", "no", "learning", "NOT USED",
]
LISTED = [
    "or", "and", "like", "such as", "e.g.", "in production", "yet", "but", "because", "while", "или", "и", "а также",
    "но", "major cloud providers", "message brokers", "frameworks", "distributed", "working with", "every day", "also",
    "so", "in-house", "go-to", "tools", "it", "which", "baſes", "ﬁle", "daily",
]
CLAIMS = [
    "worked at", "while at Google", "my time at SearchCo", "years at Example State", "interned at Beta-X Co.",
    "работал в Яндекс", "работаю в Ёлка", "Работала в Acme", "work at IMC.", "working at Grafana Labs in London",
    "as a Senior Engineer", "as a Senior Data Engineer", "I'm a Staff Engineer", "currently a Lead Data Engineer",
    "I am a Senior", "as an Head of Data", "I am a Principal C++/Go", "Senior Engineer", "Staff Data Engineer", "Lead",
    "Senior Staff Engineer (C++)", "Software Engineer", "Principal", "PhD", "Ph.D.", "B.Sc.", "BSc", "b.s.", "Master",
    "магистра", "бакалавр", "кандидат наук", "MBA", "M.S. degree", "provided facts", "предоставленных фактов",
    "as an AI", "as a language model", "As an AIx", "role", "position", "vacancy", "the position of", "role of",
    "позицию", "вакансия", "роль", "team", "stack", "codebase", "-centric team", "-based stack", "developer",
    "Developer role", "engineer", "разработчика", "setup", "requirement for",
]
NUMBERS = [
    "35%", "50 %", "4.5x", "4,5 раза", "4.5 times", "4,5\u2011раз", "10x", "10×", "2B", "2 billion", "2bn", "200k",
    "200 thousand", "200 тыс", "1.5M", "1.5 million", "1,5 млн", "3", "7", "12", "100", "100500", "p99", "24/7",
    "3.14.15", "2019", "2017", "2023", "2015", "1987", "2050", "2 years", "3+ years of experience", "3.5 years",
    "4 года опыта", "10 лет", "1 yr", "4,5 лет", "5", "٣٥%", "٣ years", "v2", "2x2", "1-2", "0.5", "00", "8 крат",
    "8 кратного", "3 разных", "12th", "6k RPS", "1.0x", "1 x", "9m", "C++20", "$120,000", "2.0", "2,000",
    "\u0663\u0665 %",
]
TECHS = [
    *truth.TECH, *truth.ALIASES, "go", "c", "r", "GO", "Vue.js", "Rust\u2011centric", "Rust-based", "React/Angular",
    "C++/C#", "Go,", "Kafka;", "(AWS)", "Java-разработчик", "Kafka", "\u212aafka", "Ruſt", "L\u0130nux", "Ansıble",
    "Tokio", "my.Rust", "Rust.", "Go.", "GitHub", "Spring Boot", "Ruby on Rails", "Rust\u0301", "Redis+", "x_Go",
    "SQL", "Git",
]
GLUE = [
    " ", " ", " ", " ", " ", " ", " ", ", ", ", ", ". ", ".\n", "\n", "! ", " - ", "-", "/", ": ", "; ", "  ",
    "\u00a0", ".", " (", ") ", "\u2010", "\u203f", "\u2009",
]


def _text(rng: random.Random) -> str:
    bits = [STARTS, GAP_BITS, LISTED, CLAIMS, NUMBERS, TECHS, TECHS, TECHS]
    out = [rng.choice(STARTS), " "]
    for _ in range(rng.randint(2, 14)):
        out += [rng.choice(rng.choice(bits)), rng.choice(GLUE)]
    return "".join(out)


def _claims(kb: KnowledgeBase, allowed: list[str], job: str, text: str) -> list:
    rep = truth.TruthGate(kb, allowed_extra=allowed, job_text=job).check(text)
    assert rep.ok is not any(not c.ok for c in rep.claims)
    return [[c.kind, c.text, c.ok, c.fact_id] for c in rep.claims]


# --- questions -----------------------------------------------------------------------------------------------------

YN = ["Yes", "No"]
# (label, kind, options, company, source, policy): every case of tests/test_derive.py and tests/test_questions.py
DERIVE_TESTS: list[tuple[str, str, list[str], str, str, int]] = [
    ("What gender identity do you most closely identify with?", "combobox",
     ["Female", "Male", "I don't wish to answer"], "", "", 0),
    ("Have you ever worked for Figma before?", "combobox", YN, "Figma", "", 0),
    ("Have you ever worked for Example State University before?", "combobox", YN, "Example State University", "", 0),
    ("Have you worked at SearchCo before?", "combobox", YN, "", "", 0),
    ("I Acknowledge", "checkbox", [], "", "", 0),
    ("Please confirm that the information provided is true and complete.", "combobox", YN, "", "", 0),
    ("Do you reside in any of the following countries: Cuba, Iran, North Korea?", "combobox", YN, "", "", 0),
    ("Do you have the right to reside and work in the European Union, including UK?", "combobox",
     ["Yes, both", "No, I have no right"], "", "", 0),
    ("Which country are you currently based in?", "combobox", ["United Kingdom", "France", "Other"], "", "", 0),
    ("How did you hear about this position?", "radio", ["Friend", "LinkedIn", "Other"], "", "linkedin_email", 0),
    ("Do you have experience in Molecular Design?", "combobox", YN, "", "", 0),
    ("Do you have experience in Molecular Design?", "combobox", YN, "", "", 1),
    ("Why do you want to join us?", "textarea", [], "", "", 0),
    ("Phone", "radio", ["Yes - I consent to receiving SMS text messages",
                        "No - I do not consent to receiving SMS text messages"], "", "", 0),
    ("Capco Job Candidate Privacy Notice Acknowledgement", "combobox", ["Acknowledge"], "", "", 0),
    ("Accept GDPR Notice", "checkbox", [], "", "", 0),
    ("Do you accept a relocation package?", "combobox", YN, "", "", 0),
    ("May we share your data with our partners? See our privacy policy for details.", "radio", YN, "", "", 0),
    ("If located in the US, in what city and state do you reside?", "text", [], "", "", 0),
    ("Who is your current or previous employer?", "text", [], "", "", 0),
    ("Do you opt-in to receive WhatsApp messages from Stripe Recruiting?", "radio", YN, "", "", 0),
    ("Pronouns", "text", [], "", "", 0),
]
LABELS = [
    "What is your current salary?", "Current total compensation", "Текущая зарплата", "Expected salary (EUR)",
    "What is your salary currently?", "What salary are you currently looking for?", "Your pay at the moment",
    "Expected annual salary, $", "Monthly salary in CAD", "Annual salary in the local currency", "Salary per hour",
    *dict.fromkeys(c[0] for c in DERIVE_TESTS), "First Name *", "Last Name", "First and Last Name", "Full name",
    "Preferred Full Name", "Legal name", "Name (first)", "Name", "Vor- und Nachname", "Telefonnummer", "Vorname",
    "Nachname", "Volledige naam", "Telefoonnummer", "Voornaam", "Achternaam", "Prénom", "Nom de famille", "Téléphone",
    "Имя", "Фамилия", "ФИО", "Имя и фамилия", "Электронная почта", "Email", "E-mail address", "Phone", "Mobile number",
    "LinkedIn profile", "GitHub URL", "Website", "Portfolio", "Location", "Current location", "City",
    "Where are you located?", "Country", "Country of residence", "Страна", "Город проживания", "Passport Country",
    "Citizenship", "What is your nationality?", "Is your citizenship Kazakhstan?", "Гражданство",
    "Are you a US person?", "Are you a U.S. citizen?", "Are you a permanent resident?", "Language skills",
    "What languages do you speak?", "Which languages do you know?", "Языки", "Which programming languages do you use?",
    "Tech stack", "Select your coding languages", "Open source projects", "Link to your code",
    "Where do you plan to work from?", "Payroll location", "Where will you be based?",
    "How many years of experience do you have?", "Total years of professional software engineering experience",
    "Сколько лет опыта работы у вас?", "How many years with AWS do you have?",
    "How many years of Java experience do you have?", "How many years with Rust do you have (production level)?",
    "Years of experience in backend development", "Years of experience", "Years of professional experience ²",
    "Do you have 5+ years of experience with Python?",
    "Do you have 8+ years of experience in a technical, customer facing role?", "Опыт работы (лет)",
    "Do you have experience with C++?", "Do you have experience with C++ or Python?",
    "Do you have experience with Python and Rust?", "Do you have experience with C++ and Tokio?",
    "Do you have experience with Linux and low-level debugging?", "Have you worked with Erlang in production?",
    "Have you used Kafka, Terraform/Redis or K8s?", "Are you familiar with gRPC?", "Have you built C# services",
    "Rate your experience with SQL", "Which best describes your experience with ML?",
    "Will you require sponsorship to work in the US or Canada?", "Do you require visa sponsorship?",
    "Will you now or in the future require sponsorship for employment visa status?", "Нужна ли вам виза?",
    "Вам нужна рабочая виза?", "Are you legally authorized to work in the United Kingdom?",
    "Are you legally authorized to work in the Netherlands?",
    "Please confirm your Right to Work status in the location where this job is advertised.", "Visa status",
    "Есть ли разрешение на работу в Kazakhstan?", "Do you have the right to work in Germany, Ireland or the UAE?",
    "Are you eligible to work in Singapore?", "Will you need us to sponsor a work permit in America?",
    "Salary expectations", "What are your salary expectations?", "Desired annual salary (USD)",
    "Expected monthly salary, USD", "Salary expectations (EUR)", "Annual salary in the local currency",
    "Hourly rate expectation, salary", "Зарплатные ожидания", "Желаемая зарплата в месяц", "Current compensation ($)",
    "Gehaltsvorstellung salary monatlich", "Expected total compensation", "What is your notice period?",
    "Notice Period (months)", "Notice period in weeks", "When can you start?", "Earliest start date",
    "When can you start a new role?", "Start of work, exact date", "Когда сможете выйти на работу?", "Availability",
    "Reason for leaving", "Why do you want to leave your job?", "Причина ухода", "References", "Рекомендации",
    "Referee contact", "Are you open to relocation for this role?", "Willing to relocate?", "Готовы к переезду?",
    "Relocation", "Are you willing to work four days per week in our San Francisco office?",
    "Are you able to work on-site?", "Are you currently based in the Bay Area?", "Do you live in Almaty?",
    "Are you located in Kazakhstan ?", "Do you reside in the UK?", "Can you work in person?",
    "Is 3 days in the office fine?", "Resume/CV", "Lebenslauf", "Anschreiben", "Cover letter", "CV", "Резюме",
    "Сопроводительное письмо", "Why Acme?", "Why Anthropic", "Why are you interested in us?", "What excites you?",
    "Motivation", "Почему вы хотите у нас работать?", "What is your english level?", "Favourite colour?",
    "How did you hear about us?", "Do you accept the privacy policy", "Current job title", "Most recent company",
    "Name of your current employer", "Disability status", "Veteran status", "Race", "Hispanic or Latino?",
    "question_123[]", "Where did you find this role?", "Which country do you live in?",
    "Do you live in Crimea, Cuba or Syria?", "What is your current location (city)?",
    "Have you been employed by IMC in the past?", "Previously worked at Grafana Labs?",
    "Have you ever worked for Side?", "Are you employed with Acme (or Beta), as a contractor?",
    "If you are based in the U.S., which state?", "If living in the US: zip code", "I agree to the terms",
    "I consent to SMS", "By checking this box you agree", "I certify that all information here is accurate",
    "Tell us about yourself", "", "  \n ", "Years\u00a0of  experience", "İf located in the US", "Salary\u2028range",
    "Ünsal\u0131 name", "Виза\u0306",
]
OPTIONS: list[list[str]] = [
    [], [], [], YN, YN, YN, ["No", "Yes"], ["Yes, both", "No, I have no right"], ["yes ", "no"], ["Да", "Нет"], RTW,
    ["Acknowledge"], ["I agree", "I do not agree"], ["Female", "Male", "I don't wish to answer"],
    ["Man", "Prefer not to say"], ["Friend", "LinkedIn", "Other"], ["Company website", "Job board", "Referral"],
    ["Careers page", "Other (please specify)"], ["0-1 years", "1-3 years", "3-5", "5+ years"],
    ["Less than 2 years", "2 - 4", "4 or more"], ["under 5", "5 to 10", "> 10"], ["< 1", "1", "2", "3", "4", "12"],
    ["None", "Some", "Expert"], ["I have not used it", "Daily"], ["United Kingdom", "France", "Other"],
    ["Kazakhstan", "Germany", "other"], ["Almaty", "London", "Remote"],
    ["English (ENG)", "Spanish (SPA)", "Polish", "Other"], ["English (ENG)"], ["C++", "Python", "Rust", "Java"],
    ["Go", "COBOL", "Other"], ["", "Yes", "No"], ["Two weeks", "One month", "Immediately"],
    ["Never", "Neither", "Once"], ["0", "1", "2", "3+"], [" ", "()", "Python 3"],
    ["$100k-$150k", "$150k-$200k", "200,000 USD per year"],
    ["Yes - I consent to receiving SMS text messages", "No - thanks"],
    ["Januar", "February", "07", "11", "3", "January", "July"], [""],
]
KINDS = list(FormField.model_fields["kind"].annotation.__args__)
KEYS = [
    "#q", "#first_name", "[name=\"a\"]", "#company-name-0", "#title-0", "#start-date-year-0", "#start-date-month-0",
    "#end-date-month-1", "#end-date-year-0", "start-month--1", "end-year--1", "#title-7", "#job-title-1", "title-0x",
    "#end-month--0", "#start-month-2", "#title-99999999999999999999", "ключ",
]
COUNTRIES = [
    None, "", "NL", "KZ", "kz", "am", "kg", "US", "us", "GB", "DE", "XX", "JP", "cn",
]
SALARIES = [
    None, None, "", "$120,000 - $250,000", "$90,000", "до 1 500 000 ₸", "€90k - €120k", "0", "competitive",
    "$1\u00a0000\u00a0000", "120\u202f000 $", "100 000\n200 000 USD", " $300,000 ", "$250 000, 2 000", "$95,000",
    "1" * 25 + "$", "$120k - $300k", "$120-280K", "$92.5k", "250,000, 275,000 $", "120 000 175 000 $",
    "$250,000 + 401k", "$250,000, 401(k) match", "$1.5M", "$250\u2009000\nplus 1,5 bonus", "$220 000 к", "$300 kg",
    "€80,000 - €95,000", "€80K – €95K • Offers Equity", "CA$163K – CA$200K", "$140,000 - $225,000 USD",
    "€54.000 - 75.500",
    "18 000 - 24 000 PLN per month", "EUR 5,000 monthly", "£100,000 to £150,000.", "€10k", "2000–3000 EUR",
    "$90 per hour",
    "MX$422K", "S$120,000", "A$150k p.a.", "US$ 130k", "€90,000 or $100,000", "$3,800,000",
    "4 000 000 HUF per year", " ",
    "CHF 110'000", "€60.000 im Jahr", "120 000 zł w rok", "250 000 руб. в месяц", "¥9,000,000 annual", "Euros 70000",
    "€51,5k–€60,5k per year", "€4.5k monthly", "USD 2M per year", "$1.2 million a year", "до 1,5 млн руб в год",
    "JPY ¥9,000,000 per year", "CN¥300,000 yearly", "€60 - €95 per year", "120 m² office, €90,000", "￥300,000 a year",
]
DATES = ["2020-05", "2020", "2020-5", "2020-05-17", " 2020-05", "2020-00", "2020-13", "May 2020", "", "20", "2020-",
         "2020-05-1x"]
WANTED = [
    "Yes", "no", "Yes, I am open to relocation. Preferred: London", "Нет.", "Да, готов", "C1, working proficiency.",
    "", " ", "3", "12", "Russian (native); English (B2, Upper-Intermediate)", "Russian (native)", "Python; Rust; go",
    "English", "January", "other; ;", "Two weeks after signing the offer.", "a", "nothing", "Yes;No", "(Polish)",
    "london", "I'D NEED", "Not sure", "female engineer", "Java", "Germany (Berlin)", "SMS", "Some experience",
]
NOTICES = [
    "Two weeks after signing the offer.", "1 month", "Immediately. I have no notice period.", "Depends on the offer",
    "", "Сразу", "через две недели", "две недели", "10 days", "0 days", "zero weeks", "45 days", "ASAP, 2 weeks",
    "one  month", "в любое время", "Через 3 месяца", "an day", "٣ weeks", "Three months", "eight weeks", "six Weeks",
    "five weeks", "четыре дня", "2weeks", "13 months",
    "Tomorrow", "завтра", "послезавтра", "2027-01-25", "from 25.01.2027", "01/25/2027", "25/01/2027", "31.02.2027",
    "2026-12-23", "2020-01-01", "Tomorrow or 2028-03-01", "2 weeks after 2027-02-01",
]
AMOUNTS = [
    "200,000 USD per year", "85k EUR", "12", "3.5", "3.50 years", "100-120k", "$150K a year", "90 000", "90 000 kg",
    "5 k", "85 к", "85 км", "1,500,000.75 per annum", "from 2 to 3", "none", "0.25", "7.0", "٣٠",
    "1234567890123456789", "$ 100,001 annually", "1,00", "2 k", "2.5",
    "95,000 EUR per year", "5,000 EUR per month", "$260,000 per year", "200,000 CAD per year", "900,000 KZT в месяц",
]


def _fields(rng: random.Random) -> list[dict]:
    out = []
    for i in range(rng.randint(1, 5)):
        f: dict[str, Any] = {"key": rng.choice(KEYS) if rng.random() < 0.25 else f"#q{i}",
                             "label": rng.choice(LABELS), "kind": rng.choice(KINDS)}
        if rng.random() < 0.08:
            f["label"] += " " + rng.choice(LABELS)
        if rng.random() < 0.05:
            f["label"] = f["label"].upper()
        if rng.random() < 0.6:
            f["required"] = True
        if (options := rng.choice(OPTIONS)) and f["kind"] not in ("text", "textarea", "file", "date"):
            f["options"] = options
        out.append(f)
    return out


# (fields, kb, policy, country, cv, letter): the forms of tests/test_apply.py and tests/test_real_forms.py
def _form_tests() -> list[tuple[list[dict], int, int, str | None, str | None, str | None]]:
    def q(label, kind="text", options=(), key="#q"):
        return {"key": key, "label": label, "kind": kind, "required": True, "options": list(options)}

    def several(labels, kind="text"):
        return [q(x, kind, key=f"#{n}") for n, x in enumerate(labels)]

    html = (FORMS / "greenhouse_like.html").read_text(encoding="utf-8")
    pages = [html, html.replace('id="first_name"', 'id="input-17"').replace('for="first_name"', 'for="input-17"'),
             html.replace("</form>", '<label for="q_new">Favourite colour *</label>'
                                     '<input id="q_new" name="q_new" required></form>'),
             *((FORMS / f"{name}.html").read_text(encoding="utf-8")
               for name in ("greenhouse_anthropic", "ashby_clickhouse", "lever_palantir"))]
    scans = [[f.model_dump(exclude_defaults=True) for f in scan_form(p)] for p in pages]
    for f in (f for s in scans for f in s):
        if len(f.get("options", [])) > 12:                      # lists of countries and universities
            f["options"] = f["options"][:12]
    office = "Are you willing to work four days per week in our San Francisco office?"
    return [
        *((s, k, 0, "NL", "artifact:a:tex", "Hi") for k, s in zip((0, 0, 0, 0, 3, 3), scans, strict=True)),
        (scans[0], 0, 0, "KZ", None, None), (scans[0], 0, 0, None, None, None),
        ([q("Salary expectations")], 0, 0, "NL", None, None),
        ([q("Will you require sponsorship to work in the US or Canada?", "buttons", YN, "#us"),
          q("Do you have experience with Linux and low-level debugging?", "buttons", YN, "#lin"),
          q("Have you worked with Erlang in production?", "buttons", YN, "#k8s"), q("Preferred Full Name", key="#pn")],
         0, 0, None, None, None),
        ([q("Do you require visa sponsorship?", "select", YN)], 0, 1, None, None, None),
        ([q("Do you require visa sponsorship?", "select", YN)], 6, 0, None, None, None),
        *(([q("Please confirm your Right to Work status in the location where this job is advertised.", "combobox",
             RTW)],
           k, 0, "GB", None, None) for k in (0, 7)),
        ([q("Are you legally authorized to work in the United Kingdom?", "select", YN)], 7, 0, "GB", None, None),
        ([q("Are you a US person?", "buttons", YN, "#us"), q("Passport Country", key="#pp"),
          q(office, "buttons", YN, "#sf"),
          q("Are you currently based in the Bay Area?", "buttons", YN, "#bay")], 0, 0, None, None, None),
        ([q("When can you start a new role?", "date")], 0, 0, "US", None, None),
        ([q("Do you have 8+ years of experience in a technical, customer facing role?", "combobox", YN)],
         8, 0, "US", None, None),
        ([q("First and Last Name")], 0, 0, "US", None, None),
        (several(["Vor- und Nachname", "Telefonnummer", "Vorname", "Nachname"]), 0, 0, "DE", None, None),
        (several(["Volledige naam", "Telefoonnummer", "Voornaam", "Achternaam", "Prénom", "Nom de famille",
                  "Téléphone"]),
         0, 0, "NL", None, None),
        *(([q(x)], 0, 0, "US", None, None) for x in LABELS if "ears" in x or "лет" in x),
        *(([q(x, "radio", YN)], 0, 0, "US", None, None) for x in LABELS if x.startswith("Do you have")),
        *(([q(x, "number")], 0, 2, c, None, None) for x, c in [
            ("What are your salary expectations?", "US"), ("Desired annual salary (USD)", "DE"),
            ("Expected monthly salary, USD", "DE"), ("What are your salary expectations?", "DE"),
            ("Salary expectations (EUR)", "US"), ("Annual salary in the local currency", "US"),
            ("Hourly rate expectation", "US")]),
        ([q("Years of experience", "number")], 0, 0, "DE", None, None),
        (several(["Lebenslauf", "Anschreiben"], "file"), 0, 0, "DE", "artifact:x:pdf", "Hello"),
        ([q("Notice Period (months)")], 9, 5, "US", None, None),
        ([q("Company name", key="#company-name-0"), q("Start date year", key="#start-date-year-0"),
          q("Start date month", "combobox", forms._MONTHS, "#start-date-month-0")], 0, 0, "US", None, None),
        ([q("Are you open to relocation for this role?", "combobox")], 0, 0, None, None, None),
    ]


def _resolved(fields: list[dict], kb: KnowledgeBase, pol: PolicyCfg, app: dict) -> dict:
    res = forms.resolve([FormField.model_validate(f) for f in fields], kb, pol, **app)
    without = forms.Resolution(answers=res.answers, unanswered=res.unanswered)      # "old callers"
    return {"answers": [a.model_dump() for a in res.answers], "unanswered": [f.model_dump() for f in res.unanswered],
            "asked": sorted(res.topics_asked), "preapproved": sorted(res.topics_preapproved),
            "hash": res.manifest_hash(), "keys_hash": without.manifest_hash()}


# what may come from the worker, or out of an old row
JUNK = [
    None, True, False, 0, 1, 2, 1.0, 0.5, "", "true", "Yes", "off", "2", "t", "text", "Text", "select", "file", "x",
    [], ["a"], ["a", 1], [None], {}, {"text": None},
]


def _raw_field(rng: random.Random) -> Any:
    f: dict[str, Any] = {"key": "#k", "label": "L"}
    for name in ("key", "label", "kind", "required", "options", "extra"):
        if rng.random() < 0.3:
            f[name] = rng.choice(JUNK)
        if rng.random() < 0.05:
            f.pop(name, None)
    return f if rng.random() < 0.97 else rng.choice(JUNK)


def _parsed(raw: Any) -> Any:
    try:
        return FormField.model_validate(raw).model_dump()
    except ValidationError:
        return "error"


# --- decisions -----------------------------------------------------------------------------------------------------

CLEAN: dict[str, Any] = dict(platform="hh", protected=False, dry_run=False, paused=False, already_applied=False,
                             truth_ok=True,
                             unanswered_questions=0, similar_role_warning=False, applied_today=0, topics_asked=[],
                             topics_preapproved=[], job_country=None, posting_salary_known=False)
TOPICS = [*(t for t, _ in forms.TOPICS), "interview_scheduling", "offer", "github_url", "greeting"]
APPLY_TESTS: list[tuple[int, dict]] = [
    (0, {}), (0, {"already_applied": True}), (0, {"truth_ok": False}), (0, {"paused": True}),
    (0, {"applied_today": 20}),
    (0, {"applied_today": 19}), (0, {"dry_run": True}), (0, {"protected": True}), (0, {"unanswered_questions": 2}),
    (0, {"similar_role_warning": True}), (1, {"similar_role_warning": True}), (5, {}), (6, {}),
    (0, {"already_applied": True, "protected": True}), (0, {"protected": True, "unanswered_questions": 1}),
    (0, {"topics_asked": ["compensation"], "topics_preapproved": ["compensation"], "posting_salary_known": True}),
    (4, {"topics_asked": ["compensation"], "posting_salary_known": True}), (4, {"topics_asked": ["compensation"]}),
    *((0, {"topics_asked": ["github_url", "visa"], "job_country": c}) for c in ("NL", "KZ", "am", None)),
    (0, {"topics_asked": ["notice_period"]}),
    (0, {"topics_asked": ["notice_period"], "topics_preapproved": ["notice_period"]}),
    (0, {"topics_asked": ["visa"], "topics_preapproved": ["visa"]}),
]


def _facts(rng: random.Random) -> dict:
    flag = lambda p: rng.random() < p  # noqa: E731
    asked = sorted(rng.sample(TOPICS, rng.randint(0, 5)))
    return {"platform": rng.choice(["hh", "greenhouse", "generic", "email", ""]),
            "protected": flag(0.2), "dry_run": flag(0.1),
            "paused": flag(0.05), "already_applied": flag(0.05), "truth_ok": flag(0.95),
            "unanswered_questions": rng.choice([0, 0, 0, 1, 3]), "similar_role_warning": flag(0.2),
            "applied_today": rng.choice([0, 1, 2, 3, 9, 10, 25]), "topics_asked": asked,
            "topics_preapproved": [t for t in asked if flag(0.6)], "job_country": rng.choice(COUNTRIES),
            "posting_salary_known": flag(0.5)}


def _applied(pol: PolicyCfg, facts: dict) -> list:
    f = policy.ApplyFacts(**{**facts, "topics_asked": frozenset(facts["topics_asked"]),
                             "topics_preapproved": frozenset(facts["topics_preapproved"])})
    d = policy.decide_apply(pol, f)
    return [d.route.value, d.reasons]


def _role_date(text: str) -> str | None:
    try:
        return Role(id="r", employer="Acme", start=text).start
    except ValueError:
        return None


def build(cases: int = 55) -> dict:
    with _calendar():
        return _build(random.Random(SEED), cases)


def _build(rng: random.Random, cases: int) -> dict:
    raw = _kbs()
    kbs = [KnowledgeBase.model_validate(k) for k in raw]
    pols = [PolicyCfg.model_validate(p) for p in POLICIES]
    some_kb = lambda: rng.choice([0, 0, 1, 2, 3, 3, 4, 5, 6, 7, 8, 9])  # noqa: E731
    some_policy = lambda: rng.randrange(len(pols))  # noqa: E731

    texts = [(0, *about[:2], t) for about in TRUTH_TESTS for t in about[2]]
    texts += [(0, [], "", w) for f in kbs[0].facts for w in f.wordings()]
    texts += [(some_kb(), *rng.choice(ABOUT), _text(rng)) for _ in range(cases * 3)]
    truths = []
    for k, allowed, job, text in texts:
        day = rng.choice(DAYS)
        truths.append([text, k, allowed, job, day, _on(day, _claims, kbs[k], allowed, job, text)])

    questions = [(0, p, label, kind, options, company, source)
                 for label, kind, options, company, source, p in DERIVE_TESTS]
    questions += [(some_kb(), some_policy(), rng.choice(LABELS), rng.choice(KINDS), rng.choice(OPTIONS),
                   rng.choice(["", "", "IMC", "Figma", "Acme"]), rng.choice(["", "hh", "linkedin_email"]))
                  for _ in range(cases * 3)]
    derived = []
    for k, p, label, kind, options, company, source in questions:
        day = rng.choice(DAYS)
        answer = _on(day, derive.derive, label, kind, options, kbs[k], pols[p], company=company, source=source)
        derived.append([label, kind, options, company, source, k, p, day, answer])

    filled = [(fields, k, p, {"job_country": c, "cv_path": cv, "letter": letter}, "2026-12-23")
              for fields, k, p, c, cv, letter in _form_tests()]
    filled += [(_fields(rng), some_kb(), some_policy(),
                {"job_country": rng.choice(COUNTRIES), "lang": rng.choice(["en", "ru"]),
                 "cv_path": rng.choice([None, "artifact:a:pdf"]), "letter": rng.choice([None, "", "Dear\nteam"]),
                 "posting_salary": rng.choice(SALARIES)}, rng.choice(DAYS)) for _ in range(cases * 2)]

    years = [[d, k, _on(d, truth._experience_years, kb)] for d in DAYS for k, kb in enumerate(kbs)]
    pairs = [(options, w) for options in OPTIONS for w in WANTED]
    junk = [*JUNK, *(_raw_field(rng) for _ in range(cases))]
    return {
        "kbs": raw,
        "policies": POLICIES,
        "truth": truths,
        "canon": [[t, truth.canon(t)] for t in [*TECHS, " Node ", "ΣΣ"]],
        "years": years,
        "derive": derived,
        "own_employer": [[x, k, derive.names_own_employer(x, kbs[k])] for x in LABELS if "ork" in x or "mplo" in x
                         for k in (0, 3, 5)],
        "topics": [[x, forms.topic_of(x), forms.general_experience(x)] for x in LABELS],
        "options": [[o, w, forms._pick_option(o, w), forms._pick_many(o, w)]
                    for o, w in rng.sample(pairs, min(len(pairs), cases * 2))],
        "salary": [[p, c, s, _on(DAYS[0], forms.salary_answer, pols[p], c, s)]
                   for p in (0, 2, 3) for c in ("US", "kz", None, "gb", "DE") for s in SALARIES],
        "numbers": [[v, x, t, c, p, forms._as_number(v, x, t, c, p)] for v in AMOUNTS for p in (False, True)
                    for x, t, c in rng.sample([(x, t, c) for x in LABELS if "alary" in x or "arn" in x
                                               for t in ("compensation", None) for c in ("US", "DE", None)], 6)],
        "dates": [[d, _role_date(d)] for d in DATES],
        "start": [[a, d, _on(d, forms.start_date_from, a)] for a in NOTICES for d in DAYS],
        "forms": [[fields, k, p, app, day, _on(day, _resolved, fields, kbs[k], pols[p], app)]
                  for fields, k, p, app, day in filled],
        "fields": [[r, _parsed(r)] for r in junk],
        "apply": [[p, f, _applied(pols[p], f)] for p, f in [
            *((p, {**CLEAN, **change}) for p, change in APPLY_TESTS),
            *((some_policy(), _facts(rng)) for _ in range(cases))]],
        "messages": [[p, a, t, (lambda d: [d.route.value, d.reasons])(policy.decide_message(pols[p], a, set(t)))]
                     for p in range(len(pols)) for a in ("reply", "email_draft", "apply", "other")
                     for t in ([], ["greeting"], ["visa", "compensation"], ["offer", "relocation"])],
        "sponsorship": [[p, c, policy.needs_sponsorship(pols[p], c)] for p in range(len(pols)) for c in COUNTRIES],
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    ap.add_argument("--cases", type=int, default=55)
    ap.add_argument("--out", type=Path, default=OUT)
    args = ap.parse_args(argv)
    args.out.write_text(dump(build(args.cases)), encoding="utf-8", newline="\n")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
