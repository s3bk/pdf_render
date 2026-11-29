#!/usr/bin/env python3
"""What a client should fetch, given what a page needs and what the link is.

Reads the JSON lines `xneed` writes (one document per line: `size`, the ranges
opening the document costs, and per-page ranges), and plays fetch strategies
against four links. The point is not to model HTTP exactly; it is to see which
strategy wins where, and what a strategy that is wrong for the link costs.

    python3 xneed_sim.py /tmp/xneed.jsonl [--docs-table]

Strategies (each is a decision, not a fixed schedule):

  whole      one request for the whole file
  tail       one request from the first needed byte to EOF
  head       one request from byte 0 to the last needed byte
  seg        the exact ranges, one request each (what the viewer does now)
  seg+gap    the same, but ranges closer than 8 KiB are joined
  costmerge  ranges joined while the gap costs less than a round trip,
             i.e. join while gap / B <= L, using this link's B and L
  pick       the cheapest of the above by predicted time, from numbers the
             xref gives before anything is fetched
  oracle     the best of the above in hindsight, as a lower bound

Cost model, deliberately plain: a cold connection is 3 RTT (TCP, TLS), each
batch of requests costs ceil(n/6) RTT (a browser's six per host), and every
unique byte costs 1/B. The tail and the head are measured from the page's own
needs: `open` is already in the cache when a page is asked for. `seg` pays one
extra RTT of discovery, because a page's ranges are only known once its objects
have been tried.

  t = (3 + ceil(n/6) + discovery) * L + unique bytes / B
"""
import argparse
import json
import math
import statistics

MB = 1e6

LINKS = [
    # name, bytes/s, RTT in seconds
    ("fast fibre    10 MB/s,  50 ms", 10 * MB, 0.050),
    ("slow fibre     5 MB/s, 200 ms", 5 * MB, 0.200),
    ("busy wifi      1 MB/s, 500 ms", 1 * MB, 0.500),
    ("broadband    100 kB/s, 500 ms", 0.1 * MB, 0.500),
]

CONCURRENCY = 6
CONNECT_RTT = 3


def merge(ranges, gap=0):
    """Sort and join ranges closer than `gap`; drop empties."""
    rs = sorted((s, s + n) for s, n in ranges if n > 0)
    out = []
    for s, e in rs:
        if out and s - out[-1][1] <= gap:
            out[-1] = (out[-1][0], max(out[-1][1], e))
        else:
            out.append((s, e))
    return out


def span(ranges, size):
    """Clip to the file and total the bytes."""
    rs = [(max(0, s), min(size, e)) for s, e in ranges if min(size, e) > max(0, s)]
    return rs, sum(e - s for s, e in rs)


def cost(batches, size, size_b, rtt, discovery=0):
    """Time for a list of batches, each a range set; bytes counted once."""
    unique, _ = span(merge([r for b in batches for r in b]), size)
    rtts = sum(max(1, math.ceil(len(b) / CONCURRENCY)) for b in batches if b)
    return (CONNECT_RTT + discovery + rtts) * rtt + sum(e - s for s, e in unique) / size_b


def strategies(need, size_b, rtt):
    if not need:
        return {}
    lo = min(s for s, _ in need)
    hi = max(e for _, e in need)
    return {
        "whole": [(0, 1 << 62)],  # clipped to the file by span()
        "tail": [(lo, 1 << 62)],
        "head": [(0, hi)],
        "seg": merge(need),
        "seg+gap": merge(need, 8192),
        "costmerge": merge(need, int(size_b * rtt)),
    }


def rule(need, size, size_b, rtt):
    """A decision a client can make from the xref alone, no cost model.

    Most of the file wanted -> the file; everything wanted in one end of it ->
    that end; otherwise the ranges, joined while a gap costs less than a round
    trip. Thresholds are on fractions of the file, so they do not need to know
    how fast the link is — only the joining does.
    """
    if not need:
        return []
    lo = min(s for s, _ in need)
    hi = max(e for _, e in need)
    need_bytes = sum(e - s for s, e in need)
    if need_bytes >= 0.5 * size:
        return [(0, size)]
    if size - lo <= 0.5 * size:
        return [(lo, size)]
    if hi <= 0.5 * size:
        return [(0, hi)]
    return merge(need, int(size_b * rtt))


