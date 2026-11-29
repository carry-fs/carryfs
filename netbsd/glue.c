/* SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0 */

/*
 * NetBSD kernel interfaces for the Rust driver: module and VFS
 * registration, vnodes, the buffer cache, and device I/O. NetBSD has no
 * Rust bindings, so this file translates its structures into the plain
 * arguments of the carryfs_rust_* entry points; filesystem logic stays in
 * Rust.
 *
 * Every vnode maps onto itself in VOP_BMAP, as puffs and NFS vnodes do, so
 * genfs and UBC run the page cache, read(2), write(2), and mmap(2), and
 * carryfs_strategy receives logical byte ranges of the file. The mount's
 * "file system block" is the 64 KiB checksum unit, so genfs reads whole
 * units where it can.
 */

#include <sys/param.h>
#include <sys/systm.h>
#include <sys/buf.h>
#include <sys/conf.h>
#include <sys/dirent.h>
#include <sys/disk.h>
#include <sys/dkio.h>
#include <sys/fcntl.h>
#include <sys/file.h>
#include <sys/kauth.h>
#include <sys/kmem.h>
#include <sys/lockf.h>
#include <sys/malloc.h>
#include <sys/module.h>
#include <sys/mount.h>
#include <sys/namei.h>
#include <sys/proc.h>
#include <sys/rwlock.h>
#include <sys/stat.h>
#include <sys/unistd.h>
#include <sys/vnode.h>

#include <miscfs/genfs/genfs.h>
#include <miscfs/genfs/genfs_node.h>
#include <miscfs/specfs/specdev.h>

#include <uvm/uvm_extern.h>

#include "carryfs_mount.h"

MODULE(MODULE_CLASS_VFS, carryfs, NULL);

#define CARRYFS_BLOCK		4096
#define CARRYFS_BLOCK_SHIFT	12
#define CARRYFS_UNIT_SHIFT	16
#define CARRYFS_ROOT		1
#define CARRYFS_FILE		1
#define CARRYFS_DIRECTORY	2
#define CARRYFS_SYMLINK		3
/* Units VOP_BMAP lets one strategy request span: 1 MiB. */
#define CARRYFS_BMAP_RUN	15

/* A mounted volume. The Rust engine calls this its super_block. */
struct carryfs_mount {
	struct mount	*cm_mp;
	struct vnode	*cm_devvp;
	void		*cm_volume;	/* Rust Volume */
	uid_t		 cm_uid;
	gid_t		 cm_gid;
	bool		 cm_ronly;
};

/* Mirrors of the Rust #[repr(C)] structs in node.rs and volume.rs. */
struct carryfs_time {
	int64_t		seconds;
	uint32_t	nanos;
};

struct carryfs_attr {
	uint64_t		parent;
	uint64_t		size;
	uint64_t		allocated;
	struct carryfs_time	created;
	struct carryfs_time	modified;
	struct carryfs_time	changed;
	uint32_t		links;
	uint16_t		mode;
	uint8_t			kind;
	uint8_t			hidden;
};

struct carryfs_mount_info {
	uint8_t	uuid[16];
};

struct carryfs_space {
	uint64_t	total;
	uint64_t	free;
	uint64_t	available;
};

struct carryfs_run {
	uint64_t	block;
	uint32_t	count;
	uint8_t		*data;
};

struct carryfs_node {
	struct genfs_node	cn_gnode;	/* first: genfs's */
	struct vnode		*cn_vnode;
	uint64_t		cn_object;	/* the vcache key */
	struct carryfs_attr	cn_attr;
	void			*cn_cursor;	/* Rust dir::Cursor */
	struct lockf		*cn_lockf;
};

#define VFSTOCARRYFS(mp)	((struct carryfs_mount *)(mp)->mnt_data)
#define VTOCN(vp)		((struct carryfs_node *)(vp)->v_data)
#define VTOCM(vp)		VFSTOCARRYFS((vp)->v_mount)

typedef bool (*carryfs_emit_t)(void *, const uint8_t *, size_t, uint64_t,
    uint8_t);

/* Rust entry points. */
int	carryfs_rust_init(void);
void	carryfs_rust_fini(void);
int	carryfs_rust_mount(struct carryfs_mount *, uint64_t, uint32_t, bool,
	    struct carryfs_mount_info *);
int	carryfs_rust_unmount(struct carryfs_mount *);
int	carryfs_rust_sync(struct carryfs_mount *);
void	carryfs_rust_statvfs(struct carryfs_mount *, struct carryfs_space *);
int	carryfs_rust_getattr(struct carryfs_mount *, uint64_t,
	    struct carryfs_attr *);
int	carryfs_rust_lookup(struct carryfs_mount *, uint64_t, const char *,
	    size_t, uint64_t *);
int	carryfs_rust_readlink(struct carryfs_mount *, uint64_t, char *, size_t,
	    size_t *);
int	carryfs_rust_readdir(struct carryfs_mount *, uint64_t, uint64_t *,
	    void **, carryfs_emit_t, void *, bool *);
void	carryfs_rust_free_cursor(void *);
int	carryfs_rust_read(struct carryfs_mount *, uint64_t, uint64_t, size_t,
	    void *);

/* Helpers the Rust code calls. */
void	*carryfs_alloc(size_t);
void	carryfs_free(void *, size_t);
void	carryfs_rust_panic(const char *, size_t) __dead;
void	carryfs_log(int, const char *, size_t);
void	*carryfs_lock_new(void);
void	carryfs_lock_free(void *);
void	carryfs_lock_enter(void *);
void	carryfs_lock_exit(void *);
void	carryfs_now(int64_t *, uint32_t *);
void	*carryfs_volume(struct carryfs_mount *);
void	carryfs_set_volume(struct carryfs_mount *, void *);
struct buf *carryfs_bread(struct carryfs_mount *, uint64_t);
struct buf *carryfs_bread_cached(struct carryfs_mount *, uint64_t);
void	carryfs_brelse(struct buf *);
const uint8_t *carryfs_bh_data(struct buf *);
bool	carryfs_bh_verified(struct buf *);
void	carryfs_bh_set_verified(struct buf *);
void	carryfs_readahead_blocks(struct carryfs_mount *, const uint64_t *,
	    uint32_t);
