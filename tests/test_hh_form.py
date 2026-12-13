"""hh's response form as recorded live on 2026-12-13 (tests/fixtures/hh/response_form.html, synthetic titles).

The fake page of test_apply.py had been built from an assumption (radios named resumeId) and passed while every
real hh response failed for eight days. Here the selectors in config.example/appliers.yaml are held to the
recorded markup."""
from __future__ import annotations

from html.parser import HTMLParser

from jobpipe.worker.appliers import load_appliers

from .conftest import REPO

FIXTURE = REPO / "tests" / "fixtures" / "hh" / "response_form.html"
YAML = REPO / "config.example" / "appliers.yaml"


class _Dom(HTMLParser):
    """Just enough of a DOM to ask the recorded form questions: a tree of {tag, attrs, kids, text}."""

    VOID = frozenset({"input", "img", "br", "meta", "link", "hr"})

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.root = {"tag": "#root", "attrs": {}, "kids": [], "text": ""}
        self.stack = [self.root]

    def handle_starttag(self, tag, attrs):
        node = {"tag": tag, "attrs": dict(attrs), "kids": [], "text": ""}
        self.stack[-1]["kids"].append(node)
        if tag not in self.VOID:
            self.stack.append(node)

    def handle_endtag(self, tag):
        for i in range(len(self.stack) - 1, 0, -1):
            if self.stack[i]["tag"] == tag:
                del self.stack[i:]
                return

    def handle_data(self, data):
        self.stack[-1]["text"] += data


def _walk(node):
    yield node
    for kid in node["kids"]:
        yield from _walk(kid)


def _text(node) -> str:
    return " ".join((node["text"] + " " + " ".join(_text(k) for k in node["kids"])).split())


def _dom():
    dom = _Dom()
    dom.feed(FIXTURE.read_text(encoding="utf-8"))
    return dom.root


def _with_qa(node, qa):
    return [n for n in _walk(node) if n["attrs"].get("data-qa") == qa]


def test_the_chooser_is_a_card_and_a_list_of_options_and_no_named_radio_group():
    root = _dom()
    form = next(n for n in _walk(root) if n["attrs"].get("id") == "RESPONSE_MODAL_FORM_ID")
    cards = [n for n in _walk(form) if n["attrs"].get("role") == "button" and _with_qa(n, "resume-title")]
    assert len(cards) == 1 and _text(_with_qa(cards[0], "resume-title")[0]) == "Data Analyst"
    options = [n for n in _walk(root) if n["tag"] == "label" and n["attrs"].get("role") == "option"]
    assert [_text(_with_qa(o, "resume-title")[0]) for o in options] == ["Data Analyst", "Backend Developer",
                                                                        "C++ Software Engineer"]
    assert not [o for o in options if o in list(_walk(form))]                 # the list is a popover outside the form
    for o in options:
        radios = [k for k in _walk(o) if k["tag"] == "input" and k["attrs"].get("type") == "radio"]
        assert len(radios) == 1 and not radios[0]["attrs"].get("name")    # input[type=radio][name=resumeId]: nothing
    assert _text(_with_qa(options[2], "resume-detail")[0]) == "6 000 $"   # an entry's text holds more than the title


def test_the_visibility_warning_is_always_there_and_collapsed_until_it_applies():
    warnings = _with_qa(_dom(), "hidden-resume-warning")
    assert len(warnings) == 1 and "max-height: 0px" in warnings[0]["attrs"]["style"]
    assert "видимость резюме" in _text(warnings[0])


def test_the_hh_selectors_name_what_the_recorded_form_has():
    cfg = load_appliers(YAML).platforms["hh"]
    assert "#RESPONSE_MODAL_FORM_ID" in cfg.resume_card and "[role=button]" in cfg.resume_card
    assert "[data-qa=resume-title]" in cfg.resume_card                        # the card, not any button in the form
    assert cfg.resume_option.startswith("label[role=option]") and "[data-qa=resume-title]" in cfg.resume_option
    assert cfg.resume_title == "[data-qa=resume-title]"
    assert cfg.resume_hidden_warning == "[data-qa=hidden-resume-warning]"
    assert "resumeId" not in YAML.read_text(encoding="utf-8")                 # the radio group that never existed
