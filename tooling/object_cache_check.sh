#!/usr/bin/env bash
#
# checks of the object cache of the llvm backend. a wrong object would be in a program without a
# word about it, so each program here is compared with the one that a build without the cache
# makes, byte for byte: after a change of a setting, of a tool or of the source, with damaged
# files in the cache, with several builds at once, and after builds that were killed. it needs
# clang, opt and llc.

set -uo pipefail

pith=$PWD/target/release/pith
driver=$PWD/backend/llvm/pith/llvm_driver
work=$(mktemp -d "${TMPDIR:-/tmp}/pith-object-cache-XXXXXX")
trap 'chmod -R u+rwx "$work"; rm -rf "$work"' EXIT
objects=$work/objects
source=$work/app/app.pith
# where the builds run
from=$PWD
export PITH_BACKEND=llvm PITH_LLVM_TIME=1 PITH_LLVM_SHARDS=4 PITH_OBJECT_CACHE=$objects
# nothing in here may touch the cache of the user
export HOME=$work/home
unset XDG_CACHE_HOME
bad=0

fail() {
  echo "FAIL $*"
  bad=1
}

# build the program with some settings and the cache. $reused is how many objects came from it,
# or "" when it was not used
build() {
  local out=$1 log
  shift
  log=$(cd "$from" && env "$@" timeout 120 "$pith" build "$source" -o "$out" 2>&1) || { fail "a build with $*"; echo "$log"; }
  reused=$(sed -n 's/^llvm: .* \([0-9]*\) reused$/\1/p' <<<"$log" | tail -n 1)
}

# say whether $reused is as wanted: a number, `none` for a build without the cache, `few` for less
# than all four, or `any`.
expect() {
  local name=$1 wanted=$2
  case "$wanted ${reused:-none}" in
    any* | "few "[0-3] | "$wanted $wanted") echo "ok   $name (${reused:-none} reused)" ;;
    *) fail "$name: ${reused:-none} reused, and not $wanted" ;;
  esac
}

# compare a build that can use the cache with one that can't. usage: same NAME WANTED [SETTING...]
same() {
  local name=$1 wanted=$2 got
  shift 2
  build "$work/with" "$@"
  got=$reused
  build "$work/without" "$@" PITH_OBJECT_CACHE=off
  cmp -s "$work/with" "$work/without" || fail "$name: the program is another one with the cache"
  reused=$got
  expect "$name" "$wanted"
}

# start with the objects of the usual build and no others
refill() {
  rm -rf "$objects"
  build "$work/first"
  [ "$reused" = 0 ] || fail "an empty cache had ${reused:-no} objects"
}

entries() { find "$objects" -maxdepth 1 -name '*.o'; }

