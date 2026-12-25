/**
 * @file block.h
 * @brief the block FTL's C-visible surface
 * @author Gijun Oh
 * @version 0.1
 * @date 2021-09-22
 */
#ifndef BLOCK_H
#define BLOCK_H

#include <stdint.h>

#include "flash.h"

/**
 * @brief the block FTL's extra ioctl commands, issued through `flash->f_op`
 */
enum {
	BLOCK_FTL_IOCTL_TRIM = 0,
};

/*
 * The block FTL is Rust owned. `struct block_ftl` and its mapping tables are
 * private Rust types in `src/ftl/block/mod.rs`, and no C caller reads them by
 * offset. `ffi_block_ftl_module_init` allocates the FTL and hands it back
 * through `flash->f_private`. C reaches the open, read, write, ioctl and close
 * hooks through `flash->f_op`.
 */
#ifdef __cplusplus
extern "C" {
#endif

int ffi_block_ftl_module_init(struct flash_device *, uint64_t flags);
int ffi_block_ftl_module_exit(struct flash_device *);

#ifdef __cplusplus
}
#endif

#endif
