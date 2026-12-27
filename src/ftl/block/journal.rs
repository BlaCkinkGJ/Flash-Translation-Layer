//! On-device journal and checkpoint slots for the block FTL.
//!
//! The last `2 * slot_segments + 1` device segments are reserved: two
//! alternating checkpoint slots followed by one append-only journal segment.
//! The block map, log blocks, segment roles and quarantine bits recover from the
//! newest valid checkpoint plus the complete journal prefix after it. A clean
//! close compacts the journal into a checkpoint and erases the journal.
//!
//! The `no-journal` feature replaces every entry point with a no-op that
//! reserves no segments and leaves recovery empty.

/// Geometry of the reserved journal and checkpoint area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    /// Number of user-visible device segments before the reserved area.
    pub(crate) user_segments: usize,
    /// Starting segment of each alternating checkpoint slot.
    pub(crate) checkpoint_slots: [usize; 2],
    /// Segments backing each checkpoint slot.
    pub(crate) slot_segments: usize,
    /// Segment holding the append-only journal.
    pub(crate) journal_segment: usize,
}

/// Persistent journal cursor and checkpoint slot state.
#[derive(Debug)]
// With no-journal no state is constructed, so these fields stay unread.
#[cfg_attr(feature = "no-journal", allow(dead_code))]
pub(crate) struct JournalState {
    /// Starting segment of each alternating checkpoint slot.
    pub(crate) checkpoint_slots: [usize; 2],
    /// Segments backing each checkpoint slot.
    pub(crate) slot_segments: usize,
    /// Segment holding the append-only journal.
    pub(crate) journal_segment: usize,
    /// Checkpoint slot currently holding the newest durable state.
    pub(crate) active_slot: Option<usize>,
    /// Generation written in the active checkpoint.
    pub(crate) generation: u64,
    /// Last journal sequence made durable.
    pub(crate) last_seq: u64,
    /// Next journal page to program.
    pub(crate) next_page: usize,
    /// Records exist that the active checkpoint does not cover.
    pub(crate) dirty: bool,
    /// A journal or checkpoint write failed, so mutation must stop.
    pub(crate) broken: bool,
}

#[cfg(not(feature = "no-journal"))]
mod engine;
#[cfg(all(test, not(feature = "no-journal")))]
pub(crate) use engine::total_segments_for_user;
#[cfg(not(feature = "no-journal"))]
pub(crate) use engine::{
    append_erase_done, append_log_activate, append_log_claim, append_log_commit,
    append_merge_begin, append_merge_commit, append_quarantine, compact, flush_device, layout_for,
    recover,
};

#[cfg(feature = "no-journal")]
mod noop;
#[cfg(all(test, feature = "no-journal"))]
pub(crate) use noop::total_segments_for_user;
#[cfg(feature = "no-journal")]
pub(crate) use noop::{
    append_erase_done, append_log_activate, append_log_claim, append_log_commit,
    append_merge_begin, append_merge_commit, append_quarantine, compact, flush_device, layout_for,
    recover,
};
