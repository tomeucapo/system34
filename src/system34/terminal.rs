use std::collections::VecDeque;
use std::io::{self, Write};

/// Screen size of the directly attached 5251 console models.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayStationModel {
    Model1,
    #[default]
    Model11,
}

impl DisplayStationModel {
    pub const fn rows(self) -> usize {
        match self {
            Self::Model1 => 12,
            Self::Model11 => 24,
        }
    }

    pub const fn columns(self) -> usize {
        80
    }
}

/// Keys reported by the operator-console keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalKey {
    Character(char),
    Enter,
    Backspace,
    Tab,
    CursorUp,
    CursorDown,
    CursorLeft,
    CursorRight,
    Clear,
    Attention,
    /// PF1..PF24 program-function keys (value 1..=24).
    Function(u8),
    /// PA1..PA3 program-attention keys (value 1..=3).
    ProgramAttention(u8),
    SystemRequest,
}

/// 5250 AID (attention identifier) byte for a key, as returned in read
/// responses. PF1-PF12 and Enter/Clear/Attn follow the standard table;
/// PF13-PF24 use the shifted PF1-PF12 codes offset into the F3- range.
pub fn terminal_key_aid(key: &TerminalKey) -> u8 {
    match key {
        TerminalKey::Enter => 0xF1,
        TerminalKey::Clear => 0xBD,
        TerminalKey::Attention => 0x6D,
        TerminalKey::SystemRequest => 0x62,
        TerminalKey::Function(n) => match n {
            1..=9 => 0x30 + n,
            10 => 0x3A,
            11 => 0x3B,
            12 => 0x3C,
            13..=24 => 0xE0 + n,
            _ => 0x00,
        },
        TerminalKey::ProgramAttention(n) => match n {
            1 => 0x6C,
            2 => 0x6E,
            3 => 0x6B,
            _ => 0x00,
        },
        _ => 0x00,
    }
}

/// EBCDIC (CP037 subset needed by 5250 diagnostics) to ASCII.
pub fn ebcdic_to_ascii(b: u8) -> char {
    match b {
        0x40 => ' ',
        0x4A => '[',
        0x4B => '.',
        0x4C => '<',
        0x4D => '(',
        0x4E => '+',
        0x4F => '|',
        0x50 => '&',
        0x5A => '!',
        0x5B => '$',
        0x5C => '*',
        0x5D => ')',
        0x5E => ';',
        0x5F => '^',
        0x60 => '-',
        0x61 => '/',
        0x6B => ',',
        0x6C => '%',
        0x6D => '_',
        0x6E => '>',
        0x6F => '?',
        0x7A => ':',
        0x7B => '#',
        0x7C => '@',
        0x7D => '\'',
        0x7E => '=',
        0x7F => '"',
        0x81..=0x89 => (b'a' + (b - 0x81)) as char,
        0x91..=0x99 => (b'j' + (b - 0x91)) as char,
        0xA2..=0xA9 => (b's' + (b - 0xA2)) as char,
        0xC1..=0xC9 => (b'A' + (b - 0xC1)) as char,
        0xD1..=0xD9 => (b'J' + (b - 0xD1)) as char,
        0xE2..=0xE9 => (b'S' + (b - 0xE2)) as char,
        0xF0..=0xF9 => (b'0' + (b - 0xF0)) as char,
        0x0D => '\r',
        0x25 | 0x15 => '\n',
        _ => '\0',
    }
}

/// ASCII used by the GUI/manual display path back to EBCDIC for buffer readback.
pub fn ascii_to_ebcdic(c: char) -> u8 {
    match c {
        ' ' => 0x40,
        '!' => 0x5A, '$' => 0x5B, '*' => 0x5C, ')' => 0x5D, ';' => 0x5E, '^' => 0x5F,
        '-' => 0x60, '/' => 0x61, ',' => 0x6B, '%' => 0x6C, '_' => 0x6D, '>' => 0x6E, '?' => 0x6F,
        ':' => 0x7A, '#' => 0x7B, '@' => 0x7C, '\'' => 0x7D, '=' => 0x7E, '"' => 0x7F,
        '[' => 0x4A, '.' => 0x4B, '<' => 0x4C, '(' => 0x4D, '+' => 0x4E, '|' => 0x4F, '&' => 0x50,
        'a'..='i' => 0x81 + (c as u8 - b'a'),
        'j'..='r' => 0x91 + (c as u8 - b'j'),
        's'..='z' => 0xA2 + (c as u8 - b's'),
        'A'..='I' => 0xC1 + (c as u8 - b'A'),
        'J'..='R' => 0xD1 + (c as u8 - b'J'),
        'S'..='Z' => 0xE2 + (c as u8 - b'S'),
        '0'..='9' => 0xF0 + (c as u8 - b'0'),
        '\n' => 0x15,
        '\r' => 0x0D,
        _ => 0x40,
    }
}

/// Display type decoded from a 5250 screen-attribute byte (0x20..=0x3F).
/// Monochrome 5251-11 values are table-driven; colour-era values that share
/// the same low bits map onto the closest monochrome display behaviour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayType {
    Normal,
    Intensified,
    Nondisplay,
    Blink,
    Reverse,
    Underscore,
    ColumnSeparator,
    Reserved(u8),
}

