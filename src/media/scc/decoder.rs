// SPDX-License-Identifier: LGPL-2.1-or-later
// 依据 FFmpeg libavcodec/ccaption_dec.c 的 CEA-608 状态机移植。
// Copyright (c) 2015 Anshul Maheshwari
use super::{NOPTS, Options, screen::*};

pub(super) struct Event {
    pub start: i64,
    pub duration: i64,
    pub screen: Screen,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    RollUp,
    PopOn,
    PaintOn,
    Text,
}

pub(super) struct Decoder<'a> {
    options: &'a Options,
    screens: [Screen; 2],
    active: usize,
    cursor: Cursor,
    mode: Mode,
    before_text: Mode,
    depth: usize,
    saved_roll: Option<Position>,
    previous: (u8, u8),
    channel: u8,
    bad: u8,
    good: u8,
    disabled: bool,
    now: i64,
    start: i64,
    prior: i64,
    last_duration: i64,
    last_real_time: i64,
    touched: bool,
    show_now: bool,
    empty: bool,
    event: Option<Event>,
}

impl<'a> Decoder<'a> {
    pub fn new(options: &'a Options) -> Self {
        Self {
            options,
            screens: [Screen::default(); 2],
            active: 0,
            cursor: Cursor {
                pos: Position {
                    row: 10,
                    ..Position::default()
                },
                ..Cursor::default()
            },
            mode: Mode::RollUp,
            before_text: Mode::RollUp,
            depth: 2,
            saved_roll: None,
            previous: (0, 0),
            channel: 1,
            bad: 0,
            good: 0,
            disabled: false,
            now: NOPTS,
            start: NOPTS,
            prior: NOPTS,
            last_duration: 0,
            last_real_time: 0,
            touched: false,
            show_now: false,
            empty: true,
            event: None,
        }
    }

    fn writing(&self) -> usize {
        self.active ^ usize::from(self.mode == Mode::PopOn)
    }

    // 缓冲模式在屏幕变化前结束上一条。一个数据包中的中间状态没有时长，
    // 因此最多保存一次旧屏幕快照，避免连续控制码反复序列化同一画面。
    fn changing(&mut self) {
        if self.options.real_time {
            self.touched = true;
        } else if !self.disabled && self.now != NOPTS {
            self.prior = self.start;
            self.start = self.now;
            if self.start > self.prior && self.prior != NOPTS && self.screens[self.active].visible()
            {
                let duration = self.start.saturating_sub(self.prior);
                if duration >= 500 {
                    self.last_duration = duration;
                }
                self.event = Some(Event {
                    start: self.prior,
                    duration: duration.min(i64::from(u32::MAX)),
                    screen: self.screens[self.active],
                });
            }
        }
    }

    fn switch_display(&mut self) {
        if self.options.real_time {
            self.show_now = true;
        } else {
            self.changing();
        }
        self.cursor.pos.style.reset_background();
    }

    fn realtime(&mut self, drain: bool) {
        if self.now == NOPTS
            || !(self.show_now
                || (!self.disabled
                    && self.touched
                    && (drain
                        || self.now >= self.last_real_time.saturating_add(self.options.latency))))
        {
            return;
        }
        self.show_now = false;
        self.touched = false;
        let empty = self.disabled || !self.screens[self.active].visible();
        if !empty || !self.empty {
            self.empty = empty;
            self.last_real_time = self.now;
            self.event = Some(Event {
                start: self.now,
                duration: i64::from(u32::MAX),
                screen: if empty {
                    Screen::default()
                } else {
                    self.screens[self.active]
                },
            });
        }
    }

    pub fn packet(&mut self, time: i64, pairs: &[[u8; 2]]) -> Option<Event> {
        if time != NOPTS {
            if self.now == NOPTS {
                self.start = time;
                self.screens[self.active].restart_flash(time);
            }
            self.now = time;
        }
        // SCC 仅封装 0xfc（第一场）的 608 数据对。
        if self.options.field != 1 {
            for &[hi, lo] in pairs {
                self.pair(hi, lo);
            }
        }
        if self.options.real_time {
            self.realtime(false);
        }
        self.event.take()
    }

