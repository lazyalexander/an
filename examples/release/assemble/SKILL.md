Assemble the announcement, FAQ and chart for confirmed publication. Bind `announce` to `announce.md`, `faq` to `faq.md`, `chart` to `metrics.svg`.
Run `python3 /spool/code/process.py --provenance` and declare `release-page.html` and `blocks.json` as outputs.
Bind only release-page.html to doc on this spool’s confirm-release surface. Publish that file through a delivery node after the person answers confirmed=true. End without publishing if declined.
