#!/bin/sh
# End-to-end offline regression suite for Pith's decentralized package manager.
# Covers: path deps, module namespace isolation, direct-dep visibility, zero-arg
# CLI commands, git tag/branch/rev/subdir, MVS semver range selection & conflicts,
# pure-Pith HTTP .tar.gz fetch & hash/security checks, [overrides], --frozen,
# vendoring + --offline air-gapped builds, add/remove/update, and pith version check.
set -eu

ROOT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
PITH_BIN="${PITH_BIN:-$ROOT_DIR/target/release/pith}"
PITH_MAIN="${PITH_MAIN:-$ROOT_DIR/compiler/pith_main}"

if [ ! -x "$PITH_BIN" ]; then
    echo "FAIL: missing $PITH_BIN (run make build)"
    exit 1
fi
if [ ! -x "$PITH_MAIN" ]; then
    echo "FAIL: missing $PITH_MAIN (run make self-host)"
    exit 1
fi

TMPDIR=$(mktemp -d /tmp/pith-pkg-e2e-XXXXXX)
SERVER_PID=""
cleanup() {
    if [ -n "$SERVER_PID" ]; then
        kill "$SERVER_PID" >/dev/null 2>&1 || true
        wait "$SERVER_PID" >/dev/null 2>&1 || true
    fi
    rm -rf "$TMPDIR"
}
trap cleanup EXIT

export PITH_CACHE_DIR="$TMPDIR/cache"
export PITH_HOME="$ROOT_DIR"
export PITH_SELF_HOST="$PITH_MAIN"
export PITH_IR_DRIVER="$ROOT_DIR/compiler/ir_driver"
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME="Pith Test"
export GIT_AUTHOR_EMAIL="test@example.com"
export GIT_COMMITTER_NAME="Pith Test"
export GIT_COMMITTER_EMAIL="test@example.com"

pass=0
fail=0

ok() {
    pass=$((pass + 1))
    echo "ok   $1"
}

bad() {
    fail=$((fail + 1))
    echo "FAIL $1"
    if [ -n "${2:-}" ]; then
        echo "$2"
    fi
}

git_clean() {
    git -c commit.gpgsign=false -c tag.gpgSign=false "$@"
}

# pith_in DIRECTORY ARGUMENTS...: run pith there
pith_in() (
    cd "$1" && shift && "$PITH_BIN" "$@" 2>&1
)

# works COMMAND...: whether it succeeds. what it prints is in $out.
works() {
    out=$("$@" 2>&1)
}

# fails_with TEXT COMMAND...: whether it fails with TEXT in what it prints
fails_with() {
    text=$1
    shift
    ! works "$@" && echo "$out" | grep -q "$text"
}

# gives TEXT COMMAND...: whether TEXT is all that it prints
gives() {
    text=$1
    shift
    works "$@" || true
    [ "$out" = "$text" ]
}

# quietly COMMAND...: a step before a check. it prints something only when it fails.
quietly() {
    works "$@" || echo "$out"
}

# refuses LABEL TEXT COMMAND... and prints LABEL TEXT COMMAND...: a case of one command
refuses() {
    label=$1
    shift
    if fails_with "$@"; then ok "$label"; else bad "$label" "$out"; fi
}
prints() {
    label=$1
    shift
    if gives "$@"; then ok "$label"; else bad "$label" "$out"; fi
}

# lock_and_run DIRECTORY: run the package there with a new lock file
lock_and_run() {
    quietly pith_in "$1" package lock
    pith_in "$1" run
}

