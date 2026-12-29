//! D3D12 placement alignment, resource eligibility and growth of the heap pools.
use crate::win_com::d3d12::D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT;

/// Maximum block size for placed `DEFAULT` VRAM heaps.
pub const DEFAULT_HEAP_BLOCK_SIZE: u64 = 4 * 1024 * 1024;
pub(crate) const PLACED_MAX_RESOURCE_SIZE: u64 = DEFAULT_HEAP_BLOCK_SIZE / 2;

/// Rounds `offset` up to the next multiple of `align` (treating `align <= 1` as `1`), supporting
/// both power-of-two and non-power-of-two alignments without overflowing `u64`.
#[inline]
pub(crate) const fn align_up(offset: u64, align: u64) -> Option<u64> {
    if align <= 1 {
        return Some(offset);
    }
    if align.is_power_of_two() {
        let Some(v) = offset.checked_add(align - 1) else {
            return None;
        };
        Some(v & !(align - 1))
    } else {
        let rem = offset % align;
        if rem == 0 {
            Some(offset)
        } else {
            offset.checked_add(align - rem)
        }
    }
}

/// Returns `true` when a `DEFAULT` resource with `size_in_bytes` and `alignment` fits inside a
/// 64 KiB-aligned 4 MiB placed block; larger or 4 MiB-aligned MSAA resources fall back to
/// `CreateCommittedResource`.
#[inline]
pub(crate) const fn can_place_in_default_block(size_in_bytes: u64, alignment: u64) -> bool {
    size_in_bytes > 0
        && size_in_bytes <= PLACED_MAX_RESOURCE_SIZE
        && alignment <= (D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64)
}

// Each heap class starts independently. A UI with just glyphs and a few uniforms
// shouldn't pay for three full blocks. Grow geometrically as the pool fills.
pub(super) fn block_size(blocks: usize, required: u64) -> u64 {
    let base = DEFAULT_HEAP_BLOCK_SIZE >> 2usize.saturating_sub(blocks);
    base.max(required.next_power_of_two())
}
