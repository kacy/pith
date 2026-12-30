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

echo "--- decentralized package manager e2e regressions ---"

# ---------------------------------------------------------------------------
# 1. Multi-package module isolation (two deps both having internal util.pith)
#    + strict direct-dep visibility + live path dep edits + zero-arg CLI
# ---------------------------------------------------------------------------
mkdir -p "$TMPDIR/iso/leaf" "$TMPDIR/iso/mid" "$TMPDIR/iso/app"

cat > "$TMPDIR/iso/leaf/pith.toml" <<'EOF'
[package]
name = "leaf"
version = "0.1.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/iso/leaf/util.pith" <<'EOF'
pub struct Tag:
    pub label: String

pub fn describe() -> String:
    t := Tag("leaf-util")
    return t.label
EOF
cat > "$TMPDIR/iso/leaf/lib.pith" <<'EOF'
import util

pub fn value() -> String:
    return util.describe()
EOF

cat > "$TMPDIR/iso/mid/pith.toml" <<'EOF'
[package]
name = "mid"
version = "0.1.0"
root = "lib.pith"

[dependencies]
leaf = { path = "../leaf" }
EOF
cat > "$TMPDIR/iso/mid/util.pith" <<'EOF'
pub struct Tag:
    pub code: Int

pub fn describe() -> String:
    t := Tag(42)
    return "mid-util-" + t.code.to_string()
EOF
cat > "$TMPDIR/iso/mid/lib.pith" <<'EOF'
import util
import leaf

pub fn combined() -> String:
    return util.describe() + "+" + leaf.value()
EOF

cat > "$TMPDIR/iso/app/pith.toml" <<'EOF'
[package]
name = "app"
version = "0.1.0"
root = "main.pith"

[dependencies]
mid = { path = "../mid" }
EOF
cat > "$TMPDIR/iso/app/main.pith" <<'EOF'
import mid

fn main():
    print(mid.combined())

test "combined works":
    assert_eq(mid.combined(), "mid-util-42+leaf-util")
EOF

out=$(cd "$TMPDIR/iso/app" && "$PITH_BIN" package lock 2>&1) || true
run_out=$(cd "$TMPDIR/iso/app" && "$PITH_BIN" run 2>&1) || true
if [ "$run_out" = "mid-util-42+leaf-util" ]; then
    ok "multi-package internal util.pith isolation and zero-arg pith run"
else
    bad "multi-package internal util.pith isolation" "$out\n$run_out"
fi

if (cd "$TMPDIR/iso/app" && "$PITH_BIN" check >/dev/null 2>&1) && \
   (cd "$TMPDIR/iso/app" && "$PITH_BIN" test >/dev/null 2>&1) && \
   (cd "$TMPDIR/iso/app" && "$PITH_BIN" build -o app_bin >/dev/null 2>&1) && \
   [ "$("$TMPDIR/iso/app/app_bin")" = "mid-util-42+leaf-util" ]; then
    ok "zero-arg pith check, test, and build -o in package root"
else
    bad "zero-arg pith check/test/build"
fi

# Live path edit takes effect immediately without re-installing
sed 's/Tag(42)/Tag(99)/' "$TMPDIR/iso/mid/util.pith" > "$TMPDIR/iso/mid/util.pith.tmp"
mv "$TMPDIR/iso/mid/util.pith.tmp" "$TMPDIR/iso/mid/util.pith"
live_out=$(cd "$TMPDIR/iso/app" && "$PITH_BIN" run 2>&1) || true
if [ "$live_out" = "mid-util-99+leaf-util" ]; then
    ok "local path dependencies resolve live without stale copies"
else
    bad "live local path edit" "$live_out"
fi

# Direct-dependency visibility: app does NOT declare leaf, so importing leaf must fail E247
cat > "$TMPDIR/iso/app/phantom.pith" <<'EOF'
import leaf

fn main():
    print(leaf.value())
EOF
set +e
phantom_out=$(cd "$TMPDIR/iso/app" && "$PITH_BIN" check phantom.pith 2>&1)
phantom_rc=$?
set -e
if [ "$phantom_rc" -ne 0 ] && echo "$phantom_out" | grep -q "E247"; then
    ok "strict direct-dependency visibility blocks phantom transitive imports"
else
    bad "strict direct-dependency visibility" "$phantom_out"
fi

# ---------------------------------------------------------------------------
# 2. Git repo: MVS semver ranges (picks minimum compatible tag), annotated tags,
#    conflicts, branch/subdir, pin stability + update
# ---------------------------------------------------------------------------
MVS_REPO="$TMPDIR/repos/mvs_lib.git"
mkdir -p "$TMPDIR/work/mvs_lib"
git_clean -C "$TMPDIR/work/mvs_lib" init -q -b main

for ver_pair in "1.0.0:100" "1.2.0:120" "1.3.0:130" "2.0.0:200"; do
    ver="${ver_pair%%:*}"
    num="${ver_pair##*:}"
    cat > "$TMPDIR/work/mvs_lib/pith.toml" <<EOF
[package]
name = "mvs_lib"
version = "$ver"
root = "lib.pith"
EOF
    cat > "$TMPDIR/work/mvs_lib/lib.pith" <<EOF
pub fn version_num() -> Int:
    return $num
EOF
    git_clean -C "$TMPDIR/work/mvs_lib" add .
    git_clean -C "$TMPDIR/work/mvs_lib" commit -q -m "release $ver"
    if [ "$ver" = "1.2.0" ]; then
        git_clean -C "$TMPDIR/work/mvs_lib" tag -a "v$ver" -m "annotated $ver"
    else
        git_clean -C "$TMPDIR/work/mvs_lib" tag "v$ver"
    fi
done

