// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
/*
 * VFS and block-device helpers missing from the kernel's Rust bindings.
 */

#include <linux/backing-dev.h>
#include <linux/blkdev.h>
#include <linux/buffer_head.h>
#include <linux/crc32.h>
#include <linux/cred.h>
#include <linux/fs.h>
#include <linux/falloc.h>
#include <linux/fs_context.h>
#include <linux/fs_parser.h>
#include <linux/highmem.h>
#include <linux/iversion.h>
#include <linux/kthread.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/namei.h>
#include <linux/pagemap.h>
#include <linux/sched/mm.h>
#include <uapi/linux/sched/types.h>
#include <linux/slab.h>
#include <linux/statfs.h>
#include <linux/version.h>
#include <linux/workqueue.h>

#include "glue.h"

struct carryfs_mount_options {
	kuid_t uid;
	kgid_t gid;
};

enum { Opt_uid, Opt_gid };

static const struct fs_parameter_spec carryfs_param_spec[] = {
	fsparam_uid("uid", Opt_uid),
	fsparam_gid("gid", Opt_gid),
	{}
};

static int carryfs_parse_param(struct fs_context *fc, struct fs_parameter *param)
{
	struct carryfs_mount_options *opts = fc->fs_private;
	struct fs_parse_result result;
	int opt;

	opt = fs_parse(fc, carryfs_param_spec, param, &result);
	if (opt < 0)
		return opt;
	if (opt == Opt_uid)
		opts->uid = result.uid;
	else
		opts->gid = result.gid;
	return 0;
}

static int carryfs_fill_super_fc(struct super_block *sb, struct fs_context *fc)
{
	struct carryfs_mount_options *opts = fc->fs_private;

	return carryfs_fill_super(sb, __kuid_val(opts->uid), __kgid_val(opts->gid),
				  fc->sb_flags & SB_SILENT);
}

static int carryfs_get_tree(struct fs_context *fc)
{
	/* Page-cache indices and checksum units currently assume 4 KiB pages. */
	if (PAGE_SIZE != 4096)
		return -EOPNOTSUPP;
	/* Check even when get_tree_bdev reuses an existing super block. */
	if (fc->sb_flags & (SB_SYNCHRONOUS | SB_DIRSYNC))
		return -EOPNOTSUPP;
	return get_tree_bdev(fc, carryfs_fill_super_fc);
}

static int carryfs_reconfigure(struct fs_context *fc)
{
	struct carryfs_mount_options *opts = fc->fs_private;
	struct super_block *sb = fc->root->d_sb;
	kuid_t uid;
	kgid_t gid;
	bool read_only = fc->sb_flags & SB_RDONLY;
	int error;

	if (fc->sb_flags & (SB_SYNCHRONOUS | SB_DIRSYNC))
		return -EOPNOTSUPP;
	carryfs_owner(sb, &uid, &gid);
	if (!uid_eq(opts->uid, uid) || !gid_eq(opts->gid, gid))
		return invalf(fc, "carryfs: changing uid or gid needs a new mount");
	if (read_only == sb_rdonly(sb))
		return 0;
	if (read_only) {
		error = sync_filesystem(sb);
		if (error)
			return error;
	}
	return read_only ? carryfs_stop_commits(sb) : carryfs_resume_commits(sb);
}

static void carryfs_free_fc(struct fs_context *fc)
{
	kfree(fc->fs_private);
}

static const struct fs_context_operations carryfs_context_ops = {
	.parse_param	= carryfs_parse_param,
	.get_tree	= carryfs_get_tree,
	.reconfigure	= carryfs_reconfigure,
	.free		= carryfs_free_fc,
};

static int carryfs_init_fs_context(struct fs_context *fc)
{
	struct carryfs_mount_options *opts;

	opts = kzalloc(sizeof(*opts), GFP_KERNEL);
	if (!opts)
		return -ENOMEM;
	if (fc->purpose == FS_CONTEXT_FOR_RECONFIGURE) {
		carryfs_owner(fc->root->d_sb, &opts->uid, &opts->gid);
	} else {
		/* Like vfat and exfat: the files belong to whoever mounts the volume. */
		opts->uid = current_fsuid();
		opts->gid = current_fsgid();
	}
	fc->fs_private = opts;
	fc->ops = &carryfs_context_ops;
	return 0;
}

/*
 * Boost the unmounting task while it evicts inodes and drops cached pages.
 */
static void carryfs_kill_sb(struct super_block *sb)
{
	bool boosted = carryfs_boost_caller();
	void *volume;

	carryfs_stop_timer(sb);
	volume = sb->s_fs_info;
	kill_block_super(sb);
	carryfs_free_volume(volume);
	if (boosted)
		carryfs_unboost_caller();
}

/* Unwritten data one mount may hold, in pages. */
#define CARRYFS_DIRTY_PAGES ((32UL << 20) >> PAGE_SHIFT)

/*
 * Give the mount a backing_dev_info of its own with a strict dirty limit, as
 * fuse_bdi_init() does. A writer then runs at the disk's speed, so little is
 * left unwritten when a copy ends or a user pulls the drive. Limiting the
 * disk's own would affect its other partitions.
 */
