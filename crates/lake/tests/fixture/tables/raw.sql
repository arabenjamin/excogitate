-- Every raw table has this shape: when it came, from which source, and the
-- row as the source gave it.
CREATE TABLE IF NOT EXISTS raw.readings (received_at TIMESTAMPTZ, source VARCHAR, body JSON);
CREATE TABLE IF NOT EXISTS raw.events (received_at TIMESTAMPTZ, source VARCHAR, body JSON);
CREATE TABLE IF NOT EXISTS raw.documents (received_at TIMESTAMPTZ, source VARCHAR, body JSON);
CREATE TABLE IF NOT EXISTS raw.unread (received_at TIMESTAMPTZ, source VARCHAR, body JSON);
