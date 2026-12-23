// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! A plugin adds one private card and one private page to the dashboard.
//!
//! The library knows nothing about what a plugin does: it draws the card in the layout,
//! puts a button for the page in the top bar, calls the hooks below, and hides and locks
//! the plugin in streamer mode. A program that wants one builds its own binary on this
//! library and gives [`crate::run_cli`] a [`Factory`]; the stock `tempus` binary has none.

#![forbid(unsafe_code)]

use eframe::egui;

/// Makes the plugin, once, inside the dashboard process (the notes never make one).
pub type Factory = fn() -> Box<dyn Plugin>;

/// One card and one page. All hooks are called from the UI thread; every default does
/// nothing, so a plugin only fills in what it has.
pub trait Plugin {
    /// Short name: the card title when it is not unlocked, and its row in Settings.
    fn name(&self) -> String;

    /// The title shown on the card (a plugin can put its state in it).
    fn card_title(&self) -> String {
        self.name()
    }

    /// The card's body.
    fn card_ui(&mut self, ui: &mut egui::Ui);

    /// The label of the top-bar button that opens the page; `None` = no page.
    fn page_label(&self) -> Option<String> {
        None
    }

    /// The page, drawn inside the glass frame of the page area.
    fn page_ui(&mut self, _ui: &mut egui::Ui) {}

    /// A collapsing section in Settings: its heading, `None` = no section.
    fn settings_heading(&self) -> Option<String> {
        None
    }

    /// The body of that section. The plugin keeps its own settings.
    fn settings_ui(&mut self, _ui: &mut egui::Ui) {}

    /// Every frame, also while the window is minimised. `lock_minutes` = the lock time
    /// from Settings.
    fn tick(&mut self, _ctx: &egui::Context, _lock_minutes: u32) {}

    /// Lock now (streamer mode switched on). Called every frame while it is on.
    fn lock(&mut self, _ctx: &egui::Context) {}

    /// Extra windows (prompts) drawn on top of the dashboard, every frame.
    fn windows(&mut self, _ctx: &egui::Context) {}

    /// Once, at the start, before any other hook.
    fn on_start(&mut self) {}

    /// Unsaved changes? (they keep the dashboard from closing before they are saved)
    fn has_unsaved(&self) -> bool {
        false
    }

    /// Try to save what failed to save. False = still not saved.
    fn retry_save(&mut self) -> bool {
        true
    }

    /// An entry still open in an editor is kept (closing, or a stop signal).
    fn keep_open_draft(&mut self) {}

    /// Wipe what the plugin copied to the clipboard (closing).
    fn wipe_clipboard(&mut self, _ctx: &egui::Context) {}

    /// A message for the status line, if there is one. `private` = streamer mode: say
    /// nothing that shows what the plugin holds.
    fn message(&mut self, _private: bool) -> Option<String> {
        None
    }
}
