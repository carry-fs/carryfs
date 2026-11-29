/* SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0 */

/*
 * NetBSD kernel interfaces for the Rust driver: module registration,
 * memory, and panics. Filesystem logic stays in Rust.
 */

#include <sys/param.h>
#include <sys/kmem.h>
#include <sys/module.h>
#include <sys/systm.h>

int carryfs_rust_init(void);

void *carryfs_alloc(size_t);
void carryfs_free(void *, size_t);
void carryfs_rust_panic(const char *, size_t) __dead;

void *
carryfs_alloc(size_t size)
{
	return kmem_alloc(size, KM_SLEEP);
}

void
carryfs_free(void *ptr, size_t size)
{
	kmem_free(ptr, size);
}

void
carryfs_rust_panic(const char *message, size_t length)
{
	panic("carryfs: %.*s", (int)length, message);
}

MODULE(MODULE_CLASS_VFS, carryfs, NULL);

static int
carryfs_modcmd(modcmd_t cmd, void *arg)
{
	switch (cmd) {
	case MODULE_CMD_INIT:
		return carryfs_rust_init();
	case MODULE_CMD_FINI:
		return 0;
	default:
		return ENOTTY;
	}
}
