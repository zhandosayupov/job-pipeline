import json

import pytest

from jobpipe.services.app_data import ApplicationData


def test_round_trip_keeps_only_present_keys():
    raw = json.dumps({"approved_cv": True, "artifacts": {"pdf": "/x/cv.pdf"}})
    d = ApplicationData.from_json(raw)
    assert d.approved_cv and d.artifacts["pdf"] == "/x/cv.pdf"
    assert d.captcha_retries == 0 and d.form == {}
    assert json.loads(d.to_json()) == json.loads(raw)       # defaults are not written


def test_empty_and_null_rows_load():
    assert ApplicationData.from_json(None).to_json() == "{}"
    assert ApplicationData.from_json("").platform is None


def test_unknown_keys_survive():
    d = ApplicationData.from_json('{"company": "Acme", "tailored_at": "2026-01-01T00:00:00Z"}')
    d.attempt += 1
    assert json.loads(d.to_json()) == {"company": "Acme", "tailored_at": "2026-01-01T00:00:00Z", "attempt": 1}


def test_assignment_is_written_and_clear_removes():
    d = ApplicationData.from_json('{"form": {"hash": "h"}, "decision": {"route": "ask"}, "dry_run_done": true}')
    d.login_retries += 1
    d.clear("form", "decision", "dry_run_done")
    assert json.loads(d.to_json()) == {"login_retries": 1}
    assert d.form == {} and d.decision is None


def test_clear_rejects_typos():
    with pytest.raises(AttributeError):
        ApplicationData().clear("captcha_retry")
    with pytest.raises(AttributeError):
        ApplicationData().captcha_retry = 1


def test_wrong_type_fails_loudly():
    with pytest.raises(ValueError):
        ApplicationData.from_json('{"captcha_retries": "many"}')
