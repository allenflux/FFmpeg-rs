// SPDX-License-Identifier: LGPL-2.1-or-later
// 依据 FFmpeg libavcodec/ccaption_dec.c 的 CEA-608 屏幕模型移植。
// Copyright (c) 2015 Anshul Maheshwari
use super::NOPTS;

pub(super) const WIDTH: usize = 32;
pub(super) const HEIGHT: usize = 15;
pub(super) const GAP: u8 = 1;
pub(super) const BLACK: u8 = 8;
pub(super) const UNDERLINE: u8 = 2;
pub(super) const ITALIC: u8 = 1;

#[derive(Clone, Copy)]
pub(super) struct Style {
    pub fg: u8,
    pub bg: u8,
    pub font: u8,
    pub alpha: u8,
    pub flash: bool,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            fg: 0,
            bg: BLACK,
            font: 0,
            alpha: 0,
            flash: false,
        }
    }
}

impl Style {
    pub fn pac(index: u8) -> Self {
        Self {
            fg: if index < 14 { index / 2 } else { 0 },
            font: ((index & 1) * UNDERLINE) | u8::from(index == 14 || index == 15),
            ..Self::default()
        }
    }
    pub fn reset_background(&mut self) {
        self.alpha = 0;
        self.bg = BLACK;
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Cell {
    pub code: u8,
    pub set: u8,
    pub style: Style,
    // 属性码占据一个字符位置，或本格为行首定位码之后的首个字形。
    pub boundary: bool,
    pub flash_start: i64,
}

impl Cell {
    pub fn visible(&self) -> bool {
        self.code > GAP
    }

    pub fn glyph(&self) -> char {
        let (base, set) = match self.set {
            0x11 => (0x30, "®°½¿™¢£♪à èâêîôû"),
            0x12 => (0x20, "ÁÉÓÚÜü‘¡*'—©℠•“”ÀÂÇÈÊËëÎÏïÔÙùÛ«»"),
            0x13 => (0x20, "ÃãÍÌìÒòÕõ{}\\^_|~ÄäÖöß¥¤│ÅåØø┌┐└┘"),
            _ => {
                return match self.code {
                    0x27 => '’',
                    0x2a => 'á',
                    0x5c => 'é',
                    0x5e => 'í',
                    0x5f => 'ó',
                    0x60 => 'ú',
                    0x7b => 'ç',
                    0x7c => '÷',
                    0x7d => 'Ñ',
                    0x7e => 'ñ',
                    0x7f => '█',
                    ch => ch as char,
                };
            }
        };
        set.chars()
            .nth(self.code.wrapping_sub(base) as usize)
            .unwrap_or(self.code as char)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Row {
    pub used: bool,
    pub cells: [Cell; WIDTH],
}

impl Row {
    pub fn visible(&self) -> bool {
        self.used && self.cells.iter().any(Cell::visible)
    }
    pub fn clear_tail(&mut self, mut from: usize) {
        while from > 0 && self.cells[from - 1].code == GAP {
            from -= 1;
        }
        self.cells[from..].fill(Cell::default());
        if from == 0 {
            self.used = false;
        }
    }
    // 同一行的闪烁区段共用相位，紧邻的字形还需继承闪烁起点。
    fn flash_time(&self, col: usize, now: i64) -> i64 {
        let flashing =
            |cell: &Cell| cell.visible() && cell.style.flash && cell.flash_start != NOPTS;
        if col > 0 && flashing(&self.cells[col - 1]) {
            return self.cells[col - 1].flash_start;
        }
        if now != NOPTS {
            for (i, cell) in self.cells.iter().enumerate() {
                if i != col && flashing(cell) && cell.flash_start <= now {
                    return now - now.saturating_sub(cell.flash_start) % 1000;
                }
            }
        }
        now
    }

    fn write(&mut self, col: usize, mut cell: Cell, now: i64) {
        if cell.visible() && cell.style.flash {
            cell.flash_start = self.flash_time(col, now);
        }
        // 覆盖一个属性起点时，后续单元的样式需同步至下一段的边界。
        if cell.visible() && self.cells[col].code != 0 && self.cells[col].boundary {
            for next in &mut self.cells[col + 1..] {
                if next.code == 0 || next.boundary {
                    break;
                }
                next.style = cell.style;
                next.flash_start = if next.visible() {
                    cell.flash_start
                } else {
                    NOPTS
                };
            }
        }
        self.cells[col] = cell;
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Screen(pub [Row; HEIGHT]);

impl Screen {
    pub fn clear(&mut self) {
        for row in &mut self.0 {
            row.used = false;
        }
    }
    pub fn visible(&self) -> bool {
        self.0.iter().any(Row::visible)
    }
    pub fn restart_flash(&mut self, now: i64) {
        for cell in self.0.iter_mut().flat_map(|row| &mut row.cells) {
            if cell.visible() && cell.style.flash {
                cell.flash_start = now;
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Position {
    pub row: usize,
    pub col: usize,
    pub style: Style,
}

#[derive(Default)]
pub(super) struct Cursor {
    pub pos: Position,
    pub pac: Option<Position>,
    pub inherit: bool,
    pub keep: bool,
    pub margin: bool,
    pub previous_margin: bool,
}

impl Cursor {
    pub fn reset_style(&mut self) {
        self.pos.style = Style::default();
        self.pac = None;
    }

    pub fn write(&mut self, row: &mut Row, code: u8, set: u8, attribute: bool, now: i64) {
        let col = self.pos.col;
        if !row.used {
            row.cells.fill(Cell::default());
            row.used = true;
        }
        for cell in &mut row.cells[..col] {
            if cell.code == 0 {
                cell.code = GAP;
            }
        }
        let mut boundary = attribute;
        if !attribute && !self.keep {
            if col > 0 && row.cells[col - 1].visible() {
                self.pos.style = row.cells[col - 1].style;
            } else if self
                .pac
                .is_some_and(|pac| pac.row == self.pos.row && col < pac.col)
            {
                self.pos.style = Style::default();
            } else {
                boundary = self.inherit;
            }
        }
        self.inherit = false;
        self.keep = false;
        row.write(
            col,
            Cell {
                code,
                set,
                style: self.pos.style,
                boundary,
                flash_start: NOPTS,
            },
            now,
        );
        self.pos.col = (col + 1).min(WIDTH - 1);
        self.margin = col == WIDTH - 1;
    }
}
