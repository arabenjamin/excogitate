-- The layers: raw (what each source gave, as given), clean (typed, one row per
-- thing), marts (what questions and reports read), and ops, the lake's own
-- record of its runs.
CREATE SCHEMA IF NOT EXISTS raw;
CREATE SCHEMA IF NOT EXISTS clean;
CREATE SCHEMA IF NOT EXISTS marts;
CREATE SCHEMA IF NOT EXISTS ops;

-- Each transform run: which, when, how long, the rows it left or its error
-- (then the table is as the last run that worked left it), and why it ran:
-- `hourly`, or `append` and the tables whose new rows it followed.
CREATE TABLE IF NOT EXISTS ops.transform_runs (ran_at TIMESTAMPTZ, name VARCHAR, millis BIGINT, rows_out BIGINT, error VARCHAR, cause VARCHAR);

-- Each housekeeping step: when, which, how long, the rows DuckLake answered
-- with, or its error.
CREATE TABLE IF NOT EXISTS ops.housekeeping_runs (ran_at TIMESTAMPTZ, step VARCHAR, millis BIGINT, rows_out BIGINT, error VARCHAR);
