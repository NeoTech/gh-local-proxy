#!/bin/sh
# Builds the daemon and the command line tool for Linux, on Windows (Git Bash).
# Needs: rustup target add x86_64-unknown-linux-gnu, clang (such as MSYS2's), and
# the headers and libraries of a Linux, taken once from an Ubuntu in WSL that
# has gcc:  WSL_DISTRO=Ubuntu-22.04 sh linux.sh
set -e
cd "$(dirname "$0")"
root="$(cygpath -m "$PWD")/target/linux-sysroot"
lib=usr/lib/x86_64-linux-gnu
if [ ! -e "$root/$lib/libc.so" ]; then
    mkdir -p "$root"
    MSYS_NO_PATHCONV=1 wsl.exe -d "${WSL_DISTRO:?Name a WSL distribution that has gcc}" -- bash -c "cd / && tar -chf - --ignore-failed-read usr/include $lib/*crt*.o $lib/lib{c,m,dl,rt,pthread,util,mvec,gcc_s,c_nonshared}[.-]* $lib/ld-linux-x86-64.so.2 usr/lib/gcc/x86_64-linux-gnu/*/{crt*.o,libgcc*} 2>/dev/null" | tar -C "$root" -xf - || true
fi
[ -e "$root/$lib/libc.so" ] || { echo "The Linux libraries were not found."; exit 1; }
mkdir -p "$root/lib64" "$root/lib"
cp -r "$root/usr/lib/x86_64-linux-gnu" "$root/lib/"
cp "$root/$lib/ld-linux-x86-64.so.2" "$root/lib64/"
gcc=$(ls -d "$root"/usr/lib/gcc/x86_64-linux-gnu/*)
sys=$(cygpath -m "$(rustc --print sysroot)")
lld=$(ls "$sys"/lib/rustlib/*/bin/rust-lld.exe | head -1)
export CC_x86_64_unknown_linux_gnu=clang AR_x86_64_unknown_linux_gnu=ar
export CFLAGS_x86_64_unknown_linux_gnu="--target=x86_64-linux-gnu --sysroot=$root -ffile-prefix-map=$(cygpath -m "$HOME")=~"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$lld"
flags="-Clinker-flavor=ld.lld -Clink-arg=--sysroot=$root -Clink-arg=-L$gcc -Clink-arg=-L$root/$lib"
flags="$flags -Clink-arg=-dynamic-linker=/lib64/ld-linux-x86-64.so.2"
for o in Scrt1.o crti.o; do flags="$flags -Clink-arg=$root/$lib/$o"; done
flags="$flags -Clink-arg=$gcc/crtbeginS.o -Clink-arg=$gcc/crtendS.o -Clink-arg=$root/$lib/crtn.o"
flags="$flags --remap-path-prefix=$(cygpath -w "$HOME")=~ --remap-path-prefix=$sys=rust"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="$flags"
exec cargo "${@:-build}" --target x86_64-unknown-linux-gnu
