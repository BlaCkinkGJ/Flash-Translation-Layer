/**
 * @file bluedbm.h
 * @brief bluedbm module's header file
 * @author Gijun Oh
 * @version 0.2
 * @date 2021-10-20
 */
#ifndef BLUEDBM_H
#define BLUEDBM_H

#include <stdint.h>

#include "device.h"

/*
 * The BlueDBM backend is Rust (`src/device/bluedbm.rs`). `bluedbm.c` is gone.
 * The two `ffi_` entry points below are what `src/device/mod.rs` installs, and
 * the backend reaches libmemio through that module's hand-written binding.
 */
#ifdef __cplusplus
extern "C" {
#endif

int ffi_bluedbm_device_init(struct device *, uint64_t flags);
int ffi_bluedbm_device_exit(struct device *);

#ifdef __cplusplus
}
#endif

#endif