int	carryfs_write_blocks(struct carryfs_mount *, const uint64_t *,
	    const uint8_t *const *, uint32_t);
int	carryfs_flush(struct carryfs_mount *);
int	carryfs_read_runs(struct carryfs_mount *, const struct carryfs_run *,
	    uint32_t);
int	carryfs_read_device(struct carryfs_mount *, uint64_t, uint32_t,
	    uint8_t *);
int	carryfs_write_device(struct carryfs_mount *, uint64_t, uint32_t,
	    const uint8_t *);

int (**carryfs_vnodeop_p)(void *);

/*
 * Kernel services for Rust.
 */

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

void
carryfs_log(int level, const char *message, size_t length)
{
	static const char *const levels[] = { "error", "warning", "info" };

	/* Rust lines end in a newline, as Linux's pr_* lines do. */
	if (length > 0 && message[length - 1] == '\n')
		length--;
	printf("carryfs %s: %.*s\n", levels[level < 0 || level > 2 ? 2 : level],
	    (int)length, message);
}

void *
carryfs_lock_new(void)
{
	krwlock_t *lock = kmem_alloc(sizeof(*lock), KM_SLEEP);

	rw_init(lock);
	return lock;
}

void
carryfs_lock_free(void *lock)
{
	rw_destroy(lock);
	kmem_free(lock, sizeof(krwlock_t));
}

void
carryfs_lock_enter(void *lock)
{
	rw_enter(lock, RW_WRITER);
}

void
carryfs_lock_exit(void *lock)
{
	rw_exit(lock);
}

void
carryfs_now(int64_t *seconds, uint32_t *nanos)
{
	struct timespec ts;

	getnanotime(&ts);
	*seconds = ts.tv_sec;
	*nanos = (uint32_t)ts.tv_nsec;
}

void *
carryfs_volume(struct carryfs_mount *cm)
{
	return cm->cm_volume;
}

void
carryfs_set_volume(struct carryfs_mount *cm, void *volume)
{
	cm->cm_volume = volume;
}

/*
 * Metadata blocks, through the device's buffer cache.
 *
 * A buffer's b_private marks it verified: tree.rs checks a page once, when
 * it enters the cache. The cache reuses buffers without clearing
 * b_private, so every buffer that this file reads from disk clears it
 * first; only blocks read here are ever checked for the mark.
 */

static char carryfs_verified;

static daddr_t
carryfs_dblkno(uint64_t block)
{
	return (daddr_t)(block << (CARRYFS_BLOCK_SHIFT - DEV_BSHIFT));
}

/* The buffer of `block`, reading it if `async` is false; bio_doread's. */
static struct buf *
carryfs_getblk(struct carryfs_mount *cm, uint64_t block, bool async)
{
	struct buf *bp;

	bp = getblk(cm->cm_devvp, carryfs_dblkno(block), CARRYFS_BLOCK, 0, 0);
	if (bp == NULL)
		return NULL;
	if (!ISSET(bp->b_oflags, BO_DONE | BO_DELWRI)) {
		bp->b_private = NULL;
		SET(bp->b_flags, B_READ | (async ? B_ASYNC : 0));
		VOP_STRATEGY(cm->cm_devvp, bp);
		curlwp->l_ru.ru_inblock++;
		if (async)
			return NULL;
		if (biowait(bp) != 0) {
			brelse(bp, 0);
			return NULL;
		}
	} else if (async) {
		brelse(bp, 0);
		return NULL;
	}
	return bp;
}

struct buf *
carryfs_bread(struct carryfs_mount *cm, uint64_t block)
{
	return carryfs_getblk(cm, block, false);
}

struct buf *
carryfs_bread_cached(struct carryfs_mount *cm, uint64_t block)
{
	struct buf *bp;
	bool cached;

	mutex_enter(&bufcache_lock);
	bp = incore(cm->cm_devvp, carryfs_dblkno(block));
	cached = bp != NULL && ISSET(bp->b_oflags, BO_DONE);
	mutex_exit(&bufcache_lock);
	return cached ? carryfs_getblk(cm, block, false) : NULL;
}

/* NULL is ignored, as Linux's brelse() does: tree.rs relies on it. */
void
carryfs_brelse(struct buf *bp)
{
	if (bp != NULL)
		brelse(bp, 0);
}

const uint8_t *
carryfs_bh_data(struct buf *bp)
{
	return bp->b_data;
}

bool
carryfs_bh_verified(struct buf *bp)
{
	return bp->b_private == &carryfs_verified;
}

void
carryfs_bh_set_verified(struct buf *bp)
{
	bp->b_private = &carryfs_verified;
}

void
carryfs_readahead_blocks(struct carryfs_mount *cm, const uint64_t *blocks,
    uint32_t count)
{
	uint32_t i;
	bool cached;

	for (i = 0; i < count; i++) {
		mutex_enter(&bufcache_lock);
		cached = incore(cm->cm_devvp, carryfs_dblkno(blocks[i])) != NULL;
		mutex_exit(&bufcache_lock);
		if (!cached)
			(void)carryfs_getblk(cm, blocks[i], true);
	}
}

/*
 * Device transfers outside the buffer cache, as WAPBL's wapbl_doio: issued
 * together, then waited for together.
 */

