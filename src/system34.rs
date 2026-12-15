pub mod channel;
pub mod cp;
pub mod disk;
pub mod diskette;
pub mod ipl;
pub mod isa;
pub mod memory;
pub mod msp;
pub mod terminal;
pub mod twinax;

use self::channel::{ChannelTarget, CycleStealProgress, IoChannel};
use self::cp::{ControlProcessor, CpIo};
use self::disk::{DiskGeometry, FixedDiskController, FixedDiskError};
use self::diskette::{DisketteController, DisketteError};
use self::ipl::{IplError, IplState};
use self::memory::Memory;
use self::msp::{Msp, MspError, StepOutcome};
use self::terminal::{OperatorConsole, TerminalKey};
use self::twinax::VirtualTwinaxBus;

/// A configured IBM System/34 machine.
#[derive(Clone, Debug)]
pub struct System34 {
    memory: Memory,
    msp: Msp,
    cp: ControlProcessor,
    channel: IoChannel,
    fixed_disk: FixedDiskController,
    diskette: DisketteController,
    ipl_state: IplState,
    operator_console: OperatorConsole,
    twinax_bus: VirtualTwinaxBus,
    cp_diskette_queue: Vec<u8>,
    cp_diskette_expect_data: bool,
    cp_diskette_sec_idx: u8,
    cp_dsk_cyl: u8,
    cp_dsk_head: u8,
    cp_dsk_ptr: usize,
    cp_dsk_active: bool,
    cp_dsk_int1: bool,
    /// Diskette adapter check/not-ready latch (level-2 theory 14-35):
    /// modifier 1 of the jump-on-condition command tests this compound
    /// condition (ID/address mark not found, CRC, over/underrun, not ready).
    /// It is cleared by a reset-sector command and refreshed by each new
    /// read/gate command.
    cp_dsk_check: bool,
    /// Diskette second-interrupt (level 4) request latch: set by an I/O
    /// load modifier 3 transfer (section 8 load table, "Request
    /// Interrupt 4") and tested by JIO modifier B (fig. 8-44).
    cp_dsk_int4: bool,
    cp_last_da: u8,
    cp_display_adapter: DisplayAdapter5251,
    /// Task ATR template loaded into the MSP by SVC 0C. The real supervisor
    /// copies TCBATRS from the caller's task control block; this model has
    /// no tasks, so the template defaults to the identity mapping.
    task_atr_template: [u8; 32],
    /// Mask of the MSP task's current general wait (SVC 00), if any.
    general_wait_mask: Option<u16>,
    /// Event control mask address of an unsatisfied specific event wait
    /// (SVC 02), if any.
    event_wait_address: Option<u32>,
}

/// System/34 5251 display-adapter register model behind CP device addresses
/// 0xC0 (operator console) / 0xC1, as exercised by the DIAG microcode:
///
/// * fn6: buffer-address low byte.
/// * fn0: buffer-address high byte (data write), or 5250 command byte when
///   written as a control register with a small command value.
/// * fn7: control register; value 0x01 starts a Write-to-Display stream.
/// * fn3/fn5: adapter control registers (stored, no stream effect).
/// * fn2: status register (read) / end-of-transfer strobe (write).
/// * fn1: data register. While a stream is active bytes go to the 5250
///   parser in `OperatorConsole`; otherwise they are written directly to
///   the display buffer at the fn6/fn0 address (auto-increment), and fn1
///   reads return buffer bytes / inbound 5250 read responses.
#[derive(Clone, Debug, Default)]
struct DisplayAdapter5251 {
    addr_lo: u8,
    addr_hi: u8,
    ctrl3: u8,
    ctrl5: u8,
    ctrl7: u8,
    streaming: bool,
    completion: bool,
    /// Byte latched by an fn5 write, transferred to the display buffer
    /// by the next fn8 base-cycle-steal strobe via the channel.
    data_ready: bool,
    data_byte: u8,
}

impl DisplayAdapter5251 {
    fn reset(&mut self) { *self = Self::default(); }
    fn buffer_addr(&self) -> usize {
        (((self.addr_hi as usize) & 0x07) << 8) | self.addr_lo as usize
    }
    fn set_buffer_addr(&mut self, addr: usize) {
        self.addr_lo = (addr & 0xFF) as u8;
        self.addr_hi = ((addr >> 8) & 0x07) as u8;
    }
    fn status(&self, console: &OperatorConsole) -> u8 {
        // Bit 7 (0x80) = ready: DIAGB4 reads fn2 into R7H at 02A4 and
        // TM-tests bit 7 at 02A5. Bit 5 (0x20) = device present: the 0115
        // poll TM-tests mask 0x20 and takes the setup path when set.
        // Bit 4 reports inbound/key data.
        let mut st = 0xA0u8;
        if console.inbound_pending() > 0 { st |= 0x10; }
        if console.pending_keys() > 0 { st |= 0x10; }
        st
    }
    fn write_control(&mut self, console: &mut OperatorConsole, function: u8, value: u8) {
        match function {
            0x6 => self.addr_lo = value,
            0x0 => {
                if value != 0 && value <= 0x0F {
                    console.end_5250_command();
                    self.streaming = true;
                    console.feed_5250_byte(value);
                } else {
                    self.addr_hi = value & 0x07;
                }
            }
            0x7 => {
                self.completion = true;
                self.ctrl7 = value;
                match value {
                    0x01 => {
                        // Buffer-write mode: fn1 writes go directly to the
                        // display buffer at the fn6/fn0 address (DIAGB4
                        // pattern writes: fn6=40 then fn1=40,88). Not a
                        // 5250 WTD stream (80,88 are not valid CC bytes).
                        self.streaming = false;
                        console.end_5250_command();
                    }
                    0x03 => {
                        console.end_5250_command();
                        self.streaming = false;
                        console.generate_read_response(true);
                    }
                    0x02 => {
                        console.end_5250_command();
                        self.streaming = false;
                        console.generate_read_response(false);
                    }
                    _ => {
                        self.streaming = false;
                        console.end_5250_command();
                    }
                }
            }
            0x3 => self.ctrl3 = value,
            0x5 => {
                self.ctrl5 = value;
                self.data_byte = value;
                self.data_ready = true;
            }
            0x2 => { self.streaming = false; console.end_5250_command(); }
            0xC => {
                // I/O control load modifier 12 (BC80): adapter reset
                // (CCB 1101100, manual section 11). Do NOT clear the
                // display buffer here: DIAGB4's display loop (0159) issues
                // BC80 immediately before rewriting its screen image, and
                // clearing made LOAD snapshots land on a blank/partial
                // screen. Buffer erase is the 5250 EW stream command.
                self.completion = true;
                self.streaming = false;
                self.data_ready = false;
            }
            _ => {}
        }
    }
    fn write_data(&mut self, console: &mut OperatorConsole, function: u8, value: u8) {
        match function {
            0x1 => {
                self.completion = true;
                if self.streaming {
                    console.feed_5250_byte(value);
                } else {
                    let addr = self.buffer_addr();
                    console.write_buffer_byte_at(addr, value);
                    self.set_buffer_addr(addr + 1);
                }
            }
            0x5 => {
                self.ctrl5 = value;
                self.data_byte = value;
                self.data_ready = true;
                self.completion = true;
            }
            0x8 => { self.completion = true; }
            0x6 => self.addr_lo = value,
            0x0 => self.addr_hi = value & 0x07,
            0x2 => { self.streaming = false; console.end_5250_command(); }
            f => self.write_control(console, f, value),
        }
    }
    fn read_reg(&mut self, console: &mut OperatorConsole, function: u8) -> u8 {
        match function {
            0x2 => {
                self.streaming = false;
                console.end_5250_command();
                self.status(console)
            }
            0x1 => {
                if let Some(b) = console.take_inbound_byte() {
                    b
                } else {
                    let addr = self.buffer_addr();
                    let b = console.buffer_byte_at(addr).unwrap_or(0);
                    self.set_buffer_addr(addr + 1);
                    b
                }
            }
            0x0 => {
                // Keyboard AID sense: return the AID of a queued key
                // (Enter PF1 PA1...), else the address-high register.
                // Non-destructive peek: DIAGB4 senses the AID twice
                // (017A: != 00, then 0186: == Enter F1) after printing its
                // message; the queued key is consumed when the read
                // response is generated (see generate_read_response).
                if let Some(key) = console.peek_key() {
                    let aid = terminal::terminal_key_aid(&key);
                    if aid != 0 { return aid; }
                }
                self.addr_hi
            }
            0x6 => self.addr_lo,
            0x3 => self.ctrl3,
            0x5 => self.ctrl5,
            0x7 => self.ctrl7,
            _ => 0x00,
        }
    }
}

struct System34CpIo<'a> {
    memory: &'a mut Memory,
    msp: &'a mut Msp,
    cp_registers: [u16; 64],
    cp_active_mar_lsr: usize,
    cp_pcr: u16,
    diskette: &'a mut DisketteController,
    console: &'a mut OperatorConsole,
    twinax: &'a mut VirtualTwinaxBus,
    diskette_queue: &'a mut Vec<u8>,
    diskette_expect_data: &'a mut bool,
    diskette_sec_idx: &'a mut u8,
    dsk_cyl: &'a mut u8,
    dsk_head: &'a mut u8,
    dsk_ptr: &'a mut usize,
    dsk_active: &'a mut bool,
    dsk_int1: &'a mut bool,
    dsk_check: &'a mut bool,
    dsk_int4: &'a mut bool,
    last_da: &'a mut u8,
    display_adapter: &'a mut DisplayAdapter5251,
    channel: &'a mut IoChannel,
    trace_addr: u16,
    trace_word: u16,
}

impl System34CpIo<'_> {
    fn cp_register(&self, register: usize) -> u16 {
        let base = match self.cp_active_mar_lsr {
            0x0C => 0x10,
            0x0E => 0x18,
            0x28 => 0x20,
            0x2C => 0x30,
            0x2E => 0x38,
            _ => 0,
        };
        self.cp_registers[base + register]
    }
}

