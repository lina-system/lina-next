-- The pull request the core opens for a code run's pushed branch (lina#649). A pull request is the branch of one
-- repository, so a task that pushes under another branch name later opens another pull request and the earlier one is
-- never rewritten. Runs that push the same branch share its pull request, and a retry moves its head: head_at is when
-- the head last moved. base is the branch the run's work was checked against.
-- goals.pull_request_checks holds the core's own checks of a run's pushed head, one row for each check of each run.
-- A row names the run that was checked and the head that was checked, so a result is never read for another commit and
-- two runs that ended on one commit keep their results apart. A run is checked once, so rows are inserted and never
-- changed. at is the time the check ran, so the rows of one run read in the order the checks ran.
-- The review of a run is not stored here: it is read from the run's own verdict.
-- runs_by_pull_request serves the reads of the runs of one pull request: its runs and its reviews.
-- Rollback: UPDATE goals.runs SET pull_request = NULL WHERE pull_request LIKE '/forge/pulls/%'; DROP INDEX
-- goals.runs_by_pull_request;
-- DROP TABLE goals.pull_request_checks; DROP TABLE goals.pull_requests;
CREATE TABLE goals.pull_requests (
    pull_request_id uuid PRIMARY KEY,
    task_id uuid NOT NULL REFERENCES goals.tasks (task_id),
    repo text NOT NULL CHECK (repo <> ''),
    branch text NOT NULL CHECK (branch <> ''),
    base text NOT NULL CHECK (base <> ''),
    head text NOT NULL CHECK (head <> ''),
    opened_at timestamptz NOT NULL DEFAULT now(),
    head_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (repo, branch)
);

CREATE TABLE goals.pull_request_checks (
    run_id uuid NOT NULL REFERENCES goals.runs (run_id),
    name text NOT NULL CHECK (name <> ''),
    pull_request_id uuid NOT NULL REFERENCES goals.pull_requests (pull_request_id),
    head text NOT NULL CHECK (head <> ''),
    passed boolean NOT NULL,
    detail text,
    at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (run_id, name)
);
CREATE INDEX pull_request_checks_by_pull_request ON goals.pull_request_checks (pull_request_id);
CREATE INDEX runs_by_pull_request ON goals.runs (pull_request) WHERE pull_request IS NOT NULL;

GRANT SELECT, INSERT, UPDATE ON goals.pull_requests TO lina_app;
GRANT SELECT, INSERT ON goals.pull_request_checks TO lina_app;