static struct buf *
carryfs_start_io(struct carryfs_mount *cm, uint64_t block, size_t len,
    void *data, int flags)
{
	struct vnode *devvp = cm->cm_devvp;
	struct buf *bp;

	bp = getiobuf(devvp, true);
	bp->b_flags = flags;
	bp->b_cflags |= BC_BUSY;	/* biowait asserts it */
	bp->b_dev = devvp->v_rdev;
	bp->b_data = data;
	bp->b_bufsize = bp->b_resid = bp->b_bcount = len;
	bp->b_blkno = carryfs_dblkno(block);
	BIO_SETPRIO(bp, BPRIO_TIMECRITICAL);
	if ((flags & B_READ) == 0) {
		mutex_enter(devvp->v_interlock);
		devvp->v_numoutput++;
		mutex_exit(devvp->v_interlock);
		curlwp->l_ru.ru_oublock++;
	} else {
		curlwp->l_ru.ru_inblock++;
	}
	VOP_STRATEGY(devvp, bp);
	return bp;
}

/* Wait for `count` transfers started by carryfs_start_io; the first error. */
static int
carryfs_wait_io(struct buf **bps, size_t count)
{
	size_t i;
	int error = 0, status;

	for (i = 0; i < count; i++) {
		status = biowait(bps[i]);
		if (error == 0)
			error = status;
		putiobuf(bps[i]);
	}
	return error;
}

/* Run `count` transfers of up to MAXPHYS bytes each, all at once. */
static int
carryfs_transfer(struct carryfs_mount *cm, const struct carryfs_run *runs,
    uint32_t count, int flags)
{
	struct buf **bps;
	size_t pieces = 0, issued = 0, chunk, done;
	uint32_t i;
	int error;

	for (i = 0; i < count; i++)
		pieces += howmany((size_t)runs[i].count * CARRYFS_BLOCK,
		    MAXPHYS);
	if (pieces == 0)
		return 0;
	bps = kmem_alloc(pieces * sizeof(*bps), KM_SLEEP);
	for (i = 0; i < count; i++) {
		size_t len = (size_t)runs[i].count * CARRYFS_BLOCK;

		for (done = 0; done < len; done += chunk) {
			chunk = MIN(len - done, MAXPHYS);
			bps[issued++] = carryfs_start_io(cm,
			    runs[i].block + done / CARRYFS_BLOCK, chunk,
			    runs[i].data + done, flags);
		}
	}
	error = carryfs_wait_io(bps, issued);
	kmem_free(bps, pieces * sizeof(*bps));
	return error;
}

int
carryfs_read_runs(struct carryfs_mount *cm, const struct carryfs_run *runs,
    uint32_t count)
{
	return carryfs_transfer(cm, runs, count, B_READ);
}

int
carryfs_read_device(struct carryfs_mount *cm, uint64_t block, uint32_t count,
    uint8_t *data)
{
	struct carryfs_run run = { block, count, data };

	return carryfs_transfer(cm, &run, 1, B_READ);
}

int
carryfs_write_device(struct carryfs_mount *cm, uint64_t block, uint32_t count,
    const uint8_t *data)
{
	struct carryfs_run run = { block, count, __UNCONST(data) };

	return carryfs_transfer(cm, &run, 1, B_WRITE);
}

/*
 * Write metadata pages: contiguous blocks in one transfer each, then the
 * cached copies of those blocks, so later reads see the new pages, which
 * publish() verified as a reader would.
 */
int
carryfs_write_blocks(struct carryfs_mount *cm, const uint64_t *blocks,
    const uint8_t *const *pages, uint32_t count)
{
	struct carryfs_run *runs;
	uint8_t *staging;
	uint32_t i, nruns = 0;
	struct buf *bp;
	int error;

	if (count == 0)
		return 0;
	staging = kmem_alloc((size_t)count * CARRYFS_BLOCK, KM_SLEEP);
	runs = kmem_alloc(count * sizeof(*runs), KM_SLEEP);
	for (i = 0; i < count; i++) {
		uint8_t *at = staging + (size_t)i * CARRYFS_BLOCK;

		memcpy(at, pages[i], CARRYFS_BLOCK);
		if (nruns > 0 && runs[nruns - 1].block + runs[nruns - 1].count ==
		    blocks[i] && runs[nruns - 1].data +
		    (size_t)runs[nruns - 1].count * CARRYFS_BLOCK == at) {
			runs[nruns - 1].count++;
		} else {
			runs[nruns].block = blocks[i];
			runs[nruns].count = 1;
			runs[nruns].data = at;
			nruns++;
		}
	}
	error = carryfs_transfer(cm, runs, nruns, B_WRITE);
	for (i = 0; error == 0 && i < count; i++) {
		mutex_enter(&bufcache_lock);
		bp = incore(cm->cm_devvp, carryfs_dblkno(blocks[i]));
		mutex_exit(&bufcache_lock);
		if (bp == NULL)
			continue;
		bp = getblk(cm->cm_devvp, carryfs_dblkno(blocks[i]),
		    CARRYFS_BLOCK, 0, 0);
		if (bp == NULL)
			continue;
		memcpy(bp->b_data, pages[i], CARRYFS_BLOCK);
		mutex_enter(bp->b_objlock);
		SET(bp->b_oflags, BO_DONE);
		mutex_exit(bp->b_objlock);
		bp->b_private = &carryfs_verified;
		brelse(bp, 0);
	}
	kmem_free(runs, count * sizeof(*runs));
	kmem_free(staging, (size_t)count * CARRYFS_BLOCK);
	return error;
}

int
carryfs_flush(struct carryfs_mount *cm)
{
	int force = 1;

	return VOP_IOCTL(cm->cm_devvp, DIOCCACHESYNC, &force, FWRITE, FSCRED);
}

/*
 * VFS operations.
 */

static int
carryfs_mountfs(struct vnode *devvp, struct mount *mp, struct lwp *l,
    struct carryfs_args *args)
{
	struct carryfs_mount *cm;
	struct carryfs_mount_info info;
	uint64_t psize;
	unsigned secsize;
	bool ronly = (mp->mnt_flag & MNT_RDONLY) != 0;
	int error;

	vn_lock(devvp, LK_EXCLUSIVE | LK_RETRY);
	error = vinvalbuf(devvp, V_SAVE, l->l_cred, l, 0, 0);
	VOP_UNLOCK(devvp);
	if (error != 0)
		return error;
	error = getdisksize(devvp, &psize, &secsize);
	if (error != 0)
		return error;