/// IBM diskette CRC-16 (section 8 CRC shift register): polynomial
/// x^16 + x^12 + x^5 + 1, initial value all ones. The transmitted CRC
/// bytes are the register contents after the field, MSB first, so a
/// receiver running the same update over field plus CRC bytes ends at
/// zero (JIO2 "CRC not zero" then reads false for a good sector).
fn ibm_crc16_update(mut crc: u16, bytes: &[u8]) -> u16 {
    for &byte in bytes {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn ibm_crc16(bytes: &[u8]) -> u16 {
    ibm_crc16_update(0xFFFF, bytes)
}

impl System34CpIo<'_> {
    fn diskette_load_sector(&mut self) -> bool {
        if *self.dsk_active && *self.dsk_ptr < self.diskette_queue.len() {
            return true;
        }
        let (cyl, head, sec) = (*self.dsk_cyl, *self.dsk_head, *self.diskette_sec_idx);
        match self.diskette.read_sector(cyl, head, sec) {
            Ok(record) => match record.data() {
                Some(data) => {
                    // Physical record stream: address mark FE, ID field
                    // (cylinder, head, sector, size code) plus its two CRC
                    // bytes, data mark FB, then the sector payload
                    // (section 8 read sequence). DIAGB1's loader reads all
                    // six ID-field bytes before waiting for FB; omitting
                    // the ID CRC bytes made its FB search land on the next
                    // sector (payload off by one sector).
                    let size_code = match data.len() {
                        128 => 0,
                        256 => 1,
                        512 => 2,
                        1024 => 3,
                        2048 => 4,
                        _ => 5,
                    };
                    let id_crc = ibm_crc16(&[cyl, head, sec, size_code]);
                    let mut framed = vec![
                        0xFE, cyl, head, sec, size_code,
                        (id_crc >> 8) as u8, id_crc as u8, 0xFB,
                    ];
                    framed.extend_from_slice(data);
                    // Two CRC bytes follow the data field on the physical
                    // record; DIAGB1's read loop consumes them with the
                    // two IOS reads after the payload before resetting.
                    let data_crc = ibm_crc16(data);
                    framed.extend_from_slice(&[(data_crc >> 8) as u8, data_crc as u8]);
                    *self.diskette_queue = framed;
                    *self.dsk_ptr = 0;
                    *self.dsk_active = true;
                    if std::env::var_os("SYSTEM34_TRACE_IO").is_some() {
                        eprintln!("DSKLOAD @{a:04X} cyl={cyl} head={head} sec={sec}", a = self.trace_addr);
                    }
                    // Advance to the next sector for the following load.
                    if sec >= 8 {
                        *self.diskette_sec_idx = 1;
                        *self.dsk_cyl = cyl.saturating_add(1);
                    } else {
                        *self.diskette_sec_idx = sec + 1;
                    }
                    true
                }
                None => false,
            },
            Err(_) => false,
        }
    }

    fn diskette_gate_address_mark(&mut self) -> bool {
        loop {
            if !self.diskette_load_sector() {
                return false;
            }
            let buf = &self.diskette_queue;
            let from = (*self.dsk_ptr).min(buf.len());
            // Address marks in our framed stream: FE at 0, FB at 7.
            let mut pos = None;
            for cand in [0usize, 7usize] {
                if cand >= from && cand < buf.len() {
                    // Only treat framing positions as marks: index 0 is the
                    // ID mark of this sector, index 7 the data mark.
                    if cand == 0 || cand == 7 {
                        pos = Some(cand);
                        break;
                    }
                }
            }
            if let Some(p) = pos {
                *self.dsk_ptr = p;
                if std::env::var_os("SYSTEM34_TRACE_IO").is_some() {
                    eprintln!("DSKGATE @{a:04X} -> mark@{p} cyl={c} secidx={s}", a = self.trace_addr, c = *self.dsk_cyl, s = *self.diskette_sec_idx);
                }
                return true;
            }
            // No mark ahead in this sector: move to the next sector.
            *self.dsk_active = false;
            *self.dsk_ptr = 0;
        }
    }

    fn diskette_read_byte(&mut self) -> u8 {
        if !self.diskette_load_sector() {
            return 0x00;
        }
        if *self.dsk_ptr >= self.diskette_queue.len() {
            *self.dsk_int1 = true;
            *self.dsk_active = false;
            return 0x00;
        }
        let b = self.diskette_queue[*self.dsk_ptr];
        *self.dsk_ptr += 1;
        if *self.dsk_ptr >= self.diskette_queue.len() {
            *self.dsk_int1 = true;
        }
        b
    }

}

impl CpIo for System34CpIo<'_> {
    fn read_main_storage(&mut self, addr: usize) -> Option<u8> {
        self.memory.read(addr).ok()
    }

    fn write_main_storage(&mut self, addr: usize, value: u8) {
        let _ = self.memory.write(addr, value);
    }

    fn read_msp_reg(&mut self, index: u8) -> u8 {
        // Expanded ATRs (manual 2-73): 0x80-0xBF task ATRs, 0xC0-0xFF I/O
        // ATRs. The 5-bit index mirrors every 32 addresses (the manual
        // table patterns span 64 window addresses per bank).
        if index >= 0x80 {
            let atr = (index & 0x1f) as usize;
            return if index < 0xC0 {
                self.msp.task_atrs[atr]
            } else {
                self.msp.io_atrs[atr]
            };
        }
        // MSP register window (manual 2-73): MSAR low byte addressing.
        // 0011xxxx storage control, 0100xxxx status, 0110xxxx MSP regs.
        let r = &self.msp.registers;
        match index {
            0x38 => r.ccr,
            0x39 => (r.acr & 0xFF) as u8,
            0x3A => ((r.acr >> 8) & 0xFF) as u8,
            0x3B => ((r.acr >> 16) & 0xFF) as u8,
            0x3C => r.bmr,
            0x3D => r.sbr[3],
            0x3E => r.lsr,
            0x3F => r.program_mode,
            0x40 | 0x41 => ((r.psr >> 8) & 0xFF) as u8,
            0x42 => r.sbr[2],
            0x43 => r.q,
            0x60 => (r.msar & 0xFF) as u8,
            0x61 => ((r.msar >> 8) & 0xFF) as u8,
            0x64 => (r.iar & 0xFF) as u8,
            0x65 => ((r.iar >> 8) & 0xFF) as u8,
            0x66 => r.q,
            0x67 => r.opreg,
            0x68 => (r.index_registers[0] & 0xFF) as u8,
            0x69 => ((r.index_registers[0] >> 8) & 0xFF) as u8,
            0x6A => (r.index_registers[1] & 0xFF) as u8,
            0x6B => ((r.index_registers[1] >> 8) & 0xFF) as u8,
            0x6C => (r.arr & 0xFF) as u8,
            0x6D => ((r.arr >> 8) & 0xFF) as u8,
            _ => 0,
        }
    }

    fn write_msp_reg(&mut self, index: u8, value: u8) {
        // Expanded ATRs (manual 2-73), load-high-only bank: see read side.
        if index >= 0x80 {
            let atr = (index & 0x1f) as usize;
            if index < 0xC0 {
                self.msp.task_atrs[atr] = value;
            } else {
                self.msp.io_atrs[atr] = value;
            }
            return;
        }
        let r = &mut self.msp.registers;
        match index {
            0x38 => r.ccr = value,
            0x39 => r.acr = (r.acr & 0xFFFF00) | value as u32,
            0x3A => r.acr = (r.acr & 0xFF00FF) | ((value as u32) << 8),
            0x3B => r.acr = (r.acr & 0x00FFFF) | ((value as u32) << 16),
            0x3C => r.bmr = value,
            0x3E => {
                // CMR: control mode register (lsr field in this model).
                let mut v = value;
                if v & 0x01 != 0 { v &= 0x39; }
                else if v & 0x04 != 0 { v &= 0x3C; }
                else { v = (v & 0x38) | 0x02; }
                r.lsr = v;
            }
            0x3F => r.program_mode = value,
            // 0x40/0x42/0x43 are sense-only (PSR, status byte2, Q-byte);
            // 0x41 is PSR status byte 1 (load only) at the same address
            // whose sense returns status byte 0.
            0x41 => r.psr = (r.psr & 0xFF00) | (value as u16),
            0x60 => r.msar = (r.msar & 0xFFFFFF00) | value as u32,
            0x61 => r.msar = (r.msar & 0xFFFF00FF) | ((value as u32) << 8),
            0x64 => r.iar = (r.iar & 0xFFFFFF00) | value as u32,
            0x65 => r.iar = (r.iar & 0xFFFF00FF) | ((value as u32) << 8),
            0x66 => r.q = value,
            0x67 => r.opreg = value,
            0x68 => r.index_registers[0] = (r.index_registers[0] & 0xFF00) | value as u16,
            0x69 => r.index_registers[0] = (r.index_registers[0] & 0x00FF) | ((value as u16) << 8),
            0x6A => r.index_registers[1] = (r.index_registers[1] & 0xFF00) | value as u16,
            0x6B => r.index_registers[1] = (r.index_registers[1] & 0x00FF) | ((value as u16) << 8),
            0x6C => r.arr = (r.arr & 0xFFFFFF00) | value as u32,
            0x6D => r.arr = (r.arr & 0xFFFF00FF) | ((value as u32) << 8),
            _ => {}
        }
    }

    fn io_read(&mut self, da: u8, function: u8) -> u8 {
        *self.last_da = da;
        let trace_io = std::env::var_os("SYSTEM34_TRACE_IO").is_some();
        let trace_disk = trace_io && da == 0xD0;
        if trace_io && matches!(da, 0xC0 | 0xC1) {
            eprintln!("IOR @{a:04X}:{w:04X} da={da:02X} fn={function:X}", a=self.trace_addr, w=self.trace_word);
        }
        let value = match da {
            0xD0 => {
                // Diskette adapter (33FD Level 1, manual section 8):
                // IOS modifiers: 1=read data byte, 2=reset sector op,
                // 4=read data +reset int1, 5=SILSB, 7=set read command,
                // 8=set read+gate AM, B=sense FF, D=sense F0, E=sense 0F.
                match function {
                    0x1 | 0x4 => {
                        let b = self.diskette_read_byte();
                        if function == 0x4 {
                            *self.dsk_int1 = false;
                        }
                        b
                    }
                    0x2 => {
                        // Reset sector op: ends the read latch; the physical
                        // stream position is preserved for the next set-read.
                        0x00
                    }
                    0x5 => {
                        if *self.dsk_int1 { 0x80 } else { 0x00 }
                    }
                    0x7 => {
                        // Set read command: load sector if needed.
                        if self.diskette_load_sector() { 0xFF } else { 0x00 }
                    }
                    0x8 => {
                        // Set read + gate address mark: advance the stream
                        // position to the next address mark (FE at record
                        // start, FB at framing offset 7), loading the next
                        // sector if the current one has no mark ahead.
                        if self.diskette_gate_address_mark() { 0xFF } else { 0x00 }
                    }
                    0xB => 0xFF,
                    0xD => 0xF0,
                    0xE => 0x0F,
                    // IOCS modifier A: sense device interface 2 (section 8
                    // chart 8-40). Bits are active-low "not ..." status; the
                    // loader's seek-complete poll (TM 20 at 3F60, jump on
                    // Positive while the bit is set) exits when the 0x20
                    // "not find bit" bit clears, i.e. ready = all-ones
                    // except 0x20.
                    0xA => 0xDF,
                    _ => 0x00,
                }
            }
            0x00 => {
                // local/control device
                match function {
                    0x1 => 0, // io check register handled by CP state
                    _ => 0,
                }
            }
            0xC0 | 0xC1 => self.display_adapter.read_reg(self.console, function),
            _ => 0x00,
        };
        if trace_disk && matches!(function, 0x0A | 0x07 | 0x08 | 0x01 | 0x04) {
            eprintln!(
                "DSKREAD @{a:04X}:{w:04X} da={da:02X} fn={function:X} -> {value:02X} cyl={cyl} head={head} ptr={ptr} active={active} secidx={sec}",
                a = self.trace_addr,
                w = self.trace_word,
                da = da,
                function = function,
                value = value,
                cyl = *self.dsk_cyl,
                head = *self.dsk_head,
                ptr = *self.dsk_ptr,
                active = *self.dsk_active,
                sec = *self.diskette_sec_idx,
            );
        }
        value
    }

    fn io_control(&mut self, da: u8, function: u8, value: u8) {
        *self.last_da = da;
        if std::env::var_os("SYSTEM34_TRACE_IO").is_some() && matches!(da, 0xC0 | 0xC1 | 0xD0) {
            eprintln!("IOC @{a:04X}:{w:04X} da={da:02X} fn={function:X} val={value:02X}", a = self.trace_addr, w = self.trace_word);
        }
        match da {
            0xC0 | 0xC1 => {
                let _ = self.twinax.send_byte_to_station(da, value);
                self.display_adapter.write_control(self.console, function, value);
            }
            0xD0 => self.io_write(da, function, value),
            _ => {}
        }
    }

    fn io_status(&mut self, da: u8) -> u8 {
        match da {
            0xC0 | 0xC1 => self.display_adapter.status(self.console),
            _ => self.io_read(da, 0x2),
        }
    }

    fn reset_msp(&mut self) {
        self.msp.reset_and_stop(0);
    }

    fn start_msp(&mut self) {
        self.msp.resume_from_control_processor();
    }

    fn io_condition(&mut self, da: u8, modifier: u8) -> bool {
        // Diskette JIO conditions (manual section 8, fig. 8-44; theory
        // diagrams section 14, p. 14-34):
        // 1 = missing address mark, 2 = CRC not zero,
        // 4 = not ready or error, 7 = index pulse,
        // B = second interrupt branch pending (the level-4 request
        // latch set by load modifier 3); E = unconditional jump.
        if modifier == 0xE {
            return true;
        }
        if da != 0xD0 {
            return false;
        }
        match modifier {
            0x1 => {
                let mark_ahead = *self.dsk_active
                    && [0usize, 7usize]
                        .iter()
                        .any(|&p| p >= *self.dsk_ptr && p < self.diskette_queue.len());
                let sector_ahead = self
                    .diskette
                    .image()
                    .and_then(|img| img.sector(*self.dsk_cyl, *self.dsk_head, *self.diskette_sec_idx))
                    .is_some_and(|s| s.data.is_some());
                !(mark_ahead || sector_ahead)
            }
            // CRC not zero (fig. 8-44): the attachment CRC register over
            // the field bytes consumed so far (ID field before the data
            // mark, data field after it; section 8, CRC shift register).
            0x2 => {
                let queue = &self.diskette_queue;
                let ptr = (*self.dsk_ptr).min(queue.len());
                let crc = if ptr >= 8 && queue.len() >= 8 {
                    ibm_crc16_update(0xFFFF, &queue[8..ptr])
                } else if ptr > 1 {
                    ibm_crc16_update(0xFFFF, &queue[1..ptr])
                } else {
                    0xFFFF
                };
                crc != 0
            }
            0x4 => self.diskette.image().is_none(),
            // JIO modifier E is the documented unconditional branch
            // (the attachment condition is always positive).
            // Jump on index (fig. 8-44): the index singleshot is on while
            // the index pulse (start of track) is present. In this static
            // model that is the moment a gated sector load has just
            // positioned the stream at its first byte (ptr == 0). Not
            // exercised on the DIAGB1 boot path before the known stall.
            0x7 => *self.dsk_active && *self.dsk_ptr == 0,
            0xB => *self.dsk_int4,
            _ => false,
        }
    }

    fn io_completion(&mut self) -> Option<u8> {
        if self.display_adapter.completion {
            self.display_adapter.completion = false;
            Some(self.display_adapter.status(self.console))
        } else {
            None
        }
    }

    fn io_write(&mut self, da: u8, function: u8, value: u8) {
        *self.last_da = da;
        if std::env::var_os("SYSTEM34_TRACE_IO").is_some() && matches!(da, 0xC0 | 0xC1 | 0xD0) {
            eprintln!("IOW @{a:04X}:{w:04X} da={da:02X} fn={function:X} val={value:02X}", a=self.trace_addr, w=self.trace_word);
        }
        match da {
            0xC0 | 0xC1 => {
                let _ = self.twinax.send_byte_to_station(da, value);
                if function == 0x8 && self.display_adapter.data_ready {
                    // Base-cycle-steal strobe: transfer the latched fn5 byte
                    // through the channel into the display buffer.
                    let byte = self.display_adapter.data_byte;
                    let addr = self.display_adapter.buffer_addr();
                    self.display_adapter.data_ready = false;
                    self.display_adapter.set_buffer_addr(addr + 1);
                    if self.channel.start_cycle_steal(
                        vec![byte],
                        ChannelTarget::DisplayBuffer { byte_address: addr },
                    ).is_err() && std::env::var_os("SYSTEM34_TRACE_IO").is_some() {
                        eprintln!("DSKDROP @{a:04X} addr={addr:03X} byte={byte:02X}", a = self.trace_addr);
                    } else if std::env::var_os("SYSTEM34_TRACE_IO").is_some() {
                        eprintln!("DSKPUT @{a:04X} addr={addr:03X} byte={byte:02X}", a = self.trace_addr);
                    }
                    self.display_adapter.completion = true;
                } else {
                    self.display_adapter.write_data(self.console, function, value);
                }
            }
            0xD0 => {
                // IOCL/IOL modifiers (section 8): 1=control byte (head
                // select bit3), 4=seek to next track (one track per
                // command; direction is in data bits 6-7 per the section 8
                // access chart, whose bit order is not legible in the
                // available scan — bit1 here is the empirical decode that
                // DIAGB1's recalibrate burst was tuned against),
                // 8=set/reset interrupt-1 request (bit1), 11=enable int1.
                if std::env::var_os("SYSTEM34_TRACE_IO").is_some() {
                    eprintln!(
                        "DSKWRITE @{a:04X}:{w:04X} da={da:02X} fn={function:X} val={value:02X} cyl={} head={} ptr={} r0={:04X} r1={:04X} r2={:04X} r3={:04X} r4={:04X} r5={:04X} active={:02X} pcr={:04X}",
                        *self.dsk_cyl,
                        *self.dsk_head,
                        *self.dsk_ptr,
                        self.cp_register(0),
                        self.cp_register(1),
                        self.cp_register(2),
                        self.cp_register(3),
                        self.cp_register(4),
                        self.cp_register(5),
                        self.cp_active_mar_lsr,
                        self.cp_pcr,
                        a = self.trace_addr,
                        w = self.trace_word,
                        da = da,
                        function = function,
                        value = value,
                    );
                }
                match function {
                    0x1 => {
                        *self.dsk_head = (value >> 3) & 0x01;
                    }
                    0x4 => {
                        let old_cylinder = *self.dsk_cyl;
                        // Theory diagrams section 14, pp. 14-17 and 14-47:
                        // IOCL 4 performs a single-cylinder step; for
                        // recalibration the CSP issues a sequence of reverse
                        // seeks and updates/compares its own cylinder count.
                        // Exact bit wiring from the IOCL byte to the 33FD
                        // access lines still requires the level-1 manual.
                        if value & 0x02 != 0 {
                            *self.dsk_cyl = self.dsk_cyl.saturating_add(1);
                        } else {
                            *self.dsk_cyl = self.dsk_cyl.saturating_sub(1);
                        }
                        *self.dsk_active = false;
                        *self.dsk_ptr = 0;
                        self.diskette_queue.clear();
                        if std::env::var_os("SYSTEM34_TRACE_IO").is_some() {
                            eprintln!(
                                "DSKSEEK @{a:04X}:{w:04X} da={da:02X} fn={function:X} val={value:02X} cyl={old}->{new} head={head} r0={r0:04X} r1={r1:04X} r2={r2:04X} r3={r3:04X} r4={r4:04X} r5={r5:04X} active={active:02X} pcr={pcr:04X}",
                                a = self.trace_addr,
                                w = self.trace_word,
                                da = 0xD0,
                                function = function,
                                old = old_cylinder,
                                new = *self.dsk_cyl,
                                head = *self.dsk_head,
                                r0 = self.cp_register(0),
                                r1 = self.cp_register(1),
                                r2 = self.cp_register(2),
                                r3 = self.cp_register(3),
                                r4 = self.cp_register(4),
                                r5 = self.cp_register(5),
                                active = self.cp_active_mar_lsr,
                                pcr = self.cp_pcr,
                            );
                        }
                    }
                    0x8 => {
                        *self.dsk_int1 = value & 0x02 != 0;
                    }
                    // I/O load modifier 3 (the attachment load table):
                    // reset the interrupt-level-4 request latch. 430D is an
                    // RDM with this modifier; it is not an interrupt request.
                    0x3 => {
                        *self.dsk_int4 = false;
                    }
                    _ => {}
                }
            }
            0x00 if function == 0x3 => {
                // Channel IOCL modifier 3 (B380) is "enable extended
                // time-out" (manual 2-92): it does not move diskette data.
                // DIAGB1's read subroutine loads sectors with programmed
                // IOS reads (B141/B14A/...), not with a channel DMA here.
                let _ = value;
            }
            _ => {
                let _ = (function, value);
            }
        }
    }
}

