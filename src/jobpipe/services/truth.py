"""Truth gate (spec §2.1): every claim in generated text must match the knowledge base.

Deterministic extraction of the claims that matter in a CV summary or a cover letter:
  number      35%, 2 billion, 2B, 10x, 3 years ...   must occur in a fact (normalised)
  year        2019, 2023 ...                          must be a role date, or occur in a fact/education
  tech        C++, Kubernetes, Rust ...               must be in the KB's technologies, unless the
                                                      sentence is an honest gap ("I have not used Rust")
  employer    "worked at X", "while at X", "my time at X"   X must be one of the owner's employers
  title       "as a Senior Engineer", "I am a Staff ..."      must match a role title or the headline
  degree      B.Sc, Master, PhD, бакалавр ...                 must occur in the profile's education

Anything unmatched blocks the artifact and goes to the owner as a question. The CV body is built
from facts (ADR 0008), so this mainly guards the free text: summary and letter.
"""
from __future__ import annotations

import re
from dataclasses import dataclass, field

from .kb import KnowledgeBase

TECH = [
    "C++", "C#", "C", "Rust", "Go", "Golang", "Java", "Kotlin", "Scala", "Python", "JavaScript", "TypeScript",
    "Haskell", "OCaml", "Erlang", "Elixir", "Ruby", "PHP", "Swift", "Lua", "Zig", "Julia", "R", "SQL",
    "Linux", "Kubernetes", "Docker", "Terraform", "Ansible", "AWS", "GCP", "Azure", "Kafka", "RabbitMQ",
    "Redis", "PostgreSQL", "MySQL", "MongoDB", "Cassandra", "ClickHouse", "Elasticsearch", "Spark", "Hadoop",
    "Flink", "Airflow", "gRPC", "Protobuf", "GraphQL", "REST", "CUDA", "OpenMP", "MPI", "FPGA", "Verilog",
    "DPDK", "RDMA", "eBPF", "LLVM", "CMake", "Bazel", "Git", "Grafana", "Prometheus", "PyTorch", "TensorFlow",
    "Pandas", "NumPy", "React", "Angular", "Vue", "Django", "Flask", "FastAPI", "Spring", "Node.js", "perf",
    "Valgrind", "GDB", "Boost", "STL", "Qt", "Solidity", "Nginx",
]
# One technology, several names: a KB that says "Go" backs "Golang", and the other way round.
ALIASES = {"golang": "go", "postgres": "postgresql", "k8s": "kubernetes", "js": "javascript",
           "ts": "typescript", "node": "node.js", "nodejs": "node.js", "tf": "terraform", "gcloud": "gcp",
           "google cloud": "gcp", "amazon web services": "aws", "elastic": "elasticsearch", "torch": "pytorch",
           "c plus plus": "c++", "cpp": "c++"}


def canon(tech: str) -> str:
    t = tech.strip().lower()
    return ALIASES.get(t, t)


# A sentence about the owner: first person. A technology right after "your"/"ваш" names the employer's.
_FIRST_PERSON = re.compile(r"\b(?:I|I'm|I've|I'd|my|me|mine)\b|(?<!\w)(?:я|мой|моя|моё|мои|мне|меня)(?!\w)",
                           re.I)
_THEIRS = re.compile(r"(?:\byour|\btheir|\bthe team'?s|\bthe role'?s|\bваш\w*)\W+(?:[\w+#.-]+\W+){0,2}$",
                     re.I)


def _about_them(sent: str, start: int) -> bool:
    """The claim at `start` is about the employer, not the owner: the sentence has no first person, or the
    word sits right after a possessive that names them ("your Terraform setup")."""
    return not _FIRST_PERSON.search(sent) or bool(_THEIRS.search(sent[:start]))


_TECH_NAMES = frozenset(canon(t) for t in TECH) | frozenset(ALIASES)
_TECH_RX = [(t, re.compile(rf"(?<![\w+#.]){re.escape(t)}(?![\w+#])", re.I if len(t) > 2 else 0)) for t in TECH]
# An honest gap is a negation OF USING the technology, right before it ("I have not used Rust",
# "no production experience with Go"). A negation elsewhere in the sentence ("never doubted my Rust",
# "in Rust, not Python") exempts nothing (S3 review).
_GAP_PHRASE = (r"(?:(?:have|has|had|did)\s?n[o']t\s+(?:yet\s+)?(?:used|worked\s+(?:with|in)|written|shipped)|"
               r"not\s+(?:yet\s+)?(?:used|worked\s+(?:with|in))|never\s+(?:used|worked\s+(?:with|in)|written)|"
               r"nor\s+have\s+I\s+(?:used|worked\s+(?:with|in))|"
               r"no\s+(?:production\s+|commercial\s+|hands-on\s+)?experience\s+(?:with|in)|yet\s+to\s+(?:use|learn)|"
               r"(?:currently\s+)?learning|new\s+to|не\s+работал[аи]?\s+с|не\s+использовал[аи]?|"
               r"(?:нет|не\s+имею|не\s+было)\s+(?:коммерческого\s+|продакшен\s+)?опыта(?:\s+работы)?\s+(?:с|в)|"
               r"не\s+могу\s+(?:гарантировать|похвастаться)|изучаю)")