int carryfs_limit_dirty(struct super_block *sb)
{
	unsigned long ra_pages = sb->s_bdi->ra_pages, io_pages = sb->s_bdi->io_pages;
	/* Modules can set only whole percents of the dirty limit, itself 20% of memory. */
	unsigned long percent = DIV_ROUND_UP(CARRYFS_DIRTY_PAGES * 100, totalram_pages() / 5);
	int error;

	bdi_put(sb->s_bdi);
	sb->s_bdi = &noop_backing_dev_info;
	error = super_setup_bdi(sb);
	if (error)
		return error;
	sb->s_bdi->ra_pages = ra_pages;
	sb->s_bdi->io_pages = io_pages;
	sb->s_bdi->capabilities |= BDI_CAP_STRICTLIMIT;
	return bdi_set_max_ratio(sb->s_bdi, min(percent, 100UL));
}

/*
 * Commit open transactions this often, as the FUSE adapter does, to limit what
 * pulling the disk soon after a copy can lose.
 */
#define CARRYFS_COMMIT_INTERVAL HZ

struct carryfs_timer {
	struct delayed_work work;
	struct super_block *sb;
};

static void carryfs_timer_fn(struct work_struct *work)
{
	struct carryfs_timer *timer =
		container_of(to_delayed_work(work), struct carryfs_timer, work);

	carryfs_periodic_commit(timer->sb);
	schedule_delayed_work(&timer->work, CARRYFS_COMMIT_INTERVAL);
}

void *carryfs_timer_start(struct super_block *sb)
{
	struct carryfs_timer *timer = kzalloc(sizeof(*timer), GFP_KERNEL);

	if (!timer)
		return NULL;
	timer->sb = sb;
	INIT_DELAYED_WORK(&timer->work, carryfs_timer_fn);
	schedule_delayed_work(&timer->work, CARRYFS_COMMIT_INTERVAL);
	return timer;
}

void carryfs_timer_stop(void *timer)
{
	struct carryfs_timer *t = timer;

	if (!t)
		return;
	disable_delayed_work_sync(&t->work);
	kfree(t);
}

/* Inodes closed after writing whose writeback starts in one batch. */
#define CARRYFS_FLUSH_BATCH 64

/* Wait after a mount before its background check, and between attempts. */
#define CARRYFS_CHECK_DELAY HZ
#define CARRYFS_CHECK_RETRY (5 * HZ)

/*
 * Per-mount catalog prefetch, background check, and close-time writeback.
 */
struct carryfs_background {
	struct super_block *sb;
	struct work_struct prefetch;
	struct delayed_work check;
	struct kthread_work flush;
	spinlock_t lock;
	bool stopped;
	unsigned int count;
	struct inode *inodes[CARRYFS_FLUSH_BATCH];
};

static void carryfs_prefetch_fn(struct work_struct *work)
{
	struct carryfs_background *bg =
		container_of(work, struct carryfs_background, prefetch);

	carryfs_prefetch_catalog(bg->sb);
}

static void carryfs_check_fn(struct work_struct *work)
{
	struct carryfs_background *bg =
		container_of(to_delayed_work(work), struct carryfs_background, check);

	if (carryfs_background_check(bg->sb))
		queue_delayed_work(system_unbound_wq, &bg->check, CARRYFS_CHECK_RETRY);
}

/*
 * One close-time writeback thread serves all mounts. A dedicated thread
 * accepts a utilization clamp, avoiding low CPU frequency while writers
 * wait for it under the volume lock. Workqueue workers have no such clamp.
 */
static struct kthread_worker *carryfs_flush_worker;

/*
 * Start writeback of the queued inodes under one plug, so their writes merge.
 * Files closed during the wait form the next batch: the slower the disk, the
 * larger the batches.
 */
static void carryfs_flush_fn(struct kthread_work *work)
{
	struct carryfs_background *bg =
		container_of(work, struct carryfs_background, flush);
	struct inode *inodes[CARRYFS_FLUSH_BATCH];
	struct blk_plug plug;
	unsigned int count, i;

	for (;;) {
		spin_lock(&bg->lock);
		count = bg->count;
		memcpy(inodes, bg->inodes, count * sizeof(*inodes));
		bg->count = 0;
		spin_unlock(&bg->lock);
		if (!count)
			return;
		blk_start_plug(&plug);
		/* Errors stay on the mapping for a later fsync. */
		for (i = 0; i < count; i++)
			filemap_flush(inodes[i]->i_mapping);
		blk_finish_plug(&plug);
		for (i = 0; i < count; i++) {
			filemap_fdatawait_keep_errors(inodes[i]->i_mapping);
			iput(inodes[i]);
		}
	}
}

void *carryfs_background_new(struct super_block *sb)
{
	struct carryfs_background *bg = kzalloc(sizeof(*bg), GFP_KERNEL);

	if (!bg)
		return NULL;
	bg->sb = sb;
	INIT_WORK(&bg->prefetch, carryfs_prefetch_fn);
	INIT_DELAYED_WORK(&bg->check, carryfs_check_fn);
	kthread_init_work(&bg->flush, carryfs_flush_fn);
	spin_lock_init(&bg->lock);
	return bg;
}

void carryfs_prefetch_queue(void *background)
{
	struct carryfs_background *bg = background;

	queue_work(system_unbound_wq, &bg->prefetch);
}

void carryfs_check_queue(void *background)
{
	struct carryfs_background *bg = background;

	queue_delayed_work(system_unbound_wq, &bg->check, CARRYFS_CHECK_DELAY);
}