	cm = kmem_zalloc(sizeof(*cm), KM_SLEEP);
	cm->cm_mp = mp;
	cm->cm_devvp = devvp;
	cm->cm_uid = args->uid;
	cm->cm_gid = args->gid;
	cm->cm_ronly = ronly;
	mp->mnt_data = cm;

	error = carryfs_rust_mount(cm, psize * secsize, secsize, !ronly, &info);
	if (error != 0) {
		mp->mnt_data = NULL;
		kmem_free(cm, sizeof(*cm));
		return error;
	}

	mp->mnt_stat.f_fsidx.__fsid_val[0] = (long)devvp->v_rdev;
	mp->mnt_stat.f_fsidx.__fsid_val[1] = makefstype(MOUNT_CARRYFS);
	mp->mnt_stat.f_fsid = mp->mnt_stat.f_fsidx.__fsid_val[0];
	mp->mnt_stat.f_namemax = 255;
	mp->mnt_flag |= MNT_LOCAL;
	mp->mnt_iflag |= IMNT_MPSAFE | IMNT_SHRLOOKUP;
	mp->mnt_dev_bshift = DEV_BSHIFT;
	mp->mnt_fs_bshift = CARRYFS_UNIT_SHIFT;
	spec_node_setmountedfs(devvp, mp);
	return 0;
}

static int
carryfs_mount(struct mount *mp, const char *path, void *data, size_t *data_len)
{
	struct lwp *l = curlwp;
	struct carryfs_args *args = data;
	struct carryfs_mount *cm;
	struct vnode *devvp;
	accmode_t accmode;
	int error, xflags;

	if (args == NULL || *data_len < sizeof(*args))
		return EINVAL;
	if (mp->mnt_flag & MNT_GETARGS) {
		cm = VFSTOCARRYFS(mp);
		if (cm == NULL)
			return EIO;
		args->fspec = NULL;
		args->version = CARRYFS_ARGS_VERSION;
		args->uid = cm->cm_uid;
		args->gid = cm->cm_gid;
		*data_len = sizeof(*args);
		return 0;
	}
	if (args->version != CARRYFS_ARGS_VERSION)
		return EINVAL;
	if (mp->mnt_flag & MNT_UPDATE) {
		/* Remounting, even read-only to writable, is not supported. */
		return EOPNOTSUPP;
	}

	error = namei_simple_user(args->fspec, NSM_FOLLOW_NOEMULROOT, &devvp);
	if (error != 0)
		return error;
	if (devvp->v_type != VBLK) {
		vrele(devvp);
		return ENOTBLK;
	}
	if (bdevsw_lookup(devvp->v_rdev) == NULL) {
		vrele(devvp);
		return ENXIO;
	}
	accmode = VREAD;
	if ((mp->mnt_flag & MNT_RDONLY) == 0)
		accmode |= VWRITE;
	vn_lock(devvp, LK_EXCLUSIVE | LK_RETRY);
	error = kauth_authorize_system(l->l_cred, KAUTH_SYSTEM_MOUNT,
	    KAUTH_REQ_SYSTEM_MOUNT_DEVICE, mp, devvp, KAUTH_ARG(accmode));
	VOP_UNLOCK(devvp);
	if (error != 0) {
		vrele(devvp);
		return error;
	}
	xflags = (mp->mnt_flag & MNT_RDONLY) ? FREAD : FREAD | FWRITE;
	vn_lock(devvp, LK_EXCLUSIVE | LK_RETRY);
	error = VOP_OPEN(devvp, xflags, FSCRED);
	VOP_UNLOCK(devvp);
	if (error != 0) {
		vrele(devvp);
		return error;
	}
	error = carryfs_mountfs(devvp, mp, l, args);
	if (error != 0) {
		vn_lock(devvp, LK_EXCLUSIVE | LK_RETRY);
		(void)VOP_CLOSE(devvp, xflags, NOCRED);
		VOP_UNLOCK(devvp);
		vrele(devvp);
		return error;
	}
	return set_statvfs_info(path, UIO_USERSPACE, args->fspec, UIO_USERSPACE,
	    mp->mnt_op->vfs_name, mp, l);
}

static int
carryfs_start(struct mount *mp, int flags)
{
	return 0;
}

static int
carryfs_unmount(struct mount *mp, int mntflags)
{
	struct carryfs_mount *cm = VFSTOCARRYFS(mp);
	struct vnode *devvp = cm->cm_devvp;
	int error, flags = 0;

	if (mntflags & MNT_FORCE)
		flags |= FORCECLOSE;
	error = vflush(mp, NULLVP, flags);
	if (error != 0)
		return error;
	error = carryfs_rust_unmount(cm);
	if (error != 0 && (mntflags & MNT_FORCE) == 0)
		printf("carryfs: unmount could not publish changes: %d\n",
		    error);
	if (devvp->v_type != VBAD)
		spec_node_setmountedfs(devvp, NULL);
	vn_lock(devvp, LK_EXCLUSIVE | LK_RETRY);
	(void)VOP_CLOSE(devvp, cm->cm_ronly ? FREAD : FREAD | FWRITE, NOCRED);
	vput(devvp);
	kmem_free(cm, sizeof(*cm));
	mp->mnt_data = NULL;
	mp->mnt_flag &= ~MNT_LOCAL;
	return 0;
}

static int
carryfs_root(struct mount *mp, int lktype, struct vnode **vpp)
{
	return VFS_VGET(mp, CARRYFS_ROOT, lktype, vpp);
}

static int
carryfs_vget(struct mount *mp, ino_t ino, int lktype, struct vnode **vpp)
{
	uint64_t object = ino;
	int error;

	error = vcache_get(mp, &object, sizeof(object), vpp);
	if (error != 0)
		return error;
	error = vn_lock(*vpp, lktype);
	if (error != 0) {
		vrele(*vpp);
		*vpp = NULL;
	}
	return error;
}

