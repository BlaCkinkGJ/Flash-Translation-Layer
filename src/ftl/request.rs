//! Native page FTL request passed to the read, write and collection paths.
//!
//! [`PageRequest`] borrows the payload slice instead of carrying a raw data
//! pointer and a C callback. The flash boundary turns caller buffers into
//! page requests before calling the FTL.

use crate::device::DeviceDirection;

/// One native FTL request: direction, starting byte offset and borrowed
/// payload.
pub struct PageRequest<'a> {
    direction: Option<DeviceDirection>,
    sector: usize,
    data: Option<&'a mut [u8]>,
    data_len: usize,
}

impl<'a> PageRequest<'a> {
    /// Build a request over `data`.
    #[must_use]
    pub fn new(direction: DeviceDirection, sector: usize, data: &'a mut [u8]) -> Self {
        Self {
            direction: Some(direction),
            sector,
            data_len: data.len(),
            data: Some(data),
        }
    }

    /// Build a request from optional parts. Tests and the erase request use
    /// this to model a request without a payload.
    #[must_use]
    pub(crate) fn from_parts(
        direction: Option<DeviceDirection>,
        sector: usize,
        data: Option<&'a mut [u8]>,
        data_len: usize,
    ) -> Self {
        debug_assert!(data.as_ref().is_none_or(|slice| slice.len() == data_len));
        Self {
            direction,
            sector,
            data,
            data_len,
        }
    }

    /// An erase request for the collection path.
    #[must_use]
    pub(crate) fn erase() -> Self {
        Self::from_parts(Some(DeviceDirection::Erase), 0, None, 0)
    }

    /// The request direction, or `None` for an invalid request.
    #[must_use]
    pub fn direction(&self) -> Option<DeviceDirection> {
        self.direction
    }

    /// Starting byte offset in the device.
    #[must_use]
    pub fn sector(&self) -> usize {
        self.sector
    }

    /// Payload length in bytes.
    #[must_use]
    pub fn data_len(&self) -> usize {
        self.data_len
    }

    /// Whether a payload buffer is present.
    #[must_use]
    pub fn has_data(&self) -> bool {
        self.data.is_some()
    }

    /// Borrow the payload buffer, or `None` when the request has no payload.
    pub fn data_mut(&mut self) -> Option<&mut [u8]> {
        self.data.as_deref_mut()
    }
}
