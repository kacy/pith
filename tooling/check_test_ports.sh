#!/bin/sh
# refuse a test program or an example with a port inside linux's ephemeral range
# (32768-60999, the default `ip_local_port_range`), and two of them with the same port.
#
# the kernel hands ports from that range to every outgoing connect(), and a
# client socket that closes first leaves its port in TIME_WAIT for 60 s with
# the reuse flag off. a later bind to that number fails with EADDRINUSE even
# with SO_REUSEADDR set, so a corpus program with a fixed port there fails
# whenever any program in the previous minute (or the ci runner itself) dialed
# out from that number. that happens a few times a week in ci, and never on a
# machine where nothing else is dialing.
#
# the programs of a suite can run at the same time, and so can two suites. two
# programs that share a port fail when they meet.
#
# a port often goes through a helper whose name says nothing about it. so in a
# program that uses sockets, every number from 17000 to 32767 is taken for a port,
# apart from 20000 and 30000, which are sizes and times. above that, sizes and
# times are common, and only lines that name a port are read. a program that counts
# up from a port to find a free one also uses the ports after it, which this check
# does not see.
set -u

uses_sockets='127\.0\.0\.1|localhost|tcp_|listen'
programs="$(git grep --untracked -lE "$uses_sockets" -- 'tests/*.pith' 'examples/*.pith' 'std/*.pith')"

awk '
    function refuse(why) {
        printf "%s:%d: %s\n", FILENAME, FNR, why
        bad = 1
    }
    /^[ \t]*#/ { next }
    /PORT *\+ *[0-9]/ { refuse("this check cannot see a port that is a sum: write the number") }
    {
        names_port = /PORT|(^|[^a-z])port|listen\(|dial|addr|_case\(|_server\(/
        line = $0
        while (match(line, /[0-9]+/)) {
            n = substr(line, RSTART, RLENGTH) + 0
            before = RSTART > 1 ? substr(line, RSTART - 1, 1) : " "
            line = substr(line, RSTART + RLENGTH)
            if (n < 17000 || n > 60999 || n % 10000 == 0 || before ~ /[A-Za-z0-9_.]/)
                continue
            if (n >= 32768) {
                if (names_port) refuse("port " n " is inside the ephemeral range 32768-60999")
            } else {
                if (n in user && user[n] != FILENAME) refuse("port " n " is also in " user[n])
                user[n] = FILENAME
            }
        }
    }
    END { exit bad ? 1 : 0 }
' $programs || {
    echo "FAIL: each test and example needs a port of its own from 17000 to 32767, outside the ephemeral range"
    exit 1
}
echo "every test port is outside the ephemeral range, and no two programs share one"
