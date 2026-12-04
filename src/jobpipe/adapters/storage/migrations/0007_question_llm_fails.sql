-- 0007: «🤖 LLM» on a question runs in the background (the queue message moves on at once);
-- failed LLM attempts are counted, and after policy.question_llm_max_fails the button is not shown.

ALTER TABLE questions ADD COLUMN llm_fails INTEGER NOT NULL DEFAULT 0;
ALTER TABLE questions ADD COLUMN llm_queued_at TEXT;
