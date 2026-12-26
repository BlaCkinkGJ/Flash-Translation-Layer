/**
 * @file module.h
 * @brief creation and deletion of the module's interface
 * @author Gijun Oh
 * @version 0.2
 * @date 2021-09-22
 */
#ifndef MODULE_H
#define MODULE_H

#ifdef __cplusplus
extern "C" {
#endif

#include <stdint.h>

#include "flash.h"

enum {
	PAGE_FTL_MODULE = 0 /**< page FTL number */,
	BLOCK_FTL_MODULE = 1 /**< block FTL number */,
	RAMDISK_MODULE = 0 /**< select the ramdisk module */,
	BLUEDBM_MODULE /**< select the bluedbm module */,
	ZONE_MODULE /**< select the zone module */,
	RASPBERRY_MODULE /**< select the raspberry module */,
	FILE_MODULE /**< select the file-backed module */,
};

enum {
	BLOCK_FTL_IOCTL_TRIM = 0 /**< merge every active block FTL log block */,
};

/*
 * Task 16: `src/ffi_module.rs` owns the C entry points and `src/module.rs`
 * holds the native submodule table. The pair below is the whole C surface of
 * the module layer.
 */
int ffi_module_init(const int modnum, struct flash_device **, uint64_t flags);
int ffi_module_exit(struct flash_device *);

#ifdef __cplusplus
}
#endif
#endif
