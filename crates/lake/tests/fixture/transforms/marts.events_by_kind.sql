-- How often each kind of event came.
CREATE OR REPLACE TABLE marts.events_by_kind AS
SELECT body->>'kind' AS kind, count(*) AS events
FROM raw.events
GROUP BY ALL
ORDER BY ALL;
