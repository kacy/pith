#!/bin/sh
#
# let apt install llvm 19 from the archive of the llvm project, for an ubuntu or debian version
# that has no such package. run this as root.
#
# usage: add_llvm_archive.sh codename
set -eu

archive=https://apt.llvm.org
key=/usr/share/keyrings/llvm.asc

# the archive is signed with this key
curl -fsSL --retry 3 -o "$key" "$archive/llvm-snapshot.gpg.key"
echo "8b2a587ffd672c4687e7581dad4b2f6c1bb2ad6b480cd9771ba2ff48e0b8c75d  $key" | sha256sum -c
chmod 644 "$key"

# ci_install.sh reads only the lists with a name that starts with ubuntu
echo "deb [signed-by=$key] $archive/$1/ llvm-toolchain-$1-19 main" > /etc/apt/sources.list.d/ubuntu-llvm.list
