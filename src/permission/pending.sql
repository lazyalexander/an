SELECT body FROM objects INDEXED BY pending_request_by_task_turn
WHERE kind='request' AND json_extract(body,'$.task')=?1 AND json_extract(body,'$.turn')=?2
  AND json_extract(body,'$.state')='pending'
ORDER BY rowid