impl DisplayType {
    pub fn from_attribute(raw: u8) -> Self {
        match raw {
            0x20 => Self::Normal,
            0x21 => Self::Reverse,
            0x22 => Self::Intensified,
            0x24 => Self::Underscore,
            0x27 | 0x2F => Self::Nondisplay,
            0x28 => Self::Blink,
            0x30 => Self::ColumnSeparator,
            _ if raw & 0xE0 == 0x20 => match (raw >> 2) & 0x7 {
                0 => Self::Normal,
                1 => Self::Intensified,
                2 => Self::Nondisplay,
                3 => Self::Blink,
                4 => Self::Reverse,
                5 => Self::Underscore,
                6 => Self::ColumnSeparator,
                n => Self::Reserved(n),
            },
            n => Self::Reserved(n),
        }
    }
    pub fn is_nondisplay(self) -> bool { matches!(self, Self::Nondisplay) }
}

/// A 5250 screen-attribute byte stored in an attribute position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldAttribute {
    pub raw: u8,
    pub display: DisplayType,
}

impl FieldAttribute {
    pub fn new(raw: u8) -> Self { Self { raw, display: DisplayType::from_attribute(raw) } }
    pub fn normal() -> Self { Self::new(0x20) }
    pub fn is_screen_attribute(raw: u8) -> bool { raw & 0xE0 == 0x20 }
    pub fn is_nondisplay(self) -> bool { self.display.is_nondisplay() }
}

/// Field-format word (FFW) of the later/extended SF order.
/// Bit numbering follows IBM (bit15 is the MSB of the 16-bit word).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FieldFormatWord {
    pub raw: u16,
    pub bypass: bool,
    pub dup_enabled: bool,
    pub mdt: bool,
    pub field_type: u8,
    pub auto_enter: bool,
    pub field_exit_required: bool,
    pub uppercase_only: bool,
    pub mandatory_entry: bool,
    pub adjustment: u8,
}

impl FieldFormatWord {
    pub fn decode(raw: u16) -> Self {
        Self {
            raw,
            bypass: raw & 0x2000 != 0,
            dup_enabled: raw & 0x1000 != 0,
            mdt: raw & 0x0800 != 0,
            field_type: ((raw >> 8) & 0x7) as u8,
            auto_enter: raw & 0x0080 != 0,
            field_exit_required: raw & 0x0040 != 0,
            uppercase_only: raw & 0x0020 != 0,
            mandatory_entry: raw & 0x0008 != 0,
            adjustment: (raw & 0x7) as u8,
        }
    }
    pub fn is_signed_numeric(self) -> bool { self.field_type == 7 }
    pub fn is_mandatory_fill(self) -> bool { self.adjustment == 7 }
}

/// One field in the 5250 format table: from its attribute position up to
/// (but not including) the next attribute position or the end of the buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayField {
    pub start_addr: usize,
    pub attribute: FieldAttribute,
    pub format: Option<FieldFormatWord>,
    pub input: bool,
    pub mdt: bool,
    pub length: Option<usize>,
}