/* Asked throughout a long check, which must also let others run. */
bool carryfs_background_ending(void *background)
{
	struct carryfs_background *bg = background;

	cond_resched();
	return READ_ONCE(bg->stopped);
}

/* Before unmounting evicts inodes: the queue holds references. */
void carryfs_background_stop(void *background)
{
	struct carryfs_background *bg = background;

	if (!bg)
		return;
	spin_lock(&bg->lock);
	WRITE_ONCE(bg->stopped, true);
	spin_unlock(&bg->lock);
	cancel_work_sync(&bg->prefetch);
	disable_delayed_work_sync(&bg->check);
	kthread_flush_work(&bg->flush);
	/* Closes cannot queue more once stopped; drain what raced the stop. */
	carryfs_flush_fn(&bg->flush);
	kfree(bg);
}

/*
 * Wait for close-time writeback queued so far. It holds references to its
 * files, so one removed meanwhile frees its space only then.
 */
void carryfs_background_settle(struct super_block *sb)
{
	struct carryfs_background *bg = carryfs_volume_background(sb);

	if (bg)
		kthread_flush_work(&bg->flush);
}

/*
 * Queue writeback on the last close of a written file. The close does not
 * wait, but a later fsync can find the data already submitted.
 */
int carryfs_file_release(struct inode *inode, struct file *file)
{
	struct carryfs_background *bg = carryfs_volume_background(inode->i_sb);
	bool queued = false;

	if (!(file->f_mode & FMODE_WRITE) || !bg ||
	    !mapping_tagged(inode->i_mapping, PAGECACHE_TAG_DIRTY) || !igrab(inode))
		return 0;
	spin_lock(&bg->lock);
	if (!bg->stopped && bg->count < CARRYFS_FLUSH_BATCH) {
		bg->inodes[bg->count++] = inode;
		queued = true;
	}
	spin_unlock(&bg->lock);
	if (queued) {
		kthread_queue_work(carryfs_flush_worker, &bg->flush);
	} else {
		filemap_flush(inode->i_mapping);
		iput(inode);
	}
	return 0;
}

/* ext4, XFS, btrfs, f2fs, and exfat share this number and these flags. */
#define CARRYFS_IOC_SHUTDOWN		_IOR('X', 125, __u32)
#define CARRYFS_SHUTDOWN_DEFAULT	0	/* write everything first */
#define CARRYFS_SHUTDOWN_LOGFLUSH	1	/* commit, without dirty file data */
#define CARRYFS_SHUTDOWN_NOLOGFLUSH	2	/* drop what is not committed */

/*
 * Stop the volume until it is remounted, as if the machine had crashed.
 * fstests uses this to check what survives.
 */
long carryfs_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	struct super_block *sb = file_inode(file)->i_sb;
	__u32 mode;
	int err;

	if (cmd != CARRYFS_IOC_SHUTDOWN)
		return -ENOTTY;
	if (!capable(CAP_SYS_ADMIN))
		return -EPERM;
	if (get_user(mode, (__u32 __user *)arg))
		return -EFAULT;
	if (mode > CARRYFS_SHUTDOWN_NOLOGFLUSH)
		return -EINVAL;
	if (mode == CARRYFS_SHUTDOWN_DEFAULT) {
		down_read(&sb->s_umount);
		err = sync_filesystem(sb);
		up_read(&sb->s_umount);
		if (err)
			return err;
	}
	return carryfs_shutdown(sb, mode == CARRYFS_SHUTDOWN_LOGFLUSH);
}

static struct file_system_type carryfs_fs_type = {
	.owner		= THIS_MODULE,
	.name		= "carryfs",
	.init_fs_context = carryfs_init_fs_context,
	.parameters	= carryfs_param_spec,
	.kill_sb	= carryfs_kill_sb,
	.fs_flags	= FS_REQUIRES_DEV,
};
MODULE_ALIAS_FS("carryfs");

/*
 * Verify completed reads and record completed writes outside interrupt context.
 */
static struct workqueue_struct *carryfs_read_wq;

int carryfs_register(void)
{
	struct sched_attr boost = {
		.size = sizeof(boost),
		.sched_flags = SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_MIN,
		.sched_util_min = SCHED_CAPACITY_SCALE,
	};
	int error;

	carryfs_read_wq = alloc_workqueue("carryfs-io", WQ_MEM_RECLAIM | WQ_UNBOUND, 0);
	if (!carryfs_read_wq)
		return -ENOMEM;
	carryfs_flush_worker = kthread_create_worker(0, "carryfs-flush");
	if (IS_ERR(carryfs_flush_worker)) {
		error = PTR_ERR(carryfs_flush_worker);
		goto out_wq;
	}
	/* Before it first runs; older kernels start it on creation. */
	error = sched_setattr_nocheck(carryfs_flush_worker->task, &boost);
	if (error)
		pr_warn("carryfs: flush thread runs without a clock clamp: %d\n", error);
	wake_up_process(carryfs_flush_worker->task);
	error = register_filesystem(&carryfs_fs_type);
	if (error)
		goto out_worker;
	return 0;
out_worker:
	kthread_destroy_worker(carryfs_flush_worker);
out_wq:
	destroy_workqueue(carryfs_read_wq);
	return error;
}

void carryfs_unregister(void)
{
	unregister_filesystem(&carryfs_fs_type);
	kthread_destroy_worker(carryfs_flush_worker);
	destroy_workqueue(carryfs_read_wq);
}

