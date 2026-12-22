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
#include <sys/cpu.h>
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
#include <sys/pool.h>
#include <sys/atomic.h>
#include <sys/workqueue.h>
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
#include <uvm/uvm_readahead.h>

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
	/* Data reads in flight without the volume lock; commits wait. */
	kmutex_t	 cm_io_lock;
	kcondvar_t	 cm_io_cv;
	unsigned	 cm_reading;
	/* Recently used metadata pages (carryfs_bread). */
	kmutex_t	 cm_pages_lock;
	struct carryfs_bh *cm_pages;
	bool		 cm_mounting;	/* in carryfs_rust_mount */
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
	uint64_t		cn_version;	/* changes to a directory's entries */
	/* The cursor's: listings take the vnode lock shared. */
	krwlock_t		cn_cursor_lock;
	struct lockf		*cn_lockf;
	/* Sequential read-ahead hints, protected by the exclusive vnode lock. */
	off_t			cn_next_read;
	off_t			cn_ahead;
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
	    size_t, uint64_t *, bool *);
int	carryfs_rust_readlink(struct carryfs_mount *, uint64_t, char *, size_t,
	    size_t *);
int	carryfs_rust_readdir(struct carryfs_mount *, uint64_t, uint64_t, uint64_t *,
	    void **, carryfs_emit_t, void *, bool *);
void	carryfs_rust_free_cursor(void *);
int	carryfs_rust_read(struct carryfs_mount *, uint64_t, uint64_t, size_t,
	    void *, struct buf *, bool *);
int	carryfs_rust_read_done(struct carryfs_mount *, void *, int);
int	carryfs_rust_write(struct carryfs_mount *, uint64_t, uint64_t, size_t,
	    const void *, uint64_t, const struct carryfs_time *,
	    const struct carryfs_time *, uint64_t *);
int	carryfs_rust_check_space(struct carryfs_mount *, uint64_t, uint64_t,
	    uint64_t);
int	carryfs_rust_truncate(struct carryfs_mount *, uint64_t, uint64_t,
	    uint64_t *);
int	carryfs_rust_create(struct carryfs_mount *, uint64_t, const char *,
	    size_t, uint8_t, uint32_t, const char *, size_t, uint64_t *);
int	carryfs_rust_link(struct carryfs_mount *, uint64_t, const char *,
	    size_t, uint64_t);
int	carryfs_rust_remove(struct carryfs_mount *, uint64_t, const char *,
	    size_t, bool, uint32_t *);
int	carryfs_rust_rename(struct carryfs_mount *, uint64_t, const char *,
	    size_t, uint64_t, const char *, size_t, uint64_t *);
int	carryfs_rust_setattr(struct carryfs_mount *, uint64_t, uint32_t,
	    uint32_t, const struct carryfs_time *, const struct carryfs_time *);
int	carryfs_rust_remove_object(struct carryfs_mount *, uint64_t);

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
struct carryfs_bh;
struct carryfs_bh *carryfs_bread(struct carryfs_mount *, uint64_t);
struct carryfs_bh *carryfs_bread_cached(struct carryfs_mount *, uint64_t);
void	carryfs_brelse(struct carryfs_bh *);
const uint8_t *carryfs_bh_data(struct carryfs_bh *);
bool	carryfs_bh_verified(struct carryfs_bh *);
void	carryfs_bh_set_verified(struct carryfs_bh *);
void	carryfs_readahead_blocks(struct carryfs_mount *, const uint64_t *,
	    uint32_t);
int	carryfs_write_blocks(struct carryfs_mount *, const uint64_t *,
	    const uint8_t *const *, uint32_t);
int	carryfs_flush(struct carryfs_mount *);
int	carryfs_read_runs(struct carryfs_mount *, const struct carryfs_run *,
	    uint32_t);
int	carryfs_write_runs(struct carryfs_mount *, const struct carryfs_run *,
	    uint32_t);
void	carryfs_forget_blocks(struct carryfs_mount *, uint64_t, uint64_t);
void	carryfs_read_async(struct carryfs_mount *, const struct carryfs_run *,
	    uint32_t, void *, struct buf *);
void	carryfs_reads_begin(struct carryfs_mount *);
void	carryfs_reads_end(struct carryfs_mount *);
void	carryfs_reads_wait(struct carryfs_mount *);

int (**carryfs_vnodeop_p)(void *);

/*
 * Kernel services for Rust.
 */

/*
 * Rust's heap. kmem(9) maps an allocation larger than a page into kernel
 * memory and unmaps it when freed, a TLB shootdown on every processor each
 * time; read-ahead lists and data units are that large. Freed blocks of
 * each power-of-two size above a page are kept for reuse, a few per size.
 */
#define CARRYFS_HEAP_MIN	13	/* 8 KiB */
#define CARRYFS_HEAP_MAX	22	/* 4 MiB */
#define CARRYFS_HEAP_KEEP	8

struct carryfs_free_block {
	struct carryfs_free_block *next;
};

static struct {
	kmutex_t			lock;
	struct carryfs_free_block	*blocks[CARRYFS_HEAP_MAX + 1];
	unsigned			count[CARRYFS_HEAP_MAX + 1];
} carryfs_heap;

/* The size class of `size`, or 0 for kmem(9) as is. */
static unsigned
carryfs_heap_class(size_t size)
{
	unsigned class = CARRYFS_HEAP_MIN;

	if (size <= PAGE_SIZE || size > (1UL << CARRYFS_HEAP_MAX))
		return 0;
	while ((1UL << class) < size)
		class++;
	return class;
}

void *
carryfs_alloc(size_t size)
{
	unsigned class = carryfs_heap_class(size);
	struct carryfs_free_block *block = NULL;

	if (class == 0)
		return kmem_alloc(size, KM_SLEEP);
	mutex_enter(&carryfs_heap.lock);
	if ((block = carryfs_heap.blocks[class]) != NULL) {
		carryfs_heap.blocks[class] = block->next;
		carryfs_heap.count[class]--;
	}
	mutex_exit(&carryfs_heap.lock);
	return block != NULL ? (void *)block : kmem_alloc(1UL << class, KM_SLEEP);
}

void
carryfs_free(void *ptr, size_t size)
{
	unsigned class = carryfs_heap_class(size);
	struct carryfs_free_block *block = ptr;

	if (class == 0) {
		kmem_free(ptr, size);
		return;
	}
	mutex_enter(&carryfs_heap.lock);
	if (carryfs_heap.count[class] < CARRYFS_HEAP_KEEP) {
		block->next = carryfs_heap.blocks[class];
		carryfs_heap.blocks[class] = block;
		carryfs_heap.count[class]++;
		block = NULL;
	}
	mutex_exit(&carryfs_heap.lock);
	if (block != NULL)
		kmem_free(block, 1UL << class);
}

static void
carryfs_heap_init(void)
{
	mutex_init(&carryfs_heap.lock, MUTEX_DEFAULT, IPL_NONE);
}

