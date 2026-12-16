//! RoboNux experimental kernel (x86_64).
//! Phase A: serial hello + clean QEMU exit. Phase B: memory map dump + bump frame allocator self-test.
//! Phase C: own page-table hierarchy, page-fault handling (demand paging, RO upgrade, guard page).
#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

mod interrupts;
mod memory;
mod paging;

use bootloader_api::{config::Mapping, entry_point, BootInfo, BootloaderConfig};
use core::fmt::Write;
use x86_64::structures::paging::FrameAllocator;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum QemuExitCode {
    Success = 0x10,
    Failed = 0x11,
}

pub fn exit_qemu(exit_code: QemuExitCode) -> ! {
    use x86_64::instructions::{nop, port::Port};

    unsafe {
        let mut port = Port::new(0xf4);
        port.write(exit_code as u32);
    }

    loop {
        nop();
    }
}

pub fn serial() -> uart_16550::SerialPort {
    let mut port = unsafe { uart_16550::SerialPort::new(0x3F8) };
    port.init();
    port
}

/// Map all physical memory at a bootloader-chosen offset so the kernel can touch frames.
pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut c = BootloaderConfig::new_default();
    c.mappings.physical_memory = Some(Mapping::Dynamic);
    c
};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

fn fail(port: &mut uart_16550::SerialPort, msg: &str) -> ! {
    let _ = writeln!(port, "FAIL: {msg}");
    exit_qemu(QemuExitCode::Failed);
}

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    let mut port = serial();
    let _ = writeln!(port, "RoboNux rk_boot_kernel: hello from ring 0");
    let _ = writeln!(port, "boot_info (summary): framebuffers={}", boot_info.framebuffer.as_ref().map(|_| 1).unwrap_or(0));

    // ---- Phase B: memory map -------------------------------------------------------
    let regions: &'static bootloader_api::info::MemoryRegions = &boot_info.memory_regions;
    let summary = match memory::dump(&mut port, regions) {
        Ok(s) => s,
        Err(e) => fail(&mut port, e),
    };
    if summary.usable_frames < 16 {
        fail(&mut port, "fewer than 16 usable frames");
    }

    let (kaddr, klen) = (boot_info.kernel_addr, boot_info.kernel_len);
    let _ = writeln!(port, "kernel image: phys {:#x} + {} KiB", kaddr, klen / 1024);
    if memory::overlaps_usable(regions, kaddr, klen) {
        fail(&mut port, "kernel image overlaps a usable region");
    }

    let phys_off = match boot_info.physical_memory_offset.into_option() {
        Some(o) => o,
        None => fail(&mut port, "physical memory is not mapped"),
    };
    let _ = writeln!(port, "physical memory mapped at {:#x}", phys_off);

    // ---- bump frame allocator self-test --------------------------------------------
    const N: usize = 64;
    let mut alloc = memory::BumpFrameAllocator::new(regions);
    let mut frames = [0u64; N];
    for i in 0..N {
        let f = match alloc.allocate_frame() {
            Some(f) => f.start_address().as_u64(),
            None => fail(&mut port, "allocator ran out early"),
        };
        if f % memory::FRAME != 0 || f == 0 {
            fail(&mut port, "frame not aligned / null frame");
        }
        if !memory::in_usable(regions, f, memory::FRAME) {
            fail(&mut port, "frame outside usable memory");
        }
        if i > 0 && f <= frames[i - 1] {
            fail(&mut port, "frames not strictly increasing (reuse)");
        }
        frames[i] = f;
    }
    // write a distinct pattern into every frame, then read all of them back
    for (i, &f) in frames.iter().enumerate() {
        let p = (phys_off + f) as *mut u64;
        for w in 0..(memory::FRAME / 8) as usize {
            unsafe { p.add(w).write_volatile((f ^ (w as u64)).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ i as u64) };
        }
    }
    for (i, &f) in frames.iter().enumerate() {
        let p = (phys_off + f) as *const u64;
        for w in 0..(memory::FRAME / 8) as usize {
            let want = (f ^ (w as u64)).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ i as u64;
            if unsafe { p.add(w).read_volatile() } != want {
                fail(&mut port, "frame readback mismatch");
            }
        }
    }
    let _ = writeln!(
        port,
        "frame allocator: {} frames {:#x}..={:#x} written and verified (all usable, aligned, unique)",
        alloc.allocated, frames[0], frames[N - 1]
    );

    let _ = writeln!(port, "PHASE B OK");

    phase_c(&mut port, phys_off, alloc);
}

