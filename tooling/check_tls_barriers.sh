#!/usr/bin/env bash
# no frame in the runtime archive may hold a thread-local's address.
#
# a green task can park on one worker and resume on another. compiled as an
# ordinary library, a function that touches a thread-local fetches the
# thread's tls base once (`__tls_get_addr`, relaxed by the linker to a
# `%fs:0` load) and adds offsets to it for every access in the frame, so a
# read after a park goes through the base of the thread that ran the read
# before it. two things close that, and this script checks both on the
# built archive, because the object code is what caches the base, not the
# source:
#
# 1. the workspace is compiled with `-C relocation-model=pie`
#    (`.cargo/config.toml`), so a plain cell access is one `%fs:`-relative
#    instruction with no base register. a dynamic-model relocation
#    (`TLSGD`, `TLSLD`, `DTPOFF32`) against one of the runtime's own cells
#    means that setting was lost (a `RUSTFLAGS` in the environment replaces
#    it) and the whole archive is back to caching bases.
#
# 2. a cell whose address has to exist as a value (a lazily initialized
#    handle, a `RefCell`) is touched only inside a function the optimizer may
#    not inline, listed below. an address materialization (a `TPOFF32`
#    relocation on an instruction that is not itself `%fs:`-relative, or a
#    `GOTTPOFF` one folded into an `add`) anywhere else is a frame that
#    holds a thread-local address, and fails the check.
#
# arm linux has no `%fs:`. every access there reads the thread's address into a
# register first (`mrs x8, tpidr_el0`), and the compiler may keep that register
# for the whole function. so on arm check 2 is the only one, and it looks at each
# function that reads the address: the accessors, which are not inlined there,
# and the ones listed below.
#
# usage: tooling/check_tls_barriers.sh [--dynamic-only] [path/to/libpith_runtime.a]
set -u

dynamic_only=0
if [ "${1:-}" = "--dynamic-only" ]; then
    dynamic_only=1
    shift
fi

archive=${1:-target/release/libpith_runtime.a}
if [ ! -f "$archive" ]; then
    echo "no archive at $archive (run cargo build --release first)" >&2
    exit 2
fi

# functions allowed to hold a thread-local address, as `::` paths. the
# runtime's own accessors first; then the collection pass, which runs on a
# plain thread that never resumes a coroutine; then the stack guard's
# per-thread setup, which runs at thread start before any coroutine; then
# std's own frames, which block the os thread and return without ever
# suspending a coroutine. a path is matched against the mangled symbol as its sequence
# of length-prefixed segments (`12pith_runtime12runtime_core14pool_slot_slow`),
# which is how both the legacy and the v0 mangling spell a path, so this
# works whichever the toolchain emits. the length prefix makes each segment
# exact: `7collect` cannot match `collect_from`.
allowed='pith_runtime::runtime_core::pool::pool_slot_slow
pith_runtime::concurrency::green::running_task
pith_runtime::concurrency::parking::thread_words
pith_runtime::runtime_core::tls::tls_globals_get
pith_runtime::runtime_core::tls::tls_globals_set
pith_runtime::runtime_core::tls::take_thread_tls
pith_runtime::runtime_core::tls::thread_tls_install
pith_runtime::cycle::tracers::traced_children_push
pith_runtime::cycle::tracers::traced_children_take
pith_runtime::share::thread_mark
pith_runtime::cycle::stw::mutator_slot
pith_runtime::cycle::stw::existing_mutator_slot
pith_runtime::cycle::stw::adopt_mutator_slot
pith_runtime::cycle::stw::leave_mutators
pith_runtime::cycle::stw::set_on_collector
pith_runtime::cycle::thread::collector_main
pith_runtime::cycle::collect::collector_visit
pith_runtime::cycle::collect::seed_node
pith_runtime::cycle::collect::children_of
pith_runtime::cycle::collect::collect
pith_runtime::stack_guard::enter_thread
pith_runtime::stack_guard::current_thread_stack_bounds
pith_runtime::failure::thread_frame
pith_runtime::failure::set_thread_frame
pith_runtime::failure::set_thread_last_backtrace
pith_runtime::failure::get_thread_last_backtrace
pith_runtime::failure::clear_thread_last_backtrace
std::sys::thread_local
std::sync::once
std::thread
std::rt
std::panicking::panic_count'

# on arm also the accessors, and functions that can't be on a task's stack while
# it waits: the frames of a worker thread and of a thread that runs one errand or
# C call, a thread's start and end, and some that wait for nothing.
allowed_on_arm='pith_runtime::concurrency::green::cache_owner
pith_runtime::concurrency::green::current_task
pith_runtime::concurrency::green::current_worker
pith_runtime::concurrency::green::task_of_code
pith_runtime::concurrency::green::suspend
pith_runtime::concurrency::green::resume
pith_runtime::runtime_core::tls::active_tls_map
pith_runtime::runtime_core::pool::pool_slot
pith_runtime::runtime_core::pool::pool_slot_if_adopted
pith_runtime::stack_guard::runs_pith
pith_runtime::concurrency::green::run::run_task
pith_runtime::concurrency::green::wake::wake_searcher
pith_runtime::concurrency::green::worker
pith_runtime::concurrency::green::spawn_worker_thread
pith_runtime::concurrency::green::probe
pith_runtime::concurrency::green::Errand::run
pith_runtime::stack_guard::without_pith
pith_runtime::stack_guard::on_fault
pith_runtime::runtime_core::pool::PoolHandle
pith_runtime::runtime_core::cstring::report_leaked_cstrings
pith_runtime::alloc_sites::record_slow
pith_runtime::share::note_owner_slow
pith_runtime::cycle::stw::enter_native
pith_runtime::cycle::stw::exit_native
pith_runtime::cycle::stw::mutator_gate_slow
pith_runtime::cycle::tracers::USER_DROPS
pith_runtime_start
pith_green_cross_thread_probe'

