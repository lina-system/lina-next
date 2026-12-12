ALTER TABLE memory.sources
    ADD COLUMN published_on date,
    ADD COLUMN period_start date,
    ADD COLUMN period_end date,
    ADD CONSTRAINT sources_period_order CHECK (
        (period_start IS NULL AND period_end IS NULL) OR
        (period_start IS NOT NULL AND period_end IS NOT NULL AND period_start <= period_end)
    );