# What a gap may list after its phrase: technologies and names of things, joined by commas and "or" ("I have not
# used Kubernetes or major cloud providers like AWS, Azure, or GCP in production yet"). Any other lowercase word,
# a verb above all ("..., working with GCP daily"), ends the list.
_LIST_WORDS = frozenset(
    "or and nor any the a other major similar such as like including e.g etc cloud providers provider platforms "  # noqa: SIM905 (a word list)
    "platform message brokers broker frameworks framework libraries library tools tool databases database stack on "
    "technologies technology services systems in with of for production yet professionally either neither "
    "или и а также ни с со фреймворк фреймворками фреймворков баз базами данных технологиями технологии такими как "
    "продакшене продакшн коммерческой разработке".split())
# A word here ends a gap: a new clause, or the owner speaking again ("I have not used Java, but Rust is daily").
_NOT_LISTED = frozenset(
    "i i'm i've i'd my me mine we our us but however although though whereas while instead only except unlike rather "  # noqa: SIM905
    "which where because since so я мой моя моё мои мне мы наш наша наши но однако хотя зато кроме только лишь где "
    "который которые потому".split())
_LIST_TOKEN = re.compile(r"\s*(?:(?P<join>[,/&()])|(?P<word>\w(?:[\w+#'’-]|\.(?=\w))*))")


def _list_end(sent: str, start: int) -> int:
    """Where the list of a gap that begins at `start` ends."""
    pos = start
    while (m := _LIST_TOKEN.match(sent, pos)) is not None:
        word = m.group("word")
        if word is not None:
            low = word.casefold()
            name = word[0].isupper() or canon(low.split("-")[0]) in _TECH_NAMES
            if low in _NOT_LISTED or not (name or low in _LIST_WORDS):
                break
        pos = m.end()
    return pos


def _gap_at(sent: str, start: int) -> bool:
    """The technology at `start` is one the owner says they have not used."""
    for g in re.finditer(_GAP_PHRASE, sent, re.I):
        if g.end() > start:
            continue
        between = sent[g.end():start]
        if any(w in _NOT_LISTED for w in re.findall(r"[\w'’]+", between.casefold())):
            continue
        # "no experience with distributed Go": a word or two between, no comma; anything longer has to be a list
        if re.fullmatch(r"[^\w,;:]+(?:[\w+#.-]+[^\w,;:]+){0,3}", between) or start < _list_end(sent, g.end()):
            return True
    return False


_PREVIOUS_ITEM = re.compile(
    "(?<![\\w+#.])(?:" + "|".join(re.escape(t) for t in sorted(TECH, key=len, reverse=True))
    + r")\s*(?:[,/]\s*(?:or\b|and\b|или\b|и\b)?|\bor\b|\band\b|\bили\b|\bи\b)\s*$", re.I)


def _before_list(head: str) -> int:
    """Where a list of technologies that ends at the end of `head` begins ("your requirement for Java, Scala")."""
    while (m := _PREVIOUS_ITEM.search(head)) is not None:
        head = head[: m.start()]
    return len(head)


# Naming the job or the employer's stack is not a claim: "the Go Developer role", "позицию Java-разработчика",
# "a Go-centric team". "As a Go developer" stays a claim.
_ROLE_BEFORE = re.compile(r"(?:позици\w*|роль|роли|ваканси\w*|\bposition\s+of|\brole\s+of)\W+(?:[\w+#./-]+\W+){0,3}$",
                          re.I)
_ARTICLE_BEFORE = re.compile(r"\b(?:the|this|your|their|a|an)\W+(?:[\w+#./-]+\W+){0,3}$", re.I)
_ROLE_AFTER = re.compile(r"^(?:\W+[\w+#./-]+){0,4}?\W+(?:role|position|opening|vacancy)\b", re.I)
_THEIR_STACK_AFTER = re.compile(
    r"^(?:-(?:centric|based|first|heavy|focused))?\s+(?:team|stack|codebase|environment|shop)\b", re.I)


