//! The memory bus: maps the 16-bit address space onto the hardware.
//!
//! | Range       | Contents                          |
//! |-------------|-----------------------------------|
//! | 0000–7FFF   | Cartridge ROM (banked by the MBC) |
//! | 8000–9FFF   | VRAM                              |
//! | A000–BFFF   | Cartridge RAM                     |
//! | C000–DFFF   | Work RAM (D000–DFFF banked on CGB) |
//! | E000–FDFF   | Echo of C000–DDFF                 |
//! | FE00–FE9F   | OAM (sprite attributes)           |
//! | FEA0–FEFF   | Unusable                          |
//! | FF00–FF7F   | I/O registers                     |
//! | FF80–FFFE   | High RAM                          |
//! | FFFF        | Interrupt enable (IE)             |

use crate::apu::Apu;
use crate::boot::BootRom;
use crate::cartridge::Cartridge;
use crate::cheats::Cheats;
use crate::debugger::Breakpoints;
use crate::joypad::Joypad;
use crate::ppu::Ppu;
use crate::serial::Serial;
use crate::timer::Timer;
use serde::{Deserialize, Serialize};
use serde_big_array::BigArray;

use crate::sgb::Sgb;

/// Interrupt bits, shared by IE ($FFFF) and IF ($FF0F).
pub mod interrupt {
    pub const VBLANK: u8 = 1 << 0;
    pub const STAT: u8 = 1 << 1;
    pub const TIMER: u8 = 1 << 2;
    pub const SERIAL: u8 = 1 << 3;
    pub const JOYPAD: u8 = 1 << 4;
}

#[derive(Serialize, Deserialize)]
pub struct Bus {
    pub cart: Cartridge,
    pub ppu: Ppu,
    pub timer: Timer,
    pub joypad: Joypad,
    pub serial: Serial,
    pub apu: Apu,
    /// Not part of save states: kept across loads.
    #[serde(skip)]
    pub cheats: Cheats,
    /// Not part of save states: kept across loads.
    #[serde(skip)]
    pub breaks: Breakpoints,
    /// Game Boy Color hardware (in CGB mode or DMG compatibility mode).
    pub cgb_hardware: bool,
    /// CGB mode: the CGB registers (banks, palettes, speed, VRAM DMA) are available.
    /// Off on a DMG and in the CGB's DMG compatibility mode.
    pub cgb: bool,
    /// Super Game Boy: the SNES side that colours the picture and adds a border.
    pub sgb: Option<Box<Sgb>>,
    /// KEY0 ($FF4C) bit 2, written by the CGB boot ROM: switch to DMG compatibility mode
    /// when the boot ROM is unmapped.
    key0_dmg: bool,
    /// Work RAM: 8 banks of 4 KiB (the DMG only uses banks 0 and 1).
    wram: Vec<u8>,
    /// SVBK ($FF70): work RAM bank at $D000 (CGB).
    svbk: u8,
    /// Undocumented CGB registers $FF72–$FF75 (plain storage; $FF75 keeps bits 4–6).
    undocumented: [u8; 4],
    /// $FEA0–$FEFF, which the CGB Gambatte was tested on stores like RAM (the DMG reads $00).
    #[serde(with = "BigArray")]
    unusable: [u8; 0x60],
    /// KEY1 ($FF4D) bit 0: a speed switch is armed and happens on the next STOP (CGB).
    speed_switch_armed: bool,
    /// RP ($FF56): the infrared port (CGB): bit 0 the LED, bits 6–7 = 3 enable reading.
    #[serde(default)]
    rp: u8,
    /// Infrared light from outside (another Game Boy's LED; see [`crate::Link`]).
    #[serde(skip)]
    pub ir_input: bool,
    /// The frame sequencer sees DIV's falling edges one M-cycle late. Each switch to
    /// double speed with the APU on toggles this; powering the APU off clears it. It only
    /// applies in double speed (AGE's spsw-ch2-lc-delay).
    apu_div_late: bool,
    /// A frame sequencer step held back by `apu_div_late`, taken in the next M-cycle.
    apu_step_due: bool,
    /// CGB double speed: the CPU, timer, serial port and OAM DMA run twice as fast.
    pub double_speed: bool,
    /// Odd T-cycle left over when halving CPU cycles for the PPU and APU.
    half_cycle: u32,
    /// After a speed switch: CPU T-cycles the PPU, APU and cartridge clock still run at the
    /// old rate.
    #[serde(default)]
    speed_switch_delay: u32,
    #[serde(with = "BigArray")]
    hram: [u8; 0x7F],
    /// Not part of save states: kept across loads.
    #[serde(skip)]
    boot_rom: Option<BootRom>,
    /// Whether the boot ROM is mapped over $0000–$00FF (until $FF50 is written).
    boot_rom_mapped: bool,
    /// Last value written to DMA ($FF46).
    dma_page: u8,
    pub interrupt_enable: u8,
    pub interrupt_flag: u8,
    dma: Dma,
    hdma: Hdma,
    /// The CPU is in HALT (or the pause after a speed switch): HBlank starts no block.
    cpu_halted: bool,
    /// The CPU halted (or stopped) outside HBlank, so waking in one starts its block.
    #[serde(default)]
    allow_hdma_on_wake: bool,
    /// Line and dot at which the current HBlank's block is requested.
    #[serde(default)]
    hdma_request_at: Option<(u8, u32)>,
}

