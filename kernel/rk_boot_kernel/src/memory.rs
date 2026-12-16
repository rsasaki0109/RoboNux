//! Phase B: physical memory map + a bump frame allocator.

use bootloader_api::info::{MemoryRegion, MemoryRegionKind, MemoryRegions};
use core::fmt::Write;
use x86_64::{
    structures::paging::{FrameAllocator, PhysFrame, Size4KiB},
    PhysAddr,
};

pub const FRAME: u64 = 4096;

fn kind_str(k: MemoryRegionKind) -> &'static str {
    match k {
        MemoryRegionKind::Usable => "usable",
        MemoryRegionKind::Bootloader => "bootloader",
        MemoryRegionKind::UnknownUefi(_) => "uefi-reserved",
        MemoryRegionKind::UnknownBios(_) => "bios-reserved",
        _ => "other",
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub struct Summary {
    pub usable_regions: usize,
    pub usable_bytes: u64,
    pub usable_frames: u64,
    pub reserved_bytes: u64,
    pub highest: u64,
}

/// Print every region and return a summary. Also validates basic invariants
/// (start < end, sorted, non-overlapping) and returns Err with a message if violated.
pub fn dump(out: &mut impl Write, regions: &[MemoryRegion]) -> Result<Summary, &'static str> {
    let mut s = Summary::default();
    let mut prev_end = 0u64;
    let _ = writeln!(out, "memory map: {} regions", regions.len());
    for (i, r) in regions.iter().enumerate() {
        if r.start >= r.end {
            return Err("region with start >= end");
        }
        if r.start < prev_end {
            return Err("regions overlap or are unsorted");
        }
        prev_end = r.end;
        let len = r.end - r.start;
        let _ = writeln!(
            out,
            "  [{:2}] {:#012x}-{:#012x} {:>9} KiB  {}",
            i, r.start, r.end, len / 1024, kind_str(r.kind)
        );
        if r.kind == MemoryRegionKind::Usable {
            s.usable_regions += 1;
            s.usable_bytes += len;
            s.usable_frames += usable_frames_in(r);
        } else {
            s.reserved_bytes += len;
        }
        s.highest = s.highest.max(r.end);
    }
    let _ = writeln!(
        out,
        "summary: usable {} MiB in {} regions ({} frames of 4 KiB), reserved {} KiB, highest {:#x}",
        s.usable_bytes / (1024 * 1024),
        s.usable_regions,
        s.usable_frames,
        s.reserved_bytes / 1024,
        s.highest
    );
    Ok(s)
}

fn align_up(x: u64, a: u64) -> u64 {
    (x + a - 1) & !(a - 1)
}

/// Whole 4 KiB frames inside a region. Frame 0 is never handed out (null-pointer page).
fn usable_frames_in(r: &MemoryRegion) -> u64 {
    let start = align_up(r.start.max(FRAME), FRAME);
    let end = r.end & !(FRAME - 1);
    end.saturating_sub(start) / FRAME
}

/// Hands out usable 4 KiB frames in ascending order, never reusing one. No free().
pub struct BumpFrameAllocator {
    regions: &'static MemoryRegions,
    region: usize,
    next: u64,
    pub allocated: u64,
}

impl BumpFrameAllocator {
    pub fn new(regions: &'static MemoryRegions) -> Self {
        Self { regions, region: 0, next: 0, allocated: 0 }
    }
}

unsafe impl FrameAllocator<Size4KiB> for BumpFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame<Size4KiB>> {
        while self.region < self.regions.len() {
            let r = &self.regions[self.region];
            if r.kind == MemoryRegionKind::Usable {
                let start = align_up(r.start.max(FRAME), FRAME);
                let addr = self.next.max(start);
                if addr + FRAME <= r.end {
                    self.next = addr + FRAME;
                    self.allocated += 1;
                    return Some(PhysFrame::containing_address(PhysAddr::new(addr)));
                }
            }
            self.region += 1;
        }
        None
    }
}

/// Is [addr, addr+len) entirely inside one usable region?
pub fn in_usable(regions: &[MemoryRegion], addr: u64, len: u64) -> bool {
    regions
        .iter()
        .any(|r| r.kind == MemoryRegionKind::Usable && addr >= r.start && addr + len <= r.end)
}

/// Does any usable region overlap [addr, addr+len)?
pub fn overlaps_usable(regions: &[MemoryRegion], addr: u64, len: u64) -> bool {
    regions
        .iter()
        .any(|r| r.kind == MemoryRegionKind::Usable && addr < r.end && r.start < addr + len)
}
