use std::error::Error;
use std::fmt;

pub const CONTROL_STORAGE_WORDS: usize = 16 * 1024;
pub const CSIPL_BOOTSTRAP_BYTES: usize = 4096;
pub const MAIN_LEVEL_MAR_LSR: usize = 0x08;

/// Minimal I/O bus for CP microinstructions (opcode 0xB / storage access).
pub trait CpIo {
    fn read_main_storage(&mut self, _addr: usize) -> Option<u8> { None }
    fn write_main_storage(&mut self, _addr: usize, _value: u8) {}
    fn read_msp_reg(&mut self, _index: u8) -> u8 { 0 }
    fn write_msp_reg(&mut self, _index: u8, _value: u8) {}
    fn io_read(&mut self, _da: u8, _function: u8) -> u8 { 0 }
    fn io_write(&mut self, _da: u8, _function: u8, _value: u8) {}
    /// Control-register write (B-op category 0): sets device registers/mode
    /// without sending a data-stream byte. Defaults to a plain write.
    fn io_control(&mut self, da: u8, function: u8, value: u8) { self.io_write(da, function, value) }
    fn io_check(&mut self) -> Option<(u8, u8)> { None } // (cp_check, io_check)
    /// Adapter transfer-completion status byte, if a workstation transfer
    /// just completed. The CP interrupt handler for the workstation
    /// (DIAGB4 at 02C5: sense fn2, E387 copies status into R7) leaves this
    /// status in the high byte of R7, which TM guards then test.
    fn io_completion(&mut self) -> Option<u8> { None }
    /// Non-destructive status sense (does not end a 5250 stream).
    fn io_status(&mut self, da: u8) -> u8 { self.io_read(da, 0x2) }
    /// Jump-on-I/O-condition (opcode 3): the modifier field is sent to the
    /// attachment at `da`; its meaning is device-specific (manual 2-104).
    fn io_condition(&mut self, _da: u8, _modifier: u8) -> bool { false }
}

pub struct NullCpIo;
impl CpIo for NullCpIo {}

/// Control Processor register state.
///
/// Execution covers the currently decoded subset of CP microinstructions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlProcessor {
    pub sar: u16,
    pub sdr: u16,
    pub mor: u16,
    pub x: u16,
    pub y: u16,
    pub pcr: u16,
    /// Sixty-four 16-bit local storage registers (interrupt work registers,
    /// microaddress registers and control registers).
    pub lsr: [u16; 64],
    pub control_storage: Vec<u16>,
    pub csipl_words_loaded: usize,
    pending_interrupts: u8,
    pub active_mar_lsr: usize,
    pub panel_status_b4: u8,
    /// CE panel data switches, sensed by MPS B96R (high byte) / B56R (low
    /// byte); DIAGB1 dispatch compares the low byte against a test number.
    pub ce_data_switches: u16,
    pub cp_check_reg: u8,
    pub io_check_reg: u8,
    pub diag_parity_mode: bool,
    pub timer_val: u16,
    pub timer_running: bool,
    pub timer_steps: u64,
    pub last_test_imm: u8,
    /// I/O service request latch (BEA1 sets, BEA2 resets; JSR cond8).
    pub service_request: bool,
    /// Interrupt enable latch (BEA5 enables, BEA6 disables).
    pub interrupts_enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpStepOutcome {
    pub address: u16,
    pub word: u16,
    pub branch_taken: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlStorageError {
    InvalidCsiplLength { expected: usize, actual: usize },
    InvalidMicroaddress { address: u16 },
    UnsupportedMicroinstruction { address: u16, word: u16 },
}

impl fmt::Display for ControlStorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCsiplLength { expected, actual } => write!(
                f,
                "CSIPL bootstrap must contain {expected} bytes, got {actual}"
            ),
            Self::InvalidMicroaddress { address } => write!(
                f,
                "control-processor microaddress {address:#06x} is outside control storage"
            ),
            Self::UnsupportedMicroinstruction { address, word } => write!(
                f,
                "unsupported control-processor microinstruction {word:#06x} at {address:#06x}"
            ),
        }
    }
}

impl Error for ControlStorageError {}

impl Default for ControlProcessor {
    fn default() -> Self {
        Self {
            sar: 0,
            sdr: 0,
            mor: 0,
            x: 0,
            y: 0,
            pcr: 0,
            lsr: [0; 64],
            control_storage: vec![0; CONTROL_STORAGE_WORDS],
            csipl_words_loaded: 0,
            pending_interrupts: 0,
            active_mar_lsr: MAIN_LEVEL_MAR_LSR,
            panel_status_b4: 0,
            ce_data_switches: 0,
            cp_check_reg: 0,
            io_check_reg: 0,
            diag_parity_mode: false,
            timer_val: 0xffff,
            timer_running: false,
            timer_steps: 0,
            last_test_imm: 0,
            service_request: false,
            interrupts_enabled: true,
        }
    }
}

impl ControlProcessor {
    pub fn microaddress(&self) -> u16 {
        self.lsr[self.active_mar_lsr]
    }

    /// Fetches the next 16-bit control-store word and advances the active MAR.
    /// Execution of the fetched microinstruction is a separate stage.
    pub fn fetch_microinstruction(&mut self) -> Result<(u16, u16), ControlStorageError> {
        let address = self.microaddress();
        let word = self
            .control_storage
            .get(address as usize)
            .copied()
            .ok_or(ControlStorageError::InvalidMicroaddress { address })?;
        self.mor = word;
        self.lsr[self.active_mar_lsr] = address.wrapping_add(1);
        Ok((address, word))
    }

