#!/usr/bin/env bash
# Capture network evidence while an ALVR/ALXR stream is running, to tell apart
#   - loss in the air / in the router      (pings to the headset drop too)
#   - loss inside the server's send path   (qdisc drops rise on this PC)
#   - loss inside the headset's recv path  (UDP RcvbufErrors rise on the headset; needs adb)
#
# Run it on the server PC during a stream, once in a good session and once in a bad one:
#   tools/alvr-netdiag.sh -l bad            # 60 s capture, headset address from adb
#   tools/alvr-netdiag.sh -l good -d 120 -i <headset ip>
#
# The headset part is optional and used when adb sees a device (USB or `adb connect <ip>`);
# set ANDROID_SERIAL if more than one device is attached. The server's statistics are included if it
# logs them: turn on "Log to disk" (dashboard, Extra tab; off by default in release builds).
set -u
export LC_ALL=C # the summary looks for ping's English output

DURATION=60
HEADSET=
LABEL=session
SESSION_LOG="$HOME/alvr_session_log.txt"

while getopts "d:i:l:s:h" opt; do
    case "$opt" in
        d) DURATION=$OPTARG ;;
        i) HEADSET=$OPTARG ;;
        l) LABEL=$OPTARG ;;
        s) SESSION_LOG=$OPTARG ;;
        *) sed -n '1d;/^#/!q;p' "$0"; exit 1 ;;
    esac
done

ADB=$(command -v adb || echo "$HOME/Android/Sdk/platform-tools/adb")
HAVE_ADB=0
if [ -x "$ADB" ] && [ "$(timeout 5 "$ADB" get-state 2>/dev/null)" = "device" ]; then
    HAVE_ADB=1
    HEADSET=${HEADSET:-$("$ADB" shell ip route | sed -n 's/.* dev wlan0 .* src \([0-9.]*\).*/\1/p' | head -1)}
fi
[ -n "$HEADSET" ] || { echo "no headset address from adb: give it with -i" >&2; exit 1; }

OUT="${ALVR_NETDIAG_DIR:-$HOME/alvr-netdiag}/$(date +%Y%m%d-%H%M%S)-$LABEL"
mkdir -p "$OUT" || exit 1

IFACE=$(ip -o route get "$HEADSET" 2>/dev/null | sed -n 's/.* dev \([^ ]*\).*/\1/p')
ROUTER=$(ip route | awk '/^default/ {print $3; exit}')

echo "output: $OUT"
echo "headset=$HEADSET router=$ROUTER iface=$IFACE duration=${DURATION}s adb=$HAVE_ADB"

snapshot() { # $1 = before|after
    grep '^Udp:' /proc/net/snmp >"$OUT/server-udp-$1.txt"
    tc -s qdisc show dev "$IFACE" >"$OUT/server-qdisc-$1.txt" 2>&1
    ip -s -s link show "$IFACE" >"$OUT/server-link-$1.txt" 2>&1
    ethtool -S "$IFACE" 2>/dev/null | grep -iE 'pause|drop|err|miss|fifo' >"$OUT/server-ethtool-$1.txt"
    # Pause frames received: the router telling this PC to stop sending for a moment.
    ethtool -I -a "$IFACE" 2>/dev/null | grep -i 'pause_frames' >"$OUT/server-pause-$1.txt"
    if [ "$HAVE_ADB" = 1 ]; then
        "$ADB" shell "grep '^Udp:' /proc/net/snmp" >"$OUT/headset-udp-$1.txt" 2>&1
        # Cumulative radio scan time: a rise during the stream means the headset radio went
        # off-channel to scan, even when the framework scan log shows nothing.
        "$ADB" shell "dumpsys wifi 2>/dev/null | grep radioScanTimeMs | head -1" >"$OUT/headset-scantime-$1.txt" 2>/dev/null
    fi
}

# Print "name delta" for every counter of a /proc/net/snmp "Udp:" pair of lines.
udp_delta() { # $1 = before file, $2 = after file
    paste -d' ' <(sed -n 1p "$1") <(sed -n 2p "$1") <(sed -n 2p "$2") | awk '{
        n = NF / 3
        for (i = 2; i <= n; i++) printf "  %-14s %d\n", $i, $(i + 2 * n) - $(i + n)
    }'
}

