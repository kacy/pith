#!/usr/bin/env bash
#
# install the llvm tools on a ci runner of any kind that a release is built or tested on, and
# put them on the path of the steps that follow. this is llvm 19, the oldest version that the
# llvm backend takes, or homebrew's current one on an arm mac.
set -euo pipefail

case "$(uname -s)-$(uname -m)" in
  Darwin-x86_64)
    # homebrew has no prebuilt llvm for an intel mac, and building it takes hours.
    # llvm 19 is the last version with a package for one.
    name=LLVM-19.1.7-macOS-X64
    curl -fsSL --retry 3 -o llvm.tar.xz \
      "https://github.com/llvm/llvm-project/releases/download/llvmorg-19.1.7/$name.tar.xz"
    echo "49405e75fbe7ad6f8139a33f59ec8c5112b75b3027405c7b92d19f4c6f02c78a  llvm.tar.xz" | shasum -a 256 -c
    tar -xJf llvm.tar.xz -C "$RUNNER_TEMP" $name/bin/clang $name/bin/clang-19 $name/bin/opt $name/bin/llc
    rm llvm.tar.xz
    bin=$RUNNER_TEMP/$name/bin
    ;;
  Darwin-*)
    HOMEBREW_NO_AUTO_UPDATE=1 brew install llvm
    bin=$(brew --prefix llvm)/bin
    ;;
  *)
    tooling=$(dirname "$0")
    if grep -q '^VERSION_CODENAME=jammy' /etc/os-release; then sudo "$tooling/add_llvm_archive.sh" jammy; fi
    "$tooling/ci_install.sh" clang-19 llvm-19
    bin=/usr/lib/llvm-19/bin
    ;;
esac
echo "$bin" >> "$GITHUB_PATH"