fn phase_c(port: &mut uart_16550::SerialPort, phys_off: u64, mut frames: memory::BumpFrameAllocator) -> ! {
    use core::sync::atomic::Ordering::SeqCst;
    use x86_64::structures::paging::PageTableFlags as F;

    // ---- exceptions ------------------------------------------------------------------
    interrupts::init();
    x86_64::instructions::interrupts::int3();
    if interrupts::BREAKPOINTS.load(SeqCst) != 1 {
        fail(port, "breakpoint handler did not run");
    }
    let _ = writeln!(port, "idt: loaded; int3 handled and returned");

    // ---- our own PML4 ----------------------------------------------------------------
    let (old, new) = match paging::switch_to_own_pml4(phys_off, &mut frames) {
        Some(x) => x,
        None => fail(port, "no frame for PML4"),
    };
    let _ = writeln!(
        port,
        "cr3: switched from bootloader PML4 {:#x} to our PML4 {:#x}",
        paging::phys(old).as_u64(),
        paging::phys(new).as_u64()
    );

    let mut mapper = unsafe { paging::active_mapper(phys_off) };
    let base = match paging::free_upper_slot(&mut mapper) {
        Some(b) => b,
        None => fail(port, "no free upper-half PML4 slot"),
    };
    *paging::PAGING.lock() = Some(paging::Paging { mapper, frames });

    // RW page backed by a frame we know, and a read-only page
    let rw_frame = {
        let mut g = paging::PAGING.lock();
        let p = g.as_mut().unwrap();
        let f = match p.frames.allocate_frame() {
            Some(f) => f,
            None => fail(port, "out of frames"),
        };
        let ro = match p.frames.allocate_frame() {
            Some(f) => f,
            None => fail(port, "out of frames"),
        };
        if paging::map(p, base + paging::RW_OFF, f, F::PRESENT | F::WRITABLE).is_err()
            || paging::map(p, base + paging::RO_OFF, ro, F::PRESENT).is_err()
        {
            fail(port, "mapping test pages failed");
        }
        f
    };
    paging::BASE.store(base, SeqCst);
    let _ = writeln!(port, "test window: PML4 slot {} at {:#x} (tables allocated by our frame allocator)", (base >> 39) & 0x1ff, base);

    // write through the new virtual mapping, read through the physical-memory window
    let v = (base + paging::RW_OFF) as *mut u64;
    let pm = (phys_off + paging::phys(rw_frame).as_u64()) as *const u64;
    for i in 0..512 {
        unsafe { v.add(i).write_volatile(0xC0FF_EE00_0000_0000 | i as u64) };
    }
    for i in 0..512 {
        if unsafe { pm.add(i).read_volatile() } != 0xC0FF_EE00_0000_0000 | i as u64 {
            fail(port, "virtual write not visible in the backing frame");
        }
    }
    {
        let g = paging::PAGING.lock();
        match paging::translate(&g.as_ref().unwrap().mapper, base + paging::RW_OFF + 0x123) {
            Some((pa, _)) if pa == paging::phys(rw_frame).as_u64() + 0x123 => {}
            _ => fail(port, "translate() disagrees with the mapping"),
        }
        if paging::translate(&g.as_ref().unwrap().mapper, base + paging::GUARD_OFF).is_some() {
            fail(port, "guard page is mapped");
        }
    }
    let _ = writeln!(port, "rw page: virt {:#x} -> frame {:#x}, 4 KiB written virtually and verified physically", base, paging::phys(rw_frame).as_u64());

    let local = 0u64;
    let _ = writeln!(port, "page walk:");
    paging::walk(port, phys_off, "kernel code", kernel_main as *const () as u64);
    paging::walk(port, phys_off, "kernel stack", &local as *const u64 as u64);
    paging::walk(port, phys_off, "phys window", phys_off + paging::phys(rw_frame).as_u64());
    paging::walk(port, phys_off, "test rw page", base + paging::RW_OFF);
    paging::walk(port, phys_off, "test ro page", base + paging::RO_OFF);
    paging::walk(port, phys_off, "guard page", base + paging::GUARD_OFF);

    // ---- demand paging: first touch faults, the handler maps a frame, the access retries
    let d = (base + paging::DEMAND_OFF) as *mut u64;
    for pg in 0..paging::DEMAND_PAGES as usize {
        unsafe { d.add(pg * 512).write_volatile(0xD00D_0000 + pg as u64) };
    }
    for pg in 0..paging::DEMAND_PAGES as usize {
        if unsafe { d.add(pg * 512).read_volatile() } != 0xD00D_0000 + pg as u64 {
            fail(port, "demand page lost its data");
        }
    }
    if paging::DEMAND_FAULTS.load(SeqCst) != paging::DEMAND_PAGES {
        fail(port, "expected exactly one fault per demand page");
    }
    let _ = writeln!(port, "demand paging: {} faults -> {} pages mapped on first touch, data verified", paging::DEMAND_FAULTS.load(SeqCst), paging::DEMAND_PAGES);

    // ---- read-only page: read is fine, write faults (protection violation) and is upgraded
    let ro = (base + paging::RO_OFF) as *mut u64;
    let _ = unsafe { ro.read_volatile() };
    if paging::RO_FAULT_OK.load(SeqCst) {
        fail(port, "read of RO page faulted");
    }
    unsafe { ro.write_volatile(0x5AFE) };
    if !paging::RO_FAULT_OK.load(SeqCst) || unsafe { ro.read_volatile() } != 0x5AFE {
        fail(port, "write to RO page did not fault as a protection violation");
    }
    let _ = writeln!(port, "read-only page: write raised a protection-violation fault, handler made it writable, write retried");

    // ---- guard page: must fault; the handler reports PHASE C OK and exits ----------------
    let _ = writeln!(port, "touching guard page (must fault)...");
    paging::EXPECT_GUARD.store(true, SeqCst);
    unsafe { ((base + paging::GUARD_OFF) as *mut u64).write_volatile(1) };
    fail(port, "guard page access did not fault");
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(serial(), "PANIC: {info}");
    exit_qemu(QemuExitCode::Failed);
}