/* A chain of data reads or writes in flight; its batch belongs to Rust. */
struct carryfs_read {
	struct work_struct work;
	void *batch;
	int status;
};

static void carryfs_read_work(struct work_struct *work)
{
	struct carryfs_read *read = container_of(work, struct carryfs_read, work);

	carryfs_read_done(read->batch, read->status);
	kfree(read);
}

static void carryfs_read_end_io(struct bio *bio)
{
	struct carryfs_read *read = bio->bi_private;

	read->status = blk_status_to_errno(bio->bi_status);
	bio_put(bio);
	queue_work(carryfs_read_wq, &read->work);
}

static void carryfs_write_work(struct work_struct *work)
{
	struct carryfs_read *write = container_of(work, struct carryfs_read, work);

	carryfs_write_done(write->batch, write->status);
	kfree(write);
}

/*
 * Submit the last bio in a write chain. Completion calls carryfs_write_done
 * on the I/O workqueue. Errors occur only before submission.
 */
int carryfs_submit_write(struct bio *bio, void *batch)
{
	struct carryfs_read *write = kmalloc(sizeof(*write), GFP_NOFS);

	if (!write)
		return -ENOMEM;
	INIT_WORK(&write->work, carryfs_write_work);
	write->batch = batch;
	bio->bi_private = write;
	bio->bi_end_io = carryfs_read_end_io;
	submit_bio(bio);
	return 0;
}

/*
 * Submit @bio, the last of a chain, and call carryfs_read_done(@batch) from
 * the read workqueue once the whole chain completes. Fails only before
 * submitting.
 */
int carryfs_submit_read(struct bio *bio, void *batch)
{
	struct carryfs_read *read = kmalloc(sizeof(*read), GFP_NOFS);

	if (!read)
		return -ENOMEM;
	INIT_WORK(&read->work, carryfs_read_work);
	read->batch = batch;
	bio->bi_private = read;
	bio->bi_end_io = carryfs_read_end_io;
	submit_bio(bio);
	return 0;
}

/* Block device geometry. */

bool carryfs_bdev_nonrot(struct super_block *sb)
{
#if LINUX_VERSION_CODE < KERNEL_VERSION(7, 2, 0)
	return bdev_nonrot(sb->s_bdev);
#else
	return !bdev_rot(sb->s_bdev);
#endif
}

u64 carryfs_bdev_bytes(struct super_block *sb)
{
	return bdev_nr_bytes(sb->s_bdev);
}

unsigned int carryfs_bdev_logical_block_size(struct super_block *sb)
{
	return bdev_logical_block_size(sb->s_bdev);
}

unsigned int carryfs_bdev_physical_block_size(struct super_block *sb)
{
	return bdev_physical_block_size(sb->s_bdev);
}

void carryfs_set_uuid(struct super_block *sb, const u8 *uuid)
{
	super_set_uuid(sb, uuid, 16);
}

void carryfs_statfs_fill(struct kstatfs *buf, u64 type, u64 bsize, u64 blocks, u64 bfree,
			 u64 bavail, u64 namelen, u32 fsid_low, u32 fsid_high)
{
	buf->f_type = type;
	buf->f_bsize = bsize;
	buf->f_frsize = bsize;
	buf->f_blocks = blocks;
	buf->f_bfree = bfree;
	buf->f_bavail = bavail;
	buf->f_namelen = namelen;
	buf->f_fsid.val[0] = fsid_low;
	buf->f_fsid.val[1] = fsid_high;
}

/* Metadata pages through the block device's buffer cache. */

struct buffer_head *carryfs_bread(struct super_block *sb, u64 block)
{
	return sb_bread(sb, block);
}

void carryfs_brelse(struct buffer_head *bh)
{
	brelse(bh);
}

/* @block if the buffer cache holds it uptodate, else NULL. */
struct buffer_head *carryfs_bread_cached(struct super_block *sb, u64 block)
{
	struct buffer_head *bh = sb_find_get_block(sb, block);

	if (bh && !buffer_uptodate(bh)) {
		brelse(bh);
		return NULL;
	}
	return bh;
}

/* Start reading those of @count blocks that are not cached, in one batch. */
void carryfs_readahead_blocks(struct super_block *sb, const u64 *blocks, unsigned int count)
{
	struct blk_plug plug;
	unsigned int i;

	blk_start_plug(&plug);
	for (i = 0; i < count; i++)
		sb_breadahead(sb, blocks[i]);
	blk_finish_plug(&plug);
}

const u8 *carryfs_bh_data(struct buffer_head *bh)
{
	return bh->b_data;
}

/* Set once a page passed its checksum and record validation. */
#define BH_Carryfs_Verified BH_PrivateStart

bool carryfs_bh_verified(struct buffer_head *bh)
{
	return test_bit(BH_Carryfs_Verified, &bh->b_state);
}

void carryfs_bh_set_verified(struct buffer_head *bh)
{
	set_bit(BH_Carryfs_Verified, &bh->b_state);
}

/*
 * Write pages[i] to blocks[i] and retain each buffer through status inspection.
 * The caller validated the pages, so mark cached copies verified.
 * Return 0 or a negative errno.
 */