static void
carryfs_heap_fini(void)
{
	struct carryfs_free_block *block;
	unsigned class;

	for (class = CARRYFS_HEAP_MIN; class <= CARRYFS_HEAP_MAX; class++) {
		while ((block = carryfs_heap.blocks[class]) != NULL) {
			carryfs_heap.blocks[class] = block->next;
			kmem_free(block, 1UL << class);
		}
		carryfs_heap.count[class] = 0;
	}
	mutex_destroy(&carryfs_heap.lock);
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

/*
 * A metadata page the Rust engine holds: a copy of its cached buffer.
 * Linux buffer heads are shared references, so the engine may hold a page
 * while reading it again, as a check walk does; a NetBSD buffer is an
 * exclusive lock, so holding one would deadlock against itself. Copying
 * releases the buffer at once.
 *
 * Each mount keeps the copies it made last in a table indexed by block
 * number, which tree searches find again without the buffer cache or a
 * copy: a search descends the same few internal pages each time. Pages
 * change only by carryfs_write_blocks, and blocks become data only by
 * carryfs_forget_blocks; both update or drop the table's copy. A slot that
 * is referenced is never refilled: a read that would use it makes its own
 * copy instead.
 */
#define CARRYFS_PAGES	512
#define CARRYFS_NOBLOCK	UINT64_MAX

struct carryfs_bh {
	uint8_t			bh_data[CARRYFS_BLOCK];
	struct carryfs_mount	*bh_mount;
	uint64_t		bh_block;
	bool			bh_verified;
	bool			bh_slot;	/* in cm_pages, not pooled */
	unsigned		bh_refs;	/* of a slot */
};

static pool_cache_t carryfs_bh_cache;

static struct carryfs_bh *
carryfs_slot(struct carryfs_mount *cm, uint64_t block)
{
	return &cm->cm_pages[block % CARRYFS_PAGES];
}

static void
carryfs_pages_init(struct carryfs_mount *cm)
{
	unsigned i;

	mutex_init(&cm->cm_pages_lock, MUTEX_DEFAULT, IPL_NONE);
	cm->cm_pages = kmem_zalloc(CARRYFS_PAGES * sizeof(*cm->cm_pages),
	    KM_SLEEP);
	for (i = 0; i < CARRYFS_PAGES; i++) {
		cm->cm_pages[i].bh_mount = cm;
		cm->cm_pages[i].bh_block = CARRYFS_NOBLOCK;
		cm->cm_pages[i].bh_slot = true;
	}
}

static void
carryfs_pages_fini(struct carryfs_mount *cm)
{
	kmem_free(cm->cm_pages, CARRYFS_PAGES * sizeof(*cm->cm_pages));
	mutex_destroy(&cm->cm_pages_lock);
}

/* The table's copy of `block`, referenced, or NULL. */
static struct carryfs_bh *
carryfs_pages_get(struct carryfs_mount *cm, uint64_t block)
{
	struct carryfs_bh *slot = carryfs_slot(cm, block);

	mutex_enter(&cm->cm_pages_lock);
	if (slot->bh_block != block)
		slot = NULL;
	else
		slot->bh_refs++;
	mutex_exit(&cm->cm_pages_lock);
	return slot;
}

/* `block` no longer holds the page the table may have copied. */
static void
carryfs_pages_drop(struct carryfs_mount *cm, uint64_t block)
{
	struct carryfs_bh *slot = carryfs_slot(cm, block);

	mutex_enter(&cm->cm_pages_lock);
	if (slot->bh_block == block)
		slot->bh_block = CARRYFS_NOBLOCK;
	mutex_exit(&cm->cm_pages_lock);
}

/* A copy of `bp`, holding `block`, which is released. */
static struct carryfs_bh *
carryfs_copy(struct carryfs_mount *cm, uint64_t block, struct buf *bp)
{
	struct carryfs_bh *bh = carryfs_slot(cm, block);
	const bool verified = bp->b_private == &carryfs_verified;

	mutex_enter(&cm->cm_pages_lock);
	if (bh->bh_refs == 0) {
		memcpy(bh->bh_data, bp->b_data, CARRYFS_BLOCK);
		bh->bh_block = block;
		bh->bh_verified = verified;
		bh->bh_refs = 1;
		mutex_exit(&cm->cm_pages_lock);
		brelse(bp, 0);
		return bh;
	}
	mutex_exit(&cm->cm_pages_lock);
	bh = pool_cache_get(carryfs_bh_cache, PR_WAITOK);
	memcpy(bh->bh_data, bp->b_data, CARRYFS_BLOCK);
	bh->bh_mount = cm;
	bh->bh_block = block;
	bh->bh_verified = verified;
	bh->bh_slot = false;
	brelse(bp, 0);
	return bh;
}

struct carryfs_bh *
carryfs_bread(struct carryfs_mount *cm, uint64_t block)
{
	struct carryfs_bh *bh = carryfs_pages_get(cm, block);
	struct buf *bp;

	if (bh != NULL)
		return bh;
	bp = carryfs_getblk(cm, block, false);
	return bp != NULL ? carryfs_copy(cm, block, bp) : NULL;
}

struct carryfs_bh *
carryfs_bread_cached(struct carryfs_mount *cm, uint64_t block)
{
	struct carryfs_bh *bh = carryfs_pages_get(cm, block);
	struct buf *bp;
	bool cached;

	if (bh != NULL)
		return bh;
	mutex_enter(&bufcache_lock);
	bp = incore(cm->cm_devvp, carryfs_dblkno(block));
	cached = bp != NULL && ISSET(bp->b_oflags, BO_DONE);
	mutex_exit(&bufcache_lock);
	return cached ? carryfs_bread(cm, block) : NULL;
}

/* NULL is ignored, as Linux's brelse() does: tree.rs relies on it. */
void
carryfs_brelse(struct carryfs_bh *bh)
{
	struct carryfs_mount *cm;

	if (bh == NULL)
		return;
	if (!bh->bh_slot) {
		pool_cache_put(carryfs_bh_cache, bh);
		return;
	}
	cm = bh->bh_mount;
	mutex_enter(&cm->cm_pages_lock);
	bh->bh_refs--;
	mutex_exit(&cm->cm_pages_lock);
}

const uint8_t *
carryfs_bh_data(struct carryfs_bh *bh)
{
	return bh->bh_data;
}

bool
carryfs_bh_verified(struct carryfs_bh *bh)
{
	return bh->bh_verified;
}

/* Mark the cached buffer too, if it still holds the page. */
void
carryfs_bh_set_verified(struct carryfs_bh *bh)
{
	struct carryfs_mount *cm = bh->bh_mount;
	struct buf *bp;
	uint64_t block;
	bool cached;

	/* A slot's block is dropped when the block changes. */
	mutex_enter(&cm->cm_pages_lock);
	bh->bh_verified = true;
	block = bh->bh_block;
	mutex_exit(&cm->cm_pages_lock);
	if (block == CARRYFS_NOBLOCK)
		return;
	mutex_enter(&bufcache_lock);
	bp = incore(cm->cm_devvp, carryfs_dblkno(block));
	cached = bp != NULL && ISSET(bp->b_oflags, BO_DONE);
	mutex_exit(&bufcache_lock);
	if (!cached)
		return;
	bp = getblk(cm->cm_devvp, carryfs_dblkno(block), CARRYFS_BLOCK, 0, 0);
	if (bp == NULL)
		return;
	/* Evicted in between: getblk made an empty buffer. */
	if (!ISSET(bp->b_oflags, BO_DONE)) {
		brelse(bp, BC_INVAL);
		return;
	}
	bp->b_private = &carryfs_verified;
	brelse(bp, 0);
}

/*
 * A mount's prefetch of whole tree levels, in block order with short gaps
 * filled. NetBSD's disk queues do not merge adjacent buffers, as Linux's
 * block layer does, and in a VM each transfer is an exit to the host: read
 * each run of contiguous blocks with one transfer, then enter the pages in
 * the buffer cache. It waits for the transfers, as the mount reads every
 * page next anyway. Read-ahead after the mount stays asynchronous, a page
 * at a time: listings measured slower with merged reads.
 */
#define CARRYFS_BULK_BLOCKS	1024	/* 4 MiB of staging */

static int carryfs_transfer(struct carryfs_mount *, const struct carryfs_run *,
    uint32_t, int);

static void
carryfs_bulk_read(struct carryfs_mount *cm, const uint64_t *blocks,
    uint32_t count)
{
	uint8_t *staging, *at;
	struct carryfs_run *runs;
	uint64_t *wanted;
	uint32_t i = 0, n, nruns, j;
	struct buf *bp;
	bool cached;

	/* The module heap keeps freed blocks; kmem(9) would unmap these. */
	staging = carryfs_alloc(CARRYFS_BULK_BLOCKS * CARRYFS_BLOCK);
	runs = carryfs_alloc(CARRYFS_BULK_BLOCKS * sizeof(*runs));
	wanted = carryfs_alloc(CARRYFS_BULK_BLOCKS * sizeof(*wanted));
	while (i < count) {
		for (n = 0, nruns = 0; i < count && n < CARRYFS_BULK_BLOCKS; i++) {
			mutex_enter(&bufcache_lock);
			cached = incore(cm->cm_devvp,
			    carryfs_dblkno(blocks[i])) != NULL;
			mutex_exit(&bufcache_lock);
			if (cached)
				continue;
			at = staging + (size_t)n * CARRYFS_BLOCK;
			if (nruns > 0 && runs[nruns - 1].block +
			    runs[nruns - 1].count == blocks[i] &&
			    runs[nruns - 1].data + (size_t)runs[nruns - 1].count *
			    CARRYFS_BLOCK == at) {
				runs[nruns - 1].count++;
			} else {
				runs[nruns].block = blocks[i];
				runs[nruns].count = 1;
				runs[nruns].data = at;
				nruns++;
			}
			wanted[n++] = blocks[i];
		}
		/* Only a cache warms or not: the reads that need a page fail. */
		if (n == 0 || carryfs_transfer(cm, runs, nruns, B_READ) != 0)
			continue;
		for (j = 0; j < n; j++) {
			bp = getblk(cm->cm_devvp, carryfs_dblkno(wanted[j]),
			    CARRYFS_BLOCK, 0, 0);
			if (bp == NULL)
				continue;
			if (!ISSET(bp->b_oflags, BO_DONE | BO_DELWRI)) {
				memcpy(bp->b_data, staging +
				    (size_t)j * CARRYFS_BLOCK, CARRYFS_BLOCK);
				bp->b_private = NULL;
				mutex_enter(bp->b_objlock);
				SET(bp->b_oflags, BO_DONE);
				mutex_exit(bp->b_objlock);
			}
			brelse(bp, 0);
		}
	}
	carryfs_free(wanted, CARRYFS_BULK_BLOCKS * sizeof(*wanted));
	carryfs_free(runs, CARRYFS_BULK_BLOCKS * sizeof(*runs));
	carryfs_free(staging, CARRYFS_BULK_BLOCKS * CARRYFS_BLOCK);
}

void
carryfs_readahead_blocks(struct carryfs_mount *cm, const uint64_t *blocks,
    uint32_t count)
{
	uint32_t i;
	bool cached;

	if (cm->cm_mounting && count > 1) {
		carryfs_bulk_read(cm, blocks, count);
		return;
	}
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

/*
 * Data reads in flight without the volume lock, which a commit waits for
 * so that no block they read is reclaimed and reused under them. Reads
 * begin under the volume lock, so none begins while a commit waits.
 */
void
carryfs_reads_begin(struct carryfs_mount *cm)
{
	mutex_enter(&cm->cm_io_lock);
	cm->cm_reading++;
	mutex_exit(&cm->cm_io_lock);
}

void
carryfs_reads_end(struct carryfs_mount *cm)
{
	mutex_enter(&cm->cm_io_lock);
	if (--cm->cm_reading == 0)
		cv_broadcast(&cm->cm_io_cv);
	mutex_exit(&cm->cm_io_lock);
}

void
carryfs_reads_wait(struct carryfs_mount *cm)
{
	mutex_enter(&cm->cm_io_lock);
	while (cm->cm_reading > 0)
		cv_wait(&cm->cm_io_cv, &cm->cm_io_lock);
	mutex_exit(&cm->cm_io_lock);
}

/*
 * An asynchronous strategy read: its device transfers, issued at once.
 * The last to complete queues the request; the workqueue verifies it in
 * Rust, which may take a while for a 64 KiB checksum, and ends the file's
 * buffer.
 */
struct carryfs_rio {
	struct work		rio_work;	/* first, for the workqueue */
	struct carryfs_mount	*rio_mount;
	struct buf		*rio_parent;
	void			*rio_job;	/* Rust file::Job */
	volatile unsigned	rio_left;
	size_t			rio_count;
	struct buf		*rio_bps[];
};

static struct workqueue *carryfs_wq;

static size_t
carryfs_rio_size(size_t count)
{
	return sizeof(struct carryfs_rio) + count * sizeof(struct buf *);
}

/*
 * Queue a finished read for verification, on each processor in turn:
 * completions arrive on the processor that takes the disk's interrupts,
 * and verifying every read there too held back the next ones.
 */
static void
carryfs_rio_queue(struct carryfs_rio *rio)
{
	static volatile unsigned next;

	workqueue_enqueue(carryfs_wq, &rio->rio_work,
	    cpu_lookup(atomic_inc_uint_nv(&next) % ncpu));
}

static void
carryfs_rio_done(struct buf *bp)
{
	struct carryfs_rio *rio = bp->b_private;

	if (atomic_dec_uint_nv(&rio->rio_left) == 0)
		carryfs_rio_queue(rio);
}

static void
carryfs_rio_work(struct work *work, void *arg)
{
	struct carryfs_rio *rio = (struct carryfs_rio *)work;
	struct buf *parent = rio->rio_parent;
	size_t i;
	int error = 0;

	for (i = 0; i < rio->rio_count; i++) {
		if (error == 0)
			error = rio->rio_bps[i]->b_error;
		putiobuf(rio->rio_bps[i]);
	}
	error = carryfs_rust_read_done(rio->rio_mount, rio->rio_job, error);
	parent->b_error = error;
	parent->b_resid = error != 0 ? parent->b_bcount : 0;
	kmem_free(rio, carryfs_rio_size(rio->rio_count));
	biodone(parent);
}

void
carryfs_read_async(struct carryfs_mount *cm, const struct carryfs_run *runs,
    uint32_t count, void *job, struct buf *parent)
{
	struct vnode *devvp = cm->cm_devvp;
	struct carryfs_rio *rio;
	struct buf *bp;
	size_t pieces = 0, issued = 0, chunk, done, len;
	uint32_t i;

	for (i = 0; i < count; i++)
		pieces += howmany((size_t)runs[i].count * CARRYFS_BLOCK,
		    MAXPHYS);
	rio = kmem_alloc(carryfs_rio_size(pieces), KM_SLEEP);
	rio->rio_mount = cm;
	rio->rio_parent = parent;
	rio->rio_job = job;
	rio->rio_count = pieces;
	/* One count for issuing, so no completion queues it early. */
	rio->rio_left = pieces + 1;
	for (i = 0; i < count; i++) {
		len = (size_t)runs[i].count * CARRYFS_BLOCK;
		for (done = 0; done < len; done += chunk) {
			chunk = MIN(len - done, MAXPHYS);
			bp = getiobuf(devvp, true);
			bp->b_flags = B_READ | B_ASYNC;
			bp->b_cflags |= BC_BUSY;
			bp->b_iodone = carryfs_rio_done;
			bp->b_private = rio;
			bp->b_dev = devvp->v_rdev;
			bp->b_data = runs[i].data + done;
			bp->b_bufsize = bp->b_resid = bp->b_bcount = chunk;
			bp->b_blkno = carryfs_dblkno(runs[i].block +
			    done / CARRYFS_BLOCK);
			BIO_SETPRIO(bp, BPRIO_TIMECRITICAL);
			rio->rio_bps[issued++] = bp;
			curlwp->l_ru.ru_inblock++;
			VOP_STRATEGY(devvp, bp);
		}
	}
	if (atomic_dec_uint_nv(&rio->rio_left) == 0)
		carryfs_rio_queue(rio);
}

int
carryfs_write_runs(struct carryfs_mount *cm, const struct carryfs_run *runs,
    uint32_t count)
{
	return carryfs_transfer(cm, runs, count, B_WRITE);
}

/* Drop cached copies of blocks that now hold file data. */
void
carryfs_forget_blocks(struct carryfs_mount *cm, uint64_t block,
    uint64_t count)
{
	struct buf *bp;
	uint64_t i;

	for (i = block; i < block + count; i++) {
		carryfs_pages_drop(cm, i);
		mutex_enter(&bufcache_lock);
		bp = incore(cm->cm_devvp, carryfs_dblkno(i));
		mutex_exit(&bufcache_lock);
		if (bp == NULL)
			continue;
		bp = getblk(cm->cm_devvp, carryfs_dblkno(i), CARRYFS_BLOCK, 0,
		    0);
		if (bp != NULL)
			brelse(bp, BC_INVAL);
	}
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
	/* The table's copies are old now, written or failed part way. */
	for (i = 0; i < count; i++)
		carryfs_pages_drop(cm, blocks[i]);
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
	mutex_init(&cm->cm_io_lock, MUTEX_DEFAULT, IPL_NONE);
	cv_init(&cm->cm_io_cv, "carryfsio");
	carryfs_pages_init(cm);
	mp->mnt_data = cm;

	cm->cm_mounting = true;
	error = carryfs_rust_mount(cm, psize * secsize, secsize, !ronly, &info);
	cm->cm_mounting = false;
	if (error != 0) {
		mp->mnt_data = NULL;
		carryfs_pages_fini(cm);
		cv_destroy(&cm->cm_io_cv);
		mutex_destroy(&cm->cm_io_lock);
		kmem_free(cm, sizeof(*cm));
		return error;
	}

	mp->mnt_stat.f_fsidx.__fsid_val[0] = (long)devvp->v_rdev;
	mp->mnt_stat.f_fsidx.__fsid_val[1] = makefstype(MOUNT_CARRYFS);
	mp->mnt_stat.f_fsid = mp->mnt_stat.f_fsidx.__fsid_val[0];
	mp->mnt_stat.f_namemax = 255;
	mp->mnt_flag |= MNT_LOCAL;
	/* Lock-free name lookups rely on cache_enter_id for every vnode. */
	mp->mnt_iflag |= IMNT_MPSAFE | IMNT_SHRLOOKUP | IMNT_NCLOOKUP;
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
	error = set_statvfs_info(path, UIO_USERSPACE, args->fspec, UIO_USERSPACE,
	    mp->mnt_op->vfs_name, mp, l);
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
	return 0;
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
	/* Data reads may still be in flight; they use the device and `cm`. */
	carryfs_reads_wait(cm);
	if (error != 0 && (mntflags & MNT_FORCE) == 0)
		printf("carryfs: unmount could not publish changes: %d\n",
		    error);
	if (devvp->v_type != VBAD)
		spec_node_setmountedfs(devvp, NULL);
	vn_lock(devvp, LK_EXCLUSIVE | LK_RETRY);
	(void)VOP_CLOSE(devvp, cm->cm_ronly ? FREAD : FREAD | FWRITE, NOCRED);
	vput(devvp);
	carryfs_pages_fini(cm);
	cv_destroy(&cm->cm_io_cv);
	mutex_destroy(&cm->cm_io_lock);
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

static bool
carryfs_dirty_selector(void *cl, struct vnode *vp)
{
	KASSERT(mutex_owned(vp->v_interlock));
	return vp->v_type == VREG && vp->v_data != NULL &&
	    (vp->v_iflag & VI_ONWORKLST) != 0;
}

/*
 * Write back every file of the mount with dirty pages, so that one
 * publication covers them all and later fsyncs find nothing to publish.
 * Putpages needs the object's lock, not the vnode's, so no vnode lock is
 * taken here.
 */
static int
carryfs_flush_files(struct mount *mp)
{
	struct vnode_iterator *marker;
	struct vnode *vp;
	int error = 0, status;

	vfs_vnode_iterator_init(mp, &marker);
	while ((vp = vfs_vnode_iterator_next(marker, carryfs_dirty_selector,
	    NULL)) != NULL) {
		rw_enter(vp->v_uobj.vmobjlock, RW_WRITER);
		status = VOP_PUTPAGES(vp, 0, 0,
		    PGO_ALLPAGES | PGO_CLEANIT | PGO_SYNCIO);
		if (error == 0)
			error = status;
		vrele(vp);
	}
	vfs_vnode_iterator_destroy(marker);
	return error;
}

static int
carryfs_sync(struct mount *mp, int waitfor, kauth_cred_t cred)
{
	int error;

	if (VFSTOCARRYFS(mp)->cm_ronly)
		return 0;
	/* A lazy sync leaves file data to each vnode's syncer entry. */
	if (waitfor != MNT_LAZY) {
		error = carryfs_flush_files(mp);
		if (error != 0)
			return error;
	}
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
	rw_init(&node->cn_cursor_lock);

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
	bool exact;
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
		    cnp->cn_nameptr, cnp->cn_namelen, &object, &exact);
		/*
		 * A rename target spelled otherwise than its entry, such as
		 * "README" for "readme", is reported absent: rename(2) treats
		 * a target vnode equal to the source as nothing to do, and a
		 * case-only rename must change the spelling. VOP_RENAME then
		 * replaces or respells the entry itself.
		 */
		if (error == 0 && !exact && lastcn &&
		    cnp->cn_nameiop == RENAME)
			error = ENOENT;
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

/* Reload a vnode's attributes after a change to its object. */
static void
carryfs_refresh(struct vnode *vp)
{
	struct carryfs_mount *cm = VTOCM(vp);
	struct carryfs_node *node = VTOCN(vp);
	struct carryfs_attr attr;

	/* Every change to a directory's entries refreshes it: its kept
	 * listing (dir.rs) is stale. */
	if (vp->v_type == VDIR)
		node->cn_version++;
	if (carryfs_rust_getattr(cm, node->cn_object, &attr) != 0)
		return;
	node->cn_attr = attr;
	cache_enter_id(vp, carryfs_vmode(&attr) & ALLPERMS, cm->cm_uid,
	    cm->cm_gid, true);
}

static void
carryfs_stamp(struct carryfs_time *time)
{
	struct timespec ts;

	getnanotime(&ts);
	time->seconds = ts.tv_sec;
	time->nanos = (uint32_t)ts.tv_nsec;
}

/* Change a regular file's size, as truncate(2) and O_TRUNC do. */
static int
carryfs_truncate(struct vnode *vp, off_t size)
{
	struct carryfs_node *node = VTOCN(vp);
	uint64_t allocated;
	off_t old = vp->v_size;
	int error;

	if (size < 0)
		return EINVAL;
	/*
	 * Bytes past the old or new end in the cached last page must read as
	 * zeros once the file grows over them.
	 */
	if (old % PAGE_SIZE != 0 && size > old)
		ubc_zerorange(&vp->v_uobj, old, round_page(old) - old,
		    UBC_VNODE_FLAGS(vp));
	/* Write dirty pages first, so the catalog holds all data to keep. */
	rw_enter(vp->v_uobj.vmobjlock, RW_WRITER);
	error = VOP_PUTPAGES(vp, 0, 0, PGO_ALLPAGES | PGO_CLEANIT | PGO_SYNCIO);
	if (error != 0)
		return error;
	error = carryfs_rust_truncate(VTOCM(vp), node->cn_object, size,
	    &allocated);
	if (error != 0)
		return error;
	if (size < old && size % PAGE_SIZE != 0)
		ubc_zerorange(&vp->v_uobj, size, round_page(size) - size,
		    UBC_VNODE_FLAGS(vp));
	uvm_vnp_setsize(vp, size);
	return 0;
}

#define CARRYFS_SET_MODE	1
#define CARRYFS_SET_MODIFIED	2
#define CARRYFS_SET_CREATED	4

static int
carryfs_setattr(void *v)
{
	struct vop_setattr_args /* {
		struct vnode *a_vp;
		struct vattr *a_vap;
		kauth_cred_t a_cred;
	} */ *ap = v;
	struct vnode *vp = ap->a_vp;
	struct vattr *vap = ap->a_vap;
	kauth_cred_t cred = ap->a_cred;
	struct carryfs_mount *cm = VTOCM(vp);
	struct carryfs_time modified = { 0, 0 }, created = { 0, 0 };
	uint32_t fields = 0, mode = 0;
	uid_t uid;
	gid_t gid;
	int error;

	if (vap->va_type != VNON || vap->va_nlink != (nlink_t)VNOVAL ||
	    vap->va_fsid != (dev_t)VNOVAL || vap->va_fileid != (ino_t)VNOVAL ||
	    vap->va_blocksize != (long)VNOVAL || vap->va_rdev != (dev_t)VNOVAL ||
	    vap->va_bytes != (u_quad_t)VNOVAL || vap->va_gen != (u_long)VNOVAL)
		return EINVAL;
	if (cm->cm_ronly)
		return EROFS;
	if (vap->va_flags != (u_long)VNOVAL && vap->va_flags != 0)
		return EOPNOTSUPP;
	/* Owners are not stored: only a change to the mount's owner passes. */
	if (vap->va_uid != (uid_t)VNOVAL || vap->va_gid != (gid_t)VNOVAL) {
		uid = vap->va_uid == (uid_t)VNOVAL ? cm->cm_uid : vap->va_uid;
		gid = vap->va_gid == (gid_t)VNOVAL ? cm->cm_gid : vap->va_gid;
		if (uid != cm->cm_uid || gid != cm->cm_gid)
			return EPERM;
	}
	if (vap->va_size != (u_quad_t)VNOVAL) {
		switch (vp->v_type) {
		case VDIR:
			return EISDIR;
		case VREG:
			error = carryfs_truncate(vp, vap->va_size);
			if (error != 0)
				return error;
			break;
		default:
			return EINVAL;
		}
	}
	if (vap->va_mode != (mode_t)VNOVAL) {
		error = kauth_authorize_vnode(cred, KAUTH_VNODE_WRITE_SECURITY,
		    vp, NULL, genfs_can_chmod(vp, cred, cm->cm_uid, cm->cm_gid,
		    vap->va_mode));
		if (error != 0)
			return error;
		fields |= CARRYFS_SET_MODE;
		mode = vap->va_mode & ALLPERMS;
	}
	if (vap->va_mtime.tv_sec != VNOVAL || vap->va_atime.tv_sec != VNOVAL ||
	    vap->va_birthtime.tv_sec != VNOVAL) {
		error = kauth_authorize_vnode(cred, KAUTH_VNODE_WRITE_TIMES, vp,
		    NULL, genfs_can_chtimes(vp, cred, cm->cm_uid,
		    vap->va_vaflags));
		if (error != 0)
			return error;
		/* No access time is stored. */
		if (vap->va_mtime.tv_sec != VNOVAL) {
			fields |= CARRYFS_SET_MODIFIED;
			modified.seconds = vap->va_mtime.tv_sec;
			modified.nanos = vap->va_mtime.tv_nsec;
		}
		if (vap->va_birthtime.tv_sec != VNOVAL) {
			fields |= CARRYFS_SET_CREATED;
			created.seconds = vap->va_birthtime.tv_sec;
			created.nanos = vap->va_birthtime.tv_nsec;
		}
	}
	if (fields != 0) {
		error = carryfs_rust_setattr(cm, VTOCN(vp)->cn_object, fields,
		    mode, &modified, &created);
		if (error != 0)
			return error;
	}
	carryfs_refresh(vp);
	return 0;
}

/*
 * UVM reads ahead at most 1 MiB, but a data read completes only after its
 * 64 KiB units are verified, and verifying data the device just wrote
 * reads it from memory for the first time: the reader caught up with the
 * window and waited. Keep a sequential reader's read-ahead further ahead,
 * a megabyte at a time.
 */
#define CARRYFS_AHEAD		(8 << 20)
#define CARRYFS_AHEAD_STEP	(1 << 20)

static void
carryfs_readahead(struct vnode *vp, off_t offset, int advice)
{
	struct carryfs_node *node = VTOCN(vp);
	off_t from, to;

	if (offset != node->cn_next_read || advice == UVM_ADV_RANDOM) {
		node->cn_ahead = 0;
		return;
	}
	/* UVM's own window covers the first megabyte, and small files. */
	if (offset < CARRYFS_AHEAD_STEP)
		return;
	from = MAX(node->cn_ahead, offset);
	to = MIN(offset + CARRYFS_AHEAD, vp->v_size);
	if (to - from < CARRYFS_AHEAD_STEP && to < vp->v_size)
		return;
	for (; from < to; from += CARRYFS_AHEAD_STEP)
		(void)uvm_readahead(&vp->v_uobj, from,
		    MIN(CARRYFS_AHEAD_STEP, to - from));
	node->cn_ahead = to;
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
	const bool exclusive = VOP_ISLOCKED(vp) == LK_EXCLUSIVE;
	vsize_t len;
	int error = 0;

	if (vp->v_type == VDIR)
		return EISDIR;
	if (vp->v_type != VREG)
		return EINVAL;
	if (uio->uio_offset < 0)
		return EINVAL;
	/* Positioned reads can hold the vnode lock shared. */
	if (exclusive)
		carryfs_readahead(vp, uio->uio_offset, advice);
	while (uio->uio_resid > 0 && uio->uio_offset < vp->v_size) {
		len = MIN((vsize_t)uio->uio_resid,
		    (vsize_t)(vp->v_size - uio->uio_offset));
		error = ubc_uiomove(&vp->v_uobj, uio, len, advice,
		    UBC_READ | UBC_PARTIALOK | UBC_VNODE_FLAGS(vp));
		if (error != 0)
			break;
	}
	if (exclusive)
		VTOCN(vp)->cn_next_read = uio->uio_offset;
	return error;
}

/*
 * Buffered writes into the page cache, a unit at a time as FFS writes a
 * block at a time; strategy gathers the pages it writes back. The vnode's
 * times change now and reach the catalog with the data.
 */
static int
carryfs_write(void *v)
{
	struct vop_write_args /* {
		struct vnode *a_vp;
		struct uio *a_uio;
		int a_ioflag;
		kauth_cred_t a_cred;
	} */ *ap = v;
	struct vnode *vp = ap->a_vp;
	struct uio *uio = ap->a_uio;
	struct carryfs_node *node = VTOCN(vp);
	const off_t unit = 1 << CARRYFS_UNIT_SHIFT;
	int ioflag = ap->a_ioflag;
	struct carryfs_time modified, changed;
	off_t oldoff, end, size, off, newoff, preallocoff, endallocoff;
	size_t resid, bytelen;
	bool overwrite;
	int error = 0, flags;

	switch (vp->v_type) {
	case VREG:
		break;
	case VDIR:
		return EISDIR;
	default:
		return EINVAL;
	}
	if (VTOCM(vp)->cm_ronly)
		return EROFS;
	if (ioflag & IO_APPEND)
		uio->uio_offset = vp->v_size;
	if (uio->uio_offset < 0)
		return EINVAL;
	if (uio->uio_resid == 0)
		return 0;
	if (uio->uio_offset > INT64_MAX - (off_t)uio->uio_resid)
		return EFBIG;
	oldoff = uio->uio_offset;
	resid = uio->uio_resid;
	end = uio->uio_offset + uio->uio_resid;
	error = carryfs_rust_check_space(VTOCM(vp), node->cn_object, oldoff,
	    end);
	if (error != 0)
		return error;
	size = vp->v_size;
	/* Whole units past the old end hold nothing to read in. */
	preallocoff = round_page(roundup(MAX(size, oldoff), unit));
	endallocoff = MAX(size, end) - MAX(size, end) % unit;
	/* Strategy can write back a unit as soon as UBC dirties it. */
	modified = node->cn_attr.modified;
	changed = node->cn_attr.changed;
	carryfs_stamp(&node->cn_attr.modified);
	node->cn_attr.changed = node->cn_attr.modified;
	while (uio->uio_resid > 0) {
		off = uio->uio_offset;
		bytelen = MIN((size_t)(unit - off % unit), uio->uio_resid);
		/*
		 * A write of a whole unit, or of new whole units past the
		 * end, overwrites every byte of its pages: UBC need not read
		 * them, and maps them only through the direct map, which
		 * spares writeback a TLB shootdown per page.
		 */
		overwrite = (off >= preallocoff && off < endallocoff) ||
		    ((vp->v_vflag & VV_MAPPED) == 0 && off % unit == 0 &&
		    bytelen == (size_t)unit);
		newoff = off + bytelen;
		if (vp->v_size < newoff)
			uvm_vnp_setwritesize(vp, newoff);
		flags = UBC_WRITE | (overwrite ? UBC_FAULTBUSY : 0);
		error = ubc_uiomove(&vp->v_uobj, uio, bytelen,
		    IO_ADV_DECODE(ioflag), flags | UBC_VNODE_FLAGS(vp));
		if (vp->v_size < newoff)
			uvm_vnp_setsize(vp, newoff);
		if (error != 0)
			break;
		/* Write back each unit once it is whole, without waiting. */
		if (off >> CARRYFS_UNIT_SHIFT !=
		    uio->uio_offset >> CARRYFS_UNIT_SHIFT) {
			rw_enter(vp->v_uobj.vmobjlock, RW_WRITER);
			error = VOP_PUTPAGES(vp,
			    (off >> CARRYFS_UNIT_SHIFT) << CARRYFS_UNIT_SHIFT,
			    (uio->uio_offset >> CARRYFS_UNIT_SHIFT) <<
			    CARRYFS_UNIT_SHIFT, PGO_CLEANIT | PGO_LAZY);
			if (error != 0)
				break;
		}
	}
	if (error != 0) {
		if (uio->uio_offset == oldoff) {
			node->cn_attr.modified = modified;
			node->cn_attr.changed = changed;
		}
		/* Undo the growth: nothing past the old end was written. */
		if (vp->v_size > size)
			(void)carryfs_truncate(vp, size);
		uio->uio_offset = oldoff;
		uio->uio_resid = resid;
		return error;
	}
	if (ioflag & IO_SYNC) {
		rw_enter(vp->v_uobj.vmobjlock, RW_WRITER);
		error = VOP_PUTPAGES(vp, trunc_page(oldoff), round_page(end),
		    PGO_CLEANIT | PGO_SYNCIO);
		if (error == 0)
			error = carryfs_rust_sync(VTOCM(vp));
	}
	return error;
}

static int
carryfs_fsync(void *v)
{
	struct vop_fsync_args /* {
		struct vnode *a_vp;
		kauth_cred_t a_cred;
		int a_flags;
		off_t offlo;
		off_t offhi;
	} */ *ap = v;
	struct vnode *vp = ap->a_vp;
	int flags = ap->a_flags, error = 0;

	if (VTOCM(vp)->cm_ronly)
		return 0;
	if (vp->v_type == VREG) {
		rw_enter(vp->v_uobj.vmobjlock, RW_WRITER);
		error = VOP_PUTPAGES(vp, trunc_page(ap->a_offlo),
		    round_page(ap->a_offhi), PGO_CLEANIT |
		    ((flags & FSYNC_WAIT) ? PGO_SYNCIO : 0) |
		    (ap->a_offlo == 0 && ap->a_offhi == 0 ? PGO_ALLPAGES : 0));
	}
	/*
	 * A lazy sync leaves publication to VFS_SYNC, and reclaim, through
	 * vinvalbuf(V_SAVE), needs only this vnode's pages on their way.
	 */
	if (error != 0 || (flags & (FSYNC_LAZY | FSYNC_RECLAIM)) != 0)
		return error;
	/* One publication for every dirty file, which later fsyncs share. */
	error = carryfs_flush_files(vp->v_mount);
	if (error != 0)
		return error;
	return carryfs_rust_sync(VTOCM(vp));
}

/* Make an object of `kind` named `cnp` in `dvp`; its vnode, unlocked. */
static int
carryfs_make(struct vnode *dvp, struct vnode **vpp, struct componentname *cnp,
    struct vattr *vap, uint8_t kind, const char *target)
{
	struct carryfs_mount *cm = VTOCM(dvp);
	uint64_t object;
	int error;

	*vpp = NULL;
	if (cm->cm_ronly)
		return EROFS;
	error = carryfs_rust_create(cm, VTOCN(dvp)->cn_object,
	    cnp->cn_nameptr, cnp->cn_namelen, kind, vap->va_mode & ALLPERMS,
	    target, target != NULL ? strlen(target) : 0, &object);
	if (error != 0)
		return error;
	carryfs_refresh(dvp);
	error = vcache_get(dvp->v_mount, &object, sizeof(object), vpp);
	if (error != 0)
		return error;
	cache_enter(dvp, *vpp, cnp->cn_nameptr, cnp->cn_namelen,
	    cnp->cn_flags);
	return 0;
}

static int
carryfs_create(void *v)
{
	struct vop_create_v3_args /* {
		struct vnode *a_dvp;
		struct vnode **a_vpp;
		struct componentname *a_cnp;
		struct vattr *a_vap;
	} */ *ap = v;

	/* Sockets, FIFOs, and devices cannot be stored. */
	if (ap->a_vap->va_type != VREG)
		return EOPNOTSUPP;
	return carryfs_make(ap->a_dvp, ap->a_vpp, ap->a_cnp, ap->a_vap,
	    CARRYFS_FILE, NULL);
}

static int
carryfs_mkdir(void *v)
{
	struct vop_mkdir_v3_args /* {
		struct vnode *a_dvp;
		struct vnode **a_vpp;
		struct componentname *a_cnp;
		struct vattr *a_vap;
	} */ *ap = v;

	return carryfs_make(ap->a_dvp, ap->a_vpp, ap->a_cnp, ap->a_vap,
	    CARRYFS_DIRECTORY, NULL);
}

static int
carryfs_symlink(void *v)
{
	struct vop_symlink_v3_args /* {
		struct vnode *a_dvp;
		struct vnode **a_vpp;
		struct componentname *a_cnp;
		struct vattr *a_vap;
		char *a_target;
	} */ *ap = v;

	return carryfs_make(ap->a_dvp, ap->a_vpp, ap->a_cnp, ap->a_vap,
	    CARRYFS_SYMLINK, ap->a_target);
}

static int
carryfs_link(void *v)
{
	struct vop_link_v2_args /* {
		struct vnode *a_dvp;
		struct vnode *a_vp;
		struct componentname *a_cnp;
	} */ *ap = v;
	struct vnode *dvp = ap->a_dvp, *vp = ap->a_vp;
	struct componentname *cnp = ap->a_cnp;
	int error;

	if (vp->v_type == VDIR)
		return EPERM;
	if (dvp->v_mount != vp->v_mount)
		return EXDEV;
	if (VTOCM(dvp)->cm_ronly)
		return EROFS;
	error = vn_lock(vp, LK_EXCLUSIVE);
	if (error != 0)
		return error;
	error = carryfs_rust_link(VTOCM(dvp), VTOCN(dvp)->cn_object,
	    cnp->cn_nameptr, cnp->cn_namelen, VTOCN(vp)->cn_object);
	if (error == 0) {
		carryfs_refresh(vp);
		carryfs_refresh(dvp);
		cache_enter(dvp, vp, cnp->cn_nameptr, cnp->cn_namelen,
		    cnp->cn_flags);
	}
	VOP_UNLOCK(vp);
	return error;
}

static int
carryfs_remove(void *v)
{
	struct vop_remove_v3_args /* {
		struct vnode *a_dvp;
		struct vnode *a_vp;
		struct componentname *a_cnp;
		nlink_t ctx_vp_new_nlink;
	} */ *ap = v;
	struct vnode *dvp = ap->a_dvp, *vp = ap->a_vp;
	struct componentname *cnp = ap->a_cnp;
	uint32_t links;
	int error;

	if (vp->v_type == VDIR) {
		error = EPERM;
	} else {
		error = carryfs_rust_remove(VTOCM(dvp), VTOCN(dvp)->cn_object,
		    cnp->cn_nameptr, cnp->cn_namelen, false, &links);
	}
	if (error == 0) {
		ap->ctx_vp_new_nlink = links;
		/* Other spellings of the name may be cached too. */
		cache_purge(vp);
		carryfs_refresh(dvp);
		carryfs_refresh(vp);
	}
	if (dvp == vp)
		vrele(vp);
	else
		vput(vp);
	return error;
}

static int
carryfs_rmdir(void *v)
{
	struct vop_rmdir_v2_args /* {
		struct vnode *a_dvp;
		struct vnode *a_vp;
		struct componentname *a_cnp;
	} */ *ap = v;
	struct vnode *dvp = ap->a_dvp, *vp = ap->a_vp;
	struct componentname *cnp = ap->a_cnp;
	uint32_t links;
	int error;

	if (dvp == vp) {
		vrele(vp);
		return EINVAL;
	}
	error = carryfs_rust_remove(VTOCM(dvp), VTOCN(dvp)->cn_object,
	    cnp->cn_nameptr, cnp->cn_namelen, true, &links);
	if (error == 0) {
		cache_purge(vp);
		carryfs_refresh(dvp);
		carryfs_refresh(vp);
	}
	vput(vp);
	return error;
}

static int
carryfs_rename(void *v)
{
	struct vop_rename_args /* {
		struct vnode *a_fdvp;
		struct vnode *a_fvp;
		struct componentname *a_fcnp;
		struct vnode *a_tdvp;
		struct vnode *a_tvp;
		struct componentname *a_tcnp;
	} */ *ap = v;
	struct vnode *fdvp = ap->a_fdvp, *fvp = ap->a_fvp;
	struct vnode *tdvp = ap->a_tdvp, *tvp = ap->a_tvp;
	struct componentname *fcnp = ap->a_fcnp, *tcnp = ap->a_tcnp;
	struct vnode *rvp;
	uint64_t replaced = 0;
	int error;

	if (fvp->v_mount != tdvp->v_mount ||
	    (tvp != NULL && fvp->v_mount != tvp->v_mount)) {
		error = EXDEV;
	} else if (VTOCM(tdvp)->cm_ronly) {
		error = EROFS;
	} else {
		/* The engine checks types, emptiness, and directory loops. */
		error = carryfs_rust_rename(VTOCM(tdvp),
		    VTOCN(fdvp)->cn_object, fcnp->cn_nameptr, fcnp->cn_namelen,
		    VTOCN(tdvp)->cn_object, tcnp->cn_nameptr,
		    tcnp->cn_namelen, &replaced);
	}
	if (error == 0) {
		cache_purge(fvp);
		if (tvp != NULL)
			cache_purge(tvp);
		carryfs_refresh(fdvp);
		carryfs_refresh(fvp);
		carryfs_refresh(tdvp);
		if (tvp != NULL)
			carryfs_refresh(tvp);
		/*
		 * A target lookup reported absent (carryfs_lookup) can still
		 * have been replaced: forget its names, and release it, so
		 * that its last reference removes it once it has no links.
		 */
		if (tvp == NULL && replaced != 0 &&
		    vcache_get(tdvp->v_mount, &replaced, sizeof(replaced),
		    &rvp) == 0) {
			cache_purge(rvp);
			carryfs_refresh(rvp);
			vrele(rvp);
		}
	}
	if (tdvp == tvp)
		vrele(tdvp);
	else
		vput(tdvp);
	if (tvp != NULL)
		vput(tvp);
	vrele(fdvp);
	vrele(fvp);
	return error;
}

/* Entries are staged in `buf` and copied out a buffer at a time. */
#define CARRYFS_DIRBUF	4096

struct carryfs_dirctx {
	struct uio	*uio;
	off_t		*cookies;	/* NFS's, or NULL */
	int		ncookies;
	int		maxcookies;
	uint64_t	pos;
	int		error;
	char		*buf;
	size_t		used;		/* staged bytes */
	size_t		room;		/* the caller's room left, staged too */
};

/* Copy the staged entries out; uiomove counts bytes, positions entries. */
static void
carryfs_dirflush(struct carryfs_dirctx *ctx)
{
	off_t offset = ctx->uio->uio_offset;

	if (ctx->used > 0 && ctx->error == 0)
		ctx->error = uiomove(ctx->buf, ctx->used, ctx->uio);
	ctx->uio->uio_offset = offset;
	ctx->used = 0;
}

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

/* Stage one entry for the caller; false when its buffer is full. */
static bool
carryfs_emit(void *context, const uint8_t *name, size_t len, uint64_t target,
    uint8_t kind)
{
	struct carryfs_dirctx *ctx = context;
	struct dirent d;

	if (len > MAXNAMLEN || ctx->error != 0)
		return false;
	d.d_fileno = target;
	d.d_type = carryfs_dtype(kind);
	d.d_namlen = len;
	memcpy(d.d_name, name, len);
	d.d_name[len] = '\0';
	d.d_reclen = _DIRENT_SIZE(&d);
	if (d.d_reclen > ctx->room ||
	    (ctx->cookies != NULL && ctx->ncookies == ctx->maxcookies))
		return false;
	if (ctx->used + d.d_reclen > CARRYFS_DIRBUF) {
		carryfs_dirflush(ctx);
		if (ctx->error != 0)
			return false;
	}
	memcpy(ctx->buf + ctx->used, &d, d.d_reclen);
	ctx->used += d.d_reclen;
	ctx->room -= d.d_reclen;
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
	ctx.room = uio->uio_resid;
	ctx.buf = kmem_alloc(CARRYFS_DIRBUF, KM_SLEEP);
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
	rw_enter(&node->cn_cursor_lock, RW_WRITER);
	error = carryfs_rust_readdir(VTOCM(vp), node->cn_object,
	    node->cn_version, &ctx.pos, &node->cn_cursor, carryfs_emit, &ctx,
	    &eof);
	rw_exit(&node->cn_cursor_lock);
out:
	carryfs_dirflush(&ctx);
	kmem_free(ctx.buf, CARRYFS_DIRBUF);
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
	struct vnode *vp = ap->a_vp;
	struct carryfs_node *node = VTOCN(vp);

	*ap->a_recycle = false;
	if (node->cn_attr.links != 0 || VTOCM(vp)->cm_ronly)
		return 0;
	/* The last reference to an unlinked object: drop its pages, unwritten,
	 * and its records. */
	if (vp->v_type == VREG)
		uvm_vnp_setsize(vp, 0);
	(void)carryfs_rust_remove_object(VTOCM(vp), node->cn_object);
	*ap->a_recycle = true;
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
	rw_destroy(&node->cn_cursor_lock);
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
	struct carryfs_node *node = VTOCN(vp);
	uint64_t offset = (uint64_t)bp->b_blkno << DEV_BSHIFT, allocated;
	bool async = false;
	int error;

	if (BUF_ISREAD(bp)) {
		error = carryfs_rust_read(VTOCM(vp), node->cn_object, offset,
		    bp->b_bcount, bp->b_data, bp, &async);
		/* The read's completion ends the buffer. */
		if (async)
			return 0;
	} else {
		error = carryfs_rust_write(VTOCM(vp), node->cn_object, offset,
		    bp->b_bcount, bp->b_data, vp->v_size,
		    &node->cn_attr.modified, &node->cn_attr.changed,
		    &allocated);
		if (error == 0)
			node->cn_attr.allocated = allocated;
	}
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

/*
 * The page cache ends at the last page, not the last 64 KiB unit as
 * genfs_size has it: a small file would hold 16 pages, and each one costs a
 * TLB shootdown when it is freed. Disk I/O still covers whole units.
 */
static void
carryfs_gop_size(struct vnode *vp, off_t size, off_t *eobp, int flags)
{
	if (flags & GOP_SIZE_MEM)
		*eobp = round_page(size);
	else
		genfs_size(vp, size, eobp, flags);
}

static const struct genfs_ops carryfs_genfsops = {
	.gop_size = carryfs_gop_size,
	.gop_alloc = carryfs_gop_alloc,
	.gop_write = genfs_gop_write,
	.gop_putrange = genfs_gop_putrange,
};

static const struct vnodeopv_entry_desc carryfs_vnodeop_entries[] = {
	{ &vop_default_desc, vn_default_error },
	{ &vop_parsepath_desc, genfs_parsepath },
	{ &vop_lookup_desc, carryfs_lookup },
	{ &vop_create_desc, carryfs_create },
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
	{ &vop_remove_desc, carryfs_remove },
	{ &vop_link_desc, carryfs_link },
	{ &vop_rename_desc, carryfs_rename },
	{ &vop_mkdir_desc, carryfs_mkdir },
	{ &vop_rmdir_desc, carryfs_rmdir },
	{ &vop_symlink_desc, carryfs_symlink },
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
		carryfs_heap_init();
		error = carryfs_rust_init();
		if (error != 0)
			goto heap;
		error = workqueue_create(&carryfs_wq, "carryfsio",
		    carryfs_rio_work, NULL, PRI_BIO, IPL_BIO,
		    WQ_MPSAFE | WQ_PERCPU);
		if (error != 0)
			goto rust;
		carryfs_bh_cache = pool_cache_init(sizeof(struct carryfs_bh), 0,
		    0, 0, "carryfsbh", NULL, IPL_NONE, NULL, NULL, NULL);
		error = vfs_attach(&carryfs_vfsops);
		if (error == 0)
			return 0;
		pool_cache_destroy(carryfs_bh_cache);
		workqueue_destroy(carryfs_wq);
	rust:
		carryfs_rust_fini();
	heap:
		carryfs_heap_fini();
		return error;
	case MODULE_CMD_FINI:
		error = vfs_detach(&carryfs_vfsops);
		if (error != 0)
			return error;
		pool_cache_destroy(carryfs_bh_cache);
		workqueue_destroy(carryfs_wq);
		carryfs_rust_fini();
		carryfs_heap_fini();
		return 0;
	default:
		return ENOTTY;
	}
}
