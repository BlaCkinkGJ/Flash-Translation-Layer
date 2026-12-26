/**
 * @file page.h
 * @brief the page FTL's ioctl commands
 * @author Gijun Oh
 * @version 0.4
 * @date 2021-09-22
 */
#ifndef PAGE_H
#define PAGE_H

#include "flash.h"

#ifdef __cplusplus
extern "C" {
#endif

/**
 * @brief the page FTL's extra ioctl commands, issued through `flash->f_op`
 */
enum {
	PAGE_FTL_IOCTL_TRIM = 0,
};

#ifdef __cplusplus
}
#endif

#endif
