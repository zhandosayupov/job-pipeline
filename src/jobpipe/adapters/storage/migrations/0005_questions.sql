-- 0005: form questions the knowledge base could not answer (ADR 0030). Asked once in Telegram;
-- the owner's answer goes to kb/answers.yaml and every application that waited on it is filled again.

CREATE TABLE questions (
  id           INTEGER PRIMARY KEY,
  pattern      TEXT NOT NULL UNIQUE,              -- regex the answer is saved under (company -> .+)
  label        TEXT NOT NULL,                     -- the question as the form asked it first
  kind         TEXT NOT NULL,                     -- text | textarea | combobox | buttons | radio | select | ...
  options_json TEXT NOT NULL DEFAULT '[]',
  state        TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'answered', 'skipped')),
  answer       TEXT,
  app_ids_json TEXT NOT NULL DEFAULT '[]',        -- applications waiting on it
  created_at   TEXT NOT NULL,
  answered_at  TEXT
);
