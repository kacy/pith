#!/usr/bin/env python3
"""Time the command-line tools in tools/ against the usual ones and Blood's.

    bench/tools_bench.py [name...]

Builds pgrep, pjq, pawk, pfd and pdu with both backends, writes the input
files, and prints one Markdown table per tool. A name selects the rows that
contain it.

Every program of a row runs once unmeasured, and its output has to match
Pith's. Then each round runs all of them once, in a random order and from a
fresh copy of the file. The table has the median, start of the process
included. A row whose outputs differ is marked with a star.

Settings, all from the environment:
  PITH         pith compiler (default: ./target/release/pith)
  LLVM         0 leaves out the arm built with PITH_BACKEND=llvm
  BLOOD_TOOLS  directory with Blood's bgrep, bjq, bawk2, bfd and bdu
  TRIALS       rounds (default: 7)
  DATA         directory for the input files (default: a temporary one)
  TREE         large directory to walk (default: /usr/include)
"""
import json
import os
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
os.chdir(ROOT)
PITH = os.environ.get("PITH", "./target/release/pith")
BLOOD = os.environ.get("BLOOD_TOOLS", "")
TRIALS = int(os.environ.get("TRIALS", "7"))
TREE = os.environ.get("TREE", "/usr/include")
STD = os.path.join(ROOT, "std")
WORK = tempfile.mkdtemp(prefix="tools_bench_")
DATA = os.environ.get("DATA", WORK)
BACKENDS = ["cranelift"] + (["llvm"] if os.environ.get("LLVM", "1") != "0" else [])

TSV, EVENTS, ARRAY, LOG = (os.path.join(DATA, n) for n in ("log.tsv", "events.ndjson", "array.json", "app.log"))


def write_data():
    rng = random.Random(7)
    with open(TSV, "w") as tsv, open(EVENTS, "w") as events, open(ARRAY, "w") as array:
        array.write("[")
        for i in range(500000):
            status = rng.choice([200, 200, 200, 404, 500])
            latency, size, user = rng.randint(1, 400), rng.randint(100, 90000), f"user{rng.randint(1, 9999)}"
            path, verb = f"/api/v1/item{i % 997}", rng.choice(["GET", "POST", "PUT", "DELETE"])
            tsv.write(f"2026-12-24T{i % 24:02}:{i % 60:02}\t{verb}\t{path}\t{status}\t{latency}\t{size}\n")
            record = {"id": i, "user": user, "status": status, "latency": latency, "bytes": size, "path": path}
            text = json.dumps(record, separators=(",", ":"))
            events.write(text + "\n")
            if i < 100000:
                array.write(("," if i else "") + text)
        array.write("]\n")
    levels = ["INFO", "INFO", "INFO", "INFO", "DEBUG", "DEBUG", "WARN", "ERROR"]
    with open(LOG, "w") as log:
        for i in range(1100000):
            note = "connection reset by peer" if rng.random() < 0.002 else "request completed"
            log.write(f"2026-12-24T{i % 24:02}:{i % 60:02} {rng.choice(levels)} worker-{i % 64} {note} "
                      f"path=/api/v1/item{i % 997} status={rng.choice([200, 404, 500])} us={rng.randint(1, 90000)}\n")


