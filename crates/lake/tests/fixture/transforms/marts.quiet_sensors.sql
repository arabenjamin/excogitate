-- The sensors not heard from for a day: it asks the time, so every hourly run
-- makes it again.
CREATE OR REPLACE TABLE marts.quiet_sensors AS
SELECT sensor, max(taken_at) AS last_heard
FROM clean.readings
GROUP BY sensor
HAVING max(taken_at) < now() - INTERVAL 1 DAY
ORDER BY sensor;
