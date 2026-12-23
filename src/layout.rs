// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! The dashboard's cards, placed freely: every card is a rectangle of its own. Drag a card
//! by its title strip to move it (drop it on another card to swap the two), drag an edge or
//! a corner to make it bigger or smaller (empty space is allowed), and Ctrl+click a card to
//! let it grow into the empty space around it, staying a rectangle. Cards never overlap.
//! The layout is saved in `layout.json` next to the data, as fractions of the dashboard,
//! so it scales with the window.

#![forbid(unsafe_code)]

use crate::store;
use crate::theme;
use eframe::egui::{self, Align2, CursorIcon, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Card {
    Almanac,
    Timer,
    Weather,
    Day,
    FollowUps,
    News,
    Chat,
    /// The plugin's card (only when the binary has a plugin); hidden (not drawn, its place
    /// free) in streamer mode.
    #[serde(alias = "Vault")]
    Plugin,
    /// BTC price and the trade portfolio; can be switched off in Settings.
    Trades,
}

/// Cards a layout may lack (older layouts do not have them): each is added when it is
/// first shown, and may be hidden.
pub const OPTIONAL: [Card; 2] = [Card::Plugin, Card::Trades];

/// The cards every layout must have.
pub const ALL: [Card; 7] = [
    Card::Almanac,
    Card::Timer,
    Card::Weather,
    Card::Day,
    Card::FollowUps,
    Card::News,
    Card::Chat,
];

impl Card {
    pub fn title(self) -> &'static str {
        match self {
            Card::Almanac => "Almanac",
            Card::Timer => "Timer",
            Card::Weather => "Weather",
            Card::Day => "Day",
            Card::FollowUps => "Follow-ups",
            Card::News => "News",
            Card::Chat => "Chat",
            Card::Plugin => "Plugin",
            Card::Trades => "Trades",
        }
    }

    /// The body height a card needs before its own list (which fills what is left) still
    /// has room. Smaller than this, the whole card scrolls instead of cutting off its
    /// bottom. 0 = the content has its natural height (it scrolls when that does not fit).
    fn min_body(self) -> f32 {
        match self {
            Card::Almanac | Card::Timer | Card::Weather => 0.0,
            Card::Day | Card::FollowUps | Card::News | Card::Trades => 240.0,
            Card::Chat | Card::Plugin => 260.0,
        }
    }
}

/// Did this card's content overflow its body last frame (so its body scrolls)? Lets a card
/// leave the mouse wheel to the scrolling instead of using it itself.
pub fn card_overflows(ctx: &egui::Context, card: Card) -> bool {
    ctx.data(|d| d.get_temp::<bool>(overflow_id(card))).unwrap_or(false)
}

fn overflow_id(card: Card) -> egui::Id {
    egui::Id::unique(("card-overflow", card))
}

