"""Real application forms (Greenhouse new boards, Ashby) saved from public job pages, no login."""
from pathlib import Path

import pytest

from jobpipe.services import apply as ap
from jobpipe.services.forms import FormField, _pick_option, _salary_top
from jobpipe.services.kb import Role
from jobpipe.worker.appliers import Applier, ApplierCfg, ApplyError
from jobpipe.worker.scan import scan_form

FORMS = Path(__file__).parent / "fixtures" / "forms"


def by_label(fields, text):
    return next(f for f in fields if text.lower() in f.label.lower())


def test_greenhouse_lists_resume_and_required_fields():
    fields = scan_form((FORMS / "greenhouse_anthropic.html").read_text(encoding="utf-8"))
    visa = by_label(fields, "require visa sponsorship")
    assert visa.kind == "combobox" and visa.required                  # a list, not a text box
    resume = by_label(fields, "Resume/CV")
    assert resume.kind == "file" and resume.key == "#resume"           # the hidden «Attach» input
    assert by_label(fields, "Why Anthropic").kind == "textarea" and by_label(fields, "Why Anthropic").required
    assert not by_label(fields, "Website").required
    assert not any("recaptcha" in f.key for f in fields)               # service fields are not questions


def test_ashby_buttons_location_and_eeo_groups():
    fields = scan_form((FORMS / "ashby_clickhouse.html").read_text(encoding="utf-8"))
    sponsor = by_label(fields, "require sponsorship")
    assert sponsor.kind == "buttons" and sponsor.options == ["Yes", "No"] and sponsor.required
    assert sponsor.key.startswith('[data-field-path="')
    loc = by_label(fields, "Your Location")
    assert loc.kind == "combobox" and loc.required and loc.key.endswith('input[role="combobox"]')
    assert by_label(fields, "Gender").kind == "radio"
    assert by_label(fields, "LinkedIn profile").key.startswith('[id="3b20')   # id starting with a digit
    assert not any(f.kind == "checkbox" and "14773d4e" in f.key for f in fields)  # hidden yes/no box


def test_list_answers_pick_an_option_never_type_a_sentence():
    assert _pick_option(["Yes", "No"], "Yes, I am open to relocation. Preferred: London") == "Yes"
    from jobpipe.config.settings import PolicyCfg
    from jobpipe.services.forms import resolve
    from jobpipe.services.kb import load
    from tests.conftest import REPO

    kb = load(REPO / "config.example" / "kb")
    reloc = FormField(key="#r", label="Are you open to relocation for this role?", kind="combobox", required=True)
    res = resolve([reloc], kb, PolicyCfg(), job_country=None)
    assert all(a.key != "#r" or len(a.value) <= 40 for a in res.answers)


def test_greenhouse_jobs_open_the_hosted_form():
    job = {"id": "greenhouse:coinbase:8031260", "source": "greenhouse",
           "url": "https://www.coinbase.com/careers/positions/8031260?gh_jid=8031260"}
    assert ap.form_url(job) == "https://job-boards.greenhouse.io/embed/job_app?for=coinbase&token=8031260"
    assert ap.form_url({"id": "lever:acme:x", "source": "lever", "url": "https://jobs.lever.co/acme/x"}) == \
        "https://jobs.lever.co/acme/x"


def test_answered_required_field_left_empty_stops_the_application():
    class Page:
        def empty_required(self, fields):
            return [f.label for f in fields if f.key == "#visa"]

    f = [FormField(key="#visa", label="Visa?", kind="combobox", required=True),
         FormField(key="#opt", label="Optional", kind="text")]
    applier = Applier(ApplierCfg(name="x", submit="button"), Page())
    with pytest.raises(ApplyError, match="Visa"):
        applier.check_filled(f, [{"key": "#visa", "value": "No"}, {"key": "#opt", "value": "x"}])
    applier.check_filled(f, [{"key": "#opt", "value": "x"}])          # unanswered ones are reported elsewhere