int carryfs_write_blocks(struct super_block *sb, const u64 *blocks, const u8 *const *pages,
			 unsigned int count)
{
	struct buffer_head **buffers;
	struct blk_plug plug;
	unsigned int i;
	int error = 0;

	buffers = kcalloc(count, sizeof(*buffers), GFP_NOFS);
	if (!buffers)
		return -ENOMEM;
	blk_start_plug(&plug);
	for (i = 0; i < count; i++) {
		struct buffer_head *bh = sb_getblk(sb, blocks[i]);

		/* Keep the write result alive until the completion check. */
		buffers[i] = bh;
		lock_buffer(bh);
		memcpy(bh->b_data, pages[i], sb->s_blocksize);
		set_buffer_uptodate(bh);
		set_bit(BH_Carryfs_Verified, &bh->b_state);
		mark_buffer_dirty(bh);
		unlock_buffer(bh);
		write_dirty_buffer(bh, REQ_SYNC);
	}
	blk_finish_plug(&plug);
	for (i = 0; i < count; i++) {
		struct buffer_head *bh = buffers[i];

		wait_on_buffer(bh);
		if (buffer_write_io_error(bh) || !buffer_uptodate(bh))
			error = -EIO;
		brelse(bh);
	}
	kfree(buffers);
	return error;
}

/* The mapping's inode, referenced, if it has dirty pages; else NULL. */
struct inode *carryfs_grab_dirty(struct address_space *mapping)
{
	return mapping_tagged(mapping, PAGECACHE_TAG_DIRTY) ? igrab(mapping->host) : NULL;
}

/*
 * Write back @inodes, wait for them, and drop their references. Starting them
 * all under one plug lets the block layer merge their writes. Returns the
 * first error.
 */
int carryfs_write_inodes(struct inode *const *inodes, size_t count)
{
	struct blk_plug plug;
	int error = 0, status;
	size_t i;

	blk_start_plug(&plug);
	for (i = 0; i < count; i++) {
		status = filemap_fdatawrite(inodes[i]->i_mapping);
		if (!error)
			error = status;
		cond_resched();
	}
	blk_finish_plug(&plug);
	for (i = 0; i < count; i++) {
		status = filemap_fdatawait(inodes[i]->i_mapping);
		if (!error)
			error = status;
		iput(inodes[i]);
	}
	return error;
}

/*
 * A regular file's i_private holds the unit it last reserved, plus one,
 * so that writes into a unit already reserved skip the volume lock. Every
 * release of the file's reservations clears it before testing whether a
 * unit is busy; a write tests it after locking its folio, which makes the
 * unit busy. With a full barrier on each side, either the release sees
 * the locked folio and keeps the unit, or the write sees the cleared hint
 * and takes the lock.
 */
bool carryfs_reserved_hint(struct inode *inode, u64 unit)
{
	smp_mb();
	return (unsigned long)READ_ONCE(inode->i_private) == unit + 1;
}

void carryfs_set_reserved_hint(struct inode *inode, u64 unit)
{
	WRITE_ONCE(inode->i_private, (void *)(unsigned long)(unit + 1));
}

void carryfs_clear_reserved_hint(struct address_space *mapping)
{
	WRITE_ONCE(mapping->host->i_private, NULL);
	smp_mb();
}

/* A durable cache flush: earlier writes reach media before later ones. */
int carryfs_flush(struct super_block *sb)
{
	return blkdev_issue_flush(sb->s_bdev);
}

unsigned int carryfs_nofs_save(void)
{
	return memalloc_nofs_save();
}

void carryfs_nofs_restore(unsigned int flags)
{
	memalloc_nofs_restore(flags);
}

/* Inodes, dentries, and directory iteration. */

bool carryfs_inode_is_new(struct inode *inode)
{
	return inode_state_read_once(inode) & I_NEW;
}

void carryfs_i_size_write(struct inode *inode, loff_t size)
{
	i_size_write(inode, size);
}

/*
 * Prime dentries from readdir for later stat calls. Skip cached entries and
 * priming failures without failing the listing.
 * @known, if not NULL, is the entry's inode record as readdir read it.
 */
void carryfs_prime_dentry(struct dentry *parent, const char *name, int len, u64 ino,
			  umode_t type, const void *known)
{
	struct qstr qname = QSTR_INIT(name, len);
#if LINUX_VERSION_CODE < KERNEL_VERSION(7, 2, 0)
	DECLARE_WAIT_QUEUE_HEAD_ONSTACK(wq);
#endif
	struct dentry *dentry, *alias;
	struct inode *inode;

	/* Hashes with the filesystem's d_hash, then looks up. */
	dentry = try_lookup_noperm(&qname, parent);
	if (dentry) {
		if (!IS_ERR(dentry))
			dput(dentry);
		return;
	}
#if LINUX_VERSION_CODE < KERNEL_VERSION(7, 2, 0)
	dentry = d_alloc_parallel(parent, &qname, &wq);
#else
	/* 7.2 dropped the caller's wait queue. */
	dentry = d_alloc_parallel(parent, &qname);
#endif
	if (IS_ERR(dentry))
		return;
	if (!d_in_lookup(dentry))
		goto out;
	inode = carryfs_iget(parent->d_sb, ino, type, known);
	if (IS_ERR(inode)) {
		d_lookup_done(dentry);
		goto out;
	}
	alias = d_splice_alias(inode, dentry);
	d_lookup_done(dentry);
	if (alias && !IS_ERR(alias))
		dput(alias);
out:
	dput(dentry);
}