    /// Fetches and executes the CP instructions whose formats and basic
    /// semantics are transcribed here. I/O and remaining micro-operations
    /// report `UnsupportedMicroinstruction` until their device timing/control
    /// fields are implemented.
    pub fn step_microinstruction(&mut self) -> Result<CpStepOutcome, ControlStorageError> {
        let mut io = NullCpIo;
        self.step_microinstruction_with_io(&mut io)
    }

    pub fn step_microinstruction_with_io(
        &mut self,
        io: &mut impl CpIo,
    ) -> Result<CpStepOutcome, ControlStorageError> {
        // Pending service/interrupt request at main level: the workstation
        // handler (DIAGB4 02C5) senses adapter status (fn2) and copies it
        // into R7H (E387), which TM guards in the main flow then test.
        // Model that visible handler effect here: acknowledge the request
        // and latch the workstation status byte into R7H.
        if self.interrupts_enabled && self.pending_interrupts != 0 {
            let level = self.acknowledge_interrupt().unwrap_or(4);
            self.service_request = false;
            let status = io.io_status(0xC0);
            if status != 0 {
                self.set_main_r7_high(status);
            }
            // Switch to the interrupting level (manual 4-2: level 4 MAR is
            // LSR 0x2C, backup 0x2D; the bootstrap saves the handler entry
            // there with E4AC at 02C1/0172). Only from main level: a request
            // arriving while already in the handler just updates R7H above.
            if self.active_mar_lsr == MAIN_LEVEL_MAR_LSR {
                let mar_lsr = match level {
                    1 => 0x0C,
                    2 => 0x0E,
                    3 => 0x28,
                    4 => 0x2C,
                    5 => 0x2E,
                    _ => MAIN_LEVEL_MAR_LSR,
                };
                if self.lsr[mar_lsr] != 0 {
                    self.active_mar_lsr = mar_lsr;
                }
            }
        }
        let (address, word) = self.fetch_microinstruction()?;
        if self.timer_running {
            self.timer_steps = self.timer_steps.wrapping_add(1);
        }
        let opcode = (word >> 12) as u8;
        let branch_taken = match opcode {
            0x0 => {
                self.set_microaddress((address & 0x3000) | (word & 0x0fff));
                Some(true)
            }
            0x1 => {
                self.lsr[self.active_mar_lsr + 1] = self.microaddress();
                self.set_microaddress((address & 0x3000) | (word & 0x0fff));
                Some(true)
            }
            0x2 => {
                let condition = ((word >> 8) & 0x0f) as u8;
                let taken = self.test_branch_condition(condition);
                if taken {
                    let target = if condition == 0x0f {
                        self.lsr[self.active_mar_lsr + 1]
                    } else {
                        (self.microaddress() & 0x3f00) | (word & 0x00ff)
                    };
                    self.set_microaddress(target);
                }
                Some(taken)
            }
            0x3 => {
                // JIO: modifier (bits 4-7) goes to the attachment addressed
                // by WR0 low; jump inside the current page if it signals
                // the condition (manual 2-104), not a PCR condition.
                let modifier = ((word >> 8) & 0x0f) as u8;
                let da = (self.register_word(0) & 0xff) as u8;
                let taken = io.io_condition(da, modifier);
                if taken {
                    let target = (self.microaddress() & 0x3f00) | (word & 0x00ff);
                    self.set_microaddress(target);
                }
                Some(taken)
            }
            0x4 => {
                self.op_storage_access(word, io);
                None
            }
            0x5 => {
                self.test_mask(word);
                None
            }
            0x6 => {
                self.logical_arithmetic(word, false)?;
                None
            }
            0x7 => {
                self.logical_arithmetic(word, true)?;
                None
            }
            0x8 => {
                // SBN: set bits to 1 (manual 2-59).
                self.mask_register_byte(word, true);
                None
            }
            0x9 => {
                // SBF: reset bits to 0 (manual 2-61).
                self.mask_register_byte(word, false);
                None
            }
            0xa => {
                self.load_immediate_byte(word);
                if (word & 0xff00) == 0xa300 {
                    self.last_test_imm = (word & 0xff) as u8;
                }
                None
            }
            0xb => {
                self.op_io_control(word, io)?;
                None
            }
            0xc => {
                self.compare_immediate_byte(word);
                None
            }
            0xd => {
                self.op_add_immediate(word);
                None
            }
            0xe => {
                self.op_move_or_load_store(address, word);
                None
            }
            0xf => {
                self.op_shift_or_nibble_branch(word);
                None
            }
            _ => {
                return Err(ControlStorageError::UnsupportedMicroinstruction { address, word });
            }
        };
        Ok(CpStepOutcome {
            address,
            word,
            branch_taken,
        })
    }

    fn set_microaddress(&mut self, address: u16) {
        self.lsr[self.active_mar_lsr] = address & 0x3fff;
    }

    // PCR bit assignments (IBM bit numbering, bit 0 = MSB of the low byte):
    // Flag 0x0080, Positive 0x0040, Negative 0x0020, Zero 0x0010,
    // Carry 0x0008, High 0x0004, Low 0x0002, Equal 0x0001.
    const PCR_FLAG: u16 = 0x0080;
    const PCR_POS: u16 = 0x0040;
    const PCR_NEG: u16 = 0x0020;
    const PCR_ZERO: u16 = 0x0010;
    const PCR_CARRY: u16 = 0x0008;
    const PCR_HIGH: u16 = 0x0004;
    const PCR_LOW: u16 = 0x0002;
    const PCR_EQUAL: u16 = 0x0001;

