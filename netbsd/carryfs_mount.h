/* SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0 */

/* mount(2) arguments of the native CarryFS file system. */

#ifndef CARRYFS_MOUNT_H
#define CARRYFS_MOUNT_H

#include <sys/types.h>

#define MOUNT_CARRYFS		"carryfs"
#define CARRYFS_ARGS_VERSION	1

struct carryfs_args {
	char	*fspec;		/* block device of the volume */
	int	version;	/* CARRYFS_ARGS_VERSION */
	uid_t	uid;		/* owner of every object */
	gid_t	gid;		/* group of every object */
};

#endif /* CARRYFS_MOUNT_H */