impl DisplayField {
    pub fn end_addr(&self, total: usize, fields: &[DisplayField]) -> usize {
        fields.iter().map(|f| f.start_addr).filter(|&a| a > self.start_addr)
            .min().map(|a| a.saturating_sub(1)).unwrap_or(total.saturating_sub(1))
    }
    pub fn contains(&self, addr: usize, total: usize, fields: &[DisplayField]) -> bool {
        addr >= self.start_addr && addr <= self.end_addr(total, fields)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stream5250State {
    Idle,
    EscCommand,
    WtdCc1,
    WtdCc2,
    Data,
    SbaRow,
    SbaCol { row: u8 },
    IcRow,
    IcCol { row: u8 },
    McRow,
    McCol { row: u8 },
    RaChar,
    RaRow { ch: u8 },
    RaCol { ch: u8, row: u8 },
    EaRow,
    EaCol { row: u8 },
    SfFirst,
    SfFfw2 { hi: u8 },
    SfFcw2 { hi: u8, ffw: FieldFormatWord },
    SfAttr { ffw: Option<FieldFormatWord> },
    SfLen1 { attr: FieldAttribute, ffw: Option<FieldFormatWord> },
    SfLen2 { attr: FieldAttribute, ffw: Option<FieldFormatWord>, hi: u8 },
    SohLen,
    SohData { left: u8 },
    TdLen1,
    TdLen2 { hi: u8 },
    TdData { left: usize },
    WsfLen1,
    WsfLen2 { hi: u8 },
    WsfData { left: usize },
    ErrorText,
}

/// Local model of the System/34's directly attached 5251 operator console.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorConsole {
    model: DisplayStationModel,
    screen: Vec<Vec<char>>,
    cursor_row: usize,
    cursor_column: usize,
    keyboard: VecDeque<TerminalKey>,
    // 5250 buffer model (parallel to `screen`, which holds the visible glyphs).
    buffer: Vec<Vec<u8>>,
    attrs: Vec<Vec<Option<FieldAttribute>>>,
    fields: Vec<DisplayField>,
    buffer_addr: usize,
    ic_addr: usize,
    pending_cursor_addr: Option<usize>,
    cursor_from_mc: bool,
    leave_cursor: bool,
    keyboard_locked: bool,
    message_waiting: bool,
    inbound: VecDeque<u8>,
    pending_aid: u8,
    stream_state: Stream5250State,
    saved: Option<SavedScreen5250>,
    pub modern_sf_length: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SavedScreen5250 {
    screen: Vec<Vec<char>>,
    buffer: Vec<Vec<u8>>,
    attrs: Vec<Vec<Option<FieldAttribute>>>,
    fields: Vec<DisplayField>,
    cursor_row: usize,
    cursor_column: usize,
    buffer_addr: usize,
    ic_addr: usize,
}

impl Default for OperatorConsole {
    fn default() -> Self {
        Self::new(DisplayStationModel::default())
    }
}

impl OperatorConsole {
    pub fn new(model: DisplayStationModel) -> Self {
        let total = model.rows() * model.columns();
        let _ = total;
        Self {
            model,
            screen: vec![vec![' '; model.columns()]; model.rows()],
            cursor_row: 0,
            cursor_column: 0,
            keyboard: VecDeque::new(),
            buffer: vec![vec![0x00; model.columns()]; model.rows()],
            attrs: vec![vec![None; model.columns()]; model.rows()],
            fields: Vec::new(),
            buffer_addr: 0,
            ic_addr: 0,
            pending_cursor_addr: None,
            cursor_from_mc: false,
            leave_cursor: false,
            keyboard_locked: false,
            message_waiting: false,
            inbound: VecDeque::new(),
            pending_aid: 0xF1,
            stream_state: Stream5250State::Idle,
            saved: None,
            modern_sf_length: false,
        }
    }

    pub fn model(&self) -> DisplayStationModel {
        self.model
    }

    pub fn rows(&self) -> usize {
        self.model.rows()
    }

    pub fn columns(&self) -> usize {
        self.model.columns()
    }

    pub fn screen(&self) -> &[Vec<char>] {
        &self.screen
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.cursor_row, self.cursor_column)
    }

    pub fn clear_screen(&mut self) {
        for row in &mut self.screen {
            row.fill(' ');
        }
        for row in &mut self.buffer {
            row.fill(0x00);
        }
        for row in &mut self.attrs {
            row.fill(None);
        }
        self.fields.clear();
        self.buffer_addr = 0;
        self.ic_addr = 0;
        self.pending_cursor_addr = None;
        self.cursor_row = 0;
        self.cursor_column = 0;
    }

    /// Positions the display cursor using zero-based row and column values.
    pub fn set_cursor(&mut self, row: usize, column: usize) -> Result<(), TerminalError> {
        if row >= self.rows() || column >= self.columns() {
            return Err(TerminalError::PositionOutOfBounds {
                row,
                column,
                rows: self.rows(),
                columns: self.columns(),
            });
        }
        self.cursor_row = row;
        self.cursor_column = column;
        self.buffer_addr = row * self.columns() + column;
        Ok(())
    }

    /// Writes printable characters at the current cursor, wrapping at the end
    /// of each row and back to the top after the final screen position.
    pub fn write_text(&mut self, text: &str) {
        for character in text.chars() {
            match character {
                '\n' => {
                    self.cursor_row = (self.cursor_row + 1) % self.rows();
                    self.cursor_column = 0;
                }
                '\r' => self.cursor_column = 0,
                character => self.write_character(character),
            }
        }
    }

    pub fn write_at(&mut self, row: usize, column: usize, text: &str) -> Result<(), TerminalError> {
        self.set_cursor(row, column)?;
        self.write_text(text);
        Ok(())
    }

    /// Adds a key to the console's input queue.
    pub fn queue_key(&mut self, key: TerminalKey) {
        self.keyboard.push_back(key);
    }

    /// Returns the next queued key, if one is available.
    pub fn read_key(&mut self) -> Option<TerminalKey> {
        self.keyboard.pop_front()
    }

    /// Returns the next queued key without consuming it. The 5251 AID
    /// sense (fn0) is non-destructive: DIAGB4's wait loop senses the AID
    /// twice (017A: != 00, then 0186: == Enter F1) before the read
    /// response at 02C6 consumes it.
    pub fn peek_key(&self) -> Option<TerminalKey> {
        self.keyboard.front().copied()
    }

    pub fn pending_keys(&self) -> usize {
        self.keyboard.len()
    }


    // ---- 5250 buffer model -------------------------------------------------
    pub fn total_cells(&self) -> usize { self.model.rows() * self.model.columns() }
    pub fn buffer_address(&self) -> usize { self.buffer_addr }
    pub fn ic_address(&self) -> usize { self.ic_addr }
    pub fn cursor_address(&self) -> usize { self.cursor_row * self.columns() + self.cursor_column }
    pub fn fields(&self) -> &[DisplayField] { &self.fields }
    pub fn keyboard_locked(&self) -> bool { self.keyboard_locked }
    pub fn message_waiting(&self) -> bool { self.message_waiting }
    pub fn set_message_waiting(&mut self, on: bool) { self.message_waiting = on; }

    pub fn addr_to_row_col(&self, addr: usize) -> (usize, usize) {
        (addr / self.columns(), addr % self.columns())
    }
    /// 5250 row/column (1-based binary bytes) to linear buffer address.
    /// Column 0 is accepted only for row 1 (field starting at row 1, column 1).
    pub fn row_col_to_addr(&self, row: u8, col: u8) -> Option<usize> {
        let (r, c) = (row as usize, col as usize);
        if r == 1 && c == 0 { return Some(0); }
        if r >= 1 && r <= self.rows() && c >= 1 && c <= self.columns() {
            Some((r - 1) * self.columns() + (c - 1))
        } else { None }
    }
    pub fn set_buffer_address(&mut self, addr: usize) {
        self.buffer_addr = addr % self.total_cells().max(1);
    }
    pub fn set_cursor_address(&mut self, addr: usize) {
        let (r, c) = self.addr_to_row_col(addr % self.total_cells().max(1));
        self.cursor_row = r;
        self.cursor_column = c;
        self.buffer_addr = addr % self.total_cells().max(1);
    }
    pub fn buffer_byte_at(&self, addr: usize) -> Option<u8> {
        let (r, c) = self.addr_to_row_col(addr);
        self.buffer.get(r).and_then(|row| row.get(c)).copied()
    }
    pub fn field_attribute_at(&self, addr: usize) -> Option<FieldAttribute> {
        let (r, c) = self.addr_to_row_col(addr);
        self.attrs.get(r).and_then(|row| row.get(c)).copied().flatten()
    }
    fn field_containing(&self, addr: usize) -> Option<&DisplayField> {
        let total = self.total_cells();
        self.fields.iter().filter(|f| f.contains(addr, total, &self.fields)).last()
    }
    fn write_cell(&mut self, addr: usize, ebcdic: u8, attr: Option<FieldAttribute>) {
        let total = self.total_cells();
        let addr = addr % total.max(1);
        let (r, c) = self.addr_to_row_col(addr);
        self.buffer[r][c] = ebcdic;
        self.attrs[r][c] = attr;
        self.screen[r][c] = if attr.is_some() {
            ' '
        } else if ebcdic == 0x00 {
            ' '
        } else if self.field_containing(addr).map(|f| f.attribute.is_nondisplay()).unwrap_or(false) {
            ' '
        } else {
            let ch = ebcdic_to_ascii(ebcdic);
            if ch == '\0' { ' ' } else { ch }
        };
    }
    /// Writes one EBCDIC byte at the current buffer address and advances it
    /// (wrapping at the end of the buffer), as data characters do in 5250.
    pub fn write_buffer_byte(&mut self, ebcdic: u8) {
        let addr = self.buffer_addr;
        // Data overwrites any attribute marker at this position; attributes
        // themselves are written through write_field_attribute.
        self.write_cell(addr, ebcdic, None);
        self.buffer_addr = (addr + 1) % self.total_cells().max(1);
    }
    pub fn write_buffer_byte_at(&mut self, addr: usize, ebcdic: u8) {
        self.write_cell(addr, ebcdic, None);
    }
    pub fn write_field_attribute(&mut self, attr: FieldAttribute, format: Option<FieldFormatWord>, length: Option<usize>) {
        let addr = self.buffer_addr;
        self.write_cell(addr, attr.raw, Some(attr));
        let input = format.is_some();
        let mdt = format.map(|f| f.mdt).unwrap_or(false);
        if let Some(existing) = self.fields.iter_mut().find(|f| f.start_addr == addr) {
            existing.attribute = attr;
            existing.format = format;
            existing.input = input;
            existing.mdt = mdt;
            existing.length = length;
        } else {
            self.fields.push(DisplayField { start_addr: addr, attribute: attr, format, input, mdt, length });
            self.fields.sort_by_key(|f| f.start_addr);
        }
        self.buffer_addr = (addr + 1) % self.total_cells().max(1);
    }
    fn erase_range(&mut self, start: usize, end_inclusive: usize) {
        let total = self.total_cells();
        let mut a = start % total.max(1);
        loop {
            self.write_cell(a, 0x00, None);
            if a == end_inclusive || a == total.saturating_sub(1) { break; }
            a += 1;
        }
    }
    fn null_input_fields(&mut self) {
        let total = self.total_cells();
        let fields = self.fields.clone();
        for f in &fields {
            if !f.input && f.format.is_some() { continue; }
            let end = f.end_addr(total, &fields);
            for a in (f.start_addr + 1)..=end { self.write_cell(a, 0x00, None); }
        }
    }
    fn clear_format_table(&mut self) { self.fields.clear(); }
    fn erase_write(&mut self) {
        self.clear_screen();
        let attr = FieldAttribute::normal();
        self.write_cell(0, attr.raw, Some(attr));
        self.fields.push(DisplayField { start_addr: 0, attribute: attr, format: None, input: false, mdt: false, length: None });
        self.buffer_addr = 1 % self.total_cells().max(1);
        self.ic_addr = self.buffer_addr;
    }
    fn horizontal_tab(&mut self) {
        if let Some(next) = self.fields.iter().map(|f| f.start_addr).filter(|&a| a > self.buffer_addr).min() {
            self.buffer_addr = (next + 1) % self.total_cells().max(1);
        } else {
            self.buffer_addr = self.ic_addr;
        }
    }
    fn new_line(&mut self) {
        let (r, _) = self.addr_to_row_col(self.buffer_addr);
        let next_row = (r + 1) % self.rows();
        self.buffer_addr = next_row * self.columns();
    }
    fn apply_cc1(&mut self, cc1: u8) {
        if cc1 & 0x80 != 0 { self.keyboard_locked = true; self.inbound.clear(); }
        if cc1 & 0x40 != 0 { for f in &mut self.fields { f.mdt = false; } }
        if cc1 & 0x20 != 0 { self.null_input_fields(); }
    }
    fn apply_cc2(&mut self, cc2: u8) {
        self.leave_cursor = cc2 & 0x40 != 0;
        if cc2 & 0x08 != 0 { self.keyboard_locked = false; }
        if cc2 & 0x02 != 0 { self.message_waiting = false; }
        if cc2 & 0x01 != 0 { self.message_waiting = true; }
    }
    /// Closes a WTD/EW/EWA stream: applies the pending IC cursor (unless CC2
    /// says leave the cursor), then returns the parser to Idle.
    fn set_visible_cursor(&mut self, addr: usize) {
        let (r, c) = self.addr_to_row_col(addr % self.total_cells().max(1));
        self.cursor_row = r;
        self.cursor_column = c;
    }
    pub fn end_5250_command(&mut self) {
        if self.stream_state != Stream5250State::Idle {
            if self.cursor_from_mc {
                // Last IC/MC was MC: cursor already moved, IC does not override.
            } else if !self.leave_cursor {
                let target = self.pending_cursor_addr.unwrap_or(self.ic_addr);
                self.set_visible_cursor(target);
            }
            self.pending_cursor_addr = None;
            self.cursor_from_mc = false;
            self.leave_cursor = false;
            self.stream_state = Stream5250State::Idle;
        }
    }
    pub fn generate_read_response(&mut self, mdt_only: bool) {
        let (cr, cc) = (self.cursor_row as u8, self.cursor_column as u8);
        self.inbound.push_back(cr);
        self.inbound.push_back(cc);
        self.inbound.push_back(self.pending_aid);
        // The read response consumes the pending AID/key (fn0 sense is
        // non-destructive peek; see peek_key).
        self.pending_aid = 0;
        self.keyboard.pop_front();
        let total = self.total_cells();
        let fields = self.fields.clone();
        for f in &fields {
            if mdt_only && !f.mdt { continue; }
            if f.format.is_some() && !f.input { continue; }
            let end = f.end_addr(total, &fields);
            let mut start = f.start_addr + 1;
            while start <= end && self.buffer_byte_at(start) == Some(0x00) { start += 1; }
            let (r, c) = self.addr_to_row_col(start.min(total.saturating_sub(1)));
            self.inbound.push_back(0x11);
            self.inbound.push_back((r + 1) as u8);
            self.inbound.push_back((c + 1) as u8);
            if start <= end {
                for a in start..=end {
                    if let Some(b) = self.buffer_byte_at(a) { self.inbound.push_back(b); }
                }
            }
        }
    }
    pub fn take_inbound_byte(&mut self) -> Option<u8> { self.inbound.pop_front() }
    pub fn inbound_pending(&self) -> usize { self.inbound.len() }
    pub fn set_pending_aid(&mut self, aid: u8) { self.pending_aid = aid; }
    pub fn pending_aid(&self) -> u8 { self.pending_aid }
    pub fn save_screen(&mut self) {
        self.saved = Some(SavedScreen5250 {
            screen: self.screen.clone(), buffer: self.buffer.clone(), attrs: self.attrs.clone(),
            fields: self.fields.clone(), cursor_row: self.cursor_row, cursor_column: self.cursor_column,
            buffer_addr: self.buffer_addr, ic_addr: self.ic_addr,
        });
    }
    pub fn restore_screen(&mut self) {
        if let Some(s) = self.saved.clone() {
            self.screen = s.screen; self.buffer = s.buffer; self.attrs = s.attrs;
            self.fields = s.fields; self.cursor_row = s.cursor_row; self.cursor_column = s.cursor_column;
            self.buffer_addr = s.buffer_addr; self.ic_addr = s.ic_addr;
        }
    }
    pub fn feed_5250_byte(&mut self, byte: u8) {
        use Stream5250State as S;
        match self.stream_state {
            S::Idle => match byte {
                0x01 => { self.buffer_addr = 0; self.stream_state = S::WtdCc1; }
                0x02 => self.generate_read_response(false),
                0x03 | 0x06 | 0x82 | 0x72 => self.generate_read_response(byte != 0x72),
                0x83 => self.generate_read_response(true),
                0x04 => self.stream_state = S::EscCommand,
                0x05 | 0x07 => { self.erase_write(); self.stream_state = S::WtdCc1; }
                0x08 => { self.null_input_fields(); self.set_cursor_address(self.ic_addr); }
                0x09 => { self.erase_write(); }
                0x0F => {}
                _ => { self.stream_state = S::Data; self.feed_5250_data(byte); }
            },
            S::EscCommand => {
                self.stream_state = S::Idle;
                match byte {
                    0x40 | 0x20 => { self.erase_write(); self.keyboard_locked = true; self.set_cursor_address(1); }
                    0x50 => { self.clear_format_table(); self.erase_write(); }
                    0x11 => { self.buffer_addr = 0; self.stream_state = S::WtdCc1; }
                    0x42 => self.generate_read_response(false),
                    0x52 | 0x82 => self.generate_read_response(true),
                    0x62 | 0x64 | 0x66 | 0x68 | 0x6A | 0x6C | 0x72 | 0x83 => self.generate_read_response(false),
                    0x21 => { self.set_buffer_address((self.rows() - 1) * self.columns() + 1); self.stream_state = S::ErrorText; }
                    0xF3 => self.stream_state = S::WsfLen1,
                    0x02 => self.save_screen(),
                    0x12 => self.restore_screen(),
                    0x23 => self.stream_state = S::WsfData { left: 3 },
                    _ => {}
                }
            }
            S::WtdCc1 => { self.apply_cc1(byte); self.stream_state = S::WtdCc2; }
            S::WtdCc2 => { self.apply_cc2(byte); self.stream_state = S::Data; }
            S::Data => self.feed_5250_data(byte),
            S::ErrorText => {
                if byte == 0x13 { self.stream_state = S::IcRow; } else { self.write_buffer_byte(byte); }
            }
            S::SbaRow => self.stream_state = S::SbaCol { row: byte },
            S::SbaCol { row } => {
                if let Some(addr) = self.row_col_to_addr(row, byte) { self.buffer_addr = addr; }
                self.stream_state = S::Data;
            }
            S::IcRow => self.stream_state = S::IcCol { row: byte },
            S::IcCol { row } => {
                if let Some(addr) = self.row_col_to_addr(row, byte) {
                    self.ic_addr = addr;
                    self.pending_cursor_addr = Some(addr);
                    self.cursor_from_mc = false;
                }
                self.stream_state = S::Data;
            }
            S::McRow => self.stream_state = S::McCol { row: byte },
            S::McCol { row } => {
                if let Some(addr) = self.row_col_to_addr(row, byte) {
                    self.set_visible_cursor(addr);
                    // Last of IC/MC wins for the final cursor position; MC
                    // does not move the buffer address for following data.
                    self.pending_cursor_addr = None;
                    self.cursor_from_mc = true;
                }
                self.stream_state = S::Data;
            }
            S::RaChar => self.stream_state = S::RaRow { ch: byte },
            S::RaRow { ch } => self.stream_state = S::RaCol { ch, row: byte },
            S::RaCol { ch, row } => {
                if let Some(end) = self.row_col_to_addr(row, byte) {
                    let start = self.buffer_addr;
                    if end >= start { self.erase_range(start, end); for a in start..=end { self.write_cell(a, ch, None); } }
                    self.buffer_addr = (end + 1) % self.total_cells().max(1);
                }
                self.stream_state = S::Data;
            }
            S::EaRow => self.stream_state = S::EaCol { row: byte },
            S::EaCol { row } => {
                if let Some(end) = self.row_col_to_addr(row, byte) {
                    if end >= self.buffer_addr { self.erase_range(self.buffer_addr, end); }
                }
                self.stream_state = S::Data;
            }
            S::SfFirst => {
                if FieldAttribute::is_screen_attribute(byte) {
                    let attr = FieldAttribute::new(byte);
                    if self.modern_sf_length {
                        self.stream_state = S::SfLen1 { attr, ffw: None };
                    } else {
                        self.write_field_attribute(attr, None, None);
                        self.stream_state = S::Data;
                    }
                } else {
                    self.stream_state = S::SfFfw2 { hi: byte };
                }
            }
            S::SfFfw2 { hi } => {
                let ffw = FieldFormatWord::decode(((hi as u16) << 8) | byte as u16);
                self.stream_state = S::SfAttr { ffw: Some(ffw) };
            }
            S::SfAttr { ffw } => {
                if FieldAttribute::is_screen_attribute(byte) {
                    self.stream_state = S::SfLen1 { attr: FieldAttribute::new(byte), ffw };
                } else {
                    self.stream_state = S::SfFcw2 { hi: byte, ffw: ffw.unwrap_or_default() };
                }
            }
            S::SfFcw2 { hi, ffw } => {
                let _ = hi;
                self.stream_state = S::SfAttr { ffw: Some(ffw) };
            }
            S::SfLen1 { attr, ffw } => self.stream_state = S::SfLen2 { attr, ffw, hi: byte },
            S::SfLen2 { attr, ffw, hi } => {
                let length = ((hi as usize) << 8) | byte as usize;
                self.write_field_attribute(attr, ffw, Some(length));
                self.stream_state = S::Data;
            }
            S::SohLen => {
                self.clear_format_table();
                if byte == 0 || byte > 7 { self.stream_state = S::Data; }
                else { self.stream_state = S::SohData { left: byte }; }
            }
            S::SohData { left } => {
                self.stream_state = if left <= 1 { S::Data } else { S::SohData { left: left - 1 } };
            }
            S::TdLen1 => self.stream_state = S::TdLen2 { hi: byte },
            S::TdLen2 { hi } => {
                let left = ((hi as usize) << 8) | byte as usize;
                self.stream_state = if left == 0 { S::Data } else { S::TdData { left } };
            }
            S::TdData { left } => {
                self.write_buffer_byte(byte);
                self.stream_state = if left <= 1 { S::Data } else { S::TdData { left: left - 1 } };
            }
            S::WsfLen1 => self.stream_state = S::WsfLen2 { hi: byte },
            S::WsfLen2 { hi } => {
                let len = (((hi as usize) << 8) | byte as usize).saturating_sub(2);
                self.stream_state = if len == 0 { S::Idle } else { S::WsfData { left: len } };
            }
            S::WsfData { left } => {
                self.stream_state = if left <= 1 { S::Idle } else { S::WsfData { left: left - 1 } };
            }
        }
    }
    fn feed_5250_data(&mut self, byte: u8) {
        use Stream5250State as S;
        match byte {
            0x01 => { self.clear_format_table(); self.stream_state = S::SohLen; }
            0x02 => self.stream_state = S::RaChar,
            0x03 => self.stream_state = S::EaRow,
            0x05 => self.horizontal_tab(),
            0x10 => self.stream_state = S::TdLen1,
            0x11 => self.stream_state = S::SbaRow,
            0x13 => self.stream_state = S::IcRow,
            0x14 => self.stream_state = S::McRow,
            0x15 => self.new_line(),
            0x1D => self.stream_state = S::SfFirst,
            _ => self.write_buffer_byte(byte),
        }
    }
    pub fn process_5250_stream(&mut self, stream: &[u8]) {
        for &b in stream { self.feed_5250_byte(b); }
        self.end_5250_command();
    }

    fn write_character(&mut self, character: char) {
        let character = if (' '..='~').contains(&character) {
            character
        } else {
            '?'
        };
        self.buffer[self.cursor_row][self.cursor_column] = ascii_to_ebcdic(character);
        self.screen[self.cursor_row][self.cursor_column] = character;
        self.cursor_column += 1;
        if self.cursor_column == self.columns() {
            self.cursor_column = 0;
            self.cursor_row = (self.cursor_row + 1) % self.rows();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalError {
    PositionOutOfBounds {
        row: usize,
        column: usize,
        rows: usize,
        columns: usize,
    },
}

impl std::fmt::Display for TerminalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PositionOutOfBounds {
                row,
                column,
                rows,
                columns,
            } => write!(
                f,
                "terminal cursor position ({row}, {column}) is outside {rows}x{columns} screen"
            ),
        }
    }
}

impl std::error::Error for TerminalError {}

/// ANSI renderer and keyboard-byte decoder for a local operator-console view.
///
/// The input decoder accepts printable ASCII, Enter, Backspace, Tab, Ctrl-C,
/// Ctrl-L, and the standard ANSI cursor-key sequences. A host frontend can feed
/// it bytes from its terminal and render the virtual console to that terminal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TerminalEmulator {
    input_state: InputState,
    last_was_carriage_return: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum InputState {
    #[default]
    Normal,
    Escape,
    Csi,
}

impl TerminalEmulator {
    /// Redraws the virtual screen and positions the host cursor over the 5251
    /// cursor. ANSI row/column coordinates are one-based.
    pub fn render<W: Write>(&self, console: &OperatorConsole, output: &mut W) -> io::Result<()> {
        output.write_all(b"\x1b[2J\x1b[H")?;
        for (index, row) in console.screen.iter().enumerate() {
            for character in row {
                write!(output, "{character}")?;
            }
            if index + 1 != console.rows() {
                output.write_all(b"\r\n")?;
            }
        }
        let (row, column) = console.cursor();
        write!(output, "\x1b[{};{}H", row + 1, column + 1)?;
        output.flush()
    }

