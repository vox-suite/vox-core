"""Sum Core memory pilot interval counters from JSON lines on stdin.

Only fixed counter names and nonnegative integer counts leave this process.
Provide each replica's non-overlapping interval logs once.
"""
from collections import Counter
import json
import sys

KEYS = {
    "text_context", "text_recall", "text_no_match", "text_ambiguous",
    "text_unavailable", "text_provider_failure", "voice_recall", "voice_no_match",
    "voice_ambiguous", "voice_unavailable", "edit", "helpful", "wrong", "missed",
    "helpful_prior_session", "text_lookup_under_10ms", "text_lookup_under_100ms",
    "text_lookup_100ms_or_more",
}


def summarize(lines):
    counts = Counter()
    intervals = 0
    for line in lines:
        try:
            record = json.loads(line)
        except (ValueError, RecursionError):
            continue
        if not isinstance(record, dict) or record.get("event") != "memory_pilot":
            continue
        batch = record.get("counts")
        if not isinstance(batch, dict) or not batch:
            continue
        if any(key not in KEYS or type(n) is not int or n < 0 for key, n in batch.items()):
            raise ValueError("Invalid pilot interval or unsupported counter version")
        counts.update(batch)
        intervals += 1
    if not intervals:
        raise ValueError("No memory pilot intervals found")
    votes = counts["helpful"] + counts["wrong"]
    lookups = sum(n for key, n in counts.items() if key.startswith("text_lookup_"))
    return {
        "replica_intervals": intervals,
        "counts": dict(counts),
        "helpful_share_of_rated_matches": counts["helpful"] / votes if votes else None,
        "text_lookup_share_under_100ms": (
            1 - counts["text_lookup_100ms_or_more"] / lookups if lookups else None
        ),
    }


if __name__ == "__main__":
    try:
        print(json.dumps(summarize(sys.stdin), sort_keys=True, indent=2))
    except ValueError as error:
        sys.exit(str(error))