/// CGB VRAM DMA ($FF51–$FF55): copies 16-byte blocks into VRAM, either all at once
/// (general purpose) or one block at the start of each HBlank.
#[derive(Serialize, Deserialize, Default, Clone, Copy)]
struct Hdma {
    source: u16,
    /// Destination as written (HDMA3/4); VRAM is addressed by its low 13 bits, and the
    /// transfer stops when it wraps past $FFFF.
    dest: u16,
    /// Blocks left in an HBlank transfer, minus one (bits 0–6 of HDMA5).
    remaining: u8,
    /// An HBlank transfer is in progress.
    active: bool,
    /// A transfer runs at the CPU's next opcode fetch (`Cpu::run_hdma`).
    #[serde(default)]
    on: bool,
}

/// CPU T-cycles from the start of STOP's operand fetch during which the PPU, APU and
/// cartridge clock still run at the old rate: into double speed, and back to normal speed.
/// A round trip then shifts the PPU's phase like hardware does (Gambatte's hwtests,
/// speedchange/* and lcd_offset/*).
const SPEED_SWITCH_DELAY_TO_DOUBLE: u32 = 12;
const SPEED_SWITCH_DELAY_TO_NORMAL: u32 = 2;

/// The memory buses OAM DMA can collide with the CPU on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MemoryBus {
    Video,
    External,
    WorkRam,
    Invalid,
}

/// OAM DMA state. A write to $FF46 starts a transfer after one M-cycle of setup; it then
/// copies one byte per M-cycle for 160 M-cycles. While it runs, the CPU cannot use OAM
/// or the bus the DMA reads from.
#[derive(Serialize, Deserialize, Default, Clone, Copy)]
struct Dma {
    /// A requested transfer: (source page, T-cycles until it starts).
    pending: Option<(u8, u8)>,
    /// The running transfer: (source address of the next byte, T-cycles into its M-cycle).
    active: Option<(u16, u8)>,
    /// DMG: a CPU write to the bus the transfer reads from is lost, but changes the byte
    /// being transferred: ANDed with it from work RAM, replaced by it from other sources.
    write_conflict: Option<u8>,
}

impl Bus {
    pub fn new(cart: Cartridge) -> Self {
        Self {
            cart,
            ppu: Ppu::new(),
            timer: Timer::new(),
            joypad: Joypad::new(),
            serial: Serial::new(),
            apu: Apu::new(),
            cheats: Cheats::new(),
            breaks: Breakpoints::default(),
            cgb_hardware: false,
            cgb: false,
            sgb: None,
            key0_dmg: false,
            wram: vec![0; 0x8000],
            svbk: 0,
            undocumented: [0; 4],
            unusable: [0; 0x60],
            speed_switch_armed: false,
            rp: 0,
            ir_input: false,
            apu_div_late: false,
            apu_step_due: false,
            double_speed: false,
            half_cycle: 0,
            speed_switch_delay: 0,
            hram: [0; 0x7F],
            boot_rom: None,
            boot_rom_mapped: false,
            dma_page: 0xFF,
            interrupt_enable: 0,
            interrupt_flag: 0x01,
            dma: Dma::default(),
            hdma: Hdma {
                remaining: 0x7F,
                ..Hdma::default()
            },
            cpu_halted: false,
            allow_hdma_on_wake: false,
            hdma_request_at: None,
        }
    }

    /// A bus at power-on, with `boot` mapped over the start of the cartridge ROM.
    pub fn power_on(cart: Cartridge, boot: BootRom) -> Self {
        Self {
            ppu: Ppu::power_on(),
            timer: Timer::power_on(),
            apu: Apu::power_on(),
            interrupt_flag: 0,
            boot_rom: Some(boot),
            boot_rom_mapped: true,
            ..Self::new(cart)
        }
    }

    pub fn boot_rom_mapped(&self) -> bool {
        self.boot_rom_mapped
    }

    /// Switches to Game Boy Color hardware in CGB mode.
    pub fn set_cgb(&mut self) {
        self.cgb_hardware = true;
        self.cgb = true;
        self.ppu.set_cgb();
        self.apu.set_cgb();
    }