    /// Translates host terminal input bytes into queued 5251 keyboard events.
    /// Incomplete escape sequences are retained for the next call.
    pub fn handle_input(&mut self, bytes: &[u8], console: &mut OperatorConsole) {
        for byte in bytes.iter().copied() {
            match self.input_state {
                InputState::Normal => self.handle_normal_byte(byte, console),
                InputState::Escape => {
                    self.input_state = if byte == b'[' {
                        InputState::Csi
                    } else {
                        InputState::Normal
                    };
                }
                InputState::Csi => {
                    let key = match byte {
                        b'A' => Some(TerminalKey::CursorUp),
                        b'B' => Some(TerminalKey::CursorDown),
                        b'C' => Some(TerminalKey::CursorRight),
                        b'D' => Some(TerminalKey::CursorLeft),
                        _ => None,
                    };
                    if let Some(key) = key {
                        console.queue_key(key);
                    }
                    self.input_state = InputState::Normal;
                }
            }
        }
    }

    fn handle_normal_byte(&mut self, byte: u8, console: &mut OperatorConsole) {
        if byte == 0x1b {
            self.input_state = InputState::Escape;
            self.last_was_carriage_return = false;
            return;
        }

        if byte == b'\n' && self.last_was_carriage_return {
            self.last_was_carriage_return = false;
            return;
        }

        self.last_was_carriage_return = byte == b'\r';
        let key = match byte {
            b'\r' | b'\n' => Some(TerminalKey::Enter),
            0x08 | 0x7f => Some(TerminalKey::Backspace),
            b'\t' => Some(TerminalKey::Tab),
            0x03 => Some(TerminalKey::Attention),
            0x0c => Some(TerminalKey::Clear),
            0x20..=0x7e => Some(TerminalKey::Character(byte as char)),
            _ => None,
        };
        if let Some(key) = key {
            console.queue_key(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DisplayStationModel, OperatorConsole, TerminalEmulator, TerminalKey};

    #[test]
    fn models_5251_screen_sizes_and_defaults_to_the_console_model() {
        let console = OperatorConsole::default();
        assert_eq!(console.model(), DisplayStationModel::Model11);
        assert_eq!((console.rows(), console.columns()), (24, 80));
        assert_eq!(
            (OperatorConsole::new(DisplayStationModel::Model1).rows(), 80),
            (12, 80)
        );
    }

    #[test]
    fn writes_at_cursor_and_wraps_across_the_screen() {
        let mut console = OperatorConsole::new(DisplayStationModel::Model1);
        console.write_at(0, 78, "ABCD").unwrap();

        assert_eq!(&console.screen()[0][78..80], &['A', 'B']);
        assert_eq!(&console.screen()[1][..2], &['C', 'D']);
        assert_eq!(console.cursor(), (1, 2));
    }

    #[test]
    fn rejects_cursor_positions_outside_the_model_screen() {
        let mut console = OperatorConsole::default();
        assert!(console.set_cursor(24, 0).is_err());
        assert!(console.set_cursor(0, 80).is_err());
    }

    #[test]
    fn decodes_keyboard_bytes_and_split_cursor_sequences() {
        let mut console = OperatorConsole::default();
        let mut emulator = TerminalEmulator::default();
        emulator.handle_input(b"A\r\n\x7f\x03\x1b[", &mut console);
        emulator.handle_input(b"D", &mut console);

        assert_eq!(console.pending_keys(), 5);
        assert_eq!(console.read_key(), Some(TerminalKey::Character('A')));
        assert_eq!(console.read_key(), Some(TerminalKey::Enter));
        assert_eq!(console.read_key(), Some(TerminalKey::Backspace));
        assert_eq!(console.read_key(), Some(TerminalKey::Attention));
        assert_eq!(console.read_key(), Some(TerminalKey::CursorLeft));
    }

    #[test]
    fn renders_ansi_screen_and_cursor() {
        let mut console = OperatorConsole::new(DisplayStationModel::Model1);
        console.write_at(1, 2, "OK").unwrap();
        let mut output = Vec::new();

        TerminalEmulator::default()
            .render(&console, &mut output)
            .unwrap();

        let rendered = String::from_utf8(output).unwrap();
        assert!(rendered.starts_with("\x1b[2J\x1b[H"));
        assert!(rendered.contains("\x1b[2;5H"));
        assert!(rendered.contains("OK"));
    }
    #[test]
    fn sba_sf_text_and_ic_place_text_and_cursor() {
        let mut console = OperatorConsole::default();
        // EW, CC1, CC2, SBA row2/col3, SF attr normal, "HI", IC row2/col5
        console.process_5250_stream(&[0x05, 0x00, 0x00, 0x11, 2, 3, 0x1D, 0x20, 0xC8, 0xC9, 0x13, 2, 5]);
        assert_eq!(console.screen()[1][3], 'H');
        assert_eq!(console.screen()[1][4], 'I');
        assert_eq!(console.cursor(), (1, 4));
        assert_eq!(console.ic_address(), 84);
        assert!(console.fields().iter().any(|f| f.start_addr == 82));
        assert_eq!(console.field_attribute_at(82).map(|a| a.raw), Some(0x20));
    }

    #[test]
    fn nondisplay_field_hides_text_but_readback_keeps_it() {
        let mut console = OperatorConsole::default();
        console.process_5250_stream(&[0x05, 0x00, 0x00, 0x11, 1, 2, 0x1D, 0x27, 0xE7, 0x13, 1, 2]);
        // E7 = 'X' in EBCDIC, stored but not displayed.
        assert_eq!(console.buffer_byte_at(2), Some(0xE7));
        assert_eq!(console.screen()[0][2], ' ');
        console.generate_read_response(false);
        let inbound: Vec<u8> = console.inbound.drain(..).collect();
        assert!(inbound.contains(&0xE7), "readback should contain X: {inbound:02X?}");
    }

    #[test]
    fn ra_fills_through_address_and_td_writes_raw_bytes() {
        let mut console = OperatorConsole::default();
        console.process_5250_stream(&[0x05, 0x00, 0x00, 0x11, 1, 2, 0x02, 0xC8, 1, 5]);
        assert_eq!(&console.screen()[0][1..5], &['H', 'H', 'H', 'H']);
        assert_eq!(console.buffer_address(), 5);
        console.process_5250_stream(&[0x01, 0x00, 0x00, 0x11, 1, 1, 0x10, 0x00, 0x02, 0x11, 0x13]);
        assert_eq!(console.buffer_byte_at(0), Some(0x11));
        assert_eq!(console.buffer_byte_at(1), Some(0x13));
    }

    #[test]
    fn mc_moves_cursor_without_changing_ic() {
        let mut console = OperatorConsole::default();
        console.process_5250_stream(&[0x01, 0x00, 0x00, 0x13, 3, 4, 0x14, 1, 2]);
        assert_eq!(console.ic_address(), 2 * 80 + 3);
        assert_eq!(console.cursor(), (0, 1));
    }

    #[test]
    fn modern_sf_with_ffw_defines_input_field_and_length() {
        let mut console = OperatorConsole::default();
        // WTD, CCs, SBA 1/1, SF FFW=4000 (alpha shift), attr 20, length 0003, data ABC
        console.process_5250_stream(&[0x01, 0x00, 0x00, 0x11, 1, 1, 0x1D, 0x40, 0x00, 0x20, 0x00, 0x03, 0xC1, 0xC2, 0xC3]);
        let field = console.fields().iter().find(|f| f.start_addr == 0).expect("input field at 0");
        assert!(field.input);
        assert_eq!(field.length, Some(3));
        assert_eq!(&console.screen()[0][1..4], &['A', 'B', 'C']);
    }

}