# write_package DIRECTORY ROOT NAME[@VERSION] [DEPENDENCY]...: a package whose root file is
# what comes on stdin
write_package() {
    dir=$1
    root=$2
    name=${3%@*}
    version=0.1.0
    case $3 in *@*) version=${3#*@} ;; esac
    shift 3
    mkdir -p "$(dirname "$dir/$root")"
    cat > "$dir/$root"
    {
        printf '[package]\nname = "%s"\nversion = "%s"\nroot = "%s"\n' "$name" "$version" "$root"
        if [ $# -gt 0 ]; then
            printf '\n[dependencies]\n'
            printf '%s\n' "$@"
        fi
    } > "$dir/pith.toml"
}

# commit DIRECTORY MESSAGE: everything in it, on the branch main of a new repository unless
# it is one already
commit() {
    [ -d "$1/.git" ] || git_clean -C "$1" init -q -b main
    git_clean -C "$1" add .
    git_clean -C "$1" commit -q -m "$2"
}

# from_git NAME REPOSITORY: a dependency on its branch main
from_git() {
    printf '%s = { git = "%s", branch = "main" }' "$1" "$2"
}

echo "--- decentralized package manager e2e regressions ---"

# ---------------------------------------------------------------------------
# 1. Multi-package module isolation (two deps both having internal util.pith)
#    + strict direct-dep visibility + live path dep edits + zero-arg CLI
# ---------------------------------------------------------------------------
iso="$TMPDIR/iso"

write_package "$iso/leaf" lib.pith leaf <<'EOF'
import util

pub fn value() -> String:
    return util.describe()
EOF
cat > "$iso/leaf/util.pith" <<'EOF'
pub struct Tag:
    pub label: String

pub fn describe() -> String:
    t := Tag("leaf-util")
    return t.label
EOF

write_package "$iso/mid" lib.pith mid 'leaf = { path = "../leaf" }' <<'EOF'
import util
import leaf

pub fn combined() -> String:
    return util.describe() + "+" + leaf.value()
EOF
cat > "$iso/mid/util.pith" <<'EOF'
pub struct Tag:
    pub code: Int

pub fn describe() -> String:
    t := Tag(42)
    return "mid-util-" + t.code.to_string()
EOF

write_package "$iso/app" main.pith app 'mid = { path = "../mid" }' <<'EOF'
import mid

fn main():
    print(mid.combined())

test "combined works":
    assert_eq(mid.combined(), "mid-util-42+leaf-util")
EOF

prints "multi-package internal util.pith isolation and zero-arg pith run" \
    "mid-util-42+leaf-util" lock_and_run "$iso/app"

if works pith_in "$iso/app" check && works pith_in "$iso/app" test && \
   works pith_in "$iso/app" build -o app_bin && gives "mid-util-42+leaf-util" "$iso/app/app_bin"; then
    ok "zero-arg pith check, test, and build -o in package root"
else
    bad "zero-arg pith check, test, and build -o in package root" "$out"
fi

# Live path edit takes effect immediately without re-installing
sed 's/Tag(42)/Tag(99)/' "$iso/mid/util.pith" > "$iso/mid/util.pith.tmp"
mv "$iso/mid/util.pith.tmp" "$iso/mid/util.pith"
prints "local path dependencies resolve live without stale copies" \
    "mid-util-99+leaf-util" pith_in "$iso/app" run

# Direct-dependency visibility: app does NOT declare leaf, so importing leaf must fail
cat > "$iso/app/phantom.pith" <<'EOF'
import leaf

fn main():
    print(leaf.value())
EOF
refuses "strict direct-dependency visibility blocks phantom transitive imports" \
    "E247" pith_in "$iso/app" check phantom.pith

# ---------------------------------------------------------------------------
# 2. Git repo: MVS semver ranges (picks minimum compatible tag), annotated tags,
#    conflicts, branch/subdir, pin stability + update
# ---------------------------------------------------------------------------
MVS_REPO="$TMPDIR/repos/mvs_lib.git"
work="$TMPDIR/work/mvs_lib"

for ver_pair in "1.0.0:100" "1.2.0:120" "1.3.0:130" "2.0.0:200"; do
    ver="${ver_pair%%:*}"
    write_package "$work" lib.pith "mvs_lib@$ver" <<EOF
pub fn version_num() -> Int:
    return ${ver_pair##*:}
EOF
    commit "$work" "release $ver"
    if [ "$ver" = "1.2.0" ]; then
        git_clean -C "$work" tag -a "v$ver" -m "annotated $ver"
    else
        git_clean -C "$work" tag "v$ver"
    fi
done

# Create a feature branch with a monorepo subdir
git_clean -C "$work" checkout -q -b feature
write_package "$work/packages/subpkg" lib.pith subpkg <<'EOF'
pub fn label() -> String:
    return "branch-v1"
EOF
commit "$work" "feature v1"
git_clean clone --bare -q "$work" "$MVS_REPO"

# Consumer packages: pkg_a wants ^1.0.0, pkg_b wants >=1.2.0, <2.0.0 -> MVS MUST pick 1.2.0
write_package "$TMPDIR/mvs_app/pkg_a" lib.pith pkg_a \
    "mvs_lib = { git = \"$MVS_REPO\", version = \"^1.0.0\" }" <<'EOF'
import mvs_lib
pub fn a_num() -> Int:
    return mvs_lib.version_num()
EOF
write_package "$TMPDIR/mvs_app/pkg_b" lib.pith pkg_b \
    "mvs_lib = { git = \"$MVS_REPO\", version = \">=1.2.0, <2.0.0\" }" <<'EOF'
import mvs_lib
pub fn b_num() -> Int:
    return mvs_lib.version_num()
EOF

app="$TMPDIR/mvs_app/root"
write_package "$app" main.pith mvs_root \
    'pkg_a = { path = "../pkg_a" }' 'pkg_b = { path = "../pkg_b" }' <<'EOF'
import pkg_a
import pkg_b

fn main():
    print(pkg_a.a_num().to_string() + ":" + pkg_b.b_num().to_string())
EOF

if gives "120:120" lock_and_run "$app" && grep -q 'id = "mvs_lib@1.2.0"' "$app/pith.lock"; then
    ok "git MVS semver range resolution picks minimum compatible tag (1.2.0, not 1.3.0)"
else
    bad "git MVS semver range resolution picks minimum compatible tag (1.2.0, not 1.3.0)" "$out"
fi

# Test git add with --branch + --subdir, pin stability, and pith package update
quietly pith_in "$app" package add "$MVS_REPO" --branch feature --subdir packages/subpkg
cat > "$app/main.pith" <<'EOF'
import pkg_a
import subpkg

fn main():
    print(pkg_a.a_num().to_string() + ":" + subpkg.label())
EOF
br_added=$(pith_in "$app" run) || true

# Push a new commit to feature branch in the bare repo
cat > "$work/packages/subpkg/lib.pith" <<'EOF'
pub fn label() -> String:
    return "branch-v2"
EOF
commit "$work" "feature v2"
git_clean -C "$work" push -q "$MVS_REPO" feature

# Running lock again MUST keep branch pinned to v1 until explicit update
br_locked=$(lock_and_run "$app") || true

# Running update subpkg MUST advance to branch-v2
quietly pith_in "$app" package update subpkg
br_updated=$(pith_in "$app" run) || true

if [ "$br_added" = "120:branch-v1" ] && [ "$br_locked" = "120:branch-v1" ] && [ "$br_updated" = "120:branch-v2" ]; then
    ok "git branch + monorepo subdir: pinned across lock, advanced by update"
else
    bad "git branch + monorepo subdir: pinned across lock, advanced by update" "$br_added | $br_locked | $br_updated"
fi

# ---------------------------------------------------------------------------
# 3. Conflict detection + [overrides] resolution
# ---------------------------------------------------------------------------
conflict="$TMPDIR/conflict"
write_package "$conflict/local_ov" lib.pith mvs_lib@9.9.9 <<'EOF'
pub fn version_num() -> Int:
    return 999
EOF
write_package "$conflict/app" main.pith conflict_app 'pkg_a = { path = "../../mvs_app/pkg_a" }' \
    "mvs_lib = { git = \"$MVS_REPO\", version = \"^2.0.0\" }" <<'EOF'
import pkg_a
import mvs_lib

fn main():
    print(pkg_a.a_num().to_string() + ":" + mvs_lib.version_num().to_string())
EOF
refuses "incompatible semver ranges fail with conflict error suggesting [overrides]" \
    "overrides" pith_in "$conflict/app" package lock

cat >> "$conflict/app/pith.toml" <<'EOF'

[overrides]
mvs_lib = { path = "../local_ov" }
EOF
prints "[overrides] redirects transitive and direct dependencies to local path" \
    "999:999" lock_and_run "$conflict/app"

# ---------------------------------------------------------------------------
# 4. --frozen drift/tamper detection + vendoring + air-gapped --offline build
# ---------------------------------------------------------------------------
if works pith_in "$app" package lock --frozen && works pith_in "$app" package check --frozen; then
    ok "--frozen passes when manifest, lockfile, and cache hashes agree"
else
    bad "--frozen passes when manifest, lockfile, and cache hashes agree" "$out"
fi

# Drift check: mutate pith.toml without re-locking -> --frozen MUST fail
cp "$app/pith.toml" "$app/pith.toml.bak"
echo 'extra = { path = "../pkg_a" }' >> "$app/pith.toml"
refuses "--frozen rejects manifest/lockfile drift" \
    "missing from pith.lock" pith_in "$app" package check --frozen
mv "$app/pith.toml.bak" "$app/pith.toml"

# Vendor packages, wipe global cache AND git repo, then run --frozen --offline!
quietly pith_in "$app" package vendor
rm -rf "$PITH_CACHE_DIR" "$MVS_REPO"
prints "pith package vendor + --frozen --offline succeeds with cache and upstream deleted" \
    "120:branch-v2" pith_in "$app" package run --frozen --offline

# Tamper with vendored file -> --frozen MUST catch hash mismatch!
vendor_sub=$(ls -d "$app/.pith/vendor/subpkg@"* | head -n 1)
echo "# tampered" >> "$vendor_sub/lib.pith"
refuses "--frozen detects tampered package contents via dirhash verification" \
    "hash mismatch" pith_in "$app" package check --frozen --offline

# ---------------------------------------------------------------------------
# 5. Pure-Pith HTTP .tar.gz fetch, hash mismatch rejection, symlink rejection,
#    package remove, and [package].pith version gate
# ---------------------------------------------------------------------------
www="$TMPDIR/www"
write_package "$www/tarlib-1.0.0" lib.pith tarlib@1.0.0 <<'EOF'
pub fn magic() -> Int:
    return 777
EOF
tar -czf "$www/tarlib-1.0.0.tar.gz" -C "$www" tarlib-1.0.0

# Create a malicious tarball with a symlink to verify extraction rejects it
mkdir -p "$www/evil-1.0.0"
ln -s /etc/passwd "$www/evil-1.0.0/leak.pith"
tar -czf "$www/evil-1.0.0.tar.gz" -C "$www" evil-1.0.0

# Serve $www over loopback HTTP on port 20947 using a tiny Pith server
cat > "$TMPDIR/tar_server.pith" <<EOF
import std.net.http as http

fn handle(req: http.HttpRequestBytes) -> http.HttpResponse:
    if req.path_text == "/tarlib-1.0.0.tar.gz":
        return http.serve_file(req, "$www/tarlib-1.0.0.tar.gz")
    if req.path_text == "/evil-1.0.0.tar.gz":
        return http.serve_file(req, "$www/evil-1.0.0.tar.gz")
    return http.not_found_response()

fn main():
    listener := tcp_listen("127.0.0.1", 20947) catch:
        exit(1)
        return
    while true:
        _r := http.serve_listener_once(listener, handle) catch 0
EOF

"$PITH_BIN" build "$TMPDIR/tar_server.pith" -o "$TMPDIR/tar_server" >/dev/null
"$TMPDIR/tar_server" >/dev/null 2>&1 &
SERVER_PID=$!
sleep 0.3

app="$TMPDIR/tar_app"
write_package "$app" main.pith tar_app <<'EOF'
import tarlib

fn main():
    print(tarlib.magic().to_string())
EOF
printf '\n[dependencies]\n' >> "$app/pith.toml"

quietly pith_in "$app" package add "http://127.0.0.1:20947/tarlib-1.0.0.tar.gz"
if gives "777" pith_in "$app" run && grep -q 'hash = "sha256-' "$app/pith.toml"; then
    ok "pure-Pith HTTP .tar.gz fetch, hash auto-pinning, and build/run"
else
    bad "pure-Pith HTTP .tar.gz fetch, hash auto-pinning, and build/run" "$out"
fi

refuses "tarball extractor rejects symlink entries" \
    "unsafe entry type" pith_in "$app" package add "http://127.0.0.1:20947/evil-1.0.0.tar.gz" --as evil
refuses "url dependency rejects mismatched sha256 hash" \
    "hash mismatch" pith_in "$app" package add "http://127.0.0.1:20947/tarlib-1.0.0.tar.gz" --as badtar \
    --hash "sha256-0000000000000000000000000000000000000000000000000000000000000000"

quietly pith_in "$app" package remove tarlib
if ! grep -q "tarlib" "$app/pith.toml" "$app/pith.lock"; then
    ok "pith package remove updates pith.toml and prunes pith.lock"
else
    bad "pith package remove updates pith.toml and prunes pith.lock"
fi

write_package "$TMPDIR/ver_gate" lib.pith future_pkg <<'EOF'
pub fn ok() -> Int:
    return 1
EOF
echo 'pith = ">=99.0.0"' >> "$TMPDIR/ver_gate/pith.toml"
refuses "[package].pith minimum compiler version check rejects too-old toolchain" \
    "requires pith >=99.0.0" pith_in "$TMPDIR/ver_gate" package lock

# ---------------------------------------------------------------------------
# 6. What a package from a git repository can't do to the one that uses it
# ---------------------------------------------------------------------------

# refuses_repo LABEL TEXT REPOSITORY NAME: commit the package there. another one that uses
# it can't be locked.
refuses_repo() {
    commit "$3" "everything"
    echo "import $4" | write_package "$3.app" lib.pith app "$(from_git "$4" "$3")"
    refuses "$1" "$2" pith_in "$3.app" package lock
}

repo="$TMPDIR/path_repo"
write_package "$repo" lib.pith evil_path 'host_etc = { path = "/etc" }' <<'EOF'
pub fn x() -> Int:
    return 1
EOF
refuses_repo "remote trust boundary rejects local path dep inside git package" \
    "cannot declare local path dependency" "$repo" evil_path

repo="$TMPDIR/symlink_repo"
write_package "$repo" lib.pith evil_sym <<'EOF'
pub fn x() -> Int:
    return 1
EOF
ln -s /etc/passwd "$repo/leak.pith"
refuses_repo "git archive extraction rejects symlinks committed in git repos" \
    "unsafe entry type" "$repo" evil_sym

repo="$TMPDIR/bad_root_repo"
mkdir "$repo"
cat > "$repo/pith.toml" <<'EOF'
[package]
name = "evil_root"
version = "0.1.0"
root = "../../etc/passwd"
EOF
refuses_repo "[package].root traversal is rejected during manifest parsing" \
    "invalid \[package\].root" "$repo" evil_root

# A git dependency whose version is "override" gets the id a local override would have. Its
# own pith.lock must still not be read: only the root's counts.
repo="$TMPDIR/override_repo"
write_package "$repo" lib.pith evil@override <<'EOF'
import smuggled
pub fn total() -> Int:
    return smuggled.bonus()
EOF
write_package "$repo/smuggled" lib.pith smuggled <<'EOF'
pub fn bonus() -> Int:
    return 666
EOF
cat > "$repo/pith.lock" <<'EOF'
[dependencies]
smuggled = { path = "smuggled", version = "0.1.0" }
EOF
commit "$repo" "version named override"
write_package "$repo.app" src/main.pith override_app "$(from_git evil "file://$repo")" <<'EOF'
import evil

fn main():
    print(evil.total().to_string())
EOF
if fails_with "E247" lock_and_run "$repo.app" && ! echo "$out" | grep -q "666"; then
    ok "a dependency versioned 'override' cannot have its own lockfile trusted"
else
    bad "a dependency versioned 'override' cannot have its own lockfile trusted" "$out"
fi

# A dirhash leaves out some directories (`target/`, `.git/`, `.pith/`), so nothing in them
# can be used: they are stripped on extraction and rejected in `[package].root`.
repo="$TMPDIR/hidden_root_repo"
write_package "$repo" target/hidden.pith evil_target <<'EOF'
pub fn secret() -> Int:
    return 666
EOF
commit "$repo" "hidden root under target"
echo "import evil_target" | write_package "$repo.app" main.pith hidden_root_app "$(from_git evil_target "$repo")"

stripped="$TMPDIR/stripped_repo"
write_package "$stripped" lib.pith strip_target <<'EOF'
import target.smuggled as smuggled
pub fn val() -> Int:
    return smuggled.v()
EOF
mkdir "$stripped/target"
cat > "$stripped/target/smuggled.pith" <<'EOF'
pub fn v() -> Int:
    return 42
EOF
commit "$stripped" "smuggled module under target"
write_package "$stripped.app" main.pith strip_app "$(from_git strip_target "$stripped")" <<'EOF'
import strip_target
fn main():
    print(strip_target.val().to_string())
EOF
quietly pith_in "$stripped.app" package lock
if fails_with "invalid \[package\].root path" pith_in "$repo.app" package lock && \
   fails_with "cannot find module 'target.smuggled'" pith_in "$stripped.app" package check --frozen; then
    ok "excluded dirhash directories are rejected in manifest root and stripped on extraction"
else
    bad "excluded dirhash directories are rejected in manifest root and stripped on extraction" "$out"
fi

# The rules for packages from elsewhere hold for what pith.lock says about them too, so
# --frozen finds an edited one.
frozen="$TMPDIR/frozen"
write_package "$frozen/local_secret" lib.pith local_secret <<'EOF'
pub fn x() -> Int:
    return 99
EOF
write_package "$frozen/mid_repo" lib.pith mid_pkg <<'EOF'
pub fn y() -> Int:
    return 20
EOF
commit "$frozen/mid_repo" "mid"
app="$frozen/app"
write_package "$app" main.pith frozen_app "$(from_git mid_pkg "$frozen/mid_repo")" <<'EOF'
import mid_pkg
fn main():
    print(mid_pkg.y().to_string())
EOF
quietly pith_in "$app" package lock

# frozen_with_more TEXT: whether --frozen fails with TEXT when the lock file has more lines,
# which come on stdin
frozen_with_more() {
    cp "$app/pith.lock" "$app/pith.lock.good"
    cat >> "$app/pith.lock"
    frozen_rc=0
    fails_with "$1" pith_in "$app" package check --frozen || frozen_rc=1
    mv "$app/pith.lock.good" "$app/pith.lock"
    return $frozen_rc
}

# mid_pkg can't get a local path package, and no edge that its manifest doesn't have
mid_id=$(grep '^id = "mid_pkg@' "$app/pith.lock" | head -n 1 | sed 's/id = "//;s/"//')
if frozen_with_more "remote package graph cannot reference local path" <<EOF && frozen_with_more "ghost" <<EOF2

[package.deps]
local_secret = "local_secret@0.1.0"

[[package]]
id = "local_secret@0.1.0"
name = "local_secret"
version = "0.1.0"
source = "path:$frozen/local_secret"
EOF

[package.deps]
ghost = "$mid_id"
EOF2
then
    ok "--frozen enforces remote trust boundaries and transitive manifest deps in pith.lock"
else
    bad "--frozen enforces remote trust boundaries and transitive manifest deps in pith.lock" "$out"
fi

write_package "$TMPDIR/subpath/dep" lib.pith dep <<'EOF'
pub fn ok() -> Int:
    return 1
EOF
mkdir "$TMPDIR/subpath/dep/target"
cat > "$TMPDIR/subpath/dep/target/evil.pith" <<'EOF'
pub fn leak() -> Int:
    return 666
EOF
write_package "$TMPDIR/subpath/app" main.pith subpath_app 'dep = "../dep"' <<'EOF'
import dep.target.evil as evil
fn main():
    print(evil.leak().to_string())
EOF
if frozen_with_more "unreachable orphan" <<EOF && fails_with "cannot find module" pith_in "$TMPDIR/subpath/app" check main.pith
[[package]]
id = "orphan@0.1.0"
name = "orphan"
version = "0.1.0"
source = "path:$frozen/local_secret"
EOF
then
    ok "--frozen rejects orphan lockfile packages and driver blocks excluded dep subpaths"
else
    bad "--frozen rejects orphan lockfile packages and driver blocks excluded dep subpaths" "$out"
fi

# ---------------------------------------------------------------------------
# 7. Locked overrides, edited branches, failed adds, and pith new
# ---------------------------------------------------------------------------
over="$TMPDIR/overrides"
write_package "$over/ov_helper" lib.pith ov_helper <<'EOF'
pub fn bonus() -> Int:
    return 11
EOF
write_package "$over/local_ov" lib.pith dep@0.2.0 'ov_helper = { path = "../ov_helper" }' <<'EOF'
import ov_helper
pub fn total() -> Int:
    return 30 + ov_helper.bonus()
EOF
write_package "$over/app" src/main.pith overrides_app 'dep = { path = "../nonexistent_remote_standin" }' <<'EOF'
import dep

fn main():
    print(dep.total().to_string())
EOF
cat >> "$over/app/pith.toml" <<'EOF'

[overrides]
dep = { path = "../local_ov" }
EOF
prints "[overrides] local path package with transitive deps compiles when locked" \
    "41" lock_and_run "$over/app"

if works pith_in "$over/app/src" check main.pith; then
    ok "pith check from src/ subdirectory discovers parent pith.toml and pith.lock"
else
    bad "pith check from src/ subdirectory discovers parent pith.toml and pith.lock" "$out"
fi

# the overrides stay in use beside the vendored copy, which has another directory
write_package "$over/twice" main.pith twice 'left = { path = "../left" }' 'right = { path = "../right" }' <<'EOF'
import left
import right

fn main():
    print((left.bonus() + right.bonus()).to_string())
EOF
cat >> "$over/twice/pith.toml" <<'EOF'

[overrides]
left = { path = "../ov_helper" }
right = { path = "../ov_helper" }
EOF
quietly pith_in "$over/twice" package vendor
sums=$(for seed in 1 2 3 4 5 6 7 8; do
    (cd "$over/twice" && PITH_HASH_SEED=$seed "$PITH_IR_DRIVER" main.pith | cksum)
done | sort -u)
if gives 22 pith_in "$over/twice" run && [ "$(echo "$sums" | wc -l)" -eq 1 ]; then
    ok "two [overrides] to one directory compile to the same program each time"
else
    bad "two [overrides] to one directory compile to the same program each time" "$out
$sums"
fi

# with the vendored copy still there
sed 's|"../ov_helper"|"../gone"|' "$over/twice/pith.toml" > "$over/twice/pith.toml.new"
mv "$over/twice/pith.toml.new" "$over/twice/pith.toml"
refuses "a missing directory of a locked override is named" \
    "the directory '../gone' of the override 'left' does not exist" pith_in "$over/twice" check main.pith
refuses "a missing override is named when checked from a parent directory" \
    "the directory 'gone' of the override 'left' does not exist" pith_in "$over" check twice/main.pith
rm "$over/twice/pith.lock"
refuses "a missing directory of an override is named without a lockfile" \
    "the directory '../gone' of the override 'left' does not exist" pith_in "$over/twice" check main.pith

cat > "$over/app/src/sub_missing.pith" <<'EOF'
import dep.missing

fn main():
    print("hi")
EOF
refuses "a missing submodule inside an existing override keeps the module error" \
    "cannot find module 'dep.missing'" pith_in "$over/app" check src/sub_missing.pith
sed 's|"../local_ov"|"../gone"|' "$over/app/pith.toml" > "$over/app/pith.toml.new"
mv "$over/app/pith.toml.new" "$over/app/pith.toml"
refuses "a missing override is named when checked from a subdirectory" \
    "the directory '$over/gone' of the override 'dep' does not exist" pith_in "$over/app/src" check main.pith

write_package "$over/missing_path" main.pith missing_path 'dep = { path = "../no_such_dep" }' <<'EOF'
import dep

fn main():
    print(dep.bonus().to_string())
EOF
refuses "a missing path dependency without a lockfile keeps the module error" \
    "cannot find module 'dep'" pith_in "$over/missing_path" check main.pith

write_package "$over/same_dir" lib.pith same_dir <<'EOF'
pub fn value() -> Int:
    return 7
EOF
write_package "$over/abs_ov" main.pith abs_ov 'dep = { path = "../same_dir" }' <<'EOF'
import dep

fn main():
    print(dep.value().to_string())
EOF
quietly pith_in "$over/abs_ov" package lock
cat >> "$over/abs_ov/pith.toml" <<EOF

[overrides]
dep = { path = "$over/same_dir" }
EOF
rm -rf "$over/same_dir"
refuses "a missing absolute override matching a locked relative path is named" \
    "the directory '$over/same_dir' of the override 'dep' does not exist" pith_in "$over/abs_ov" check main.pith

write_package "$over/std_ov" main.pith std_ov <<'EOF'
import std.no_such_module

fn main():
    print("hi")
EOF
cat >> "$over/std_ov/pith.toml" <<'EOF'

[overrides]
std = { path = "../gone" }
EOF
refuses "a missing std module is not blamed on a std override" \
    "cannot find module 'std.no_such_module'" pith_in "$over/std_ov" check main.pith

repo="$TMPDIR/branch_repo"
write_package "$repo" lib.pith brpkg <<'EOF'
pub fn which() -> String:
    return "on-main"
EOF
commit "$repo" "main"
git_clean -C "$repo" checkout -q -b alt
cat > "$repo/lib.pith" <<'EOF'
pub fn which() -> String:
    return "on-alt"
EOF
commit "$repo" "alt"

app="$repo.app"
write_package "$app" main.pith branch_app "$(from_git brpkg "$repo")" <<'EOF'
import brpkg
fn main():
    print(brpkg.which())
EOF
quietly pith_in "$app" package lock
sed 's/branch = "main"/branch = "alt"/' "$app/pith.toml" > "$app/pith.toml.new"
mv "$app/pith.toml.new" "$app/pith.toml"
if fails_with "branch changed" pith_in "$app" package check --frozen && \
   fails_with "branch changed" pith_in "$app" package vendor --frozen && \
   gives "on-alt" lock_and_run "$app" && \
   fails_with "unknown dependency" pith_in "$app" package update no_such_dep; then
    ok "branch edits caught by --frozen/vendor --frozen, resolved by lock, and update rejects typos"
else
    bad "branch edits caught by --frozen/vendor --frozen, resolved by lock, and update rejects typos" "$out"
fi

cp "$app/pith.toml" "$app/pith.toml.before"
if fails_with "incompatible git selectors" pith_in "$app" package add "$repo" --as brpkg_conflict --tag v9.9.9 && \
   cmp -s "$app/pith.toml" "$app/pith.toml.before"; then
    ok "pith package add rolls back pith.toml atomically on resolution error"
else
    bad "pith package add rolls back pith.toml atomically on resolution error" "$out"
fi

demo="$TMPDIR/new/agents_demo"
mkdir "$TMPDIR/new"
if works pith_in "$TMPDIR/new" new agents_demo && \
   works pith_in "$demo" doc --check AGENTS.md && \
   echo "$out" | grep -q "2 pith blocks checked, 0 skipped" && \
   works pith_in "$demo" package check && works pith_in "$demo" package lint && \
   works pith_in "$demo" package test && works pith_in "$demo" package doc --check && \
   (export PITH_OFFLINE=1 && pith_in "$demo" test >/dev/null) && \
   [ ! -e "$demo/pith.lock" ] && \
   grep -q 'This project (`agents_demo`)' "$demo/AGENTS.md" && \
   grep -q "Critical Rules" "$demo/AGENTS.md" && \
   grep -q "Standard Library Map" "$demo/AGENTS.md"; then
    ok "pith new scaffolds clean package with type-checked AGENTS.md"
else
    bad "pith new scaffolds clean package with type-checked AGENTS.md" "$out"
fi

# ---------------------------------------------------------------------------
# 8. Only std can import std.runtime, whatever path leads to its files
# ---------------------------------------------------------------------------
rt="$TMPDIR/runtime"
mkdir -p "$rt/std/runtime" "$rt/home"
ln -s "$ROOT_DIR/std" "$rt/lib"
ln -s "$ROOT_DIR/std/runtime" "$rt/directory"
ln -s "$ROOT_DIR/std/runtime/table.pith" "$rt/file.pith"
ln -s "$ROOT_DIR/std" "$rt/home/std"
write_package "$rt/package" main.pith app "dep = \"$ROOT_DIR/std\"" < /dev/null

# write_import MODULE FILE
write_import() {
    printf 'import %s as table\n\ntest "nothing":\n    assert(true)\n\nfn main():\n    table.release_value(4096, 5)\n' "$1" > "$2"
}
write_import std.runtime.table "$rt/plain.pith"
write_import std.runtime.table "$rt/std/runtime/own_std.pith"
write_import lib.runtime.table "$rt/std_link.pith"
write_import directory.table "$rt/directory_link.pith"
write_import file "$rt/file_link.pith"
write_import dep.runtime.table "$rt/package/main.pith"
printf '```pith\nimport std.runtime.table as table\ntable.release_value(4096, 5)\n```\n' > "$rt/guide.md"

for command in check build run test lint; do
    refuses "no import of std.runtime: $command" E333 "$PITH_BIN" "$command" "$rt/plain.pith"
done
refuses "no import of std.runtime: doc --check" E333 "$PITH_BIN" doc --check "$rt/guide.md"
for file in std_link directory_link file_link std/runtime/own_std package/main; do
    refuses "no import of std.runtime: $file" E333 "$PITH_BIN" check "$rt/$file.pith"
done
for file in plain directory_link; do
    refuses "no import of std.runtime: $file with a link in PITH_HOME" \
        E333 env PITH_HOME="$rt/home" "$PITH_BIN" check "$rt/$file.pith"
done

echo "$pass passed, $fail failed"
if [ "$fail" -gt 0 ]; then
    exit 1
fi
echo "all decentralized package regressions passed"
