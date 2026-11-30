#!/bin/sh
# Build GCC and binutils that run on NodeOS.
#
#   scripts/build-gcc.sh [stage...]       stages: cross native install (default: all)
#
# Two builds, because GCC is C++ and NodeOS has no C++ runtime yet:
#
#   cross   build/xgcc/     an x86_64-linux-musl cross compiler on the host,
#                           built against build/sysroot. It exists for one
#                           reason: it produces libstdc++.a for musl, which
#                           the next stage needs to link cc1.
#   native  build/gcc/      binutils and GCC again, this time with NodeOS as
#                           the host: a Canadian cross (build = this machine,
#                           host = target = x86_64-linux-musl), compiled by the
#                           cross compiler and linked through lx.ld and liblx
#                           (scripts/lx-cc). The result is installed into
#                           build/gcc/root, the tree that goes onto the disk.
#
# Sources are fetched once into build/cache and pinned by hash. Needs the
# sysroot (scripts/build-musl.sh) and build/lx/liblx.a (`make lx`).
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
cache=$root/build/cache
sysroot=$root/build/sysroot
liblx=$root/build/lx/liblx.a
xgcc=$root/build/xgcc
native=$root/build/gcc
jobs=${JOBS:-$(nproc)}
target=x86_64-linux-musl

gcc_ver=14.2.0
binutils_ver=2.43.1
gmp_ver=6.3.0
mpfr_ver=4.2.1
mpc_ver=1.3.1

[ -f "$sysroot/lib/libc.a" ] || { echo "build-gcc: no sysroot; run scripts/build-musl.sh" >&2; exit 1; }

