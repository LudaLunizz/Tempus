// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! The small month almanac and the year overview.

#![forbid(unsafe_code)]

use crate::eds::EdsCalendar;
use crate::store::TempusData;
use crate::theme;
use chrono::{Datelike, Months, NaiveDate};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use std::collections::BTreeMap;

pub const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

pub struct DayItem {
    pub label: String,
    pub color: Color32,
    pub done: bool,
}

pub type DayIndex = BTreeMap<NaiveDate, Vec<DayItem>>;

/// Which sources are behind a closed card lock: their days keep the dots, the titles
/// become "(locked)".
#[derive(Clone, Copy, Default)]
pub struct Hide {
    /// The Day card is closed: its entries and the GNOME calendar events.
    pub entries: bool,
    pub followups: bool,
}

const LOCKED: &str = "(locked)";

/// Everything that shows on a calendar day: entries first (by time), then EDS
/// calendar events, then follow-up dates.
pub fn build_index(data: &TempusData, eds: &[EdsCalendar], hide: Hide) -> DayIndex {
    let mut idx: DayIndex = BTreeMap::new();
    let mut entries: Vec<_> = data.entries.iter().collect();
    entries.sort_by_cached_key(|e| (e.date, crate::store::time_key(&e.time)));
    for e in entries {
        let label = if hide.entries {
            LOCKED.to_owned()
        } else if e.time.trim().is_empty() {
            e.title.clone()
        } else {
            format!("{} {}", e.time.trim(), e.title)
        };
        idx.entry(e.date).or_default().push(DayItem {
            label,
            color: theme::ENTRY,
            done: e.done,
        });
    }
    for cal in eds {
        for ev in &cal.events {
            // the GNOME calendar events are shown on the Day card: locked with it
            let label = if hide.entries {
                LOCKED.to_owned()
            } else if ev.time.is_empty() {
                ev.summary.clone()
            } else {
                format!("{} {}", ev.time, ev.summary)
            };
            idx.entry(ev.date).or_default().push(DayItem {
                label,
                color: cal.color,
                done: false,
            });
        }
    }
    for f in &data.followups {
        for p in &f.dates {
            idx.entry(p.date).or_default().push(DayItem {
                label: if hide.followups { LOCKED.to_owned() } else { f.title.clone() },
                color: theme::FOLLOW,
                done: p.done,
            });
        }
    }
    idx
}

/// One dot per kind (colour) of item on a day, at most 3: the kind's colour while any
/// item of it is open, faint when all of them are ticked off.
pub fn day_dots(items: &[DayItem]) -> Vec<Color32> {
    let mut kinds: Vec<(Color32, bool)> = Vec::new();
    for it in items {
        match kinds.iter_mut().find(|(c, _)| *c == it.color) {
            Some(k) => k.1 |= !it.done,
            None => kinds.push((it.color, !it.done)),
        }
    }
    // room for three dots: entries and follow-ups always get theirs, calendars share the rest
    if kinds.len() > 3 {
        let own = |c: Color32| c == theme::ENTRY || c == theme::FOLLOW;
        let mut room = 3 - kinds.iter().filter(|(c, _)| own(*c)).count();
        kinds.retain(|(c, _)| {
            own(*c) || {
                let keep = room > 0;
                room = room.saturating_sub(1);
                keep
            }
        });
    }
    kinds
        .into_iter()
        .map(|(c, open)| if open { c } else { theme::FAINT })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CalView {
    Month,
    Year,
}

pub struct Calendar {
    pub view: CalView,
    pub year: i32,
    pub month: u32,
    pub selected: NaiveDate,
    scroll_acc: f32,
}

pub fn first_of_month(year: i32, month: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, 1).expect("valid month")
}

/// Monday on or before the 1st: the first cell of a 6x7 month grid.
pub fn grid_start(year: i32, month: u32) -> NaiveDate {
    let first = first_of_month(year, month);
    first - chrono::Days::new(first.weekday().num_days_from_monday() as u64)
}

impl Calendar {
    pub fn new(today: NaiveDate) -> Self {
        Self {
            view: CalView::Month,
            year: today.year(),
            month: today.month(),
            selected: today,
            scroll_acc: 0.0,
        }
    }

