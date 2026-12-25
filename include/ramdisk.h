/**
 * @file ramdisk.h
 * @brief ramdisk's header file
 * @author Gijun Oh
 * @version 0.2
 * @date 2021-10-03
 */
#ifndef RAMDISK_H
#define RAMDISK_H

#include <stdint.h>

#include "device.h"

/*
 * Task 16a: `device/ramdisk/ramdisk.c` and its `struct ramdisk` are gone.
 * `src/device/ramdisk.rs` keeps its own state. The init and exit routines below
 * are what the device module installs.
 */
#ifdef __cplusplus
extern "C" {
#endif

int ffi_ramdisk_device_init(struct device *, uint64_t flags);
int ffi_ramdisk_device_exit(struct device *);

#ifdef __cplusplus
}
#endif

#endif
