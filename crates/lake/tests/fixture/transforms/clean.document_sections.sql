-- Each document as last read (one taken out of its repo is gone), cut into
-- its sections: what memory searches (the lake's /search, rebuilt after
-- each run). An old one says so in `status`.
CREATE OR REPLACE TABLE clean.document_sections AS
WITH latest AS (
    SELECT DISTINCT ON (body->>'repo', body->>'path') body
    FROM raw.documents
    ORDER BY body->>'repo', body->>'path', received_at DESC
)
SELECT (body->>'repo') || ':' || (body->>'path') || '#' || (i + 1) AS id,
       body->>'repo' AS repo,
       body->>'path' AS path,
       body->>'url' AS url,
       body->>'title' AS title,
       body->>'status' AS status,
       body->>'commit' AS "commit",
       i + 1 AS section,
       body->'sections'->(i::BIGINT)->>'heading' AS heading,
       body->'sections'->(i::BIGINT)->>'text' AS text
FROM latest, range(coalesce(json_array_length(body->'sections'), 0)::BIGINT) AS t(i)
WHERE NOT coalesce((body->>'removed')::BOOLEAN, false)
ORDER BY repo, path, section;