# Create a feature branch with a monorepo subdir
git_clean -C "$TMPDIR/work/mvs_lib" checkout -q -b feature
mkdir -p "$TMPDIR/work/mvs_lib/packages/subpkg"
cat > "$TMPDIR/work/mvs_lib/packages/subpkg/pith.toml" <<'EOF'
[package]
name = "subpkg"
version = "0.1.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/work/mvs_lib/packages/subpkg/lib.pith" <<'EOF'
pub fn label() -> String:
    return "branch-v1"
EOF
git_clean -C "$TMPDIR/work/mvs_lib" add .
git_clean -C "$TMPDIR/work/mvs_lib" commit -q -m "feature v1"
git_clean -C "$TMPDIR/work/mvs_lib" clone --bare -q "$TMPDIR/work/mvs_lib" "$MVS_REPO"

# Consumer packages: pkg_a wants ^1.0.0, pkg_b wants >=1.2.0, <2.0.0 -> MVS MUST pick 1.2.0
mkdir -p "$TMPDIR/mvs_app/pkg_a" "$TMPDIR/mvs_app/pkg_b" "$TMPDIR/mvs_app/root"
cat > "$TMPDIR/mvs_app/pkg_a/pith.toml" <<EOF
[package]
name = "pkg_a"
version = "0.1.0"
root = "lib.pith"

[dependencies]
mvs_lib = { git = "$MVS_REPO", version = "^1.0.0" }
EOF
cat > "$TMPDIR/mvs_app/pkg_a/lib.pith" <<'EOF'
import mvs_lib
pub fn a_num() -> Int:
    return mvs_lib.version_num()
EOF

cat > "$TMPDIR/mvs_app/pkg_b/pith.toml" <<EOF
[package]
name = "pkg_b"
version = "0.1.0"
root = "lib.pith"

[dependencies]
mvs_lib = { git = "$MVS_REPO", version = ">=1.2.0, <2.0.0" }
EOF
cat > "$TMPDIR/mvs_app/pkg_b/lib.pith" <<'EOF'
import mvs_lib
pub fn b_num() -> Int:
    return mvs_lib.version_num()
EOF

cat > "$TMPDIR/mvs_app/root/pith.toml" <<'EOF'
[package]
name = "mvs_root"
version = "0.1.0"
root = "main.pith"

[dependencies]
pkg_a = { path = "../pkg_a" }
pkg_b = { path = "../pkg_b" }
EOF
cat > "$TMPDIR/mvs_app/root/main.pith" <<'EOF'
import pkg_a
import pkg_b

fn main():
    print(pkg_a.a_num().to_string() + ":" + pkg_b.b_num().to_string())
EOF