def test_lever_questions_checkbox_group_and_required_mark():
    fields = scan_form((FORMS / "lever_palantir.html").read_text(encoding="utf-8"))
    langs = by_label(fields, "Language Skill")
    assert langs.kind == "checkboxes" and langs.required and "English (ENG)" in langs.options
    assert by_label(fields, "legally authorized to work").kind == "radio"
    assert by_label(fields, "Current location").label == "Current location"        # «✱No location found…» cut
    assert sum(f.required for f in fields) == 12 and not any(f.label.startswith("cards[") for f in fields)


def test_languages_pick_listed_ones_and_other():
    from jobpipe.services.forms import _pick_many

    opts = ["English (ENG)", "Spanish (SPA)", "Polish", "Other"]
    assert _pick_many(opts, "Russian (native); English (B2, Upper-Intermediate)") == "Other; English (ENG)"
    assert _pick_many(["English (ENG)"], "Russian (native)") is None


def test_lever_location_is_a_list_and_submit_selectors_are_exact():
    from jobpipe.worker.appliers import load_appliers

    fields = scan_form((FORMS / "lever_palantir.html").read_text(encoding="utf-8"))
    assert by_label(fields, "Current location").kind == "combobox"            # pick a suggested city
    cfgs = load_appliers(Path(__file__).parents[1] / "config.example" / "appliers.yaml").platforms
    assert cfgs["lever"].submit == "#btn-submit"                             # not the hidden hCaptcha button
    assert "ashby-application-form-submit-button" in cfgs["ashby"].submit     # Ashby's button has no type


def test_no_control_characters_in_the_source():
    root = Path(__file__).parents[1]
    files = [*root.joinpath("src").rglob("*.py"), *root.joinpath("config.example").rglob("*.yaml")]
    assert not [str(p) for p in files if any(ord(c) < 9 for c in p.read_text(encoding="utf-8"))]


@pytest.mark.parametrize("options, wanted, picked", [
    (["No", "Yes", "Not sure"], "Not sure yet", "Not sure"),
    (["No", "Yes"], "Not sure", None),                               # it had picked "No"
    (["Male", "Female"], "female engineer", "Female"),               # it had picked "Male"
    (["a", "b", "JavaScript"], "Java", None),                        # it had picked "a"
    (["", "Other"], "Python", None),                                 # an empty option is not an answer
    (["C++ (expert)", "C"], "C++", "C++ (expert)"),
    (["Bachelor's degree", "Master's degree"], "Master", "Master's degree"),
    (["Kazakhstan (+7)", "Germany (+49)"], "Germany", "Germany (+49)"),
    (["Almaty"], "Almaty, Kazakhstan", "Almaty"),
])
def test_an_option_is_matched_by_whole_words(options, wanted, picked):
    assert _pick_option(options, wanted) == picked


@pytest.mark.parametrize("text, top", [
    ("$120,000 - $175,000", 175_000), ("$120k - $300k", 300_000), ("$120-180K", 180_000), ("$92.5k", 92_500),
    ("120,000, 175,000 $", 175_000), ("180 000\n200 000", 200_000), ("до 1 500 000 ₸", 1_500_000),
    ("$150,000 + 401k", 150_000), ("$150,000, 401(k) match", 150_000), ("$1.5M", 1), ("$180,000\nplus bonus", 180_000),
    ("$180\u202f000", 180_000), ("competitive", None), (None, None),
])
def test_the_top_of_a_published_salary(text, top):
    assert _salary_top(text) == top


@pytest.mark.parametrize("date, kept", [("2020-05", "2020-05"), ("2020", "2020"), ("2020-5", "2020-05"),
                                        ("2020-05-17", "2020-05"), ("2020-00", None), ("2020-13", None),
                                        ("May 2020", None)])
def test_a_role_date_is_a_month_or_a_clear_error(date, kept):
    if kept:
        assert Role(id="r", employer="Acme", start=date, end=date).end == kept
    else:
        with pytest.raises(ValueError, match="YYYY-MM"):
            Role(id="r", employer="Acme", start=date)
