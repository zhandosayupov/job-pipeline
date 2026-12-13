"""Find the fields of an application form in page HTML (stdlib only, so it is unit-tested on fixtures).

Each field gets a key the page can fill again: `#id` when the element has an id that is a CSS
identifier, `[id="..."]` for other ids, else `[name="..."]`, else a selector through the question's
container (`[data-field-path="..."] ...`, Ashby).

Labels come from <label for> (pointing at the element or at its question container), the question
container's own label (Lever `.application-question` > `.application-label`, Ashby `data-field-path`),
an enclosing <label>, aria-label, placeholder or name. Required: the `required` attribute,
aria-required, a label with "*" or "✱", or a label whose class says required (Ashby).

Kinds beyond plain inputs:
  combobox    an input with role="combobox" (Greenhouse react-select, Ashby autocomplete): a value is
              typed and an option picked from the list it opens; options are read in the browser.
  buttons     a question answered by buttons (Ashby yes/no: `<button data-option="yes">`).
  checkboxes  several checkboxes sharing one name: one multiple-choice question (Lever languages).
Radio buttons with one name are one field whose options are their labels.
"""

from __future__ import annotations

import re
from html import unescape
from html.parser import HTMLParser

from ..services.forms import FormField

_SKIP_TYPES = {"hidden", "submit", "button", "reset", "image", "search"}
_VOID = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track",
         "wbr"}
_CSS_IDENT = re.compile(r"^-?[A-Za-z_][A-Za-z0-9_-]*$")
_SERVICE = re.compile(r"recaptcha|hcaptcha|cf-turnstile|honeypot", re.I)
_RESUME_ID = re.compile(r"resume|(^|[_-])cv($|[_-])", re.I)
_LETTER_ID = re.compile(r"cover_?letter", re.I)
_REQ_MARK = re.compile(r"\s*[*✱]")


def _q(value: str) -> str:
    return value.replace("\\", "\\\\").replace('"', '\\"')


def _id_key(id_: str) -> str:
    """`#id` when the id is a CSS identifier; else `[id="..."]` (Ashby ids start with a digit, and
    `#3b20...` is not a valid selector)."""
    return f"#{id_}" if _CSS_IDENT.match(id_) else f'[id="{_q(id_)}"]'


def _clean(text: str) -> str:
    return " ".join(text.split())


def _split_label(text: str) -> tuple[str, bool]:
    """'Current location ✱No location found…' -> ('Current location', True): the mark ends the label."""
    m = _REQ_MARK.search(text)
    if m:
        return text[: m.start()].strip(), True
    return text.strip(), False