    pub fn finish(mut self) -> Option<Event> {
        if self.options.real_time {
            self.realtime(true);
            return self.event;
        }
        let screen = self.screens[self.active];
        if self.disabled || !screen.visible() || self.start == NOPTS {
            return None;
        }
        // 文件末尾没有结束码时优先复用正常时长，最后才按可见字符估算。
        let duration = if self.last_duration > 0 {
            self.last_duration
        } else if self.prior != NOPTS && self.start > self.prior {
            self.start.saturating_sub(self.prior)
        } else {
            screen
                .0
                .iter()
                .filter(|r| r.used)
                .flat_map(|r| &r.cells)
                .filter(|c| c.visible())
                .count() as i64
                * 20
        };
        Some(Event {
            start: self.start,
            duration: duration.min(i64::from(u32::MAX)),
            screen,
        })
    }

    fn pair(&mut self, hi: u8, lo: u8) {
        let bad_hi = hi.count_ones() & 1 == 0;
        let bad_lo = lo.count_ones() & 1 == 0;
        let invalid = bad_lo || (hi | lo) & 0x7f == 0;
        if invalid {
            self.previous = (0, 0);
        }
        // 连续 45 对奇校验错误时清屏，连续收到 15 对正确数据才重新显示。
        if bad_hi || bad_lo {
            self.good = 0;
            if self.bad >= 45 {
                return;
            }
            self.bad += 1;
            if self.bad == 45 {
                if !self.disabled {
                    self.switch_display();
                }
                self.screens[0].clear();
                self.screens[1].clear();
                self.cursor.pos.style.reset_background();
                self.disabled = true;
                return;
            }
        } else {
            self.bad = 0;
            if self.disabled {
                self.good += 1;
                if self.good >= 15 {
                    self.disabled = false;
                    self.screens[self.active].restart_flash(self.now);
                    if self.options.real_time {
                        self.show_now = true;
                    } else {
                        self.start = self.now;
                    }
                }
            }
        }
        if invalid {
            return;
        }
        let lo = lo & 0x7f;
        if bad_hi && (0x10..=0x1f).contains(&self.previous.0) && self.previous.1 == lo {
            self.previous = (0, 0);
            return;
        }
        let mut hi = if bad_hi { 0x7f } else { hi & 0x7f };
        let control = (0x10..=0x1f).contains(&hi);
        if self.previous == (hi, lo) {
            if control {
                self.previous = (0, 0);
            }
            return;
        }
        self.previous = (hi, lo);
        if control {
            self.channel = 1 + ((hi & 8) >> 3);
            hi &= !8;
        }
        if self.channel != self.options.channel {
            return;
        }
        if self.mode == Mode::Text
            && !matches!(
                (hi, lo),
                (0x14 | 0x15, 0x20 | 0x25..=0x27 | 0x29 | 0x2c | 0x2e | 0x2f)
            )
        {
            return;
        }
        self.cursor.previous_margin = std::mem::take(&mut self.cursor.margin);
        match (hi, lo) {
            (0x10, 0x40..=0x5f) | (0x11..=0x17, 0x40..=0x7f) => self.pac(hi, lo),
            (0x10 | 0x11, 0x20..=0x2f) | (0x17, 0x2d..=0x2f) => self.attribute(hi, lo),
            (0x14 | 0x15, _) => self.command(lo),
            (0x11..=0x13, _) => self.text(hi, lo),
            (0x20.., _) => {
                self.text(hi, lo);
                self.previous = (0, 0);
            }
            (0x17, 0x21..=0x23) => {
                self.cursor.pos.col = (self.cursor.pos.col + usize::from(lo - 0x20)).min(WIDTH - 1)
            }
            _ => {}
        }
    }