snapshot before
trap 'kill $(jobs -p) 2>/dev/null' EXIT # background jobs of a script ignore Ctrl-C
PIDS=()
# Unmarked ping: uses the best-effort WiFi queue.
ping -D -i 0.2 -w "$DURATION" "$HEADSET" >"$OUT/ping-headset-besteffort.txt" 2>&1 & PIDS+=($!)
# Same DSCP mark (EF, 0xb8) as the stream sockets: uses whichever WiFi queue the router maps EF to.
ping -D -i 0.2 -Q 0xb8 -w "$DURATION" "$HEADSET" >"$OUT/ping-headset-ef.txt" 2>&1 & PIDS+=($!)
# Wired hop only, as a control.
ping -D -i 0.2 -w "$DURATION" "$ROUTER" >"$OUT/ping-router.txt" 2>&1 & PIDS+=($!)

if [ "$HAVE_ADB" = 1 ]; then
    "$ADB" shell 'cat /proc/sys/net/core/rmem_max /proc/sys/net/core/rmem_default /proc/sys/net/core/wmem_max' \
        >"$OUT/headset-socket-limits.txt" 2>&1
    "$ADB" logcat -v time -T 1 >"$OUT/headset-logcat.txt" 2>&1 & LOGCAT_PID=$!
    (
        end=$((SECONDS + DURATION))
        while [ $SECONDS -lt $end ]; do
            echo "=== $(date +%T)"
            "$ADB" shell cmd wifi status 2>&1
            # Channel width, if the headset has iw (best effort).
            "$ADB" shell 'iw dev 2>/dev/null | grep -E "channel|width"' 2>/dev/null
            sleep 5
        done
    ) >"$OUT/headset-wifi-samples.txt" & PIDS+=($!)
fi

wait "${PIDS[@]}"
[ "$HAVE_ADB" = 1 ] && kill "$LOGCAT_PID" 2>/dev/null
snapshot after
# The server overwrites this log on its next start. Skip one that was not written to meanwhile.
[ "$SESSION_LOG" -nt "$OUT/server-udp-before.txt" ] && cp -p "$SESSION_LOG" "$OUT/alvr_session_log.txt"
if [ "$HAVE_ADB" = 1 ]; then
    # Holds "WifiScoreReport": a row every 3 s with RSSI, link speeds, beacon count, tx retries and
    # received packets/s, plus the scan history. Headset and PC clocks can differ by minutes.
    "$ADB" shell dumpsys wifi >"$OUT/headset-dumpsys-wifi.txt" 2>&1
    "$ADB" shell dumpsys wifiscanner >"$OUT/headset-dumpsys-wifiscanner.txt" 2>&1
    echo "headset clock minus PC clock (s): $(($("$ADB" shell date +%s) - $(date +%s)))" >"$OUT/clock-offset.txt"
fi

