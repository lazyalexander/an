"""Parse the existing benchmarks without changing their measured workloads."""
import re


def parse(check_id, text):
    measurements = []
    if check_id == "projections-bench":
        scale = None
        for line in text.splitlines():
            size = re.fullmatch(r"(\d+) unrelated edges; 200 reads per projection", line)
            if size:
                scale = int(size[1])
            match = re.fullmatch(r"(sources|impact|history): median ([\d.]+) us, p95 ([\d.]+) us", line)
            if match and scale is not None:
                measurements.append(dict(metric=match[1], unrelated=scale,
                                         median_us=float(match[2]), p95_us=float(match[3])))
        expected = {(metric, scale) for metric in ("sources", "impact", "history") for scale in (0, 50000)}
        if len(measurements) != 6 or {(m["metric"], m["unrelated"]) for m in measurements} != expected:
            raise ValueError("Missing projection benchmark measurements")
    elif check_id == "inbox-bench":
        medians = re.findall(r"^median ([\d.]+) us;", text, re.MULTILINE)
        wait = re.search(r"writer blocked for ([\d.]+) ms with 20 ms busy timeout", text)
        if len(medians) != 2 or not wait:
            raise ValueError("Missing inbox benchmark measurements")
        measurements = [dict(metric="inbox", unrelated=scale, median_us=float(value))
                        for scale, value in zip((0, 50000), medians)]
        measurements.append(dict(metric="writer_wait", milliseconds=float(wait[1])))
    return measurements