impl System34 {
    pub fn new(memory: Memory) -> Self {
        Self {
            memory,
            msp: Msp::new(),
            cp: ControlProcessor::default(),
            channel: IoChannel::default(),
            fixed_disk: FixedDiskController::default(),
            diskette: DisketteController::default(),
            ipl_state: IplState::NotStarted,
            operator_console: OperatorConsole::default(),
            twinax_bus: VirtualTwinaxBus::default(),
            cp_diskette_queue: Vec::new(),
            cp_diskette_expect_data: false,
            cp_diskette_sec_idx: 1,
            cp_dsk_cyl: 0,
            cp_dsk_head: 0,
            cp_dsk_ptr: 0,
            cp_dsk_active: false,
            cp_dsk_int1: false,
            cp_dsk_int4: false,
            cp_last_da: 0,
            cp_display_adapter: DisplayAdapter5251::default(),
            task_atr_template: core::array::from_fn(|index| index as u8),
            general_wait_mask: None,
            event_wait_address: None,
        }
    }

    pub fn memory(&self) -> &Memory {
        &self.memory
    }

    pub fn memory_mut(&mut self) -> &mut Memory {
        &mut self.memory
    }

    pub fn msp(&self) -> &Msp {
        &self.msp
    }

    pub fn msp_mut(&mut self) -> &mut Msp {
        &mut self.msp
    }

    pub fn cp(&self) -> &ControlProcessor {
        &self.cp
    }

    pub fn cp_mut(&mut self) -> &mut ControlProcessor {
        &mut self.cp
    }

    /// Task ATR template that SVC 0C loads into the MSP (see field docs).
    pub fn task_atrs(&self) -> &[u8; 32] {
        &self.task_atr_template
    }

    pub fn set_task_atrs(&mut self, atrs: [u8; 32]) {
        self.task_atr_template = atrs;
    }

    /// Fetches one control-store word through the CP's main-level MAR without
    /// executing it, for diagnostics and control-store inspection.
    pub fn fetch_control_store_word(&mut self) -> Result<(u16, u16), cp::ControlStorageError> {
        self.cp.fetch_microinstruction()
    }

    /// Fetches and executes one supported CP microinstruction.
    pub fn step_control_processor(&mut self) -> Result<cp::CpStepOutcome, cp::ControlStorageError> {
        let mut io = System34CpIo {
            memory: &mut self.memory,
            msp: &mut self.msp,
            cp_registers: self.cp.lsr,
            cp_active_mar_lsr: self.cp.active_mar_lsr,
            cp_pcr: self.cp.pcr,
            diskette: &mut self.diskette,
            console: &mut self.operator_console,
            twinax: &mut self.twinax_bus,
            diskette_queue: &mut self.cp_diskette_queue,
            diskette_expect_data: &mut self.cp_diskette_expect_data,
            diskette_sec_idx: &mut self.cp_diskette_sec_idx,
            dsk_cyl: &mut self.cp_dsk_cyl,
            dsk_head: &mut self.cp_dsk_head,
            dsk_ptr: &mut self.cp_dsk_ptr,
            dsk_active: &mut self.cp_dsk_active,
            dsk_int1: &mut self.cp_dsk_int1,
            dsk_check: &mut self.cp_dsk_check,
            dsk_int4: &mut self.cp_dsk_int4,
            last_da: &mut self.cp_last_da,
            display_adapter: &mut self.cp_display_adapter,
            channel: &mut self.channel,
            trace_addr: self.cp.microaddress(),
            trace_word: self.cp.control_storage.get(self.cp.microaddress() as usize).copied().unwrap_or(0),
        };
        let outcome = self.cp.step_microinstruction_with_io(&mut io);
        drop(io);
        // Diskette second-interrupt latch: the controller asserts it on an
        // operation completion/error (not modeled yet). Load modifier 3
        // resets it; a pending latch requests level 4 until acknowledged.
        if self.cp_dsk_int4 {
            if self.cp.pending_interrupt().is_none()
                && self.cp.active_mar_lsr == crate::system34::cp::MAIN_LEVEL_MAR_LSR
            {
                self.cp.request_interrupt(4);
            }
        }
        // Service one base-cycle-steal byte per CP step (adapter DMA).
        if self.channel.is_busy() {
            let _ = self.cycle_steal();
        }
        // SSP entry dispatch: once the CP has loaded the second stage it
        // writes the MSP program-status register and program mode through
        // the MSP register window; execution then continues on the MSP.
        if matches!(self.ipl_state, IplState::CsiplBootstrapLoaded { .. })
            && self.msp.registers.program_mode != 0
            && self.msp.registers.iar != 0
        {
            let entry = self.msp.registers.iar;
            self.msp.registers.iar = entry;
            self.ipl_state = IplState::MainStorageProgramLoaded {
                bytes: 0,
                load_address: 0,
                entry_point: entry,
            };
        }
        outcome
    }

    /// Runs CP microcode for up to `max_steps` or until a halt/check condition.
    pub fn run_control_processor(&mut self, max_steps: usize) -> Result<usize, cp::ControlStorageError> {
        let mut steps = 0usize;
        let mut last_halt_addr: Option<u16> = None;
        let mut halt_repeats = 0usize;
        let mut last_addr: Option<u16> = None;
        let mut same_addr_repeats = 0usize;
        while steps < max_steps {
            let outcome = self.step_control_processor()?;
            steps += 1;
            if last_addr == Some(outcome.address) {
                same_addr_repeats += 1;
                if same_addr_repeats > 10000 {
                    return Err(cp::ControlStorageError::TightLoop { address: outcome.address });
                }
            } else {
                last_addr = Some(outcome.address);
                same_addr_repeats = 0;
            }
            // BEA3 observed as HALT in DIAGB1 traces. Some diagnostics use HALT
            // for internal checkpoints; continue unless we see a tight HALT loop.
            // A BEA3 followed by a zero word is end-of-code padding (e.g. the
            // loader read-byte timeout at 3F79): stepping over it falls into
            // BRA 3000 through zeroed space, so stop there as a halt instead.
            if outcome.word == 0xBEA3
                && self.cp.control_storage[(outcome.address.wrapping_add(1) & 0x3FFF) as usize] == 0
            {
                return Err(cp::ControlStorageError::HaltCheckpoint { address: outcome.address });
            }
            // Executing a zero word at >= 0x1000 is runaway into unloaded
            // storage (e.g. loader timeout fallthrough: BEA3 at 3F79 ->
            // BRA 3800 -> zero word -> BRA 3000 loop).
            if outcome.word == 0 && outcome.address >= 0x1000 {
                return Err(cp::ControlStorageError::ZeroWord { address: outcome.address });
            }
            if outcome.word == 0xBEA3 {
                if last_halt_addr == Some(outcome.address) {
                    halt_repeats += 1;
                } else {
                    last_halt_addr = Some(outcome.address);
                    halt_repeats = 1;
                }
                if halt_repeats >= 8 {
                    break;
                }
                // NOP the halt and continue at next address.
                continue;
            } else {
                halt_repeats = 0;
            }
        }
        Ok(steps)
    }

    pub fn io_channel(&self) -> &IoChannel {
        &self.channel
    }

    /// Performs one byte-wide cycle-steal service for the active channel transfer.
    pub fn cycle_steal(&mut self) -> Result<CycleStealProgress, channel::ChannelError> {
        let progress = self
            .channel
            .cycle_steal_with_console(&mut self.memory, &mut self.cp, Some(&mut self.operator_console))?;
        if matches!(self.ipl_state, IplState::CsiplTransferInProgress { .. }) {
            self.ipl_state = if progress.complete {
                IplState::CsiplBootstrapLoaded {
                    bytes: progress.total,
                    words: progress.total / 2,
                }
            } else {
                IplState::CsiplTransferInProgress {
                    transferred: progress.transferred,
                    total: progress.total,
                }
            };
        } else if let IplState::MainStorageTransferInProgress {
            total,
            load_address,
            entry_point,
            ..
        } = self.ipl_state
        {
            self.ipl_state = if progress.complete {
                self.msp.reset(entry_point);
                IplState::MainStorageProgramLoaded {
                    bytes: total,
                    load_address,
                    entry_point,
                }
            } else {
                IplState::MainStorageTransferInProgress {
                    transferred: progress.transferred,
                    total,
                    load_address,
                    entry_point,
                }
            };
        }
        Ok(progress)
    }

    pub fn fixed_disk_controller(&self) -> &FixedDiskController {
        &self.fixed_disk
    }

    pub fn fixed_disk_controller_mut(&mut self) -> &mut FixedDiskController {
        &mut self.fixed_disk
    }

    pub fn mount_fixed_disk_raw_file(
        &mut self,
        path: impl AsRef<std::path::Path>,
        geometry: DiskGeometry,
    ) -> Result<(), FixedDiskError> {
        self.fixed_disk.mount_raw_file(path, geometry)
    }

    pub fn operator_console(&self) -> &OperatorConsole {
        &self.operator_console
    }

    pub fn operator_console_mut(&mut self) -> &mut OperatorConsole {
        &mut self.operator_console
    }

    pub fn virtual_twinax_bus(&self) -> &VirtualTwinaxBus {
        &self.twinax_bus
    }