{
    echo "== ALVR netdiag summary ($LABEL, ${DURATION}s, $(date))"
    for f in ping-router ping-headset-besteffort ping-headset-ef; do
        echo "-- $f"
        grep -E 'packets transmitted|rtt min' "$OUT/$f.txt" | sed 's/^/  /'
    done
    echo "-- server UDP counter deltas (SndbufErrors: sends that had to wait, a loss only if the qdisc dropped too)"
    udp_delta "$OUT/server-udp-before.txt" "$OUT/server-udp-after.txt" | grep -E 'Datagrams|Errors'
    echo "-- server qdisc on $IFACE (compare 'dropped' before/after)"
    grep -h -m1 'dropped' "$OUT/server-qdisc-before.txt" "$OUT/server-qdisc-after.txt" | sed 's/^/  /'
    echo "-- server pause frames before/after (rx_pause_frames rising: the router held this PC back)"
    for when in before after; do
        sed "s/^ */  $when: /" "$OUT/server-pause-$when.txt" 2>/dev/null
    done
    if [ "$HAVE_ADB" = 1 ]; then
        echo "-- headset UDP counter deltas (RcvbufErrors > 0: packets arrived but the client read too slowly)"
        udp_delta "$OUT/headset-udp-before.txt" "$OUT/headset-udp-after.txt" 2>/dev/null | grep -E 'Datagrams|Errors'
        echo "-- headset radio scan time before/after (ms, cumulative)"
        cat "$OUT/headset-scantime-before.txt" "$OUT/headset-scantime-after.txt" 2>/dev/null | sed 's/^/  /'
        echo "-- headset socket limits (rmem_max, rmem_default, wmem_max)"
        tr '\n' ' ' <"$OUT/headset-socket-limits.txt"; echo
        echo "-- headset WiFi link (distinct values seen; DFS = 5 GHz channels 52-144)"
        # Drop the "Max Supported ... Link speed" capability fields: only the live rates matter.
        sed -E 's/Max Supported [RT]x Link speed: *[0-9]+//g' "$OUT/headset-wifi-samples.txt" >"$OUT/headset-wifi-live.txt"
        grep -oE '(Frequency|RSSI|Link speed|Rx Link speed|Tx Link speed): *-?[0-9]+' \
            "$OUT/headset-wifi-live.txt" | sort | uniq -c | sed 's/^/  /'
        for mhz in $(grep -oE 'Frequency: *[0-9]+' "$OUT/headset-wifi-samples.txt" | grep -oE '[0-9]+' | sort -u); do
            ch=$(((mhz - 5000) / 5))
            dfs=no
            [ "$mhz" -ge 5260 ] && [ "$mhz" -le 5720 ] && dfs=YES
            [ "$mhz" -lt 5000 ] && { ch="2.4GHz band"; dfs="n/a (not on 5 GHz!)"; }
            [ "$mhz" -ge 5955 ] && { ch="$(((mhz - 5950) / 5)) (6 GHz)"; }
            echo "  $mhz MHz -> primary channel $ch, primary on DFS: $dfs"
        done
        # Frequency is only the primary 20 MHz channel (160 MHz on 36 also spans DFS 52-64).
        # 2 streams at 80 MHz top out at 1201 Mbps, so anything faster means 160 MHz is in use.
        maxspeed=$(grep -oE 'Link speed: *[0-9]+' "$OUT/headset-wifi-live.txt" | grep -oE '[0-9]+' | sort -n | tail -1)
        if [ -n "$maxspeed" ]; then
            if [ "$maxspeed" -gt 1201 ]; then
                echo "  max link speed $maxspeed Mbps -> 160 MHz link: on 5 GHz this always includes DFS channels"
            else
                echo "  max link speed $maxspeed Mbps -> consistent with 80 MHz or narrower"
            fi
        fi
        grep -oE 'width: [0-9]+ MHz' "$OUT/headset-wifi-samples.txt" | sort | uniq -c | sed 's/^/  /'
        # The hub's beacons report channel busy time as 0-255; the headset records it every 3 s.
        echo "-- hub channel utilisation as seen in its beacons (percent busy: min / median / max, samples)"
        grep -oE 'channel_utilization=[0-9]+' "$OUT/headset-dumpsys-wifi.txt" 2>/dev/null | cut -d= -f2 | sort -n |
            awk '{v[NR]=$1} END {if (NR) printf "  %.0f%% / %.0f%% / %.0f%%  (%d samples, whole headset log, not only this capture)\n", v[1]/2.55, v[int((NR+1)/2)]/2.55, v[NR]/2.55, NR; else print "  not available"}'
        # The headset's WiFi service logs the frequencies of its hub link (STA) and of the
        # controllers' WiFi Direct link (P2P) whenever it re-plans them.
        echo "-- hub-link / controller-link frequencies logged by the headset during the capture"
        grep -aE 'OculusWifi.*(blocked freq|chosen new freq)|P2P-GROUP-STARTED|CH_SWITCH' "$OUT/headset-logcat.txt" |
            sed -E 's/^[0-9-]+ ([0-9:]+)\.[0-9]+ [A-Z]\/([A-Za-z_]+)\( *[0-9]+\): /\1 \2: /' | cut -c1-150 | tail -8 | sed 's/^/  /'
        echo "-- client socket buffer lines from logcat"
        grep -iE 'socket (send |recv )?buffer' "$OUT/headset-logcat.txt" |
            sed -E 's/^[0-9-]+ [0-9:.]+ //; s/\( *[0-9]+\)//' | sort | uniq -c | sort -rn | head -8 | sed 's/^/  /'
    else
        echo "-- no adb device: headset counters and WiFi channel not captured"
    fi
    if [ -f "$OUT/alvr_session_log.txt" ]; then
        echo "-- last server Statistics event"
        grep -a '"Statistics"' "$OUT/alvr_session_log.txt" | tail -1 | cut -c1-400 | sed 's/^/  /'
        echo "-- losses in the server log, since the server was started (unrecoverable: too many for FEC)"
        "$(dirname "$0")/alvr-loss-summary.py" "$OUT/alvr_session_log.txt" 2>&1 | sed 's/^/  /'
    else
        echo "-- no server statistics: $SESSION_LOG was not written to (is \"Log to disk\" on? was there a stream?)"
    fi
} | tee "$OUT/summary.txt"