_NUMBER = re.compile(r"(?<![\w.])(\d+(?:[.,]\d+)?)[\s\u2011-]?"
                     r"(%|x|×|k|K|M|B|bn|billion|million|thousand|млрд|млн|тыс|times\b|раза?\b|крат\w*)?"
                     r"(?![\w.]*\d)")
# The model talking about its own input ("the provided facts have nothing on Java"): never sent.
_META = re.compile(r"provided facts|предоставленн\w+\s+факт|as an AI\b|as a language model", re.I)
# Hyphens a model types that look like "-" ("Go‑centric", "4,5‑раз").
_HYPHENS = str.maketrans({"\u2010": "-", "\u2011": "-", "\u2012": "-"})
_YEAR = re.compile(r"\b(19[89]\d|20[0-4]\d)\b")
_EMPLOYER = re.compile(r"(?:worked at|working at|work at|while at|my time at|years at|interned at|"
                       r"работал[аи]? в|работаю в)\s+([A-ZА-Я][\w&.\-]*(?:\s+[A-ZА-Я][\w&.\-]*){0,3})")
_TITLE = re.compile(r"(?:\bas an?|\bI am an?|\bI'm an?|\bcurrently an?)\s+((?:Senior|Lead|Staff|Principal|Junior|"
                    r"Middle|Head|Chief|Senior Staff)\b[\w+#/ ()-]{0,40})")
_DEGREE = re.compile(r"\b(B\.?Sc|BSc|B\.?S\.|Bachelor|M\.?Sc|MSc|M\.?S\.|Master|Ph\.?D|PhD|MBA|бакалавр\w*|"
                     r"магистр\w*|кандидат наук)\b", re.I)
_SCALE = {"%": "%", "x": "x", "×": "x", "k": "e3", "thousand": "e3", "тыс": "e3", "m": "e6", "million": "e6",
          "млн": "e6", "b": "e9", "bn": "e9", "billion": "e9", "млрд": "e9"}


@dataclass
class Claim:
    kind: str
    text: str
    ok: bool
    fact_id: str | None = None


@dataclass
class TruthReport:
    claims: list[Claim] = field(default_factory=list)

    @property
    def unmatched(self) -> list[Claim]:
        return [c for c in self.claims if not c.ok]

    @property
    def ok(self) -> bool:
        return not self.unmatched


_EXPERIENCE = re.compile(r"(\d+(?:[.,]5)?)\+?\s*(?:years?|yrs?|лет|года?)\b(?:\s+(?:of\s+)?(?:experience|опыта))?",
                         re.I)


def _experience_years(kb: KnowledgeBase, today: str | None = None) -> float:
    """Total months across roles (overlaps counted once), in years, rounded to the half year."""
    from datetime import date

    now = today or date.today().strftime("%Y-%m")
    months: set[tuple[int, int]] = set()
    for r in kb.roles:
        if r.kind != "job":                       # a side project is not work experience
            continue
        y, m = int(r.start[:4]), int(r.start[5:7] or 1)
        end = r.end or now
        ey, em = int(end[:4]), int(end[5:7] or 12)
        while (y, m) <= (ey, em):
            months.add((y, m))
            y, m = (y + 1, 1) if m == 12 else (y, m + 1)
    return round(len(months) / 12 * 2) / 2


def _unit(unit: str | None) -> str:
    u = (unit or "").lower()
    return "x" if u == "times" or u.startswith(("раз", "крат")) else _SCALE.get(u, "")


def _num_key(value: str, unit: str | None) -> str:
    v = value.replace(",", ".")
    try:
        f = float(v)
    except ValueError:
        return value
    v = str(int(f)) if f.is_integer() else str(f)
    return v + _unit(unit)


def _sentences(text: str) -> list[str]:
    return [s for s in re.split(r"(?<=[.!?])\s+|\n+", text) if s.strip()]


