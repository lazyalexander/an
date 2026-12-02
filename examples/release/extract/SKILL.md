Select public release facts and remove internal entries. Bind `release` to `release.json`.
Run `python3 /spool/code/process.py --provenance` and declare `facts.json` and `blocks.json` as outputs.
Fan out facts.json to release-announce, release-faq and release-chart.