static int
carryfs_statvfs(struct mount *mp, struct statvfs *sbp)
{
	struct carryfs_space space;

	carryfs_rust_statvfs(VFSTOCARRYFS(mp), &space);
	sbp->f_bsize = CARRYFS_BLOCK;
	sbp->f_frsize = CARRYFS_BLOCK;
	sbp->f_iosize = 1 << CARRYFS_UNIT_SHIFT;
	sbp->f_blocks = space.total;
	sbp->f_bfree = space.free;
	sbp->f_bavail = space.available;
	sbp->f_bresvd = space.free - space.available;
	sbp->f_files = 0;
	sbp->f_ffree = 0;
	sbp->f_favail = 0;
	sbp->f_fresvd = 0;
	copy_statvfs_info(sbp, mp);
	return 0;
}

static int
carryfs_sync(struct mount *mp, int waitfor, kauth_cred_t cred)
{
	if (VFSTOCARRYFS(mp)->cm_ronly)
		return 0;
	return carryfs_rust_sync(VFSTOCARRYFS(mp));
}

static enum vtype
carryfs_vtype(uint8_t kind)
{
	switch (kind) {
	case CARRYFS_DIRECTORY:
		return VDIR;
	case CARRYFS_SYMLINK:
		return VLNK;
	default:
		return VREG;
	}
}

static mode_t
carryfs_vmode(const struct carryfs_attr *attr)
{
	switch (attr->kind) {
	case CARRYFS_DIRECTORY:
		return S_IFDIR | attr->mode;
	case CARRYFS_SYMLINK:
		return S_IFLNK | attr->mode;
	default:
		return S_IFREG | attr->mode;
	}
}

static const struct genfs_ops carryfs_genfsops;

static int
carryfs_loadvnode(struct mount *mp, struct vnode *vp, const void *key,
    size_t key_len, const void **new_key)
{
	struct carryfs_mount *cm = VFSTOCARRYFS(mp);
	struct carryfs_node *node;
	uint64_t object;
	int error;

	KASSERT(key_len == sizeof(object));
	memcpy(&object, key, sizeof(object));

	node = kmem_zalloc(sizeof(*node), KM_SLEEP);
	error = carryfs_rust_getattr(cm, object, &node->cn_attr);
	if (error != 0) {
		kmem_free(node, sizeof(*node));
		return error;
	}
	node->cn_vnode = vp;
	node->cn_object = object;

	vp->v_tag = VT_NON;
	vp->v_op = carryfs_vnodeop_p;
	vp->v_type = carryfs_vtype(node->cn_attr.kind);
	vp->v_data = node;
	if (object == CARRYFS_ROOT)
		vp->v_vflag |= VV_ROOT;
	genfs_node_init(vp, &carryfs_genfsops);
	uvm_vnp_setsize(vp, node->cn_attr.size);
	cache_enter_id(vp, carryfs_vmode(&node->cn_attr) & ALLPERMS, cm->cm_uid,
	    cm->cm_gid, true);
	*new_key = &node->cn_object;
	return 0;
}

static int
carryfs_fhtovp(struct mount *mp, struct fid *fhp, int lktype,
    struct vnode **vpp)
{
	return EOPNOTSUPP;
}

static int
carryfs_vptofh(struct vnode *vp, struct fid *fhp, size_t *fh_size)
{
	return EOPNOTSUPP;
}

static void
carryfs_init(void)
{
}

static void
carryfs_done(void)
{
}

/*
 * Vnode operations.
 */

static int
carryfs_lookup(void *v)
{
	struct vop_lookup_v2_args /* {
		struct vnode *a_dvp;
		struct vnode **a_vpp;
		struct componentname *a_cnp;
	} */ *ap = v;
	struct vnode *dvp = ap->a_dvp, **vpp = ap->a_vpp;
	struct componentname *cnp = ap->a_cnp;
	struct carryfs_node *dnode = VTOCN(dvp);
	const bool lastcn = (cnp->cn_flags & ISLASTCN) != 0;
	uint64_t object;
	int error, iswhiteout;

	*vpp = NULL;
	if (dvp->v_type != VDIR)
		return ENOTDIR;
	error = VOP_ACCESS(dvp, VEXEC, cnp->cn_cred);
	if (error != 0)
		return error;
	if (lastcn && (dvp->v_mount->mnt_flag & MNT_RDONLY) != 0 &&
	    (cnp->cn_nameiop == DELETE || cnp->cn_nameiop == RENAME))
		return EROFS;
	if (cache_lookup(dvp, cnp->cn_nameptr, cnp->cn_namelen,
	    cnp->cn_nameiop, cnp->cn_flags, &iswhiteout, vpp))
		return *vpp == NULLVP ? ENOENT : 0;

	if (cnp->cn_flags & ISDOTDOT) {
		if (lastcn && cnp->cn_nameiop == RENAME)
			return EINVAL;
		object = dnode->cn_attr.parent;
	} else if (cnp->cn_namelen == 1 && cnp->cn_nameptr[0] == '.') {
		if (lastcn && cnp->cn_nameiop == RENAME)
			return EISDIR;
		vref(dvp);
		*vpp = dvp;
		return 0;
	} else {
		error = carryfs_rust_lookup(VTOCM(dvp), dnode->cn_object,
		    cnp->cn_nameptr, cnp->cn_namelen, &object);
		if (error == ENOENT) {
			if (lastcn && (cnp->cn_nameiop == CREATE ||
			    cnp->cn_nameiop == RENAME)) {
				error = VOP_ACCESS(dvp, VWRITE, cnp->cn_cred);
				return error != 0 ? error : EJUSTRETURN;
			}
			/*
			 * No negative entry: names compare by their folded
			 * keys, and the name cache by bytes, so creating
			 * "A" would not purge a negative "a".
			 */
			return ENOENT;
		}
		if (error != 0)
			return error;
		if (lastcn && (cnp->cn_nameiop == DELETE ||
		    cnp->cn_nameiop == RENAME)) {
			error = VOP_ACCESS(dvp, VWRITE, cnp->cn_cred);
			if (error != 0)
				return error;
		}
	}
	error = vcache_get(dvp->v_mount, &object, sizeof(object), vpp);
	if (error != 0)
		return error;
	if (cnp->cn_nameiop != CREATE)
		cache_enter(dvp, *vpp, cnp->cn_nameptr, cnp->cn_namelen,
		    cnp->cn_flags);
	return 0;
}

