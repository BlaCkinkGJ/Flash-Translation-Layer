pub(super) struct Layout {
    pub(super) user_segments: usize,
    pub(super) checkpoint_slots: [usize; 2],
    pub(super) slot_segments: usize,
    pub(super) journal_segment: usize,
}

pub(super) fn slot_location(
    slot_start: usize,
    slot_segments: usize,
    pages_per_segment: usize,
    index: usize,
) -> Option<(usize, usize)> {
    let pages = slot_segments.checked_mul(pages_per_segment)?;
    if index >= pages {
        return None;
    }
    Some((
        slot_start + index / pages_per_segment,
        index % pages_per_segment,
    ))
}

pub(super) fn checkpoint_pages(
    user_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> Option<usize> {
    let entries = user_segments
        .checked_mul(pages_per_segment)?
        .checked_add(1)?;
    let body_bytes = entries
        .checked_mul(4)?
        .checked_add(user_segments.checked_mul(4)?)?;
    Some(1 + body_bytes.div_ceil(page_size))
}

fn layout_fits(
    total_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
    slot_segments: usize,
) -> Option<bool> {
    let reserved = slot_segments.checked_mul(2)?.checked_add(1)?;
    let Some(user_segments) = total_segments.checked_sub(reserved) else {
        return Some(false);
    };
    if user_segments == 0 {
        return Some(false);
    }
    let needed = checkpoint_pages(user_segments, pages_per_segment, page_size)?;
    Some(needed <= slot_segments.checked_mul(pages_per_segment)?)
}

fn find_slot_segments(
    total_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
    low: usize,
    high: usize,
) -> Option<usize> {
    if low >= high {
        return Some(low);
    }
    let mid = low + (high - low) / 2;
    let (next_low, next_high) = if layout_fits(total_segments, pages_per_segment, page_size, mid)? {
        (low, mid)
    } else {
        (mid + 1, high)
    };
    find_slot_segments(
        total_segments,
        pages_per_segment,
        page_size,
        next_low,
        next_high,
    )
}

pub(super) fn layout_for(
    total_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> Option<Layout> {
    if total_segments < 4 || pages_per_segment == 0 || page_size == 0 {
        return None;
    }
    let high = (total_segments - 2) / 2;
    if !layout_fits(total_segments, pages_per_segment, page_size, high)? {
        return None;
    }
    let slot_segments = find_slot_segments(total_segments, pages_per_segment, page_size, 1, high)?;
    let reserved = slot_segments.checked_mul(2)?.checked_add(1)?;
    let user_segments = total_segments.checked_sub(reserved)?;
    let checkpoint_slots = [user_segments, user_segments + slot_segments];
    Some(Layout {
        user_segments,
        checkpoint_slots,
        slot_segments,
        journal_segment: user_segments + slot_segments * 2,
    })
}

pub(super) fn reserved_segments(
    total_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> Option<usize> {
    let layout = layout_for(total_segments, pages_per_segment, page_size)?;
    Some(total_segments - layout.user_segments)
}
