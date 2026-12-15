use std::error::Error;
use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::Path;

use system34::{
    memory::Memory, DisketteError, ImdImage, IplError, IplState, OperatorConsole, System34,
    TerminalEmulator, TerminalKey,
};

fn main() -> Result<(), Box<dyn Error>> {
    let mem_kib: usize = std::env::var("SYSTEM34_MEM_KIB").ok().and_then(|v| v.parse().ok()).unwrap_or(48);
    let memory = Memory::new(mem_kib);
    let mut machine = System34::new(memory);

    let mut arguments = std::env::args_os().skip(1);
    match arguments.next() {
        Some(argument) if argument == "--terminal-demo" => terminal_demo()?,
        Some(argument) if argument == "--run-csipl" => {
            let path = arguments.next().ok_or("Usage: system34 --run-csipl image.IMD [steps]")?;
            let steps = arguments.next().and_then(|s| s.to_string_lossy().parse::<usize>().ok()).unwrap_or(2_000_000);
            run_csipl(&mut machine, path, steps, false)?;
        }
        Some(argument) if argument == "--trace-csipl" => {
            let path = arguments.next().ok_or("Usage: system34 --trace-csipl image.IMD [steps]")?;
            let steps = arguments.next().and_then(|s| s.to_string_lossy().parse::<usize>().ok()).unwrap_or(200);
            run_csipl(&mut machine, path, steps, true)?;
        }
        Some(argument) if argument == "--inspect-csipl" => {
            let paths: Vec<_> = arguments.collect();
            if paths.is_empty() {
                return Err("Usage: system34 --inspect-csipl image.IMD [image2.IMD ...]".into());
            }
            for path in paths {
                inspect_csipl(path)?;
            }
        }
        Some(path) => inspect_diskette(&mut machine, path)?,
        None => println!(
            "IBM System/34 initialized with {} bytes of main storage",
            machine.memory().len()
        ),
    }

    Ok(())
}

fn inspect_csipl(path: OsString) -> Result<(), Box<dyn Error>> {
    let mut machine = System34::new(Memory::new(48));
    machine.mount_diskette_imd_file(&path)?;
    let image = machine
        .diskette_controller()
        .image()
        .expect("image was just mounted");
    let path_display = Path::new(&path).display();

    print!(
        "{}: {} tracks, {} sectors; ",
        path_display,
        image.tracks().len(),
        image.sector_count()
    );
    let large_sectors = four_kib_sectors(image);
    match machine.load_csipl_bootstrap_from_diskette() {
        Ok(IplState::CsiplBootstrapLoaded { bytes, words }) => println!(
            "C0/H0/R1 contains a {bytes}-byte CSIPL-sized record ({words} words), not deleted and no CRC error; contents not validated"
        ),
        Ok(IplState::NotStarted) => println!("CSIPL bootstrap was not loaded"),
        Ok(IplState::CsiplTransferInProgress {
            transferred, total, ..
        }) => println!("CSIPL transfer is in progress ({transferred}/{total} bytes)"),
        Ok(IplState::MainStorageTransferInProgress {
            transferred, total, ..
        }) => println!("main-storage transfer is in progress ({transferred}/{total} bytes)"),
        Ok(IplState::MainStorageProgramLoaded {
            bytes,
            load_address,
            entry_point,
        }) => println!(
            "loaded {bytes} raw program bytes at {load_address:#x}, entry point {entry_point:#x}"
        ),
        Err(IplError::DeletedBootstrapRecord) => {
            println!("C0/H0/R1 exists but is marked deleted; not a valid CSIPL candidate")
        }
        Err(IplError::InvalidBootstrapSize { expected, actual }) => println!(
            "C0/H0/R1 is {actual} bytes (CSIPL requires {expected}); not a valid CSIPL candidate"
        ),
        Err(IplError::Diskette(DisketteError::SectorUnavailable { .. })) => println!(
            "C0/H0/R1 is marked unavailable in this IMD image; its payload was not captured, so the source disk's CSIPL contents are unknown"
        ),
        Err(error) => println!("no usable CSIPL bootstrap at C0/H0/R1: {error}"),
    }
    if large_sectors.is_empty() {
        println!("  No 4-KiB sectors found in the image.");
    } else {
        println!("  4-KiB sectors: {}", large_sectors.join(", "));
    }
    Ok(())
}