    pub fn shift_month(&mut self, delta: i32) {
        let first = first_of_month(self.year, self.month);
        let moved = if delta >= 0 {
            first.checked_add_months(Months::new(delta as u32))
        } else {
            first.checked_sub_months(Months::new(delta.unsigned_abs()))
        };
        // same years as the year view (1 to 9999)
        if let Some(d) = moved.filter(|d| (1..=9999).contains(&d.year())) {
            self.year = d.year();
            self.month = d.month();
        }
    }

    /// Year view paging, kept to years chrono (and `first_of_month`) can hold.
    fn shift_year(&mut self, delta: i32) {
        self.year = self.year.saturating_add(delta).clamp(1, 9999);
    }

    /// "Show in calendar": select the day, in the month view.
    pub fn show_day(&mut self, date: NaiveDate) {
        self.go_to(date);
        self.view = CalView::Month;
    }

    pub fn go_to(&mut self, date: NaiveDate) {
        self.selected = date;
        // the views page within 1..=9999 only: a date outside (a follow-up typed as
        // year 0000, a repeat run on past 9999) would leave the arrows stuck
        let shown = date.clamp(first_of_month(1, 1), first_of_month(9999, 12));
        self.year = shown.year();
        self.month = shown.month();
    }

    /// Mouse wheel over `resp` pages through months (or years in year view).
    fn wheel(&mut self, ui: &egui::Ui, resp: &egui::Response, card: crate::layout::Card) {
        // when the card is too small for the almanac, the wheel scrolls the card instead
        // contains_pointer, not hovered: the day cells on top are clickable and would
        // take the hover, leaving only the weekday row to page with
        if !resp.contains_pointer() || crate::layout::card_overflows(ui.ctx(), card) {
            // a leftover below one step must not page later on a tiny nudge
            self.scroll_acc = 0.0;
            return;
        }
        self.scroll_acc += ui.input(|i| i.smooth_scroll_delta.y);
        let step = 60.0;
        while self.scroll_acc >= step {
            self.scroll_acc -= step;
            self.step(-1);
        }
        while self.scroll_acc <= -step {
            self.scroll_acc += step;
            self.step(1);
        }
    }

    /// Previous/next page: a month in month view, a year in year view.
    pub fn step(&mut self, delta: i32) {
        match self.view {
            CalView::Month => self.shift_month(delta),
            CalView::Year => self.shift_year(delta),
        }
    }

