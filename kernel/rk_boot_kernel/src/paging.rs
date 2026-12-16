//! Phase C: our own page-table hierarchy, page-fault handling, and self-tests.
//!
//! Layout of the test window (one otherwise-unused top-level PML4 slot in the upper half):
//!
//! ```text
//! base + 0x00000  RW page       mapped up front, backed by a known frame
//! base + 0x01000  guard page    never mapped: touching it must fault (final test)
//! base + 0x10000  demand area   DEMAND_PAGES pages, mapped by the #PF handler on first touch
//! base + 0x20000  RO page       mapped read-only; a write faults, the handler upgrades it
//! ```

use crate::memory::BumpFrameAllocator;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use x86_64::{
    registers::control::Cr3,
    structures::paging::{
        mapper::TranslateResult, FrameAllocator, Mapper, OffsetPageTable, Page, PageTable,
        PageTableFlags as F, PhysFrame, Size4KiB, Translate,
    },
    PhysAddr, VirtAddr,
};

pub const RW_OFF: u64 = 0x0000;
pub const GUARD_OFF: u64 = 0x1000;
pub const DEMAND_OFF: u64 = 0x10000;
pub const DEMAND_PAGES: u64 = 4;
pub const RO_OFF: u64 = 0x20000;

pub struct Paging {
    pub mapper: OffsetPageTable<'static>,
    pub frames: BumpFrameAllocator,
}

pub static PAGING: spin::Mutex<Option<Paging>> = spin::Mutex::new(None);
pub static BASE: AtomicU64 = AtomicU64::new(0);
pub static DEMAND_FAULTS: AtomicU64 = AtomicU64::new(0);
pub static RO_FAULT_OK: AtomicBool = AtomicBool::new(false);
pub static EXPECT_GUARD: AtomicBool = AtomicBool::new(false);

/// Copy the bootloader's PML4 into a fresh frame and load it into CR3.
/// Returns (old, new) PML4 frames.
pub fn switch_to_own_pml4(phys_off: u64, frames: &mut BumpFrameAllocator) -> Option<(PhysFrame, PhysFrame)> {
    let (old, flags) = Cr3::read();
    let new = frames.allocate_frame()?;
    unsafe {
        let src = &*((phys_off + old.start_address().as_u64()) as *const PageTable);
        let dst = &mut *((phys_off + new.start_address().as_u64()) as *mut PageTable);
        dst.zero();
        for (i, e) in src.iter().enumerate() {
            dst[i] = e.clone();
        }
        Cr3::write(new, flags);
    }
    Some((old, new))
}

/// # Safety
/// `phys_off` must be the offset at which all physical memory is mapped, and CR3 must hold a
/// valid PML4.
pub unsafe fn active_mapper(phys_off: u64) -> OffsetPageTable<'static> {
    let (l4, _) = Cr3::read();
    let t = &mut *((phys_off + l4.start_address().as_u64()) as *mut PageTable);
    OffsetPageTable::new(t, VirtAddr::new(phys_off))
}

/// First unused PML4 slot in the upper (kernel) half, as a canonical base address.
pub fn free_upper_slot(mapper: &mut OffsetPageTable<'static>) -> Option<u64> {
    let l4 = mapper.level_4_table();
    (256..512).find(|&i| l4[i].is_unused()).map(|i| {
        let a = (i as u64) << 39;
        a | 0xFFFF_0000_0000_0000 // sign-extend bit 47
    })
}

pub fn map(p: &mut Paging, virt: u64, frame: PhysFrame, flags: F) -> Result<(), &'static str> {
    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(virt));
    unsafe { p.mapper.map_to(page, frame, flags, &mut p.frames) }
        .map_err(|_| "map_to failed")?
        .flush();
    Ok(())
}

/// Print how the hardware walks the tables for `virt`.
pub fn walk(out: &mut impl Write, phys_off: u64, label: &str, virt: u64) {
    let v = VirtAddr::new(virt);
    let idx = [
        u16::from(v.p4_index()),
        u16::from(v.p3_index()),
        u16::from(v.p2_index()),
        u16::from(v.p1_index()),
    ];
    let _ = write!(out, "  {label:<14} {virt:#018x}: ");
    let (mut table, _) = Cr3::read();
    let mut tphys = table.start_address().as_u64();
    for (lvl, &i) in idx.iter().enumerate() {
        let t = unsafe { &*((phys_off + tphys) as *const PageTable) };
        let e = &t[i as usize];
        let _ = write!(out, "L{}[{}]", 4 - lvl, i);
        if e.is_unused() || !e.flags().contains(F::PRESENT) {
            let _ = writeln!(out, " -> not present");
            return;
        }
        let f = e.flags();
        let size = match lvl {
            1 if f.contains(F::HUGE_PAGE) => Some((1u64 << 30, "1GiB")),
            2 if f.contains(F::HUGE_PAGE) => Some((1u64 << 21, "2MiB")),
            3 => Some((1u64 << 12, "4KiB")),
            _ => None,
        };
        if let Some((sz, name)) = size {
            let phys = e.addr().as_u64() + (virt & (sz - 1));
            let _ = writeln!(
                out,
                " => phys {:#x} ({} page, {}{})",
                phys,
                name,
                if f.contains(F::WRITABLE) { "rw" } else { "ro" },
                if f.contains(F::USER_ACCESSIBLE) { ",user" } else { "" }
            );
            return;
        }
        let _ = write!(out, " -> ");
        table = PhysFrame::containing_address(e.addr());
        tphys = table.start_address().as_u64();
    }
}

pub fn translate(mapper: &OffsetPageTable<'static>, virt: u64) -> Option<(u64, F)> {
    match mapper.translate(VirtAddr::new(virt)) {
        TranslateResult::Mapped { frame, offset, flags } => {
            Some((frame.start_address().as_u64() + offset, flags))
        }
        _ => None,
    }
}

/// Called from the #PF handler for addresses in the demand area: back the page with a new frame.
pub fn handle_demand(addr: u64) -> bool {
    let base = BASE.load(Ordering::SeqCst);
    let lo = base + DEMAND_OFF;
    if base == 0 || addr < lo || addr >= lo + DEMAND_PAGES * 0x1000 {
        return false;
    }
    let mut g = PAGING.lock();
    let Some(p) = g.as_mut() else { return false };
    let Some(frame) = p.frames.allocate_frame() else { return false };
    if map(p, addr & !0xfff, frame, F::PRESENT | F::WRITABLE).is_err() {
        return false;
    }
    DEMAND_FAULTS.fetch_add(1, Ordering::SeqCst);
    true
}

/// Called from the #PF handler for a write to the RO page: make it writable and retry.
pub fn handle_ro_write(addr: u64) -> bool {
    let base = BASE.load(Ordering::SeqCst);
    if base == 0 || addr & !0xfff != base + RO_OFF {
        return false;
    }
    let mut g = PAGING.lock();
    let Some(p) = g.as_mut() else { return false };
    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(addr));
    match unsafe { p.mapper.update_flags(page, F::PRESENT | F::WRITABLE) } {
        Ok(f) => f.flush(),
        Err(_) => return false,
    }
    RO_FAULT_OK.store(true, Ordering::SeqCst);
    true
}

pub fn is_guard(addr: u64) -> bool {
    let base = BASE.load(Ordering::SeqCst);
    base != 0 && addr & !0xfff == base + GUARD_OFF
}

pub fn phys(frame: PhysFrame) -> PhysAddr {
    frame.start_address()
}
