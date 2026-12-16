use ovmf_prebuilt::{Arch, FileType, Prebuilt, Source};
use std::env;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let uefi_path = env!("UEFI_PATH");
    let bios_path = env!("BIOS_PATH");

    let args: Vec<String> = env::args().collect();
    let prog = args.first().map(|s| s.as_str()).unwrap_or("rk_boot");

    let uefi = match args.get(1).map(|s| s.to_lowercase()) {
        Some(ref s) if s == "uefi" => true,
        Some(ref s) if s == "bios" => false,
        Some(ref s) if s == "-h" || s == "--help" => {
            println!("Usage: {prog} [uefi|bios]");
            println!("  uefi - boot using OVMF (UEFI)");
            println!("  bios - boot using legacy BIOS");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("Usage: {prog} [uefi|bios]");
            return ExitCode::from(1);
        }
    };

    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.arg("-serial").arg("mon:stdio");
    cmd.arg("-display").arg("none");
    // a triple fault must end the run (and be reported), not silently reboot
    cmd.arg("-no-reboot");
    cmd.arg("-device")
        .arg("isa-debug-exit,iobase=0xf4,iosize=0x04");

    if uefi {
        let prebuilt =
            Prebuilt::fetch(Source::LATEST, "target/ovmf").expect("failed to fetch OVMF");

        let code = prebuilt.get_file(Arch::X64, FileType::Code);
        let vars = prebuilt.get_file(Arch::X64, FileType::Vars);

        cmd.arg("-drive")
            .arg(format!("format=raw,file={uefi_path}"));
        cmd.arg("-drive").arg(format!(
            "if=pflash,format=raw,unit=0,file={},readonly=on",
            code.display()
        ));
        cmd.arg("-drive").arg(format!(
            "if=pflash,format=raw,unit=1,file={},snapshot=on",
            vars.display()
        ));
    } else {
        cmd.arg("-drive")
            .arg(format!("format=raw,file={bios_path}"));
    }

    let mut child = cmd.spawn().expect("failed to start qemu-system-x86_64");
    let status = child.wait().expect("failed to wait on qemu");
    // isa-debug-exit makes QEMU exit with (value << 1) | 1
    let code = match status.code() {
        Some(c) if c == (0x10 << 1) | 1 => 0, // QemuExitCode::Success
        Some(c) if c == (0x11 << 1) | 1 => 1, // QemuExitCode::Failed
        other => {
            eprintln!("qemu exited unexpectedly: {other:?}");
            2
        }
    };
    ExitCode::from(code as u8)
}
