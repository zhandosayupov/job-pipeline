"""Typed view of `applications.data_json`.

Every reader and writer of application data goes through `ApplicationData`, so writing a misspelt key
raises AttributeError instead of adding a silent new key. The JSON on disk is unchanged: only keys that were in the
row or were assigned since are written back (`exclude_unset`), and unknown keys (old rows, retention's
keep_fields such as company/title/url) are kept as extras. No migration.
"""
from __future__ import annotations

import json
import sqlite3
from typing import Any

from pydantic import BaseModel, ConfigDict, Field


class ApplicationData(BaseModel):
    model_config = ConfigDict(extra="allow")

    # created by cards / set by the owner
    manual: bool = False                    # the owner submits it (protected company or «Черновик»)
    approved_cv: bool = False
    auto_approved: bool = False
    # tailoring
    artifacts: dict[str, str] = Field(default_factory=dict)   # tex / pdf / letter / plan -> path
    notes: list[str] = Field(default_factory=list)
    blocked: list[str] = Field(default_factory=list)          # truth-gate findings
    blocked_notified: bool = False
    tailored_at: str | None = None
    # applying
    platform: str | None = None
    attempt: int = 0
    manual_notified: bool = False
    form: dict[str, Any] = Field(default_factory=dict)       # resolve_for(): manifest, hash, unanswered, ...
    decision: dict[str, Any] | None = None                    # {"route": ..., "reasons": [...]}
    screenshots: list[str] = Field(default_factory=list)
    deferred_until: str | None = None
    dry_run_done: bool = False
    captcha_retries: int = 0
    login_retries: int = 0
    unknown_retries: int = 0
    submit_attempt: int = 0
    changed_refills: int = 0
    requeues: int = 0                       # daily requeues after a failure (3 tries, then the owner)
    owner_manual: bool = False              # 3 tries failed: the owner submits it or drops it (/pending)
    later_at: str | None = None             # /pending «Позже»: sorts after the others

    def __setattr__(self, name: str, value: Any) -> None:
        # extra="allow" would take `data.captcha_retry = 1` as a new key: only declared fields are written
        if name not in type(self).model_fields and not name.startswith("_"):
            raise AttributeError(f"ApplicationData has no field {name!r}")
        super().__setattr__(name, value)

    @classmethod
    def from_json(cls, raw: str | None) -> ApplicationData:
        return cls.model_validate(json.loads(raw or "{}"))

    def to_json(self) -> str:
        return json.dumps(self.model_dump(mode="json", exclude_unset=True), ensure_ascii=False)

    def clear(self, *keys: str) -> None:
        """Back to the default and off disk (the old `data.pop(k, None)`)."""
        for k in keys:
            if k not in type(self).model_fields:
                raise AttributeError(k)
            setattr(self, k, type(self).model_fields[k].get_default(call_default_factory=True))
            self.__pydantic_fields_set__.discard(k)


def load(conn: sqlite3.Connection, app_id: str) -> ApplicationData:
    row = conn.execute("SELECT data_json FROM applications WHERE id = ?", (app_id,)).fetchone()
    if row is None:
        raise KeyError(app_id)
    return ApplicationData.from_json(row[0])


def save(conn: sqlite3.Connection, app_id: str, data: ApplicationData) -> None:
    conn.execute("UPDATE applications SET data_json = ? WHERE id = ?", (data.to_json(), app_id))
