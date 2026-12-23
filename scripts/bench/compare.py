"""Check transcript and word-end parity and summarize two native profile logs."""
import argparse
import json
from pathlib import Path
from statistics import median


def read(path):
    rows = [json.loads(line) for line in path.read_text(encoding="utf-8-sig").splitlines()]
    if not rows or rows[0]["stage"] != "load":
        raise ValueError(f"{path} has no load record")
    paired = rows[0].get("role") is None
    if not paired and rows[-1]["stage"] != "drop":
        raise ValueError(f"{path} has no teardown record")
    outputs = {}
    times = {}
    for row in rows[1:]:
        if row["stage"] == "drop":
            continue
        for role in ("interim", "final") if paired else (row["role"],):
            result = row[role] if paired else row
            key = (role, row.get("clip"), row["iteration"])
            if key in outputs:
                raise ValueError(f"duplicate sample {key} in {path}")
            outputs[key] = (result["text"], result["ends"])
            if row["iteration"] > 0:
                times.setdefault(role, []).append(result["ms"])
    if not outputs:
        raise ValueError(f"{path} has no decodes")
    summary = {"load_ms": rows[0]["ms"], "peak_kib": max((r["peak_kib"] for r in rows if r["peak_kib"] is not None), default=None)}
    if not paired:
        summary["read_bytes"] = rows[0]["read_bytes"]
        summary["loaded_kib"] = rows[0]["rss_kib"]
    for role, values in times.items():
        summary[f"{role}_median_ms"] = median(values)
    return outputs, summary


def compare(before, after):
    old, baseline = read(before)
    new, current = read(after)
    if old.keys() != new.keys():
        raise ValueError(f"different sample sets {old.keys() ^ new.keys()}")
    for key in old:
        if old[key] != new[key]:
            raise ValueError(f"transcript or word ends changed for {key}")
    return {"matched": len(old), "before": baseline, "after": current}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    args = parser.parse_args()
    print(json.dumps(compare(args.before, args.after), indent=2))
