//! RoboNux experimental kernel (x86_64).
//! Phase A: serial hello + clean QEMU exit. Phase B: memory map dump + bump frame allocator self-test.
#![no_std]
#![no_main]

mod memory;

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
    let _ = writeln!(port, "=(^.^)= next: paging, interrupts — userland RoboNux later.");
    exit_qemu(QemuExitCode::Success);
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(serial(), "PANIC: {info}");
    exit_qemu(QemuExitCode::Failed);
}