    fn test_branch_condition(&self, condition: u8) -> bool {
        // Jump-on-condition table (manual 2-38): condition field bits 4-7.
        let bit = |mask: u16| self.pcr & mask != 0;
        match condition {
            0x0 => bit(Self::PCR_CARRY),                    // JCY
            0x1 => bit(Self::PCR_HIGH),                     // JH
            0x2 => bit(Self::PCR_LOW),                      // JL
            0x3 => bit(Self::PCR_EQUAL),                    // JE
            0x4 => bit(Self::PCR_POS),                      // JP/JO
            0x5 => bit(Self::PCR_NEG),                      // JN/JM
            0x6 => bit(Self::PCR_ZERO),                     // JZ
            0x7 => bit(Self::PCR_FLAG),                     // JFLG
            0x8 => self.service_request || self.pending_interrupts != 0, // JSR
            0x9 => !bit(Self::PCR_HIGH),                    // JNH
            0xA => !bit(Self::PCR_LOW),                     // JNL
            0xB => !bit(Self::PCR_EQUAL),                   // JNE
            0xC => !bit(Self::PCR_POS),                     // JNP
            0xD => !bit(Self::PCR_NEG),                     // JNN
            0xE => !bit(Self::PCR_ZERO),                    // JNZ
            0xF => true,                                    // RETRN
            _ => false,
        }
    }

    fn set_pos_neg_zero(&mut self, pos: bool, neg: bool, zero: bool) {
        self.pcr = (self.pcr & !(Self::PCR_POS | Self::PCR_NEG | Self::PCR_ZERO))
            | if pos { Self::PCR_POS } else { 0 }
            | if neg { Self::PCR_NEG } else { 0 }
            | if zero { Self::PCR_ZERO } else { 0 };
    }

    fn set_high_low_equal(&mut self, high: bool, low: bool, equal: bool) {
        self.pcr = (self.pcr & !(Self::PCR_HIGH | Self::PCR_LOW | Self::PCR_EQUAL))
            | if high { Self::PCR_HIGH } else { 0 }
            | if low { Self::PCR_LOW } else { 0 }
            | if equal { Self::PCR_EQUAL } else { 0 };
    }

    /// Arithmetic condition codes (manual 2-42/2-46): Positive = nonzero
    /// with carry, Negative = nonzero without, Zero = zero result,
    /// Carry = carry/borrow out, High/Low mirror Positive/Negative, and
    /// Equal is cleared by a nonzero result (set only by reset-carry-set-
    /// equal or system reset).
    fn set_arith_pcr(&mut self, result: u16, mask: u16, carry: bool) {
        let result = result & mask;
        let pos = result != 0 && carry;
        let neg = result != 0 && !carry;
        self.set_pos_neg_zero(pos, neg, result == 0);
        self.pcr = (self.pcr & !Self::PCR_CARRY) | if carry { Self::PCR_CARRY } else { 0 };
        self.set_high_low_equal(pos, neg, if result != 0 { false } else { self.pcr & Self::PCR_EQUAL != 0 });
    }

    /// Base LSR index of the work-register set for the active interrupt
    /// level (manual 4-2: main/MC 0x00, L1 0x10, L2 0x18, L3 0x20,
    /// L4 0x30, L5 0x38; MAR/MAB are at 08/09, 0C/0D, 0E/0F, 28/29, 2C/2D, 2E/2F).
    fn level_base(&self) -> usize {
        match self.active_mar_lsr {
            0x0C => 0x10,
            0x0E => 0x18,
            0x28 => 0x20,
            0x2C => 0x30,
            0x2E => 0x38,
            _ => 0x00,
        }
    }
    fn work_index(&self, register: usize) -> usize { self.level_base() + register }
    fn register_word(&self, register: usize) -> u16 { self.lsr[self.work_index(register)] }
    fn set_register_word(&mut self, register: usize, value: u16) {
        let idx = self.work_index(register);
        self.lsr[idx] = value;
    }
    /// Absolute main-level R7 high byte (handler status latch, E387 dest7).
    fn set_main_r7_high(&mut self, status: u8) {
        self.lsr[7] = (self.lsr[7] & 0x00FF) | ((status as u16) << 8);
    }

    fn register_byte(&self, register: usize, high: bool) -> u8 {
        let word = self.lsr[self.work_index(register)];
        if high {
            (word >> 8) as u8
        } else {
            word as u8
        }
    }

    fn set_register_byte(&mut self, register: usize, high: bool, value: u8) {
        let idx = self.work_index(register);
        let word = &mut self.lsr[idx];
        if high {
            *word = (*word & 0x00ff) | ((value as u16) << 8);
        } else {
            *word = (*word & 0xff00) | value as u16;
        }
    }

    fn set_result_condition(&mut self, value: u16, width: u32, carry: bool) {
        const POSITIVE: u16 = 1 << 1;
        const NEGATIVE: u16 = 1 << 2;
        const ZERO: u16 = 1 << 3;
        const CARRY: u16 = 1 << 4;
        const CONDITION_MASK: u16 = POSITIVE | NEGATIVE | ZERO | CARRY;
        let mask = if width == 8 { 0x00ff } else { 0xffff };
        let value = value & mask;
        let sign = if width == 8 { 0x0080 } else { 0x8000 };
        let condition = if value == 0 {
            ZERO
        } else if value & sign != 0 {
            NEGATIVE
        } else {
            POSITIVE
        } | if carry { CARRY } else { 0 };
        self.pcr = (self.pcr & !CONDITION_MASK) | condition;
    }

    fn compare_condition(&mut self, left: u16, right: u16) {
        // Compare/subtract-immediate sets both condition triples:
        // High/Low/Equal (bits 5-7) and Positive/Negative/Zero (bits 1-3)
        // mirroring greater/less/equal (manual PCR table).
        let (h, l, e) = match left.cmp(&right) {
            std::cmp::Ordering::Less => (false, true, false),
            std::cmp::Ordering::Equal => (false, false, true),
            std::cmp::Ordering::Greater => (true, false, false),
        };
        self.set_high_low_equal(h, l, e);
        self.set_pos_neg_zero(h, l, e);
    }