    pub fn virtual_twinax_bus_mut(&mut self) -> &mut VirtualTwinaxBus {
        &mut self.twinax_bus
    }

    /// Simulates a host data transfer to the attached operator display.
    pub fn write_operator_display(&mut self, text: &str) -> bool {
        if !self.twinax_bus.send_to_station(text.as_bytes()) {
            return false;
        }
        self.operator_console.write_text(text);
        true
    }

    /// Simulates keyboard data returned by the operator station to the host.
    /// A successful keyboard transfer requests the workstation interrupt.
    pub fn receive_operator_keys(&mut self, keys: &[TerminalKey]) -> bool {
        if keys.is_empty() || !self.twinax_bus.receive_from_station(keys) {
            return false;
        }
        for key in keys.iter() {
            self.operator_console.queue_key(*key);
            if *key == TerminalKey::Attention {
                self.twinax_bus.signal_attention();
            }
            let aid = terminal::terminal_key_aid(key);
            if aid != 0 {
                self.operator_console.set_pending_aid(aid);
            }
        }
        self.cp.request_interrupt(4);
        true
    }

    pub fn diskette_controller(&self) -> &DisketteController {
        &self.diskette
    }

    pub fn diskette_controller_mut(&mut self) -> &mut DisketteController {
        &mut self.diskette
    }

    pub fn mount_diskette_imd(&mut self, bytes: &[u8]) -> Result<(), DisketteError> {
        self.diskette.mount_imd(bytes)
    }

    pub fn mount_diskette_imd_file(
        &mut self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), DisketteError> {
        self.diskette.mount_imd_file(path)
    }

    /// Starts a diskette-to-main-storage read serviced one byte per
    /// `cycle_steal` call.
    pub fn start_diskette_read(
        &mut self,
        cylinder: u8,
        head: u8,
        sector: u8,
        destination: usize,
    ) -> Result<(), channel::ChannelError> {
        let record = self.diskette.read_sector(cylinder, head, sector)?;
        let bytes = record
            .data()
            .ok_or(DisketteError::SectorUnavailable {
                cylinder,
                head,
                sector,
            })?
            .to_vec();
        self.channel.start_cycle_steal(
            bytes,
            ChannelTarget::MainStorage {
                byte_address: destination,
            },
        )
    }

    /// Starts a fixed-disk-to-main-storage read serviced one byte per
    /// `cycle_steal` call.
    pub fn start_fixed_disk_read(
        &mut self,
        cylinder: u16,
        head: u8,
        sector: u8,
        destination: usize,
    ) -> Result<(), channel::ChannelError> {
        let bytes = self
            .fixed_disk
            .read_sector(cylinder, head, sector)?
            .to_vec();
        self.channel.start_cycle_steal(
            bytes,
            ChannelTarget::MainStorage {
                byte_address: destination,
            },
        )
    }

    /// Starts an explicitly addressed raw program transfer from the fixed disk
    /// into main storage. This is a low-level loader primitive; the SSP directory,
    /// module header and normal CP-driven MSIPL sequence are not decoded here.
    pub fn begin_main_storage_program_load(
        &mut self,
        cylinder: u16,
        head: u8,
        sector: u8,
        length: usize,
        load_address: usize,
        entry_point: u32,
    ) -> Result<IplState, IplError> {
        let end = load_address
            .checked_add(length)
            .filter(|&end| end <= self.memory.len());
        if length == 0 || end.is_none() {
            return Err(IplError::InvalidMainStorageRange {
                load_address,
                length,
                storage_size: self.memory.len(),
            });
        }

        let bytes = self
            .fixed_disk
            .read_bytes_from(cylinder, head, sector, length)?
            .to_vec();
        self.channel.start_cycle_steal(
            bytes,
            ChannelTarget::MainStorage {
                byte_address: load_address,
            },
        )?;
        self.ipl_state = IplState::MainStorageTransferInProgress {
            transferred: 0,
            total: length,
            load_address,
            entry_point,
        };
        Ok(self.ipl_state)
    }

    /// Completes an explicitly addressed raw fixed-disk program transfer.
    /// This is useful for testing programs after MSIPL has selected an image.
    pub fn load_main_storage_program_from_fixed_disk(
        &mut self,
        cylinder: u16,
        head: u8,
        sector: u8,
        length: usize,
        load_address: usize,
        entry_point: u32,
    ) -> Result<IplState, IplError> {
        self.begin_main_storage_program_load(
            cylinder,
            head,
            sector,
            length,
            load_address,
            entry_point,
        )?;
        while self.channel.is_busy() {
            self.cycle_steal()?;
        }
        Ok(self.ipl_state)
    }

    pub fn ipl_state(&self) -> IplState {
        self.ipl_state
    }

    /// Performs the first documented CSIPL diskette transfer. The CP currently
    /// receives the bootstrap words; executing those microinstructions is a
    /// later step in the emulator.
    pub fn load_csipl_bootstrap_from_diskette(&mut self) -> Result<IplState, IplError> {
        self.begin_csipl_bootstrap_from_diskette()?;
        while self.channel.is_busy() {
            self.cycle_steal()?;
        }
        Ok(self.ipl_state)
    }

    /// Starts a byte-wise cycle-steal transfer of the diagnostic CSIPL block.
    pub fn begin_csipl_bootstrap_from_diskette(&mut self) -> Result<IplState, IplError> {
        let bytes = ipl::read_csipl_bootstrap(&mut self.diskette)?;
        self.channel
            .start_cycle_steal(bytes, ChannelTarget::ControlStorage { byte_address: 0 })?;
        self.cp.begin_csipl_transfer();
        let total = self
            .channel
            .transfer_progress()
            .map_or(0, |progress| progress.total);
        self.ipl_state = IplState::CsiplTransferInProgress {
            transferred: 0,
            total,
        };
        Ok(self.ipl_state)
    }

    pub fn reset(&mut self, entry_point: u32) {
        self.msp.reset(entry_point);
        self.cp = ControlProcessor::default();
        self.channel = IoChannel::default();
        self.ipl_state = IplState::NotStarted;
        self.operator_console = OperatorConsole::default();
        self.twinax_bus = VirtualTwinaxBus::default();
        self.cp_diskette_queue.clear();
        self.cp_diskette_expect_data = false;
        self.cp_diskette_sec_idx = 1;
        self.cp_dsk_cyl = 0;
        self.cp_dsk_head = 0;
        self.cp_dsk_ptr = 0;
        self.cp_dsk_active = false;
        self.cp_dsk_int1 = false;
        self.cp_dsk_check = false;
        self.cp_dsk_int4 = false;
        self.cp_last_da = 0;
        self.cp_display_adapter.reset();
    }

    /// Executes one MSP step.
    pub fn step(&mut self) -> Result<StepOutcome, MspError> {
        let outcome = self.msp.step(&mut self.memory)?;
        if let StepOutcome::SupervisorCall {
            address,
            interrupt_level,
            function,
            q,
        } = outcome
        {
            // Supervisor calls whose data lives outside the MSP are serviced
            // directly at machine level (manual 3-40 to 3-49, 3-52, 3-83).
            // All others raise the modeled level-5 CP interrupt and leave
            // the MSP suspended for the control storage supervisor.
            match function {
                0x00 => {
                    // General wait: record the 16-bit condition mask from
                    // the inline parameters (bytes 4-5). A later general
                    // post does not satisfy it retroactively.
                    self.general_wait_mask = Some(self.read_inline_u16(address));
                    self.cp.request_interrupt(interrupt_level);
                }
                0x01 => {
                    // General post by this task: wake the waiter if any
                    // waited-on condition is posted, then continue.
                    let mask = self.read_inline_u16(address);
                    let _ = self.post_general_wait(mask);
                    self.msp.resume_from_control_processor();
                }
                0x02 => {
                    // Event wait (specific): complete at once when bit 1 of
                    // the mask's second byte is set. XR1=0 (multiple wait)
                    // needs the task's event list, which is not modeled, so
                    // it stays suspended like other SVCs.
                    let xr1 = self.msp.registers.index_registers[0];
                    if xr1 != 0 {
                        let second = self.event_mask_second_byte(xr1 as u32, q & 0x04 != 0);
                        if second & 0x40 != 0 {
                            self.msp.resume_from_control_processor();
                        } else {
                            self.event_wait_address = Some(xr1 as u32);
                            self.cp.request_interrupt(interrupt_level);
                        }
                    } else {
                        self.cp.request_interrupt(interrupt_level);
                    }
                }
                0x03 => {
                    // Event post by this task: complete the mask named in
                    // XR1 (real storage) and continue.
                    let xr1 = self.msp.registers.index_registers[0] as u32;
                    let code = self.memory.read(address as usize + 4).unwrap_or(0) & 0x0f;
                    let _ = self.post_event(xr1, code);
                    self.msp.resume_from_control_processor();
                }
                0x09 => {
                    self.msp.registers.index_registers[0] = self.cp.ce_data_switches;
                    self.msp.resume_from_control_processor();
                }
                0x0c => {
                    let atrs = self.task_atr_template;
                    self.msp.load_task_atrs(&atrs);
                    self.msp.resume_from_control_processor();
                }
                0x2e => {
                    // Time of day in timer units (CP I/O clock ticks while
                    // the clocks are enabled) returned in XR1 (high) / XR2.
                    let units = self.cp.timer_steps;
                    self.msp.registers.index_registers[0] = (units >> 16) as u16;
                    self.msp.registers.index_registers[1] = units as u16;
                    self.msp.resume_from_control_processor();
                }
                0x23 => {
                    // Test and set (manual 3-71): XR1 addresses (minus one)
                    // the byte whose mask bit (inline parameter 1) is tested
                    // and set. Already set + Q bit 7: return with PSR test
                    // false. Already set otherwise: general wait on the
                    // test-and-set failure condition (mask bit 0x2000).
                    let xr1 = self.msp.registers.index_registers[0] as u32;
                    let target = xr1.wrapping_add(1);
                    let mask = (self.read_inline_u16(address) >> 8) as u8;
                    let physical = if q & 0x04 != 0 {
                        Some(target) // Q bit 5: byte is in real storage
                    } else {
                        self.msp.translate_task_address(target)
                    };
                    match physical.and_then(|a| self.memory.read(a as usize).ok()) {
                        Some(byte) if byte & mask == 0 => {
                            let _ = self.memory.write(physical.unwrap() as usize, byte | mask);
                            self.msp.resume_from_control_processor();
                        }
                        Some(_) if q & 0x01 != 0 => {
                            self.msp.registers.psr |= 0x10; // PSR test false
                            self.msp.resume_from_control_processor();
                        }
                        Some(_) => {
                            self.general_wait_mask = Some(0x2000);
                            self.cp.request_interrupt(interrupt_level);
                        }
                        None => self.cp.request_interrupt(interrupt_level),
                    }
                }
                0x2a if q & 0x10 == 0 => {
                    // Move data (manual 3-78) within the calling task (both
                    // task IDs zero): copy ARR bytes from XR1 to XR2 through
                    // task translation. Cross-task moves and SCT ATRs need
                    // other tasks' TCBs, which are not modeled.
                    let ids = self.read_inline_u16(address);
                    let length = self.msp.registers.arr;
                    let moved = ids == 0
                        && (1..=32767).contains(&length)
                        && self.move_within_task(
                            self.msp.registers.index_registers[0] as u32,
                            self.msp.registers.index_registers[1] as u32,
                            length,
                        );
                    if moved {
                        self.msp.resume_from_control_processor();
                    } else {
                        self.cp.request_interrupt(interrupt_level);
                    }
                }
                _ => self.cp.request_interrupt(interrupt_level),
            }
        }
        Ok(outcome)
    }

    /// Reads the two inline parameter bytes following an SVC at `address`
    /// as a big-endian u16. Instruction fetch translation (PMR bit 4) is
    /// honored so inline bytes are read from the physical page.
    fn read_inline_u16(&self, address: u32) -> u16 {
        let byte = |offset: u32| {
            let virtual_address = address.wrapping_add(offset);
            let physical = if self.msp.registers.program_mode & 0x08 != 0 {
                self.msp.translate_task_address(virtual_address)
                    .unwrap_or(virtual_address)
            } else {
                virtual_address
            };
            self.memory.read(physical as usize).unwrap_or(0)
        };
        (u16::from(byte(3)) << 8) | u16::from(byte(4))
    }

    /// Second byte of an event control mask. With `real` (Q bit 5) the
    /// address is physical; otherwise it is translated through the task
    /// ATRs (a protected page reads as zero, i.e. not complete).
    fn event_mask_second_byte(&self, xr1: u32, real: bool) -> u8 {
        let second = xr1.wrapping_add(1);
        let physical = if real {
            Some(second)
        } else {
            self.msp.translate_task_address(second)
        };
        physical
            .and_then(|address| self.memory.read(address as usize).ok())
            .unwrap_or(0)
    }

    /// Copies `length` bytes between two virtual addresses translated
    /// through the task ATRs (SVC 2A within the calling task).
    fn move_within_task(&mut self, from: u32, to: u32, length: u32) -> bool {
        let physical = |address: u32| self.msp.translate_task_address(address);
        let mut bytes = Vec::with_capacity(length as usize);
        for offset in 0..length {
            let Some(address) = physical(from.wrapping_add(offset)) else { return false };
            match self.memory.read(address as usize) {
                Ok(byte) => bytes.push(byte),
                Err(_) => return false,
            }
        }
        for (offset, byte) in bytes.iter().enumerate() {
            let Some(address) = physical(to.wrapping_add(offset as u32)) else { return false };
            if self.memory.write(address as usize, *byte).is_err() {
                return false;
            }
        }
        true
    }

