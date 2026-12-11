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
    cp_last_da: u8,
    cp_display_adapter: DisplayAdapter5251,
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
                if let Some(key) = console.read_key() {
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
    last_da: &'a mut u8,
    display_adapter: &'a mut DisplayAdapter5251,
    channel: &'a mut IoChannel,
    trace_addr: u16,
    trace_word: u16,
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
                    // (cylinder, head, sector, size code), data mark FB,
                    // then the sector payload (section 8 read sequence).
                    let size_code = match data.len() {
                        128 => 0,
                        256 => 1,
                        512 => 2,
                        1024 => 3,
                        2048 => 4,
                        _ => 5,
                    };
                    let mut framed = vec![0xFE, cyl, head, sec, size_code, 0xFB];
                    framed.extend_from_slice(data);
                    // Two CRC bytes follow the data field on the physical
                    // record; DIAGB1's read loop consumes them with the
                    // two IOS reads after the payload before resetting.
                    framed.extend_from_slice(&[0x00, 0x00]);
                    *self.diskette_queue = framed;
                    *self.dsk_ptr = 0;
                    *self.dsk_active = true;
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
            // Address marks in our framed stream: FE at 0, FB at 5.
            let mut pos = None;
            for cand in [0usize, 5usize] {
                if cand >= from && cand < buf.len() {
                    // Only treat framing positions as marks: index 0 is the
                    // ID mark of this sector, index 5 the data mark.
                    if cand == 0 || cand == 5 {
                        pos = Some(cand);
                        break;
                    }
                }
            }
            if let Some(p) = pos {
                *self.dsk_ptr = p;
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
        // MSP register window (manual 2-73): MSAR low byte addressing.
        // 0011xxxx storage control, 0100xxxx status, 0110xxxx MSP regs.
        let r = &self.msp.registers;
        match index {
            0x38 => r.ccr,
            0x39 => (r.acr & 0xFF) as u8,
            0x3A => ((r.acr >> 8) & 0xFF) as u8,
            0x3B => ((r.acr >> 16) & 0xFF) as u8,
            0x3C => r.lsr,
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
        let r = &mut self.msp.registers;
        match index {
            0x38 => r.ccr = value,
            0x39 => r.acr = (r.acr & 0xFFFF00) | value as u32,
            0x3A => r.acr = (r.acr & 0xFF00FF) | ((value as u32) << 8),
            0x3B => r.acr = (r.acr & 0x00FFFF) | ((value as u32) << 16),
            0x3C => r.lsr = value,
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
        if std::env::var_os("SYSTEM34_TRACE_IO").is_some() && matches!(da, 0xC0 | 0xC1 | 0xD0) {
            eprintln!("IOR @{a:04X}:{w:04X} da={da:02X} fn={function:X}", a=self.trace_addr, w=self.trace_word);
        }
        match da {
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
                        // start, FB at framing offset 5), loading the next
                        // sector if the current one has no mark ahead.
                        if self.diskette_gate_address_mark() { 0xFF } else { 0x00 }
                    }
                    0xB => 0xFF,
                    0xD => 0xF0,
                    0xE => 0x0F,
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
        }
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

    fn io_condition(&mut self, da: u8, modifier: u8) -> bool {
        // Diskette JIO conditions (manual section 8, fig. 8-44):
        // 1 = missing address mark, 2 = CRC not zero,
        // 4 = not ready or error, 7 = index pulse.
        if da != 0xD0 {
            return false;
        }
        match modifier {
            0x1 => {
                let mark_ahead = *self.dsk_active
                    && [0usize, 5usize]
                        .iter()
                        .any(|&p| p >= *self.dsk_ptr && p < self.diskette_queue.len());
                let sector_ahead = self
                    .diskette
                    .image()
                    .and_then(|img| img.sector(*self.dsk_cyl, *self.dsk_head, *self.diskette_sec_idx))
                    .is_some_and(|s| s.data.is_some());
                !(mark_ahead || sector_ahead)
            }
            0x2 => false,
            0x4 => self.diskette.image().is_none(),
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
                    let _ = self.channel.start_cycle_steal(
                        vec![byte],
                        ChannelTarget::DisplayBuffer { byte_address: addr },
                    );
                    self.display_adapter.completion = true;
                } else {
                    self.display_adapter.write_data(self.console, function, value);
                }
            }
            0xD0 => {
                // IOCL/IOL modifiers (section 8): 1=control byte (head
                // select bit3), 4=seek next track (bit1 direction),
                // 8=set/reset interrupt-1 request (bit1), 11=enable int1.
                match function {
                    0x1 => {
                        *self.dsk_head = (value >> 3) & 0x01;
                    }
                    0x4 => {
                        if value & 0x02 != 0 {
                            *self.dsk_cyl = self.dsk_cyl.saturating_add(1);
                        } else {
                            *self.dsk_cyl = self.dsk_cyl.saturating_sub(1);
                        }
                        *self.dsk_active = false;
                        *self.dsk_ptr = 0;
                        self.diskette_queue.clear();
                    }
                    0x8 => {
                        *self.dsk_int1 = value & 0x02 != 0;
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
            cp_last_da: 0,
            cp_display_adapter: DisplayAdapter5251::default(),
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
            last_da: &mut self.cp_last_da,
            display_adapter: &mut self.cp_display_adapter,
            channel: &mut self.channel,
            trace_addr: self.cp.microaddress(),
            trace_word: self.cp.control_storage.get(self.cp.microaddress() as usize).copied().unwrap_or(0),
        };
        let outcome = self.cp.step_microinstruction_with_io(&mut io);
        drop(io);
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
        while steps < max_steps {
            let outcome = self.step_control_processor()?;
            steps += 1;
            // BEA3 observed as HALT in DIAGB1 traces. Some diagnostics use HALT
            // for internal checkpoints; continue unless we see a tight HALT loop.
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
        self.cp_last_da = 0;
        self.cp_display_adapter.reset();
    }

    /// Executes one MSP step.
    pub fn step(&mut self) -> Result<StepOutcome, MspError> {
        let outcome = self.msp.step(&mut self.memory)?;
        if let StepOutcome::SupervisorCall {
            interrupt_level, ..
        } = outcome
        {
            self.cp.request_interrupt(interrupt_level);
        }
        Ok(outcome)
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
        let words: [u16; 13] = [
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
            0xB14B, // read data -> R3H (FB data mark)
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
        step(&mut machine, 2);
        assert_eq!(machine.cp().lsr[1] & 0xFF, 0x01); // payload[0]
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