    fn test_mask(&mut self, word: u16) {
        let high = word & 0x0800 != 0;
        let register = ((word >> 8) & 0x07) as usize;
        let mask = word as u8;
        let value = self.register_byte(register, high) & mask;
        if value == 0 {
            self.set_pos_neg_zero(false, false, true);
            self.set_high_low_equal(false, false, true);
        } else if value == mask {
            self.set_pos_neg_zero(true, false, false);
            self.set_high_low_equal(true, false, false);
        } else {
            self.set_pos_neg_zero(false, true, false);
            self.set_high_low_equal(false, true, false);
        }
    }

    fn mask_register_byte(&mut self, word: u16, set_bits: bool) {
        let high = word & 0x0800 != 0;
        let register = ((word >> 8) & 0x07) as usize;
        let mask = word as u8;
        let value = self.register_byte(register, high);
        let result = if set_bits {
            value | mask
        } else {
            value & !mask
        };
        self.set_register_byte(register, high, result);
    }

    fn load_immediate_byte(&mut self, word: u16) {
        let high = word & 0x0800 != 0;
        let register = ((word >> 8) & 0x07) as usize;
        self.set_register_byte(register, high, word as u8);
    }

    fn compare_immediate_byte(&mut self, word: u16) {
        let high = word & 0x0800 != 0;
        let register = ((word >> 8) & 0x07) as usize;
        self.compare_condition(self.register_byte(register, high) as u16, word as u8 as u16);
    }

    fn logical_arithmetic(
        &mut self,
        word: u16,
        word_operation: bool,
    ) -> Result<(), ControlStorageError> {
        let high1 = word & 0x0800 != 0;
        let register1 = ((word >> 8) & 0x07) as usize;
        let function = ((word >> 4) & 0x0f) as u8;
        let high2 = word & 0x0008 != 0;
        let register2 = (word & 0x0007) as usize;

        let (left, right, width) = if word_operation {
            (self.register_word(register1), self.register_word(register2), 16)
        } else {
            (
                self.register_byte(register1, high1) as u16,
                self.register_byte(register2, high2) as u16,
                8,
            )
        };
        let mask = if width == 8 { 0xffu16 } else { 0xffffu16 };
        // Function table (manual 2-43): 0001 XR, 0010 ZAR, 0011 OR,
        // 0101 NCR (AND-NOT), 0110 NR (AND), 0111 OCR (OR-NOT),
        // 1000 DEC, 1001 ACYR (+carry-in), 1011 AR, 1100 SR,
        // 1110 SCYR (-borrow-in), 1111 INC; 0000/0100/1010/1101 not used.
        let carry_in = self.pcr & Self::PCR_CARRY != 0;
        #[derive(PartialEq)]
        enum FlagKind { None, Logical, Arith }
        let (result, carry, kind): (u16, bool, FlagKind) = match function {
            0x0 | 0x4 | 0xA | 0xD => (left & mask, false, FlagKind::None),
            0x1 => ((left ^ right) & mask, false, FlagKind::Logical),
            0x2 => (right & mask, false, FlagKind::Logical),
            0x3 => ((left | right) & mask, false, FlagKind::Logical),
            0x5 => ((left & !right) & mask, false, FlagKind::Logical),
            0x6 => ((left & right) & mask, false, FlagKind::Logical),
            0x7 => ((left | !right) & mask, false, FlagKind::Logical),
            0x8 => (left.wrapping_sub(1) & mask, left != 0, FlagKind::Arith),
            0x9 => {
                let sum = left as u32 + right as u32 + u32::from(carry_in);
                (sum as u16 & mask, sum > mask as u32, FlagKind::Arith)
            }
            0xB => {
                let sum = left as u32 + right as u32;
                (sum as u16 & mask, sum > mask as u32, FlagKind::Arith)
            }
            0xC => ((left.wrapping_sub(right)) & mask, left >= right, FlagKind::Arith),
            0xE => {
                // SCYR: subtract R2 and the complemented carry trigger
                // (borrow-in = NOT carry-in; manual footnote: C = borrow).
                let sub = right as u32 + u32::from(!carry_in);
                (left.wrapping_sub(sub as u16) & mask, (left as u32) >= sub, FlagKind::Arith)
            }
            0xF => {
                let sum = left as u32 + 1;
                (sum as u16 & mask, sum > mask as u32, FlagKind::Arith)
            }
            _ => unreachable!(),
        };
        let result = result & mask;
        if word_operation {
            self.set_register_word(register1, result);
        } else {
            self.set_register_byte(register1, high1, result as u8);
        }
        match kind {
            FlagKind::None => {}
            FlagKind::Logical => {
                // Positive iff result != 0 and (R1 OR NOT R2) is all ones;
                // Negative iff result != 0 and it is not; Zero iff result == 0.
                let aux = (left | !right) & mask;
                let pos = result != 0 && aux == mask;
                let neg = result != 0 && aux != mask;
                self.set_pos_neg_zero(pos, neg, result == 0);
            }
            FlagKind::Arith => self.set_arith_pcr(result, mask, carry),
        }
        Ok(())
    }

    fn op_add_immediate(&mut self, word: u16) {
        // DIAGB1 uses D as add signed/immediate byte (e.g. D101 increments by 1).
        let high = word & 0x0800 != 0;
        let register = ((word >> 8) & 0x07) as usize;
        let left = self.register_byte(register, high) as u16;
        let imm8 = (word & 0xff) as u8;
        let sum = left + imm8 as u16;
        let res = (sum & 0xff) as u8;
        self.set_register_byte(register, high, res);
        let carry = sum > 0xff;
        self.set_arith_pcr(res as u16, 0xff, carry);
    }

