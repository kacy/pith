#!/bin/sh
# build the toolchain and pack it as dist/pith-<os>-<arch>.tar.gz, the layout
# install.sh unpacks into PITH_HOME:
#
#   bin/pith                      the command
#   lib/pith_main, lib/ir_driver  the self-hosted compiler and ir driver
#   lib/ir_driver.abi             the runtime ABI stamp verified at startup
#   lib/llvm_driver               the llvm backend, for PITH_BACKEND=llvm
#   lib/count_checker             the count checker, for PITH_CHECK_COUNTS
#   lib/libpith_runtime.a         the runtime every program links against
#   lib/pith_library.*.o          many of the builtins in std/runtime, for each backend
#   std/                          the standard library
#   docs/                         the guides, which `pith doc <topic>` shows
#
# LLVM_LIBRARY=1 is for a machine with the llvm tools. it adds the library for the llvm backend,
# and compiles ir_driver, the front end of each build, with that backend. without the
# library, the backend compiles those builtins with each program.
#
# the asset name carries no version, so the latest release always serves the
# same url for a platform; the version is in the top-level directory name.
set -eu

# Clear every PITH_* setting, so that packaging builds and links against this checkout
# rather than a previously installed toolchain, and for every CPU of the platform.
unset $(env | sed -n 's/^\(PITH_[A-Z_]*\)=.*/\1/p')

case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) echo "unsupported os: $(uname -s)" >&2; exit 1 ;;
esac
case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    arm64 | aarch64) arch=aarch64 ;;
    *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
if [ -n "${RELEASE_TAG:-}" ] && [ "v$version" != "$RELEASE_TAG" ]; then
    echo "error: Cargo.toml version ($version) does not match RELEASE_TAG ($RELEASE_TAG)" >&2
    exit 1
fi
asset="pith-$os-$arch"
stage="dist/pith-$version-$os-$arch"

cargo build --release --locked
# the first program that needs a library makes it, and each of these programs needs the first one
rm -f target/release/pith_library.*.o
make self-host-ir-driver self-host llvm-driver count-checker
if [ "${LLVM_LIBRARY:-}" = 1 ]; then
    probe=$(mktemp)
    PITH_BACKEND=llvm ./target/release/pith build tests/cases/test_sets.pith -o "$probe"
    rm "$probe"
    echo "compiling ir_driver with the llvm backend"
    PITH_BACKEND=llvm ./target/release/pith build compiler/ir_driver.pith -o compiler/ir_driver
else
    echo "LLVM_LIBRARY is not 1: ir_driver stays compiled with cranelift"
fi

cli_version=$(./target/release/pith version)
if [ "$cli_version" != "pith $version" ]; then
    echo "error: target/release/pith version ($cli_version) != pith $version" >&2
    exit 1
fi

rm -rf "$stage" "dist/$asset.tar.gz" "dist/$asset.tar.gz.sha256"
mkdir -p "$stage/bin" "$stage/lib"
cp target/release/pith "$stage/bin/"
cp target/release/libpith_runtime.a target/release/pith_library.*.o compiler/pith_main compiler/ir_driver \
    backend/llvm/pith/llvm_driver backend/shared/pith/count_checker "$stage/lib/"
if [ -f compiler/ir_driver.abi ]; then
    cp compiler/ir_driver.abi "$stage/lib/"
fi
cp -R std "$stage/std"
mkdir -p "$stage/docs"
cp docs/*.md "$stage/docs/"
cp LICENSE README.md CHANGELOG.md "$stage/"

tar -C dist -czf "dist/$asset.tar.gz" "$(basename "$stage")"
if command -v sha256sum >/dev/null 2>&1; then
    (cd dist && sha256sum "$asset.tar.gz" > "$asset.tar.gz.sha256")
elif command -v shasum >/dev/null 2>&1; then
    (cd dist && shasum -a 256 "$asset.tar.gz" > "$asset.tar.gz.sha256")
else
    echo "error: needs sha256sum or shasum to generate checksums" >&2
    exit 1
fi
echo "dist/$asset.tar.gz"