    /// General post (SVC 01 semantics) from another task: if any condition
    /// in the current general wait mask is posted, the waiting MSP task is
    /// made ready. Returns whether the waiter was posted. A general post
    /// issued before the wait never satisfies it retroactively.
    pub fn post_general_wait(&mut self, mask: u16) -> bool {
        match self.general_wait_mask {
            Some(waiting) if waiting & mask != 0 => {
                self.general_wait_mask = None;
                self.msp.resume_from_control_processor();
                true
            }
            _ => false,
        }
    }

    /// Event post (SVC 03 semantics) from another task: writes `0x4n`
    /// (n = completion code) into the second byte of the event control
    /// mask at `xr1` (real storage) and resumes an event wait on it.
    /// Returns false only if the mask byte cannot be written. Action
    /// control element queues are not modeled, so the post always applies.
    pub fn post_event(&mut self, xr1: u32, completion_code: u8) -> bool {
        let second = xr1.wrapping_add(1);
        if self.memory.write(second as usize, 0x40 | (completion_code & 0x0f)).is_err() {
            return false;
        }
        if self.event_wait_address == Some(xr1) {
            self.event_wait_address = None;
            self.msp.resume_from_control_processor();
        }
        true
    }

    /// Runs at most `max_steps` instructions and returns the number attempted.
    pub fn run_for(&mut self, max_steps: usize) -> Result<usize, MspError> {
        let mut attempted = 0;
        while attempted < max_steps {
            let outcome = self.step()?;
            attempted += 1;
            if !matches!(outcome, StepOutcome::Executed { .. }) {
                break;
            }
        }

        Ok(attempted)
    }
}

#[cfg(test)]
mod tests {
    use super::{ipl::IplState, memory::Memory, msp::StepOutcome, terminal::TerminalKey, System34};

    #[test]
    fn machine_executes_a_valid_noop_register_instruction() {
        let mut memory = Memory::new(1);
        memory.load(0, &[0x34, 0x00, 0x00, 0x00]).unwrap();
        let mut machine = System34::new(memory);

        assert!(matches!(machine.step(), Ok(StepOutcome::Executed { .. })));
    }

    #[test]
    fn svc09_returns_the_address_data_switches_in_xr1_and_resumes() {
        let mut memory = Memory::new(1);
        // SVC 09 at 0; MVI 0xCD -> 0x0040 at 3 proves the MSP resumed.
        memory.load(0, &[0xf4, 0x00, 0x09, 0x3c, 0xcd, 0x00, 0x40]).unwrap();
        let mut machine = System34::new(memory);
        machine.cp_mut().ce_data_switches = 0xBEEF;

        assert!(matches!(
            machine.step(),
            Ok(StepOutcome::SupervisorCall { function: 0x09, .. })
        ));
        assert_eq!(machine.msp().registers.index_registers[0], 0xBEEF);
        assert!(matches!(machine.step(), Ok(StepOutcome::Executed { .. })));
        assert_eq!(machine.memory().read(0x40), Ok(0xCD));
    }

    #[test]
    fn svc0c_loads_the_task_atrs_and_resumes() {
        let mut memory = Memory::new(4);
        // SVC 0C at 0; MVI 0xAB -> virtual 0x0010 at 3 (operand 1 translated).
        memory.load(0, &[0xf4, 0x00, 0x0c, 0x3c, 0xab, 0x00, 0x10]).unwrap();
        let mut machine = System34::new(memory);
        let mut atrs = [0xff; 32];
        atrs[0] = 1;
        machine.set_task_atrs(atrs);
        machine.msp_mut().registers.program_mode = 0x02; // operand 1 translated

        assert!(matches!(
            machine.step(),
            Ok(StepOutcome::SupervisorCall { function: 0x0c, .. })
        ));
        assert_eq!(machine.msp().task_atrs[0], 1);
        assert!(matches!(machine.step(), Ok(StepOutcome::Executed { .. })));
        assert_eq!(machine.memory().read(0x0810), Ok(0xAB));
    }

    #[test]
    fn svc02_event_wait_completes_at_once_when_the_mask_is_posted() {
        let mut memory = Memory::new(1);
        memory.load(0, &[0xf4, 0x00, 0x02, 0x3c, 0xcd, 0x00, 0x40]).unwrap();
        memory.write(0x0101, 0x40).unwrap(); // second mask byte: complete
        let mut machine = System34::new(memory);
        machine.msp_mut().registers.index_registers[0] = 0x0100;

        assert!(matches!(
            machine.step(),
            Ok(StepOutcome::SupervisorCall { function: 0x02, .. })
        ));
        assert!(matches!(machine.step(), Ok(StepOutcome::Executed { .. })));
        assert_eq!(machine.memory().read(0x40), Ok(0xCD));
    }

    #[test]
    fn svc02_unsatisfied_wait_is_completed_by_an_event_post() {
        let mut memory = Memory::new(1);
        memory.load(0, &[0xf4, 0x00, 0x02, 0x3c, 0xcd, 0x00, 0x40]).unwrap();
        let mut machine = System34::new(memory);
        machine.msp_mut().registers.index_registers[0] = 0x0100;

        machine.step().unwrap();
        assert_eq!(machine.step(), Ok(StepOutcome::WaitingForControlProcessor));

        assert!(machine.post_event(0x0100, 4));
        assert_eq!(machine.memory().read(0x0101), Ok(0x44));
        assert!(matches!(machine.step(), Ok(StepOutcome::Executed { .. })));
        assert_eq!(machine.memory().read(0x40), Ok(0xCD));
    }

    #[test]
    fn svc03_program_post_writes_the_completion_code_and_continues() {
        let mut memory = Memory::new(1);
        // SVC 03, inline device byte 0x48, inline byte2 0x84 (code 4).
        memory
            .load(0, &[0xf4, 0x00, 0x03, 0x48, 0x84, 0x3c, 0xcd, 0x00, 0x40])
            .unwrap();
        let mut machine = System34::new(memory);
        machine.msp_mut().registers.index_registers[0] = 0x0100;

        machine.step().unwrap();

        assert_eq!(machine.memory().read(0x0101), Ok(0x44));
        assert!(matches!(machine.step(), Ok(StepOutcome::Executed { .. })));
    }

    #[test]
    fn svc00_general_wait_is_released_only_by_a_matching_post() {
        let mut memory = Memory::new(1);
        // SVC 00 with inline mask 0x0080 at 0; MVI at 5.
        memory
            .load(0, &[0xf4, 0x00, 0x00, 0x00, 0x80, 0x3c, 0xcd, 0x00, 0x40])
            .unwrap();
        let mut machine = System34::new(memory);

        machine.step().unwrap();
        assert_eq!(machine.step(), Ok(StepOutcome::WaitingForControlProcessor));

        assert!(!machine.post_general_wait(0x0040)); // different condition
        assert_eq!(machine.step(), Ok(StepOutcome::WaitingForControlProcessor));

        assert!(machine.post_general_wait(0x0080));
        assert!(matches!(machine.step(), Ok(StepOutcome::Executed { .. })));
        assert_eq!(machine.memory().read(0x40), Ok(0xCD));
    }

    #[test]
    fn svc23_test_and_set_sets_a_clear_bit_and_resumes() {
        let mut memory = Memory::new(1);
        memory.load(0, &[0xf4, 0x04, 0x23, 0x02, 0x3c, 0xcd, 0x00, 0x40]).unwrap();
        let mut machine = System34::new(memory);
        machine.msp_mut().registers.index_registers[0] = 0x005b;

        machine.step().unwrap();

        assert_eq!(machine.memory().read(0x005c), Ok(0x02));
        assert!(matches!(machine.step(), Ok(StepOutcome::Executed { .. })));
    }

    #[test]
    fn svc23_with_bit_set_and_no_wait_returns_test_false() {
        let mut memory = Memory::new(1);
        memory.load(0, &[0xf4, 0x05, 0x23, 0x02]).unwrap();
        memory.write(0x005c, 0xff).unwrap();
        let mut machine = System34::new(memory);
        machine.msp_mut().registers.index_registers[0] = 0x005b;
        machine.msp_mut().registers.psr = 0;

        machine.step().unwrap();

        assert_ne!(machine.msp().registers.psr & 0x10, 0); // PSR test false
    }

    #[test]
    fn svc23_with_bit_set_waits_for_the_test_and_set_failure_post() {
        let mut memory = Memory::new(1);
        memory.load(0, &[0xf4, 0x04, 0x23, 0x02, 0x3c, 0xcd, 0x00, 0x40]).unwrap();
        memory.write(0x005c, 0x02).unwrap();
        let mut machine = System34::new(memory);
        machine.msp_mut().registers.index_registers[0] = 0x005b;

        machine.step().unwrap();
        assert_eq!(machine.step(), Ok(StepOutcome::WaitingForControlProcessor));

        // Owner clears the bit and posts the failure condition (manual 3-71).
        machine.memory_mut().write(0x005c, 0x00).unwrap();
        assert!(machine.post_general_wait(0x2000));
        assert!(matches!(machine.step(), Ok(StepOutcome::Executed { .. })));
    }

    #[test]
    fn svc2a_moves_data_within_the_calling_task() {
        let mut memory = Memory::new(1);
        memory.load(0, &[0xf4, 0x00, 0x2a, 0x00, 0x00]).unwrap();
        memory.load(0x0200, &[0x11, 0x22, 0x33, 0x44]).unwrap();
        let mut machine = System34::new(memory);
        machine.msp_mut().registers.index_registers[0] = 0x0200;
        machine.msp_mut().registers.index_registers[1] = 0x0300;
        machine.msp_mut().registers.arr = 4;

        machine.step().unwrap();

        assert_eq!(machine.memory().read(0x0300), Ok(0x11));
        assert_eq!(machine.memory().read(0x0303), Ok(0x44));
    }

    #[test]
    fn svc2e_returns_the_timer_units_in_xr1_xr2_and_resumes() {
        let mut memory = Memory::new(1);
        memory.load(0, &[0xf4, 0x00, 0x2e]).unwrap();
        let mut machine = System34::new(memory);
        machine.cp_mut().timer_steps = 0x1_2345;

        assert!(matches!(
            machine.step(),
            Ok(StepOutcome::SupervisorCall { function: 0x2e, .. })
        ));
        assert_eq!(machine.msp().registers.index_registers[0], 0x0001);
        assert_eq!(machine.msp().registers.index_registers[1], 0x2345);
    }

    #[test]
    fn mplf_bea8_resets_and_stops_the_msp_until_beab_starts_it() {
        let mut memory = Memory::new(1);
        memory.load(0, &[0x3c, 0x5a, 0x00, 0x20]).unwrap(); // MVI at entry 0
        let mut machine = System34::new(memory);
        machine.cp_mut().control_storage[0] = 0xBEA8; // reset MSP
        machine.cp_mut().control_storage[1] = 0xBEAB; // start MSP

        machine.step_control_processor().unwrap();
        assert_eq!(
            machine.step(),
            Ok(StepOutcome::WaitingForControlProcessor)
        );

        machine.step_control_processor().unwrap();
        assert!(matches!(machine.step(), Ok(StepOutcome::Executed { .. })));
        assert_eq!(machine.memory().read(0x20), Ok(0x5A));
    }

    #[test]
    fn run_for_with_zero_steps_does_not_execute() {
        let mut machine = System34::new(Memory::new(1));

        assert_eq!(machine.run_for(0), Ok(0));
        assert_eq!(machine.msp().registers.iar, 0);
    }

    #[test]
    fn machine_loads_the_first_csipl_block_from_imd() {
        let mut image = b"IMD fixture\x1a".to_vec();
        image.extend_from_slice(&[0, 0, 0, 1, 5, 1, 1]);
        image.extend(std::iter::repeat_n(0xa5, 4096));
        let mut machine = System34::new(Memory::new(48));
        machine.mount_diskette_imd(&image).unwrap();

        assert_eq!(
            machine.load_csipl_bootstrap_from_diskette(),
            Ok(IplState::CsiplBootstrapLoaded {
                bytes: 4096,
                words: 2048,
            })
        );
        assert_eq!(machine.cp().control_storage[0], 0xa5a5);
        assert_eq!(machine.fetch_control_store_word(), Ok((0, 0xa5a5)));
        assert_eq!(machine.cp().microaddress(), 1);
    }

    #[test]
    fn operator_console_io_is_attached_to_the_virtual_bus_and_cp_interrupts() {
        let mut machine = System34::new(Memory::new(48));

        assert!(machine.write_operator_display("HELLO"));
        assert_eq!(
            &machine.operator_console().screen()[0][..5],
            &['H', 'E', 'L', 'L', 'O']
        );
        assert_eq!(machine.virtual_twinax_bus().host_bytes_sent(), 5);

        assert!(machine.receive_operator_keys(&[TerminalKey::Character('A')]));
        assert_eq!(
            machine.operator_console_mut().read_key(),
            Some(TerminalKey::Character('A'))
        );
        assert_eq!(machine.cp().pending_interrupt(), Some(4));
        assert_eq!(machine.virtual_twinax_bus().keyboard_events_received(), 1);

        machine.virtual_twinax_bus_mut().set_online(false);
        assert!(!machine.write_operator_display("offline"));
        assert!(!machine.receive_operator_keys(&[TerminalKey::Enter]));
    }

