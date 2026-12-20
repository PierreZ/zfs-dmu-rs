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
#include <sys/txg.h>
#include <sys/dmu.h>
#include <sys/zap.h>
#include <sys/dsl_destroy.h>
#include <sys/dsl_dataset.h>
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