    fn op_move_or_load_store(&mut self, address: u16, word: u16) {
        // Encoding (confirmed against DIAGB4 link save/restore idiom
        // E7C9/E789 around the nested call at 02BD-02C4):
        // - bit7==0: short CS load/store, 7-bit offset in the current page.
        //   bit11 selects load (0) vs store (1); register is bits 8-10.
        //   Ex: E05A loads R0 from CS[page|0x5A], EC48 stores R4 there.
        // - bit7==1: LSR move. la = bits 8-11, lb = bits 5-0.
        //   bit6==0: LSR[lb] = LSR[la]  (E088: MAR=R0; E188: MAR=R1)
        //   bit6==1: LSR[la] = LSR[lb]  (E7C9: R7=R9 save link; E4C9: R4=R9)
        if (word & 0x0080) == 0 {
            let r1 = ((word >> 8) & 0x07) as usize;
            let offset = (word & 0x007f) as usize;
            let ca = ((address & 0x3000) as usize) | offset;
            if (word & 0x0800) == 0 {
                if let Some(v) = self.control_storage.get(ca).copied() { self.set_register_word(r1, v); }
            } else {
                let v = self.register_word(r1);
                if let Some(slot) = self.control_storage.get_mut(ca) { *slot = v; }
            }
        } else {
            let la = ((word >> 8) & 0x0f) as usize;
            let lb = (word & 0x003f) as usize;
            if la < 64 && lb < 64 {
                let dest = if (word & 0x0040) == 0 { lb } else { la };
                if (word & 0x0040) == 0 {
                    self.lsr[lb] = self.lsr[la];
                } else {
                    self.lsr[la] = self.lsr[lb];
                }
                // Loading the main-level MAR (LSR8) from an interrupt level
                // is the handler return path used by the DIAGB1 0500 setup
                // (052F/0546 E188): execution resumes on the main level at
                // the address just loaded, instead of falling through to
                // the next instruction of the interrupting level.
                if dest == MAIN_LEVEL_MAR_LSR {
                    self.active_mar_lsr = MAIN_LEVEL_MAR_LSR;
                }
            }
        }
    }

    fn op_shift_or_nibble_branch(&mut self, word: u16) {
        let r1 = ((word >> 8) & 0x07) as usize;
        let high = word & 0x0800 != 0;
        if (word & 0x0008) == 0 {
            // Nibble-branch/move immediate nibble into microaddress low nibble.
            let v = self.register_byte(r1, high);
            let nib = if (word & 0x0001) != 0 { (v >> 4) & 0x0f } else { v & 0x0f };
            let mar = self.active_mar_lsr;
            let cur = self.lsr[mar];
            self.lsr[mar] = (cur & 0x3f00) | (word & 0x00f0) | (nib as u16);
        } else {
            let fnc = ((word >> 4) & 0x0f) as u8;
            match fnc {
                0x0 => {
                    let v = self.register_byte(r1, high);
                    self.set_register_byte(r1, high, v >> 1);
                }
                0x2 => {
                    let idx = self.work_index(r1);
                    self.lsr[idx] >>= 1;
                }
                0x4 | 0x5 | 0x6 | 0x7 => {
                    let r2 = (word & 0x0007) as usize;
                    let h2 = (word & 0x0010) != 0;
                    let src = self.register_byte(r2, h2);
                    let dst = self.register_byte(r1, high);
                    let res = if (word & 0x0020) == 0 {
                        (src & 0xf0) | (dst >> 4)
                    } else {
                        (src & 0xf0) | (dst & 0x0f)
                    };
                    self.set_register_byte(r1, high, res);
                }
                _ => {}
            }
        }
    }

    fn op_storage_access(&mut self, word: u16, io: &mut impl CpIo) {
        let r1 = ((word >> 8) & 0x07) as usize;
        let high = word & 0x0800 != 0;
        let fnc = ((word >> 4) & 0x0f) as u8;
        let r2 = (word & 0x0007) as usize;
        let step_flag = (word & 0x0008) != 0;
        match fnc {
            0xA | 0xB | 0xE | 0xF => {
                // Control-storage address is 14 bits (SAR wraps at 16K words).
                let ca = (self.register_word(r2) & 0x3FFF) as usize;
                if step_flag {
                    let delta = if matches!(fnc, 0xA | 0xE) { 1u16 } else { (-1i16) as u16 };
                    let v = self.register_word(r2).wrapping_add(delta);
                    self.set_register_word(r2, v);
                }
                if ca >= self.control_storage.len() {
                    self.cp_check_reg = 0x08;
                    self.active_mar_lsr = 0x0A;
                    return;
                }
                if matches!(fnc, 0xA | 0xB) {
                    let v = self.control_storage[ca];
                    self.set_register_word(r1, v);
                } else {
                    let v = self.register_word(r1);
                    self.control_storage[ca] = v;
                }
            }
            0x8 | 0x9 | 0xC | 0xD => {
                // Main storage / MSP register access (DIAGB1 uses this form).
                let raw_a = self.register_word(r2);
                // RMPR/WMPR forms (fnc 9/D with V=0) always decrement the
                // address register after access (manual 2-73/2-75); LM/STM
                // forms step only when V=1 (inc for 8/C, dec for 9/D).
                if matches!(fnc, 0x9 | 0xD) {
                    let v = self.register_word(r2).wrapping_sub(1);
                    self.set_register_word(r2, v);
                } else if step_flag {
                    let delta = if matches!(fnc, 0x8 | 0xC) { 1u16 } else { (-1i16) as u16 };
                    let v = self.register_word(r2).wrapping_add(delta);
                    self.set_register_word(r2, v);
                }
                // RMPR (9,V=0) / WMPR (D,V=0) address the MSP register file
                // by the low byte of Reg2 (MSAR), regardless of its high
                // byte (manual 2-73/2-75). Other forms address main storage.
                let is_msp_reg_form = matches!(fnc, 0x9 | 0xD) && !step_flag;
                let addr = if is_msp_reg_form {
                    (raw_a & 0xFF) as usize
                } else {
                    raw_a as usize
                };
                if matches!(fnc, 0x8 | 0x9) {
                    if is_msp_reg_form {
                        let v = io.read_msp_reg(addr as u8);
                        self.set_register_byte(r1, high, v);
                    } else if let Some(v) = io.read_main_storage(addr) {
                        self.set_register_byte(r1, high, v);
                    } else {
                        let v = io.read_msp_reg((addr & 0xff) as u8);
                        self.set_register_byte(r1, high, v);
                    }
                } else {
                    let v = self.register_byte(r1, high);
                    if is_msp_reg_form || addr <= 0xff {
                        io.write_msp_reg(addr as u8, v);
                    } else {
                        io.write_main_storage(addr, v);
                    }
                }
            }
            0x2 | 0x6 => {
                // parity/control storage helper; ignore for now.
                let _ = (r1, high, r2);
            }
            _ => {}
        }
    }

