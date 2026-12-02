SELECT body, json_extract(body,'$.graph_port') AS port, rowid FROM objects INDEXED BY request_by_graph_attempt
WHERE kind='request' AND json_extract(body,'$.task')=?1
  AND json_extract(body,'$.graph_attempt')=?2 AND json_extract(body,'$.graph_port') IS NOT NULL
UNION ALL
-- Before graph_attempt was persisted, presentation requests recorded the
-- attempt in details[0] and the binding name in scope[1].
SELECT body, json_extract(body,'$.scope[1]') AS port, rowid FROM objects INDEXED BY legacy_presentation_by_attempt
WHERE kind='request' AND json_extract(body,'$.task')=?1 AND json_extract(body,'$.details[0]')=?2
  AND json_extract(body,'$.graph_attempt') IS NULL AND json_extract(body,'$.operation') IN ('preview','publish')
  AND json_array_length(body,'$.scope')=3 AND json_array_length(body,'$.details')=2
ORDER BY rowid
