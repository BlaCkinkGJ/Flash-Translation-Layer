//! Page-mapping FTL implementation.
//!
//! [`core`] owns lifecycle, journal recovery, request dispatch and the device
//! flush operation. [`read`], [`write`](mod@write), [`gc`] and [`map`] hold
//! the data path and the L2P table. [`interface`] adapts the generic FTL trait
//! to the module registry.

pub mod cache;
pub mod core;
pub mod gc;
pub mod interface;
pub mod map;
pub mod read;
pub mod write;