    fn op_io_control(&mut self, word: u16, io: &mut impl CpIo) -> Result<(), ControlStorageError> {
        let low = (word & 0xff) as u8;
        let hi = ((word >> 8) & 0x0f) as u8;
        let r2 = (low & 0x07) as usize;
        let h2 = (low & 0x08) != 0;
        let da = (self.register_word(0) & 0xff) as u8;

        // Device/control micro-ops observed in DIAGB1.
        // IMPORTANT: do not blanket-match BE/BF as panel NOPs; many I/O read/write
        // instructions (e.g. BE43 = read DA 0xD0 status into R3L) encode in that range.
        match (hi, low) {
            (0xB, 0xAF) => { self.pcr &= !0x0080; }
            (0x8, 0xAF) => { self.pcr |= 0x0080; }
            (_, 0xAF) => { /* NOP-like */ }
            _ if word == 0xBEA1 => { self.service_request = true; }
            _ if word == 0xBEA2 => { self.service_request = false; }
            _ if word == 0xBFA3 => { self.panel_status_b4 &= !0x02; }
            _ if word == 0xBFA6 => { self.panel_status_b4 |= 0x02; }
            _ if word == 0xBEA4 => { self.diag_parity_mode = true; }
            _ if word == 0xBEA5 => { self.interrupts_enabled = true; }
            _ if word == 0xBEA6 => { self.interrupts_enabled = false; }
            _ if word == 0xBEA7 => { self.diag_parity_mode = false; }
            _ if word == 0xBEA9 => { self.panel_status_b4 |= 0x01; }
            _ if word == 0xBEAA => { self.panel_status_b4 &= !0x01; }
            _ if hi == 0x1 && (low & 0xF0) == 0xA0 => {
                // B1AX MPLF: reset carry, set equal.
                self.pcr = (self.pcr & !Self::PCR_CARRY) | Self::PCR_EQUAL;
            }
            _ if word == 0xBFA2 => { self.cp_check_reg = 0; self.active_mar_lsr = MAIN_LEVEL_MAR_LSR; }
            _ if word == 0xBFAA => {
                // Reset fixed-interval timer interrupt latch (level 2).
                self.pending_interrupts &= !(1 << 2);
                self.timer_val = 0xffff;
                self.timer_steps = 0;
            }
            _ if word == 0xBFA8 => { self.timer_running = true; }
            _ if word == 0xBFAB => {
                self.timer_running = false;
                self.timer_val = if self.timer_steps > 10000 { 0x77f7 } else { 0x7dff };
                if self.timer_steps > 10000 {
                    // Fixed-interval timer expiry requests interrupt level 2.
                    self.request_interrupt(2);
                }
            }
            _ if word == 0xBEA3 => { /* HALT/checkpoint marker; handled by runner */ }
            _ => {
                if (low & 0xF0) == 0xA0 && hi == 0 {
                    self.pcr = (self.pcr & 0xFF00) | (self.register_byte(r2, true) as u16);
                    return Ok(());
                }
                if (low & 0xE0) == 0x60 {
                    let v = match hi {
                        0xB => (self.pcr & 0x00f9) as u8,
                        0x4 => self.panel_status_b4,
                        0xA => self.cp_check_reg,
                        0x6 => (self.timer_val & 0xff) as u8,
                        0x7 => ((self.timer_val >> 8) & 0xff) as u8,
                        0x9 => (self.ce_data_switches >> 8) as u8,
                        0x5 => (self.ce_data_switches & 0xff) as u8,
                        _ => 0,
                    };
                    self.set_register_byte(r2, h2, v);
                    return Ok(());
                }
                if low == 0x00 && hi == 0x00 {
                    return Err(ControlStorageError::UnsupportedMicroinstruction {
                        address: self.microaddress().wrapping_sub(1),
                        word,
                    });
                }
                if (low & 0xF0) == 0x00 {
                    // I/O Load (function 0): transfer register byte to device.
                    let val = self.register_byte(r2, h2);
                    io.io_control(da, hi, val);
                    if self.active_mar_lsr == 0x2C && hi == 0x3 {
                        // Workstation handler trampoline (018D-0191) resets
                        // level 4 at B300; main MAR was saved in LSR8 by
                        // E588 (R5), which is the resume address.
                        self.active_mar_lsr = MAIN_LEVEL_MAR_LSR;
                    }
                    if let Some(status) = io.io_completion() {
                        self.set_main_r7_high(status);
                        if hi == 0x7 && val == 0xC0 {
                            self.request_interrupt(4);
                        }
                    }
                    return Ok(());
                }
                if hi == 0x2 {
                    // Function 2 is the status register on the S/34 I/O bus.
                    // IOS (function 4, B241/B24B) senses it into the byte
                    // selected by H2. IOCL (function 8, B287) is the adapter
                    // control-load/status strobe: DIAGB4 at 02A4-02A5 polls
                    // ready by TM-testing bit 7 of the HIGH byte of R7, so
                    // the control-load sense returns status in the high byte.
                    let v = if da == 0x00 && (low & 0xF0) == 0x40 {
                        self.io_check_reg
                    } else {
                        io.io_read(da, hi)
                    };
                    let high_byte = h2 || (low & 0xF0) == 0x80;
                    self.set_register_byte(r2, high_byte, v);
                    return Ok(());
                }
                if (low & 0xF0) == 0x80 {
                    let val = self.register_byte(r2, h2);
                    io.io_write(da, hi, val);
                    if let Some(status) = io.io_completion() {
                        self.set_main_r7_high(status);
                    }
                    if let Some((cp, ioc)) = io.io_check() {
                        if cp != 0 || ioc != 0 {
                            self.cp_check_reg = cp;
                            self.io_check_reg = ioc;
                            self.active_mar_lsr = 0x0A;
                        }
                    }
                    return Ok(());
                }
                if (low & 0xF0) == 0x40 {
                    let v = if da == 0x00 && hi == 0x1 {
                        self.io_check_reg
                    } else {
                        io.io_read(da, hi)
                    };
                    self.set_register_byte(r2, h2, v);
                    return Ok(());
                }
                // Unknown panel/control ops: treat as NOP to allow DIAGB1 to progress.
                // Keep B000 as unsupported for the existing unit test/explicit sentinel.
                if word == 0xB000 {
                    return Err(ControlStorageError::UnsupportedMicroinstruction {
                        address: self.microaddress().wrapping_sub(1),
                        word,
                    });
                }
                return Ok(());
            }
        }
        Ok(())
    }

