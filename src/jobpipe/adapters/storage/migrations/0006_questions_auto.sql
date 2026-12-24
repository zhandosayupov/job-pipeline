-- 0006: open form questions go to the LLM in batches first (ADR 0032); the owner is asked only about
-- what it could not answer from the KB. auto_tried_at marks a question the batch pass already tried.

ALTER TABLE questions ADD COLUMN auto_tried_at TEXT;
