/*
 * Everything the bindings need from OpenZFS.
 *
 * These are the *libzpool* headers: libzpool is the DMU/SPA/ZAP kernel code
 * compiled for userspace (it is what ztest, zdb and zhack run on). The order
 * matters: zfs_context.h must come first, it sets up the userspace emulation
 * of the kernel primitives every other header relies on.
 */
#define _GNU_SOURCE
#define _LARGEFILE64_SOURCE

#include <sys/zfs_context.h>
#include <sys/fs/zfs.h>
#include <sys/spa.h>
#include <sys/vdev.h>
#include <sys/vdev_raidz.h>
#include <sys/vdev_removal.h>
#include <sys/spa_checkpoint.h>
#include <sys/txg.h>
#include <sys/dmu.h>
#include <sys/dnode.h>
#include <sys/brt.h>
#include <sys/zfeature.h>
#include <sys/zap.h>
#include <sys/sa.h>
#include <sys/dsl_destroy.h>
#include <sys/dsl_dataset.h>
#include <sys/dsl_dir.h>
#include <sys/dsl_crypt.h>
#include <sys/dsl_pool.h>
#include <sys/dmu_traverse.h>
#include <libnvpair.h>
#include <libzutil.h>
#include <zfs_namecheck.h>
#include <zfeature_common.h>
#include <sys/dsl_prop.h>
#include <zfs_prop.h>
#include <sys/metaslab.h>
#include <sys/ddt.h>
#include <sys/zfs_file.h>
#include <sys/zil.h>
#include <sys/dmu_send.h>
/*
 * dmu_replay_record_t (a send stream record) is defined in sys/zfs_ioctl.h,
 * which is not installed. We only pass records through as bytes, so an
 * incomplete type is enough.
 */
typedef struct dmu_replay_record dmu_replay_record_t;
#include <sys/dmu_recv.h>