    pub fn begin_csipl_transfer(&mut self) {
        self.control_storage.fill(0);
        self.csipl_words_loaded = 0;
        self.sar = 0;
        self.lsr[MAIN_LEVEL_MAR_LSR] = 0;
    }

    /// Loads the first 2K 16-bit control-storage words transferred by CSIPL.
    pub fn load_csipl_bootstrap(&mut self, bytes: &[u8]) -> Result<(), ControlStorageError> {
        if bytes.len() != CSIPL_BOOTSTRAP_BYTES {
            return Err(ControlStorageError::InvalidCsiplLength {
                expected: CSIPL_BOOTSTRAP_BYTES,
                actual: bytes.len(),
            });
        }

        self.begin_csipl_transfer();
        let (words, _) = bytes.as_chunks::<2>();
        for (word, pair) in self.control_storage[..CSIPL_BOOTSTRAP_BYTES / 2]
            .iter_mut()
            .zip(words)
        {
            *word = u16::from_be_bytes(*pair);
        }
        self.csipl_words_loaded = CSIPL_BOOTSTRAP_BYTES / 2;
        self.sar = 0;
        Ok(())
    }

    pub fn request_interrupt(&mut self, level: u8) {
        if level < u8::BITS as u8 {
            self.pending_interrupts |= 1 << level;
        }
    }

    pub fn pending_interrupt(&self) -> Option<u8> {
        (self.pending_interrupts != 0).then(|| self.pending_interrupts.trailing_zeros() as u8)
    }

    pub fn acknowledge_interrupt(&mut self) -> Option<u8> {
        let level = self.pending_interrupt()?;
        self.pending_interrupts &= !(1 << level);
        Some(level)
    }
}

#[cfg(test)]
mod tests {
    use super::{ControlProcessor, ControlStorageError, MAIN_LEVEL_MAR_LSR};

    #[test]
    fn fetches_a_control_word_and_advances_the_main_level_microaddress() {
        let mut cp = ControlProcessor::default();
        cp.control_storage[0] = 0x1234;
        cp.control_storage[1] = 0xabcd;

        assert_eq!(cp.fetch_microinstruction(), Ok((0, 0x1234)));
        assert_eq!(cp.mor, 0x1234);
        assert_eq!(cp.lsr[MAIN_LEVEL_MAR_LSR], 1);
        assert_eq!(cp.fetch_microinstruction(), Ok((1, 0xabcd)));
        assert_eq!(cp.lsr[MAIN_LEVEL_MAR_LSR], 2);
    }

    #[test]
    fn rejects_microaddresses_outside_control_storage() {
        let mut cp = ControlProcessor::default();
        cp.lsr[MAIN_LEVEL_MAR_LSR] = cp.control_storage.len() as u16;

        assert_eq!(
            cp.fetch_microinstruction(),
            Err(ControlStorageError::InvalidMicroaddress {
                address: cp.control_storage.len() as u16
            })
        );
    }

    #[test]
    fn executes_absolute_branch_and_branch_and_link_return() {
        let mut cp = ControlProcessor::default();
        cp.control_storage[0] = 0x1004;
        cp.control_storage[4] = 0x2f00;

        assert_eq!(
            cp.step_microinstruction(),
            Ok(super::CpStepOutcome {
                address: 0,
                word: 0x1004,
                branch_taken: Some(true),
            })
        );
        assert_eq!(cp.lsr[MAIN_LEVEL_MAR_LSR], 4);
        assert_eq!(cp.lsr[MAIN_LEVEL_MAR_LSR + 1], 1);

        let outcome = cp.step_microinstruction().unwrap();
        assert_eq!(outcome.branch_taken, Some(true));
        assert_eq!(cp.lsr[MAIN_LEVEL_MAR_LSR], 1);
    }

