/**
 * @file block.h
 * @brief the block FTL's ioctl commands
 * @author Gijun Oh
 * @version 0.4
 * @date 2021-09-22
 */
#ifndef BLOCK_H
#define BLOCK_H

#include "flash.h"

#ifdef __cplusplus
extern "C" {
#endif

/**
 * @brief the block FTL's extra ioctl commands, issued through `flash->f_op`
 */
enum {
	BLOCK_FTL_IOCTL_TRIM = 0,
};

#ifdef __cplusplus
}
#endif

#endif
