// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Follow-up schedule: things to follow up on, with their planned dates as a list.

#![forbid(unsafe_code)]

use crate::calendar::Calendar;
use crate::store::{self, FollowUp, Planned, TempusData, RepeatUnit};
use crate::theme;
use chrono::NaiveDate;
use eframe::egui::{self, RichText};
use std::collections::HashMap;

#[derive(PartialEq, Eq, Clone, Copy)]
enum Tab {
    Upcoming,
    Topics,
}

pub struct ScheduleUi {
    tab: Tab,
    adding: bool,
    title: String,
    notes: String,
    start: String,
    /// The day put in `start` when the form last opened: replaced by the selected day
    /// on the next open unless it was typed over.
    start_filled: String,
    unit: RepeatUnit,
    every: u32,
    count: u32,
    error: Option<String>,
    add_date: HashMap<u64, String>,
    /// The follow-up whose typed "add date" was not understood.
    add_date_bad: Option<u64>,
    /// The follow-up whose typed date is already planned (said next to the field).
    add_date_dup: Option<u64>,
    confirm_delete: Option<u64>,
}

impl Default for ScheduleUi {
    fn default() -> Self {
        Self {
            tab: Tab::Upcoming,
            adding: false,
            title: String::new(),
            notes: String::new(),
            start: String::new(),
            start_filled: String::new(),
            unit: RepeatUnit::Once,
            every: 1,
            count: 4,
            error: None,
            add_date: HashMap::new(),
            add_date_bad: None,
            add_date_dup: None,
            confirm_delete: None,
        }
    }
}

pub fn relative(date: NaiveDate, today: NaiveDate) -> (String, egui::Color32) {
    let d = (date - today).num_days();
    match d {
        0 => ("today".into(), theme::ACCENT),
        1 => ("tomorrow".into(), theme::TEXT),
        -1 => ("yesterday".into(), theme::OVERDUE),
        n if n < 0 => (format!("{} days late", -n), theme::OVERDUE),
        n if n < 14 => (format!("in {n} days"), theme::TEXT),
        n if n < 60 => (format!("in {} weeks", n / 7), theme::MUTED),
        n => (format!("in {} months", n / 30), theme::MUTED),
    }
}

/// [`relative`] for a day that is not a task: a past day is "3 days ago", not late.
pub fn relative_day(date: NaiveDate, today: NaiveDate) -> (String, egui::Color32) {
    match (date - today).num_days() {
        -1 => ("yesterday".into(), theme::MUTED),
        n if n < 0 => (format!("{} days ago", -n), theme::MUTED),
        _ => relative(date, today),
    }
}