    /// Switches CGB hardware to DMG compatibility mode: the game sees a DMG, but its
    /// shades are coloured through palette RAM (BG palette 0, OBJ palettes 0 and 1).
    pub fn enter_dmg_compat(&mut self) {
        self.cgb = false;
        self.ppu.enter_dmg_compat();
    }

    /// $FF50 write: unmaps the boot ROM (for good); the CGB boot ROM may have asked for
    /// DMG compatibility mode through KEY0.
    fn unmap_boot_rom(&mut self, value: u8) {
        if value & 1 == 0 || !self.boot_rom_mapped {
            return;
        }
        self.boot_rom_mapped = false;
        if self.cgb_hardware && self.key0_dmg {
            self.enter_dmg_compat();
        }
    }

    /// Index into `wram` for an address in $C000–$FDFF.
    fn wram_index(&self, addr: u16) -> usize {
        let offset = addr as usize & 0x0FFF;
        if addr & 0x1000 == 0 {
            offset
        } else {
            let bank = if self.cgb { (self.svbk & 7).max(1) } else { 1 };
            bank as usize * 0x1000 + offset
        }
    }

    /// The work RAM bank at $D000–$DFFF (1 on the original Game Boy).
    pub fn wram_bank(&self) -> usize {
        if self.cgb {
            usize::from((self.svbk & 7).max(1))
        } else {
            1
        }
    }

    /// Work RAM byte at `addr` ($D000–$DFFF) in `bank` (1–7), whatever SVBK selects.
    pub fn wram_in_bank(&self, bank: u8, addr: u16) -> u8 {
        self.wram[(bank as usize & 7).max(1) * 0x1000 + (addr as usize & 0x0FFF)]
    }

    pub fn write_wram_in_bank(&mut self, bank: u8, addr: u16, value: u8) {
        self.wram[(bank as usize & 7).max(1) * 0x1000 + (addr as usize & 0x0FFF)] = value;
    }

    /// STOP: performs an armed CGB speed switch. Returns whether it switched.
    pub fn stop(&mut self) -> bool {
        if !(self.cgb && self.speed_switch_armed) {
            return false;
        }
        self.speed_switch_armed = false;
        if !self.double_speed && self.apu.powered() {
            self.apu_div_late = !self.apu_div_late;
        }
        // The switch resets DIV, which can make the frame sequencer's bit fall.
        let fell = self.timer.counter() >> self.frame_sequencer_bit() & 1 != 0;
        self.double_speed = !self.double_speed;
        self.ppu.double_speed = self.double_speed;
        if fell {
            self.step_frame_sequencer();
        }
        self.speed_switch_delay = if self.double_speed {
            SPEED_SWITCH_DELAY_TO_DOUBLE
        } else {
            SPEED_SWITCH_DELAY_TO_NORMAL
        };
        self.timer.speed_switch();
        true
    }