    /// The small month card: day numbers, with a dot per kind of item on that day.
    pub fn almanac(
        &mut self,
        ui: &mut egui::Ui,
        index: &DayIndex,
        today: NaiveDate,
        extra_legends: &[(&str, Color32)],
    ) {
        let title = format!("{} {}", MONTHS[self.month as usize - 1], self.year);
        // ◀ Today ▶ go next to the title when there is room, else on a line of their own
        let title_w = ui
            .painter()
            .layout_no_wrap(
                title.clone(),
                egui::FontId::proportional(19.0),
                Color32::WHITE,
            )
            .size()
            .x;
        let one_line = ui.available_width() >= title_w + 150.0;
        // `rtl`: drawn right to left, so the order is reversed to still read ◀ Today ▶
        let nav = |ui: &mut egui::Ui, this: &mut Self, rtl: bool| {
            let mut step = |ui: &mut egui::Ui, i: u8| match i {
                0 => {
                    if ui
                        .small_button("◀")
                        .on_hover_text("Previous month (PgUp / wheel; in the year view they page a year)")
                        .clicked()
                    {
                        this.shift_month(-1);
                    }
                }
                1 => {
                    if ui.small_button("Today").clicked() {
                        this.show_day(today);
                    }
                }
                _ => {
                    if ui
                        .small_button("▶")
                        .on_hover_text("Next month (PgDn / wheel; in the year view they page a year)")
                        .clicked()
                    {
                        this.shift_month(1);
                    }
                }
            };
            for i in 0..3u8 {
                step(ui, if rtl { 2 - i } else { i });
            }
        };
        ui.horizontal(|ui| {
            let t = ui.add(
                egui::Label::new(RichText::new(title).size(19.0).strong()).sense(Sense::click()),
            );
            if t.on_hover_text("Show the whole year").clicked() {
                self.view = CalView::Year;
            }
            if one_line {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    nav(ui, self, true)
                });
            }
        });
        if !one_line {
            ui.add_space(2.0);
            ui.horizontal(|ui| nav(ui, self, false));
        }
        ui.add_space(4.0);
        let w = ui.available_width();
        let cw = w / 7.0;
        let ch = cw.clamp(26.0, 40.0);
        let head_h = 18.0;
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, head_h + ch * 6.0), Sense::hover());
        if self.view == CalView::Month {
            self.wheel(ui, &resp, crate::layout::Card::Almanac);
        }
        let painter = ui.painter_at(rect);
        for (i, name) in WEEKDAYS.iter().enumerate() {
            painter.text(
                Pos2::new(
                    rect.left() + cw * (i as f32 + 0.5),
                    rect.top() + head_h / 2.0,
                ),
                Align2::CENTER_CENTER,
                &name[..2],
                FontId::proportional(12.0),
                if i >= 5 { theme::ACCENT } else { theme::MUTED },
            );
        }
        let rad = (cw.min(ch) * 0.40).min(15.0);
        let fs = (rad * 0.95).clamp(11.0, 15.0);
        let start = grid_start(self.year, self.month);
        for cell in 0..42u64 {
            let date = start + chrono::Days::new(cell);
            let (row, col) = ((cell / 7) as f32, (cell % 7) as f32);
            let r = Rect::from_min_size(
                Pos2::new(rect.left() + col * cw, rect.top() + head_h + row * ch),
                Vec2::new(cw, ch),
            );
            let resp = ui.interact(r, ui.scope_id().with(("aday", date)), Sense::click());
            // the grid's spill-over cells before 0001 and after 9999 cannot be paged to
            if resp.clicked() && (1..=9999).contains(&date.year()) {
                self.show_day(date);
            }
            let in_month = date.month() == self.month;
            let c = r.center() - Vec2::new(0.0, ch * 0.08);
            let mut num_col = if in_month { theme::TEXT } else { theme::FAINT };
            if date == today {
                painter.circle_filled(c, rad, theme::ACCENT);
                num_col = Color32::BLACK;
            } else if resp.hovered() {
                painter.circle_filled(c, rad, theme::CARD_HOVER);
            }
            if date == self.selected {
                painter.circle_stroke(c, rad + 1.5, Stroke::new(1.5, theme::ACCENT));
            }
            painter.text(
                c,
                Align2::CENTER_CENTER,
                date.day().to_string(),
                FontId::proportional(fs),
                num_col,
            );
            let Some(items) = index.get(&date) else {
                continue;
            };
            // one dot per colour (entries, follow-ups); faint when all of that kind are done
            let dots = day_dots(items);
            let dy = (rad + 4.0).min(ch / 2.0 - 2.0);
            let n = dots.len() as f32;
            for (k, col) in dots.iter().enumerate() {
                let x = c.x + (k as f32 - (n - 1.0) / 2.0) * 7.0;
                let col = if in_month {
                    *col
                } else {
                    col.gamma_multiply(0.5)
                };
                painter.circle_filled(Pos2::new(x, c.y + dy), 2.6, col);
            }
            resp.on_hover_ui(|ui| {
                ui.label(RichText::new(date.format("%A %-d %B %Y").to_string()).strong());
                for it in items {
                    let mut t = RichText::new(format!("• {}", it.label)).color(it.color);
                    if it.done {
                        t = t.strikethrough().color(theme::FAINT);
                    }
                    ui.label(t);
                }
            });
        }
        let dot = |ui: &mut egui::Ui, col: Color32, text: &str| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
            ui.painter().circle_filled(r.center(), 3.0, col);
            ui.label(RichText::new(text).small().color(theme::MUTED));
        };
        let mut legends = vec![(theme::ENTRY, "entry"), (theme::FOLLOW, "follow-up")];
        legends.extend(extra_legends.iter().map(|&(name, color)| (color, name)));
        // the legend and "Year" share a line when there is room; in a narrow card the
        // legend wraps and "Year" gets a line of its own
        let sp = ui.spacing().item_spacing.x;
        let small = ui.style().text_styles.get(&egui::TextStyle::Small).cloned().unwrap_or_default();
        let legend_w: f32 = legends
            .iter()
            .map(|(_, t)| 10.0 + sp + ui.painter().layout_no_wrap(t.to_string(), small.clone(), Color32::WHITE).size().x + sp)
            .sum();
        let year_btn = |ui: &mut egui::Ui, this: &mut Self| {
            if ui
                .selectable_label(this.view == CalView::Year, "Year")
                .on_hover_text("Year overview in the middle")
                .clicked()
            {
                this.view = if this.view == CalView::Year { CalView::Month } else { CalView::Year };
            }
        };
        if ui.available_width() >= legend_w + 50.0 {
            ui.horizontal(|ui| {
                for &(col, text) in &legends {
                    dot(ui, col, text);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| year_btn(ui, self));
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                for &(col, text) in &legends {
                    dot(ui, col, text);
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| year_btn(ui, self));
        }
    }

    /// The year overview: 12 small months, for the big middle area.
    pub fn year_page(&mut self, ui: &mut egui::Ui, index: &DayIndex, today: NaiveDate) {
        ui.horizontal(|ui| {
            if ui
                .button(RichText::new("◀").size(18.0))
                .on_hover_text("Previous year")
                .clicked()
            {
                self.shift_year(-1);
            }
            ui.label(RichText::new(self.year.to_string()).size(26.0).strong());
            if ui
                .button(RichText::new("▶").size(18.0))
                .on_hover_text("Next year")
                .clicked()
            {
                self.shift_year(1);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Back to the day").clicked() {
                    self.view = CalView::Month;
                }
            });
        });
        ui.add_space(6.0);
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        self.wheel(ui, &resp, crate::layout::Card::Day);
        self.year_grid(ui, rect, index, today);
    }

    fn year_grid(&mut self, ui: &mut egui::Ui, rect: Rect, index: &DayIndex, today: NaiveDate) {
        let painter = ui.painter_at(rect);
        let (cols, rows) = if rect.width() > rect.height() * 1.2 {
            (4, 3)
        } else {
            (3, 4)
        };
        let mw = rect.width() / cols as f32;
        let mh = rect.height() / rows as f32;
        for m in 0..12u32 {
            let (row, col) = ((m / cols) as f32, (m % cols) as f32);
            let outer = Rect::from_min_size(
                Pos2::new(rect.left() + col * mw, rect.top() + row * mh),
                Vec2::new(mw, mh),
            )
            .shrink(6.0);
            painter.rect_filled(outer, 10.0, theme::DAY);
            let month = m + 1;
            let title_r = Rect::from_min_size(outer.min, Vec2::new(outer.width(), 30.0));
            let tresp = ui.interact(title_r, ui.scope_id().with(("ym", month)), Sense::click());
            let is_cur = self.year == today.year() && month == today.month();
            let tcol = if tresp.hovered() || is_cur {
                theme::ACCENT
            } else {
                theme::TEXT
            };
            painter.text(
                title_r.left_center() + Vec2::new(12.0, 2.0),
                Align2::LEFT_CENTER,
                MONTHS[m as usize],
                FontId::proportional(17.0),
                tcol,
            );
            if tresp.clicked() {
                self.month = month;
                self.view = CalView::Month;
            }
            let grid = Rect::from_min_max(
                outer.min + Vec2::new(8.0, 34.0),
                outer.max - Vec2::new(8.0, 6.0),
            );
            let dw = grid.width() / 7.0;
            let dh = grid.height() / 7.0;
            let fs = (dh * 0.5).clamp(9.0, 15.0);
            for (i, name) in WEEKDAYS.iter().enumerate() {
                painter.text(
                    Pos2::new(grid.left() + dw * (i as f32 + 0.5), grid.top() + dh * 0.5),
                    Align2::CENTER_CENTER,
                    &name[..1],
                    FontId::proportional(fs * 0.9),
                    theme::FAINT,
                );
            }
            let start = grid_start(self.year, month);
            for cell in 0..42u64 {
                let date = start + chrono::Days::new(cell);
                if date.month() != month {
                    continue;
                }
                let (r, c) = ((cell / 7) as f32 + 1.0, (cell % 7) as f32);
                let dr = Rect::from_min_size(
                    Pos2::new(grid.left() + c * dw, grid.top() + r * dh),
                    Vec2::new(dw, dh),
                );
                let resp = ui.interact(dr, ui.scope_id().with(("yd", date)), Sense::click());
                let center = dr.center();
                let rad = (dw.min(dh) * 0.45).max(4.0);
                let items = index.get(&date);
                let open = items
                    .map(|v| v.iter().filter(|i| !i.done).count())
                    .unwrap_or(0);
                let mut col = theme::TEXT;
                if date == today {
                    painter.circle_filled(center, rad, theme::ACCENT);
                    col = Color32::BLACK;
                } else if resp.hovered() {
                    painter.circle_filled(center, rad, theme::CARD_HOVER);
                }
                if date == self.selected {
                    painter.circle_stroke(center, rad, Stroke::new(1.5, theme::ACCENT));
                }
                painter.text(
                    center,
                    Align2::CENTER_CENTER,
                    date.day().to_string(),
                    FontId::proportional(fs),
                    col,
                );
                if resp.clicked() {
                    self.show_day(date);
                }
                if let Some(items) = items {
                    let dot_col = items
                        .iter()
                        .find(|i| !i.done)
                        .map(|i| i.color)
                        .unwrap_or(theme::FAINT);
                    painter.circle_filled(center + Vec2::new(0.0, rad * 0.85), 2.2, dot_col);
                    let tip = format!(
                        "{}: {} item(s), {} open",
                        date.format("%a %-d %b"),
                        items.len(),
                        open
                    );
                    resp.on_hover_text(tip);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follow_up_dot_is_never_pushed_out() {
        let item = |c: Color32| DayItem { label: String::new(), color: c, done: false };
        let a = Color32::from_rgb(1, 2, 3);
        let b = Color32::from_rgb(4, 5, 6);
        let items = [item(theme::ENTRY), item(a), item(b), item(theme::FOLLOW)];
        assert_eq!(day_dots(&items), vec![theme::ENTRY, a, theme::FOLLOW]);
        let items = [item(a), item(b), item(theme::FOLLOW)];
        assert_eq!(day_dots(&items), vec![a, b, theme::FOLLOW]);
    }

    #[test]
    fn month_paging_takes_any_step() {
        // -i32::MIN overflowed
        let mut c = Calendar::new(NaiveDate::from_ymd_opt(2026, 11, 28).unwrap());
        c.shift_month(i32::MIN);
        c.shift_month(i32::MAX);
        assert!((1..=9999).contains(&c.year) && (1..=12).contains(&c.month));
    }

    #[test]
    fn year_paging_stays_in_range() {
        let mut c = Calendar::new(NaiveDate::from_ymd_opt(2026, 11, 28).unwrap());
        c.view = CalView::Year;
        c.step(i32::MAX);
        assert_eq!(c.year, 9999);
        // the shown month is still a real one (first_of_month panics on a bad month)
        assert_eq!(first_of_month(c.year, c.month), NaiveDate::from_ymd_opt(9999, c.month, 1).unwrap());
        c.step(i32::MIN);
        assert_eq!(c.year, 1);
    }

    #[test]
    fn grid_starts_on_monday() {
        // 1 Nov 2026 is a Sunday -> grid starts Monday 26 Oct
        assert_eq!(
            grid_start(2026, 11),
            NaiveDate::from_ymd_opt(2026, 10, 26).unwrap()
        );
        // 1 Jun 2026 is a Monday -> grid starts that day
        assert_eq!(
            grid_start(2026, 6),
            NaiveDate::from_ymd_opt(2026, 6, 1).unwrap()
        );
    }

    #[test]
    fn dots_per_kind() {
        let it = |color, done| DayItem {
            label: String::new(),
            color,
            done,
        };
        let d = day_dots(&[
            it(theme::ENTRY, true),
            it(theme::FOLLOW, false),
            it(theme::ENTRY, false),
        ]);
        assert_eq!(d, vec![theme::ENTRY, theme::FOLLOW]);
        assert_eq!(day_dots(&[it(theme::ENTRY, true)]), vec![theme::FAINT]);
        assert!(day_dots(&[]).is_empty());
    }

    #[test]
    fn shift_wraps_years() {
        let mut c = Calendar::new(NaiveDate::from_ymd_opt(2026, 12, 15).unwrap());
        c.shift_month(1);
        assert_eq!((c.year, c.month), (2027, 1));
        c.shift_month(-13);
        assert_eq!((c.year, c.month), (2025, 12));
    }
}
