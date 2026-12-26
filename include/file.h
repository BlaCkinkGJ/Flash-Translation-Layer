/**
 * @file file.h
 * @brief file-backed device module header
 * @author Gijun Oh
 * @version 0.1
 * @date 2026-12-25
 */
#ifndef FILE_H
#define FILE_H

#include <stdint.h>

#include "device.h"

/*
 * The file-backed persistent device is Rust (`src/device/file.rs`). The two
 * `ffi_` entry points below install and release the backend. `open` takes the
 * backing file path as its name.
 */
#ifdef __cplusplus
extern "C" {
#endif

int ffi_file_device_init(struct device *, uint64_t flags);
int ffi_file_device_exit(struct device *);

#ifdef __cplusplus
}
#endif

#endif