u64 carryfs_inode_query_iversion(struct inode *inode)
{
	return inode_query_iversion(inode);
}

bool carryfs_inode_eq_iversion(struct inode *inode, u64 version)
{
	return inode_eq_iversion(inode, version);
}

void carryfs_inode_inc_iversion(struct inode *dir)
{
	inode_inc_iversion(dir);
}

/*
 * vfs_rename() does nothing when source and target are one inode, so a
 * rename that only respells a name must find no target. The first attempt
 * hides a target spelled differently; if it was another file, ->rename
 * returns -ESTALE and the VFS retries with LOOKUP_REVAL, which hides nothing.
 */
bool carryfs_may_hide_target(unsigned int flags)
{
	return (flags & (LOOKUP_RENAME_TARGET | LOOKUP_REVAL)) == LOOKUP_RENAME_TARGET;
}

/*
 * Positive dentries stay valid, except a rename's source that is also its
 * target. A negative one stays valid while its directory is unchanged, so a
 * later case-insensitive create is seen, and never for creation, so the new
 * name keeps the caller's spelling. Only rename targets, which hold the
 * directory locked, can sleep here, so RCU path walks keep their fast path.
 */
int carryfs_revalidate(struct inode *dir, const struct qstr *name, struct dentry *dentry,
		       unsigned int flags)
{
	if (d_really_is_positive(dentry)) {
		/* The lookup holds one reference, and a rename's source another. */
		if (!carryfs_may_hide_target(flags) || d_count(dentry) < 2 ||
		    d_mountpoint(dentry) || !carryfs_respelled(dir, name))
			return 1;
		/* Dropped first, d_invalidate() leaves mounts below it alone. */
		d_drop(dentry);
		return 0;
	}
	if (flags & (LOOKUP_CREATE | LOOKUP_RENAME_TARGET))
		return 0;
	return inode_eq_iversion(dir, dentry->d_time);
}

  bool carryfs_dir_emit_dots(struct file *file, struct dir_context *ctx)
{
	return dir_emit_dots(file, ctx);
}

/* Block I/O. */

struct bio *carryfs_bio_alloc_read(struct super_block *sb, u64 sector, unsigned int pages)
{
	struct bio *bio = bio_alloc(sb->s_bdev, pages, REQ_OP_READ, GFP_NOIO);

	bio->bi_iter.bi_sector = sector;
	return bio;
}

struct bio *carryfs_bio_alloc_write(struct super_block *sb, u64 sector, unsigned int pages)
{
	struct bio *bio = bio_alloc(sb->s_bdev, pages, REQ_OP_WRITE, GFP_NOIO);

	bio->bi_iter.bi_sector = sector;
	return bio;
}

/* New data blocks may still sit in the block device's cache as metadata. */
void carryfs_clean_aliases(struct super_block *sb, u64 block, u64 count)
{
	clean_bdev_aliases(sb->s_bdev, block, count);
}

/*
 * Invalidate buffer-cache copies after bio writes, before small-file readers
 * can find stale data. Wait for reads in flight before invalidating their buffers.
 */
void carryfs_forget_blocks(struct super_block *sb, u64 block, u64 count)
{
	struct address_space *mapping = sb->s_bdev->bd_mapping;
	unsigned int shift = PAGE_SHIFT - sb->s_blocksize_bits;
	pgoff_t index = block >> shift, end = (block + count - 1) >> shift;
	struct folio_batch fbatch;
	unsigned int i;

	folio_batch_init(&fbatch);
	while (filemap_get_folios(mapping, &index, end, &fbatch)) {
		for (i = 0; i < folio_batch_count(&fbatch); i++) {
			struct folio *folio = fbatch.folios[i];
			struct buffer_head *head, *bh;

			/* A folio read without buffers would lend them its state. */
			folio_lock(folio);
			folio_clear_uptodate(folio);
			head = folio_buffers(folio);
			bh = head;
			while (bh) {
				if (bh->b_blocknr >= block && bh->b_blocknr < block + count) {
					lock_buffer(bh);
					clear_buffer_uptodate(bh);
					clear_bit(BH_Carryfs_Verified, &bh->b_state);
					unlock_buffer(bh);
				}
				bh = bh->b_this_page;
				if (bh == head)
					break;
			}
			folio_unlock(folio);
		}
		folio_batch_release(&fbatch);
		cond_resched();
	}
}

/*
 * Raise the caller's utilization clamp while it reads the catalog so
 * schedutil increases CPU frequency. Leave user-defined clamps and kernel
 * threads alone. Return true if raised; the caller must then restore the
 * default with carryfs_unboost_caller().
 */
bool carryfs_boost_caller(void)
{
#ifdef CONFIG_UCLAMP_TASK
	struct sched_attr attr = {
		.size = sizeof(attr),
		.sched_flags = SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_MIN,
		.sched_util_min = SCHED_CAPACITY_SCALE,
	};

	if ((current->flags & PF_KTHREAD) || current->uclamp_req[UCLAMP_MIN].user_defined)
		return false;
	return sched_setattr_nocheck(current, &attr) == 0;
#else
	return false;
#endif
}

