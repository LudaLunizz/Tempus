// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Weather icons drawn with the painter (the bundled fonts lack most weather symbols).

#![forbid(unsafe_code)]

use crate::feeds::Sky;
use crate::theme;
use eframe::egui::{self, Color32, Pos2, Sense, Shape, Stroke, Vec2};

const SUN: Color32 = Color32::from_rgb(250, 200, 70);
const MOON: Color32 = Color32::from_rgb(220, 225, 240);
const CLOUD: Color32 = Color32::from_rgb(190, 197, 212);
const CLOUD_DARK: Color32 = Color32::from_rgb(140, 147, 165);
const RAIN: Color32 = Color32::from_rgb(110, 168, 255);

/// Draw a weather icon in a `size` square.
pub fn weather(
    ui: &mut egui::Ui,
    sky: Sky,
    is_day: bool,
    size: f32,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter_at(rect.expand(2.0));
    let s = size;
    let c = rect.center();
    let at = |x: f32, y: f32| c + Vec2::new(x * s, y * s);
    let w = (s * 0.06).max(1.2);

    let sun = |center: Pos2, r: f32| {
        p.circle_filled(center, r, SUN);
        for k in 0..8 {
            let a = k as f32 * std::f32::consts::TAU / 8.0;
            let d = Vec2::angled(a);
            p.line_segment(
                [center + d * r * 1.35, center + d * r * 1.8],
                Stroke::new(w, SUN),
            );
        }
    };
    let moon = |center: Pos2, r: f32| {
        p.circle_filled(center, r, MOON);
        p.circle_filled(center + Vec2::new(r * 0.45, -r * 0.3), r * 0.85, theme::CARD_SOLID);
    };
    let cloud = |dy: f32, col: Color32| {
        p.circle_filled(at(-0.17, 0.08 + dy), s * 0.15, col);
        p.circle_filled(at(0.02, -0.02 + dy), s * 0.2, col);
        p.circle_filled(at(0.2, 0.09 + dy), s * 0.13, col);
        p.rect_filled(
            egui::Rect::from_min_max(at(-0.17, 0.08 + dy), at(0.2, 0.22 + dy)),
            0.0,
            col,
        );
    };
    let sky_body = |big: bool| {
        if is_day {
            sun(
                if big { c } else { at(-0.15, -0.15) },
                s * if big { 0.2 } else { 0.14 },
            );
        } else {
            moon(
                if big { c } else { at(-0.15, -0.15) },
                s * if big { 0.24 } else { 0.17 },
            );
        }
    };
    match sky {
        Sky::Clear => sky_body(true),
        Sky::FewClouds => {
            sky_body(false);
            cloud(0.12, CLOUD);
        }
        Sky::Cloudy => cloud(0.0, CLOUD),
        Sky::Fog => {
            for (k, y) in [-0.15f32, 0.0, 0.15].iter().enumerate() {
                let x = if k == 1 { 0.05 } else { 0.0 };
                p.line_segment(
                    [at(-0.32 + x, *y), at(0.3 + x, *y)],
                    Stroke::new(w * 1.3, CLOUD),
                );
            }
        }
        Sky::Drizzle | Sky::Rain => {
            cloud(-0.12, CLOUD_DARK);
            let n = if sky == Sky::Rain { 3 } else { 2 };
            for k in 0..n {
                let x = -0.15 + k as f32 * 0.3 / (n - 1).max(1) as f32;
                p.line_segment(
                    [at(x + 0.04, 0.2), at(x - 0.03, 0.36)],
                    Stroke::new(w * 1.2, RAIN),
                );
            }
        }
        Sky::Snow => {
            cloud(-0.12, CLOUD);
            for x in [-0.14f32, 0.0, 0.14] {
                let y = if x == 0.0 { 0.33 } else { 0.25 };
                p.circle_filled(at(x, y), s * 0.045, Color32::WHITE);
            }
        }
        Sky::Thunder => {
            cloud(-0.12, CLOUD_DARK);
            p.add(Shape::line(
                vec![
                    at(0.03, 0.12),
                    at(-0.07, 0.27),
                    at(0.04, 0.27),
                    at(-0.06, 0.42),
                ],
                Stroke::new(w * 1.3, SUN),
            ));
        }
        Sky::Unknown => {
            p.circle_stroke(c, s * 0.2, Stroke::new(w, theme::MUTED));
        }
    }
    resp
}