    // Specific I/O registers are matched before the generic $FF00–$FF7F fallback.
    #[allow(clippy::match_overlapping_arm)]
    pub fn read(&self, addr: u16) -> u8 {
        if addr >= 0xC000 {
            // Sachen MMC2 cartridges watch these accesses (see `unlicensed`).
            self.cart.high_access();
        }
        match addr {
            0x0000..=0x08FF
                if let Some(byte) = self
                    .boot_rom
                    .as_ref()
                    .filter(|_| self.boot_rom_mapped)
                    .and_then(|boot| boot.read(addr)) =>
            {
                byte
            }
            0x0000..=0x7FFF => {
                let byte = self.cart.read_rom(addr);
                if self.cheats.has_rom_patches() {
                    self.cheats
                        .patch_rom_read(addr, byte, |at| self.cart.read_rom(at))
                } else {
                    byte
                }
            }
            0x8000..=0x9FFF => self.ppu.read_vram(addr),
            // HuC1/HuC3 infrared: bit 0 set while light is seen.
            0xA000..=0xBFFF if self.cart.ir_selected() => 0xC0 | u8::from(self.ir_light()),
            0xA000..=0xBFFF => self.cart.read_ram(addr),
            0xC000..=0xFDFF => self.wram[self.wram_index(addr)],
            0xFE00..=0xFE9F => self.ppu.read_oam(addr),
            0xFEA0..=0xFEFF if self.cgb_hardware => self.unusable[addr as usize - 0xFEA0],
            0xFEA0..=0xFEFF => 0x00,
            0xFF00 => self.read_joypad(),
            0xFF01..=0xFF02 => self.serial.read(addr, self.cgb),
            0xFF04..=0xFF07 => self.timer.read(addr),
            0xFF0F => self.interrupt_flag | 0xE0,
            0xFF10..=0xFF3F => self.apu.read(addr),
            0xFF46 => self.dma_page,
            0xFF40..=0xFF4B => self.ppu.read_reg(addr),
            0xFF4D if self.cgb => {
                0x7E | u8::from(self.double_speed) << 7 | u8::from(self.speed_switch_armed)
            }
            0xFF4F | 0xFF68..=0xFF6C if self.cgb => self.ppu.read_reg(addr),
            // CGB hardware in DMG compatibility mode still shows VBK and the palette indexes.
            0xFF4F | 0xFF68 | 0xFF6A if self.cgb_hardware => self.ppu.read_reg(addr),
            0xFF55 if self.cgb => {
                u8::from(!(self.hdma.active || self.hdma.on)) << 7 | self.hdma.remaining
            }
            // Bit 1 clear: light seen (only with reading enabled). Bits 2–5 read 1 (bit 4 is
            // 0 on the CGB-E, by SameBoy).
            0xFF56 if self.cgb => {
                let seen = self.rp & 0xC0 == 0xC0 && self.ir_light();
                (self.rp & 0xC1) | 0x3E & !(u8::from(seen) << 1)
            }
            0xFF70 if self.cgb => 0xF8 | self.svbk,
            0xFF72 | 0xFF73 if self.cgb_hardware => self.undocumented[addr as usize - 0xFF72],
            0xFF74 if self.cgb => self.undocumented[2],
            0xFF75 if self.cgb_hardware => 0x8F | self.undocumented[3],
            // PCM12/PCM34: the digital outputs of channels 1 and 2, 3 and 4.
            0xFF76 if self.cgb_hardware => self.apu.pcm(0),
            0xFF77 if self.cgb_hardware => self.apu.pcm(1),
            0xFF00..=0xFF7F => 0xFF, // unmapped on the DMG
            0xFF80..=0xFFFE => self.hram[(addr - 0xFF80) as usize],
            0xFFFF => self.interrupt_enable,
        }
    }

    #[allow(clippy::match_overlapping_arm)]
    pub fn write(&mut self, addr: u16, value: u8) {
        if (0xC000..=0xDFFF).contains(&addr) {
            self.cart.high_access();
        }
        match addr {
            0x0000..=0x7FFF => self.cart.write_rom(addr, value),
            0x8000..=0x9FFF => self.ppu.write_vram(addr, value),
            0xA000..=0xBFFF => self.cart.write_ram(addr, value),
            0xC000..=0xFDFF => {
                let i = self.wram_index(addr);
                self.wram[i] = value;
            }
            0xFE00..=0xFE9F => self.ppu.write_oam(addr, value),
            0xFEA0..=0xFEFF if self.cgb_hardware => self.unusable[addr as usize - 0xFEA0] = value,
            0xFEA0..=0xFEFF => {}
            0xFF00 => {
                let old = self.joypad.select();
                self.joypad.write(value);
                if let Some(sgb) = self.sgb.as_mut() {
                    sgb.write_joypad(old, value & 0x30);
                }
            }
            0xFF01..=0xFF02 => self.serial.write(addr, value, self.cgb),
            0xFF04 => {
                // Resetting the counter can make the serial clock's and the frame
                // sequencer's bits fall.
                let counter = self.timer.counter();
                self.timer.write(addr, value);
                self.serial
                    .clock(u32::from(counter >> self.serial.clock_bit() & 1 != 0));
                if counter >> self.frame_sequencer_bit() & 1 != 0 {
                    self.step_frame_sequencer();
                }
            }
            0xFF05..=0xFF07 => self.timer.write(addr, value),
            0xFF0F => self.interrupt_flag = value & 0x1F,
            0xFF10..=0xFF3F => {
                let was_powered = self.apu.powered();
                self.apu.write(addr, value);
                if !self.apu.powered() {
                    self.apu_div_late = false;
                    self.apu_step_due = false;
                }
                // Powering on keeps the frame sequencer's phase within a step pair from
                // DIV: if its bit is set (4 T-cycles ahead), the first step is an odd one.
                if !was_powered
                    && self.apu.powered()
                    && self.timer.counter().wrapping_add(4) >> self.frame_sequencer_bit() & 1 != 0
                {
                    self.apu.power_on_late();
                }
            }
            0xFF46 => self.oam_dma(value),
            0xFF50 => self.unmap_boot_rom(value),
            0xFF4C if self.cgb && self.boot_rom_mapped => self.key0_dmg = value & 0x04 != 0,
            0xFF40 => {
                // Switching the LCD off outside mode 0 starts an HBlank transfer's block.
                let off = self.ppu.lcd_enabled() && value & 0x80 == 0;
                if off && self.hdma.active && self.stat_mode() != 0 {
                    self.hdma.on = true;
                }
                self.ppu.write_reg(addr, value);
            }
            0xFF41..=0xFF4B => self.ppu.write_reg(addr, value),
            0xFF4D if self.cgb => self.speed_switch_armed = value & 1 != 0,
            0xFF56 if self.cgb_hardware => self.rp = value,
            0xFF4F | 0xFF68..=0xFF6C if self.cgb => self.ppu.write_reg(addr, value),
            0xFF51 if self.cgb => {
                self.hdma.source = (self.hdma.source & 0xFF) | (value as u16) << 8
            }
            0xFF52 if self.cgb => {
                self.hdma.source = (self.hdma.source & 0xFF00) | (value & 0xF0) as u16
            }
            0xFF53 if self.cgb => self.hdma.dest = (self.hdma.dest & 0xF0) | (value as u16) << 8,
            0xFF54 if self.cgb => {
                self.hdma.dest = (self.hdma.dest & 0xFF00) | (value & 0xF0) as u16
            }
            0xFF55 if self.cgb => self.start_hdma(value),
            0xFF70 if self.cgb => self.svbk = value & 7,
            0xFF72 | 0xFF73 if self.cgb_hardware => {
                self.undocumented[addr as usize - 0xFF72] = value
            }
            0xFF74 if self.cgb => self.undocumented[2] = value,
            0xFF75 if self.cgb_hardware => self.undocumented[3] = value & 0x70,
            0xFF00..=0xFF7F => {}
            0xFF80..=0xFFFE => self.hram[(addr - 0xFF80) as usize] = value,
            0xFFFF => self.interrupt_enable = value,
        }
    }

