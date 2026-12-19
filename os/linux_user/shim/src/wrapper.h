/*
 * How the libraries' headers are configured: zstd's static-linking API - the
 * ZSTD_initStatic*Ctx() compress.rs runs in memory of its own.
 */
#define ZSTD_STATIC_LINKING_ONLY	1

#include <lz4.h>
#include <lz4hc.h>
#include <zlib.h>
#include <zstd.h>
#include <zstd_errors.h>

#include <errno.h>

#include <linux/blkzoned.h>