    fn command(&mut self, code: u8) {
        self.cursor.inherit = false;
        self.cursor.keep = false;
        match code {
            0x20 | 0x29 | 0x2a | 0x2b => {
                if self.mode == Mode::RollUp {
                    self.saved_roll = Some(self.cursor.pos);
                }
                self.mode = match code {
                    0x20 => Mode::PopOn,
                    0x29 => Mode::PaintOn,
                    _ => {
                        if self.mode != Mode::Text {
                            self.before_text = self.mode;
                        }
                        Mode::Text
                    }
                };
            }
            0x21 if self.cursor.pos.col > 0 => self.erase(true),
            0x24 => self.erase(false),
            0x25..=0x27 => self.roll_command(usize::from(code - 0x23)),
            0x28 => {
                if self.mode != Mode::PopOn {
                    self.changing();
                }
                self.cursor.pos.style.flash = true;
                self.attribute_cell(false);
            }
            0x2c => {
                self.switch_display();
                self.screens[self.active].clear();
            }
            0x2d if self.mode == Mode::RollUp => {
                self.changing();
                let bottom = self.cursor.pos.row;
                let top = (bottom + 1).saturating_sub(self.depth);
                let rows = &mut self.screens[self.active].0;
                rows[top..=bottom].rotate_left(1);
                for (i, row) in rows.iter_mut().enumerate() {
                    if !(top..bottom).contains(&i) {
                        row.used = false;
                    }
                }
                self.cursor.reset_style();
                self.cursor.pos.col = 0;
            }
            0x2e => self.screens[1 - self.active].clear(),
            0x2f => {
                self.mode = Mode::PopOn;
                self.switch_display();
                self.active = 1 - self.active;
                self.saved_roll = None;
                self.cursor.pos.col = 0;
                self.screens[self.active].restart_flash(self.now);
            }
            _ => {}
        }
    }

    fn erase(&mut self, backspace: bool) {
        if backspace {
            self.cursor.pos.col -= 1;
        }
        let index = self.writing();
        let Position { row, col, .. } = self.cursor.pos;
        let line = &self.screens[index].0[row];
        let end = if backspace { col + 1 } else { WIDTH };
        if self.mode != Mode::PopOn && line.used && line.cells[col..end].iter().any(Cell::visible) {
            self.changing();
        }
        let line = &mut self.screens[index].0[row];
        if backspace {
            if line.cells[col].code == 0 {
                return;
            }
            if col + 1 < WIDTH && line.cells[col + 1].code != 0 {
                line.cells[col] = Cell {
                    code: GAP,
                    ..Cell::default()
                };
                return;
            }
        } else if line.used && col > 0 && line.cells[col - 1].visible() {
            if line.cells[col].visible() {
                self.cursor.pos.style = line.cells[col].style;
                self.cursor.keep = true;
            }
        } else {
            self.cursor.pos.style = self.cursor.pac.unwrap_or_default().style;
        }
        line.clear_tail(col);
    }

    fn roll_command(&mut self, depth: usize) {
        let shown = self.screens[self.active].visible();
        if self.mode == Mode::Text && self.before_text == Mode::RollUp {
            self.mode = Mode::RollUp;
        }
        if self.mode != Mode::RollUp
            && shown
            && let Some(saved) = self.saved_roll
        {
            self.mode = Mode::RollUp;
            self.cursor.pos = saved;
        }
        self.screens[1 - self.active].clear();
        if self.mode != Mode::RollUp {
            if self.screens[self.active].0.iter().any(|r| r.used)
                || (self.options.real_time && !self.empty)
            {
                self.changing();
                self.show_now = self.options.real_time;
            }
            self.screens[self.active].clear();
        }
        if !shown || self.mode != Mode::RollUp {
            self.cursor.pos = Position {
                row: HEIGHT - 1,
                ..Position::default()
            };
            self.cursor.reset_style();
        } else if depth < self.depth {
            self.changing();
            let keep = (self.cursor.pos.row + 1).saturating_sub(depth);
            for r in &mut self.screens[self.active].0[..keep] {
                r.used = false;
            }
        } else if depth > self.cursor.pos.row + 1 {
            self.move_base(depth - 1);
        }
        self.depth = depth;
        self.cursor.pos.row = self.cursor.pos.row.max(depth - 1);
        self.mode = Mode::RollUp;
    }