static int
carryfs_access(void *v)
{
	struct vop_access_args /* {
		struct vnode *a_vp;
		accmode_t a_accmode;
		kauth_cred_t a_cred;
	} */ *ap = v;
	struct vnode *vp = ap->a_vp;
	struct carryfs_mount *cm = VTOCM(vp);
	accmode_t accmode = ap->a_accmode;
	mode_t mode = carryfs_vmode(&VTOCN(vp)->cn_attr) & ALLPERMS;

	if ((accmode & VWRITE) != 0 &&
	    (vp->v_mount->mnt_flag & MNT_RDONLY) != 0)
		return EROFS;
	return kauth_authorize_vnode(ap->a_cred,
	    KAUTH_ACCESS_ACTION(accmode, vp->v_type, mode), vp, NULL,
	    genfs_can_access(vp, ap->a_cred, cm->cm_uid, cm->cm_gid, mode,
	    NULL, accmode));
}

static void
carryfs_timespec(struct timespec *ts, const struct carryfs_time *time)
{
	ts->tv_sec = time->seconds;
	ts->tv_nsec = time->nanos;
}

static int
carryfs_getattr(void *v)
{
	struct vop_getattr_args /* {
		struct vnode *a_vp;
		struct vattr *a_vap;
		kauth_cred_t a_cred;
	} */ *ap = v;
	struct vnode *vp = ap->a_vp;
	struct vattr *vap = ap->a_vap;
	struct carryfs_mount *cm = VTOCM(vp);
	struct carryfs_node *node = VTOCN(vp);
	const struct carryfs_attr *attr = &node->cn_attr;

	vattr_null(vap);
	vap->va_type = vp->v_type;
	vap->va_mode = carryfs_vmode(attr) & ALLPERMS;
	vap->va_nlink = attr->links;
	vap->va_uid = cm->cm_uid;
	vap->va_gid = cm->cm_gid;
	vap->va_fsid = vp->v_mount->mnt_stat.f_fsidx.__fsid_val[0];
	vap->va_fileid = node->cn_object;
	vap->va_size = vp->v_type == VREG ? (u_quad_t)vp->v_size : attr->size;
	vap->va_blocksize = 1 << CARRYFS_UNIT_SHIFT;
	/* No access time is stored; it reads as the modification time. */
	carryfs_timespec(&vap->va_atime, &attr->modified);
	carryfs_timespec(&vap->va_mtime, &attr->modified);
	carryfs_timespec(&vap->va_ctime, &attr->changed);
	carryfs_timespec(&vap->va_birthtime, &attr->created);
	vap->va_gen = 1;
	/* NetBSD has no hidden flag to report attr->hidden with. */
	vap->va_flags = 0;
	vap->va_rdev = NODEV;
	vap->va_bytes = attr->allocated * CARRYFS_BLOCK;
	vap->va_filerev = 0;
	return 0;
}

static int
carryfs_setattr(void *v)
{
	return EROFS;
}

static int
carryfs_read(void *v)
{
	struct vop_read_args /* {
		struct vnode *a_vp;
		struct uio *a_uio;
		int a_ioflag;
		kauth_cred_t a_cred;
	} */ *ap = v;
	struct vnode *vp = ap->a_vp;
	struct uio *uio = ap->a_uio;
	const int advice = IO_ADV_DECODE(ap->a_ioflag);
	vsize_t len;
	int error = 0;

	if (vp->v_type == VDIR)
		return EISDIR;
	if (vp->v_type != VREG)
		return EINVAL;
	if (uio->uio_offset < 0)
		return EINVAL;
	while (uio->uio_resid > 0 && uio->uio_offset < vp->v_size) {
		len = MIN((vsize_t)uio->uio_resid,
		    (vsize_t)(vp->v_size - uio->uio_offset));
		error = ubc_uiomove(&vp->v_uobj, uio, len, advice,
		    UBC_READ | UBC_PARTIALOK | UBC_VNODE_FLAGS(vp));
		if (error != 0)
			break;
	}
	return error;
}

static int
carryfs_write(void *v)
{
	return EROFS;
}

static int
carryfs_fsync(void *v)
{
	return 0;
}

struct carryfs_dirctx {
	struct uio	*uio;
	off_t		*cookies;	/* NFS's, or NULL */
	int		ncookies;
	int		maxcookies;
	uint64_t	pos;
	int		error;
};

static uint8_t
carryfs_dtype(uint8_t kind)
{
	switch (kind) {
	case CARRYFS_DIRECTORY:
		return DT_DIR;
	case CARRYFS_SYMLINK:
		return DT_LNK;
	default:
		return DT_REG;
	}
}

/* Copy one entry to the caller; false when its buffer is full. */
static bool
carryfs_emit(void *context, const uint8_t *name, size_t len, uint64_t target,
    uint8_t kind)
{
	struct carryfs_dirctx *ctx = context;
	struct dirent d;
	off_t offset;

	if (len > MAXNAMLEN || ctx->error != 0)
		return false;
	d.d_fileno = target;
	d.d_type = carryfs_dtype(kind);
	d.d_namlen = len;
	memcpy(d.d_name, name, len);
	d.d_name[len] = '\0';
	d.d_reclen = _DIRENT_SIZE(&d);
	if (d.d_reclen > ctx->uio->uio_resid ||
	    (ctx->cookies != NULL && ctx->ncookies == ctx->maxcookies))
		return false;
	/* uiomove advances the offset by bytes; positions count entries. */
	offset = ctx->uio->uio_offset;
	ctx->error = uiomove(&d, d.d_reclen, ctx->uio);
	ctx->uio->uio_offset = offset;
	if (ctx->error != 0)
		return false;
	ctx->pos++;
	if (ctx->cookies != NULL)
		ctx->cookies[ctx->ncookies++] = ctx->pos;
	return true;
}