# the regex for one allowed path: each segment as `<len><ident>`, in order,
# anything between. the legacy mangling spells a trait-impl path inside one
# `$LT$..$GT$` segment with `..` between its parts
# (`$LT$parking_lot..remutex..RawThreadId$u20$as$u20$...`), so a segment is
# also accepted in that `ident..` form.
# a name without `::` is an exported function, whose symbol is the name.
path_regex() {
    local out="" seg
    if [[ $1 != *::* ]]; then
        printf '^%s$\n' "$1"
        return
    fi
    IFS=':' read -ra segs <<<"$1"
    for seg in "${segs[@]}"; do
        [ -z "$seg" ] && continue
        out="${out}${out:+.*}(${#seg}${seg}|${seg}\\.\\.)"
    done
    printf '%s\n' "$out"
}
regexes() {
    while IFS= read -r path; do path_regex "$path"; done <<<"$1"
}

# `12pith_runtime12runtime_core14pool_slot_slow` becomes
# `pith_runtime::runtime_core::pool_slot_slow`, for the messages only. hash
# and tag characters between segments are dropped; readable, not exact.
pretty() {
    awk '{
        s = $0; i = 1; out = ""
        while (i <= length(s)) {
            c = substr(s, i, 1)
            if (c ~ /[0-9]/) {
                j = i
                while (substr(s, j, 1) ~ /[0-9]/) j++
                n = substr(s, i, j - i) + 0
                seg = substr(s, j, n)
                if (n > 0 && seg ~ /^[A-Za-z_$]/) { if (seg !~ /^h[0-9a-f]{16}$/) out = out (out == "" ? "" : "::") seg; i = j + n; continue }
            }
            i++
        }
        print out
    }' <<<"$1"
}

listing=$(${OBJDUMP:-objdump} -dr --no-show-raw-insn "$archive" 2>/dev/null)

arch=x86-64
if grep -qi 'tpidr_el0' <<<"$listing"; then
    arch=arm
    allowed="$allowed
$allowed_on_arm"
fi
allowed_regex=$(regexes "$allowed")

# check 1: no dynamic-model relocation against a runtime cell.
dynamic=$(awk '
    /^[0-9a-f]+ <.*>:$/ { fn = $2; sub(/^</, "", fn); sub(/>:$/, "", fn) }
    /R_X86_64_(TLSLD|TLSGD|DTPOFF32)/ && /pith_runtime/ { print fn "\t" $NF }
' <<<"$listing" | sort -u)
if [ -n "$dynamic" ]; then
    echo "FAIL the archive addresses runtime thread-locals with the dynamic tls model:"
    while IFS=$'\t' read -r fn sym; do
        echo "     $(pretty "$fn")  ->  $sym"
    done <<<"$dynamic"
    echo "     the workspace must be built with -C relocation-model=pie (.cargo/config.toml); a RUSTFLAGS in the environment replaces it" >&2
    exit 1
fi
if [ "$dynamic_only" -eq 1 ]; then
    echo "tls barriers hold: no dynamic-model tls access to a runtime cell"
    exit 0
fi

# check 2: every address materialization sits in an allowed function.
if [ "$arch" = arm ]; then
    materialized=$(awk '
    /^[0-9a-f]+ <.*>:$/ { fn = $2; sub(/^</, "", fn); sub(/>:$/, "", fn) }
    tolower($0) ~ /mrs.*tpidr_el0/ && fn ~ /pith_/ { print fn "\t-\t" $0 }
' <<<"$listing" | sort -u -k1,1)
else
    materialized=$(awk '
    /^[0-9a-f]+ <.*>:$/ { fn = $2; sub(/^</, "", fn); sub(/>:$/, "", fn) }
    /R_X86_64_TPOFF32/ && prev !~ /%fs:/ { print fn "\t" $NF "\t" prev }
    /R_X86_64_GOTTPOFF/ && prev !~ /%fs:/ && prev !~ /\tmov / { print fn "\t" $NF "\t" prev }
    { prev = $0 }
' <<<"$listing" | sort -u)
fi

fail=0
seen=0
while IFS=$'\t' read -r fn sym insn; do
    [ -z "$fn" ] && continue
    seen=$((seen + 1))
    if ! grep -Eq -f <(printf '%s\n' "$allowed_regex") <<<"$fn"; then
        cell=$(grep -oE '[0-9]+[A-Z][A-Z_]{2,}' <<<"$sym" | head -1 | sed -E 's/^[0-9]+//')
        echo "FAIL $(pretty "$fn") holds the address of ${cell:-the thread}:  $(sed -E 's/^ +//' <<<"$insn")"
        fail=1
    fi
done <<<"$materialized"

if [ $fail -ne 0 ]; then
    echo "a frame outside the accessors holds a thread-local address; see the accessor block in concurrency/green/mod.rs" >&2
    exit 1
fi
if [ "$seen" -eq 0 ]; then
    echo "no thread-local address materialization found at all; the archive is not what this script expects" >&2
    exit 2
fi
echo "tls barriers hold: $seen address materializations, all inside the accessors; no dynamic-model tls access to a runtime cell"
