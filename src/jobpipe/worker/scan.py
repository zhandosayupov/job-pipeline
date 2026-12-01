"""Find the fields of an application form in page HTML (stdlib only, so it is unit-tested on fixtures).

Each field gets a key the page can fill again: `#id` when the element has an id that is a CSS
identifier, `[id="..."]` for other ids, else `[name="..."]`, else a selector through the question's
container (`[data-field-path="..."] ...`, Ashby).

Labels come from <label for> (pointing at the element or at its question container), an enclosing
<label>, aria-label, placeholder or name. Required: the `required` attribute, aria-required, a
label ending in "*", or a label whose class says required (Ashby).

Kinds beyond plain inputs:
  combobox  an input with role="combobox" (Greenhouse react-select, Ashby autocomplete): a value is
            typed and an option picked from the list it opens; options are read in the browser.
  buttons   a question answered by buttons (Ashby yes/no: `<button data-option="yes">`).
Radio buttons with one name are one field whose options are their labels.
"""

from __future__ import annotations

import re
from html.parser import HTMLParser

from ..services.forms import FormField

_SKIP_TYPES = {"hidden", "submit", "button", "reset", "image", "search"}
_CSS_IDENT = re.compile(r"^-?[A-Za-z_][A-Za-z0-9_-]*$")
_SERVICE = re.compile(r"recaptcha|hcaptcha|cf-turnstile|honeypot", re.I)
_RESUME_ID = re.compile(r"resume|(^|[_-])cv($|[_-])", re.I)
_LETTER_ID = re.compile(r"cover_?letter", re.I)


def _q(value: str) -> str:
    return value.replace("\\", "\\\\").replace('"', '\\"')


def _id_key(id_: str) -> str:
    """`#id` when the id is a CSS identifier; else `[id="..."]` (Ashby ids start with a digit, and
    `#3b20...` is not a valid selector)."""
    return f"#{id_}" if _CSS_IDENT.match(id_) else f'[id="{_q(id_)}"]'


def _clean(text: str) -> str:
    return " ".join(text.split())


class _Scanner(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.labels_for: dict[str, str] = {}
        self.required_for: set[str] = set()
        self.elements: list[dict] = []
        self.buttons: dict[str, list[str]] = {}          # question path -> button options
        self._label: dict | None = None
        self._select: dict | None = None
        self._option: dict | None = None
        self._button: dict | None = None
        self._div_depth = 0
        self._paths: list[tuple[str, int]] = []           # (data-field-path, div depth)

    @property
    def _path(self) -> str | None:
        return self._paths[-1][0] if self._paths else None

    def handle_starttag(self, tag, attrs):
        a = {k: (v or "") for k, v in attrs}
        if tag == "div":
            self._div_depth += 1
            if a.get("data-field-path"):
                self._paths.append((a["data-field-path"], self._div_depth))
        if tag == "label":
            self._label = {"for": a.get("for"), "text": [], "inputs": [],
                           "required": "required" in (a.get("class") or "").lower()}
        elif tag == "button" and a.get("data-option") and self._path:
            self._button = {"option": a["data-option"], "text": []}
        elif tag in ("input", "select", "textarea"):
            default = "select" if tag == "select" else "textarea" if tag == "textarea" else "text"
            typ = (a.get("type") or default).lower()
            if typ in _SKIP_TYPES or _SERVICE.search(a.get("id", "") + " " + a.get("name", "")):
                return
            if a.get("role") == "combobox" and typ == "text":
                typ = "combobox"
            el = {
                "tag": tag, "type": typ, "id": a.get("id"), "name": a.get("name"), "aria": a.get("aria-label"),
                "placeholder": a.get("placeholder"), "labelledby": a.get("aria-labelledby"),
                "required": "required" in a or a.get("aria-required") == "true",
                "options": [], "label": None, "path": self._path,
            }
            self.elements.append(el)
            if self._label is not None:
                self._label["inputs"].append(el)
            if tag == "select":
                self._select = el
        elif tag == "option" and self._select is not None:
            self._option = {"value": a.get("value"), "text": []}

    def handle_endtag(self, tag):
        if tag == "div":
            if self._paths and self._paths[-1][1] == self._div_depth:
                self._paths.pop()
            self._div_depth -= 1
        elif tag == "label" and self._label is not None:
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
            self.buttons.setdefault(self._path or "", []).append(text)
            self._button = None
        elif tag == "option" and self._option is not None and self._select is not None:
            text = _clean("".join(self._option["text"]))
            if text and (self._option["value"] or "") != "":
                self._select["options"].append(text)
            self._option = None
        elif tag == "select":
            self._select = None

    def handle_data(self, data):
        if self._option is not None:
            self._option["text"].append(data)
        elif self._button is not None:
            self._button["text"].append(data)
        elif self._label is not None:
            self._label["text"].append(data)


def scan_form(html: str) -> list[FormField]:
    s = _Scanner()
    s.feed(html)
    fields: list[FormField] = []
    radios: dict[str, FormField] = {}
    done_paths: set[str] = set()

    for path, options in s.buttons.items():        # Ashby yes/no questions
        label = s.labels_for.get(path, "").rstrip(" *").strip()
        if label:
            fields.append(FormField(key=f'[data-field-path="{_q(path)}"]', label=label, kind="buttons",
                                    required=path in s.required_for or s.labels_for.get(path, "").endswith("*"),
                                    options=options))
            done_paths.add(path)

    for el in s.elements:
        path = el["path"]
        if path in done_paths and el["type"] == "checkbox":
            continue                                 # the hidden checkbox behind yes/no buttons
        label = (s.labels_for.get(el["id"] or "") or el["label"]
                 or (s.labels_for.get(path or "") if el["type"] != "radio" else "")
                 or el["aria"] or el["placeholder"] or el["name"] or "").strip()
        required = (el["required"] or label.endswith("*") or (el["id"] or "") in s.required_for
                    or (path or "") in s.required_for)
        label = label.rstrip(" *").strip()
        if el["type"] == "file":
            ident = f'{el["id"] or ""} {el["name"] or ""} {path or ""}'
            if _RESUME_ID.search(ident) and not re.search(r"resume|cv", label, re.I):
                label = "Resume/CV"
            elif _LETTER_ID.search(ident) and not re.search(r"cover", label, re.I):
                label = "Cover Letter"
        if el["type"] == "radio":
            name = el["name"] or el["id"] or label
            group = radios.get(name)
            if group is None:
                group_label = s.labels_for.get(path or "", "").rstrip(" *").strip() or name
                group = FormField(key=f'[name="{_q(name)}"]', label=group_label, kind="radio", required=required)
                radios[name] = group
                fields.append(group)
            group.options.append(label)
            group.required = group.required or required
            continue
        if el["id"]:
            key = _id_key(el["id"])
        elif el["name"]:
            key = f'[name="{_q(el["name"])}"]'
        elif path and el["type"] == "combobox":
            key = f'[data-field-path="{_q(path)}"] input[role="combobox"]'
        else:
            key = None
        if key is None or not label:
            continue
        kind = {"select": "select", "textarea": "textarea", "file": "file", "checkbox": "checkbox",
                "email": "email", "tel": "tel", "url": "url", "combobox": "combobox"}.get(el["type"], "text")
        fields.append(FormField(key=key, label=label, kind=kind, required=required, options=el["options"]))
    return fields
