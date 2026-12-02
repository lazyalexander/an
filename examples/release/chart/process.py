import json
import os
import sys
from html import escape
from pathlib import Path

inputs = Path(os.environ.get("AN_INPUT_DIR", "/input"))
out = Path(os.environ.get("AN_OUTPUT_DIR", "/output"))
metrics = [f for f in json.loads((inputs / "facts/facts.json").read_bytes()) if f["kind"] == "metrics"]
height = 54 + 96 * len(metrics)
parts = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 520 {height}" role="img" aria-labelledby="title">',
         '<title id="title">Release metrics, before and after</title>',
         '<rect width="100%" height="100%" fill="#fafafa"/>',
         '<g font-family="sans-serif" font-size="15" fill="#172530">',
         '<text x="14" y="28" font-weight="bold">Release metrics · before and after</text>']
for index, metric in enumerate(metrics):
    top = 56 + index * 96
    scale = max(metric["before"], metric["after"]) or 1
    parts.append(f'<text x="14" y="{top}" font-weight="bold">{escape(metric["label"])}</text>')
    for series, offset, color in (("before", 22, "#56677d"), ("after", 46, "#007664")):
        value = metric[series]
        width = value / scale * 300
        y = top + offset
        parts.extend([f'<text x="14" y="{y}">{series.title()}</text>',
                      f'<rect x="74" y="{y-13}" width="{width:.2f}" height="14" fill="{color}"/>',
                      f'<text x="{84+width:.2f}" y="{y}">{value} {escape(metric["unit"])}</text>'])
svg = "\n".join([*parts, "</g></svg>"])
(out / "metrics.svg").write_bytes(svg.encode())
if "--provenance" in sys.argv:
    cites = [{"relation": "based_on", "source": {"artifact": "facts", "version": 1, "block": m["id"]}}
             for m in metrics]
    block = {"id": "bars", "text": svg, "bytes": [0, len(svg.encode())], "cites": cites}
    (out / "blocks.json").write_text(json.dumps({"chart": [block]}))