    #[test]
    fn csipl_bootstrap_moves_one_byte_per_cycle_steal_and_updates_state() {
        let mut image = b"IMD fixture\x1a".to_vec();
        image.extend_from_slice(&[0, 0, 0, 1, 5, 1, 1]);
        image.extend(std::iter::repeat_n(0x5a, 4096));
        let mut machine = System34::new(Memory::new(48));
        machine.mount_diskette_imd(&image).unwrap();

        assert_eq!(
            machine.begin_csipl_bootstrap_from_diskette(),
            Ok(IplState::CsiplTransferInProgress {
                transferred: 0,
                total: 4096,
            })
        );
        assert_eq!(machine.cycle_steal().unwrap().transferred, 1);
        assert_eq!(machine.cycle_steal().unwrap().transferred, 2);
        assert_eq!(machine.cp().csipl_words_loaded, 1);
        assert_eq!(
            machine.ipl_state(),
            IplState::CsiplTransferInProgress {
                transferred: 2,
                total: 4096,
            }
        );

        while machine.io_channel().is_busy() {
            machine.cycle_steal().unwrap();
        }
        assert_eq!(
            machine.ipl_state(),
            IplState::CsiplBootstrapLoaded {
                bytes: 4096,
                words: 2048,
            }
        );
        assert_eq!(machine.cp().control_storage[2047], 0x5a5a);
    }

    #[test]
    fn diskette_reads_use_the_channel_cycle_steal_path() {
        let mut image = b"IMD channel fixture\x1a".to_vec();
        image.extend_from_slice(&[0, 1, 0, 1, 0, 1, 1]);
        image.extend(std::iter::repeat_n(0x3c, 128));
        let mut machine = System34::new(Memory::new(48));
        machine.mount_diskette_imd(&image).unwrap();

        machine.start_diskette_read(1, 0, 1, 0x100).unwrap();
        assert_eq!(machine.memory().read(0x100), Ok(0));
        machine.cycle_steal().unwrap();
        assert_eq!(machine.memory().read(0x100), Ok(0x3c));
        while machine.io_channel().is_busy() {
            machine.cycle_steal().unwrap();
        }
        assert_eq!(machine.memory().read(0x17f), Ok(0x3c));
    }

    #[test]
    fn fixed_disk_reads_use_the_channel_cycle_steal_path() {
        use super::disk::{DiskGeometry, FixedDiskImage};

        let geometry = DiskGeometry::new(1, 1, 2, 128).unwrap();
        let mut image = FixedDiskImage::blank(geometry).unwrap();
        image.write_sector(0, 0, 1, &[0xa7; 128]).unwrap();
        let mut machine = System34::new(Memory::new(48));
        machine.fixed_disk_controller_mut().mount(image);

        machine.start_fixed_disk_read(0, 0, 1, 0x200).unwrap();
        while machine.io_channel().is_busy() {
            machine.cycle_steal().unwrap();
        }
        assert_eq!(machine.memory().read(0x200), Ok(0xa7));
        assert_eq!(machine.memory().read(0x27f), Ok(0xa7));
    }

    #[test]
    fn raw_fixed_disk_program_load_places_bytes_and_sets_the_msp_entry_point() {
        use super::disk::{DiskGeometry, FixedDiskImage};

        let geometry = DiskGeometry::new(1, 1, 2, 128).unwrap();
        let mut image = FixedDiskImage::blank(geometry).unwrap();
        let mut boot_sector = [0; 128];
        boot_sector[..4].copy_from_slice(&[0x34, 0, 0, 0]);
        image.write_sector(0, 0, 0, &boot_sector).unwrap();
        let mut machine = System34::new(Memory::new(48));
        machine.fixed_disk_controller_mut().mount(image);

        assert_eq!(
            machine.load_main_storage_program_from_fixed_disk(0, 0, 0, 4, 0, 0),
            Ok(IplState::MainStorageProgramLoaded {
                bytes: 4,
                load_address: 0,
                entry_point: 0,
            })
        );
        assert_eq!(machine.memory().read(0), Ok(0x34));
        assert_eq!(machine.msp().registers.iar, 0);
        assert_eq!(machine.run_for(1), Ok(1));
    }
    #[test]
    fn function_keys_queue_and_set_aid() {
        let mut machine = System34::new(Memory::new(48));
        assert!(machine.receive_operator_keys(&[TerminalKey::Function(1)]));
        assert_eq!(machine.operator_console().pending_aid(), 0x31);
        assert_eq!(machine.operator_console().pending_keys(), 1);
        assert!(machine.receive_operator_keys(&[TerminalKey::Function(12)]));
        assert_eq!(machine.operator_console().pending_aid(), 0x3C);
        assert!(machine.receive_operator_keys(&[TerminalKey::Enter]));
        assert_eq!(machine.operator_console().pending_aid(), 0xF1);
        assert!(machine.receive_operator_keys(&[TerminalKey::ProgramAttention(2)]));
        assert_eq!(machine.operator_console().pending_aid(), 0x6E);
    }

    fn synthetic_diskette_image() -> Vec<u8> {
        let mut image = b"IMD fixture\x1a".to_vec();
        // C0/H0/R1: 4096-byte CSIPL sector of zeros.
        image.extend_from_slice(&[0, 0, 0, 1, 5, 1, 1]);
        image.extend(std::iter::repeat_n(0u8, 4096));
        // C1/H0/R1..R8: 512-byte sectors, R1 payload = 1,2,3,...
        image.extend_from_slice(&[0, 1, 0, 8, 2]);
        image.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        for sec in 1..=8u8 {
            image.push(1);
            for i in 0..512u16 {
                image.push(if sec == 1 { ((i + 1) & 0xFF) as u8 } else { 0 });
            }
        }
        image
    }

    #[test]
    fn diskette_programmed_reads_deliver_framed_sector_bytes() {
        let mut machine = System34::new(Memory::new(48));
        machine.mount_diskette_imd(&synthetic_diskette_image()).unwrap();
        let words: [u16; 15] = [
            0xA0D0, // DA=D0
            0xAF02, // R7H=02 (seek direction)
            0xB48F, // IOCL mod4 seek -> cylinder 1
            0xA103, // R1L=03 control byte
            0xB181, // IOCL mod1 control -> head 0
            0xBB41, // sense FF -> R1L
            0xB141, // read data -> R1L (FE address mark)
            0xB141, // read data -> R1L (cylinder = 1)
            0xB14A, // read data -> R2H (head = 0)
            0xB142, // read data -> R2L (sector = 1)
            0xB14B, // read data -> R3H (size code = 2)
            0xB14B, // read data -> R3H (ID CRC byte 1)
            0xB14B, // read data -> R3H (ID CRC byte 2)
            0xB141, // read data -> R1L (FB data mark)
            0xB141, // read data -> R1L (payload[0] = 1)
        ];
        for (i, w) in words.iter().enumerate() {
            machine.cp_mut().control_storage[i] = *w;
        }
        let step = |m: &mut System34, n: usize| {
            for _ in 0..n {
                m.step_control_processor().unwrap();
            }
        };
        step(&mut machine, 6);
        assert_eq!(machine.cp().lsr[1] & 0xFF, 0xFF); // sense FF
        step(&mut machine, 1);
        assert_eq!(machine.cp().lsr[1] & 0xFF, 0xFE); // address mark
        step(&mut machine, 1);
        assert_eq!(machine.cp().lsr[1] & 0xFF, 0x01); // cylinder
        step(&mut machine, 1);
        assert_eq!((machine.cp().lsr[2] >> 8) & 0xFF, 0x00); // head
        step(&mut machine, 1);
        assert_eq!(machine.cp().lsr[2] & 0xFF, 0x01); // sector
        step(&mut machine, 1);
        assert_eq!((machine.cp().lsr[3] >> 8) & 0xFF, 0x02); // size code
        step(&mut machine, 2); // two ID CRC bytes into R3H
        step(&mut machine, 1);
        assert_eq!(machine.cp().lsr[1] & 0xFF, 0xFB); // data mark
        step(&mut machine, 1);
        assert_eq!(machine.cp().lsr[1] & 0xFF, 0x01); // payload[0]
    }

    #[test]
    fn run_control_processor_reports_tight_loop() {
        let mut machine = System34::new(Memory::new(48));
        machine.cp_mut().control_storage[0] = 0x0000; // BRA 0000 self-loop
        assert_eq!(
            machine.run_control_processor(100_000),
            Err(crate::system34::cp::ControlStorageError::TightLoop { address: 0 })
        );
    }

    #[test]
    fn run_control_processor_reports_zero_word_runaway() {
        let mut machine = System34::new(Memory::new(48));
        machine.cp_mut().lsr[crate::system34::cp::MAIN_LEVEL_MAR_LSR] = 0x3800; // zeroed space
        assert_eq!(
            machine.run_control_processor(100_000),
            Err(crate::system34::cp::ControlStorageError::ZeroWord { address: 0x3800 })
        );
    }

    #[test]
    fn channel_b380_enables_extended_timeout_without_dma() {
        // B380 is IOCL modifier 3 to the channel: "enable extended
        // time-out" (manual 2-92). It must not transfer a diskette sector
        // or overwrite control storage; DIAGB1 loads sectors with
        // programmed IOS reads instead.
        let mut machine = System34::new(Memory::new(48));
        machine.mount_diskette_imd(&synthetic_diskette_image()).unwrap();
        let words: [u16; 5] = [
            0xA908, // R1H=08
            0xA100, // R1L=00 -> R1=0800 (would-be dst in the old model)
            0xE192, // LSR18 (level1 WR2) = R1 (E-move dest18 src1)
            0xA000, // DA=00 (channel)
            0xB380, // IOCL mod3 to channel: enable extended time-out
        ];
        for (i, w) in words.iter().enumerate() {
            machine.cp_mut().control_storage[i] = *w;
        }
        machine.cp_mut().control_storage[0x800] = 0xBEEF;
        for _ in 0..5 {
            machine.step_control_processor().unwrap();
        }
        assert!(!machine.io_channel().is_busy());
        assert_eq!(machine.cp().control_storage[0x800], 0xBEEF);
        assert_eq!(machine.cp().lsr[18], 0x0800);
    }

    #[test]
    #[ignore]
    fn diag_b1_probe_cs0800() {
        let mut machine = System34::new(Memory::new(48));
        machine.mount_diskette_imd_file("DIAGB1.IMD").unwrap();
        machine.load_csipl_bootstrap_from_diskette().unwrap();
        for _ in 0..3_000_000 {
            machine.step_control_processor().unwrap();
        }
        eprintln!("CS0800..0810: {:04X?}", &machine.cp().control_storage[0x800..0x810]);
        eprintln!("CS3F00..3F10: {:04X?}", &machine.cp().control_storage[0x3F00..0x3F10]);
        eprintln!("MAR={:04X} active={:02X}", machine.cp().microaddress(), machine.cp().active_mar_lsr);
        let cs = &machine.cp().control_storage;
        for region in [(0x800usize, 0x1000usize), (0x1000, 0x4000)] {
            let (mut da, mut tim, mut bfa8) = (Vec::new(), Vec::new(), Vec::new());
            for a in region.0..region.1.min(cs.len()) {
                let x = cs[a];
                if x>>12==0xA && ((x>>8)&7)==0 && (x&0x800)==0 { da.push((x&0xff, a)); }
                if x>>4==0xB66 { tim.push(a); }
                if x>>4==0xB76 { tim.push(a); }
                if x==0xBFA8 { bfa8.push(a); }
            }
            eprintln!("region {:04X}: DA loads={:02X?} timer_sense={} BFA8={}", region.0,
                da.iter().map(|(d,_)| *d).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>(),
                tim.len(), bfa8.len());
            let _ = da;
        }
    }

