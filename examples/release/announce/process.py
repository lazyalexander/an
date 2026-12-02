import json
import os
import sys
from pathlib import Path

inputs = Path(os.environ.get("AN_INPUT_DIR", "/input"))
out = Path(os.environ.get("AN_OUTPUT_DIR", "/output"))
facts = json.loads((inputs / "facts/facts.json").read_bytes())
blocks = []
with (out / "announce.md").open("wb") as stream:
    stream.write(b"# Release announcement\n")
    for fact in facts:
        if fact["kind"] == "version":
            sentence = f'Welcome to version {fact["value"]}.'
        elif fact["kind"] in ("features", "fixes"):
            sentence = fact["text"]
        else:
            continue
        stream.write(b"\n")
        start = stream.tell()
        stream.write(sentence.encode())
        source = {"artifact": "facts", "version": 1, "block": fact["id"]}
        blocks.append({"id": f"sentence-{len(blocks)+1}", "text": sentence,
                       "bytes": [start, stream.tell()], "cites": [{"relation": "based_on", "source": source}]})
        stream.write(b"\n")
if "--provenance" in sys.argv:
    (out / "blocks.json").write_text(json.dumps({"announce": blocks}))