void carryfs_unboost_caller(void)
{
#ifdef CONFIG_UCLAMP_TASK
	struct sched_attr attr = {
		.size = sizeof(attr),
		.sched_flags = SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_MIN,
		/* -1 resets the clamp to the default, not user-defined. */
		.sched_util_min = -1,
	};

	sched_setattr_nocheck(current, &attr);
#endif
}

/* A block plug for a batch of writes; NULL when out of memory. */
void *carryfs_plug_start(void)
{
	struct blk_plug *plug = kmalloc(sizeof(*plug), GFP_NOFS);

	if (plug)
		blk_start_plug(plug);
	return plug;
}

void carryfs_plug_finish(void *plug)
{
	if (plug) {
		blk_finish_plug(plug);
		kfree(plug);
	}
}

void carryfs_file_allow_direct(struct file *file)
{
	file->f_mode |= FMODE_CAN_ODIRECT;
}

/* Page cache. */

/*
 * The locked folio a buffered write of @len bytes at @pos fills, or an
 * ERR_PTR: a new one as large as the write and the mapping allow.
 */
struct folio *carryfs_write_folio(struct address_space *mapping, loff_t pos, size_t len)
{
	return __filemap_get_folio(mapping, pos >> PAGE_SHIFT, FGP_WRITEBEGIN | fgf_set_order(len),
				   mapping_gfp_mask(mapping));
}

bool carryfs_folio_uptodate(struct folio *folio)
{
	return folio_test_uptodate(folio);
}

void carryfs_folio_mark_uptodate(struct folio *folio)
{
	folio_mark_uptodate(folio);
}

/*
 * simple_write_end() from fs/libfs.c, which is not exported, except that a
 * short copy into a folio that was never read is refused: the VFS retries it.
 */
int carryfs_write_end(const struct kiocb *iocb, struct address_space *mapping, loff_t pos,
		      unsigned int len, unsigned int copied, struct folio *folio, void *fsdata)
{
	struct inode *inode = folio->mapping->host;
	loff_t last_pos = pos + copied;

	if (!folio_test_uptodate(folio)) {
		if (copied < len) {
			copied = 0;
			goto out;
		}
		folio_mark_uptodate(folio);
	}
	if (last_pos > inode->i_size)
		i_size_write(inode, last_pos);
	folio_mark_dirty(folio);
out:
	folio_unlock(folio);
	folio_put(folio);
	return copied;
}

/*
 * An uptodate folio of @mapping at @index, locked and referenced, or NULL
 * when the page cache has none.
 */
struct folio *carryfs_cached_folio(struct address_space *mapping, pgoff_t index)
{
	struct folio *folio = filemap_lock_folio(mapping, index);

	if (IS_ERR(folio))
		return NULL;
	if (!folio_test_uptodate(folio)) {
		folio_unlock(folio);
		folio_put(folio);
		return NULL;
	}
	return folio;
}

/*
 * Whether a folio of @mapping in [@first, @last] is dirty, or locked: a
 * write holds its folio locked from reserving space until dirtying it. With
 * @writeback, a folio under writeback counts too.
 */
bool carryfs_range_busy(struct address_space *mapping, pgoff_t first, pgoff_t last,
			bool writeback)
{
	XA_STATE(xas, &mapping->i_pages, first);
	struct folio *folio;
	bool busy = false;

	rcu_read_lock();
	xas_for_each(&xas, folio, last) {
		if (xas_retry(&xas, folio) || xa_is_value(folio))
			continue;
		if (folio_test_dirty(folio) || folio_test_locked(folio) ||
		    (writeback && folio_test_writeback(folio))) {
			busy = true;
			break;
		}
	}
	rcu_read_unlock();
	return busy;
}

/*
 * filemap_page_mkwrite() from mm/filemap.c, reserving space for the folio's
 * unit while it is locked, before a shared mapping dirties it. The shared
 * invalidate lock keeps a hole punch from dropping the folio once dirtied.
 */
static vm_fault_t carryfs_page_mkwrite(struct vm_fault *vmf)
{
	struct address_space *mapping = vmf->vma->vm_file->f_mapping;
	struct folio *folio = page_folio(vmf->page);
	vm_fault_t ret = VM_FAULT_LOCKED;
	int error;

	sb_start_pagefault(mapping->host->i_sb);
	file_update_time(vmf->vma->vm_file);
	filemap_invalidate_lock_shared(mapping);
	folio_lock(folio);
	if (folio->mapping != mapping) {
		folio_unlock(folio);
		ret = VM_FAULT_NOPAGE;
		goto out;
	}
	error = carryfs_reserve_folio(mapping->host, folio->index);
	if (error) {
		folio_unlock(folio);
		ret = vmf_error(error);
		goto out;
	}
	folio_mark_dirty(folio);
	folio_wait_stable(folio);
out:
	filemap_invalidate_unlock_shared(mapping);
	sb_end_pagefault(mapping->host->i_sb);
	return ret;
}

static const struct vm_operations_struct carryfs_file_vm_ops = {
	.fault = filemap_fault,
	.map_pages = filemap_map_pages,
	.page_mkwrite = carryfs_page_mkwrite,
};

int carryfs_file_mmap_prepare(struct vm_area_desc *desc)
{
	int error = generic_file_mmap_prepare(desc);

	if (!error)
		desc->vm_ops = &carryfs_file_vm_ops;
	return error;
}

void carryfs_folio_unlock_put(struct folio *folio)
{
	folio_unlock(folio);
	folio_put(folio);
}