    /// P1: on a Super Game Boy in multiplayer mode, the joypad ID with neither button group
    /// selected, and no buttons for players 2–4 (only player 1 has a joypad).
    fn read_joypad(&self) -> u8 {
        let value = self.joypad.read();
        let Some(sgb) = &self.sgb else {
            return value;
        };
        if self.joypad.select() == 0x30
            && let Some(id) = sgb.joypad_id()
        {
            return (value & 0xF0) | id;
        }
        if let Some(nibble) = sgb.lle_joypad(self.joypad.select()) {
            return (value & 0xF0) | nibble;
        }
        if sgb.player_one() {
            value
        } else {
            value | 0x0F
        }
    }

    /// HDMA5 written: a general-purpose transfer runs at the CPU's next opcode fetch, an
    /// HBlank one block per HBlank (right away if one is under way). Writing bit 7 = 0
    /// during an HBlank transfer stops it. Timing as in SameBoy (`memory.c`, MIT).
    fn start_hdma(&mut self, value: u8) {
        self.hdma.remaining = value & 0x7F;
        if value & 0x80 == 0 && self.hdma.active {
            // Stopping also loads the written length, which FF55 then reads back
            // (SameSuite, dma/hdma_lcd_off and dma/hdma_mode0).
            self.hdma.active = false;
            return;
        }
        self.hdma.on = value & 0x80 == 0;
        self.hdma.active = value & 0x80 != 0;
        if self.hdma.active && self.stat_mode() == 0 && !self.ppu.line_starting() {
            self.hdma.on = true;
        }
    }

    /// The mode STAT shows (0 with the LCD off).
    /// An infrared LED (the CGB's or a HuC cartridge's) is on.
    pub fn ir_led(&self) -> bool {
        (self.cgb_hardware && self.rp & 1 != 0) || self.cart.ir_led()
    }

    /// The infrared sensors see light: from outside, or the Game Boy's own LED (SameBoy).
    fn ir_light(&self) -> bool {
        self.ir_input || self.ir_led()
    }

    fn stat_mode(&self) -> u8 {
        self.ppu.read_reg(0xFF41) & 3
    }

    /// Whether the transfer about to run is a general-purpose one.
    pub fn hdma_general(&self) -> bool {
        !self.hdma.active
    }

    /// Whether a VRAM DMA transfer is to run now (`Cpu::run_hdma`).
    pub fn hdma_on(&self) -> bool {
        self.hdma.on
    }

    /// Copies one byte of a VRAM DMA transfer. Returns whether the transfer goes on (an
    /// HBlank transfer stops after each block).
    pub fn hdma_byte(&mut self) -> bool {
        let byte = match self.hdma.source {
            0x8000..=0x9FFF | 0xE000..=0xFFFF => 0xFF, // not readable by the DMA
            src => self.read(src),
        };
        self.ppu
            .write_vram(0x8000 | (self.hdma.dest & 0x1FFF), byte);
        self.hdma.source = self.hdma.source.wrapping_add(1);
        self.hdma.dest = self.hdma.dest.wrapping_add(1);
        if self.hdma.dest & 0xF == 0 {
            if self.hdma.remaining == 0 || self.hdma.dest == 0 {
                self.hdma.on = false;
                self.hdma.active = false;
                self.hdma.remaining = 0x7F;
            } else {
                self.hdma.remaining -= 1;
                if self.hdma.active {
                    self.hdma.on = false;
                }
            }
        }
        self.hdma.on
    }

