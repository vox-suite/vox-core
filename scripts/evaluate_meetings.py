"""Evaluate labeled meeting retrieval without logging topics, passages or credentials."""
import json
import math
import os
import statistics
import sys
import time
import urllib.request


def search(arguments):
    body = dict(jsonrpc="2.0", id=1, method="tools/call",
                params=dict(name="search_meetings", arguments=arguments))
    req = urllib.request.Request("https://api.callvox.in/v1/mcp/meetings",
                                 json.dumps(body).encode(), {
                                     "Authorization": "Bearer " + os.environ["VOX_ACCESS_TOKEN"],
                                     "Content-Type": "application/json",
                                     "Accept": "application/json, text/event-stream"})
    with urllib.request.urlopen(req, timeout=60) as response:
        result = json.load(response)["result"]
    if result.get("isError"):
        raise RuntimeError("Meeting search unavailable. Check permissions.")
    return list(dict.fromkeys(p["reference"]["meeting_id"]
                              for p in result["structuredContent"]["passages"]))


def evaluate(cases):
    scores = []
    elapsed = []
    for case in cases:
        expected = set(case["expected"])
        if not expected:
            raise ValueError("Expected meeting IDs are required")
        start = time.monotonic()
        ids = search(case["arguments"])
        elapsed.append(round((time.monotonic() - start) * 1000))
        scores.append([bool(expected.intersection(ids[:k])) for k in (1, 3)]
                      + [len(expected.intersection(ids)) / len(expected)])
    if not scores:
        raise ValueError("No evaluation cases")
    print(dict(zip(("hit@1", "hit@3", "recall"), map(statistics.mean, zip(*scores)))),
          dict(n=len(scores), median_ms=statistics.median(elapsed),
               p95_ms=sorted(elapsed)[math.ceil(len(scores)*.95)-1]))


if __name__ == "__main__":
    evaluate(json.load(sys.stdin))
