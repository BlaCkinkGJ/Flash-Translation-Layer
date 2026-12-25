/**
 * @file raspberry.h
 * @brief raspberry's header file
 * @author Gijun Oh
 * @date 2023-05-29
 */
#ifndef RASPBERRY_H
#define RASPBERRY_H

#include <stdint.h>

#include "device.h"

/*
 * Task 14 cutover: `device/raspberry/raspberry.c` and its `struct raspberry`
 * are gone. `src/device/raspberry.rs` keeps its own state. The init and exit
 * routines below are what the device module installs.
 */
#ifdef __cplusplus
extern "C" {
#endif

int ffi_raspberry_device_init(struct device *, uint64_t flags);
int ffi_raspberry_device_exit(struct device *);

#ifdef __cplusplus
}
#endif

#endif
