import json
import os
import sys
from pathlib import Path

inputs = Path(os.environ.get("AN_INPUT_DIR", "/input"))
out = Path(os.environ.get("AN_OUTPUT_DIR", "/output"))
facts = json.loads((inputs / "facts/facts.json").read_bytes())
blocks = []
with (out / "faq.md").open("wb") as stream:
    stream.write(b"# Release FAQ\n")
    for fact in facts:
        if fact["kind"] not in ("known_issues", "fixes"):
            continue
        source = {"artifact": "facts", "version": 1, "block": fact["id"]}
        for field, prefix in (("question", b"## "), ("text", b"")):
            stream.write(b"\n" + prefix)
            start = stream.tell()
            stream.write(fact[field].encode())
            blocks.append({"id": f"line-{len(blocks)+1}", "text": fact[field],
                           "bytes": [start, stream.tell()], "cites": [{"relation": "based_on", "source": source}]})
            stream.write(b"\n")
if "--provenance" in sys.argv:
    (out / "blocks.json").write_text(json.dumps({"faq": blocks}))
