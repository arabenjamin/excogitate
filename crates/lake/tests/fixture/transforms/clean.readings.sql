-- Each reading once, typed: a sensor that sends one again corrects it.
CREATE OR REPLACE TABLE clean.readings AS
SELECT DISTINCT ON (sensor, taken_at)
       body->>'sensor' AS sensor,
       (body->>'at')::TIMESTAMPTZ AS taken_at,
       (body->>'value')::DOUBLE AS value
FROM raw.readings
WHERE body->>'sensor' IS NOT NULL
ORDER BY sensor, taken_at, received_at DESC;
