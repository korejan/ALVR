#!/usr/bin/env python3
"""Summarise packet loss in an ALVR server session log.

The server writes a "Statistics" event about every 100 ms while streaming. This prints the
session totals and every loss burst (time, length, packets lost, unrecoverable frames), so
sessions can be compared, e.g. before and after a router change.

    tools/alvr-loss-summary.py                  # reads ~/alvr_session_log.txt
    tools/alvr-loss-summary.py --keep           # also archives the log under ~/alvr-netdiag/
    tools/alvr-loss-summary.py path/to/log.txt

The server writes the log only with "Log to disk" turned on (dashboard, Extra tab; off by default in
release builds). It overwrites it on its next start: run this (with --keep) first.
"""
import json
import os
import re
import shutil
import sys
import time

LINE = re.compile(r"(\d+):(\d+):(\d+)\.(\d+) .*?#(\{.*\})#")
BURST_GAP_S = 2.0  # loss events closer together than this count as one burst


def clock(t):
    return "%02d:%02d:%02d" % (t // 3600 % 24, t % 3600 // 60, t % 60)


def read_stats(path):
    rows = []
    connection = 0  # stored in each row: the server's counters restart with every connection
    with open(path, "rb") as f:
        for raw in f:
            if b'"id":"ClientConnected"' in raw:
                connection += 1
                continue
            if b'"Statistics"' not in raw or b"GraphStatistics" in raw:
                continue
            m = LINE.match(raw.decode("utf-8", "replace"))
            if not m:
                continue
            try:
                d = json.loads(m.group(5))["data"]
            except (ValueError, KeyError):
                continue
            h, mi, s, frac = m.group(1, 2, 3, 4)
            t = int(h) * 3600 + int(mi) * 60 + int(s) + float("0." + frac)
            while rows and t < rows[-1]["t"] - 43200:  # the log has no date: past midnight
                t += 86400
            d["t"] = t
            # In case the event is missing: the totals only step back on a new connection.
            if rows and rows[-1]["connection"] == connection and d["totalPackets"] < rows[-1]["totalPackets"]:
                connection += 1
            d["connection"] = connection
            rows.append(d)
    return rows


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    keep = "--keep" in sys.argv
    path = args[0] if args else os.path.expanduser("~/alvr_session_log.txt")
    try:
        rows = read_stats(path)
        written = time.localtime(os.path.getmtime(path))
    except OSError as e:
        sys.exit('%s\nIs "Log to disk" turned on (dashboard, Extra tab)?' % e)
    if not rows:
        sys.exit("no Statistics events in %s (no stream in that server run?)" % path)

    if keep:
        stamp = time.strftime("%Y%m%d-%H%M%S", written)
        dest = os.path.expanduser("~/alvr-netdiag/session-logs")
        os.makedirs(dest, exist_ok=True)
        shutil.copy2(path, os.path.join(dest, "alvr_session_log-%s.txt" % stamp))
        print("archived to %s/alvr_session_log-%s.txt" % (dest, stamp))

    bursts = []  # [start, end, lost, fec_failures]
    sent = lost = failed = 0
    zero = {"totalPackets": 0, "packetsLostTotal": 0, "fecFailureTotal": 0, "connection": None}
    # The lost total can step back: a packet that arrives late is taken off again. Take it off
    # the rows that counted it (the latest ones), so the total only grows within a connection.
    for i in range(len(rows) - 2, -1, -1):
        d, later = rows[i], rows[i + 1]
        if later["connection"] == d["connection"]:
            d["packetsLostTotal"] = min(d["packetsLostTotal"], later["packetsLostTotal"])
    prev = zero
    connection_start = 0  # index of the first burst of the current connection
    streamed = 0  # seconds, without the pauses between connections, as the log has no dates
    for d in rows:
        if d["connection"] != prev["connection"]:
            prev = zero
            connection_start = len(bursts)
        else:
            streamed += max(0, d["t"] - prev["t"])  # the clock can be set back
        sent += d["totalPackets"] - prev["totalPackets"]
        dl = max(0, d["packetsLostTotal"] - prev["packetsLostTotal"])
        df = max(0, d["fecFailureTotal"] - prev["fecFailureTotal"])
        lost += dl
        failed += df
        if dl or df:
            if len(bursts) > connection_start and d["t"] - bursts[-1][1] < BURST_GAP_S:
                bursts[-1][1] = d["t"]
                bursts[-1][2] += dl
                bursts[-1][3] += df
            else:
                bursts.append([d["t"], d["t"], dl, df])
        prev = d

    rate = sorted(d["sentRate"] for d in rows)[len(rows) // 2]
    # Events have no date: an old one here means that the last sessions were not logged.
    print("log last written on %s" % time.strftime("%a %Y-%m-%d at %H:%M", written))
    print("session %s -> %s (streamed %.1f min), median send rate %.0f Mbps, FEC %d%% at end"
          % (clock(rows[0]["t"]), clock(rows[-1]["t"]), streamed / 60, rate, rows[-1]["fecPercentage"]))
    print("packets sent %d, lost %d (%.4f%%), unrecoverable frames %d, loss bursts %d"
          % (sent, lost, 100.0 * lost / max(sent, 1), failed, len(bursts)))
    for start, end, dl, df in bursts:
        print("  %s  %4.1f s  lost %6d  unrecoverable frames %3d" % (clock(start), end - start, dl, df))


if __name__ == "__main__":
    main()