fn run_csipl(machine: &mut System34, path: OsString, max_steps: usize, trace: bool) -> Result<(), Box<dyn Error>> {
    machine.mount_diskette_imd_file(&path)?;
    let state = machine.load_csipl_bootstrap_from_diskette()?;
    println!("CSIPL: {state:?}");
    if let Ok(patches) = std::env::var("SYSTEM34_PATCH_CS") {
        for entry in patches.split(',') {
            if let Some((addr, value)) = entry.split_once(':') {
                if let (Ok(addr), Ok(value)) = (
                    u16::from_str_radix(addr.trim(), 16),
                    u16::from_str_radix(value.trim(), 16),
                ) {
                    machine.cp_mut().control_storage[addr as usize] = value;
                    println!("patched CS{addr:04X} = {value:04X}");
                }
            }
        }
    }
    let mut steps = 0usize;
    let mut last_halt: Option<u16> = None;
    let mut halt_repeats = 0usize;
    let mut last_mar = 0u16;
    let mut same_mar_runs = 0usize;
    let mut recent = [0u16; 8];
    let mut recent_i = 0usize;
    let mut hist: Vec<String> = Vec::with_capacity(120);
    if let Ok(v) = std::env::var("SYSTEM34_CE_SWITCHES") {
        let hex = v.trim().strip_prefix("0x").unwrap_or(v.trim());
        if let Ok(sw) = u16::from_str_radix(hex, 16) {
            machine.cp_mut().ce_data_switches = sw;
            println!("CE data switches = {sw:04X}");
        }
    }
    let trace_events = std::env::var_os("SYSTEM34_TRACE_EVENTS").is_some();
    let trace_limit: usize = std::env::var("SYSTEM34_TRACE_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(5000);
    let inject_at: Option<usize> = std::env::var("SYSTEM34_INJECT_AT_STEPS").ok().and_then(|v| v.parse().ok());
    let inject_key = std::env::var("SYSTEM34_INJECT_KEY").unwrap_or_default();
    while steps < max_steps {
        if inject_at == Some(steps) && !inject_key.is_empty() {
            let key = match inject_key.as_str() {
                "ENTER" => TerminalKey::Enter,
                "ATTN" => TerminalKey::Attention,
                "SYSREQ" => TerminalKey::SystemRequest,
                "CLEAR" => TerminalKey::Clear,
                other => {
                    if let Some(n) = other.strip_prefix("PF") {
                        TerminalKey::Function(n.parse().unwrap_or(1))
                    } else if let Some(n) = other.strip_prefix("PA") {
                        TerminalKey::ProgramAttention(n.parse().unwrap_or(1))
                    } else {
                        TerminalKey::Character(other.chars().next().unwrap_or(' '))
                    }
                }
            };
            let _ = machine.receive_operator_keys(&[key]);
            println!("injected {inject_key} at step {steps}");
        }
        if trace_events && matches!(machine.cp().microaddress(), 0x0500 | 0x0530 | 0x3F00) {
            println!("EVENT step={} entry={:04X} R0={:04X} R1={:04X} R2={:04X} R3={:04X} R4={:04X} R5={:04X} R6={:04X} R7={:04X} R9={:04X} active={:02X} sw={:04X}",
                steps, machine.cp().microaddress(),
                machine.cp().lsr[0], machine.cp().lsr[1], machine.cp().lsr[2], machine.cp().lsr[3],
                machine.cp().lsr[4], machine.cp().lsr[5], machine.cp().lsr[6], machine.cp().lsr[7],
                machine.cp().lsr[9], machine.cp().active_mar_lsr, machine.cp().ce_data_switches);
        }
        match machine.step_control_processor() {
            Ok(outcome) => {
                let line = format!("{:06} {:04X}: {:04X}  MAR={:04X} PCR={:04X} R0={:04X} R1={:04X} R2={:04X} R3={:04X} R4={:04X} R5={:04X} R6={:04X} R7={:04X} R9={:04X} LSR8={:04X} W18={:04X} act={:02X}",
                    steps, outcome.address, outcome.word, machine.cp().microaddress(), machine.cp().pcr,
                    machine.cp().lsr[0], machine.cp().lsr[1], machine.cp().lsr[2], machine.cp().lsr[3], machine.cp().lsr[4], machine.cp().lsr[5], machine.cp().lsr[6], machine.cp().lsr[7], machine.cp().lsr[9], machine.cp().lsr[8], machine.cp().lsr[18], machine.cp().active_mar_lsr);
                if trace && steps < trace_limit { println!("{}", line); }
                if hist.len() == 120 { hist.remove(0); }
                hist.push(line);
                if let Ok(bp) = std::env::var("SYSTEM34_BREAK_MAR") {
                    if u16::from_str_radix(bp.trim(), 16).map_or(false, |a| a == outcome.address) {
                        println!("BREAK at {:04X} after {} steps; History:", outcome.address, steps);
                        for h in &hist { println!("  {}", h); }
                        break;
                    }
                }
                if !trace && (steps % 200000 == 0) {
                    println!("sample step={} addr={:04X} w={:04X} MAR={:04X} PCR={:04X} R0={:04X} R1={:04X} R2={:04X} R3={:04X} R4={:04X} R7={:04X} R9={:04X} active={:02X}",
                        steps, outcome.address, outcome.word, machine.cp().microaddress(), machine.cp().pcr,
                        machine.cp().lsr[0], machine.cp().lsr[1], machine.cp().lsr[2], machine.cp().lsr[3], machine.cp().lsr[4], machine.cp().lsr[7], machine.cp().lsr[9], machine.cp().active_mar_lsr);
                }
                steps += 1;
                recent[recent_i % 8] = outcome.address; recent_i += 1;
                if outcome.address == last_mar { same_mar_runs += 1; } else { same_mar_runs = 0; last_mar = outcome.address; }
                if same_mar_runs > 200000 {
                    println!("CP tight loop at {:04X} after {} steps (word {:04X})", outcome.address, steps, outcome.word);
                    println!("History:");
                    for h in &hist { println!("  {}", h); }
                    let base = outcome.address.saturating_sub(0x20);
                    for a in base..=(outcome.address+0x30).min(0x3FFF) {
                        println!("  {:04X}: {:04X}", a, machine.cp().control_storage[a as usize]);
                    }
                    println!("  R0={:04X} R1={:04X} R2={:04X} R3={:04X} R4={:04X} R5={:04X} R6={:04X} R7={:04X} R9={:04X} PCR={:04X} LSR8={:04X} LSRB={:04X} cchk={:02X} ichk={:02X}", 
                        machine.cp().lsr[0], machine.cp().lsr[1], machine.cp().lsr[2], machine.cp().lsr[3], machine.cp().lsr[4], machine.cp().lsr[5], machine.cp().lsr[6], machine.cp().lsr[7], machine.cp().lsr[9], machine.cp().pcr, machine.cp().lsr[8], machine.cp().lsr[0xB], machine.cp().cp_check_reg, machine.cp().io_check_reg);
                    break;
                }
                if outcome.word == 0 && outcome.address >= 0x1000 {
                    println!("CP executed zero word at {:04X} after {} steps", outcome.address, steps);
                    break;
                }
                if outcome.word == 0xBEA3 {
                    // BEA3 followed by 0000 is end-of-code padding (loader
                    // read-byte timeout): stop here instead of falling
                    // through into BRA 3000 over zeroed storage.
                    if machine.cp().control_storage[(outcome.address.wrapping_add(1) & 0x3FFF) as usize] == 0 {
                        println!("CP halt checkpoint at {:04X} after {} steps", outcome.address, steps);
                        break;
                    }
                    if trace { println!("  HALT checkpoint at {:04X}", outcome.address); }
                    if last_halt == Some(outcome.address) { halt_repeats += 1; } else { last_halt = Some(outcome.address); halt_repeats = 1; }
                    // BEA3 is a diagnostic checkpoint halt: step over it
                    // (as the GUI does) unless the same halt repeats.
                    if halt_repeats >= 8 {
                        println!("CP HALT loop at {:04X} after {} steps", outcome.address, steps);
                        break;
                    }
                } else {
                    halt_repeats = 0;
                }
            }
            Err(err) => {
                println!("CP stopped after {} steps: {err}", steps);
                println!("  MAR={:04X} PCR={:04X} R0={:04X} R1={:04X} R2={:04X} R3={:04X} R4={:04X} R7={:04X} R9={:04X} active={:02X} cpchk={:02X} iochk={:02X}", 
                    machine.cp().microaddress(), machine.cp().pcr,
                    machine.cp().lsr[0], machine.cp().lsr[1], machine.cp().lsr[2], machine.cp().lsr[3], machine.cp().lsr[4], machine.cp().lsr[7], machine.cp().lsr[9],
                    machine.cp().active_mar_lsr, machine.cp().cp_check_reg, machine.cp().io_check_reg);
                break;
            }
        }
    }
    println!("ipl_state={:?} host_bytes={} keyboard_events={} pending_keys={} pending_aid={:02X}",
        machine.ipl_state(),
        machine.virtual_twinax_bus().host_bytes_sent(),
        machine.virtual_twinax_bus().keyboard_events_received(),
        machine.operator_console().pending_keys(),
        machine.operator_console().pending_aid());
    if let Ok(range) = std::env::var("SYSTEM34_DUMP_CS") {
        if let Some((lo, hi)) = range.split_once(':') {
            if let (Ok(lo), Ok(hi)) = (u16::from_str_radix(lo.trim(), 16), u16::from_str_radix(hi.trim(), 16)) {
                for a in (lo..hi).step_by(8) {
                    let words: Vec<String> = (0..8).filter(|i| a + i < hi).map(|i| format!("{:04X}", machine.cp().control_storage[(a + i) as usize])).collect();
                    println!("CS{a:04X}: {}", words.join(" "));
                }
            }
        }
    }
    println!("Console:");
    for row in machine.operator_console().screen() {
        let line: String = row.iter().collect();
        let trimmed = line.trim_end();
        if !trimmed.is_empty() {
            println!("{trimmed}");
        }
    }
    Ok(())
}

fn four_kib_sectors(image: &ImdImage) -> Vec<String> {
    let mut candidates = Vec::new();
    for track in image.tracks() {
        for sector_id in &track.sector_ids {
            let Some(sector) = image.sector(track.cylinder, track.head, *sector_id) else {
                continue;
            };
            if sector.size != 4096 {
                continue;
            }
            let status = match (sector.data.is_some(), sector.deleted, sector.crc_error) {
                (false, _, _) => "unavailable",
                (true, true, true) => "deleted + CRC error",
                (true, true, false) => "deleted",
                (true, false, true) => "CRC error",
                (true, false, false) => "data present",
            };
            let modulation = if track.mode <= 2 { "FM" } else { "MFM" };
            candidates.push(format!(
                "C{:02}/H{}/R{} ({} bytes, {} mode {}, IMD type {}, {status})",
                sector.cylinder,
                sector.head,
                sector.id,
                sector.size,
                modulation,
                track.mode,
                sector.record_type
            ));
        }
    }
    candidates
}

fn terminal_demo() -> Result<(), Box<dyn Error>> {
    let mut console = OperatorConsole::default();
    let mut emulator = TerminalEmulator::default();
    console.write_text(
        "IBM SYSTEM/34 - 5251 OPERATOR CONSOLE\nModel 11 (24x80)\nType a line and press Enter. Use /quit to exit.\n\n> ",
    );

    let stdin = io::stdin();
    let mut input = String::new();
    let mut stdout = io::stdout().lock();
    loop {
        emulator.render(&console, &mut stdout)?;
        input.clear();
        if stdin.lock().read_line(&mut input)? == 0 {
            break;
        }

        emulator.handle_input(input.as_bytes(), &mut console);
        let mut entered = String::new();
        let mut submitted = false;
        while let Some(key) = console.read_key() {
            match key {
                TerminalKey::Character(character) => entered.push(character),
                TerminalKey::Backspace => {
                    entered.pop();
                }
                TerminalKey::Tab => entered.push_str("    "),
                TerminalKey::Enter => submitted = true,
                TerminalKey::Clear => {
                    console.clear_screen();
                    entered.clear();
                }
                TerminalKey::Function(_)
                | TerminalKey::ProgramAttention(_)
                | TerminalKey::SystemRequest
                | TerminalKey::Attention
                | TerminalKey::CursorUp
                | TerminalKey::CursorDown
                | TerminalKey::CursorLeft
                | TerminalKey::CursorRight => {}
            }
        }

        if submitted && entered.trim() == "/quit" {
            break;
        }
        if submitted {
            console.write_text(&entered);
            console.write_text("\n> ");
        }
    }

    stdout.write_all(b"\x1b[0m\r\n")?;
    Ok(())
}

fn inspect_diskette(machine: &mut System34, path: OsString) -> Result<(), Box<dyn Error>> {
    machine.mount_diskette_imd_file(path)?;
    let image = machine
        .diskette_controller()
        .image()
        .expect("image was just mounted");

    println!("IMD comment: {}", image.comment().trim());
    println!(
        "Mounted diskette image: {} tracks, {} sector IDs",
        image.tracks().len(),
        image.sector_count()
    );
    Ok(())
}