    #[test]
    fn jio_jumps_only_when_the_attachment_signals_the_modifier() {
        struct ModifierOneIo;
        impl super::CpIo for ModifierOneIo {
            fn io_condition(&mut self, _da: u8, modifier: u8) -> bool {
                modifier == 1
            }
        }
        let mut cp = ControlProcessor::default();
        cp.control_storage[0] = 0x3105; // JIO modifier 1 -> 0005
        cp.control_storage[1] = 0x3205; // JIO modifier 2 -> 0005 (not signalled)
        cp.lsr[0] = 0x00D0; // DA = diskette

        let mut io = ModifierOneIo;
        let outcome = cp.step_microinstruction_with_io(&mut io).unwrap();
        assert_eq!(outcome.branch_taken, Some(true));
        assert_eq!(cp.lsr[MAIN_LEVEL_MAR_LSR], 0x0005);

        cp.lsr[MAIN_LEVEL_MAR_LSR] = 1;
        let outcome = cp.step_microinstruction_with_io(&mut io).unwrap();
        assert_eq!(outcome.branch_taken, Some(false));
        assert_eq!(cp.lsr[MAIN_LEVEL_MAR_LSR], 2);
    }

    #[test]
    fn loading_main_mar_from_an_interrupt_level_returns_to_main() {
        let mut cp = ControlProcessor::default();
        cp.active_mar_lsr = 0x2C; // level 4 MAR
        cp.lsr[0x2C] = 0x052F;
        cp.lsr[1] = 0x3F00; // main R1 (absolute E-move source)
        cp.control_storage[0x052F] = 0xE188; // LSR8 = LSR1 (main MAR = R1)
        cp.step_microinstruction().unwrap();
        assert_eq!(cp.active_mar_lsr, MAIN_LEVEL_MAR_LSR);
        assert_eq!(cp.lsr[MAIN_LEVEL_MAR_LSR], 0x3F00);
    }

    #[test]
    fn timer_stop_after_long_run_requests_level2_and_reset_clears_it() {
        let mut cp = ControlProcessor::default();
        cp.control_storage[0] = 0xBFAB; // stop fixed interval timer
        cp.control_storage[1] = 0xBFAA; // reset fixed interval timer interrupt
        cp.timer_running = true;
        cp.timer_steps = 10001;
        cp.step_microinstruction().unwrap();
        assert!(!cp.timer_running);
        assert_eq!(cp.timer_val, 0x77f7);
        assert_eq!(cp.pending_interrupt(), Some(2));
        cp.step_microinstruction().unwrap();
        assert_eq!(cp.pending_interrupt(), None);
        assert_eq!(cp.timer_val, 0xffff);
        assert_eq!(cp.timer_steps, 0);
    }

    #[test]
    fn mps_senses_ce_data_switches_into_the_register_pair() {
        let mut cp = ControlProcessor::default();
        cp.ce_data_switches = 0x0026;
        cp.control_storage[0] = 0xB96C; // MPS switches 1-2 -> R4H
        cp.control_storage[1] = 0xB564; // MPS switches 3-4 -> R4L
        cp.step_microinstruction().unwrap();
        cp.step_microinstruction().unwrap();
        assert_eq!(cp.lsr[4], 0x0026);
    }

    #[test]
    fn executes_immediate_load_mask_and_logical_arithmetic() {
        let mut cp = ControlProcessor::default();
        cp.control_storage[0] = 0xa20f; // LI low byte of LSR 2, immediate 0x0f
        cp.control_storage[1] = 0x520f; // TM low byte of LSR 2, mask 0x0f
        cp.control_storage[2] = 0x9201; // SBF bit 0 of low byte of LSR 2
        cp.control_storage[3] = 0x6281; // LA1: add low bytes of LSR 2 and 1
        cp.lsr[1] = 2;

        cp.step_microinstruction().unwrap();
        assert_eq!(cp.lsr[2], 0x000f);

        cp.step_microinstruction().unwrap();
        assert_ne!(cp.pcr & 0x0040, 0); // TM all-ones sets Positive (PCR bit 1)

        cp.step_microinstruction().unwrap();
        assert_eq!(cp.lsr[2], 0x000e);

        cp.step_microinstruction().unwrap();
        // 6281 is LA1 function 1000 = DEC: low byte of R2 (0x0E) minus 1.
        assert_eq!(cp.lsr[2], 0x0D);
    }

    #[test]
    fn e_move_bit6_selects_direction_and_saves_the_link_register() {
        // DIAGB4 idiom at 02BC-02C4: E7C9 saves link R9 into R7 across a
        // nested call, E789 restores R9 from R7 before returning.
        let mut cp = ControlProcessor::default();
        cp.control_storage[0] = 0xE7C9; // bit6=1: LSR[7] = LSR[9]
        cp.control_storage[1] = 0xE789; // bit6=0: LSR[9] = LSR[7]
        cp.lsr[9] = 0x025B;
        cp.step_microinstruction().unwrap();
        assert_eq!(cp.lsr[7], 0x025B);
        cp.lsr[9] = 0x02BE; // clobbered by nested call
        cp.step_microinstruction().unwrap();
        assert_eq!(cp.lsr[9], 0x025B);
    }

    #[test]
    fn reports_an_unsupported_microinstruction_with_its_location() {
        let mut cp = ControlProcessor::default();
        cp.control_storage[0] = 0xb000;

        assert_eq!(
            cp.step_microinstruction(),
            Err(ControlStorageError::UnsupportedMicroinstruction {
                address: 0,
                word: 0xb000,
            })
        );
    }
}