class TruthGate:
    def __init__(self, kb: KnowledgeBase, allowed_extra: list[str] | None = None, job_text: str = ""):
        """allowed_extra: text the generated item may also quote freely, e.g. the target company's
        name and the job title (a letter says "the C++ role at IMC" without claiming anything)."""
        self.kb = kb
        self.fact_texts = [(f.id, w) for f in kb.facts for w in f.wordings()]
        self.numbers: dict[str, str] = {}
        for fid, w in self.fact_texts:
            for m in _NUMBER.finditer(w):
                self.numbers.setdefault(_num_key(m.group(1), m.group(2)), fid)
        edu = " ".join(kb.profile.education_lines())
        for m in _NUMBER.finditer(edu):
            self.numbers.setdefault(_num_key(m.group(1), m.group(2)), "profile.education")
        self.years = {r.start[:4] for r in kb.roles} | {(r.end or "")[:4] for r in kb.roles}
        self.years |= set(_YEAR.findall(edu)) | {y for _, w in self.fact_texts for y in _YEAR.findall(w)}
        self.tech = {canon(t) for t in kb.technologies()}
        # The posting itself: its stack and numbers may be named in a sentence about the employer.
        self.job = (job_text or "").lower()
        self.employers = {e.lower() for e in kb.employers()}
        extra = list(allowed_extra or [])
        self.company = (extra[0] if extra else "").strip()
        self.job_title = (extra[1] if len(extra) > 1 else "").lower()
        self.titles = [r.title.lower() for r in kb.roles] + [kb.profile.headline.lower()]
        self.education = edu.lower()
        self.extra = " ".join(allowed_extra or []).lower()
        self.experience_years = _experience_years(kb)

    def _tech_ok(self, sent: str, m: re.Match, name: str) -> bool:
        """This mention of a technology the owner does not have claims nothing: the employer's, an honest gap, or
        the name of the job."""
        head, tail = sent[: m.start()], sent[m.end():]
        if name.lower() in self.job and (_about_them(sent, m.start()) or _about_them(sent, _before_list(head))):
            return True
        if name.lower() in self.job and _THEIR_STACK_AFTER.search(tail) and _ARTICLE_BEFORE.search(head):
            return True
        if re.search(rf"(?<![\w+#]){re.escape(name.lower())}(?![\w+#])", self.job_title) and (
                _ROLE_BEFORE.search(head) or (_ARTICLE_BEFORE.search(head) and _ROLE_AFTER.search(tail))):
            return True
        return _gap_at(sent, m.start())

    def check(self, text: str) -> TruthReport:
        rep = TruthReport()
        for sent in _sentences(text.translate(_HYPHENS)):
            for m in _EXPERIENCE.finditer(sent):
                n = float(m.group(1).replace(",", "."))
                rep.claims.append(Claim("experience", m.group(0), n <= self.experience_years + 0.01))
            for m in _YEAR.finditer(sent):
                y = m.group(1)
                rep.claims.append(Claim("year", y, y in self.years))
            sent_wo_years = _YEAR.sub(" ", _EXPERIENCE.sub(" ", sent))  # checked above, not as numbers
            for m in _NUMBER.finditer(sent_wo_years):
                key = _num_key(m.group(1), m.group(2))
                if not m.group(2) and len(m.group(1)) == 1:
                    continue  # "one", "2 teams": bare single digits are too noisy to gate on
                fid = self.numbers.get(key)
                ok = (fid is not None or m.group(0).strip().lower() in self.extra
                      or (m.group(1) in self.job and _about_them(sent_wo_years, m.start())))
                rep.claims.append(Claim("number", m.group(0).strip(), ok, fid))
            named = sent
            if len(self.company) > 2:       # "the role at Grafana Labs" names the employer, not Grafana
                named = re.sub(re.escape(self.company), lambda m: " " * len(m.group(0)), sent, flags=re.I)
            for name, rx in _TECH_RX:
                hits = [m for m in rx.finditer(named)]
                if hits:                                    # every mention has to hold, not only the first
                    ok = canon(name) in self.tech or all(self._tech_ok(named, m, name) for m in hits)
                    rep.claims.append(Claim("tech", name, ok))
            for m in _META.finditer(sent):
                rep.claims.append(Claim("meta", m.group(0), False))
            for m in _EMPLOYER.finditer(sent):
                org = m.group(1).strip().rstrip(".,")
                ok = any(org.lower().startswith(e) or e.startswith(org.lower()) for e in self.employers)
                rep.claims.append(Claim("employer", org, ok))
            for m in _TITLE.finditer(sent):
                title = m.group(1).strip().lower()
                ok = any(title.split()[0] in t and (len(title.split()) < 2 or title.split()[1] in t)
                         for t in self.titles if t)
                rep.claims.append(Claim("title", m.group(1).strip(), ok))
            for m in _DEGREE.finditer(sent):
                d = m.group(1).lower().replace(".", "")
                rep.claims.append(Claim("degree", m.group(1), d[:3] in self.education.replace(".", "")))
        # de-duplicate identical claims
        seen, uniq = set(), []
        for c in rep.claims:
            k = (c.kind, c.text.lower(), c.ok)
            if k not in seen:
                seen.add(k)
                uniq.append(c)
        rep.claims = uniq
        return rep
