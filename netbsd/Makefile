# BSD make: builds carryfs.kmod from glue.c and the Rust driver.
# makefile-standard: except help — a bsd.kmodule.mk kernel module build, run through scripts/netbsd-kmod.sh.
S?=		/usr/src/sys
KMOD=		carryfs
SRCS=		glue.c
OBJS+=		carryfs-rust.o
CLEANFILES+=	carryfs-rust.o libcarryfs.a
CLEANDIRFILES+=	target
WARNS=		5
# ctfmerge rejects the Rust object, which carries DWARF but no CTF.
MKCTF=		no

CARGO?=		cargo
RUST_TARGET=	x86_64-unknown-none
# Kernel code: the kernel code model, no SIMD, and no GOT, which kobj(9)
# cannot resolve: static relocations, and calls through PLT32 relocations
# rather than x86_64-unknown-none's GOT loads. core and alloc are rebuilt
# with these flags (-Z build-std): their prebuilt copies load through the
# GOT. Like the Linux kernel's Rust build, RUSTC_BOOTSTRAP allows the
# unstable flags on a stable compiler. Without the compiler-builtins `mem`
# feature, memcpy and friends resolve to the kernel's.
# x86_64-unknown-none is soft-float with no red zone.
RUST_FLAGS=	-C relocation-model=static -C code-model=kernel -Z plt=yes \
		--cfg MODULE
# Frame pointers, as the kernel's C has, so ddb(4) traces through Rust.
RUST_FLAGS+=	-C force-frame-pointers=yes

# Cargo decides whether the library is current.
.PHONY: libcarryfs.a
libcarryfs.a:
	cd ${.CURDIR} && RUSTC_BOOTSTRAP=1 RUSTFLAGS="${RUST_FLAGS}" \
	    ${CARGO} build --release --locked --target ${RUST_TARGET} \
	    -Z build-std=core,alloc --target-dir ${.OBJDIR}/target
	cp ${.OBJDIR}/target/${RUST_TARGET}/release/libcarryfs.a ${.TARGET}

# Only the archive members glue.c's entry points need.
RUST_ENTRY=	carryfs_rust_init

carryfs-rust.o: libcarryfs.a
	${LD} -r ${RUST_ENTRY:S/^/-u /} -o ${.TARGET} libcarryfs.a
	@if readelf -rW ${.TARGET} | grep -q GOT; then \
	    echo '${.TARGET}: GOT relocations, which kobj(9) cannot load' >&2; \
	    rm -f ${.TARGET}; exit 1; fi

.include <bsd.kmodule.mk>