    /// DIAGB1 CSIPL boot probe (ignored; needs DIAGB1.IMD in the cwd).
    ///
    /// Boot progress, localized 2026-12: the loader finds cylinder 1 and
    /// copies its 8 sectors. With BFAB corrected to the manual semantics
    /// (disable I/O clocks, no invented level-2 request), real CRCs in
    /// the framing, 14-bit SAR truncation with check latch, and the
    /// MAR/MAB latch masking on MVR loads, execution completes the
    /// relocation passes at 0B8E (E188 jumps 1FFF -> 0EFF -> FDFF all
    /// land on relocated code) and the store sweep at 0D4C, then loops
    /// in the diagnostic dispatch at 0300 (fixed trampoline calls to
    /// the switch-sense subroutine at 04A1, counters R0/R1, exit
    /// chunk at 032B incrementing R1L). MSP never starts within
    /// 30M steps (IAR=0, PMR=0): the remaining divergence is the
    /// dispatch/test-loop exit condition, now traced end to end:
    /// the chunk at 026A sets R3H=FF (ABFF) right before entering
    /// the loop at 0301; the exit path (switch-sense subroutine at
    /// 0487 taking its fallthrough sense path, RETRN to 0329 ->
    /// exit chunk at 032B) requires R3H bit7=0, while the INC path
    /// at 0498 (taken when bit7=1) rewrites MAB to R5+1=032A and
    /// loops. The ABFF chunk is entered via fallthrough from the
    /// C100 compare at 025A (R0H=01 there, copied from the MAR by
    /// E880 at 0120 during the preceding chunk); mid-run switch
    /// changes do not help while R3H bits 6/7 keep both sense paths
    /// unreachable. (An Enter-key injection experiment confirmed the
    /// level-4 handler runs and returns with loader state clobbered,
    /// but key input is not part of the initial load path.) With
    /// switches=F800 the flow instead loops at 0549 (copy loop
    /// ascending R1 from 3F07, JNZ on R0H=01 always taken). Forcing
    /// R3=0009 at dispatch entry (as setup 0520 would via AB00) lets
    /// the sense path exit to the 032B chunk and beyond, ending at
    /// the machine-check halt table (0048) with cp_check=0A: the
    /// remaining divergence is the post-sweep routing (test chunks
    /// 0D61 -> 0120 -> 025A -> ABFF instead of back to the 0500
    /// dispatch/setup, where AB00 clears R3H). Traced chunk branches
    /// (267A/267D/2680/2683 after C100/C900/C210/CA00 compares) all
    /// match manual flag semantics as implemented; the exit to the
    /// 0500 setup is expected from a later chunk block (0E20+).
    /// Next suspects: the 0120/025A chunk branch conditions
    /// (TM/CI flag semantics) that route here instead of to the 0520
    /// setup — R0H=01 at the C100 compare comes from E880 copying
    /// the MAR at 0120 during the preceding chunk — the SBF
    /// instructions at 0493/0497 that clear R3H bits 6/7 only on the
    /// sense path, and the handler return state.
    /// Returns (branch-links to the fixed trampolines, RETRN via MAB)
    /// are well-formed throughout.
    ///
    /// Update: with DIAG_FORCE_R3H0=1 (emulating the 0520 setup) the
    /// dispatch exits and the loader continues: seek polls at 3F5F
    /// (BAC1 IOCS interface-2, now implemented; ready = 0xDF with the
    /// 0x20 not-find bit clear) pass, cylinders 2-4 load, and control
    /// reaches a phase at 0800 (loaded from cylinder 3; entered from
    /// the loader at 3F51 via E288 with MAB=3F52, i.e. a subroutine
    /// between cylinder loads). Its outer loop transfers main-storage
    /// bytes via RDM (421F/441D/429D/4819) with R5/R6/R7 counters; the
    /// TM at 0810 tests R0H&14, which can only trip once R6H reaches
    /// 04 (R0H = R0H_before ^ R6H, R0H_before in {00,01,08,09}), and
    /// R6 increments at 420E (0808) only on paths through 0800-0808.
    /// Traced in full: after ~25k steps the flow falls into a closed
    /// sub-loop 080E..0884 (4819, TM 5814, F076 zone branch to 087E,
    /// TMs, D14A, 7812, F001 zone branch back to 080E) with R0L=EE
    /// invariant — D055 at 087D, the only R0L-changing instruction,
    /// is bypassed, R5/R6/R7 freeze (FE9E/0145/F89B), and no interrupt
    /// source exists in the phase (fixed timer never started, no
    /// B000 in CS). JIO2 at 080D cannot exit either: the diskette CRC
    /// over the last-read sector is 0. The EBCDIC screen image at
    /// 08A8+ ("* WRAP ERROR DISPLAY *", "PRESS ENTER TO CONTINUE")
    /// sits in CS right after the loop; injecting Enter does break
    /// the loop via the level-4 entry at 014C, but that entry falls
    /// into the first-stage CP test chunks (0160+) and the loader
    /// state is clobbered (cylinders run to 77, stall at 3000), so
    /// the real workstation handler / display-copy path in the
    /// second stage is still missing. An invalid main-storage RDM
    /// there only latches cp_check 0x02 (no check-level diversion).
    /// Per the CP theory manual (2-24) this phase is the CSIPL wrap
    /// test: errors are reported as AABBCCDD codes on the top four
    /// console lines ("PRESS ENTER TO CONTINUE") and remain in CS
    /// 07A0-07BF without the display option; device addresses in the
    /// table are 00/80/A0/A1/C0/D0/D1/E0/E2, but the loop's computed
    /// DAs (5C/04/AB/AA/EE...) never match them in this model, and
    /// E0FC's R0=015C comes from L5R4, filled as a side effect of the
    /// first-stage diagnostic routines copying MAR (E8B0 at 014F).
    /// Switch variants (8000/0100/0200/0080/0040) do not change the
    /// freeze; fn0-as-pass-Y and Reg2-sourced hex branches were
    /// tested and rejected (the former contradicts manual 2-43 and
    /// still loops, the latter breaks relocation). The L4 MAR
    /// (LSR44) is written only once in all loaded CS, at step 115 by
    /// the diagnostic MAR copy E8AC at 014B (value 014C), and CS
    /// 07A0 (wrap-error area) is all zero at phase entry, so the
    /// second-stage workstation handler setup is in cylinders the
    /// loader has not reached yet; the TM exit target at 0894
    /// (0207 JCY->0807, 03BF JIO11, 0000->0800, 1200 link->0800)
    /// loops back into the phase, and JIO11 ("jump on second
    /// interrupt pending", section 8 fig. 8-44) was not modeled.
    /// Update: the phase entry transfer 430D is an RDM to the
    /// diskette with load modifier 3 = "Request Interrupt 4"
    /// (section 8 load table); modeling that latch (plus JIO11)
    /// breaks the freeze — the level-4 entry at 014C runs and the
    /// loader continues through cylinders 5-10 — but the handler
    /// chunks clobber main-level state (R3 stage counter), so the
    /// CS load destination keeps advancing by 0x800/cylinder until
    /// it overwrites the loader loop at 3F32 (zero word -> BRA
    /// 3000 stall at cyl=10). The destination must switch to main
    /// storage for the MSP program once the CP stages are loaded;
    /// that selection in the 0500 dispatch/3F00 setup is the next
    /// divergence to decode. Setup traced: at 0522-052F the loader
    /// sets R3=0008/R4H=08/R5=0101/MAB=0800 then jumps to 3F00;
    /// 3F02-3F05 rotates R3<-R4, R4<-R5, R5<-R3 so the load
    /// destination in R5 for the next cylinder comes from the
    /// previous R4; the read loop at 3F32 stores words to CS[R5]
    /// via 42ED (main-store path at 3F38 via 42CD is selected by
    /// TM R0L,01 at 3F34, never taken with R0L=D0). After the int4
    /// handler the setup Li instructions land on level-4 work
    /// registers (handler never cleanly returns to main level), so
    /// the destination rotation picks up handler-clobbered values
    /// and CS destinations advance ~0x800/cylinder into the loader
    /// at 3F32 by cyl=10. Traced: the L4 entry at 014C falls through
    /// the diagnostic chunks (0160-02FF) into the 0301 dispatch and
    /// the 0500 setup still at level 4 (active 08->2C at step
    /// 712421, back to 08 only at 052F E188), so setup LI values
    /// land on level-4 work registers and are lost; removing the
    /// MVR-to-main-MAR level switch instead traps the flow in the
    /// 0549 copy loops at level 4, so the switch stays. The real
    /// workstation handler entry (only E8AC at 014B writes LSR44 in
    /// loaded CS, at step 115) is still missing. Traced handler
    /// path: 014C E8AD-E8BF MAR copies, then diagnostic chunks
    /// 0160-02FF (BEA3 checkpoints, TM/CI compare branches) falling
    /// through at 026A (ABFF) into the 0301 dispatch and the 0500
    /// setup still at level 4; the only BFA2 in 0140-02FF is at
    /// 02A7 in a chunk the flow never reaches. A scan of loaded CS
    /// finds no other writer to LSR44 (any MVR encoding) and no
    /// LI R0L=C0 display setup, so the handler entry and display
    /// copy path must be installed by code in cylinders not yet
    /// loaded — circular until the wrap phase exits cleanly.
    /// Masking the int4 request (latch only for JIO11 polling) was
    /// also tried: the phase returns to the closed 080E sub-loop
    /// (R6 frozen at 0145), so the request stays enabled. Pointing
    /// L4 at the 02A0 BFA2-return chunk instead ends in a loop at
    /// address 0 in cyl=6 via more diagnostic chunks at main level;
    /// entries 0280/0288/02A8 converge to the same loop at 0, and
    /// copying L4 work registers to main on the L4->main transition
    /// (to rescue the setup LI values) also ends there in cyl=6.
    /// Logical
    /// ops clocking PCR bits 4-7 (timing-chart experiment) changed
    /// nothing and was reverted, alone or combined with the masked
    /// int4 (R0L=EF closed loop instead of EE, same freeze).
    #[test]
    fn diskette_iocs_interface2_sense_reports_ready() {
        // LI R0L=D0 (diskette); BAC1 IOCS mod A -> R1L interface-2 byte.
        // The loader's seek-complete poll (TM 0x20, jump on Positive while
        // set) exits when the 0x20 not-find-bit clears.
        let mut machine = System34::new(Memory::new(48));
        machine.cp_mut().control_storage[0] = 0xA0D0;
        machine.cp_mut().control_storage[1] = 0xBAC1;
        machine.step_control_processor().unwrap();
        machine.step_control_processor().unwrap();
        assert_eq!(machine.cp().lsr[1] & 0xFF, 0xDF);
        assert_eq!(machine.cp().lsr[1] & 0x20, 0);
    }