    fn move_base(&mut self, base: usize) {
        let old = self.cursor.pos.row;
        if old == base {
            return;
        }
        if self.screens[self.active].0.iter().any(|r| r.used) {
            self.changing();
            let screen = &mut self.screens[self.active];
            let rows = screen.0;
            screen.clear();
            for offset in 0..self.depth {
                if offset <= base && offset <= old && rows[old - offset].used {
                    screen.0[base - offset] = rows[old - offset];
                }
            }
        }
        self.cursor.pos.row = base;
    }

    fn pac(&mut self, hi: u8, lo: u8) {
        const ROWS: [usize; 16] = [11, 0, 1, 2, 3, 4, 12, 13, 14, 15, 5, 6, 7, 8, 9, 10];
        let mut number = ROWS[usize::from(((hi << 1) & 14) | ((lo >> 5) & 1))];
        if number == 0 {
            return;
        }
        if self.mode == Mode::RollUp {
            number = number.max(self.depth);
        }
        let row = number - 1;
        let index = self.writing();
        let keep_bg = row == self.cursor.pos.row && self.screens[index].0[row].used;
        if self.mode == Mode::RollUp {
            self.move_base(row);
        }
        let attr = lo & 31;
        let col = usize::from(attr.saturating_sub(16) / 2) * 4;
        let mut pos = Position {
            row,
            col,
            style: Style::pac(attr),
        };
        self.cursor.pac = Some(pos);
        let line = &self.screens[index].0[row];
        let bg = if keep_bg {
            Some(self.cursor.pos.style)
        } else if line.used {
            line.cells[..col]
                .iter()
                .rev()
                .find(|cell| cell.visible())
                .map(|cell| cell.style)
        } else {
            None
        };
        if let Some(style) = bg {
            pos.style.bg = style.bg;
            pos.style.alpha = style.alpha;
        }
        self.cursor.pos = pos;
        self.cursor.inherit = true;
        self.cursor.keep = false;
    }

    fn attribute(&mut self, hi: u8, lo: u8) {
        let style = &mut self.cursor.pos.style;
        match hi {
            0x10 => {
                let color = (lo & 15) / 2;
                style.bg = if color == 7 { BLACK } else { color };
                style.alpha = lo & 1;
            }
            0x11 => {
                let pac = Style::pac(lo & 15);
                if lo < 0x2e {
                    style.fg = pac.fg;
                }
                style.font = pac.font;
                style.flash = false;
            }
            _ if lo == 0x2d => style.alpha = 2,
            _ => {
                style.fg = BLACK;
                style.font = if lo == 0x2f { UNDERLINE } else { 0 };
                style.flash = false;
            }
        }
        self.attribute_cell(hi != 0x11);
    }

    fn before_write(&mut self, transparent: bool) {
        let pos = self.cursor.pos;
        let row = &self.screens[self.writing()].0[pos.row];
        let covers = row.used && row.cells[pos.col].visible();
        match self.mode {
            Mode::PaintOn if !transparent || covers => {
                self.saved_roll = None;
                self.changing();
            }
            Mode::RollUp if (transparent && covers) || (!transparent && !row.visible()) => {
                self.changing()
            }
            _ => {}
        }
        if self.mode != Mode::PopOn {
            self.touched = true;
        }
    }

    fn attribute_cell(&mut self, backspace: bool) {
        self.before_write(false);
        if backspace && !self.cursor.previous_margin {
            self.cursor.pos.col = self.cursor.pos.col.saturating_sub(1);
        }
        let index = self.writing();
        let row = &mut self.screens[index].0[self.cursor.pos.row];
        self.cursor.write(row, b' ', 0, true, self.now);
    }

    fn text(&mut self, hi: u8, lo: u8) {
        let transparent = hi == 0x11 && lo == 0x39;
        self.before_write(transparent);
        let index = self.writing();
        let row = &mut self.screens[index].0[self.cursor.pos.row];
        if hi >= 0x20 {
            self.cursor.write(row, hi, 0, false, self.now);
        } else if hi != 0x11 && !self.cursor.previous_margin {
            self.cursor.pos.col = self.cursor.pos.col.saturating_sub(1);
        }
        if lo >= 0x20 {
            let set = if hi >= 0x20 { 0 } else { hi };
            self.cursor.write(
                row,
                if transparent { GAP } else { lo },
                set,
                false,
                self.now,
            );
        }
    }
}
