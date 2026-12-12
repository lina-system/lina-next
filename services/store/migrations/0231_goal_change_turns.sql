-- A goal's plan change names the turn that saved it (lina#827): the turn that added a task, the turn that dropped it,
-- and the turn that recorded a decision, each written in the transaction of the change. A turn that ended before it
-- finished can then be told apart: what it saved has its id, and nothing else does. The two task columns are kept
-- apart so a later drop never takes the place of the turn that added the task. A row stored before this migration, or
-- saved outside a turn, keeps NULL, which says nothing about which turn saved it.
-- A turn stored before this migration has changes_named false: the plan changes it saved name no turn, so what it
-- saved is not known. Every turn after it has true.
-- Rollback: ALTER TABLE goals.tasks DROP COLUMN added_turn, DROP COLUMN dropped_turn;
--     ALTER TABLE goals.decisions DROP COLUMN turn_id; ALTER TABLE talk.turns DROP COLUMN changes_named;

ALTER TABLE goals.tasks ADD COLUMN added_turn uuid, ADD COLUMN dropped_turn uuid;
ALTER TABLE goals.decisions ADD COLUMN turn_id uuid;
CREATE INDEX tasks_added_turn ON goals.tasks (added_turn) WHERE added_turn IS NOT NULL;
CREATE INDEX decisions_turn ON goals.decisions (turn_id) WHERE turn_id IS NOT NULL;
ALTER TABLE talk.turns ADD COLUMN changes_named boolean NOT NULL DEFAULT false;
ALTER TABLE talk.turns ALTER COLUMN changes_named SET DEFAULT true;