impl ScheduleUi {
    /// Returns true when the data changed.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        data: &mut TempusData,
        cal: &mut Calendar,
        today: NaiveDate,
    ) -> bool {
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Upcoming, "Upcoming");
            ui.selectable_value(&mut self.tab, Tab::Topics, "By topic");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if self.adding { "Close" } else { "+ Follow-up" };
                if ui.button(label).clicked() {
                    self.adding = !self.adding;
                    // an old "Give it a title." must not greet the next opening
                    self.error = None;
                    if self.adding {
                        self.fill_start(cal.selected);
                    }
                }
                // only where it does something: "By topic" always lists the ticked dates
                if self.tab == Tab::Upcoming
                    && ui
                        .checkbox(&mut data.settings.show_done_followups, "done")
                        .on_hover_text("Also show dates that are ticked off")
                        .changed()
                {
                    changed = true;
                }
            });
        });
        ui.separator();
        if self.adding {
            // a first date the form filled in itself follows the selected day (which
            // moves on at midnight); one typed by hand stays
            // not when emptied: that is someone typing a new date
            if !self.start.is_empty() && self.start == self.start_filled {
                self.fill_start(cal.selected);
            }
            changed |= self.add_form(ui, data, cal);
            ui.separator();
        }
        egui::ScrollArea::vertical()
            .id_salt("followups")
            .auto_shrink([false, false])
            .show(ui, |ui| match self.tab {
                Tab::Upcoming => changed |= self.upcoming(ui, data, cal, today),
                Tab::Topics => changed |= self.topics(ui, data, cal, today),
            });
        changed
    }

    /// The form opens: "First date" becomes the selected day, unless a date was typed.
    fn fill_start(&mut self, selected: NaiveDate) {
        if self.start.trim().is_empty() || self.start == self.start_filled {
            self.start = selected.format("%Y-%m-%d").to_string();
            self.start_filled = self.start.clone();
        }
    }

    fn add_form(&mut self, ui: &mut egui::Ui, data: &mut TempusData, cal: &Calendar) -> bool {
        let mut changed = false;
        // Enter in a text field adds, as the button does
        let mut enter_add = false;
        egui::Grid::new("fu-add")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label("What");
                let what = ui.add(
                    egui::TextEdit::singleline(&mut self.title)
                        .hint_text("e.g. call back about the invoice")
                        .desired_width(f32::INFINITY),
                );
                enter_add |= what.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.end_row();
                ui.label("Notes");
                let notes = ui.add(
                    egui::TextEdit::singleline(&mut self.notes)
                        .hint_text("optional")
                        .desired_width(f32::INFINITY),
                );
                enter_add |= notes.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.end_row();
                ui.label("First date");
                ui.horizontal(|ui| {
                    let first = ui.add(
                        egui::TextEdit::singleline(&mut self.start)
                            .hint_text("YYYY-MM-DD")
                            .desired_width(110.0),
                    );
                    enter_add |= first.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui
                        .small_button("selected day")
                        .on_hover_text("Use the day selected in the calendar")
                        .clicked()
                    {
                        self.start = cal.selected.format("%Y-%m-%d").to_string();
                        self.start_filled = self.start.clone();
                    }
                });
                ui.end_row();
                ui.label("Repeat");
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("fu-unit")
                        .selected_text(self.unit.label())
                        .show_ui(ui, |ui| {
                            for u in RepeatUnit::ALL {
                                ui.selectable_value(&mut self.unit, u, u.label());
                            }
                        });
                    if self.unit != RepeatUnit::Once {
                        ui.label("N =");
                        ui.add(egui::DragValue::new(&mut self.every).range(1..=365));
                        ui.label("times");
                        ui.add(egui::DragValue::new(&mut self.count).range(1..=500));
                    }
                });
                ui.end_row();
            });
        if let Some(start) = store::parse_date(&self.start) {
            let dates = store::repeat_dates(start, self.unit, self.every, self.count);
            let preview: Vec<String> = dates
                .iter()
                .take(6)
                .map(|d| d.format("%a %-d %b %Y").to_string())
                .collect();
            let more = if dates.len() > 6 {
                format!(" … ({} dates)", dates.len())
            } else {
                String::new()
            };
            ui.label(
                RichText::new(format!("Dates: {}{more}", preview.join(", ")))
                    .small()
                    .color(theme::MUTED),
            );
        }
        if let Some(err) = &self.error {
            ui.colored_label(theme::OVERDUE, err);
        }
        if ui.button(RichText::new("Add follow-up").strong()).clicked() || enter_add {
            match (self.title.trim().is_empty(), store::parse_date(&self.start)) {
                (true, _) => self.error = Some("Give it a title.".into()),
                (_, None) => {
                    self.error =
                        Some("First date not understood (use 2026-11-26 or 26/11/2026).".into())
                }
                (false, Some(start)) => {
                    let id = data.new_id();
                    let dates = store::repeat_dates(start, self.unit, self.every, self.count)
                        .into_iter()
                        .map(|date| Planned { date, ..Planned::default() })
                        .collect();
                    data.followups.push(FollowUp {
                        id,
                        title: self.title.trim().to_owned(),
                        notes: self.notes.trim().to_owned(),
                        dates,
                        ..Default::default()
                    });
                    self.title.clear();
                    self.notes.clear();
                    // the next one starts from the day selected then
                    self.start.clear();
                    self.error = None;
                    self.adding = false;
                    changed = true;
                }
            }
        }
        changed
    }

    fn upcoming(
        &mut self,
        ui: &mut egui::Ui,
        data: &mut TempusData,
        cal: &mut Calendar,
        today: NaiveDate,
    ) -> bool {
        let show_done = data.settings.show_done_followups;
        // (date, followup index, date index)
        let mut rows: Vec<(NaiveDate, usize, usize)> = data
            .followups
            .iter()
            .enumerate()
            .flat_map(|(fi, f)| f.dates.iter().enumerate().map(move |(di, p)| (p, fi, di)))
            .filter(|(p, _, _)| show_done || !p.done)
            .map(|(p, fi, di)| (p.date, fi, di))
            .collect();
        rows.sort_by_key(|r| r.0);
        if rows.is_empty() {
            // ticked-off dates hidden: say so, not "nothing planned"
            let hidden = !show_done && data.followups.iter().any(|f| !f.dates.is_empty());
            ui.label(
                RichText::new(if hidden {
                    "Nothing open. Tick “done” to see the dates that are ticked off."
                } else {
                    "Nothing planned. Use “+ Follow-up” to plan dates ahead."
                })
                .color(theme::MUTED),
            );
            return false;
        }
        // each date's place in its follow-up (the "2/3"), worked out once per follow-up
        let mut ranks: std::collections::HashMap<(usize, usize), usize> = std::collections::HashMap::new();
        for fi in rows.iter().map(|r| r.1).collect::<std::collections::BTreeSet<_>>() {
            let mut order: Vec<usize> = (0..data.followups[fi].dates.len()).collect();
            order.sort_by_key(|&i| (data.followups[fi].dates[i].date, i));
            for (n, i) in order.into_iter().enumerate() {
                ranks.insert((fi, i), n + 1);
            }
        }
        let mut changed = false;
        let mut last_date = None;
        for (date, fi, di) in rows {
            if last_date != Some(date) {
                last_date = Some(date);
                ui.add_space(4.0);
                let (rel, col) = relative(date, today);
                let overdue = date < today;
                ui.horizontal(|ui| {
                    let head = ui.add(
                        egui::Label::new(
                            RichText::new(date.format("%a %-d %b %Y").to_string())
                                .strong()
                                .color(if overdue { theme::OVERDUE } else { theme::TEXT }),
                        )
                        .sense(egui::Sense::click()),
                    );
                    if head.on_hover_text("Show in calendar").clicked() {
                        cal.show_day(date);
                    }
                    ui.label(RichText::new(rel).small().color(col));
                });
            }
            let f = &mut data.followups[fi];
            let (title, notes, total) = (f.title.clone(), f.notes.clone(), f.dates.len());
            // the place by date, not list order (the list is sorted only once the topic
            // is opened)
            let rank = ranks.get(&(fi, di)).copied().unwrap_or(di + 1);
            let p = &mut f.dates[di];
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                if ui.checkbox(&mut p.done, "").changed() {
                    changed = true;
                }
                let mut t = RichText::new(title).color(theme::FOLLOW);
                if p.done {
                    t = t.strikethrough().color(theme::FAINT);
                }
                let r = ui.label(t);
                if !notes.is_empty() {
                    r.on_hover_text(notes);
                }
                if total > 1 {
                    ui.label(
                        RichText::new(format!("{rank}/{total}"))
                            .small()
                            .color(theme::MUTED),
                    );
                }
            });
        }
        changed
    }

    fn topics(
        &mut self,
        ui: &mut egui::Ui,
        data: &mut TempusData,
        cal: &mut Calendar,
        today: NaiveDate,
    ) -> bool {
        let mut changed = false;
        if data.followups.is_empty() {
            ui.label(RichText::new("No follow-ups yet.").color(theme::MUTED));
        }
        let mut delete = None;
        for f in data.followups.iter_mut() {
            let open = f.dates.iter().filter(|p| !p.done).count();
            let next = f.dates.iter().filter(|p| !p.done).map(|p| p.date).min();
            let head = match next {
                Some(n) => format!(
                    "{}   ·   next {}   ·   {open} open",
                    f.title,
                    relative(n, today).0
                ),
                // every date removed: nothing was done, nothing is planned
                None if f.dates.is_empty() => format!("{}   ·   no dates", f.title),
                None => format!("{}   ·   all done", f.title),
            };
            let shown = egui::CollapsingHeader::new(RichText::new(head).color(if open > 0 {
                theme::FOLLOW
            } else {
                theme::MUTED
            }))
            .id_salt(("fu", f.id))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Title");
                    changed |= ui.text_edit_singleline(&mut f.title).changed();
                });
                ui.horizontal(|ui| {
                    ui.label("Notes");
                    changed |= ui
                        .add(
                            egui::TextEdit::multiline(&mut f.notes)
                                .desired_rows(2)
                                .desired_width(f32::INFINITY),
                        )
                        .changed();
                });
                // sorted for this list; that reorders the dates, so it is a change (the
                // "2/3" labels on Upcoming follow the order and must stay in step on disk)
                if !f.dates.is_sorted_by_key(|p| p.date) {
                    f.dates.sort_by_key(|p| p.date);
                    changed = true;
                }
                let mut remove = None;
                for (i, p) in f.dates.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        changed |= ui.checkbox(&mut p.done, "").changed();
                        let (rel, col) = if p.done { relative_day(p.date, today) } else { relative(p.date, today) };
                        if ui.link(p.date.format("%a %-d %b %Y").to_string()).clicked() {
                            cal.show_day(p.date);
                        }
                        ui.label(RichText::new(rel).small().color(if p.done {
                            theme::FAINT
                        } else {
                            col
                        }));
                        if ui
                            .small_button("🗑")
                            .on_hover_text("Remove this date")
                            .clicked()
                        {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    f.dates.remove(i);
                    changed = true;
                }
                ui.horizontal(|ui| {
                    let buf = self.add_date.entry(f.id).or_default();
                    let field = ui.add(
                        egui::TextEdit::singleline(buf)
                            .hint_text("add date")
                            .desired_width(110.0),
                    );
                    let typed = field.changed();
                    // Enter adds the date, as the button does; the field keeps the keyboard
                    let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if enter {
                        field.request_focus();
                    }
                    let picked = ui.small_button("selected day").clicked();
                    if picked {
                        *buf = cal.selected.format("%Y-%m-%d").to_string();
                    }
                    // the message was about the date as it was: gone once it is changed
                    if typed || picked {
                        if self.add_date_bad == Some(f.id) {
                            self.add_date_bad = None;
                        }
                        if self.add_date_dup == Some(f.id) {
                            self.add_date_dup = None;
                        }
                    }
                    if ui.small_button("Add").clicked() || enter {
                        match store::parse_date(buf) {
                            Some(d) => {
                                if !f.dates.iter().any(|p| p.date == d) {
                                    // in date order at once (see the sort above)
                                    let at = f.dates.partition_point(|p| p.date < d);
                                    f.dates.insert(at, Planned { date: d, ..Planned::default() });
                                    changed = true;
                                    buf.clear();
                                    self.add_date_bad = None;
                                    self.add_date_dup = None;
                                } else {
                                    // said, not dropped silently
                                    self.add_date_dup = Some(f.id);
                                    self.add_date_bad = None;
                                }
                            }
                            // said, not dropped silently: the typed text stays to fix
                            None => {
                                self.add_date_bad = Some(f.id);
                                self.add_date_dup = None;
                            }
                        }
                    }
                    if self.add_date_dup == Some(f.id) {
                        ui.colored_label(theme::OVERDUE, "That date is already planned");
                    }
                    if self.add_date_bad == Some(f.id) {
                        ui.colored_label(theme::OVERDUE, "Date not understood (2026-11-26 or 26/11/2026)");
                    }
                });
                ui.horizontal(|ui| {
                    if self.confirm_delete == Some(f.id) {
                        ui.label(
                            RichText::new("Delete this follow-up and all its dates?")
                                .color(theme::OVERDUE),
                        );
                        if ui.button("Yes, delete").clicked() {
                            delete = Some(f.id);
                            self.confirm_delete = None;
                        }
                        if ui.button("Keep").clicked() {
                            self.confirm_delete = None;
                        }
                    } else if ui.small_button("Delete follow-up").clicked() {
                        self.confirm_delete = Some(f.id);
                    }
                });
            });
            // closed without an answer: the red "Yes, delete" must not wait there for a
            // later stray click
            if shown.body_response.is_none() && self.confirm_delete == Some(f.id) {
                self.confirm_delete = None;
            }
        }
        if let Some(id) = delete {
            data.followups.retain(|f| f.id != id);
            self.add_date.remove(&id);
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_date_follows_the_selected_day() {
        let day = |d| NaiveDate::from_ymd_opt(2026, 11, d).unwrap();
        let mut s = ScheduleUi::default();
        s.fill_start(day(3));
        assert_eq!(s.start, "2026-11-03");
        // closed without adding, another day selected: the form follows it
        s.fill_start(day(9));
        assert_eq!(s.start, "2026-11-09");
        // a typed date is kept
        s.start = "2026-12-24".into();
        s.fill_start(day(10));
        assert_eq!(s.start, "2026-12-24");
        // after an add the field is empty: the selected day again
        s.start.clear();
        s.fill_start(day(12));
        assert_eq!(s.start, "2026-11-12");
    }

    #[test]
    fn relative_labels() {
        let t = NaiveDate::from_ymd_opt(2026, 11, 26).unwrap();
        assert_eq!(relative(t, t).0, "today");
        assert_eq!(relative(t.succ_opt().unwrap(), t).0, "tomorrow");
        assert_eq!(relative(t - chrono::Days::new(3), t).0, "3 days late");
        assert_eq!(relative(t + chrono::Days::new(21), t).0, "in 3 weeks");
        assert_eq!(relative_day(t - chrono::Days::new(3), t).0, "3 days ago");
        assert_eq!(relative_day(t + chrono::Days::new(1), t).0, "tomorrow");
    }
}