def analyse(docs):
    rows = []
    for d in docs:
        if d.get("failed") or not d.get("pages"):
            continue
        size, opened = d["size"], d["open"]
        for p in d["pages"]:
            if not p.get("ok") or not p.get("ranges"):
                continue
            need = merge(p["ranges"])
            if not need:
                continue
            r = {
                "file": d["file"].split("files/")[-1],
                "page": p["p"],
                "size": size,
                "need_bytes": sum(e - s for s, e in need),
                "need_ranges": len(need),
                "lo": min(s for s, _ in need),
                "hi": max(e for _, e in need),
            }
            for name, b, rtt in LINKS:
                cand = strategies(need, b, rtt)
                cand["rule"] = rule(need, size, b, rtt)
                t, by = {}, {}
                for k, rs in cand.items():
                    t[k] = cost([opened, rs], size, b, rtt, discovery=1 if k.startswith("seg") else 0)
                    by[k] = span(merge(opened + rs), size)[1]
                pick = min(t, key=t.get)
                best = min(cand, key=lambda k: t[k])
                t["pick"], by["pick"], t["pick_name"] = t[pick], by[pick], pick
                t["oracle"], by["oracle"] = t[best], by[best]
                r[name] = t
                r[name + "_bytes"] = by
            rows.append(r)
    return rows


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("jsonl")
    ap.add_argument("--docs-table", action="store_true", help="per-document table for the biggest files")
    a = ap.parse_args()
    docs = [json.loads(l) for l in open(a.jsonl) if l.strip()]
    rows = analyse(docs)
    names = ["whole", "tail", "head", "seg", "seg+gap", "costmerge", "rule", "pick", "oracle"]
    print(f"{len(rows)} page(s) over {len({r['file'] for r in rows})} document(s); "
          f"median need {statistics.median(r['need_bytes'] for r in rows) / 1024:.0f} KiB "
          f"in {statistics.median(r['need_ranges'] for r in rows):.0f} ranges\n")

    for link, b, rtt in LINKS:
        print(f"== {link}  — one round trip buys {b * rtt / 1024:.0f} KiB")
        print("   strategy    mean    median      p90     worst   mean MiB")
        for k in names:
            ts = sorted(r[link][k] for r in rows)
            kib = statistics.mean(r[link + "_bytes"][k] for r in rows)
            p90 = ts[max(0, int(len(ts) * 0.9) - 1)]
            print(f"   {k:<10} {statistics.mean(ts):5.2f}s  {statistics.median(ts):6.2f}s  "
                  f"{p90:6.2f}s  {ts[-1]:6.2f}s  {kib / 1048576:7.2f}")
        wins = {}
        for r in rows:
            wins[r[link]["pick_name"]] = wins.get(r[link]["pick_name"], 0) + 1
        print("   picked: " + ", ".join(f"{k} {v}" for k, v in sorted(wins.items(), key=lambda kv: -kv[1])))
        saved = [r[link]["whole"] - r[link]["pick"] for r in rows]
        print(f"   pick vs whole: {statistics.mean(saved):+.2f}s mean, "
              f"{min(saved):+.2f}s .. {max(saved):+.2f}s\n")

    if a.docs_table:
        big = sorted({r["file"] for r in rows}, key=lambda f: -max(r["size"] for r in rows if r["file"] == f))[:6]
        print("== per document: whole / picked / oracle, seconds")
        for f in big:
            rs = [r for r in rows if r["file"] == f]
            size = rs[0]["size"] / 1048576
            cells = []
            for link, _, _ in LINKS:
                w = statistics.mean(r[link]["whole"] for r in rs)
                p = statistics.mean(r[link]["pick"] for r in rs)
                o = statistics.mean(r[link]["oracle"] for r in rs)
                cells.append(f"{w:6.2f}/{p:6.2f}/{o:6.2f}")
            print(f"   {f:<28} {size:6.2f} MiB  " + "  ".join(cells))
        print("   (columns: " + " | ".join(link.split()[0] + " " + link.split()[1] for link, _, _ in LINKS) + ")\n")


if __name__ == "__main__":
    main()