void carryfs_folio_start_writeback(struct folio *folio)
{
	folio_start_writeback(folio);
	folio_unlock(folio);
}

void carryfs_folio_redirty(struct writeback_control *wbc, struct folio *folio)
{
	folio_redirty_for_writepage(wbc, folio);
}

bool carryfs_wbc_background(struct writeback_control *wbc)
{
	return wbc->for_background;
}

void carryfs_mapping_error(struct address_space *mapping, int error)
{
	mapping_set_error(mapping, error);
}

loff_t carryfs_i_size_read(struct inode *inode)
{
	return i_size_read(inode);
}

struct inode *carryfs_mapping_host(struct address_space *mapping)
{
	return mapping->host;
}

struct folio *carryfs_writeback_iter(struct address_space *mapping,
				     struct writeback_control *wbc, struct folio *folio,
				     int *error)
{
	return writeback_iter(mapping, wbc, folio, error);
}

struct inode *carryfs_folio_inode(struct folio *folio)
{
	return folio->mapping->host;
}

struct inode *carryfs_readahead_inode(struct readahead_control *rac)
{
	return rac->mapping->host;
}

u64 carryfs_readahead_index(struct readahead_control *rac)
{
	return readahead_index(rac);
}

u64 carryfs_readahead_count(struct readahead_control *rac)
{
	return readahead_count(rac);
}

struct folio *carryfs_readahead_folio(struct readahead_control *rac)
{
	return readahead_folio(rac);
}

/* Let @mapping use folios of orders 0 to @max. */
void carryfs_set_folio_orders(struct address_space *mapping, unsigned int max)
{
	mapping_set_folio_order_range(mapping, 0, max);
}

unsigned long carryfs_folio_nr_pages(struct folio *folio)
{
	return folio_nr_pages(folio);
}

/* Zero @folio from file position @pos, inside it, to its end. */
void carryfs_folio_zero_tail(struct folio *folio, loff_t pos)
{
	size_t from = offset_in_folio(folio, pos);

	folio_zero_range(folio, from, folio_size(folio) - from);
}

loff_t carryfs_folio_pos(struct folio *folio)
{
	return folio_pos(folio);
}

void *carryfs_kmap_local_folio(struct folio *folio, size_t offset)
{
	return kmap_local_folio(folio, offset);
}

void carryfs_kunmap_local(void *addr)
{
	kunmap_local(addr);
}

void *carryfs_page_address(struct page *page)
{
	return page_address(page);
}

/* Checksums: the kernel picks the fastest CRC32C for this CPU. */

u32 carryfs_crc32c(u32 crc, const void *data, size_t len)
{
	return crc32c(crc, data, len);
}

int carryfs_finish_tmpfile(struct file *file, struct inode *inode)
{
	/* d_tmpfile drops the initial link count, as for a newly created inode. */
	d_tmpfile(file, inode);
	return finish_open_simple(file, 0);
}

void carryfs_link(struct dentry *dentry, struct inode *inode, unsigned int nlink)
{
	set_nlink(inode, nlink);
	ihold(inode);
	d_instantiate(dentry, inode);
}

extern int carryfs_punch_hole(struct inode *inode, u64 offset, u64 length);
extern int carryfs_preallocate(struct inode *inode, u64 offset, u64 length, bool keep_size);

long carryfs_fallocate(struct file *file, int mode, loff_t offset, loff_t length)
{
	struct inode *inode = file_inode(file);
	struct address_space *mapping = inode->i_mapping;
	loff_t first, last;
	int error;

	if (mode != 0 && mode != FALLOC_FL_KEEP_SIZE &&
	    mode != (FALLOC_FL_KEEP_SIZE | FALLOC_FL_PUNCH_HOLE))
		return -EOPNOTSUPP;
	if (offset < 0 || length <= 0 || offset > LLONG_MAX - length)
		return -EINVAL;
	inode_lock(inode);
	filemap_invalidate_lock(mapping);
	first = round_down(offset, 65536);
	last = offset + length;
	if (offset >= last) {
		error = 0;
		goto out;
	}
	/* Growth must respect RLIMIT_FSIZE and the volume's maximum file size. */
	if (!(mode & FALLOC_FL_KEEP_SIZE) && last > i_size_read(inode)) {
		error = inode_newsize_ok(inode, last);
		if (error)
			goto out;
	}
	/* Flush before invalidating, including the preserved boundary bytes. */
	error = filemap_write_and_wait_range(mapping, first, LLONG_MAX);
	if (error)
		goto out;
	if (!(mode & FALLOC_FL_PUNCH_HOLE)) {
		error = carryfs_preallocate(inode, offset, length, mode & FALLOC_FL_KEEP_SIZE);
		if (error == -ENOSPC) {
			carryfs_background_settle(inode->i_sb);
			error = carryfs_preallocate(inode, offset, length,
						    mode & FALLOC_FL_KEEP_SIZE);
		}
		goto out;
	}
	last = min_t(loff_t, last, i_size_read(inode));
	if (first < last) {
		last = round_up((u64)last, 65536ULL) - 1;
		unmap_mapping_range(mapping, first, 0, 0);
		truncate_inode_pages_range(mapping, first, last);
	}
	error = carryfs_punch_hole(inode, offset, length);
out:
	filemap_invalidate_unlock(mapping);
	inode_unlock(inode);
	return error;
}