static int
carryfs_readdir(void *v)
{
	struct vop_readdir_args /* {
		struct vnode *a_vp;
		struct uio *a_uio;
		kauth_cred_t a_cred;
		int *a_eofflag;
		off_t **a_cookies;
		int *a_ncookies;
	} */ *ap = v;
	struct vnode *vp = ap->a_vp;
	struct uio *uio = ap->a_uio;
	struct carryfs_node *node = VTOCN(vp);
	struct carryfs_dirctx ctx;
	bool eof = false;
	int error = 0;

	if (vp->v_type != VDIR)
		return ENOTDIR;
	if (uio->uio_offset < 0)
		return EINVAL;
	memset(&ctx, 0, sizeof(ctx));
	ctx.uio = uio;
	ctx.pos = uio->uio_offset;
	if (ap->a_ncookies != NULL) {
		ctx.maxcookies = uio->uio_resid / _DIRENT_MINSIZE((struct dirent *)0) + 1;
		ctx.cookies = malloc(ctx.maxcookies * sizeof(off_t), M_TEMP,
		    M_WAITOK);
	}
	if (ctx.pos == 0 &&
	    carryfs_emit(&ctx, (const uint8_t *)".", 1, node->cn_object,
	    CARRYFS_DIRECTORY) == false)
		goto out;
	if (ctx.pos == 1 &&
	    carryfs_emit(&ctx, (const uint8_t *)"..", 2, node->cn_attr.parent,
	    CARRYFS_DIRECTORY) == false)
		goto out;
	error = carryfs_rust_readdir(VTOCM(vp), node->cn_object, &ctx.pos,
	    &node->cn_cursor, carryfs_emit, &ctx, &eof);
out:
	if (error == 0)
		error = ctx.error;
	uio->uio_offset = ctx.pos;
	if (ap->a_eofflag != NULL)
		*ap->a_eofflag = error == 0 && eof;
	if (ctx.cookies != NULL) {
		if (error != 0) {
			free(ctx.cookies, M_TEMP);
		} else {
			*ap->a_cookies = ctx.cookies;
			*ap->a_ncookies = ctx.ncookies;
		}
	}
	return error;
}

static int
carryfs_readlink(void *v)
{
	struct vop_readlink_args /* {
		struct vnode *a_vp;
		struct uio *a_uio;
		kauth_cred_t a_cred;
	} */ *ap = v;
	struct vnode *vp = ap->a_vp;
	char *target;
	size_t len;
	int error;

	if (vp->v_type != VLNK)
		return EINVAL;
	target = kmem_alloc(MAXPATHLEN, KM_SLEEP);
	error = carryfs_rust_readlink(VTOCM(vp), VTOCN(vp)->cn_object, target,
	    MAXPATHLEN, &len);
	if (error == 0)
		error = uiomove(target, len, ap->a_uio);
	kmem_free(target, MAXPATHLEN);
	return error;
}

static int
carryfs_inactive(void *v)
{
	struct vop_inactive_v2_args /* {
		struct vnode *a_vp;
		bool *a_recycle;
	} */ *ap = v;

	*ap->a_recycle = false;
	return 0;
}

static int
carryfs_reclaim(void *v)
{
	struct vop_reclaim_v2_args /* {
		struct vnode *a_vp;
	} */ *ap = v;
	struct vnode *vp = ap->a_vp;
	struct carryfs_node *node = VTOCN(vp);

	VOP_UNLOCK(vp);
	carryfs_rust_free_cursor(node->cn_cursor);
	genfs_node_destroy(vp);
	vp->v_data = NULL;
	kmem_free(node, sizeof(*node));
	return 0;
}

static int
carryfs_bmap(void *v)
{
	struct vop_bmap_args /* {
		struct vnode *a_vp;
		daddr_t a_bn;
		struct vnode **a_vpp;
		daddr_t *a_bnp;
		int *a_runp;
	} */ *ap = v;

	/* Each file maps onto itself: strategy gets logical offsets. */
	if (ap->a_vpp != NULL)
		*ap->a_vpp = ap->a_vp;
	if (ap->a_bnp != NULL)
		*ap->a_bnp = ap->a_bn << (CARRYFS_UNIT_SHIFT - DEV_BSHIFT);
	if (ap->a_runp != NULL)
		*ap->a_runp = CARRYFS_BMAP_RUN;
	return 0;
}

static int
carryfs_strategy(void *v)
{
	struct vop_strategy_args /* {
		struct vnode *a_vp;
		struct buf *a_bp;
	} */ *ap = v;
	struct vnode *vp = ap->a_vp;
	struct buf *bp = ap->a_bp;
	int error;

	if (BUF_ISREAD(bp))
		error = carryfs_rust_read(VTOCM(vp), VTOCN(vp)->cn_object,
		    (uint64_t)bp->b_blkno << DEV_BSHIFT, bp->b_bcount,
		    bp->b_data);
	else
		error = EROFS;
	bp->b_error = error;
	bp->b_resid = error != 0 ? bp->b_bcount : 0;
	biodone(bp);
	return error;
}

static int
carryfs_print(void *v)
{
	struct vop_print_args /* {
		struct vnode *a_vp;
	} */ *ap = v;

	printf("tag VT_CARRYFS, object %" PRIu64 "\n",
	    VTOCN(ap->a_vp)->cn_object);
	return 0;
}

static int
carryfs_pathconf(void *v)
{
	struct vop_pathconf_args /* {
		struct vnode *a_vp;
		int a_name;
		register_t *a_retval;
	} */ *ap = v;

	switch (ap->a_name) {
	case _PC_LINK_MAX:
		*ap->a_retval = 65535;
		return 0;
	case _PC_NAME_MAX:
		*ap->a_retval = 255;
		return 0;
	case _PC_SYMLINK_MAX:
		*ap->a_retval = 1023;
		return 0;
	case _PC_FILESIZEBITS:
		*ap->a_retval = 64;
		return 0;
	default:
		return genfs_pathconf(ap);
	}
}

