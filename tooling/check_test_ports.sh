#!/bin/sh
# refuse a regression case, a live test or an example that listens on a port
# inside linux's ephemeral range (32768-60999, the default
# `ip_local_port_range`), and two regression cases that use the same port.
#
# the kernel hands ports from that range to every outgoing connect(), and a
# client socket that closes first leaves its port in TIME_WAIT for 60 s with
# the reuse flag off. a later bind to that number fails with EADDRINUSE even
# with SO_REUSEADDR set, so a corpus program with a fixed port there fails
# whenever any program in the previous minute (or the ci runner itself) dialed
# out from that number. that happens a few times a week in ci, and never on a
# machine where nothing else is dialing.
#
# regression cases run at the same time, so two that share a port fail when
# they meet.
#
# only lines that name a port are inspected (a PORT constant, a listen or
# dial, a per-case helper that takes the port as an argument), so a count or
# a timeout in milliseconds that happens to fall in the range is not flagged.
set -u

awk '
    /PORT|port|listen\(|dial|addr|_case\(|_server\(/ {
        line = $0
        while (match(line, /[0-9]+/)) {
            n = substr(line, RSTART, RLENGTH) + 0
            before = RSTART > 1 ? substr(line, RSTART - 1, 1) : " "
            line = substr(line, RSTART + RLENGTH)
            if (n < 20000 || n > 60999 || before ~ /[A-Za-z0-9_.]/)
                continue
            if (n >= 32768) {
                printf "%s:%d: port %d is inside the ephemeral range 32768-60999\n", FILENAME, FNR, n
                bad = 1
            } else if (FILENAME ~ /^tests\/cases\//) {
                if (n in user && user[n] != FILENAME) {
                    printf "%s:%d: port %d is also in %s\n", FILENAME, FNR, n, user[n]
                    bad = 1
                }
                user[n] = FILENAME
            }
        }
    }
    END { exit bad ? 1 : 0 }
' tests/cases/*.pith tests/live/*.pith examples/*.pith || {
    echo "FAIL: regression cases, live tests and examples must listen outside the ephemeral port range, and each regression case needs a port of its own; use 20xxx or 21xxx (tests/cases), 20xxx (examples) or 24xxx (tests/live)"
    exit 1
}
echo "every test port is outside the ephemeral range, and no two regression cases share one"
