-- 0008: mute mode (ADR 0037): the messages the bot held back while the owner asked for quiet. They come as ONE
-- digest when the quiet ends; the cards they carried stay reachable in /pending, /questions and /todo.

CREATE TABLE held_messages (
  id         INTEGER PRIMARY KEY,
  created_at TEXT NOT NULL,                  -- the first time this text was held
  text       TEXT NOT NULL UNIQUE,           -- a retried alert with the same text is counted in n, not stored again
  buttons    INTEGER NOT NULL DEFAULT 0,     -- 1: it was a card with buttons
  n          INTEGER NOT NULL DEFAULT 1
);
