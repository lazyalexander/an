import json
import os
import sys
from pathlib import Path

inputs = Path(os.environ.get("AN_INPUT_DIR", "/input"))
out = Path(os.environ.get("AN_OUTPUT_DIR", "/output"))
release = json.loads((inputs / "release/release.json").read_bytes())
facts = [{"id": "version", "kind": "version", "value": release["version"]}]
for kind in ("features", "fixes", "known_issues", "metrics"):
    for index, entry in enumerate(release[kind], 1):
        if entry.get("internal"):
            continue
        fields = ("label", "before", "after", "unit") if kind == "metrics" else ("text", "question")
        fact = {key: entry[key] for key in fields if key in entry}
        facts.append({"id": f"{kind}-{index}", "kind": kind, **fact})

# One compact row per fact keeps the byte range stable even for escaped JSON strings.
blocks = []
with (out / "facts.json").open("wb") as stream:
    stream.write(b"[\n")
    for i, fact in enumerate(facts):
        if i:
            stream.write(b",\n")
        text = json.dumps(fact, ensure_ascii=False)
        start = stream.tell()
        stream.write(text.encode())
        source = {"artifact": "release", "version": 1, "block": fact["id"]}
        blocks.append({"id": fact["id"], "text": text, "bytes": [start, stream.tell()],
                       "cites": [{"relation": "based_on", "source": source}]})
    stream.write(b"\n]\n")
if "--provenance" in sys.argv:
    (out / "blocks.json").write_text(json.dumps({"facts": blocks}))