fetch() { # url sha256
    file=$cache/${1##*/}
    if [ ! -f "$file" ]; then
        curl -fsSL --retry 3 -o "$file.part" "$1"
        mv "$file.part" "$file"
    fi
    echo "$2  $file" | sha256sum -c --quiet - || { echo "build-gcc: bad hash for $file" >&2; exit 1; }
}

unpack() { # name-version tarball
    [ -d "$cache/$1" ] || tar -C "$cache" -xf "$cache/$2"
}

sources() {
    mkdir -p "$cache"
    fetch https://ftpmirror.gnu.org/gnu/gcc/gcc-$gcc_ver/gcc-$gcc_ver.tar.xz \
        a7b39bc69cbf9e25826c5a60ab26477001f7c08d85cec04bc0e29cabed6f3cc9
    fetch https://ftpmirror.gnu.org/gnu/binutils/binutils-$binutils_ver.tar.xz \
        13f74202a3c4c51118b797a39ea4200d3f6cfbe224da6d1d95bb938480132dfd
    fetch https://ftpmirror.gnu.org/gnu/gmp/gmp-$gmp_ver.tar.xz \
        a3c2b80201b89e68616f4ad30bc66aee4927c3ce50e33929ca819d5c43538898
    fetch https://ftpmirror.gnu.org/gnu/mpfr/mpfr-$mpfr_ver.tar.xz \
        277807353a6726978996945af13e52829e3abd7a9a5b7fb2793894e18f1fcbb2
    fetch https://ftpmirror.gnu.org/gnu/mpc/mpc-$mpc_ver.tar.gz \
        ab642492f5cf882b74aa0cb730cd410a81edcdbec895183ce930e706c1c759b8
    unpack gcc-$gcc_ver gcc-$gcc_ver.tar.xz
    unpack binutils-$binutils_ver binutils-$binutils_ver.tar.xz
    unpack gmp-$gmp_ver gmp-$gmp_ver.tar.xz
    unpack mpfr-$mpfr_ver mpfr-$mpfr_ver.tar.xz
    unpack mpc-$mpc_ver mpc-$mpc_ver.tar.gz
    # GCC builds its math libraries in-tree when it finds them here.
    for lib in gmp mpfr mpc; do
        eval ver=\$${lib}_ver
        [ -e "$cache/gcc-$gcc_ver/$lib" ] || ln -s "../$lib-$ver" "$cache/gcc-$gcc_ver/$lib"
    done
}

# The options both GCC builds share: C and C++ only (C++ because cc1 is C++
# and the cross stage has to produce libstdc++), static, and none of the
# runtime libraries that need threads or a dynamic loader.
gcc_common="--target=$target --disable-multilib --disable-nls --disable-shared
    --disable-lto --disable-plugin --disable-libsanitizer --disable-libssp
    --disable-libgomp --disable-libquadmath --disable-libitm --disable-libvtv
    --disable-libatomic --disable-libstdcxx-pch --disable-default-pie
    --disable-default-ssp --enable-tls --with-native-system-header-dir=/include"

cross() {
    [ -f "$xgcc/.done" ] && return 0
    # The cross compiler's own sysroot: musl's headers and libraries, except
    # that crt1.o also defines a stub __lx_syscall. musl's libc.a calls it for
    # every syscall, and without a definition every configure link test would
    # fail. Nothing runs these executables, and no NodeOS program links this
    # crt1.o: lx-cc links with -nostartfiles and the real liblx.
    xsys=$xgcc/sysroot
    rm -rf "$xsys"
    mkdir -p "$xsys"
    cp -R "$sysroot/include" "$sysroot/lib" "$xsys/"
    printf 'long __lx_syscall(long n){(void)n;return -38;}\n' > "$xgcc/stub.c"
    gcc -O2 -fno-pie -c "$xgcc/stub.c" -o "$xgcc/stub.o"
    ld -r "$sysroot/lib/crt1.o" "$xgcc/stub.o" -o "$xsys/lib/crt1.o"

    mkdir -p "$xgcc/binutils-build"
    (cd "$xgcc/binutils-build" &&
        "$cache/binutils-$binutils_ver/configure" --prefix="$xgcc" --target=$target \
            --with-sysroot="$xsys" --disable-nls --disable-werror --disable-multilib \
            --disable-gprofng --disable-gdb --disable-sim > configure.log &&
        make -j"$jobs" MAKEINFO=true > make.log 2>&1 && make MAKEINFO=true install > install.log 2>&1)

    mkdir -p "$xgcc/gcc-build"
    (cd "$xgcc/gcc-build" &&
        PATH=$xgcc/bin:$PATH "$cache/gcc-$gcc_ver/configure" --prefix="$xgcc" \
            --with-sysroot="$xsys" --enable-languages=c,c++ $gcc_common > configure.log &&
        PATH=$xgcc/bin:$PATH make -j"$jobs" MAKEINFO=true > make.log 2>&1 &&
        PATH=$xgcc/bin:$PATH make MAKEINFO=true install > install.log 2>&1)
    touch "$xgcc/.done"
}

# Compiler drivers for programs that run on NodeOS: the cross compiler, and
# at link time the NodeOS layout (lx.ld), musl, liblx and libgcc, with
# libstdc++ for C++. The C++ counterpart of scripts/lx-cc, which configure
# scripts find under the usual x86_64-linux-musl-* names.
wrappers() {
    tools=$native/tools
    mkdir -p "$tools"
    for tool in ar as nm objcopy objdump ranlib readelf strip ld; do
        ln -sf "$xgcc/bin/$target-$tool" "$tools/$target-$tool"
    done
    for lang in gcc g++; do
        cxxlibs=
        [ "$lang" = g++ ] && cxxlibs="$xgcc/$target/lib64/libstdc++.a"
        cat > "$tools/$target-$lang" <<EOF
#!/bin/sh
# Generated by scripts/build-gcc.sh: $lang for programs that run on NodeOS.
link=1
for arg in "\$@"; do
    case \$arg in -c|-S|-E|-M|-MM) link=0 ;; esac
done
for arg in "\$@"; do
    shift
    case \$arg in
        -lm|-lpthread|-ldl|-lrt|-lc|-lstdc++|-lsupc++) ;;
        *) set -- "\$@" "\$arg" ;;
    esac
