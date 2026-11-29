SELECT EXISTS (
    SELECT 1
    FROM pv_version output, pv_version source, json_each(output.material, '$.bindings') port
    WHERE output.artifact = ?1 AND output.version = ?2
      AND source.artifact = ?3 AND source.version = ?4 AND source.task = output.task
      AND (
          (json_type(port.value, '$.blocks') IS NULL
           AND json_extract(port.value, '$.revision') = json_extract(source.material, '$.revision')
           AND json_extract(port.value, '$.source') IS json_extract(source.material, '$.input')
           AND coalesce(json_extract(port.value, '$.run'), json_extract(port.value, '$.attempt'))
               IS json_extract(source.material, '$.attempt'))
          OR EXISTS (
              SELECT 1 FROM json_each(port.value, '$.blocks') b
              WHERE json_extract(b.value, '$.artifact') = source.artifact
                AND json_extract(b.value, '$.version') = source.version
                AND json_extract(b.value, '$.block') = ?5
          )
      )
)