def rows():
    """name -> (pith tool, its arguments, Blood tool, arguments, other programs, what to compare)"""
    where = '$4 == "200" && $5 > 50'
    awk = 'BEGIN { FS = "\\t"; OFS = ":" } $4 == "200" && $5 > 50 '
    count, total = awk + "{ n++ } END { print n }", awk + '{ s += $6 } END { printf "%d\\n", s }'
    columns = awk + "{ print $1, $2 }"
    replace = awk + '{ n++; s += $6; gsub("item", "article", $3); c += length($3) } END { printf "%d %d %d\\n", n, s, c }'
    keep = "select(.status == 200 and .latency > 50)"
    tally = "reduce (inputs | %s) as $r (0; . + 1)" % keep
    summed = "reduce (inputs | %s) as $r (0; . + $r.bytes)" % keep

    def grep(where_, flags, pattern, one_worker=False):
        tree = os.path.isdir(where_)
        walk = ["--hidden", "--no-ignore"] if tree else []
        workers = (["-w", "1"], ["-j", "1"]) if one_worker else ([], [])
        # rg and bgrep always take a regex, and use -E for the text encoding
        ripgrep = [*walk, *workers[1], *[f for f in flags if f != "-E"], pattern, where_]
        return ("pgrep", [*walk, *workers[0], *flags, pattern, where_], "bgrep", ripgrep,
                {"rg": ["rg", *ripgrep], "grep": ["grep", *(["-r", "-I"] if tree else []), *flags, pattern, where_]}, "lines")

    def jq(args, script, workers=()):
        program = ["-n", script] if script.startswith("reduce") else args
        return ("pjq", [*workers, *args, EVENTS], "bjq", [*program, EVENTS], {"jq": ["jq", *program, EVENTS]}, "bytes")

    def awk_row(args, script, workers=()):
        return ("pawk", [*workers, "-F", "\t", "--where", where, *args, TSV], "bawk2", [script, TSV],
                {"gawk": ["gawk", script, TSV]}, "bytes")

    def find(flags, path, other, pattern="", one_worker=False):
        base = ["-H", "-I", *flags]
        workers = (["-w", "1"], ["-j", "1"]) if one_worker else ([], [])
        fd = ["-s", *base, *workers[1], pattern, path]
        return ("pfd", [*base, *workers[0], pattern, path], "bfd", fd,
                {"fd": ["fd", *fd], "find": ["find", path, "-mindepth", "1", *other]}, "lines")

    def usage(flags, path, one_worker=False, compare="lines"):
        workers = (["-w", "1"], ["-j", "1"]) if one_worker else ([], [])
        return ("pdu", [*flags, *workers[0], path], "bdu", [*flags, *workers[1], path], {"du": ["du", *flags, path]}, compare)
    return {
        "std/ literal -l": grep(STD, ["-l", "-F"], "spawn"),
        "std/ literal -n": grep(STD, ["-n", "-F"], "spawn"),
        "/usr/include literal -l": grep(TREE, ["-l", "-F"], "typedef"),
        "/usr/include literal -i -l": grep(TREE, ["-l", "-i", "-F"], "typedef"),
        "/usr/include regex -l": grep(TREE, ["-l", "-E"], "struct [a-z]+_ops"),
        "log literal -c (1 worker)": grep(LOG, ["-c", "-F"], "connection reset", True),
        "log literal -c": grep(LOG, ["-c", "-F"], "connection reset"),
        "log literal lines": grep(LOG, ["-F"], "connection reset"),
        "log literal -i -c": grep(LOG, ["-c", "-i", "-F"], "CONNECTION RESET"),
        "log regex -c, ERROR|WARN": grep(LOG, ["-c", "-E"], "ERROR|WARN"),
        "log regex -c, ERROR.*500": grep(LOG, ["-c", "-E"], "ERROR.*500"),
        "extract -r": jq(["-r", keep + " | .user"], ""),
        "project -c": jq(["-c", keep + " | {id, user, bytes}"], ""),
        "count": jq(["--count", keep], tally),
        "sum": jq(["--sum", "bytes", keep], summed),
        "sum (8 workers)": jq(["--sum", "bytes", keep], summed, ["-w", "8"]),
        "array extract -r": ("pjq", ["-r", ".[] | %s | .user" % keep, ARRAY], "bjq", ["-r", ".[] | %s | .user" % keep, ARRAY],
                             {"jq": ["jq", "-r", ".[] | %s | .user" % keep, ARRAY]}, "bytes"),
        "filter, count": awk_row(["--count"], count),
        "filter, sum": awk_row(["--sum", "$6"], total),
        "filter, sum (8 workers)": awk_row(["--sum", "$6"], total, ["-w", "8"]),
        "filter, print": awk_row(["-O", ":", "--print", "$1,$2"], columns),
        "filter, sum, gsub": awk_row(["--sum", "$6", "--gsub", "$3:item:article", "--stats"], replace),
        "filter, sum, gsub (8 workers)": awk_row(["--sum", "$6", "--gsub", "$3:item:article", "--stats"], replace, ["-w", "8"]),
        "std/ all files": find(["-t", "f"], STD, ["-type", "f"]),
        "/usr/include .h files": find(["-t", "f", "-e", "h"], TREE, ["-type", "f", "-name", "*.h"]),
        "/usr/include name has socket": find([], TREE, ["-name", "*socket*"], "socket"),
        "/usr/include depth 2": find(["-d", "2"], TREE, ["-maxdepth", "2"]),
        "/usr/include directories": find(["-t", "d"], TREE, ["-type", "d"]),
        "/usr/include .h files (1 worker)": find(["-t", "f", "-e", "h"], TREE, ["-type", "f", "-name", "*.h"], one_worker=True),
        "/usr/share/doc -sb": usage(["-sb"], "/usr/share/doc"),
        "std/ -sb": usage(["-sb"], STD),
        "/usr/include -sb": usage(["-sb"], TREE),
        # a file with two hard links counts for the directory a tool reaches
        # first, so only the total is the same everywhere
        "/usr/include -b -d 1": usage(["-b", "-d", "1"], TREE, compare="total"),
        "/usr/include -sb (1 worker)": usage(["-sb"], TREE, one_worker=True),
    }


