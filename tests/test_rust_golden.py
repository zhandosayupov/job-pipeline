"""The answers the Rust version is tested against are still the answers of the Python code (ADR 0049)."""
import importlib.util
import json
import sys

import pytest

from .conftest import REPO


@pytest.mark.skipif(sys.version_info[:2] != (3, 12), reason="html.parser differs between versions; the VM has 3.12")
@pytest.mark.parametrize("tool", sorted(p.stem for p in (REPO / "tools").glob("rust_golden*.py")))
def test_golden_file_is_current(tool, monkeypatch):
    monkeypatch.syspath_prepend(REPO / "tools")
    spec = importlib.util.spec_from_file_location(tool, REPO / "tools" / f"{tool}.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    have = json.loads(mod.OUT.read_text(encoding="utf-8"))
    want = json.loads(mod.dump(mod.build()))
    for key in want:
        for old, new in zip(have[key], want[key], strict=True):
            assert old == new, f"{key}: run `uv run python tools/{tool}.py`, then fix the Rust tests"
    assert have.keys() == want.keys()
