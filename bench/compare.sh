#!/usr/bin/env bash
# run the cross-language benchmarks in bench/compare.list and print one table
# of median wall times for pith, go, rust, c and c++.
#
#   bench/compare.sh [name...]
#
# each line of bench/compare.list names a benchmark, its arguments and how to
# build each arm (see the header of that file). a name of the form
# <source>/<label> runs bench/<source>.pith with another set of arguments, and
# each source is built once. with names given, only those lines run; a source
# name selects all of its lines.
#
# every arm is built first, then run once unmeasured, and its output is checked
# against the pith arm's (see work_output), which is what says the arms did the
# same work. a benchmark whose outputs differ is still timed, but its row is
# marked. an arm that exits with an error is left out of that row.
#
# within a round every arm runs once, and the starting arm rotates from round
# to round, for the reason given in bench/http_sweep.sh: a fixed order hands
# whichever arm goes first the host's fresher state. every run gets a fresh copy
# of its program, because where a file happens to sit in memory moves some rows by
# up to 30%, and a copy that is used once turns that into noise between rounds.
# the copies go to TMPDIR, which should be in memory: on a disk, a fresh copy can
# add up to 9 ms to a run.
#
# settings, all from the environment:
#   PITH      pith compiler (default: ./target/release/pith)
#   TRIALS    rounds; the median is reported (default: 5)
#   CPUS      taskset cpu list for every run (default: 0-7,16-23, one ccd of a
#             9950x with its smt siblings)
#   WORKERS   PITH_GREEN_WORKERS, GOMAXPROCS, TOKIO_WORKERS and
#             TOKIO_WORKER_THREADS (default: 16)
#   LLVM      1 adds an arm for pith built with PITH_BACKEND=llvm (default: 0)
#   BLOOD     a blood compiler. adds an arm for each source that has a port in
#             bench/blood/<name>.blood (default: none)
#   CC, CXX   c and c++ compilers (default: cc and c++)
#   TMPDIR    directory in memory for the copies (default: /tmp)
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

pith=${PITH:-./target/release/pith}
trials=${TRIALS:-5}
cpus=${CPUS:-0-7,16-23}
workers=${WORKERS:-16}
list=bench/compare.list

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export PITH_GREEN_WORKERS=$workers GOMAXPROCS=$workers TOKIO_WORKERS=$workers TOKIO_WORKER_THREADS=$workers

# milliseconds since the epoch, to the microsecond
now_ms() {
    local ns
    ns=$(date +%s%N)
    echo "$((ns / 1000000)).$(((ns / 1000) % 1000))"
}

median() {
    tr ' ' '\n' | awk 'NF' | sort -g | awk '{ v[NR] = $1 } END {
        if (NR == 0) { print "-"; exit }
        if (NR % 2) print v[(NR + 1) / 2]
        else print (v[NR / 2] + v[NR / 2 + 1]) / 2
    }'
}

# the part of a run's output that says what work was done. a line's own
# check field is an awk program that picks it out; without one, it is the
# checksum and digest values when the output has any, else every line that
# does not report a time, a rate or memory.
work_output() {
    local check=$1 out
    # a program may write an image, and the shell cannot hold a zero byte
    out=$(tr -d '\000')
    if [ -n "$check" ]; then
        echo "$out" | awk "$check"
    elif echo "$out" | grep -qiE 'checksum|digest'; then
        echo "$out" | grep -oiE '(checksum|digest)[=: ]+[^ ]+'
    else
        echo "$out" | grep -aviE '[0-9.]+ ?(ms|ns|us|µs|s)\b|_(ms|ns|us)\b|elapsed|time|rate|rss|ns/op|per sec|/s\b' || true
    fi
}

# build one arm and print the command that runs it, or nothing to skip it.
# a build line is one of:
#   pith                     pith build bench/<name>.pith
#   go:<file or dir>         go build of a file, or of a module directory
#   rustc:<file>             rustc -O of one file
#   cargo:<dir>[:<binary>]   cargo build --release of a crate directory
#   cc:<file>                $CC -O2 of one c file
#   cxx:<file>               $CXX -O2 -std=c++20 of one c++ file
#   blood                    $BLOOD build of bench/blood/<name>.blood
#   -                        no arm
build_arm() {
    local name=$1 spec=$2
    local out=$work/$name.$3
    # a row may leave out an arm that another row of the same source builds
    [ "$spec" = - ] && return 0
    if [ -n "${built[$out]:-}" ]; then
        echo "$out"
        return 0
    fi
    case $spec in
    pith)
        PITH_BACKEND=$([ "$3" = llvm ] && echo llvm || echo cranelift) "$pith" build "bench/$name.pith" > /dev/null
        mv "bench/$name" "$out"
        ;;
    go:*)
        local src=${spec#go:}
        if [ -d "$src" ]; then
            (cd "$src" && go build -o "$out" .)
        else
            go build -o "$out" "$src"
        fi
        ;;
    rustc:*) rustc -O -o "$out" "${spec#rustc:}" 2> /dev/null ;;
    blood)
        mkdir "$out.src"
        cp "bench/blood/$name.blood" "$out.src/main.blood"
        printf 'Package {\n    name: "%s"\n    version: "0.1.0"\n    entry: "%s.main"\n}\n' "$name" "$name" > "$out.src/package.blood"
        (cd "$out.src" && BLOOD_CPU=${BLOOD_CPU:-x86-64-v3} "$BLOOD" build "$name.main" --release -o "$out") > /dev/null
        ;;
    cc:*) "${CC:-cc}" -O2 -o "$out" "${spec#cc:}" -lm ;;
    cxx:*) "${CXX:-c++}" -O2 -std=c++20 -o "$out" "${spec#cxx:}" ;;
    cargo:*)
        local rest=${spec#cargo:} dir bin
        dir=${rest%%:*}
        bin=${rest#*:}
        [ "$bin" = "$rest" ] && bin=$(basename "$dir")
        cargo build -q --release --manifest-path "$dir/Cargo.toml"
        cp "$dir/target/release/$bin" "$out"
        ;;
    *)
        echo "unknown build spec for $name: $spec" >&2
        exit 1
        ;;
    esac
    echo "$out"
}