done
if [ "\$link" = 0 ]; then
    exec "$xgcc/bin/$target-$lang" -fno-pie "\$@"
fi
exec "$xgcc/bin/$target-$lang" -fno-pie -static -no-pie -nostdlib -nostartfiles \\
    -Wl,--script="$root/user/lx/lx.ld" -Wl,-z,max-page-size=0x1000 -Wl,--build-id=none -Wl,--gc-sections \\
    "\$@" \\
    -Wl,--start-group $cxxlibs "$sysroot/lib/libc.a" "$liblx" "$xgcc/lib/gcc/$target/$gcc_ver/libgcc.a" -Wl,--end-group
EOF
        chmod +x "$tools/$target-$lang"
    done
}

# Everything below runs on NodeOS, as the package /system/packages/gcc
# (docs/LAYOUT.md). GCC is configured with --prefix=/gcc and finds its parts
# relative to wherever its driver is, so the package can live anywhere; only
# collect-ld and the gcc command need to know where it is.
#
#   bin/gcc, cpp                      the driver (/system/commands/gcc.nxf starts it)
#   libexec/gcc/$target/$gcc_ver/     cc1, collect2 and collect-ld
#   $target/bin/as, ld                binutils, found by the driver
#   bin/as, ld, ar, nm, objdump, ...  the same binutils, for people
#   lib/gcc/$target/$gcc_ver/         GCC's headers, libgcc.a and specs
#   musl/include, musl/lib            musl, liblx and lx.ld: the sysroot
native() {
    [ -f "$xgcc/.done" ] || { echo "build-gcc: run the cross stage first" >&2; exit 1; }
    [ -f "$liblx" ] || { echo "build-gcc: no liblx at $liblx; run 'make lx'" >&2; exit 1; }
    wrappers
    export PATH="$native/tools:$PATH"
    dest=$native/root
    host="--build=$(gcc -dumpmachine) --host=$target --target=$target --prefix=/gcc"

    # Every program here links liblx statically. When liblx is newer than a
    # build, drop the linked programs so make links them again, without
    # recompiling anything else.
    for stamp in .binutils .gcc; do
        if [ -f "$native/$stamp" ] && [ "$liblx" -nt "$native/$stamp" ]; then
            echo "build-gcc: liblx changed; relinking ($stamp)"
            rm -f "$native/$stamp"
            relink=1
        fi
    done
    if [ "${relink:-0}" = 1 ]; then
        rm -f "$native"/binutils-build/gas/as-new "$native"/binutils-build/ld/ld-new \
            "$native"/binutils-build/binutils/ar "$native"/binutils-build/binutils/*-new \
            "$native"/binutils-build/binutils/objdump "$native"/binutils-build/binutils/objcopy \
            "$native"/binutils-build/binutils/readelf "$native"/binutils-build/binutils/size \
            "$native"/binutils-build/binutils/strings "$native"/binutils-build/binutils/ranlib \
            "$native"/binutils-build/binutils/addr2line "$native"/binutils-build/binutils/elfedit \
            "$native"/binutils-build/binutils/cxxfilt
        rm -f "$native"/gcc-build/gcc/cc1 "$native"/gcc-build/gcc/xgcc "$native"/gcc-build/gcc/cpp \
            "$native"/gcc-build/gcc/collect2 "$native"/gcc-build/gcc/gcov* "$native"/gcc-build/gcc/lto-wrapper
    fi

    if [ ! -f "$native/.binutils" ] && [ "${relink:-0}" = 1 ]; then
        (cd "$native/binutils-build" &&
            make -j"$jobs" MAKEINFO=true all-gas all-ld all-binutils > relink.log 2>&1 &&
            make MAKEINFO=true DESTDIR="$dest" install-gas install-ld install-binutils > install.log 2>&1)
        touch "$native/.binutils"
    fi
    if [ ! -f "$native/.gcc" ] && [ "${relink:-0}" = 1 ]; then
        (cd "$native/gcc-build" &&
            make -j"$jobs" MAKEINFO=true all-gcc > relink.log 2>&1 &&
            make MAKEINFO=true DESTDIR="$dest" install-gcc > install.log 2>&1)
        touch "$native/.gcc"
    fi

    if [ ! -f "$native/.binutils" ]; then
        rm -rf "$native/binutils-build"
        mkdir -p "$native/binutils-build"
        (cd "$native/binutils-build" &&
            "$cache/binutils-$binutils_ver/configure" $host --with-sysroot=/gcc/musl \
                --disable-nls --disable-werror --disable-multilib --disable-gprofng \
                --disable-gdb --disable-gdbserver --disable-sim --disable-plugins \
                --disable-shared --enable-static --disable-gold --disable-libctf \
                --without-zstd --without-debuginfod > configure.log 2>&1 &&
            make -j"$jobs" MAKEINFO=true all-gas all-ld all-binutils > make.log 2>&1 &&
            make MAKEINFO=true DESTDIR="$dest" install-gas install-ld install-binutils > install.log 2>&1)
        touch "$native/.binutils"
    fi

    if [ ! -f "$native/.gcc" ]; then
        rm -rf "$native/gcc-build"
        mkdir -p "$native/gcc-build"
        # musl's headers are found at build time in the cross sysroot, and on
        # NodeOS in /gcc/musl, which is under the prefix and so relocates.
        (cd "$native/gcc-build" &&
            "$cache/gcc-$gcc_ver/configure" $host --enable-languages=c $gcc_common \
                --with-sysroot=/gcc/musl --with-build-sysroot="$xgcc/sysroot" \
                --without-zstd > configure.log 2>&1 &&
            make -j"$jobs" MAKEINFO=true all-gcc > make.log 2>&1 &&
            make MAKEINFO=true DESTDIR="$dest" install-gcc > install.log 2>&1)
        touch "$native/.gcc"
    fi
}

# The tree that goes onto the disk: build/gcc/disk/gcc, every program in it
# stripped and packed as NXF under its usual name (the driver finds cc1 and as
# by name, and the loader does not care what a file is called).
install_tree() {
    [ -f "$native/.gcc" ] || { echo "build-gcc: run the native stage first" >&2; exit 1; }
    nxfpack=${NXFPACK:-$root/tools/target/release/nxfpack}
    nxfpack_lx=$root/build/nxfpack-lx/x86_64-unknown-linux-musl/release/nxfpack
    [ -x "$nxfpack" ] || { echo "build-gcc: no host nxfpack; run 'make tools'" >&2; exit 1; }
    # nxfpack itself, for NodeOS: collect-ld runs it after every link. It is a
    # std Rust program, so it is built for Rust's musl target and linked by
    # lx-cc against this musl and liblx (which keeps its own Rust runtime
    # private). The unwinder is libgcc's; panics abort, since lx.ld drops
    # .eh_frame and there would be nothing to unwind with.
    mkdir -p "$root/build/nxfpack-lx/unwind"
    rm -f "$root/build/nxfpack-lx/unwind/libunwind.a"
    "$xgcc/bin/$target-ar" rc "$root/build/nxfpack-lx/unwind/libunwind.a"
    (cd "$root/tools" &&
        LX_HOST_CC="$xgcc/bin/$target-gcc" \
        RUSTFLAGS="-C linker=$root/scripts/lx-cc -C link-self-contained=no -C target-feature=+crt-static -C relocation-model=static -C panic=abort -L native=$root/build/nxfpack-lx/unwind" \
        cargo build --quiet --release -p nxfpack --target x86_64-unknown-linux-musl --target-dir "$root/build/nxfpack-lx")
    out=$native/disk/gcc
    lib=$out/lib/gcc/$target/$gcc_ver
    libexec=$out/libexec/gcc/$target/$gcc_ver
    rm -rf "$native/disk"
    mkdir -p "$out/bin" "$out/$target/bin" "$lib" "$libexec" "$out/musl/lib"

    # GCC's own headers and the driver's support files from the native
    # install; libgcc from the cross build (same target, same version: the
    # Canadian cross builds only the compiler).
    cp -R "$dest/gcc/lib/gcc/$target/$gcc_ver/include" "$lib/"
    cp "$xgcc/lib/gcc/$target/$gcc_ver/libgcc.a" "$lib/"
    cp -R "$sysroot/include" "$out/musl/"
    cp "$sysroot/lib/libc.a" "$liblx" "$root/user/lx/lx.ld" "$out/musl/lib/"
    # musl keeps libm, libpthread and the rest inside libc.a; empty archives
    # let -lm and friends resolve, as they would on Linux.
    for empty in m pthread rt dl util crypt; do
        "$xgcc/bin/$target-ar" rc "$out/musl/lib/lib$empty.a"
    done

    # How a program is linked on NodeOS: no crt files (liblx is the entry
    # point), the NodeOS layout, then musl and liblx and libgcc.
    cat > "$lib/specs" <<'EOF'
*startfile:


*endfile:


*link:
-m elf_x86_64 -static -T %R/lib/lx.ld -z max-page-size=0x1000 --build-id=none --gc-sections

*lib:
--start-group -lc -llx --end-group

*libgcc:
-lgcc

EOF

    # pack <elf> <nxf> <name> <stack> <max-memory>
    pack() {
        "$xgcc/bin/$target-strip" -o "$native/strip.tmp" "$1"
        "$nxfpack" "$native/strip.tmp" -o "$2" --name "$3" \
            --cap PROCESS --cap LOAD --cap CHANNEL --cap MEMORY --cap CLOCK \
            --cap FILE_READ --cap FILE_WRITE --cap FILE_CREATE \
            --stack "$4" --heap 2M --max-memory "$5" > /dev/null
        rm -f "$native/strip.tmp"
    }
    pack "$dest/gcc/bin/gcc" "$out/bin/gcc" gcc 1M 256M
    pack "$dest/gcc/bin/cpp" "$out/bin/cpp" cpp 1M 256M
    pack "$dest/gcc/libexec/gcc/$target/$gcc_ver/cc1" "$libexec/cc1" cc1 16M 1024M
    pack "$dest/gcc/libexec/gcc/$target/$gcc_ver/collect2" "$libexec/collect2" collect2 1M 256M
    "$native/tools/$target-gcc" -O2 -Wall -o "$native/collect-ld" "$root/user/gcc/collect-ld.c"
    pack "$native/collect-ld" "$libexec/collect-ld" collect-ld 1M 64M
    for tool in as ld; do
        pack "$dest/gcc/bin/$tool" "$out/$target/bin/$tool" "$tool" 4M 512M
    done
    for tool in as ld ar nm objdump objcopy readelf size strings strip; do
        pack "$dest/gcc/bin/$tool" "$out/bin/$tool" "$tool" 4M 512M
    done
    pack "$nxfpack_lx" "$out/bin/nxfpack" nxfpack 1M 256M
    # /system/commands/gcc.nxf, so that `gcc` works by name at the shell.
    "$native/tools/$target-gcc" -O2 -Wall -o "$native/gcc-shim" "$root/user/gcc/gcc-shim.c"
    pack "$native/gcc-shim" "$native/disk/gcc.nxf" gcc 1M 64M
    du -sh "$out"
}

stages=${*:-cross native install}
sources
for stage in $stages; do
    case $stage in
        cross) cross ;;
        native) native ;;
        install) native; install_tree ;;
        *) echo "build-gcc: unknown stage $stage" >&2; exit 2 ;;
    esac
done