/// A rectangle in fractions of the dashboard area (0..1 both ways).
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
pub struct R {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

/// Touching is not overlapping; this much slack absorbs rounding.
const EPS: f32 = 1e-4;

impl R {
    fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }
    fn w(&self) -> f32 {
        self.x1 - self.x0
    }
    fn h(&self) -> f32 {
        self.y1 - self.y0
    }
    fn cross_x(&self, o: &R) -> bool {
        self.x0 < o.x1 - EPS && o.x0 < self.x1 - EPS
    }
    fn cross_y(&self, o: &R) -> bool {
        self.y0 < o.y1 - EPS && o.y0 < self.y1 - EPS
    }
    fn overlaps(&self, o: &R) -> bool {
        self.cross_x(o) && self.cross_y(o)
    }
    fn shift(&self, dx: f32, dy: f32) -> R {
        R::new(self.x0 + dx, self.y0 + dy, self.x1 + dx, self.y1 + dy)
    }
    fn valid(&self) -> bool {
        [self.x0, self.y0, self.x1, self.y1].iter().all(|v| v.is_finite())
            && self.x0 >= -EPS
            && self.y0 >= -EPS
            && self.x1 <= 1.0 + EPS
            && self.y1 <= 1.0 + EPS
            && self.w() > 0.01
            && self.h() > 0.01
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Placed {
    pub card: Card,
    pub at: R,
    /// Not drawn and its place counts as free (the plugin card in streamer mode).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// Keys a newer version wrote, kept as they are (else the next save here dropped them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Move,
    /// Which edges follow the pointer.
    Resize { l: bool, r: bool, t: bool, b: bool },
}

#[derive(Clone, Copy, Debug)]
struct Drag {
    card: Card,
    kind: Kind,
    start: R,
    origin: Pos2,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Layout {
    pub version: u32,
    #[serde(deserialize_with = "lenient_cards")]
    pub cards: Vec<Placed>,
    #[serde(skip)]
    drag: Option<Drag>,
    /// Size of the area last drawn, in points (to turn pixel sizes into fractions).
    #[serde(skip)]
    area: Option<Vec2>,
    /// Keys a newer version wrote, kept as they are.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

// Set when [`lenient_cards`] left a card out; `load` then keeps a copy of the file.
// Per thread: read and checked on the same thread, so two loads at once (the tests,
// or a note and the dashboard in one process) cannot take each other's flag.
thread_local! {
    static CARDS_DROPPED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Cards read one by one: a card a newer build added (unknown here) is left out, its
/// place stays free, instead of the whole layout being set aside for the default.
fn lenient_cards<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Placed>, D::Error> {
    use serde::Deserialize as _;
    let items = Vec::<serde_json::Value>::deserialize(d)?;
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        match Placed::deserialize(&it) {
            Ok(p) => out.push(p),
            // only a card kind this build does not know; a known card with a broken
            // place fails the layout (set aside as damaged, not as newer)
            Err(_) if it.get("card").is_some_and(|c| Card::deserialize(c).is_err()) => {
                eprintln!("tempus: layout: a card this build does not know was left out ({})", it["card"]);
                CARDS_DROPPED.set(true);
            }
            Err(e) => return Err(serde::de::Error::custom(e)),
        }
    }
    Ok(out)
}

/// Height of a card's title strip.
const TAB_BAR: f32 = 30.0;
/// Corner rounding of a card.
const ROUND: f32 = 12.0;
/// Space between two touching cards.
const GAP: f32 = 8.0;
/// Smallest card, in points.
const MIN: f32 = 90.0;
/// An edge snaps to another card's edge this close, in points.
const SNAP: f32 = 10.0;
/// Width of the grab zone along an edge, in points.
const EDGE: f32 = 5.0;

fn path() -> PathBuf {
    store::data_dir().join("layout.json")
}

#[cfg(test)]
pub fn default_layout() -> Layout {
    default_layout_for(true)
}

/// Three columns: almanac, timer, weather | day, follow-ups + trades | news, chat (a plugin
/// card is added under the chat when there is one). With the Trades card off the
/// follow-ups keep their whole row (the card hidden on its spot), so there is no hole.
pub fn default_layout_for(trades: bool) -> Layout {
    let mut cards = Vec::new();
    let mut col = |x0: f32, x1: f32, rows: &[(Card, f32)]| {
        let mut y = 0.0;
        for (i, (c, h)) in rows.iter().enumerate() {
            let y1 = if i + 1 == rows.len() { 1.0 } else { y + h };
            cards.push(Placed { card: *c, at: R::new(x0, y, x1, y1), hidden: false, extra: Default::default() });
            y = y1;
        }
    };
    col(0.0, 0.17, &[(Card::Almanac, 0.40), (Card::Timer, 0.30), (Card::Weather, 0.30)]);
    col(0.17, 0.73, &[(Card::Day, 0.55), (Card::FollowUps, 0.45)]);
    col(0.73, 1.0, &[(Card::News, 0.40), (Card::Chat, 0.60)]);
    // the trades share the follow-ups' row: the right part of it
    let fu = cards.iter().position(|p| p.card == Card::FollowUps).unwrap();
    let at = cards[fu].at;
    if trades {
        cards[fu].at = R::new(at.x0, at.y0, 0.47, at.y1);
    }
    cards.push(Placed { card: Card::Trades, at: R::new(0.47, at.y0, at.x1, at.y1), hidden: !trades, extra: Default::default() });
    Layout { version: 2, cards, ..Default::default() }
}

impl Layout {
    fn get(&self, card: Card) -> Option<&Placed> {
        self.cards.iter().find(|p| p.card == card)
    }

    /// The places of the visible cards other than `card`.
    fn others(&self, card: Card) -> Vec<R> {
        self.cards
            .iter()
            .filter(|p| p.card != card && !p.hidden)
            .map(|p| p.at)
            .collect()
    }

    fn set(&mut self, card: Card, at: R) {
        if let Some(p) = self.cards.iter_mut().find(|p| p.card == card) {
            p.at = at;
        }
    }

    /// Smallest card size as fractions of the area.
    fn min_frac(&self) -> (f32, f32) {
        let a = self.area.unwrap_or(egui::vec2(1600.0, 900.0));
        // never below what `valid` accepts, else a minimum card on a very wide area
        // would make the saved layout unusable
        ((MIN / a.x.max(1.0)).clamp(0.011, 0.5), (MIN / a.y.max(1.0)).clamp(0.011, 0.5))
    }

    /// Every card exactly once (the optional ones at most once), all inside the area,
    /// none on top of another; else the saved layout is not usable.
    fn complete(&self) -> bool {
        let mut found: Vec<Card> =
            self.cards.iter().map(|p| p.card).filter(|c| !OPTIONAL.contains(c)).collect();
        found.sort_by_key(|c| ALL.iter().position(|a| a == c));
        if found != ALL
            || OPTIONAL
                .iter()
                .any(|o| self.cards.iter().filter(|p| p.card == *o).count() > 1)
        {
            return false;
        }
        if !self.cards.iter().all(|p| p.at.valid()) {
            return false;
        }
        let vis: Vec<&Placed> = self.cards.iter().filter(|p| !p.hidden).collect();
        vis.iter()
            .enumerate()
            .all(|(i, a)| vis[i + 1..].iter().all(|b| !a.at.overlaps(&b.at)))
    }

    /// Clear `hidden` on the cards that are not optional (a hand-edited or damaged file).
    fn show_required(&mut self) {
        for p in self.cards.iter_mut().filter(|p| !OPTIONAL.contains(&p.card)) {
            p.hidden = false;
        }
    }

    /// Show (`show`) or hide the plugin card. Shown again on a spot that something else
    /// took meanwhile, it goes to the biggest empty space, or takes the bottom third of the
    /// chat. True if the layout changed.
    pub fn set_plugin(&mut self, show: bool) -> bool {
        self.set_optional(Card::Plugin, show)
    }

    /// Show or hide the Trades card, like [`Layout::set_plugin`]; without room it takes the
    /// right part of the follow-ups.
    pub fn set_trades(&mut self, show: bool) -> bool {
        self.set_optional(Card::Trades, show)
    }

    fn set_optional(&mut self, card: Card, show: bool) -> bool {
        let (mw, mh) = self.min_frac();
        // the trades need room for the price and a small chart
        let (mw, mh) = if card == Card::Trades {
            let a = self.area.unwrap_or(egui::vec2(1600.0, 900.0));
            ((260.0 / a.x.max(1.0)).clamp(mw, 0.5), (180.0 / a.y.max(1.0)).clamp(mh, 0.5))
        } else {
            (mw, mh)
        };
        match (show, self.cards.iter().position(|p| p.card == card)) {
            (false, Some(i)) if !self.cards[i].hidden => {
                self.cards[i].hidden = true;
                self.drag = None;
                true
            }
            (true, Some(i)) if self.cards[i].hidden => {
                let at = self.cards[i].at;
                let others = self.others(card);
                let at = if others.iter().any(|o| o.overlaps(&at)) {
                    self.free_spot(card, mw, mh)
                } else {
                    at
                };
                // shown again where it was: the same card, its other keys kept
                self.cards[i].at = at;
                self.cards[i].hidden = false;
                true
            }
            (true, None) => {
                let at = self.free_spot(card, mw, mh);
                self.cards.push(Placed { card, at, hidden: false, extra: Default::default() });
                true
            }
            _ => false,
        }
    }

    /// The biggest empty space of at least `mw` × `mh` for an optional card, or else a part
    /// of its host card (that one shrinks to make room): the bottom third of the chat for
    /// the plugin card, the right 40 % of the follow-ups for the Trades.
    fn free_spot(&mut self, card: Card, mw: f32, mh: f32) -> R {
        let others = self.others(card);
        if let Some(r) = find_free(&others, mw, mh) {
            return r;
        }
        let host = if card == Card::Trades { Card::FollowUps } else { Card::Chat };
        let h = self.get(host).map(|p| p.at).unwrap_or(R::new(0.0, 0.0, 1.0, 1.0));
        // split on the side that leaves the new card its minimum and the host its own, both
        // above `R::valid`'s floor (else the layout is thrown away at the next start): the
        // usual side first, then the other; when neither fits, the usual one
        const PART: f32 = 0.02;
        let (hmw, hmh) = self.min_frac();
        let x_ok = h.w() * 0.4 >= mw.max(PART) && h.w() * 0.6 >= hmw.max(PART);
        let y_ok = h.h() / 3.0 >= mh.max(PART) && h.h() * 2.0 / 3.0 >= hmh.max(PART);
        let usual_x = if card == Card::Trades { h.w() * 0.4 >= PART } else { h.h() / 3.0 < PART };
        let across_x = if usual_x { x_ok || !y_ok } else { x_ok && !y_ok };
        if across_x {
            let cut = h.x1 - h.w() * 0.4;
            self.set(host, R::new(h.x0, h.y0, cut, h.y1));
            R::new(cut, h.y0, h.x1, h.y1)
        } else {
            let cut = h.y1 - h.h() / 3.0;
            self.set(host, R::new(h.x0, h.y0, h.x1, cut));
            R::new(h.x0, cut, h.x1, h.y1)
        }
    }

    /// Draws the cards in `ui`'s whole space and handles moving, resizing and Ctrl+click.
    /// True when the layout changed (save it).
    pub fn ui<T: CardUi>(&mut self, ui: &mut egui::Ui, inner: &mut T) -> bool {
        let area = ui.max_rect();
        if area.width() < 1.0 || area.height() < 1.0 {
            return false;
        }
        self.area = Some(area.size());
        let to_screen = |r: &R| {
            Rect::from_min_max(
                area.min + egui::vec2(r.x0 * area.width(), r.y0 * area.height()),
                area.min + egui::vec2(r.x1 * area.width(), r.y1 * area.height()),
            )
            .shrink(GAP / 2.0)
        };
        let mut edited = false;

        // Ctrl+click on a card's empty body or title strip: grow it into the empty space
        // around it. Taken from the card's own click widgets (the body one added before
        // the content), so a click that belongs to a checkbox, a button, a window or a
        // popup on top stays theirs and never grows a card as well.
        let mut grow: Option<Card> = None;

        // the cards' glass goes behind everything the cards draw
        let behind = ui.painter().add(egui::Shape::Noop);
        let mut glass = Vec::new();
        let visible: Vec<Placed> = self.cards.iter().filter(|p| !p.hidden).cloned().collect();
        for p in &visible {
            let whole = to_screen(&p.at);
            let locked = inner.card_locked(p.card);
            glass.push((whole, locked));
            let title = inner.card_title(p.card);
            ui.painter().with_clip_rect(whole).text(
                egui::pos2(whole.left() + 14.0, whole.top() + TAB_BAR / 2.0),
                Align2::LEFT_CENTER,
                title,
                FontId::proportional(14.0),
                if locked { theme::LOCKED_TEXT } else { theme::ACCENT_SOFT },
            );
            let body_click =
                ui.interact(whole, ui.make_persistent_id(("card-body", p.card)), Sense::click());
            if body_click.clicked() && ui.input(|i| i.modifiers.ctrl) {
                grow = Some(p.card);
            }
            let mut body = whole;
            body.min.y += TAB_BAR;
            let content = body.shrink2(egui::vec2(12.0, 10.0));
            if content.width() > 4.0 && content.height() > 4.0 {
                let mut cui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(("card", p.card))
                        .max_rect(content)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                cui.set_clip_rect(content.intersect(ui.clip_rect()));
                // a small card scrolls instead of cutting off its bottom; the bar stays
                // visible (the default floating bar is invisible until hovered)
                cui.spacing_mut().scroll = egui::style::ScrollStyle::thin();
                let min_body = p.card.min_body();
                let out = egui::ScrollArea::vertical()
                    .id_salt(("card-scroll", p.card))
                    .auto_shrink([false, false])
                    // (default 64: a lower body would scroll past the card's clipped bottom)
                    .min_scrolled_height(0.0)
                    .show(&mut cui, |ui| {
                        if min_body > ui.max_rect().height() {
                            ui.set_max_height(min_body);
                            ui.set_min_height(min_body);
                        }
                        inner.card_ui(ui, p.card);
                    });
                let over = out.content_size.y > out.inner_rect.height() + 0.5;
                ui.ctx().data_mut(|d| d.insert_temp(overflow_id(p.card), over));
            }
        }

        // grab zones on top of the content: title strip, edges, corners (last wins)
        let ctrl = ui.input(|i| i.modifiers.ctrl);
        let pointer = ui.ctx().pointer_interact_pos();
        let px = |d: Vec2| (d.x / area.width(), d.y / area.height());
        let (mw, mh) = self.min_frac();
        let (sx, sy) = (SNAP / area.width(), SNAP / area.height());
        for p in &visible {
            let whole = to_screen(&p.at);
            let e = EDGE;
            let c = EDGE * 2.5;
            let zones: [(&str, Rect, Kind, CursorIcon); 9] = [
                (
                    "title",
                    Rect::from_min_max(whole.min, egui::pos2(whole.right(), whole.top() + TAB_BAR)),
                    Kind::Move,
                    CursorIcon::Grab,
                ),
                (
                    "l",
                    Rect::from_x_y_ranges(whole.left() - e..=whole.left() + e, whole.y_range()),
                    Kind::Resize { l: true, r: false, t: false, b: false },
                    CursorIcon::ResizeHorizontal,
                ),
                (
                    "r",
                    Rect::from_x_y_ranges(whole.right() - e..=whole.right() + e, whole.y_range()),
                    Kind::Resize { l: false, r: true, t: false, b: false },
                    CursorIcon::ResizeHorizontal,
                ),
                (
                    "t",
                    Rect::from_x_y_ranges(whole.x_range(), whole.top() - e..=whole.top() + e),
                    Kind::Resize { l: false, r: false, t: true, b: false },
                    CursorIcon::ResizeVertical,
                ),
                (
                    "b",
                    Rect::from_x_y_ranges(whole.x_range(), whole.bottom() - e..=whole.bottom() + e),
                    Kind::Resize { l: false, r: false, t: false, b: true },
                    CursorIcon::ResizeVertical,
                ),
                (
                    "tl",
                    Rect::from_center_size(whole.left_top(), egui::vec2(c, c) * 2.0),
                    Kind::Resize { l: true, r: false, t: true, b: false },
                    CursorIcon::ResizeNwSe,
                ),
                (
                    "tr",
                    Rect::from_center_size(whole.right_top(), egui::vec2(c, c) * 2.0),
                    Kind::Resize { l: false, r: true, t: true, b: false },
                    CursorIcon::ResizeNeSw,
                ),
                (
                    "bl",
                    Rect::from_center_size(whole.left_bottom(), egui::vec2(c, c) * 2.0),
                    Kind::Resize { l: true, r: false, t: false, b: true },
                    CursorIcon::ResizeNeSw,
                ),
                (
                    "br",
                    Rect::from_center_size(whole.right_bottom(), egui::vec2(c, c) * 2.0),
                    Kind::Resize { l: false, r: true, t: false, b: true },
                    CursorIcon::ResizeNwSe,
                ),
            ];
            for (name, rect, kind, icon) in zones {
                let sense = if matches!(kind, Kind::Move) { Sense::click_and_drag() } else { Sense::drag() };
                let resp = ui.interact(rect, ui.make_persistent_id(("card-zone", p.card, name)), sense);
                if resp.hovered() && !ctrl {
                    let icon = if matches!(kind, Kind::Move) && resp.dragged() {
                        CursorIcon::Grabbing
                    } else {
                        icon
                    };
                    ui.ctx().set_cursor_icon(icon);
                }
                if matches!(kind, Kind::Move) && resp.clicked() && ctrl {
                    grow = Some(p.card);
                }
                if resp.drag_started() && !ctrl {
                    let origin = ui.input(|i| i.pointer.press_origin()).or(pointer);
                    if let Some(origin) = origin {
                        self.drag = Some(Drag { card: p.card, kind, start: p.at, origin });
                    }
                }
                let Some(d) = self.drag.filter(|d| d.card == p.card && same_kind(d.kind, kind))
                else {
                    continue;
                };
                let Some(now) = pointer else { continue };
                let (dx, dy) = px(now - d.origin);
                let others = self.others(p.card);
                match kind {
                    Kind::Move => {
                        let over = visible
                            .iter()
                            .find(|o| o.card != p.card && to_screen(&o.at).contains(now))
                            .map(|o| o.card);
                        let land = match over {
                            Some(o) => self.get(o).unwrap().at,
                            None => snap_move(place(d.start, dx, dy, &others), &others, sx, sy),
                        };
                        if resp.drag_stopped() {
                            match over {
                                Some(o) => {
                                    let mine = d.start;
                                    self.set(o, mine);
                                    self.set(p.card, land);
                                }
                                None => self.set(p.card, land),
                            }
                            self.drag = None;
                            edited = true;
                        } else {
                            // where it lands
                            let r = to_screen(&land);
                            ui.painter().rect_filled(r, ROUND, theme::ACCENT.gamma_multiply(0.18));
                            ui.painter().rect_stroke(
                                r,
                                ROUND,
                                Stroke::new(2.0, theme::ACCENT),
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                    Kind::Resize { l, r, t, b } => {
                        let next = resize(d.start, (l, r, t, b), dx, dy, &others, mw, mh, sx, sy);
                        self.set(p.card, next);
                        if resp.drag_stopped() {
                            self.drag = None;
                            edited = true;
                        }
                    }
                }
            }
        }
        if self.drag.is_some() && !ui.input(|i| i.pointer.any_down()) {
            // the drag ended somewhere we did not see (window lost the pointer)
            self.drag = None;
            edited = true;
        }
        if let Some(card) = grow
            && self.drag.is_none()
            && let Some(at) = self.get(card).map(|p| p.at)
        {
            let grown = fill(at, &self.others(card));
            if grown != at {
                self.set(card, grown);
                edited = true;
                // drawn at the old size this pass
                ui.ctx().request_repaint();
            }
        }

        let hover = ui.ctx().pointer_hover_pos();
        ui.painter().set(behind, glass_shapes(&glass, hover));
        edited
    }
}

fn same_kind(a: Kind, b: Kind) -> bool {
    match (a, b) {
        (Kind::Move, Kind::Move) => true,
        (Kind::Resize { l, r, t, b }, Kind::Resize { l: l2, r: r2, t: t2, b: b2 }) => {
            (l, r, t, b) == (l2, r2, t2, b2)
        }
        _ => false,
    }
}

/// `at` grown left, right, up and down as far as the empty space goes, still a rectangle.
pub fn fill(at: R, others: &[R]) -> R {
    let mut r = at;
    r.x0 = others
        .iter()
        .filter(|o| o.cross_y(&r) && o.x1 <= r.x0 + EPS)
        .map(|o| o.x1)
        .fold(0.0, f32::max);
    r.x1 = others
        .iter()
        .filter(|o| o.cross_y(&r) && o.x0 >= r.x1 - EPS)
        .map(|o| o.x0)
        .fold(1.0, f32::min);
    r.y0 = others
        .iter()
        .filter(|o| o.cross_x(&r) && o.y1 <= r.y0 + EPS)
        .map(|o| o.y1)
        .fold(0.0, f32::max);
    r.y1 = others
        .iter()
        .filter(|o| o.cross_x(&r) && o.y0 >= r.y1 - EPS)
        .map(|o| o.y0)
        .fold(1.0, f32::min);
    r
}

/// Where a card moved by (dx, dy) lands: right there when that spot is free, else the free
/// spot of the same size nearest to it (lined up with the other cards' edges), else as far
/// as it can slide.
pub fn place(start: R, dx: f32, dy: f32, others: &[R]) -> R {
    let (w, h) = (start.w(), start.h());
    let x = (start.x0 + dx).clamp(0.0, (1.0 - w).max(0.0));
    let y = (start.y0 + dy).clamp(0.0, (1.0 - h).max(0.0));
    let mut xs = vec![x, 0.0, 1.0 - w];
    let mut ys = vec![y, 0.0, 1.0 - h];
    for o in others {
        xs.extend([o.x1, o.x0 - w]);
        ys.extend([o.y1, o.y0 - h]);
    }
    let mut best: Option<(f32, R)> = None;
    for &cx in &xs {
        for &cy in &ys {
            let c = R::new(cx, cy, cx + w, cy + h);
            if c.x0 < -EPS || c.y0 < -EPS || c.x1 > 1.0 + EPS || c.y1 > 1.0 + EPS {
                continue;
            }
            if others.iter().any(|o| o.overlaps(&c)) {
                continue;
            }
            let d = (cx - x).hypot(cy - y);
            if best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, c));
            }
        }
    }
    best.map_or_else(|| slide(start, dx, dy, others), |(_, r)| r)
}

/// `start` moved by (dx, dy) as far as it goes without running into another card or out of
/// the area: sideways then up/down, or up/down then sideways, whichever gets closer.
pub fn slide(start: R, dx: f32, dy: f32, others: &[R]) -> R {
    let a = slide_xy(start, dx, dy, others);
    let flip = |r: R| R::new(r.y0, r.x0, r.y1, r.x1);
    let flipped: Vec<R> = others.iter().map(|o| flip(*o)).collect();
    let b = flip(slide_xy(flip(start), dy, dx, &flipped));
    let miss = |r: &R| (r.x0 - start.x0 - dx).hypot(r.y0 - start.y0 - dy);
    if miss(&b) < miss(&a) { b } else { a }
}

fn slide_xy(start: R, dx: f32, dy: f32, others: &[R]) -> R {
    // max/min, not clamp: a card a hair wider than the screen (a hand-edited
    // layout.json passes valid() within EPS) has lo > hi, where clamp panics
    let mut dx = dx.max(-start.x0).min(1.0 - start.x1);
    for o in others.iter().filter(|o| o.cross_y(&start)) {
        if dx > 0.0 && o.x0 >= start.x1 - EPS {
            dx = dx.min(o.x0 - start.x1);
        } else if dx < 0.0 && o.x1 <= start.x0 + EPS {
            dx = dx.max(o.x1 - start.x0);
        }
    }
    let r = start.shift(dx, 0.0);
    let mut dy = dy.max(-r.y0).min(1.0 - r.y1);
    for o in others.iter().filter(|o| o.cross_x(&r)) {
        if dy > 0.0 && o.y0 >= r.y1 - EPS {
            dy = dy.min(o.y0 - r.y1);
        } else if dy < 0.0 && o.y1 <= r.y0 + EPS {
            dy = dy.max(o.y1 - r.y0);
        }
    }
    r.shift(0.0, dy)
}

/// Edges a moved card may snap to: the area's sides and every other card's sides.
fn lines(others: &[R], x: bool) -> Vec<f32> {
    let mut v = vec![0.0, 1.0];
    for o in others {
        if x {
            v.extend([o.x0, o.x1]);
        } else {
            v.extend([o.y0, o.y1]);
        }
    }
    v
}

fn nearest(v: f32, lines: &[f32], within: f32) -> Option<f32> {
    lines
        .iter()
        .map(|l| l - v)
        .filter(|d| d.abs() <= within)
        .min_by(|a, b| a.abs().total_cmp(&b.abs()))
}

/// A moved card pulled onto a nearby edge, when that does not make it overlap.
fn snap_move(r: R, others: &[R], sx: f32, sy: f32) -> R {
    let ok = |c: &R| c.valid() && !others.iter().any(|o| o.overlaps(c));
    let xs = lines(others, true);
    let ys = lines(others, false);
    let mut out = r;
    let dx = [nearest(r.x0, &xs, sx), nearest(r.x1, &xs, sx)]
        .into_iter()
        .flatten()
        .min_by(|a, b| a.abs().total_cmp(&b.abs()));
    if let Some(dx) = dx
        && ok(&out.shift(dx, 0.0))
    {
        out = out.shift(dx, 0.0);
    }
    let dy = [nearest(out.y0, &ys, sy), nearest(out.y1, &ys, sy)]
        .into_iter()
        .flatten()
        .min_by(|a, b| a.abs().total_cmp(&b.abs()));
    if let Some(dy) = dy
        && ok(&out.shift(0.0, dy))
    {
        out = out.shift(0.0, dy);
    }
    out
}

/// `start` with the chosen edges dragged by (dx, dy): never smaller than `mw` × `mh`,
/// never into another card or out of the area, snapped to nearby edges.
#[allow(clippy::too_many_arguments)]
pub fn resize(
    start: R,
    (l, r, t, b): (bool, bool, bool, bool),
    dx: f32,
    dy: f32,
    others: &[R],
    mw: f32,
    mh: f32,
    sx: f32,
    sy: f32,
) -> R {
    let mut out = start;
    let xs = lines(others, true);
    let ys = lines(others, false);
    // `cur`: the edge before the drag. A card already below the minimum (the window
    // got smaller) has lo > hi: then the edge stays where it is, never out of the area.
    // `grow`: +1 for the right/bottom edge, -1 for the left/top edge. In that case the
    // edge may still move outward (the card grows), just not inward.
    let snap = |cur: f32, v: f32, lines: &[f32], s: f32, lo: f32, hi: f32, grow: f32| {
        if lo > hi {
            // `lo..hi` is empty: only outward moves, up to the free space
            let (a, b) = if grow > 0.0 { (cur, hi.max(cur)) } else { (lo.min(cur), cur) };
            return v.clamp(a, b);
        }
        let v = nearest(v, lines, s).map_or(v, |d| v + d);
        v.clamp(lo, hi)
    };
    // sideways, checked against the cards beside it
    if r {
        let hi = others
            .iter()
            .filter(|o| o.cross_y(&start) && o.x0 >= start.x1 - EPS)
            .map(|o| o.x0)
            .fold(1.0, f32::min);
        out.x1 = snap(start.x1, start.x1 + dx, &xs, sx, start.x0 + mw, hi, 1.0);
    }
    if l {
        let lo = others
            .iter()
            .filter(|o| o.cross_y(&start) && o.x1 <= start.x0 + EPS)
            .map(|o| o.x1)
            .fold(0.0, f32::max);
        out.x0 = snap(start.x0, start.x0 + dx, &xs, sx, lo, start.x1 - mw, -1.0);
    }
    // up and down, checked against the cards above and below its new width
    if b {
        let hi = others
            .iter()
            .filter(|o| o.cross_x(&out) && o.y0 >= start.y1 - EPS)
            .map(|o| o.y0)
            .fold(1.0, f32::min);
        out.y1 = snap(start.y1, start.y1 + dy, &ys, sy, start.y0 + mh, hi, 1.0);
    }
    if t {
        let lo = others
            .iter()
            .filter(|o| o.cross_x(&out) && o.y1 <= start.y0 + EPS)
            .map(|o| o.y1)
            .fold(0.0, f32::max);
        out.y0 = snap(start.y0, start.y0 + dy, &ys, sy, lo, start.y1 - mh, -1.0);
    }
    // a wider card can run into a card above or below it: then keep the old width
    if others.iter().any(|o| o.overlaps(&out)) {
        out.x0 = start.x0;
        out.x1 = start.x1;
    }
    if !out.valid() || others.iter().any(|o| o.overlaps(&out)) {
        start
    } else {
        out
    }
}

/// The biggest empty rectangle at least `mw` × `mh`, grown from the free corners next to
/// the other cards.
fn find_free(others: &[R], mw: f32, mh: f32) -> Option<R> {
    let mut xs = vec![0.0];
    let mut ys = vec![0.0];
    for o in others {
        xs.push(o.x1);
        ys.push(o.y1);
        xs.push((o.x0 - mw).max(0.0));
        ys.push((o.y0 - mh).max(0.0));
    }
    let mut best: Option<R> = None;
    for &x in &xs {
        for &y in &ys {
            let seed = R::new(x, y, x + mw, y + mh);
            if !seed.valid() || others.iter().any(|o| o.overlaps(&seed)) {
                continue;
            }
            let r = fill(seed, others);
            if best.is_none_or(|b| r.w() * r.h() > b.w() * b.h()) {
                best = Some(r);
            }
        }
    }
    best
}

/// The saved layout, or the default one when there is none or it cannot be used.
/// A layout file that cannot be used is kept aside (`layout.json.damaged-<time>`)
/// before the default replaces it. A layout from before 0.8 (docked tiles) is turned into
/// free cards on the same spots.
pub fn load(trades: bool) -> Layout {
    load_from(&path(), trades)
}

fn load_from(p: &std::path::Path, trades: bool) -> Layout {
    // as `store::load_json`: a file that cannot be read now (permissions, I/O) or
    // cannot be moved aside is not replaced by the default, which would be saved over it
    let stop = |e: &dyn std::fmt::Display| -> ! {
        eprintln!("tempus: cannot read {} ({e}); stopping so it is not overwritten", p.display());
        std::process::exit(1);
    };
    let aside = |why: &str| {
        if let Err(e) = store::keep_aside(p, why) {
            stop(&e);
        }
        default_layout_for(trades)
    };
    let text = match store::read_file(p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return default_layout_for(trades),
        // not decryptable or plain text: the file itself is damaged
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return aside(&e.to_string()),
        Err(e) => stop(&e),
    };
    let value: serde_json::Value = match serde_json::from_slice(&text) {
        Ok(v) => v,
        Err(e) => return aside(&e.to_string()),
    };
    let parsed = if value.get("version").is_some() {
        serde_json::from_value::<Layout>(value).map_err(|e| e.to_string())
    } else {
        from_tiles(&value).ok_or_else(|| "old docked layout not readable".to_owned())
    };
    // only the optional cards can be hidden: a hidden required card would never be drawn
    let parsed = parsed.map(|mut l| {
        l.show_required();
        l
    });
    // a copy that cannot be made now is owed: the next save waits for it (else the
    // cards left out were gone for good with the first move)
    if CARDS_DROPPED.replace(false) && !store::try_keep_copy(p) {
        COPY_OWED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    match parsed {
        Ok(l) if l.complete() => l,
        Ok(_) => aside("not every card is in it, or cards overlap"),
        Err(e) => aside(&e),
    }
}

/// The places of the cards in an egui_tiles layout (0.4-0.7): rows and columns split by
/// their shares; cards stacked as tabs are put under each other, the open one biggest.
fn from_tiles(v: &serde_json::Value) -> Option<Layout> {
    let tiles = v.get("tiles")?.get("tiles")?.as_object()?;
    let root = v.get("root")?.as_u64()?;
    let mut cards = Vec::new();
    fn walk(
        tiles: &serde_json::Map<String, serde_json::Value>,
        id: u64,
        r: R,
        out: &mut Vec<Placed>,
        depth: u32,
    ) -> Option<()> {
        if depth > 32 {
            return None;
        }
        let t = tiles.get(&id.to_string())?;
        if let Some(pane) = t.get("Pane") {
            let card: Card = serde_json::from_value(pane.clone()).ok()?;
            out.push(Placed { card, at: r, hidden: false, extra: Default::default() });
            return Some(());
        }
        let c = t.get("Container")?;
        if let Some(lin) = c.get("Linear") {
            let kids: Vec<u64> =
                lin.get("children")?.as_array()?.iter().filter_map(|k| k.as_u64()).collect();
            let shares = lin.get("shares").and_then(|s| s.get("shares")).and_then(|s| s.as_object());
            let share = |k: u64| {
                shares
                    .and_then(|s| s.get(&k.to_string()))
                    .and_then(|v| v.as_f64())
                    .map_or(1.0, |v| v as f32)
                    .max(0.0)
            };
            let total: f32 = kids.iter().map(|k| share(*k)).sum();
            if total <= 0.0 {
                return None;
            }
            let across = lin.get("dir").and_then(|d| d.as_str()) == Some("Horizontal");
            let mut pos = if across { r.x0 } else { r.y0 };
            let len = if across { r.w() } else { r.h() };
            for (i, k) in kids.iter().enumerate() {
                let end = if i + 1 == kids.len() {
                    if across { r.x1 } else { r.y1 }
                } else {
                    pos + len * share(*k) / total
                };
                let sub = if across { R::new(pos, r.y0, end, r.y1) } else { R::new(r.x0, pos, r.x1, end) };
                walk(tiles, *k, sub, out, depth + 1)?;
                pos = end;
            }
            return Some(());
        }
        if let Some(tabs) = c.get("Tabs").or_else(|| c.get("Grid")) {
            let mut kids: Vec<u64> =
                tabs.get("children")?.as_array()?.iter().filter_map(|k| k.as_u64()).collect();
            if kids.is_empty() {
                return Some(());
            }
            if let Some(a) = tabs.get("active").and_then(|a| a.as_u64())
                && let Some(i) = kids.iter().position(|k| *k == a)
            {
                let a = kids.remove(i);
                kids.insert(0, a);
            }
            if kids.len() == 1 {
                return walk(tiles, kids[0], r, out, depth + 1);
            }
            // the open tab keeps two thirds, the others share the rest below it
            let split = r.y0 + r.h() * 2.0 / 3.0;
            walk(tiles, kids[0], R::new(r.x0, r.y0, r.x1, split), out, depth + 1)?;
            let each = (r.y1 - split) / (kids.len() - 1) as f32;
            for (i, k) in kids[1..].iter().enumerate() {
                let y0 = split + each * i as f32;
                let y1 = if i + 2 == kids.len() { r.y1 } else { y0 + each };
                walk(tiles, *k, R::new(r.x0, y0, r.x1, y1), out, depth + 1)?;
            }
            return Some(());
        }
        None
    }
    walk(tiles, root, R::new(0.0, 0.0, 1.0, 1.0), &mut cards, 0)?;
    Some(Layout { version: 2, cards, ..Default::default() })
}

/// layout.json lost cards at load and no copy of it could be made yet (see `save`).
static COPY_OWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn save(layout: &Layout) -> std::io::Result<()> {
    if COPY_OWED.load(std::sync::atomic::Ordering::Relaxed) {
        if !store::try_keep_copy(&path()) {
            return Err(std::io::Error::other("no copy of layout.json could be kept; not saving over it yet"));
        }
        COPY_OWED.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    store::save_json(&path(), layout)
}

/// Draws one card; the dashboard implements it.
pub trait CardUi {
    fn card_ui(&mut self, ui: &mut egui::Ui, card: Card);
    fn card_title(&mut self, card: Card) -> String {
        card.title().to_owned()
    }
    /// Behind a password: drawn with a mild gold tint, so it is clear which ones are.
    fn card_locked(&self, _card: Card) -> bool {
        false
    }
}

/// The glass behind the cards: a dark see-through sheet with a thin light rim, brighter on
/// the card under the pointer, and a hairline under the title strip.
/// Cards behind a password get a warm wash over the title strip and a gold rim.
pub fn glass_shapes(rects: &[(egui::Rect, bool)], pointer: Option<egui::Pos2>) -> egui::Shape {
    let mut shapes = Vec::with_capacity(rects.len() * 4);
    for (r, locked) in rects {
        let hot = pointer.is_some_and(|p| r.contains(p));
        let edge = match (locked, hot) {
            (true, _) => theme::LOCKED_EDGE,
            (false, true) => theme::GLASS_EDGE_HOT,
            (false, false) => theme::GLASS_EDGE,
        };
        shapes.push(egui::Shape::rect_filled(*r, ROUND, theme::GLASS));
        if *locked {
            let strip = egui::Rect::from_min_max(r.min, egui::pos2(r.right(), (r.top() + TAB_BAR).min(r.bottom())));
            let cr = egui::CornerRadius { nw: ROUND as u8, ne: ROUND as u8, sw: 0, se: 0 };
            shapes.push(egui::Shape::rect_filled(strip, cr, theme::LOCKED_TINT));
        }
        shapes.push(egui::Shape::rect_stroke(
            *r,
            ROUND,
            Stroke::new(1.0, edge),
            egui::StrokeKind::Inside,
        ));
        let y = r.top() + TAB_BAR;
        if y < r.bottom() - ROUND {
            shapes.push(egui::Shape::line_segment(
                [egui::pos2(r.left() + ROUND, y), egui::pos2(r.right() - ROUND, y)],
                Stroke::new(1.0, theme::GLASS_EDGE),
            ));
        }
    }
    egui::Shape::Vec(shapes)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_default_without_trades_leaves_no_hole() {
        let l = super::default_layout_for(false);
        assert!(l.complete());
        let fu = l.cards.iter().find(|p| p.card == super::Card::FollowUps).unwrap();
        assert_eq!(fu.at.x1, 0.73);
        assert!(l.cards.iter().find(|p| p.card == super::Card::Trades).unwrap().hidden);
    }

    use super::*;

    #[test]
    fn sliding_an_over_wide_card_does_not_panic() {
        let wide = R::new(-0.0001, 0.0, 1.0001, 0.5);
        let r = slide_xy(wide, 0.2, 0.1, &[]);
        assert!(r.y0 >= 0.0 && r.y1 <= 1.0 + EPS);
    }

    #[test]
    fn resizing_a_card_below_the_minimum_never_leaves_the_area() {
        // 0.05 wide against the right side, while the minimum is now 0.09
        let start = R::new(0.95, 0.2, 1.0, 0.6);
        for dx in [-0.01, 0.0, 0.01] {
            let r = resize(start, (false, true, false, true), dx, dx, &[], 0.09, 0.5, 0.0, 0.0);
            assert!(r.valid(), "{r:?}");
            assert!(r.x1 <= 1.0 + EPS);
        }
    }

    #[test]
    fn a_card_from_a_newer_build_is_left_out_not_the_layout() {
        let dir = std::env::temp_dir().join(format!("tempus-layout-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("layout.json");
        crate::crypt::set_test_key();
        let mut v = serde_json::to_value(default_layout()).unwrap();
        let n = v["cards"].as_array().unwrap().len();
        let at = v["cards"][0]["at"].clone();
        v["cards"].as_array_mut().unwrap().push(serde_json::json!({ "card": "Clock", "at": at }));
        store::save_json(&p, &v).unwrap();
        let l = load_from(&p, true);
        assert!(l.complete());
        assert_eq!(l.cards.len(), n);
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|n| n.starts_with("layout.json.newer-")), "{names:?}");
        assert!(!names.iter().any(|n| n.contains("damaged")), "{names:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_known_card_with_a_broken_place_is_damage_not_newer() {
        let dir = std::env::temp_dir().join(format!("tempus-layout-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("layout.json");
        crate::crypt::set_test_key();
        let mut v = serde_json::to_value(default_layout()).unwrap();
        v["cards"][0]["at"] = serde_json::json!("nowhere");
        store::save_json(&p, &v).unwrap();
        assert!(load_from(&p, true).complete());
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|n| n.starts_with("layout.json.damaged-")), "{names:?}");
        assert!(!names.iter().any(|n| n.contains("newer")), "{names:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn damaged_layout_is_kept_aside() {
        let dir = std::env::temp_dir().join(format!("tempus-layout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("layout.json");
        assert!(load_from(&p, true).complete());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::write(&p, b"{ not json").unwrap();
        assert!(load_from(&p, true).complete());
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1);
        assert!(names[0].starts_with("layout.json.damaged-"), "{names:?}");
        assert_eq!(std::fs::read(dir.join(&names[0])).unwrap(), b"{ not json");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keys_of_a_newer_version_survive_a_save() {
        let mut v = serde_json::to_value(default_layout()).unwrap();
        v["theme_of_cards"] = serde_json::json!("glass");
        v["cards"][0]["collapsed"] = serde_json::json!(true);
        let l: Layout = serde_json::from_value(v).unwrap();
        let back = serde_json::to_value(&l).unwrap();
        assert_eq!(back["theme_of_cards"], "glass");
        assert_eq!(back["cards"][0]["collapsed"], true);
        assert!(back["cards"][1].get("collapsed").is_none());
    }

    #[test]
    fn default_is_complete_and_roundtrips() {
        let l = default_layout();
        assert!(l.complete());
        let s = serde_json::to_string(&l).unwrap();
        let back: Layout = serde_json::from_str(&s).unwrap();
        assert!(back.complete());
        assert_eq!(back.cards.len(), 8);
    }

    #[test]
    fn old_docked_layout_is_converted() {
        // a 0.7 docked layout: columns, Chat and the plugin card as tabs
        let old = r#"{"id":1,"root":11,"tiles":{"next_tile_id":20,"tiles":{
          "1":{"Pane":"Almanac"},"2":{"Pane":"Timer"},"3":{"Pane":"Weather"},
          "5":{"Pane":"Day"},"6":{"Pane":"FollowUps"},"8":{"Pane":"News"},
          "9":{"Pane":"Chat"},"19":{"Pane":"Vault"},
          "12":{"Container":{"Tabs":{"children":[1],"active":1}}},
          "13":{"Container":{"Tabs":{"children":[2],"active":2}}},
          "14":{"Container":{"Tabs":{"children":[3],"active":3}}},
          "15":{"Container":{"Tabs":{"children":[5],"active":5}}},
          "16":{"Container":{"Tabs":{"children":[6],"active":6}}},
          "17":{"Container":{"Tabs":{"children":[8],"active":8}}},
          "18":{"Container":{"Tabs":{"children":[9,19],"active":9}}},
          "4":{"Container":{"Linear":{"children":[12,13,14],"dir":"Vertical","shares":{"shares":{"12":0.2,"13":0.5,"14":0.3}}}}},
          "7":{"Container":{"Linear":{"children":[15,16],"dir":"Vertical","shares":{"shares":{"15":0.2,"16":0.8}}}}},
          "10":{"Container":{"Linear":{"children":[17,18],"dir":"Vertical","shares":{"shares":{"17":0.55,"18":0.45}}}}},
          "11":{"Container":{"Linear":{"children":[4,7,10],"dir":"Horizontal","shares":{"shares":{"4":0.25,"7":0.41,"10":0.34}}}}}
        }}}"#;
        let v: serde_json::Value = serde_json::from_str(old).unwrap();
        let l = from_tiles(&v).unwrap();
        assert!(l.complete());
        let fu = l.get(Card::FollowUps).unwrap().at;
        assert!((fu.x0 - 0.25).abs() < 1e-4 && (fu.y0 - 0.2).abs() < 1e-4 && fu.y1 == 1.0);
        let chat = l.get(Card::Chat).unwrap().at;
        let vault = l.get(Card::Plugin).unwrap().at;
        assert!(chat.h() > vault.h() && (chat.y1 - vault.y0).abs() < 1e-5);
    }

    #[test]
    fn shrink_leaves_space_and_ctrl_click_fills_it() {
        let l = default_layout();
        let fu = l.get(Card::FollowUps).unwrap().at;
        let others = l.others(Card::FollowUps);
        // lift the bottom of the follow-ups
        let small = resize(fu, (false, false, false, true), 0.0, -0.2, &others, 0.05, 0.05, 0.0, 0.0);
        assert!((small.y1 - (fu.y1 - 0.2)).abs() < 1e-5);
        assert_eq!(small.y0, fu.y0);
        // never smaller than the minimum
        let tiny = resize(fu, (false, false, false, true), 0.0, -1.0, &others, 0.05, 0.05, 0.0, 0.0);
        assert!((tiny.h() - 0.05).abs() < 1e-5);
        // can't grow into the day card above
        let up = resize(fu, (false, false, true, false), 0.0, -0.3, &others, 0.05, 0.05, 0.0, 0.0);
        assert_eq!(up.y0, fu.y0);
        // ctrl+click: back to the full space
        assert_eq!(fill(small, &others), fu);
    }

    #[test]
    fn fill_stays_a_rectangle_and_never_overlaps() {
        // a card in a corner with an L-shaped gap around it: grows to a rectangle
        let others = [R::new(0.5, 0.0, 1.0, 0.5)];
        let r = fill(R::new(0.0, 0.0, 0.2, 0.2), &others);
        assert_eq!(r, R::new(0.0, 0.0, 0.5, 1.0));
        assert!(!others.iter().any(|o| o.overlaps(&r)));
    }

    #[test]
    fn slide_stops_at_cards_and_edges() {
        let others = [R::new(0.5, 0.0, 1.0, 0.5)];
        let s = slide(R::new(0.0, 0.0, 0.2, 0.2), 0.6, 0.0, &others);
        assert_eq!(s, R::new(0.3, 0.0, 0.5, 0.2));
        let s = slide(R::new(0.0, 0.6, 0.2, 0.8), 0.9, 0.9, &others);
        assert_eq!(s, R::new(0.8, 0.8, 1.0, 1.0));
        // blocked sideways at the start, free after going down first
        let s = slide(R::new(0.6, 0.45, 0.8, 0.65), -0.5, 0.2, &[R::new(0.0, 0.0, 0.55, 0.5)]);
        assert!((s.x0 - 0.1).abs() < 1e-5 && (s.y0 - 0.65).abs() < 1e-5, "{s:?}");
    }

    #[test]
    fn place_pushes_out_of_the_way() {
        // chat dragged half onto the plugin card below: pushed left beside it
        let l = {
            let mut l = default_layout();
            l.set_plugin(true);
            l.cards.retain(|p| p.card != Card::Trades);
            l.set(Card::FollowUps, R::new(0.17, 0.55, 0.73, 0.6));
            l
        };
        let chat = l.get(Card::Chat).unwrap().at;
        let others = l.others(Card::Chat);
        let p = place(chat, -0.2, 0.25, &others);
        assert!(!others.iter().any(|o| o.overlaps(&p)), "{p:?}");
        assert!(p.valid());
        assert!((p.x1 - 0.73).abs() < 1e-5 && (p.y0 - 0.6).abs() < 1e-5, "{p:?}");
    }

    #[test]
    fn trades_card_is_added_to_an_old_layout() {
        // a 0.13 layout: no Trades card, follow-ups fill their row
        let mut l = default_layout();
        l.cards.retain(|p| p.card != Card::Trades);
        l.set(Card::FollowUps, R::new(0.17, 0.55, 0.73, 1.0));
        assert!(l.complete());
        assert!(l.set_trades(true));
        assert!(!l.set_trades(true));
        assert!(l.complete(), "{:?}", l.cards);
        let t = l.get(Card::Trades).unwrap().at;
        assert!((t.x1 - 0.73).abs() < 1e-5 && t.y0 == 0.55, "{t:?}");
        // hidden: its place is free; back again on the same spot
        assert!(l.set_trades(false));
        assert!(l.complete());
        assert!(l.set_trades(true));
        assert_eq!(l.get(Card::Trades).unwrap().at, t);
    }

    #[test]
    fn trades_split_the_side_that_leaves_both_cards_their_minimum() {
        let p = |card, x0, y0, x1, y1, hidden| Placed { card, at: R::new(x0, y0, x1, y1), hidden, extra: Default::default() };
        // every space is taken; the follow-ups are narrow and tall (a 40 % cut of their width
        // gave the Trades 4.8 % of the window, 77 px of 1600, under their 260 px)
        let mut l = Layout {
            cards: vec![
                p(Card::Day, 0.0, 0.0, 1.0, 0.1, false),
                p(Card::Almanac, 0.0, 0.1, 0.5, 1.0, false),
                p(Card::FollowUps, 0.5, 0.1, 0.62, 1.0, false),
                p(Card::Chat, 0.62, 0.1, 1.0, 1.0, false),
                p(Card::Trades, 0.5, 0.1, 0.62, 1.0, true),
            ],
            area: Some(egui::vec2(1600.0, 900.0)),
            ..Default::default()
        };
        assert!(l.set_trades(true));
        let t = l.get(Card::Trades).unwrap().at;
        let f = l.get(Card::FollowUps).unwrap().at;
        // across the height: as wide as the follow-ups, and the Trades tall enough
        assert!((t.w() - 0.12).abs() < 1e-5 && t.h() * 900.0 >= 180.0, "{t:?}");
        assert!(f.h() * 900.0 >= MIN, "{f:?}");
    }

    #[test]
    fn plugin_card_hides_and_comes_back_on_a_free_spot() {
        let mut l = default_layout();
        assert!(l.get(Card::Plugin).is_none(), "no plugin card until a plugin shows it");
        assert!(l.set_plugin(true));
        assert!(l.complete(), "{:?}", l.cards);
        assert!(l.set_plugin(false));
        assert!(!l.set_plugin(false));
        // something takes its place meanwhile
        let v = l.get(Card::Plugin).unwrap().at;
        let chat = l.get(Card::Chat).unwrap().at;
        l.set(Card::Chat, R::new(chat.x0, chat.y0, chat.x1, v.y1));
        assert!(l.complete());
        assert!(l.set_plugin(true));
        assert!(l.complete(), "{:?}", l.cards);
        // a layout without the card gets it
        let mut l = default_layout();
        l.cards.retain(|p| p.card != Card::Plugin);
        l.set(Card::Chat, R::new(0.73, 0.4, 1.0, 1.0));
        assert!(l.set_plugin(true));
        assert!(l.complete(), "{:?}", l.cards);
    }

    #[test]
    fn a_hidden_required_card_is_shown_again() {
        let mut l = default_layout();
        assert!(l.set_plugin(true));
        for p in l.cards.iter_mut().filter(|p| matches!(p.card, Card::Day | Card::Plugin)) {
            p.hidden = true;
        }
        let v: Layout = serde_json::from_str(&serde_json::to_string(&l).unwrap()).unwrap();
        let mut v = v;
        v.show_required();
        assert!(!v.get(Card::Day).unwrap().hidden, "a required card is always drawn");
        assert!(v.get(Card::Plugin).unwrap().hidden, "an optional one stays hidden");
        assert!(v.complete());
    }

    /// Stands in for the dashboard: one button at the top of the Day card.
    #[derive(Default)]
    struct Probe {
        button: Option<Rect>,
        clicks: usize,
    }

    impl CardUi for Probe {
        fn card_ui(&mut self, ui: &mut egui::Ui, card: Card) {
            if card == Card::Day {
                let r = ui.button("tick");
                self.button = Some(r.rect);
                if r.clicked() {
                    self.clicks += 1;
                }
            }
        }
    }

    /// One pass of `lay.ui` over a 1600×900 screen; true when the layout changed.
    fn pass(
        ctx: &egui::Context,
        lay: &mut Layout,
        probe: &mut Probe,
        events: Vec<egui::Event>,
        cover: Option<Pos2>,
    ) -> bool {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1600.0, 900.0))),
            events: [vec![egui::Event::ModifiersChanged(egui::Modifiers::CTRL)], events].concat(),
            ..Default::default()
        };
        let mut edited = false;
        let mut out = ctx.run_ui(input, |ui| {
            edited |= lay.ui(ui, probe);
            if let Some(at) = cover {
                // a popup or window over the card
                egui::Area::new(egui::Id::unique("cover"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(at - egui::vec2(50.0, 50.0))
                    .show(ui.ctx(), |ui| {
                        ui.set_min_size(egui::vec2(100.0, 100.0));
                    });
            }
        });
        // no renderer here: drop the font atlas upload on purpose (egui panics on unhandled deltas)
        out.textures_delta.clear();
        edited
    }

    /// Ctrl+click at `at`: true when a card grew.
    fn ctrl_click(ctx: &egui::Context, lay: &mut Layout, probe: &mut Probe, at: Pos2, cover: bool) -> bool {
        let cover = cover.then_some(at);
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::CTRL,
        };
        let mut grew = false;
        grew |= pass(ctx, lay, probe, vec![egui::Event::PointerMoved(at)], cover);
        grew |= pass(ctx, lay, probe, vec![], cover);
        grew |= pass(ctx, lay, probe, vec![button(true)], cover);
        grew |= pass(ctx, lay, probe, vec![button(false)], cover);
        grew |= pass(ctx, lay, probe, vec![], cover);
        grew
    }

    #[test]
    fn ctrl_click_fills_only_on_the_card_itself() {
        let ctx = egui::Context::default();
        let mut lay = default_layout();
        // leave a gap under the Day card
        let day = lay.get(Card::Day).unwrap().at;
        let small = R::new(day.x0, day.y0, day.x1, day.y1 - 0.2);
        lay.set(Card::Day, small);
        let mut probe = Probe::default();
        let _ = pass(&ctx, &mut lay, &mut probe, vec![], None);
        let btn = probe.button.expect("the Day card drew its button");

        // on the button: the button gets the click, the card does not grow
        assert!(!ctrl_click(&ctx, &mut lay, &mut probe, btn.center(), false));
        assert_eq!(probe.clicks, 1);
        assert_eq!(lay.get(Card::Day).unwrap().at, small);

        // empty card body, but under a popup: neither
        let empty = egui::pos2(day.x1 * 1600.0 - 40.0, (day.y1 - 0.2) * 900.0 - 30.0);
        assert!(!ctrl_click(&ctx, &mut lay, &mut probe, empty, true));
        assert_eq!(lay.get(Card::Day).unwrap().at, small);

        // empty card body: grows back into the gap
        assert!(ctrl_click(&ctx, &mut lay, &mut probe, empty, false));
        assert_eq!(lay.get(Card::Day).unwrap().at, day);
        assert_eq!(probe.clicks, 1);
    }
}