class _Scanner(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.labels_for: dict[str, str] = {}
        self.required_for: set[str] = set()
        self.container_label: dict[str, list[str]] = {}
        self.elements: list[dict] = []
        self.buttons: dict[str, list[str]] = {}            # question container -> button options
        self.field_paths: set[str] = set()                   # containers that are real data-field-path attributes
        self._stack: list[dict] = []                         # open tags: {"tag", "cid", "capture", "field_path"}
        self._label: dict | None = None
        self._select: dict | None = None
        self._option: dict | None = None
        self._button: dict | None = None
        self._n = 0

    @property
    def _cid(self) -> str | None:
        for fr in reversed(self._stack):
            if fr["cid"]:
                return fr["cid"]
        return None

    def _in_field_path(self) -> bool:
        return any(fr["field_path"] for fr in self._stack)

    def _capturing(self) -> str | None:
        for fr in reversed(self._stack):
            if fr["capture"]:
                return fr["capture"]
        return None

    def handle_starttag(self, tag, attrs):
        a = {k: (v or "") for k, v in attrs}
        cls = a.get("class", "")
        if tag not in _VOID:
            cid, capture, field_path = None, None, False
            if a.get("data-field-path"):
                cid, field_path = a["data-field-path"], True
                self.field_paths.add(cid)
            elif re.search(r"\bapplication-question\b", cls):
                self._n += 1
                cid = f"lever-q{self._n}"
            elif tag == "fieldset" and not self._in_field_path():
                # Ashby wraps a checkbox or radio question's fieldset in its data-field-path: that path keeps
                # the question, its "required" mark and a selector that exists (Cuspai, 2026-12-14: three
                # required questions read as optional, the submit refused).
                # Greenhouse multi-select: <fieldset id="question_123[]"><legend>The question *</legend>
                # and checkboxes named question_123[]. Without this the question was asked as its field
                # name, "question_70013190[]" (2026-12-07).
                self._n += 1
                cid = f"fieldset:{a.get('id') or self._n}"
            elif (tag == "legend" and self._cid) or (re.search(r"\bapplication-label\b", cls) and self._cid):
                capture = self._cid
                self.container_label.setdefault(capture, [])
            self._stack.append({"tag": tag, "cid": cid, "capture": capture, "field_path": field_path})
        if tag == "label":
            self._label = {"for": a.get("for"), "text": [], "inputs": [], "required": "required" in cls.lower()}
        elif tag == "button" and a.get("data-option") and self._cid:
            self._button = {"option": a["data-option"], "text": []}
        elif tag in ("input", "select", "textarea"):
            default = "select" if tag == "select" else "textarea" if tag == "textarea" else "text"
            typ = (a.get("type") or default).lower()
            if typ in _SKIP_TYPES or _SERVICE.search(a.get("id", "") + " " + a.get("name", "")):
                return
            if typ == "text" and (re.search(r"input-date\b|datepicker", cls, re.I)
                                  or re.search(r"^pick date", a.get("placeholder") or "", re.I)):
                typ = "date"         # Ashby's date picker: a text input that takes MM/DD/YYYY (seen live)
            if typ == "text" and (a.get("role") == "combobox" or re.search(r"\blocation-input\b", cls)):
                typ = "combobox"     # a list to pick from (Lever's location suggests cities as you type)
            el = {
                "tag": tag, "type": typ, "id": a.get("id"), "name": a.get("name"), "aria": a.get("aria-label"),
                "labelledby": a.get("aria-labelledby"),
                "placeholder": a.get("placeholder"), "value": a.get("value"),
                "required": "required" in a or a.get("aria-required") == "true",
                "options": [], "label": None, "path": self._cid,
            }
            self.elements.append(el)
            if self._label is not None:
                self._label["inputs"].append(el)
            if tag == "select":
                self._select = el
        elif tag == "option" and self._select is not None:
            self._option = {"value": a.get("value"), "text": []}

    def handle_endtag(self, tag):
        if tag not in _VOID:
            for i in range(len(self._stack) - 1, -1, -1):  # browser HTML is well formed; tolerate strays
                if self._stack[i]["tag"] == tag:
                    del self._stack[i:]
                    break
        if tag == "label" and self._label is not None:
            text = _clean("".join(self._label["text"]))
            if self._label["for"]:
                self.labels_for[self._label["for"]] = text
                if self._label["required"]:
                    self.required_for.add(self._label["for"])
            for el in self._label["inputs"]:
                el["label"] = el["label"] or text
            self._label = None
        elif tag == "button" and self._button is not None:
            text = _clean("".join(self._button["text"])) or self._button["option"].capitalize()
            self.buttons.setdefault(self._cid or "", []).append(text)
            self._button = None
        elif tag == "option" and self._option is not None and self._select is not None:
            text = _clean("".join(self._option["text"]))
            if text and (self._option["value"] or "") != "":
                self._select["options"].append(text)
            self._option = None
        elif tag == "select":
            self._select = None

    def handle_data(self, data):
        cap = self._capturing()
        if cap:
            self.container_label[cap].append(data)
        if self._option is not None:
            self._option["text"].append(data)
        elif self._button is not None:
            self._button["text"].append(data)
        elif self._label is not None:
            self._label["text"].append(data)


def _element_text(html: str, ident: str) -> str:
    """The text of the element with this id (up to its first closing tag of the same name)."""
    m = re.search(rf'<(\w+)\b[^>]*\sid="{re.escape(ident)}"[^>]*>', html)
    end = html.find(f"</{m.group(1)}>", m.end()) if m else -1
    return _clean(unescape(re.sub(r"<[^>]+>", " ", html[m.end():end]))) if end > 0 else ""


def scan_form(html: str) -> list[FormField]:
    s = _Scanner()
    s.feed(html)
    for cid, parts in s.container_label.items():           # Lever: the question text of its container
        s.labels_for.setdefault(cid, _clean("".join(parts)))
    fields: list[FormField] = []
    groups: dict[tuple[str, str], FormField] = {}           # (kind, name) -> radio / checkboxes group
    done: set[str] = set()

    for cid, options in s.buttons.items():                 # Ashby yes/no questions
        label, marked = _split_label(s.labels_for.get(cid, ""))
        if label:
            fields.append(FormField(key=f'[data-field-path="{_q(cid)}"]', label=label, kind="buttons",
                                    required=marked or cid in s.required_for, options=options))
            done.add(cid)

    names = [el["name"] for el in s.elements if el["type"] == "checkbox" and el["name"]]
    multi = {n for n in names if names.count(n) > 1}
    # Ashby: one question, a checkbox per option, each with its own name: group them by the question.
    # Only real data-field-path containers: a synthetic fieldset id is no selector.
    paths = [el["path"] for el in s.elements
             if el["type"] == "checkbox" and el["path"] in s.field_paths and el["path"] not in done]
    multi_paths = {pth for pth in paths if paths.count(pth) > 1}

    for el in s.elements:
        path = el["path"]
        if path in done and el["type"] == "checkbox":
            continue                                       # the hidden checkbox behind yes/no buttons
        own = s.labels_for.get(el["id"] or "") or el["label"]
        question = s.labels_for.get(path or "", "")
        by_path = el["type"] == "checkbox" and el["name"] not in multi and path in multi_paths
        grouped = el["type"] == "radio" or (el["type"] == "checkbox" and (el["name"] in multi or by_path))
        raw = (own if grouped else (own or question)) or el["aria"] or el["placeholder"] or el["name"] or ""
        label, marked = _split_label(_clean(raw))
        q_label, q_marked = _split_label(question)
        required = (el["required"] or marked or (el["id"] or "") in s.required_for
                    or (path or "") in s.required_for or (q_marked and not grouped and not own))
        if el["type"] == "file":
            # Workable names its upload through aria-labelledby; the <label> around it only says «Choose file»
            # (Modash, 2026-12-13).
            if ref := (el.get("labelledby") or "").split():
                named = _element_text(html, ref[0])
                label = _split_label(named)[0] if named else label
            ident = f'{el["id"] or ""} {el["name"] or ""} {path or ""}'
            if _RESUME_ID.search(ident) and not re.search(r"resume|cv", label, re.I):
                label = "Resume/CV"
            elif _LETTER_ID.search(ident) and not re.search(r"cover", label, re.I):
                label = "Cover Letter"
        if grouped:
            kind = "radio" if el["type"] == "radio" else "checkboxes"
            name = (f"path:{path}" if by_path else None) or el["name"] or el["id"] or label
            group = groups.get((kind, name))
            if group is None:
                key = (f'[data-field-path="{_q(path)}"] input[type="checkbox"]' if by_path
                       else f'[name="{_q(name)}"]')
                group = FormField(key=key, label=q_label or name, kind=kind, required=q_marked or required
                                  or (path or "") in s.required_for)
                groups[(kind, name)] = group
                fields.append(group)
            group.options.append(label or el["value"] or "")
            group.required = group.required or el["required"] or q_marked
            continue
        if el["id"]:
            key = _id_key(el["id"])
        elif el["name"]:
            key = f'[name="{_q(el["name"])}"]'
        elif path and el["type"] == "combobox":
            key = f'[data-field-path="{_q(path)}"] input[role="combobox"]'
        elif path and el["type"] == "date":
            key = f'[data-field-path="{_q(path)}"] input'
        else:
            key = None
        if key is None or not label:
            continue
        kind = {"select": "select", "textarea": "textarea", "file": "file", "checkbox": "checkbox",
                "email": "email", "tel": "tel", "url": "url", "combobox": "combobox", "number": "number",
                "date": "date"}.get(el["type"], "text")
        fields.append(FormField(key=key, label=label, kind=kind, required=required, options=el["options"]))
    return fields
