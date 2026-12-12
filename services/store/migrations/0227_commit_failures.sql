-- The commits of a run's files to the Desk that failed (lina#581), kept in the store so they outlast the log. A run's
-- failed passes are its rows in the order of n. Passes in a row with one cause share a row (passes, first_at, last_at),
-- since a full disk fails every pass; a pass with another cause opens the next row, so the order of the causes stays.
-- saved_at is set on the run's last row when a later commit saves the files. cause is one of the core's own words for
-- what failed, never the forge's output, which can name a URL with its sign-in. A row is never deleted.
-- goals.artifacts.committed_at is when the commit pass saved the file, NULL for files committed before this migration:
-- a goal's end that waited for its files past its day is told within a day of it.
-- The notice kind desk_failing tells the person that a run's files are not in the Desk yet.
-- Rollback: DROP TABLE goals.commit_failures; ALTER TABLE goals.artifacts DROP COLUMN committed_at; and put
-- notices_kind_check back without 'desk_failing' once no notice has that kind.
CREATE TABLE goals.commit_failures (
    run_id uuid NOT NULL REFERENCES goals.runs (run_id),
    n integer NOT NULL CHECK (n > 0),
    cause text NOT NULL CHECK (cause <> ''),
    passes integer NOT NULL DEFAULT 1 CHECK (passes > 0),
    first_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    last_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    saved_at timestamptz,
    PRIMARY KEY (run_id, n)
);
GRANT SELECT, INSERT, UPDATE ON goals.commit_failures TO lina_app;

ALTER TABLE goals.artifacts ADD COLUMN committed_at timestamptz;

ALTER TABLE talk.notices DROP CONSTRAINT notices_kind_check;
ALTER TABLE talk.notices ADD CONSTRAINT notices_kind_check
    CHECK (kind IN ('word', 'secret_write', 'tool_failing', 'channel_failing', 'channel_silent', 'desk_failing'));
