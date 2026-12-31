#!/usr/bin/env bash
# checks that a build leaves the bodies of the library's functions until the program needs them,
# and that it finds all of those.
#
# tests/library_bodies/std/late/ has modules that are made for this. each program in
# tests/library_bodies/ is compiled against a copy of std with these modules in it, and its output,
# or the errors that the compiler reports, has to be the one in expected/. __STD__ in there stands
# for the directory of the copy. a program without an error in its own code gives the same with
# all bodies at once, which is what PITH_SHARING_FULL=1 asks for.
#
# LIBRARY_BODIES_UPDATE=1 writes the expected files instead; read every line of them.
set -u
export LC_ALL=C

pith="$PWD/target/release/pith"
cases="$PWD/tests/library_bodies"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail=0

cp -R std "$work/std"
cp -R "$cases/std/late" "$work/std/"
export PITH_HOME="$work" PITH_SELF_HOST="$PWD/compiler/pith_main" PITH_IR_DRIVER="$PWD/compiler/ir_driver" \
    PITH_RUNTIME_LIB="$PWD/target/release/libpith_runtime.a"
unset PITH_SHARING_FULL
# the first program needs a new library, which comes from the std of this checkout all the same
touch -c -t 200001010000 target/release/pith_library.*.o

# compare <label> <name of the expected file> <output>
compare() {
    got=$(printf '%s\n' "$3" | sed "s|$work/std|__STD__|g")
    if [ "${LIBRARY_BODIES_UPDATE:-0}" = 1 ]; then
        printf '%s\n' "$got" > "$cases/expected/$2.txt"
    elif printf '%s\n' "$got" | diff -u "$cases/expected/$2.txt" -; then
        echo "ok   $1"
    else
        echo "FAIL $1"
        fail=1
    fi
}

cd "$cases" || exit 1
for name in ways types trap own_errors reached_errors escape generic_error reached_syntax open_bracket unread_errors unused_spawn used_spawn; do
    compare "$name" "$name" "$("$pith" run "$name.pith" 2>&1)"
done
for name in ways types trap reached_errors escape reached_syntax open_bracket; do
    compare "$name with all bodies at once" "$name" "$(PITH_SHARING_FULL=1 "$pith" run "$name.pith" 2>&1)"
done
# each of these modules is the only one that needs some other module, for what is in its body. the
# library has many of those, so this compiles them with the program, as quarantine asks for.
needs=""
for module in std/late/needs_*.pith; do
    name=$(basename "$module" .pith)
    printf 'import std.late.%s as late\n\nfn main():\n    print(late.text())\n' "$name" > "$work/$name.pith"
    needs="$needs$name: $(PITH_QUARANTINE=1 "$pith" run "$work/$name.pith" 2>&1)
"
done
compare "modules that only an unread body needs" needs "${needs%
}"
# who works on a module of the library sees all of its errors
compare "check of a library module" check_wrong "$("$pith" check "$work/std/late/wrong.pith" 2>&1)"
compare "check of a program that imports it" check_unread_errors "$("$pith" check unread_errors.pith 2>&1)"
compare "check of a program without tasks" check_unused_spawn "$("$pith" check unused_spawn.pith 2>&1)"
# tests of a library module
compare "tests of a library module" test_wrong "$("$pith" test "$work/std/late/wrong.pith" 2>&1)"

# join and integer formatting helpers in the prebuilt library must never recurse through
# concat/concatn/appendn or format_int/format_uint.
lib_ir="$work/library.ir"
"$PITH_IR_DRIVER" "$work/std/runtime/library.pith" > "$lib_ir"
bad_rec=$(awk '
    /^func / {
        fn = $2
        watch = (fn ~ /^text_(join|append)_/ || fn ~ /^(int|uint)_text_len$/ || fn ~ /^write_(int|uint)_text$/ || fn == "format_int" || fn == "format_uint" || fn ~ /__(len_of|checked_add|copy_bytes|is_int_part)$/)
        next
    }
    /^endfunc/ { watch = 0; next }
    watch && ($1 == "concat" || $1 == "concatn" || $1 == "appendn" || ($1 == "call" && ($3 == "format_int" || $3 == "format_uint"))) {
        print fn ": " $0
    }
' "$lib_ir")
if [ -n "$bad_rec" ]; then
    echo "FAIL library join/format helpers emitted recursive string ops:"
    echo "$bad_rec"
    fail=1
else
    echo "ok   library join and format helpers have no recursive string ops"
fi

if [ "$fail" -ne 0 ]; then
    exit 1
fi
echo "all library body cases passed"