static int
carryfs_advlock(void *v)
{
	struct vop_advlock_args /* {
		struct vnode *a_vp;
		void *a_id;
		int a_op;
		struct flock *a_fl;
		int a_flags;
	} */ *ap = v;
	struct vnode *vp = ap->a_vp;

	return lf_advlock(ap, &VTOCN(vp)->cn_lockf, vp->v_size);
}

static int
carryfs_gop_alloc(struct vnode *vp, off_t off, off_t len, int flags,
    kauth_cred_t cred)
{
	/* Storage is allocated when strategy writes the data. */
	return 0;
}

static const struct genfs_ops carryfs_genfsops = {
	.gop_size = genfs_size,
	.gop_alloc = carryfs_gop_alloc,
	.gop_write = genfs_gop_write,
	.gop_putrange = genfs_gop_putrange,
};

static const struct vnodeopv_entry_desc carryfs_vnodeop_entries[] = {
	{ &vop_default_desc, vn_default_error },
	{ &vop_parsepath_desc, genfs_parsepath },
	{ &vop_lookup_desc, carryfs_lookup },
	{ &vop_create_desc, genfs_eopnotsupp },
	{ &vop_mknod_desc, genfs_eopnotsupp },
	{ &vop_open_desc, genfs_nullop },
	{ &vop_close_desc, genfs_nullop },
	{ &vop_access_desc, carryfs_access },
	{ &vop_accessx_desc, genfs_accessx },
	{ &vop_getattr_desc, carryfs_getattr },
	{ &vop_setattr_desc, carryfs_setattr },
	{ &vop_read_desc, carryfs_read },
	{ &vop_write_desc, carryfs_write },
	{ &vop_fallocate_desc, genfs_eopnotsupp },
	{ &vop_fdiscard_desc, genfs_eopnotsupp },
	{ &vop_fcntl_desc, genfs_fcntl },
	{ &vop_ioctl_desc, genfs_enoioctl },
	{ &vop_poll_desc, genfs_poll },
	{ &vop_kqfilter_desc, genfs_kqfilter },
	{ &vop_revoke_desc, genfs_revoke },
	{ &vop_mmap_desc, genfs_mmap },
	{ &vop_fsync_desc, carryfs_fsync },
	{ &vop_seek_desc, genfs_seek },
	{ &vop_remove_desc, genfs_eopnotsupp },
	{ &vop_link_desc, genfs_eopnotsupp },
	{ &vop_rename_desc, genfs_eopnotsupp },
	{ &vop_mkdir_desc, genfs_eopnotsupp },
	{ &vop_rmdir_desc, genfs_eopnotsupp },
	{ &vop_symlink_desc, genfs_eopnotsupp },
	{ &vop_readdir_desc, carryfs_readdir },
	{ &vop_readlink_desc, carryfs_readlink },
	{ &vop_abortop_desc, genfs_abortop },
	{ &vop_inactive_desc, carryfs_inactive },
	{ &vop_reclaim_desc, carryfs_reclaim },
	{ &vop_lock_desc, genfs_lock },
	{ &vop_unlock_desc, genfs_unlock },
	{ &vop_bmap_desc, carryfs_bmap },
	{ &vop_strategy_desc, carryfs_strategy },
	{ &vop_print_desc, carryfs_print },
	{ &vop_islocked_desc, genfs_islocked },
	{ &vop_pathconf_desc, carryfs_pathconf },
	{ &vop_advlock_desc, carryfs_advlock },
	{ &vop_bwrite_desc, vn_bwrite },
	{ &vop_getpages_desc, genfs_getpages },
	{ &vop_putpages_desc, genfs_putpages },
	{ NULL, NULL }
};

static const struct vnodeopv_desc carryfs_vnodeop_opv_desc = {
	&carryfs_vnodeop_p, carryfs_vnodeop_entries
};

static const struct vnodeopv_desc * const carryfs_vnodeopv_descs[] = {
	&carryfs_vnodeop_opv_desc,
	NULL,
};

static struct vfsops carryfs_vfsops = {
	.vfs_name = MOUNT_CARRYFS,
	.vfs_min_mount_data = sizeof(struct carryfs_args),
	.vfs_mount = carryfs_mount,
	.vfs_start = carryfs_start,
	.vfs_unmount = carryfs_unmount,
	.vfs_root = carryfs_root,
	.vfs_quotactl = (void *)eopnotsupp,
	.vfs_statvfs = carryfs_statvfs,
	.vfs_sync = carryfs_sync,
	.vfs_vget = carryfs_vget,
	.vfs_loadvnode = carryfs_loadvnode,
	.vfs_fhtovp = carryfs_fhtovp,
	.vfs_vptofh = carryfs_vptofh,
	.vfs_init = carryfs_init,
	.vfs_done = carryfs_done,
	.vfs_snapshot = (void *)eopnotsupp,
	.vfs_extattrctl = vfs_stdextattrctl,
	.vfs_suspendctl = genfs_suspendctl,
	.vfs_renamelock_enter = genfs_renamelock_enter,
	.vfs_renamelock_exit = genfs_renamelock_exit,
	.vfs_fsync = (void *)eopnotsupp,
	.vfs_opv_descs = carryfs_vnodeopv_descs
};

static int
carryfs_modcmd(modcmd_t cmd, void *arg)
{
	int error;

	switch (cmd) {
	case MODULE_CMD_INIT:
		error = carryfs_rust_init();
		if (error != 0)
			return error;
		error = vfs_attach(&carryfs_vfsops);
		if (error != 0)
			carryfs_rust_fini();
		return error;
	case MODULE_CMD_FINI:
		error = vfs_detach(&carryfs_vfsops);
		if (error != 0)
			return error;
		carryfs_rust_fini();
		return 0;
	default:
		return ENOTTY;
	}
}