    /// See [`Ppu::take_early_irq`].
    pub fn take_early_irq(&mut self) -> u8 {
        self.ppu.take_early_irq()
    }

    /// The CPU halted (HALT, or the pause after a speed switch).
    pub fn cpu_halt(&mut self) {
        self.cpu_halted = true;
        self.allow_hdma_on_wake = self.stat_mode() != 0;
    }

    /// The CPU woke: an HBlank transfer starts its block if HBlank is under way and the
    /// CPU halted outside one (SameBoy).
    pub fn cpu_woke(&mut self) {
        if !std::mem::take(&mut self.cpu_halted) {
            return;
        }
        if self.hdma.active && self.stat_mode() == 0 && self.allow_hdma_on_wake {
            self.hdma.on = true;
        }
    }

    /// A falling edge of the frame sequencer's DIV bit: steps it now, or in the next
    /// M-cycle while `apu_div_late` holds.
    fn step_frame_sequencer(&mut self) {
        if self.apu_div_late && self.double_speed {
            self.apu_step_due = true;
        } else {
            self.apu.clock_frame_sequencer();
        }
    }

    /// The DIV counter bit whose falling edges step the APU's frame sequencer.
    fn frame_sequencer_bit(&self) -> u32 {
        if self.double_speed { 13 } else { 12 }
    }

    /// The CPU acknowledged the serial interrupt: on the CGB this also covers a transfer
    /// finishing in the dispatch's last 2 T-cycles (Gambatte's hwtests,
    /// serial/start_wait_trigger_int8_*).
    pub fn ack_serial_early(&mut self) {
        if self.cgb_hardware {
            let counter = u32::from(self.timer.counter());
            let shift = self.serial.clock_bit() + 1;
            self.serial
                .ack_early(((counter + 2) >> shift) - (counter >> shift));
        }
    }

    /// Starts an OAM DMA from `page`×$100 (see [`Dma`]). A transfer already running keeps
    /// going during the new one's setup cycle.
    fn oam_dma(&mut self, page: u8) {
        self.dma_page = page;
        self.dma.pending = Some((page, 8));
        // The register is the transfer's source page: a transfer already running reads
        // its last bytes from the new page (Gambatte's oamdma_src8000_srcchange0000_busyinc).
        if let Some((src, t)) = self.dma.active {
            self.dma.active = Some(((page as u16) << 8 | (src & 0xFF), t));
        }
    }

    /// What OAM DMA reads at `addr`. On the DMG, sources from $E000 up read work RAM.
    fn dma_source(&self, addr: u16) -> u8 {
        match addr {
            0xE000..=0xFFFF => self.wram[self.wram_index(0xC000 | (addr & 0x1FFF))],
            _ => self.read(addr),
        }
    }

    /// Advances OAM DMA by one T-cycle.
    fn tick_dma(&mut self) {
        if let Some((page, delay)) = self.dma.pending {
            if delay > 1 {
                self.dma.pending = Some((page, delay - 1));
            } else {
                self.dma.pending = None;
                self.dma.active = Some(((page as u16) << 8, 0));
                return;
            }
        }
        if let Some((src, t)) = self.dma.active {
            if t < 3 {
                self.dma.active = Some((src, t + 1));
                return;
            }
            let mut byte = self.dma_byte(src);
            if let Some(value) = self.dma.write_conflict.take() {
                // DMG: work RAM's outputs fight the CPU's write (AND); other sources lose
                // to it.
                byte = if src >= 0xC000 && !self.cgb_hardware {
                    byte & value
                } else {
                    value
                };
            }
            self.ppu.write_oam(0xFE00 | (src & 0xFF), byte);
            self.dma.active = ((src & 0xFF) < 0x9F).then_some((src + 1, 0));
        }
    }

    /// The memory bus `addr` (below $FE00) is on: video RAM, the external bus (cartridge;
    /// on the DMG also work RAM), the CGB's separate work RAM bus, or (on the CGB, as an
    /// OAM DMA source from $E000 up) none.
    fn memory_bus(&self, addr: u16) -> MemoryBus {
        match addr {
            0x8000..=0x9FFF => MemoryBus::Video,
            0xE000..=0xFFFF if self.cgb_hardware => MemoryBus::Invalid,
            0xC000..=0xDFFF if self.cgb_hardware => MemoryBus::WorkRam,
            _ => MemoryBus::External,
        }
    }

