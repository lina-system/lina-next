-- Every embedding request the core sends leaves a row in the usage ledger too (lina#825, part of lina#596): `index` for a batch of
-- memory rows, `search` for a search's query (on the turn that searched), `probe` for the check of the model at
-- startup (of no agent). `texts` is how many texts the request sent; a chat call sent none and leaves it NULL.
-- `usage` stays what the gateway sent: NULL for a reply that carried none, which is not a failure and is not zero.
-- Rollback: once no row is `index`, `search` or `probe`:
--     ALTER TABLE public.model_calls DROP CONSTRAINT model_calls_texts_check, DROP COLUMN texts,
--         DROP CONSTRAINT model_calls_purpose_check, ADD CONSTRAINT model_calls_purpose_check CHECK (purpose IN (
--         'turn','goal_turn','summary','extraction','promotion','consolidation','person','sentence','subagent',
--         'comparison'));

ALTER TABLE public.model_calls
    DROP CONSTRAINT model_calls_purpose_check,
    ADD CONSTRAINT model_calls_purpose_check CHECK (purpose IN (
        'turn', 'goal_turn', 'summary', 'extraction', 'promotion', 'consolidation', 'person', 'sentence',
        'subagent', 'comparison', 'index', 'search', 'probe'
    )),
    ADD COLUMN texts integer,
    ADD CONSTRAINT model_calls_texts_check
        CHECK ((purpose IN ('index', 'search', 'probe')) = (texts IS NOT NULL) AND (texts IS NULL OR texts >= 1));
