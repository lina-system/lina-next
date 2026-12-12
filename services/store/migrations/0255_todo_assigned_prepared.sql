-- The agent that prepares a to-do before the person acts (lina#60), kept apart from keeper, the agent that asked, and
-- the one record of what it prepared: `line` is what is done so far, `file` the result ({"run", "name"}, or null),
-- `needs` what still needs the person (or null), `by` the agent that wrote it, `at` its time in epoch seconds. A new
-- record replaces the earlier one. Both columns are NULL on every to-do from before this migration, and on any to-do
-- nobody assigned or prepared.
-- Rollback: ALTER TABLE goals.todos DROP COLUMN prepared, DROP COLUMN assigned_agent;

ALTER TABLE goals.todos ADD COLUMN assigned_agent text REFERENCES world.agents (agent_id);
ALTER TABLE goals.todos ADD COLUMN prepared jsonb
    CHECK (prepared IS NULL OR (jsonb_typeof(prepared) = 'object' AND prepared ?& ARRAY['line', 'by', 'at']));