    /// Whether OAM DMA from `src` blocks the CPU's direct access to `addr` (below $FE00).
    /// On the CGB, transfers from the external bus or from $E000 up also take over work
    /// RAM accesses (see [`Bus::dma_wram_index`]).
    fn dma_blocks(&self, src: u16, addr: u16) -> bool {
        // As a CPU address, $E000–$FDFF is work RAM's echo.
        let target = match addr {
            0xE000..=0xFDFF => self.memory_bus(addr - 0x2000),
            _ => self.memory_bus(addr),
        };
        match self.memory_bus(src) {
            MemoryBus::External | MemoryBus::Invalid => target != MemoryBus::Video,
            source => source == target,
        }
    }

    /// CGB: where a CPU access to work RAM at `addr` lands while OAM DMA from a source
    /// other than work RAM runs: the address goes out with the DMA page's bank bit (bit 4
    /// selects bank 0 or the switchable bank).
    fn dma_wram_index(&self, addr: u16) -> usize {
        let bank_bit = (self.dma_page as u16) << 8 & 0x1000;
        self.wram_index(0xC000 | bank_bit | (addr & 0x0FFF))
    }

    /// The byte OAM DMA is moving now (from `src`).
    fn dma_byte(&self, src: u16) -> u8 {
        if self.memory_bus(src) == MemoryBus::Invalid {
            0xFF
        } else {
            self.dma_source(src)
        }
    }

    /// Whether OAM DMA is running from `bus`.
    fn dma_from(&self, bus: MemoryBus) -> bool {
        self.dma
            .active
            .is_some_and(|(src, _)| self.memory_bus(src) == bus)
    }

    /// If OAM DMA blocks the CPU from `addr`: `Some(value)` the CPU sees instead.
    fn dma_conflict(&self, addr: u16) -> Option<u8> {
        let (src, _) = self.dma.active?;
        match addr {
            0xFE00..=0xFEFF => Some(0xFF),
            0xFF00..=0xFFFF => None,
            _ if !self.dma_blocks(src, addr) => None,
            0xC000..=0xFDFF if self.cgb_hardware && self.memory_bus(src) != MemoryBus::WorkRam => {
                Some(self.wram[self.dma_wram_index(addr)])
            }
            // The CPU sees the byte being transferred.
            _ => Some(self.dma_byte(src)),
        }
    }

    /// Whether the PPU locks the CPU out of `addr` for a read or a write (VRAM while
    /// drawing, OAM during OAM scan and drawing; see [`Ppu`] for the exact windows).
    fn ppu_locked(&self, addr: u16, write: bool) -> bool {
        match addr {
            0x8000..=0x9FFF if write => !self.ppu.cpu_vram_writable(),
            0x8000..=0x9FFF => !self.ppu.cpu_vram_readable(),
            0xFE00..=0xFEFF if write => !self.ppu.cpu_oam_writable(),
            0xFE00..=0xFEFF => !self.ppu.cpu_oam_readable(),
            _ => false,
        }
    }

    /// A read by the CPU (subject to OAM DMA bus conflicts and PPU locking).
    pub fn cpu_read(&mut self, addr: u16) -> u8 {
        if let Some(value) = self.dma_conflict(addr) {
            if self.cgb_hardware && addr < 0xFE00 && self.dma_from(MemoryBus::Video) {
                // CGB: the collision on the video RAM bus clears the byte in transfer.
                self.dma.write_conflict = Some(0);
            }
            value
        } else if self.ppu_locked(addr, false) {
            0xFF
        } else {
            self.read(addr)
        }
    }

    /// A write by the CPU (dropped when OAM DMA or the PPU blocks the address).
    pub fn cpu_write(&mut self, addr: u16, value: u8) {
        if self.dma_conflict(addr).is_some() {
            if !self.cgb_hardware && addr < 0xFE00 {
                let previous = self.dma.write_conflict.unwrap_or(0xFF);
                self.dma.write_conflict = Some(previous & value);
            } else if self.dma_from(MemoryBus::Video) && addr < 0xFE00 {
                self.dma.write_conflict = Some(0);
            } else if addr < 0xC000 {
                // CGB: the CPU's write replaces the byte in transfer.
                self.dma.write_conflict = Some(value);
            } else if addr < 0xFE00 && !self.dma_from(MemoryBus::WorkRam) {
                let index = self.dma_wram_index(addr);
                self.wram[index] = value;
            }
        } else if !self.ppu_locked(addr, true) {
            self.write(addr, value);
        }
    }

