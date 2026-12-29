-- Each sensor's day: how many readings, and their mean.
CREATE OR REPLACE TABLE marts.readings_daily AS
SELECT sensor, (taken_at AT TIME ZONE 'UTC')::DATE AS day, count(*) AS readings, avg(value) AS mean
FROM clean.readings
GROUP BY ALL
ORDER BY ALL;