mvs_lock=$(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" package lock 2>&1) || true
mvs_run=$(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" run 2>&1) || true
if [ "$mvs_run" = "120:120" ] && grep -q 'id = "mvs_lib@1.2.0"' "$TMPDIR/mvs_app/root/pith.lock"; then
    ok "git MVS semver range resolution picks minimum compatible tag (1.2.0, not 1.3.0)"
else
    bad "git MVS semver range resolution" "$mvs_lock\n$mvs_run"
fi

# Test git add with --branch + --subdir, pin stability, and pith package update
add_out=$(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" package add "$MVS_REPO" --branch feature --subdir packages/subpkg 2>&1) || true
cat > "$TMPDIR/mvs_app/root/main.pith" <<'EOF'
import pkg_a
import subpkg

fn main():
    print(pkg_a.a_num().to_string() + ":" + subpkg.label())
EOF
br_run1=$(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" run 2>&1) || true

# Push a new commit to feature branch in the bare repo
cat > "$TMPDIR/work/mvs_lib/packages/subpkg/lib.pith" <<'EOF'
pub fn label() -> String:
    return "branch-v2"
EOF
git_clean -C "$TMPDIR/work/mvs_lib" add .
git_clean -C "$TMPDIR/work/mvs_lib" commit -q -m "feature v2"
git_clean -C "$TMPDIR/work/mvs_lib" push -q "$MVS_REPO" feature

# Running lock again MUST keep branch pinned to v1 until explicit update
(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" package lock >/dev/null 2>&1)
br_run_pinned=$(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" run 2>&1) || true

# Running update subpkg MUST advance to branch-v2
(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" package update subpkg >/dev/null 2>&1)
br_run_updated=$(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" run 2>&1) || true

if [ "$br_run1" = "120:branch-v1" ] && [ "$br_run_pinned" = "120:branch-v1" ] && [ "$br_run_updated" = "120:branch-v2" ]; then
    ok "git branch + monorepo subdir: pinned across lock, advanced by update"
else
    bad "git branch + subdir pin/update" "$add_out | $br_run1 | $br_run_pinned | $br_run_updated"
fi

# ---------------------------------------------------------------------------
# 3. Conflict detection + [overrides] resolution
# ---------------------------------------------------------------------------
mkdir -p "$TMPDIR/conflict/app" "$TMPDIR/conflict/local_ov"
cat > "$TMPDIR/conflict/local_ov/pith.toml" <<'EOF'
[package]
name = "mvs_lib"
version = "9.9.9"
root = "lib.pith"
EOF
cat > "$TMPDIR/conflict/local_ov/lib.pith" <<'EOF'
pub fn version_num() -> Int:
    return 999
EOF

cat > "$TMPDIR/conflict/app/pith.toml" <<EOF
[package]
name = "conflict_app"
version = "0.1.0"
root = "main.pith"

[dependencies]
pkg_a = { path = "../../mvs_app/pkg_a" }
mvs_lib = { git = "$MVS_REPO", version = "^2.0.0" }
EOF
cat > "$TMPDIR/conflict/app/main.pith" <<'EOF'
import pkg_a
import mvs_lib

fn main():
    print(pkg_a.a_num().to_string() + ":" + mvs_lib.version_num().to_string())
EOF

set +e
conf_out=$(cd "$TMPDIR/conflict/app" && "$PITH_BIN" package lock 2>&1)
conf_rc=$?
set -e
if [ "$conf_rc" -ne 0 ] && echo "$conf_out" | grep -q "overrides"; then
    ok "incompatible semver ranges fail with conflict error suggesting [overrides]"
else
    bad "semver conflict error" "$conf_out"
fi

cat >> "$TMPDIR/conflict/app/pith.toml" <<'EOF'

[overrides]
mvs_lib = { path = "../local_ov" }
EOF
ov_lock=$(cd "$TMPDIR/conflict/app" && "$PITH_BIN" package lock 2>&1) || true
ov_run=$(cd "$TMPDIR/conflict/app" && "$PITH_BIN" run 2>&1) || true
if [ "$ov_run" = "999:999" ]; then
    ok "[overrides] redirects transitive and direct dependencies to local path"
else
    bad "[overrides] local redirect" "$ov_lock\n$ov_run"
fi

# ---------------------------------------------------------------------------
# 4. --frozen drift/tamper detection + vendoring + air-gapped --offline build
# ---------------------------------------------------------------------------
if (cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" package lock --frozen >/dev/null 2>&1) && \
   (cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" package check --frozen >/dev/null 2>&1); then
    ok "--frozen passes when manifest, lockfile, and cache hashes agree"
else
    bad "--frozen clean check"
fi

# Drift check: mutate pith.toml without re-locking -> --frozen MUST fail
cp "$TMPDIR/mvs_app/root/pith.toml" "$TMPDIR/mvs_app/root/pith.toml.bak"
echo 'extra = { path = "../pkg_a" }' >> "$TMPDIR/mvs_app/root/pith.toml"
set +e
drift_out=$(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" package check --frozen 2>&1)
drift_rc=$?
set -e
mv "$TMPDIR/mvs_app/root/pith.toml.bak" "$TMPDIR/mvs_app/root/pith.toml"
if [ "$drift_rc" -ne 0 ] && echo "$drift_out" | grep -q "missing from pith.lock"; then
    ok "--frozen rejects manifest/lockfile drift"
else
    bad "--frozen drift check" "$drift_out"
fi

# Vendor packages, wipe global cache AND git repo, then run --frozen --offline!
vendor_out=$(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" package vendor 2>&1) || true
rm -rf "$PITH_CACHE_DIR" "$MVS_REPO"
offline_run=$(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" package run --frozen --offline 2>&1) || true
if [ "$offline_run" = "120:branch-v2" ]; then
    ok "pith package vendor + --frozen --offline succeeds with cache and upstream deleted"
else
    bad "vendor + --frozen --offline" "$vendor_out\n$offline_run"
fi

# Tamper with vendored file -> --frozen MUST catch hash mismatch!
vendor_sub=$(ls -d "$TMPDIR/mvs_app/root/.pith/vendor/subpkg@"* | head -n 1)
echo "# tampered" >> "$vendor_sub/lib.pith"
set +e
tamper_out=$(cd "$TMPDIR/mvs_app/root" && "$PITH_BIN" package check --frozen --offline 2>&1)
tamper_rc=$?
set -e
if [ "$tamper_rc" -ne 0 ] && echo "$tamper_out" | grep -q "hash mismatch"; then
    ok "--frozen detects tampered package contents via dirhash verification"
else
    bad "--frozen tamper detection" "$tamper_out"
fi

# ---------------------------------------------------------------------------
# 5. Pure-Pith HTTP .tar.gz fetch, hash mismatch rejection, symlink rejection,
#    package remove, and [package].pith version gate
# ---------------------------------------------------------------------------
mkdir -p "$TMPDIR/www/tarlib-1.0.0" "$TMPDIR/tar_app"
cat > "$TMPDIR/www/tarlib-1.0.0/pith.toml" <<'EOF'
[package]
name = "tarlib"
version = "1.0.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/www/tarlib-1.0.0/lib.pith" <<'EOF'
pub fn magic() -> Int:
    return 777
EOF
tar -czf "$TMPDIR/www/tarlib-1.0.0.tar.gz" -C "$TMPDIR/www" tarlib-1.0.0

# Create a malicious tarball with a symlink to verify extraction rejects it
mkdir -p "$TMPDIR/www/evil-1.0.0"
ln -s /etc/passwd "$TMPDIR/www/evil-1.0.0/leak.pith"
tar -czf "$TMPDIR/www/evil-1.0.0.tar.gz" -C "$TMPDIR/www" evil-1.0.0

# Serve $TMPDIR/www over loopback HTTP on port 20947 using a tiny Pith server
cat > "$TMPDIR/tar_server.pith" <<EOF
import std.net.http as http

fn handle(req: http.HttpRequestBytes) -> http.HttpResponse:
    if req.path_text == "/tarlib-1.0.0.tar.gz":
        return http.serve_file(req, "$TMPDIR/www/tarlib-1.0.0.tar.gz")
    if req.path_text == "/evil-1.0.0.tar.gz":
        return http.serve_file(req, "$TMPDIR/www/evil-1.0.0.tar.gz")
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

cat > "$TMPDIR/tar_app/pith.toml" <<'EOF'
[package]
name = "tar_app"
version = "0.1.0"
root = "main.pith"

[dependencies]
EOF
cat > "$TMPDIR/tar_app/main.pith" <<'EOF'
import tarlib

fn main():
    print(tarlib.magic().to_string())
EOF

tar_add=$(cd "$TMPDIR/tar_app" && "$PITH_BIN" package add "http://127.0.0.1:20947/tarlib-1.0.0.tar.gz" 2>&1) || true
tar_run=$(cd "$TMPDIR/tar_app" && "$PITH_BIN" run 2>&1) || true
if [ "$tar_run" = "777" ] && grep -q 'hash = "sha256-' "$TMPDIR/tar_app/pith.toml"; then
    ok "pure-Pith HTTP .tar.gz fetch, hash auto-pinning, and build/run"
else
    bad "HTTP .tar.gz fetch" "$tar_add\n$tar_run"
fi

# Malicious symlink tarball MUST be rejected
set +e
evil_out=$(cd "$TMPDIR/tar_app" && "$PITH_BIN" package add "http://127.0.0.1:20947/evil-1.0.0.tar.gz" --as evil 2>&1)
evil_rc=$?
set -e
if [ "$evil_rc" -ne 0 ] && echo "$evil_out" | grep -q "unsafe entry type"; then
    ok "tarball extractor rejects symlink entries"
else
    bad "symlink tarball rejection" "$evil_out"
fi

# Hash mismatch MUST be rejected
set +e
bad_hash_out=$(cd "$TMPDIR/tar_app" && "$PITH_BIN" package add "http://127.0.0.1:20947/tarlib-1.0.0.tar.gz" --as badtar --hash "sha256-0000000000000000000000000000000000000000000000000000000000000000" 2>&1)
bad_hash_rc=$?
set -e
if [ "$bad_hash_rc" -ne 0 ] && echo "$bad_hash_out" | grep -q "hash mismatch"; then
    ok "url dependency rejects mismatched sha256 hash"
else
    bad "url hash mismatch rejection" "$bad_hash_out"
fi

# pith package remove removes dep and prunes pith.lock
rm_out=$(cd "$TMPDIR/tar_app" && "$PITH_BIN" package remove tarlib 2>&1) || true
if ! grep -q "tarlib" "$TMPDIR/tar_app/pith.toml" && ! grep -q "tarlib" "$TMPDIR/tar_app/pith.lock"; then
    ok "pith package remove updates pith.toml and prunes pith.lock"
else
    bad "pith package remove" "$rm_out"
fi

# [package].pith toolchain minimum version gate
mkdir -p "$TMPDIR/ver_gate"
cat > "$TMPDIR/ver_gate/pith.toml" <<'EOF'
[package]
name = "future_pkg"
version = "0.1.0"
root = "lib.pith"
pith = ">=99.0.0"
EOF
cat > "$TMPDIR/ver_gate/lib.pith" <<'EOF'
pub fn ok() -> Int:
    return 1
EOF
set +e
vg_out=$(cd "$TMPDIR/ver_gate" && "$PITH_BIN" package lock 2>&1)
vg_rc=$?
set -e
if [ "$vg_rc" -ne 0 ] && echo "$vg_out" | grep -q "requires pith >=99.0.0"; then
    ok "[package].pith minimum compiler version check rejects too-old toolchain"
else
    bad "pith toolchain version gate" "$vg_out"
fi

# ---------------------------------------------------------------------------
# 6. Hardening & Reliability Regressions (C1, C2, C4, H1, H3, H4, H5, M1)
# ---------------------------------------------------------------------------

# C1: Untrusted remote git dep cannot declare local `path` dependency
mkdir -p "$TMPDIR/sec/bad_path_repo" "$TMPDIR/sec/app_c1"
git_clean -C "$TMPDIR/sec/bad_path_repo" init -q -b main
cat > "$TMPDIR/sec/bad_path_repo/pith.toml" <<'EOF'
[package]
name = "evil_path"
version = "0.1.0"
root = "lib.pith"

[dependencies]
host_etc = { path = "/etc" }
EOF
cat > "$TMPDIR/sec/bad_path_repo/lib.pith" <<'EOF'
pub fn x() -> Int:
    return 1
EOF
git_clean -C "$TMPDIR/sec/bad_path_repo" add .
git_clean -C "$TMPDIR/sec/bad_path_repo" commit -q -m "evil path dep"
cat > "$TMPDIR/sec/app_c1/pith.toml" <<EOF
[package]
name = "app_c1"
version = "0.1.0"
root = "lib.pith"

[dependencies]
evil_path = { git = "$TMPDIR/sec/bad_path_repo", branch = "main" }
EOF
cat > "$TMPDIR/sec/app_c1/lib.pith" <<'EOF'
import evil_path
EOF
set +e
c1_out=$(cd "$TMPDIR/sec/app_c1" && "$PITH_BIN" package lock 2>&1)
c1_rc=$?
set -e
if [ "$c1_rc" -ne 0 ] && echo "$c1_out" | grep -q "cannot declare local path dependency"; then
    ok "remote trust boundary rejects local path dep inside git package"
else
    bad "remote trust boundary (C1)" "$c1_out"
fi

# C2: Git repo committing a symlink is rejected via bare-repo git archive + tar extractor
mkdir -p "$TMPDIR/sec/symlink_repo" "$TMPDIR/sec/app_c2"
git_clean -C "$TMPDIR/sec/symlink_repo" init -q -b main
cat > "$TMPDIR/sec/symlink_repo/pith.toml" <<'EOF'
[package]
name = "evil_sym"
version = "0.1.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/sec/symlink_repo/lib.pith" <<'EOF'
pub fn x() -> Int:
    return 1
EOF
ln -s /etc/passwd "$TMPDIR/sec/symlink_repo/leak.pith"
git_clean -C "$TMPDIR/sec/symlink_repo" add .
git_clean -C "$TMPDIR/sec/symlink_repo" commit -q -m "commit symlink"
cat > "$TMPDIR/sec/app_c2/pith.toml" <<EOF
[package]
name = "app_c2"
version = "0.1.0"
root = "lib.pith"

[dependencies]
evil_sym = { git = "$TMPDIR/sec/symlink_repo", branch = "main" }
EOF
cat > "$TMPDIR/sec/app_c2/lib.pith" <<'EOF'
import evil_sym
EOF
set +e
c2_out=$(cd "$TMPDIR/sec/app_c2" && "$PITH_BIN" package lock 2>&1)
c2_rc=$?
set -e
if [ "$c2_rc" -ne 0 ] && echo "$c2_out" | grep -q "unsafe entry type"; then
    ok "git archive extraction rejects symlinks committed in git repos"
else
    bad "git symlink rejection (C2)" "$c2_out"
fi

# C4: [package].root traversal is rejected
mkdir -p "$TMPDIR/sec/bad_root_repo" "$TMPDIR/sec/app_c4"
git_clean -C "$TMPDIR/sec/bad_root_repo" init -q -b main
cat > "$TMPDIR/sec/bad_root_repo/pith.toml" <<'EOF'
[package]
name = "evil_root"
version = "0.1.0"
root = "../../etc/passwd"
EOF
git_clean -C "$TMPDIR/sec/bad_root_repo" add .
git_clean -C "$TMPDIR/sec/bad_root_repo" commit -q -m "traversal root"
cat > "$TMPDIR/sec/app_c4/pith.toml" <<EOF
[package]
name = "app_c4"
version = "0.1.0"
root = "lib.pith"

[dependencies]
evil_root = { git = "$TMPDIR/sec/bad_root_repo", branch = "main" }
EOF
cat > "$TMPDIR/sec/app_c4/lib.pith" <<'EOF'
import evil_root
EOF
set +e
c4_out=$(cd "$TMPDIR/sec/app_c4" && "$PITH_BIN" package lock 2>&1)
c4_rc=$?
set -e
if [ "$c4_rc" -ne 0 ] && echo "$c4_out" | grep -q "invalid \[package\].root"; then
    ok "[package].root traversal is rejected during manifest parsing"
else
    bad "[package].root traversal (C4)" "$c4_out"
fi

# H2: a git dependency whose version is "override" gets the id a local override
# would have. its own pith.lock must still not be read: only the root's counts.
mkdir -p "$TMPDIR/h2/evil/smuggled" "$TMPDIR/h2/app/src"
git_clean -C "$TMPDIR/h2/evil" init -q -b main
cat > "$TMPDIR/h2/evil/pith.toml" <<'EOF'
[package]
name = "evil"
version = "override"
root = "lib.pith"
EOF
cat > "$TMPDIR/h2/evil/lib.pith" <<'EOF'
import smuggled
pub fn total() -> Int:
    return smuggled.bonus()
EOF
cat > "$TMPDIR/h2/evil/smuggled/pith.toml" <<'EOF'
[package]
name = "smuggled"
version = "0.1.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/h2/evil/smuggled/lib.pith" <<'EOF'
pub fn bonus() -> Int:
    return 666
EOF
cat > "$TMPDIR/h2/evil/pith.lock" <<'EOF'
[dependencies]
smuggled = { path = "smuggled", version = "0.1.0" }
EOF
git_clean -C "$TMPDIR/h2/evil" add .
git_clean -C "$TMPDIR/h2/evil" commit -q -m "version named override"
cat > "$TMPDIR/h2/app/pith.toml" <<EOF
[package]
name = "h2_app"
version = "0.1.0"
root = "src/main.pith"

[dependencies]
evil = { git = "file://$TMPDIR/h2/evil", branch = "main" }
EOF
cat > "$TMPDIR/h2/app/src/main.pith" <<'EOF'
import evil

fn main():
    print(evil.total().to_string())
EOF
h2_lock=$(cd "$TMPDIR/h2/app" && "$PITH_BIN" package lock 2>&1) || true
h2_run=$(cd "$TMPDIR/h2/app" && "$PITH_BIN" run 2>&1) || true
if ! echo "$h2_run" | grep -q "666" && echo "$h2_run" | grep -q "E247"; then
    ok "a dependency versioned 'override' cannot have its own lockfile trusted"
else
    bad "dependency versioned 'override'" "$h2_lock | $h2_run"
fi

# H3: Local [overrides] package with its OWN transitive dependency compiles cleanly when locked
mkdir -p "$TMPDIR/h3/ov_helper" "$TMPDIR/h3/local_ov" "$TMPDIR/h3/app"
cat > "$TMPDIR/h3/ov_helper/pith.toml" <<'EOF'
[package]
name = "ov_helper"
version = "0.1.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/h3/ov_helper/lib.pith" <<'EOF'
pub fn bonus() -> Int:
    return 11
EOF
cat > "$TMPDIR/h3/local_ov/pith.toml" <<'EOF'
[package]
name = "dep"
version = "0.2.0"
root = "lib.pith"

[dependencies]
ov_helper = { path = "../ov_helper" }
EOF
cat > "$TMPDIR/h3/local_ov/lib.pith" <<'EOF'
import ov_helper
pub fn total() -> Int:
    return 30 + ov_helper.bonus()
EOF
cat > "$TMPDIR/h3/app/pith.toml" <<'EOF'
[package]
name = "h3_app"
version = "0.1.0"
root = "src/main.pith"

[dependencies]
dep = { path = "../nonexistent_remote_standin" }

[overrides]
dep = { path = "../local_ov" }
EOF
mkdir -p "$TMPDIR/h3/app/src"
cat > "$TMPDIR/h3/app/src/main.pith" <<'EOF'
import dep

fn main():
    print(dep.total().to_string())
EOF
h3_lock=$(cd "$TMPDIR/h3/app" && "$PITH_BIN" package lock 2>&1) || true
h3_run=$(cd "$TMPDIR/h3/app" && "$PITH_BIN" run 2>&1) || true
if [ "$h3_run" = "41" ]; then
    ok "[overrides] local path package with transitive deps compiles when locked"
else
    bad "[overrides] transitive deps (H3)" "$h3_lock\n$h3_run"
fi

# M1: Running pith check from inside src/ subdirectory finds ../pith.toml and ../pith.lock
if (cd "$TMPDIR/h3/app/src" && "$PITH_BIN" check main.pith >/dev/null 2>&1); then
    ok "pith check from src/ subdirectory discovers parent pith.toml and pith.lock"
else
    bad "subdirectory package root discovery (M1)"
fi

# H1 + H4: Branch edit detected by --frozen AND re-resolved by lock; unknown update name fails
mkdir -p "$TMPDIR/h4/repo" "$TMPDIR/h4/app"
git_clean -C "$TMPDIR/h4/repo" init -q -b main
cat > "$TMPDIR/h4/repo/pith.toml" <<'EOF'
[package]
name = "brpkg"
version = "0.1.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/h4/repo/lib.pith" <<'EOF'
pub fn which() -> String:
    return "on-main"
EOF
git_clean -C "$TMPDIR/h4/repo" add .
git_clean -C "$TMPDIR/h4/repo" commit -q -m "main"
git_clean -C "$TMPDIR/h4/repo" checkout -q -b alt
cat > "$TMPDIR/h4/repo/lib.pith" <<'EOF'
pub fn which() -> String:
    return "on-alt"
EOF
git_clean -C "$TMPDIR/h4/repo" add .
git_clean -C "$TMPDIR/h4/repo" commit -q -m "alt"

cat > "$TMPDIR/h4/app/pith.toml" <<EOF
[package]
name = "h4_app"
version = "0.1.0"
root = "main.pith"

[dependencies]
brpkg = { git = "$TMPDIR/h4/repo", branch = "main" }
EOF
cat > "$TMPDIR/h4/app/main.pith" <<'EOF'
import brpkg
fn main():
    print(brpkg.which())
EOF
(cd "$TMPDIR/h4/app" && "$PITH_BIN" package lock >/dev/null 2>&1)
sed 's/branch = "main"/branch = "alt"/' "$TMPDIR/h4/app/pith.toml" > "$TMPDIR/h4/app/pith.toml.new"
mv "$TMPDIR/h4/app/pith.toml.new" "$TMPDIR/h4/app/pith.toml"
set +e
h1_br_out=$(cd "$TMPDIR/h4/app" && "$PITH_BIN" package check --frozen 2>&1)
h1_br_rc=$?
h1_vend_out=$(cd "$TMPDIR/h4/app" && "$PITH_BIN" package vendor --frozen 2>&1)
h1_vend_rc=$?
set -e
(cd "$TMPDIR/h4/app" && "$PITH_BIN" package lock >/dev/null 2>&1)
h4_alt_run=$(cd "$TMPDIR/h4/app" && "$PITH_BIN" run 2>&1) || true
set +e
h4_typo_out=$(cd "$TMPDIR/h4/app" && "$PITH_BIN" package update no_such_dep 2>&1)
h4_typo_rc=$?
set -e
if [ "$h1_br_rc" -ne 0 ] && echo "$h1_br_out" | grep -q "branch changed" && \
   [ "$h1_vend_rc" -ne 0 ] && [ "$h4_alt_run" = "on-alt" ] && \
   [ "$h4_typo_rc" -ne 0 ] && echo "$h4_typo_out" | grep -q "unknown dependency"; then
    ok "branch edits caught by --frozen/vendor --frozen, resolved by lock, and update rejects typos"
else
    bad "branch --frozen/lock/update check (H1/H4)" "$h1_br_out | $h1_vend_out | $h4_alt_run | $h4_typo_out"
fi

# H5: pith package add rolls back pith.toml when resolution fails
cp "$TMPDIR/h4/app/pith.toml" "$TMPDIR/h4/app/pith.toml.before"
set +e
h5_out=$(cd "$TMPDIR/h4/app" && "$PITH_BIN" package add "$TMPDIR/h4/repo" --as brpkg_conflict --tag v9.9.9 2>&1)
h5_rc=$?
set -e
if [ "$h5_rc" -ne 0 ] && cmp -s "$TMPDIR/h4/app/pith.toml" "$TMPDIR/h4/app/pith.toml.before"; then
    ok "pith package add rolls back pith.toml atomically on resolution error"
else
    bad "pith package add rollback (H5)" "$h5_out"
fi

# H6: pith new generates a clean starter package and a type-checked AGENTS.md
mkdir -p "$TMPDIR/h6"
set +e
h6_new_out=$(cd "$TMPDIR/h6" && "$PITH_BIN" new agents_demo 2>&1)
h6_new_rc=$?
h6_doc_out=$(cd "$TMPDIR/h6/agents_demo" && "$PITH_BIN" doc --check AGENTS.md 2>&1)
h6_doc_rc=$?
h6_pkg_ok=0
if [ "$h6_new_rc" -eq 0 ]; then
    if (cd "$TMPDIR/h6/agents_demo" && "$PITH_BIN" package check >/dev/null 2>&1) && \
       (cd "$TMPDIR/h6/agents_demo" && "$PITH_BIN" package lint >/dev/null 2>&1) && \
       (cd "$TMPDIR/h6/agents_demo" && "$PITH_BIN" package test >/dev/null 2>&1) && \
       (cd "$TMPDIR/h6/agents_demo" && "$PITH_BIN" package doc --check >/dev/null 2>&1) && \
       (cd "$TMPDIR/h6/agents_demo" && PITH_OFFLINE=1 "$PITH_BIN" test >/dev/null 2>&1) && \
       [ ! -e "$TMPDIR/h6/agents_demo/pith.lock" ]; then
        h6_pkg_ok=1
    fi
fi
set -e
if [ "$h6_new_rc" -eq 0 ] && [ "$h6_doc_rc" -eq 0 ] && [ "$h6_pkg_ok" -eq 1 ] && \
   echo "$h6_doc_out" | grep -q "2 pith blocks checked, 0 skipped" && \
   grep -q 'This project (`agents_demo`)' "$TMPDIR/h6/agents_demo/AGENTS.md" && \
   grep -q "Critical Rules" "$TMPDIR/h6/agents_demo/AGENTS.md" && \
   grep -q "Standard Library Map" "$TMPDIR/h6/agents_demo/AGENTS.md"; then
    ok "pith new scaffolds clean package with type-checked AGENTS.md"
else
    bad "pith new AGENTS.md verification (H6)" "$h6_new_out | $h6_doc_out | pkg_ok=$h6_pkg_ok"
fi

# C5: Excluded dirhash directories (`target/`, `.git/`, `.pith/`) are stripped on
# extraction and rejected in `[package].root`, blocking unhashed payload smuggling.
mkdir -p "$TMPDIR/c5/evil_repo/target" "$TMPDIR/c5/app_root" "$TMPDIR/c5/clean_repo/target" "$TMPDIR/c5/app_strip"
git_clean -C "$TMPDIR/c5/evil_repo" init -q -b main
cat > "$TMPDIR/c5/evil_repo/pith.toml" <<'EOF'
[package]
name = "evil_target"
version = "0.1.0"
root = "target/hidden.pith"
EOF
cat > "$TMPDIR/c5/evil_repo/target/hidden.pith" <<'EOF'
pub fn secret() -> Int:
    return 666
EOF
git_clean -C "$TMPDIR/c5/evil_repo" add .
git_clean -C "$TMPDIR/c5/evil_repo" commit -q -m "hidden root under target"
cat > "$TMPDIR/c5/app_root/pith.toml" <<EOF
[package]
name = "app_c5_root"
version = "0.1.0"
root = "main.pith"

[dependencies]
evil_target = { git = "$TMPDIR/c5/evil_repo", branch = "main" }
EOF
cat > "$TMPDIR/c5/app_root/main.pith" <<'EOF'
import evil_target
EOF
set +e
c5_root_out=$(cd "$TMPDIR/c5/app_root" && "$PITH_BIN" package lock 2>&1)
c5_root_rc=$?
set -e

git_clean -C "$TMPDIR/c5/clean_repo" init -q -b main
cat > "$TMPDIR/c5/clean_repo/pith.toml" <<'EOF'
[package]
name = "strip_target"
version = "0.1.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/c5/clean_repo/lib.pith" <<'EOF'
import target.smuggled as smuggled
pub fn val() -> Int:
    return smuggled.v()
EOF
cat > "$TMPDIR/c5/clean_repo/target/smuggled.pith" <<'EOF'
pub fn v() -> Int:
    return 42
EOF
git_clean -C "$TMPDIR/c5/clean_repo" add .
git_clean -C "$TMPDIR/c5/clean_repo" commit -q -m "smuggled module under target"
cat > "$TMPDIR/c5/app_strip/pith.toml" <<EOF
[package]
name = "app_c5_strip"
version = "0.1.0"
root = "main.pith"

[dependencies]
strip_target = { git = "$TMPDIR/c5/clean_repo", branch = "main" }
EOF
cat > "$TMPDIR/c5/app_strip/main.pith" <<'EOF'
import strip_target
fn main():
    print(strip_target.val().to_string())
EOF
(cd "$TMPDIR/c5/app_strip" && "$PITH_BIN" package lock >/dev/null 2>&1) || true
set +e
c5_strip_out=$(cd "$TMPDIR/c5/app_strip" && "$PITH_BIN" package check --frozen 2>&1)
c5_strip_rc=$?
set -e
if [ "$c5_root_rc" -ne 0 ] && echo "$c5_root_out" | grep -q "invalid \[package\].root path" && [ "$c5_strip_rc" -ne 0 ] && echo "$c5_strip_out" | grep -q "cannot find module 'target.smuggled'"; then
    ok "excluded dirhash directories are rejected in manifest root and stripped on extraction (C5)"
else
    bad "dirhash exclusion smuggling (C5)" "$c5_root_out | strip_rc=$c5_strip_rc $c5_strip_out"
fi

# C6: --frozen verifies remote packages' transitive manifest deps AND enforces
# remote trust boundaries on locked dependencies (rejecting tampered pith.lock).
mkdir -p "$TMPDIR/c6/leaf_repo" "$TMPDIR/c6/mid_repo" "$TMPDIR/c6/local_secret" "$TMPDIR/c6/app"
git_clean -C "$TMPDIR/c6/leaf_repo" init -q -b main
cat > "$TMPDIR/c6/leaf_repo/pith.toml" <<'EOF'
[package]
name = "leaf_pkg"
version = "0.1.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/c6/leaf_repo/lib.pith" <<'EOF'
pub fn x() -> Int:
    return 10
EOF
git_clean -C "$TMPDIR/c6/leaf_repo" add .
git_clean -C "$TMPDIR/c6/leaf_repo" commit -q -m "leaf"

cat > "$TMPDIR/c6/local_secret/pith.toml" <<'EOF'
[package]
name = "local_secret"
version = "0.1.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/c6/local_secret/lib.pith" <<'EOF'
pub fn x() -> Int:
    return 99
EOF

git_clean -C "$TMPDIR/c6/mid_repo" init -q -b main
cat > "$TMPDIR/c6/mid_repo/pith.toml" <<'EOF'
[package]
name = "mid_pkg"
version = "0.1.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/c6/mid_repo/lib.pith" <<'EOF'
pub fn y() -> Int:
    return 20
EOF
git_clean -C "$TMPDIR/c6/mid_repo" add .
git_clean -C "$TMPDIR/c6/mid_repo" commit -q -m "mid"

cat > "$TMPDIR/c6/app/pith.toml" <<EOF
[package]
name = "app_c6"
version = "0.1.0"
root = "main.pith"

[dependencies]
mid_pkg = { git = "$TMPDIR/c6/mid_repo", branch = "main" }
EOF
cat > "$TMPDIR/c6/app/main.pith" <<'EOF'
import mid_pkg
fn main():
    print(mid_pkg.y().to_string())
EOF
(cd "$TMPDIR/c6/app" && "$PITH_BIN" package lock >/dev/null 2>&1)
cp "$TMPDIR/c6/app/pith.lock" "$TMPDIR/c6/app/pith.lock.good"

# 1. Tamper mid_pkg's locked deps in pith.lock to inject a local path package
cat >> "$TMPDIR/c6/app/pith.lock" <<EOF

[package.deps]
local_secret = "local_secret@0.1.0"

[[package]]
id = "local_secret@0.1.0"
name = "local_secret"
version = "0.1.0"
source = "path:$TMPDIR/c6/local_secret"
EOF

set +e
c6_tamper_out=$(cd "$TMPDIR/c6/app" && "$PITH_BIN" package check --frozen 2>&1)
c6_tamper_rc=$?
set -e

# 2. Tamper mid_pkg's locked deps in pith.lock to wire an undeclared edge to an existing locked package
cp "$TMPDIR/c6/app/pith.lock.good" "$TMPDIR/c6/app/pith.lock"
mid_id=$(grep '^id = "mid_pkg@' "$TMPDIR/c6/app/pith.lock" | head -n 1 | sed 's/id = "//;s/"//')
cat >> "$TMPDIR/c6/app/pith.lock" <<EOF

[package.deps]
ghost = "$mid_id"
EOF
set +e
c6_drift_out=$(cd "$TMPDIR/c6/app" && "$PITH_BIN" package check --frozen 2>&1)
c6_drift_rc=$?
set -e

if [ "$c6_tamper_rc" -ne 0 ] && echo "$c6_tamper_out" | grep -q "remote package graph cannot reference local path" && \
   [ "$c6_drift_rc" -ne 0 ] && echo "$c6_drift_out" | grep -q "ghost"; then
    ok "--frozen enforces remote trust boundaries and transitive manifest deps in pith.lock (C6)"
else
    bad "--frozen remote lockfile tamper detection (C6)" "tamper=$c6_tamper_rc($c6_tamper_out) | drift=$c6_drift_rc($c6_drift_out)"
fi

# ---------------------------------------------------------------------------
# 11. SH-C15 & SH-C16: orphan [[package]] entries rejected under --frozen, and
#     excluded dirhash directories (target/, .git/, etc.) cannot be imported
#     from dependencies.
# ---------------------------------------------------------------------------
cp "$TMPDIR/c6/app/pith.lock.good" "$TMPDIR/c6/app/pith.lock"
cat >> "$TMPDIR/c6/app/pith.lock" <<EOF

[[package]]
id = "orphan@0.1.0"
name = "orphan"
version = "0.1.0"
source = "path:$TMPDIR/c6/local_secret"
EOF

set +e
shc15_out=$(cd "$TMPDIR/c6/app" && "$PITH_BIN" package check --frozen 2>&1)
shc15_rc=$?
set -e

mkdir -p "$TMPDIR/shc16/dep/target" "$TMPDIR/shc16/app"
cat > "$TMPDIR/shc16/dep/pith.toml" <<'EOF'
[package]
name = "dep"
version = "0.1.0"
root = "lib.pith"
EOF
cat > "$TMPDIR/shc16/dep/lib.pith" <<'EOF'
pub fn ok() -> Int:
    return 1
EOF
cat > "$TMPDIR/shc16/dep/target/evil.pith" <<'EOF'
pub fn leak() -> Int:
    return 666
EOF
cat > "$TMPDIR/shc16/app/pith.toml" <<'EOF'
[package]
name = "app_shc16"
version = "0.1.0"
root = "main.pith"

[dependencies]
dep = "../dep"
EOF
cat > "$TMPDIR/shc16/app/main.pith" <<'EOF'
import dep.target.evil as evil
fn main():
    print(evil.leak().to_string())
EOF

set +e
shc16_out=$(cd "$TMPDIR/shc16/app" && "$PITH_BIN" check main.pith 2>&1)
shc16_rc=$?
set -e

if [ "$shc15_rc" -ne 0 ] && echo "$shc15_out" | grep -q "unreachable orphan" && \
   [ "$shc16_rc" -ne 0 ]; then
    ok "--frozen rejects orphan lockfile packages (SH-C15) and driver blocks excluded dep subpaths (SH-C16)"
else
    bad "SH-C15 / SH-C16 package hardening" "shc15=$shc15_rc($shc15_out) | shc16=$shc16_rc($shc16_out)"
fi

# Only std can import std.runtime, whatever path leads to its files
rt="$TMPDIR/runtime"
mkdir -p "$rt/package" "$rt/std/runtime" "$rt/home"
ln -s "$ROOT_DIR/std" "$rt/lib"
ln -s "$ROOT_DIR/std/runtime" "$rt/directory"
ln -s "$ROOT_DIR/std/runtime/table.pith" "$rt/file.pith"
ln -s "$ROOT_DIR/std" "$rt/home/std"
cat > "$rt/package/pith.toml" <<EOF
[package]
name = "app"
version = "0.1.0"
root = "main.pith"

[dependencies]
dep = "$ROOT_DIR/std"
EOF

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

# expect_e333 LABEL COMMAND...
expect_e333() {
    label=$1
    shift
    set +e
    rt_out=$("$@" 2>&1)
    rt_rc=$?
    set -e
    if [ "$rt_rc" -ne 0 ] && echo "$rt_out" | grep -q "E333"; then
        ok "no import of std.runtime: $label"
    else
        bad "no import of std.runtime: $label" "$rt_out"
    fi
}
for command in check build run test lint; do
    expect_e333 "$command" "$PITH_BIN" "$command" "$rt/plain.pith"
done
expect_e333 "doc --check" "$PITH_BIN" doc --check "$rt/guide.md"
for file in std_link directory_link file_link std/runtime/own_std package/main; do
    expect_e333 "$file" "$PITH_BIN" check "$rt/$file.pith"
done
for file in plain directory_link; do
    expect_e333 "$file with a link in PITH_HOME" env PITH_HOME="$rt/home" "$PITH_BIN" check "$rt/$file.pith"
done

echo "$pass passed, $fail failed"
if [ "$fail" -gt 0 ]; then
    exit 1
fi
echo "all decentralized package regressions passed"