arms=(pith)
[ "${LLVM:-0}" = 1 ] && arms+=(llvm)
[ -n "${BLOOD:-}" ] && arms+=(blood)
arms+=(go rust c cpp)
wanted=" $* "
names=()
declare -A cmd args check built
declare -A mismatch=()
while IFS='|' read -r name a p g r cc cxx c; do
    name=$(echo "$name" | xargs)
    case $name in '' | '#'*) continue ;; esac
    if [ $# -gt 0 ] && [[ $wanted != *" $name "* ]] && [[ $wanted != *" ${name%%/*} "* ]]; then
        continue
    fi
    names+=("$name")
    args[$name]=$(echo "$a" | xargs)
    check[$name]=$(echo "${c:-}" | xargs)
    src=${name%%/*}
    echo "building $name" >&2
    for arm in "${arms[@]}"; do
        case $arm in pith | llvm) spec=$p ;; blood) spec=$([ -f "bench/blood/$src.blood" ] && echo blood || echo -) ;; go) spec=$g ;; rust) spec=$r ;; c) spec=$cc ;; cpp) spec=$cxx ;; esac
        spec=$(echo "${spec:--}" | xargs)
        cmd[$name,$arm]=$(build_arm "$src" "${spec:--}" "$arm")
        [ -n "${cmd[$name,$arm]}" ] && built[${cmd[$name,$arm]}]=1
    done
done < "$list"

declare -A times
for name in "${names[@]}"; do
    # shellcheck disable=SC2086
    base=$(taskset -c "$cpus" ${cmd[$name,pith]} ${args[$name]} 2>&1 | work_output "${check[$name]}")
    for arm in "${arms[@]:1}"; do
        c=${cmd[$name,$arm]:-}
        [ -z "$c" ] && continue
        # shellcheck disable=SC2086
        if ! got=$(taskset -c "$cpus" $c ${args[$name]} 2>&1 | work_output "${check[$name]}"); then
            # a port may cover only some of a source's modes
            cmd[$name,$arm]=
            echo "  $name: $arm does not run it" >&2
            continue
        fi
        if [ "$got" != "$base" ]; then
            mismatch[$name,$arm]=1
            echo "  $name: $arm output differs from pith" >&2
        fi
    done
done

for trial in $(seq "$trials"); do
    for name in "${names[@]}"; do
        for i in "${!arms[@]}"; do
            arm=${arms[$(((i + trial - 1) % ${#arms[@]}))]}
            c=${cmd[$name,$arm]:-}
            [ -z "$c" ] && continue
            cp "$c" "$work/run"
            t0=$(now_ms)
            # shellcheck disable=SC2086
            taskset -c "$cpus" "$work/run" ${args[$name]} > /dev/null 2>&1
            t1=$(now_ms)
            rm "$work/run"
            ms=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.1f", b - a }')
            times[$name,$arm]="${times[$name,$arm]:-} $ms"
            echo "  trial $trial $name $arm: $ms ms" >&2
        done
    done
done

row() { printf '| %s ' "$@" && echo '|'; }

declare -A title=([pith]=pith [llvm]="pith (llvm)" [blood]=blood [go]=go [rust]=rust [c]=c [cpp]=c++)
# the ratios to print, as <arm>/<arm>
ratios=()
for arm in "${arms[@]}"; do
    case $arm in
    pith) continue ;;
    llvm) ratios+=(llvm/pith) ;;
    *)
        ratios+=("pith/$arm")
        [ "${LLVM:-0}" = 1 ] && ratios+=("llvm/$arm")
        ;;
    esac
done
head=(benchmark args)
for arm in "${arms[@]}"; do head+=("${title[$arm]} ms"); done
echo
row "${head[@]}" "${ratios[@]/cpp/c++}"
printf '|---|---%s|\n' "$(printf '|---:%.0s' "${arms[@]}" "${ratios[@]}")"
for name in "${names[@]}"; do
    declare -A med=()
    cells=("$name" "\`${args[$name]}\`")
    for arm in "${arms[@]}"; do
        med[$arm]=$(echo "${times[$name,$arm]:-}" | median)
        cells+=("${med[$arm]}${mismatch[$name,$arm]:+*}")
    done
    for pair in "${ratios[@]}"; do
        cells+=("$(awk -v a="${med[${pair%/*}]}" -v b="${med[${pair#*/}]}" \
            'BEGIN { if (a == "-" || b == "-" || b == 0) print "-"; else printf "%.2fx", a / b }')")
    done
    row "${cells[@]}"
done
if [ ${#mismatch[@]} -gt 0 ]; then
    echo
    echo "* this arm's output differed from pith's; see the build log"
fi