mkdir "$work/app"
cp tests/objectcache/*.pith "$work/app"

echo "--- settings ---"
refill
same "nothing changed" 4
from=$work
same "from another directory" 4
from=$PWD
same "different terminal width" 4 COLUMNS=120
for setting in PITH_LLVM_OPT=-O1 PITH_LLVM_OPT=-O3 PITH_CPU=native PITH_QUARANTINE=1 PITH_RESULT_REG=0 \
  PITH_GREEN_PREEMPT=0 PITH_INLINE=0 "PITH_DUMP_IR=$work/dumped.ir"; do
  refill
  same "${setting%%=/*}" 0 "$setting"
  same "${setting%%=/*} again" 4 "$setting"
done
refill
# another cut can leave a module as it was
same "PITH_LLVM_SHARDS=3" few PITH_LLVM_SHARDS=3
# these change nothing in an object
same "PITH_KEEP_SYMBOLS=1" 4 PITH_KEEP_SYMBOLS=1
same "PITH_LLVM_JOBS=1" 4 PITH_LLVM_JOBS=1
same "PITH_CHECK_COUNTS=1" any PITH_CHECK_COUNTS=1
# these can name files, so they go without the cache
same "PITH_LLVM_FLAGS" none PITH_LLVM_FLAGS=-fno-vectorize
same "PITH_LLVM_OPT with another option" none PITH_LLVM_OPT=-Ofast
same "CCC_OVERRIDE_OPTIONS" none "CCC_OVERRIDE_OPTIONS=# O1"

# compile the modules of the program without `pith`, which runs this program with the ir and
# what it says about the runtime in a directory. usage: compile WANTED NAME [SETTING...]
compile() {
  local wanted=$1 name=$2
  shift 2
  reused=$(env "$@" "${tool:-$driver}" build "$work/ir" 2>&1 | sed -n 's/^llvm: .* \([0-9]*\) reused$/\1/p')
  mv "$work/ir/all.o" "$work/with.o"
  env "$@" PITH_OBJECT_CACHE=off "${tool:-$driver}" build "$work/ir" --quiet 2>/dev/null
  cmp -s "$work/with.o" "$work/ir/all.o" || fail "$name: the object is another one with the cache"
  expect "$name" "$wanted"
}

prepare() {
  mkdir -p "$work/ir"
  "$PWD/compiler/ir_driver" --combined "$(sed -n 's/^finish //p' <<<"$("$pith" build-info)")" --output "$work/ir/program.ir" "$source" &&
    "$pith" runtime-facts "$work/ir"
}

echo "--- changes of the source ---"
refill
# usage: edit NAME WANTED FILE SCRIPT
edit() {
  sed -i.old "$4" "$work/app/$3"
  cmp -s "$work/app/$3" "$work/app/$3.old" && fail "$1: nothing was changed"
  same "$1" "$2"
}
edit "a text" few app.pith 's/squares: /sum of the squares: /'
edit "a text that looks like metadata" few app.pith 's/!1004 !2004/!1005 !2004/'
edit "a number" few app.pith 's/sum += i \* i/sum += i * i + 1/'
edit "a line at the top" few app.pith '1s/^/# one more line\n/'
edit "a line in the other module" few parts.pith '1s/^/# one more line\n/'
edit "a name" few parts.pith 's/found/longest/g'
edit "a type" few parts.pith 's/^    pub count: Int$/    pub count: Int\n    pub note: String = ""/'
edit "a new function" few app.pith 's/^fn main() -> Int!:$/fn half(n: Int) -> Int:\n    return n \/ 2\n\nfn main() -> Int!:\n    print("{half(args().len() * 6)}")/'
edit "a new import" any app.pith 's/^from parts/import std.csv as csv\nfrom parts/'
cp tests/objectcache/*.pith "$work/app"
same "the first source again" 4
# only the stack traces have the name of the file
source=$work/app/other.pith
cp "$work/app/app.pith" "$source"
same "another name of the file" few
source=$work/app/app.pith

echo "--- the compiler and llvm ---"
rm -rf "$objects"
prepare || fail "the ir of the program"
compile 0 "an empty cache"
compile 4 "nothing changed"
PITH_SANITIZE=address "$pith" runtime-facts "$work/ir"
compile 0 "the address sanitizer"
compile 4 "the address sanitizer again"
prepare
compile 4 "without it again"
sed -i.old 's/^\(option preempt\) 1$/\1 0/' "$work/ir/runtime.txt"
! cmp -s "$work/ir/runtime.txt" "$work/ir/runtime.txt.old" || fail "another runtime: runtime.txt did not change"
compile few "another runtime"
echo "; a comment" >>"$work/ir/prelude.ll"
compile 0 "another prelude"
prepare

# a mac refuses a program that was changed after it was signed
if [ "$(uname -s)" = Linux ]; then
  tool=$work/llvm_driver
  cp "$driver" "$tool"
  compile 4 "a copy of this program"
  printf x >>"$tool"
  compile 0 "another build of this program"
  tool=
fi

# an llvm whose clang says that it has another version, or that this machine has another cpu
bin=$work/llvm/bin
mkdir -p "$bin"
found=$(dirname "$(command -v clang)")
for name in clang opt llc; do printf '#!/bin/sh\nexec "%s" "$@"\n' "$found/$name" >"$bin/$name"; done
# usage: script TEXT: a clang that runs TEXT before the real one
script() { printf '#!/bin/sh\n%s\nexec "%s" "$@"\n' "$1" "$found/clang" >"$bin/clang"; }
script '[ "$1" = "-###" ] && echo "$SAID" >&2'
chmod +x "$bin"/*
compile 0 "another llvm" PATH="$bin:$PATH" SAID=A
compile 4 "another llvm again" PATH="$bin:$PATH" SAID=A
compile 0 "what clang says" PATH="$bin:$PATH" SAID=B
compile 4 "what clang said before" PATH="$bin:$PATH" SAID=A
# where all files are from 1970, only the disk knows that a tool is another one
for align in 4 8; do
  script "[ \"\$1\" = '-###' ] || set -- \"\$@\" -mllvm -align-all-functions=$align"
  touch -t 197001020000 "$bin/clang"
  compile 0 "a clang with the same path, size and time ($align)" PATH="$bin:$PATH"
done
script ''
compile 0 "the plain clang" PATH="$bin:$PATH"
for name in clang opt llc; do
  touch -t 203001010000 "$bin/$name"
  compile 0 "a new $name" PATH="$bin:$PATH"
done
mkdir "$work/libraries"
echo 1 >"$work/libraries/libLLVM.so.99"
compile 0 "a new library of llvm" PATH="$bin:$PATH" LD_LIBRARY_PATH="$work/libraries"
# an opt that is replaced while the build runs. the build can't know which one made an object,
# so it keeps none. the next build finds the new one from its start.
script '[ "$1" = "-###" ] || [ -z "$REPLACED" ] || touch "$REPLACED"'
held=$(entries | wc -l)
compile 0 "an llvm that changes during the build" PATH="$bin:$PATH" REPLACED="$bin/opt"
[ "$(entries | wc -l)" = "$held" ] || fail "a build kept objects although llvm changed"
compile 0 "after that change" PATH="$bin:$PATH"
compile 4 "after that change, again" PATH="$bin:$PATH"

# a configuration file can name other files, so there is no cache with one
echo "-mllvm -align-all-functions=4" >"$work/clang.cfg"
script "set -- --config=$work/clang.cfg \"\$@\""
compile none "a configuration file of clang" PATH="$bin:$PATH"
# clang also looks for one next to itself, which needs a clang that can run from another place
own=$work/own/bin
mkdir -p "$own"
cp "$(readlink -f "$found/clang")" "$own/clang"
libraries=$(dirname "$(dirname "$(readlink -f "$found/clang")")")/lib
if LD_LIBRARY_PATH=$libraries "$own/clang" --version >/dev/null 2>&1; then
  found=$own script '[ "$1" = "-###" ] || [ -z "$APPEARS" ] || echo "-mllvm -align-all-functions=8" >"$APPEARS"'
  settings=(PATH="$bin:$PATH" LD_LIBRARY_PATH="$libraries")
  env "${settings[@]}" APPEARS="$own/clang.cfg" "$driver" build "$work/ir" --quiet 2>/dev/null || fail "a build with a new configuration file"
  [ -e "$own/clang.cfg" ] || fail "the configuration file did not appear"
  compile none "a configuration file next to clang" "${settings[@]}"
  rm "$own/clang.cfg"
  # these objects are from the build in which the file appeared
  compile 4 "after a configuration file that appeared during a build" "${settings[@]}"
else
  echo "skip a configuration file next to clang: a copy of this clang doesn't run"
fi

echo "--- a cache that can't be used ---"
# each of these has to end in the same program. the reference is a build without the cache
build "$work/reference" PITH_OBJECT_CACHE=off
# usage: good NAME WANTED [SETTING...]
good() {
  local name=$1 wanted=$2
  shift 2
  build "$work/with" "$@"
  cmp -s "$work/with" "$work/reference" || fail "$name: another program"
  expect "$name" "$wanted"
}
# usage: damage NAME COMMAND, which gets each entry of the cache
damage() {
  refill
  for entry in $(entries); do "$2" "$entry"; done
  good "$1" 0
  good "$1, the next build" 4
}
empty() { : >"$1"; }
cut_off() { head -c $(($(wc -c <"$1") - 1)) "$1" >"$work/part" && cat "$work/part" >"$1"; }
half() { head -c $(($(wc -c <"$1") / 2)) "$1" >"$work/part" && cat "$work/part" >"$1"; }
longer() { printf x >>"$1"; }
altered() { printf x | dd of="$1" bs=1 seek=$(($(wc -c <"$1") / 2)) conv=notrunc 2>/dev/null; }
text() { echo "not an object" >"$1"; }
writable() { chmod 666 "$1"; }
gone() { rm "$1"; }
dangling() { ln -sf "$work/nothing" "$1"; }
somewhere_else() { ln -sf /etc/passwd "$1"; }
moved() { mv "$1" "$1.moved" && ln -s "$1.moved" "$1"; }
pipe() { rm "$1" && mkfifo -m 600 "$1"; }
damage "empty files" empty
damage "files without the last byte" cut_off
damage "half files" half
damage "files with one byte more" longer
damage "files with another byte" altered
damage "files with a text" text
damage "files that others can write" writable
damage "links to nothing" dangling
damage "links to a file of the system" somewhere_else
damage "links to the right objects" moved
damage "pipes" pipe
damage "no files" gone

refill
first=$(entries | sort | head -n 1)
for entry in $(entries); do [ "$entry" = "$first" ] || cp "$first" "$entry"; done
good "the object of another module" 1
refill
for entry in $(entries); do rm "$entry" && mkdir "$entry"; done
good "directories in place of files" 0

refill
chmod 777 "$objects"
good "a directory that others can write" none
chmod 500 "$objects"
good "a full directory that can't be written" 4
chmod 700 "$objects"
ln -s "$objects" "$work/dir_link"
good "a symlink to a cache directory" none PITH_OBJECT_CACHE="$work/dir_link"
rm -f "$work/dir_link"
rm -rf "$objects"
mkdir -m 500 "$objects"
[ "$(id -u)" = 0 ] || good "an empty directory that can't be written" none
chmod 700 "$objects"
: >"$work/file"
good "a file in place of the directory" none PITH_OBJECT_CACHE="$work/file"
good "a directory below a file" none PITH_OBJECT_CACHE="$work/file/objects"
ln -s "$work/nothing" "$work/link"
good "a link to nothing" none PITH_OBJECT_CACHE="$work/link"
[ "$(id -u)" = 0 ] || good "a directory of somebody else" none PITH_OBJECT_CACHE=/usr
good "no home, default" none -u HOME -u PITH_OBJECT_CACHE
good "no home" none -u HOME PITH_OBJECT_CACHE=on
[ ! -e "$work/home" ] || fail "a build wrote to the usual place"
good "the usual place, default" 0 -u PITH_OBJECT_CACHE
[ -e "$work/home/.cache/pith/objects/pith-objects" ] || fail "the usual place is somewhere else"
for on in "" on 1 yes true On; do good "PITH_OBJECT_CACHE=$on" 4 PITH_OBJECT_CACHE=$on; done
for off in 0 no false off OFF; do good "PITH_OBJECT_CACHE=$off" none PITH_OBJECT_CACHE=$off; done
good "a place for caches" 0 XDG_CACHE_HOME="$work/cache" PITH_OBJECT_CACHE=on
[ -e "$work/cache/pith/objects/pith-objects" ] || fail "the place for caches is somewhere else"
for wrong in mine ./mine " on" 2; do
  if log=$(env PITH_OBJECT_CACHE="$wrong" "$pith" build "$source" -o "$work/with" 2>&1); then
    fail "PITH_OBJECT_CACHE='$wrong' is no error"
  else
    case $log in
      *"it has to be on, off or an absolute path"*) echo "ok   PITH_OBJECT_CACHE='$wrong' is an error" ;;
      *) fail "PITH_OBJECT_CACHE='$wrong': $log" ;;
    esac
  fi
done

# a directory with files of the user stays as it is
theirs=$work/theirs
for name in sizes unfinished-novel.txt .hidden pith-objects unfinished-x.pith; do
  rm -rf "$theirs"
  mkdir -m 700 "$theirs"
  printf 'shoes 44\nshirts 39\n' >"$theirs/$name"
  touch -t 202001010000 "$theirs" "$theirs/$name"
  before=$(stat -c '%n %s %Y %Z' "$theirs/$name" "$theirs" && cat "$theirs/$name")
  good "a directory with a file $name" none PITH_OBJECT_CACHE="$theirs" PITH_OBJECT_CACHE_MB=0
  [ "$before" = "$(stat -c '%n %s %Y %Z' "$theirs/$name" "$theirs" && cat "$theirs/$name")" ] || fail "a build changed $name or its directory"
done
for name in sizes pith-objects; do
  rm -rf "$theirs"
  mkdir -m 700 "$theirs"
  mkfifo -m 600 "$theirs/$name"
  good "a directory with a pipe $name" none PITH_OBJECT_CACHE="$theirs"
  [ "$(ls -A "$theirs")" = "$name" ] || fail "a build wrote next to a pipe"
done
for text in "" "no number" -5 99999999999999999999 5000000000000000000; do
  refill
  echo "$text" >>"$objects/pith-objects"
  echo "$text" >>"$objects/pith-objects"
  good "a list of sizes with '$text'" 4
done
# the cache wrote no such mark
refill
rm "$objects/pith-objects"
good "a cache without its mark" none
[ "$(entries | wc -l)" = 4 ] && [ ! -e "$objects/pith-objects" ] || fail "a build wrote to a directory without the mark"

echo "--- several builds at once ---"
together() {
  local name=$1 jobs=() i
  shift
  for i in 1 2 3 4 5 6; do
    env "$@" "$pith" build "$source" -o "$work/together$i" >/dev/null 2>&1 &
    jobs+=($!)
  done
  for i in "${jobs[@]}"; do wait "$i" || fail "$name: a build"; done
  for i in 1 2 3 4 5 6; do cmp -s "$work/together$i" "$work/reference" || fail "$name: another program"; done
  echo "ok   $name"
}
rm -rf "$objects"
together "six builds with an empty cache"
good "after them" 4
[ "$(entries | wc -l)" -eq 4 ] || fail "there are more objects than modules"
together "six builds that empty the cache" PITH_OBJECT_CACHE_MB=0

refill
for i in $(seq "${KILLED_BUILDS:-8}"); do
  [ $((i % 3)) = 0 ] && rm -f "$objects"/*.o
  # a process group of its own, so that everything it started goes as well
  set -m
  "$pith" build "$source" -o "$work/killed" >/dev/null 2>&1 &
  job=$!
  set +m
  sleep "0.$(printf %03d $((RANDOM % 600)))"
  kill -KILL -- "-$job" 2>/dev/null
  wait "$job" 2>/dev/null
  build "$work/with"
  cmp -s "$work/with" "$work/reference" || fail "another program after a build that was killed"
done
good "after builds that were killed" 4

# a driver that kills itself at an exact place while it writes an object or cleans up
stops=$work/stops/llvm/pith
mkdir -p "$stops" "$work/stops/ir"
cp backend/llvm/pith/*.pith backend/llvm/pith/pith.toml "$stops"
cp backend/ir/*.pith backend/ir/pith.toml "$work/stops/ir"
awk '
  /^    fn geteuid/ { print "    fn getpid() -> Int32\n    fn kill(process: Int32, signal: Int32) -> Int32" }
  /^pub struct ObjectCache/ {
    print "fn stop(place: String):\n    if env(\"PITH_STOP_AT\") == place:\n        unsafe kill(unsafe getpid(), Int32(9))\n"
  }
  /fs.append_nofollow\(paths.join\(directory, MARK\), MARK_LINE\)/ {
    print "        stop(\"created\")"
    print "        if env(\"PITH_STOP_AT\") == \"unmarked\":"
    print "            fs.write(paths.join(directory, MARK), \"\") catch false"
    print "            stop(\"unmarked\")"
  }
  /entry := read_all\(file\)/ {
    print "        if env(\"PITH_STOP_AT\") == \"exchanged\":"
    print "            fs.rename(\"{self.path_of(key)}.other\", self.path_of(key))"
  }
  /return fs.make_temp_file_bytes_in\(self.directory, UNFINISHED, UNFINISHED_END, content\)/ {
    print "        if env(\"PITH_STOP_AT\") == \"empty\":"
    print "            fs.make_temp_file_bytes_in(self.directory, UNFINISHED, UNFINISHED_END, bytes.empty()) catch \"\""
    print "            stop(\"empty\")"
    print "        if env(\"PITH_STOP_AT\") == \"half\":"
    print "            fs.make_temp_file_bytes_in(self.directory, UNFINISHED, UNFINISHED_END, content.slice(0, content.len() / 2)) catch \"\""
    print "            stop(\"half\")"
  }
  /is_counted := fs.append/ { print "            stop(\"whole\")" }
  /if is_counted and fs.rename/ { print "            stop(\"counted\")"; print; print "                stop(\"renamed\")"; next }
  /if let mark = self.write_unfinished/ { print "        stop(\"cleaned\")" }
  /return fs.rename\(mark,/ { print "            stop(\"summed\")" }
  { print }
  /fs.remove\(object.2\)/ { print "            stop(\"removed\")" }
' backend/llvm/pith/object_cache.pith >"$stops/object_cache.pith"
log=$(env -u PITH_BACKEND "$pith" compile "$stops/llvm_driver.pith" "$stops/llvm_driver" 2>&1) || { fail "the driver with stops"; echo "$log"; }
export PITH_LLVM_DRIVER=$stops/llvm_driver
# usage: stopped PLACE HELD LEFT [SETTING...]: with HELD of the four objects in the cache, a
# build that is killed at this place leaves LEFT, and the next one takes these
stopped() {
  local place=$1 held=$2 left=$3
  shift 3
  refill
  entries | sort | tail -n +$((held + 1)) | while read -r entry; do rm "$entry"; done
  env "$@" PITH_STOP_AT="$place" "$pith" build "$source" -o "$work/stopped" >/dev/null 2>&1 && fail "$place: the build was not killed"
  [ "$(entries | wc -l)" = "$left" ] || fail "$place: $(entries | wc -l) objects are left, and not $left"
  good "killed at '$place' with $held objects" "$left"
  good "killed at '$place' with $held objects, the next build" 4
}
for held in 0 2; do
  # the unfinished file is there and empty, has half of the data, has all of it, is counted
  for place in empty half whole counted; do stopped $place $held $held; done
  stopped renamed $held $((held + 1))
done
# the cleanup has removed one object, or all and not written the new sum, or not put it in place
stopped removed 0 3 PITH_OBJECT_CACHE_MB=0
stopped cleaned 0 0 PITH_OBJECT_CACHE_MB=0
stopped summed 0 0 PITH_OBJECT_CACHE_MB=0
# a new directory has no mark yet, or an empty one
for place in created unmarked; do
  rm -rf "$objects"
  env PITH_STOP_AT=$place "$pith" build "$source" -o "$work/stopped" >/dev/null 2>&1 && fail "$place: the build was not killed"
  good "killed at '$place'" 0
  good "killed at '$place', the next build" 4
done
# between the look at a file and the reading, another gets its name. it has another text, and the
# right hash for that
refill
for entry in $(entries); do
  tail -c +131 "$entry" | sed 's/squares: /SQUARES: /' >"$work/part"
  { printf '%s %s\n' "$(head -c 64 "$entry")" "$(sha256sum <"$work/part" | head -c 64)" && cat "$work/part"; } >"$entry.other"
  chmod 666 "$entry.other"
done
[ "$(cat "$objects"/*.other | grep -c 'SQUARES: ')" -gt 0 ] || fail "no object has the text"
good "files that are exchanged while they are read" 4 PITH_STOP_AT=exchanged
[ -z "$(find "$objects" -name '*.other')" ] || fail "nothing was exchanged"
good "after the exchange, files that others can write" 0
unset PITH_LLVM_DRIVER

echo "--- the limit ---"
# three objects of 400 kB from long ago, and what else can be there
refill
rm "$objects"/*.o
for i in 1 2 3; do
  old=$objects/$(printf '%064d' $i).o
  head -c 400000 /dev/zero >"$old"
  touch -t "20200101000$i" "$old"
done
echo 1200000 >>"$objects/pith-objects"
echo part >"$objects/unfinished-new.pith"
mine=("$objects/notes.txt" "$objects/unfinished-novel.txt" "$objects/$(printf 'z%.0s' {1..64}).o")
for path in "${mine[@]}" "$objects/unfinished-old.pith"; do
  echo mine >"$path"
  touch -t 202001010000 "$path"
done
good "a build that goes over the limit" 0 PITH_OBJECT_CACHE_MB=1
good "the objects that were used last" 4 PITH_OBJECT_CACHE_MB=1
held=$(cat "$objects"/*.o | wc -c)
[ "$held" -le 1048576 ] || fail "the cache has $held bytes, and the limit is 1 MB"
[ ! -e "$objects/$(printf '%064d' 1).o" ] && [ -e "$old" ] || fail "the oldest object has to go first"
for path in "${mine[@]}" "$objects/unfinished-new.pith"; do [ -e "$path" ] || fail "the cleanup took $path"; done
[ ! -e "$objects/unfinished-old.pith" ] || fail "an old file that a build didn't finish is still there"

[ $bad = 0 ] && echo "a build with the object cache makes the same programs"
exit $bad
