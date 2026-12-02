import base64
import json
import os
import sys
from html import escape
from pathlib import Path

inputs = Path(os.environ.get("AN_INPUT_DIR", "/input"))
out = Path(os.environ.get("AN_OUTPUT_DIR", "/output"))
blocks = []
with (out / "release-page.html").open("wb") as page:
    def cited(text, tag, artifact, block):
        page.write(f"<{tag}>".encode())
        start = page.tell()
        page.write(text.encode())
        source = {"artifact": artifact, "version": 1, "block": block}
        blocks.append({"id": f"{artifact}-{block}", "text": text, "bytes": [start, page.tell()],
                       "cites": [{"relation": "based_on", "source": source}]})
        page.write(f"</{tag}>\n".encode())

    page.write(b'<!doctype html>\n<html lang="en"><meta charset="utf-8">'
               b'<meta name="viewport" content="width=device-width, initial-scale=1">'
               b'<title>Release notes</title><style>:root{color-scheme:light dark}'
               b'body{max-width:46rem;margin:auto;padding:2rem;font:1rem/1.6 system-ui}'
               b'figure{margin:0}img{width:100%;max-width:36rem}</style><main>\n')
    for artifact, heading, prefix in (("announce", "Release announcement", "sentence"),
                                      ("faq", "Release FAQ", "line")):
        tag = "h1" if artifact == "announce" else "h2"
        page.write(f'<section id="{artifact}"><{tag}>{heading}</{tag}>\n'.encode())
        lines = (inputs / artifact / f"{artifact}.md").read_text().splitlines()
        paragraphs = [line for line in lines[1:] if line]
        for index, line in enumerate(paragraphs, 1):
            question = artifact == "faq" and line.startswith("## ")
            text = line[3:] if question else line
            cited(escape(text), "h3" if question else "p", artifact, f"{prefix}-{index}")
        page.write(b"</section>\n")
    image = base64.b64encode((inputs / "chart/metrics.svg").read_bytes()).decode("ascii")
    page.write(b'<section id="chart"><h2>Metrics</h2>')
    cited(f'<img alt="Release metrics, before and after" src="data:image/svg+xml;base64,{image}">',
          "figure", "chart", "bars")
    page.write(b"</section></main></html>\n")
if "--provenance" in sys.argv:
    (out / "blocks.json").write_text(json.dumps({"page": blocks}))
