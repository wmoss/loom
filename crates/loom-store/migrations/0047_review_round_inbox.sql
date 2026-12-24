-- Review rounds enqueue into the conversation inbox under their own
-- identity: the inbox keeps its stable delivery_key as the primary key and
-- gains the round it belongs to, so the session's lane can trace and order
-- per-round feedback.
ALTER TABLE conversation_inbox ADD COLUMN round_id INTEGER;
