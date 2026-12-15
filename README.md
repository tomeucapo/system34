# IBM System/34 Emulator

Rust emulator project for the IBM System/34, based on IBM's technical
documentation available from [Bitsavers](https://bitsavers.org/pdf/ibm/system34/).

## Current status

The project implements decoding and functional execution for the 25 base
Main Storage Processor (MSP) machine instructions, with single-step execution,
registers, indexed/direct addressing, status conditions, and bounded main
storage. `SVC` raises a modeled Control Processor interrupt request (reporting
the R/Q selection) and suspends the MSP, except for machine-level services
09 and 0C. `XFER` models the extended-control-
storage supervisor entry selected by its R-byte, treats R-bytes 08/09 as no-ops,
and raises a program check for invalid selectors. Zoned decimal arithmetic
follows the documented ARR recomplement rules and accepts non-decimal digit
nibbles, as the hardware does not validate them.

Diskette images in ImageDisk (`.IMD`) format can be mounted and read by physical
CHS or System/34 sequential sector address. The parser preserves deleted-record,
CRC-error and unavailable-sector markers. The first CSIPL step loads the 4096
byte C0/H0/R1 bootstrap record into the first 2048 Control Storage words.
Use `cargo run -- path/to/diskette.IMD` to inspect an image's IMD comment,
track count, and sector count.

Check several diskette images for a structurally valid CSIPL bootstrap record
at C0/H0/R1 with:

```sh
cargo run -- --inspect-csipl image1.IMD image2.IMD
```

This verifies the record is present, not deleted, has no CRC error, and is
4,096 bytes. If an IMD image marks that sector as unavailable, its data payload
was not captured; that alone does not establish whether the original disk had
CSIPL data there. This distinction matters for diagnostic diskettes: IBM's
System/34 theory manual documents 4,096-byte FM records on track 00. The
bootstrap is not yet executed by the emulator.

The machine also exposes a local 5251 operator-console model: the default
Model 11 screen is 24x80, Model 1 is 12x80, and each console has a cursor,
screen buffer, and queued keyboard events. `TerminalEmulator` renders that
screen with ANSI escape sequences and translates host terminal input (text,
Enter, editing/control keys, and cursor keys) into console key events. The
console is available through `System34::operator_console()` and
`System34::operator_console_mut()`.

Launch the native graphical 5251 window with:

```sh
cargo run --bin system34-terminal
```

Pass a diskette image path as the first argument to skip typing it in the
IPL DISKETTE field — pressing LOAD then mounts it and loads CSIPL:

```sh
cargo run --bin system34-terminal -- DIAGB1.IMD
```

The window draws the 24x80 CRT using the `3270font` typeface, rasterized for the
screen, with a scanline effect. That font is derived from the x3270 bitmap
font, itself transcribed from an IBM 3270-series terminal. Its upstream BSD
license and attribution are in `assets/`. The virtual Twinax panel simulates
station online/selection, polling, host-to-screen transfers, keyboard returns,
attention and check indicators. This is a logical workstation-link simulation;
it does not model physical Twinax signaling or timing. Controls in the window
can send display text and keyboard events in either direction.

The GUI opens a separate graphical window for the 5340 operator/CE control panel modeled on
IBM's panel layout: Power and Load controls, status lamps, Start/Stop/CE Start,
Reset, Lamp Test, the CE mode selector, interactive hex selector dials, and the
Display/Data readout. The panel is drawn in egui using a physical System/34
console as a visual reference; it exposes MSP and CP registers. `PROC RUN` executes the
MSP continuously; `SYS INSN STEP` advances one MSP instruction; the CP step
modes execute one supported CP microinstruction. `ALTER STOR`, `ALTER MAR`, and
`DPLY STOR` use the switch values to modify or inspect storage and the CP MAR.
The CE plate is arranged beside the registers and the operator panel, with the
controls sized to fit together in the separate panel window without scrolling.
The interface starts at 150% zoom. Use the scale slider in the control panel,
the `A+`/`A−`/`100%` buttons in the main window, or Ctrl + Plus/Minus/0 to adjust
the UI size.

Try the standalone local console and type a few lines with:

```sh
cargo run -- --terminal-demo
```

Enter `/quit` to leave the demo. It exercises the 5251 screen, ANSI renderer,
and keyboard-input decoder without requiring an IPL image.

The CSIPL bytes can be loaded into control storage; the CP now executes a
supported subset of microinstructions, including I/O storage transfers
(`WTCL`/`WTCH`/`RDCL`/`RDCH`/`WTM`/`RDM`) between main/control storage and
the I/O attachment, and the channel supports cycle-steal I/O.
Full CP-driven CSIPL/MSIPL is not yet implemented. Fixed-disk program loading
requires explicit CHS, length, load address, and entry point values; it does not
parse SSP directories or module headers. The virtual Twinax console requests CP
interrupts for keyboard input, but Twinax/diskette timing is not cycle-accurate.
Task address translation/protection is implemented in the MSP: the program
mode register translation bits map instruction fetches and operand accesses
through 32 task ATRs (identity by default; page `0xFF` is protected and
raises a program check), loaded directly, via SVC 0C from the machine's
task ATR template, or through the RMPR/WMPR register window (task ATRs at
`0x80–0xBF`, I/O ATRs at `0xC0–0xFF`, BMR at `0x3C`). The I/O ATRs and CP-side translation are not modeled, and
fields crossing a 2K page boundary under translation are not segmented.
Most `SVC` handler services still raise the modeled level-5 CP interrupt
(their inline parameter bytes are framed and skipped). Serviced at machine
level are SVC 00/01 (general wait/post over a 16-bit condition mask), SVC
02/03 (specific event wait/post on the event control mask in XR1), SVC 09
(sense Address/Data switches), SVC 0C (load task ATRs), SVC 0D (set program
mode register), SVC 23 (test and set, with general-wait on contention),
SVC 2A (move data within the calling task), and SVC 2E (time of day). The
remaining services operate on SSP structures (task control blocks, system
queues, transient areas, action control elements) whose layouts are defined
by the SSP logic manual rather than the functions reference, and this model
executes a single task stream, so they stay CP-interrupt requests. The
scientific interpreter itself — the floating-point conversions selected by
`XFER` 0C-0E and next-instruction execution (05/07) — lives in control
storage microcode that is not part of the base CSIPL image, so those
requests remain `Transfer` outcomes for the CP supervisor; only the
double/real mode switches (0A/0B) are tracked. CP-driven CSIPL boot of the
diagnostic diskettes is close but not complete: DIAGB1's loader microcode
loads its CSIPL bootstrap, finds cylinder 1 and copies its sectors, and
the diagnostic phases then cycle repeatedly on the main level. Its
seek-complete poll now passes (IOCS control-sense implemented; the
diskette interface-2 byte reports ready with bit 0x20 clear), cylinders
2-4 load, and control reaches a loader subroutine at control-storage
0800 (an EBCDIC screen image, including "PRESS ENTER TO CONTINUE",
sits in CS right after it). Its entry transfer requests diskette
interrupt 4 (load modifier 3, tested by JIO11), which breaks the
phase sub-loop and lets the loader continue through cylinder 10,
but the level-4 entry falls into first-stage CP test chunks that
clobber the loader stage counter, so the control-storage load
destination wraps onto the loader itself (stall at 3000) before
the destination selection can switch to main storage for the MSP
program. The MSP has not started and nothing has been written to
the 5251 display yet (localized in the ignored
`diag_b1_boot_probe` test, which accepts `DIAG_FORCE_R3H0=1` to
emulate the loader setup clearing R3H at dispatch entry). Full SSP/MSIPL boot additionally
has no test image in the tree: the SSP diskette's CSIPL record is marked
unavailable in its IMD capture. Unsupported instructions and invalid data
accesses return structured errors.

Implementation references:

- [System/34 Functions Reference, SA21-9243](https://bitsavers.org/pdf/ibm/system34/SA21-9243-4_IBM_System_34_Functions_Reference_5th_ed_198209.pdf)
- [Basic Assembler and Macro Processor Reference, SC21-7705-3](https://bitsavers.org/pdf/ibm/system34/SC21-7705-3_IBM_System_34_Basic_Assembler_and_Macro_Processor_Reference_Manual_4th_ed_198201.pdf)
- [System Unit Theory Diagrams, diskette and control-processor sections](https://bitsavers.org/pdf/ibm/system34/fe/SY31-0458-3_System_34_5340_System_Unit_Theory_Diagrams_Manual_Jul79/)
- [System/34 Theory Diagrams, Diskette 1 / Diskette 2D formats, including diagnostic 4,096-byte records](https://bitsavers.org/pdf/ibm/system34/fe/SY-31-0458-6_IBM_System_34_Theory_Diagrams_Manual_Volume_1_198201/08_33FD_53FD_Diskette_Attachment.pdf)
- [System Support Program Logic Manual, LY21-0050](https://bitsavers.org/pdf/ibm/system34/plm/LY21-0050-0_System_34_System_Support_Program_Logic_Manual_System_Dec77.pdf)

Run the current tests with:

```sh
cargo test
```

## Emulator verification notes

The distinction between implemented behavior and independently verified
hardware behavior is tracked in [`docs/EMULATOR_COVERAGE.md`](docs/EMULATOR_COVERAGE.md).
In particular, DIAGB1 does not yet reach MSP execution or the 5251 menu, and
some diskette seek/status behavior remains empirical.
The same document contains the phased coverage-closure plan for the CP
microinstruction set and diskette I/O contract.

To collect a bounded CP trace for the diskette and wrap-test paths:

```sh
DIAG_STEPS=1500000 DIAG_TRACE_LIMIT=100 \
  DIAG_TRACE_RANGES=0800-0894,3F5D-3F60 \
  SYSTEM34_TRACE_IO=1 cargo test diag_b1_boot_probe -- --ignored --nocapture
```

`DIAG_FORCE_R3H0=1` remains available only as an investigative intervention,
not a faithful boot option.
Set `DIAG_STRICT_BOOT=1` to make the probe fail unless the MSP starts; the
default is report-only because the boot is currently incomplete. `DIAG_TRACE_RANGES`
is a comma-separated list of inclusive hexadecimal `START-END` ranges.
The trace reports each CP word and the active level's registers, PCR,
interrupt-pending state, and simulated disk position; seek I/O lines also show
the command byte and before/after cylinder. These traces localize divergence,
but are not an independent hardware oracle.

The IBM System/34 theory diagrams for the diskette attachment are available
from the [Bitsavers Volume 2 index](https://bitsavers.trailing-edge.com/pdf/ibm/system34/fe/SY-31-0458-6_IBM_System_34_Theory_Diagrams_Manual_Volume_2_198201/).
Section 14, pp. 14-17 and 14-47, documents normal seek as one cylinder per
command and recalibrate as at least 77 seeks toward cylinder 00; the CP
microcode updates its current-cylinder count and compares it with the target.
Section 14, p. 14-34, lists JIO modifier E as “Jump unconditional.” The
diskette IOCS table on p. 14-33 identifies sense modifier A as the Device
Interface byte, including the active-low “Not find bit” at bit 5. This
documents those signal meanings, but the model's timing and complete status
byte are still incomplete.

The same theory-diagram section's I/O Load table specifies modifier 3 as
resetting the interrupt-level-4 request latch. Thus CP word `430D` (RDM with
modifier 3 to diskette DA `D0`) resets that latch; it does not request INT4.