    /// After loading a save state into `self`: takes over what states do not contain
    /// from the bus being replaced (the ROM, audio output configuration, cheats and
    /// breakpoints).
    pub(crate) fn adopt_runtime_from(&mut self, old: &mut Bus) {
        self.cart.adopt_rom_from(&mut old.cart);
        self.boot_rom = old.boot_rom.take();
        self.apu.adopt_output_from(&old.apu);
        self.cheats = std::mem::take(&mut old.cheats);
        self.breaks = std::mem::take(&mut old.breaks);
        if let (Some(new), Some(old)) = (self.sgb.as_mut(), old.sgb.as_mut()) {
            new.set_sound(old.take_sound());
            if let Some(border) = old.take_default_border() {
                new.set_default_border(border);
            }
            match (new.lle.as_mut(), old.lle.as_mut()) {
                (Some(new_lle), Some(old_lle)) => new_lle.adopt_runtime_from(old_lle),
                // A fresh Game Boy for the SNES program (it restarted the Game Boy).
                (None, Some(_)) => new.lle = old.lle.take(),
                // A state of the SGB as hardware, loaded without it: no ROM to run.
                (Some(new_lle), None) if !new_lle.has_rom() => new.lle = None,
                _ => {}
            }
        }
    }

    pub fn read_u16(&self, addr: u16) -> u16 {
        u16::from_le_bytes([self.read(addr), self.read(addr.wrapping_add(1))])
    }

    /// Advances all non-CPU hardware by `cycles` T-cycles and collects interrupts.
    pub fn tick(&mut self, cycles: u32) {
        // In double speed the PPU, APU and cartridge clock keep running at normal speed.
        // Right after a speed switch they briefly keep the old rate.
        let old_rate = cycles.min(self.speed_switch_delay);
        self.speed_switch_delay -= old_rate;
        let (halved, full) = if self.double_speed {
            (cycles - old_rate, old_rate)
        } else {
            (old_rate, cycles - old_rate)
        };
        let video_cycles = if halved > 0 {
            let total = halved + self.half_cycle;
            self.half_cycle = total & 1;
            full + total / 2
        } else {
            full
        };
        self.cart.tick(video_cycles);
        if self.dma.pending.is_some() || self.dma.active.is_some() {
            for _ in 0..cycles {
                self.tick_dma();
            }
        }
        // The OAM scan sees 0xFF once the transfer is two bytes in.
        self.ppu.oam_blocked = self.dma.active.is_some_and(|(src, _)| src & 0xFF >= 2);
        let counter = self.timer.counter() as u32;
        self.apu.tick(video_cycles);
        if let Some(sgb) = self.sgb.as_mut() {
            sgb.tick_sound(video_cycles);
            if let Some(lle) = sgb.lle.as_mut() {
                let (ly, _) = self.ppu.line_and_dot();
                let screen: &[u8] = self.ppu.framebuffer();
                let line = self.ppu.lcd_enabled().then_some((ly, screen));
                lle.tick(video_cycles, line);
            }
        }
        // Falling edges of counter bit 12 (bit 13 in double speed) step the APU's frame
        // sequencer at 512 Hz.
        if std::mem::take(&mut self.apu_step_due) {
            self.apu.clock_frame_sequencer();
        }
        let shift = self.frame_sequencer_bit() + 1;
        for _ in 0..((counter + cycles) >> shift) - (counter >> shift) {
            self.step_frame_sequencer();
        }
        self.interrupt_flag |= self.timer.tick(cycles);
        // Falling edges of counter bit 7 (bit 2 with the CGB's fast clock) clock the
        // serial port.
        let shift = self.serial.clock_bit() + 1;
        self.serial
            .clock(((counter + cycles) >> shift) - (counter >> shift));
        self.interrupt_flag |= self.ppu.tick(video_cycles);
        if self.ppu.take_frame_done()
            && let Some(sgb) = self.sgb.as_mut()
        {
            sgb.end_frame(self.ppu.framebuffer());
        }
        // An HBlank transfer's block is requested as STAT shows mode 0 (a dot later in
        // double speed), unless the CPU is halted (SameBoy's model, `display.c`; the delay
        // measured with Gambatte's hwtests, dma/hdma_start*).
        if self.ppu.take_hblank_started() && self.hdma.active {
            let (line, _) = self.ppu.line_and_dot();
            let delay = u32::from(self.double_speed);
            self.hdma_request_at = Some((line, self.ppu.hblank_start_dot() + 1 + delay));
        }
        if let Some((line, dot)) = self.hdma_request_at {
            let now = self.ppu.line_and_dot();
            if now.0 != line || now.1 >= dot {
                self.hdma_request_at = None;
                if self.hdma.active && !self.cpu_halted {
                    self.hdma.on = true;
                }
            }
        }
        self.interrupt_flag |= self.joypad.take_interrupt();
        self.interrupt_flag |= self.serial.take_interrupt();
    }
}
