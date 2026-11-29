/* SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0 */

/*
 * mount_carryfs_native: mount a CarryFS volume with the native kernel
 * module (carryfs.kmod) instead of the PUFFS adapter.
 *
 *	mount_carryfs_native [-r] [-u uid] [-g gid] special node
 *
 * Every object belongs to uid and gid, the mounting user's by default.
 */

#include <sys/param.h>
#include <sys/mount.h>

#include <err.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "carryfs_mount.h"

static unsigned long
number(const char *text, const char *what)
{
	char *end;
	unsigned long value;

	errno = 0;
	value = strtoul(text, &end, 10);
	if (errno != 0 || *text == '\0' || *end != '\0')
		errx(1, "invalid %s: %s", what, text);
	return value;
}

static void
usage(void)
{
	fprintf(stderr, "usage: %s [-r] [-u uid] [-g gid] special node\n",
	    getprogname());
	exit(1);
}

int
main(int argc, char **argv)
{
	struct carryfs_args args;
	char special[MAXPATHLEN], node[MAXPATHLEN];
	int ch, flags = 0;

	memset(&args, 0, sizeof(args));
	args.version = CARRYFS_ARGS_VERSION;
	args.uid = getuid();
	args.gid = getgid();
	while ((ch = getopt(argc, argv, "rg:u:")) != -1) {
		switch (ch) {
		case 'r':
			flags |= MNT_RDONLY;
			break;
		case 'u':
			args.uid = (uid_t)number(optarg, "uid");
			break;
		case 'g':
			args.gid = (gid_t)number(optarg, "gid");
			break;
		default:
			usage();
		}
	}
	argc -= optind;
	argv += optind;
	if (argc != 2)
		usage();
	if (realpath(argv[0], special) == NULL)
		err(1, "%s", argv[0]);
	if (realpath(argv[1], node) == NULL)
		err(1, "%s", argv[1]);
	args.fspec = special;
	if (mount(MOUNT_CARRYFS, node, flags, &args, sizeof(args)) == -1)
		err(1, "%s on %s", special, node);
	return 0;
}