    #[test]
    #[ignore]
    fn diag_b1_boot_probe() {
        let mut machine = System34::new(Memory::new(48));
        machine.mount_diskette_imd_file("DIAGB1.IMD").unwrap();
        machine.load_csipl_bootstrap_from_diskette().unwrap();
        let switches = std::env::var("DIAG_SWITCHES")
            .ok()
            .and_then(|v| u16::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok())
            .unwrap_or(0);
        machine.cp_mut().ce_data_switches = switches;
        let step_limit: usize = std::env::var("DIAG_STEPS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30_000_000);
        // Optional diagnostic intervention: emulate a setup clearing R3H
        // at each dispatch entry so traces can compare both paths. This is
        // not part of a faithful boot and is not required to enter the 0800
        // wrap-test phase in the current probe.
        let force_r3h0 = std::env::var("DIAG_FORCE_R3H0").is_ok();
        let run_msp = std::env::var("DIAG_RUN_MSP").is_ok();
        let strict_boot = std::env::var_os("DIAG_STRICT_BOOT").is_some();
        let trace_start: usize = std::env::var("DIAG_TRACE_START")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let trace_ranges = std::env::var("DIAG_TRACE_RANGES")
            .unwrap_or_else(|_| "0800-08A0,0500-0555,3F00-3F90".to_owned())
            .split(',')
            .filter_map(|range| {
                let (start, end) = range.trim().split_once('-')?;
                Some((
                    u16::from_str_radix(start, 16).ok()?,
                    u16::from_str_radix(end, 16).ok()?,
                ))
            })
            .collect::<Vec<_>>();
        if let Ok(path) = std::env::var("DIAG_DUMP_CS") {
            use std::io::Write;
            let mut file = std::fs::File::create(&path).unwrap();
            for word in &machine.cp().control_storage {
                file.write_all(&word.to_be_bytes()).unwrap();
            }
        }
        eprintln!("probe switches={switches:04X} step_limit={step_limit} force_r3h0={force_r3h0} run_msp={run_msp}");
        let mut forces: u64 = 0;
        let mut msp_reported = false;
        let mut histogram: std::collections::HashMap<u16, u64> = Default::default();
        let mut jio_counts: std::collections::HashMap<u8, u64> = Default::default();
        let mut result = "step limit";
        let mut ring: Vec<(u16, u16)> = Vec::new();
        let mut prev_active = machine.cp().active_mar_lsr;
        let mut trace_prints = 0u32;
        let watch_cs: Option<usize> = std::env::var("DIAG_WATCH_CS")
            .ok()
            .and_then(|value| usize::from_str_radix(value.trim().trim_start_matches("0x"), 16).ok());
        let mut watch_value = watch_cs.map(|addr| machine.cp().control_storage[addr]);
        for step in 0..step_limit {
            let outcome = machine.step_control_processor().unwrap();
            if let (Some(addr), Some(previous)) = (watch_cs, watch_value) {
                let now = machine.cp().control_storage[addr];
                if now != previous {
                    let base = match machine.cp().active_mar_lsr {
                        0x0C => 0x10,
                        0x0E => 0x18,
                        0x28 => 0x20,
                        0x2C => 0x30,
                        0x2E => 0x38,
                        _ => 0,
                    };
                    eprintln!(
                        "CSWATCH step={step} @{:04X}:{:04X} CS[{addr:04X}] {previous:04X}->{now:04X} MAR={:04X} active={:02X} R1={:04X} R5={:04X} R6={:04X} MAB={:04X} ds={:04X}",
                        outcome.address, outcome.word, machine.cp().microaddress(),
                        machine.cp().active_mar_lsr,
                        machine.cp().lsr[base + 1], machine.cp().lsr[base + 5],
                        machine.cp().lsr[base + 6], machine.cp().lsr[base + 1],
                        machine.cp().lsr[base],
                    );
                    watch_value = Some(now);
                }
            }
            if outcome.word >> 12 == 3 {
                let modifier = (outcome.word >> 8) & 0xF;
                *jio_counts.entry(modifier as u8).or_default() += 1;
            }
            *histogram.entry(outcome.address).or_default() += 1;
            if force_r3h0 && matches!(machine.cp().microaddress(), 0x0300 | 0x0301) {
                machine.cp_mut().lsr[3] &= 0x00FF;
                forces += 1;
            }
            let op = (outcome.word >> 12) as u8;
            let condition = ((outcome.word >> 8) & 0x0F) as u8;
            let active_now = machine.cp().active_mar_lsr;
            let trace_event = trace_ranges
                .iter()
                .any(|(start, end)| (*start..=*end).contains(&outcome.address))
                || matches!(
                    outcome.word,
                    0x430D | 0xBB41 | 0xBAC1 | 0xB48F
                )
                || active_now != prev_active
                || (force_r3h0 && matches!(machine.cp().microaddress(), 0x0300 | 0x0301));
            let trace_limit: u32 = std::env::var("DIAG_TRACE_LIMIT")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(400);
            if trace_event && step >= trace_start && trace_prints < trace_limit {
                let base = match active_now {
                    0x0C => 0x10,
                    0x0E => 0x18,
                    0x28 => 0x20,
                    0x2C => 0x30,
                    0x2E => 0x38,
                    _ => 0,
                };
                eprintln!(
                    "TRACE step={step} @{addr:04X}:{word:04X} op={op:X} cond={condition:X} branch={branch:?} MAR={mar:04X} active={active:02X} R0={r0:04X} R1={r1:04X} R2={r2:04X} R3={r3:04X} R4={r4:04X} R5={r5:04X} R6={r6:04X} R7={r7:04X} PCR={pcr:04X} pending={pending:?} cyl={cyl} head={head} disk_ptr={ptr} forces={forces}",
                    step = step,
                    addr = outcome.address,
                    word = outcome.word,
                    op = op,
                    condition = condition,
                    branch = outcome.branch_taken,
                    mar = machine.cp().microaddress(),
                    active = active_now,
                    r0 = machine.cp().lsr[base],
                    r1 = machine.cp().lsr[base + 1],
                    r2 = machine.cp().lsr[base + 2],
                    r3 = machine.cp().lsr[base + 3],
                    r4 = machine.cp().lsr[base + 4],
                    r5 = machine.cp().lsr[base + 5],
                    r6 = machine.cp().lsr[base + 6],
                    r7 = machine.cp().lsr[base + 7],
                    pcr = machine.cp().pcr,
                    pending = machine.cp().pending_interrupt(),
                    cyl = machine.cp_dsk_cyl,
                    head = machine.cp_dsk_head,
                    ptr = machine.cp_dsk_ptr,
                );
                trace_prints += 1;
            }
            if force_r3h0 && matches!(machine.cp().microaddress(), 0x0300 | 0x0301) {
                machine.cp_mut().lsr[3] &= 0x00FF;
                forces += 1;
            }
            prev_active = active_now;
            if ring.len() >= 32 { ring.remove(0); }
            ring.push((outcome.address, outcome.word));
            if machine.msp().registers.iar != 0 && machine.msp().registers.program_mode != 0 {
                if !msp_reported {
                    msp_reported = true;
                    result = "MSP started";
                    eprintln!("step {step}: MSP START iar={:05X} pmr={:02X} state={:?} forces={forces}",
                        machine.msp().registers.iar, machine.msp().registers.program_mode,
                        machine.ipl_state());
                }
                if !run_msp {
                    break;
                }
                // TEMP probe: keep both processors alive (CP for SVC
                // interrupts, MSP for the program) until the console
                // shows something or the step limit expires.
                for _ in 0..20 {
                    match machine.step() {
                        Ok(StepOutcome::Executed { .. }) => {}
                        Ok(other) => {
                            eprintln!("step {step}: MSP stopped outcome={other:?} iar={:05X}", machine.msp().registers.iar);
                            break;
                        }
                        Err(e) => {
                            eprintln!("step {step}: MSP error {e:?} iar={:05X}", machine.msp().registers.iar);
                            break;
                        }
                    }
                }
                let screen_text: String = machine.operator_console().screen().iter()
                    .flat_map(|row| row.iter()).collect();
                if screen_text.trim().chars().any(|c| c != ' ') {
                    result = "MSP started, screen non-blank";
                    eprintln!("step {step}: SCREEN NON-BLANK iar={:05X}", machine.msp().registers.iar);
                    break;
                }
            }
            if outcome.address == 0 && step > 10000 {
                result = "loop at address 0";
                eprintln!("step {step}: loop at 0, lsr0={:04X} lsr4={:04X} lsr5={:04X} cyl={}",
                    machine.cp().lsr[0], machine.cp().lsr[4], machine.cp().lsr[5],
                    machine.cp_dsk_cyl);
                break;
            }
            if outcome.address == 0x3000 {
                result = "stalled at zero word 3000";
                eprintln!("step {step}: stall at 3000, lsr4={:04X} lsr5={:04X} cyl={}",
                    machine.cp().lsr[4], machine.cp().lsr[5], machine.cp_dsk_cyl);
                eprintln!("trace before stall: {:?}", ring.iter().map(|(a, w)| format!("{a:04X}:{w:04X}")).collect::<Vec<_>>());
                break;
            }
        }
        let mut top: Vec<(&u16, &u64)> = histogram.iter().collect();
        top.sort_by_key(|(_, count)| std::cmp::Reverse(**count));
        if let Ok(path) = std::env::var("DIAG_DUMP_CS_END") {
            use std::io::Write;
            let mut file = std::fs::File::create(&path).unwrap();
            for word in &machine.cp().control_storage {
                file.write_all(&word.to_be_bytes()).unwrap();
            }
        }
        eprintln!("end state: active={:02X} MAR={:04X} iar={:05X} pmr={:02X} state={:?} lsr[0..12]={:04X?} pcr={:04X} cp_check={:02X} timer_steps={}",
            machine.cp().active_mar_lsr, machine.cp().microaddress(),
            machine.msp().registers.iar, machine.msp().registers.program_mode,
            machine.ipl_state(), &machine.cp().lsr[0..12],
            machine.cp().pcr, machine.cp().cp_check_reg, machine.cp().timer_steps);
        eprintln!("result: {result}; top MARs: {:?}", &top[..top.len().min(8)]);
        if strict_boot {
            assert!(
                msp_reported,
                "DIAGB1 did not start the MSP: {result}; active={:02X} MAR={:04X} cyl={} R0..R7={:04X?}",
                machine.cp().active_mar_lsr,
                machine.cp().microaddress(),
                machine.cp_dsk_cyl,
                &machine.cp().lsr[0..8],
            );
        }
        eprintln!("JIO modifier counts: {jio_counts:?}");
        {
            let console = machine.operator_console();
            let rows: Vec<String> = console.screen().iter()
                .map(|row| row.iter().collect::<String>())
                .collect();
            eprintln!("forces={forces} screen rows: {rows:?}");
            eprintln!("display adapter: addr_lo={:02X} addr_hi={:02X} streaming={} completion={} data_ready={} ctrl7={:02X}",
                machine.cp_display_adapter.addr_lo, machine.cp_display_adapter.addr_hi,
                machine.cp_display_adapter.streaming, machine.cp_display_adapter.completion,
                machine.cp_display_adapter.data_ready, machine.cp_display_adapter.ctrl7);
        }
    }

    #[test]
    fn wmpr_rmpr_roundtrip_task_and_io_atrs_and_bmr() {
        let mut machine = System34::new(Memory::new(48));
        // LI R2L=80; LI R1H=5A; WMPR          -> task ATR 0 = 5A
        // LI R2L=80; LI R1H=00; RMPR          -> R1H = 5A
        // LI R2L=C0; LI R1H=A5; WMPR          -> I/O ATR 0 = A5
        // LI R2L=3C; LI R1H=77; WMPR          -> BMR = 77
        let words: [u16; 12] = [
            0xA280, 0xA95A, 0x49D2,
            0xA280, 0xA900, 0x4992,
            0xA2C0, 0xA9A5, 0x49D2,
            0xA23C, 0xA977, 0x49D2,
        ];
        for (i, w) in words.iter().enumerate() {
            machine.cp_mut().control_storage[i] = *w;
        }
        for _ in 0..6 {
            machine.step_control_processor().unwrap();
        }
        assert_eq!(machine.cp().lsr[1] >> 8, 0x5A); // RMPR readback into R1H
        for _ in 0..6 {
            machine.step_control_processor().unwrap();
        }
        assert_eq!(machine.msp().task_atrs[0], 0x5A);
        assert_eq!(machine.msp().io_atrs[0], 0xA5);
        assert_eq!(machine.msp().registers.bmr, 0x77);
    }

    #[test]
    fn jio_modifier_e_is_an_unconditional_branch() {
        let mut machine = System34::new(Memory::new(48));
        machine.cp_mut().control_storage[0] = 0x3E05; // JIO mod E -> 0005

        let outcome = machine.step_control_processor().unwrap();
        assert_eq!(outcome.branch_taken, Some(true));
        assert_eq!(machine.cp().microaddress(), 5);
    }

    #[test]
    fn diskette_load_modifier3_resets_interrupt4_and_jio11_tests_it() {
        // LI R0L=D0; RDM mod3 main[R5=0] -> diskette (reset int4 request);
        // JIO11 does not jump after the reset.
        let mut machine = System34::new(Memory::new(48));
        machine.cp_mut().control_storage[0] = 0xA0D0;
        machine.cp_mut().control_storage[1] = 0x430D;
        machine.cp_mut().control_storage[2] = 0x3B05;
        machine.cp_mut().interrupts_enabled = false;
        machine.step_control_processor().unwrap();
        machine.cp_dsk_int4 = true;
        machine.cp_mut().request_interrupt(4);
        machine.step_control_processor().unwrap();
        machine.cp_mut().acknowledge_interrupt();
        assert_eq!(machine.cp().pending_interrupt(), None);
        assert!(!machine.cp_dsk_int4);
        let outcome = machine.step_control_processor().unwrap();
        assert_eq!(outcome.branch_taken, Some(false));
        assert_eq!(machine.cp().microaddress(), 3);
    }

    #[test]
    fn wmpr_writes_iar_and_pmr_and_transitions_to_msp() {
        let mut machine = System34::new(Memory::new(48));
        machine.mount_diskette_imd(&synthetic_diskette_image()).unwrap();
        machine.load_csipl_bootstrap_from_diskette().unwrap();
        // LI R1H=12; LI R2L=65 (IAR-H addr); WMPR; LI R1H=34; WMPR (IAR-L);
        // LI R2L=37 (PMR addr); LI R1H=51; WMPR (PMR).
        // R2H garbage (0x10) must not affect WMPR addressing (low byte).
        let words: [u16; 10] = [
            0xA912, 0xA210, 0xA265, 0x49D2, 0xA934, 0x49D2, 0xA23F, 0xA951, 0x49D2, 0x0000,
        ];
        for (i, w) in words.iter().enumerate() {
            machine.cp_mut().control_storage[i] = *w;
        }
        for _ in 0..9 {
            machine.step_control_processor().unwrap();
        }
        assert_eq!(machine.msp().registers.iar, 0x1234);
        assert_eq!(machine.msp().registers.program_mode, 0x51);
        match machine.ipl_state() {
            IplState::MainStorageProgramLoaded { entry_point, .. } => {
                assert_eq!(entry_point, 0x1234);
            }
            other => panic!("expected MSP transition, got {other:?}"),
        }
    }

    #[test]
    fn display_adapter_direct_buffer_writes_use_fn6_address() {
        use super::terminal::OperatorConsole;
        use super::DisplayAdapter5251;
        let mut console = OperatorConsole::default();
        let mut adapter = DisplayAdapter5251::default();
        adapter.write_control(&mut console, 0x6, 0x05);
        adapter.write_data(&mut console, 0x1, 0xC8); // 'H'
        adapter.write_data(&mut console, 0x1, 0xC9); // 'I'
        assert_eq!(console.screen()[0][5], 'H');
        assert_eq!(console.screen()[0][6], 'I');
        assert_eq!(adapter.buffer_addr(), 7);
        // fn1 read returns successive buffer bytes
        adapter.write_control(&mut console, 0x6, 0x05);
        assert_eq!(adapter.read_reg(&mut console, 0x1), 0xC8);
    }

    #[test]
    fn display_adapter_fn7_starts_wtd_stream() {
        use super::terminal::OperatorConsole;
        use super::DisplayAdapter5251;
        let mut console = OperatorConsole::default();
        let mut adapter = DisplayAdapter5251::default();
        adapter.write_control(&mut console, 0x0, 0x01); // WTD command via fn0
        for b in [0x00u8, 0x00, 0x11, 2, 3, 0xC8, 0xC9] {
            adapter.write_data(&mut console, 0x1, b);
        }
        let st = adapter.read_reg(&mut console, 0x2); // ends command, status
        assert_eq!(st, 0xA0); // ready bit7 + present bit5 set
        assert_eq!(console.screen()[1][2], 'H');
        assert_eq!(console.screen()[1][3], 'I');
    }

    #[test]
    fn cp_b70c_control_write_starts_display_stream() {
        let mut machine = System34::new(Memory::new(48));
        // A0C0 DA=C0; AC01 R4H=1; B00C fn0 control=1 (WTD command); AC00 R4H=0;
        // B18C fn1=CC1(0); B18C fn1=CC2(0); ACC8 R4H=C8; B18C fn1='H'; BEA3 halt
        let words: [u16; 9] = [0xA0C0, 0xAC01, 0xB00C, 0xAC00, 0xB18C, 0xB18C, 0xACC8, 0xB18C, 0xBEA3];
        for (i, w) in words.iter().enumerate() { machine.cp_mut().control_storage[i] = *w; }
        for _ in 0..8 { machine.step_control_processor().unwrap(); }
        assert_eq!(machine.operator_console().screen()[0][0], 'H');
    }

}