def build():
    for backend in BACKENDS:
        os.makedirs(os.path.join(WORK, backend))
        for tool in ("pgrep", "pjq", "pawk", "pfd", "pdu"):
            subprocess.run([PITH, "build", f"tools/{tool}/{tool}.pith", "-o", os.path.join(WORK, backend, tool)],
                           env={**os.environ, "PITH_BACKEND": backend}, stdout=subprocess.DEVNULL, check=True)


def run(command):
    fresh = os.path.join(WORK, "fresh")
    shutil.copy(shutil.which(command[0]), fresh)
    start = time.perf_counter()
    done = subprocess.run([fresh, *command[1:]], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          env={**os.environ, "LC_ALL": "C"}, check=False)
    elapsed = (time.perf_counter() - start) * 1000
    os.remove(fresh)
    return elapsed, done


def comparable(out, compare):
    if compare == "bytes":
        return out
    lines = sorted(line.rstrip(b"/") for line in out.splitlines())
    return max(int(line.split()[0]) for line in lines) if compare == "total" else lines


def measure(name, arms, compare):
    outputs = {arm: comparable(run(command)[1].stdout, compare) for arm, command in arms.items()}
    differ = {arm for arm in arms if outputs[arm] != outputs["cranelift"]}
    for arm in differ:
        print(f"  {name}: {arm} differs: {str(outputs[arm])[:120]} / {str(outputs['cranelift'])[:120]}", file=sys.stderr)
    times = {arm: [] for arm in arms}
    for _ in range(TRIALS):
        for arm in random.sample(list(arms), len(arms)):
            times[arm].append(run(arms[arm])[0])
    return {arm: (statistics.median(t), arm in differ) for arm, t in times.items()}


def main():
    write_data()
    build()
    titles, tool_before = {"cranelift": "Cranelift", "llvm": "LLVM"}, None
    for name, (tool, args, blood_tool, blood_args, others, compare) in rows().items():
        if len(sys.argv) > 1 and not any(want in f"{tool} {name}" for want in sys.argv[1:]):
            continue
        arms = {backend: [os.path.join(WORK, backend, tool), *args] for backend in BACKENDS}
        if BLOOD:
            arms[blood_tool] = [os.path.join(BLOOD, blood_tool), *blood_args]
        arms.update(others)
        if tool != tool_before:
            print(f"\n| {tool} | " + " | ".join(titles.get(arm, arm) for arm in arms) + " |")
            print("|---|" + "---:|" * len(arms))
            tool_before = tool
        result = measure(name, arms, compare)
        print(f"| {name.replace('|', chr(92) + '|')} | " + " | ".join(f"{ms:.2f}{'*' if differs else ''}" for ms, differs in result.values()) + " |", flush=True)


try:
    main()
finally:
    shutil.rmtree(WORK)
