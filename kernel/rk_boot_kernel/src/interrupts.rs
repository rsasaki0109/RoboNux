//! Minimal IDT: breakpoint (returns), page fault (recoverable cases + expected guard fault),
//! double fault (always fatal).

use crate::{exit_qemu, paging, serial, QemuExitCode};
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::{
    registers::control::Cr2,
    structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode},
};

pub static BREAKPOINTS: AtomicU64 = AtomicU64::new(0);
static IDT: spin::Once<InterruptDescriptorTable> = spin::Once::new();

pub fn init() {
    let idt = IDT.call_once(|| {
        let mut idt = InterruptDescriptorTable::new();
        idt.breakpoint.set_handler_fn(breakpoint);
        idt.page_fault.set_handler_fn(page_fault);
        idt.double_fault.set_handler_fn(double_fault);
        idt
    });
    idt.load();
}

extern "x86-interrupt" fn breakpoint(_f: InterruptStackFrame) {
    BREAKPOINTS.fetch_add(1, Ordering::SeqCst);
}

extern "x86-interrupt" fn page_fault(frame: InterruptStackFrame, code: PageFaultErrorCode) {
    let addr = Cr2::read_raw();
    let present = code.contains(PageFaultErrorCode::PROTECTION_VIOLATION);
    let write = code.contains(PageFaultErrorCode::CAUSED_BY_WRITE);

    if !present && paging::handle_demand(addr) {
        return; // retry the instruction on the freshly mapped page
    }
    if present && write && paging::handle_ro_write(addr) {
        return; // retry the write on the now-writable page
    }
    let mut s = serial();
    if paging::is_guard(addr) && paging::EXPECT_GUARD.load(Ordering::SeqCst) && !present {
        let _ = writeln!(s, "guard page fault as expected: addr={addr:#x} code={code:?} rip={:#x}", frame.instruction_pointer.as_u64());
        let _ = writeln!(s, "PHASE C OK");
        exit_qemu(QemuExitCode::Success);
    }
    let _ = writeln!(s, "UNEXPECTED PAGE FAULT addr={addr:#x} code={code:?}\n{frame:#?}");
    exit_qemu(QemuExitCode::Failed);
}

extern "x86-interrupt" fn double_fault(frame: InterruptStackFrame, _code: u64) -> ! {
    let _ = writeln!(serial(), "DOUBLE FAULT\n{frame:#?}");
    exit_qemu(QemuExitCode::Failed);
}
