//! The overlay's icons, painted as shapes: egui's bundled fonts have no
//! camera symbols. Coordinates are on a 24-unit grid, like Material icons.

use egui::{Color32, Painter, Pos2, Rect, Stroke, Vec2, vec2};
use std::f32::consts::TAU;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Monitor,
    Wifi,
    Flip,
    Bolt,
    Rotate,
    Zoom,
    Close,
}

/// Paints `icon` centred on `c`, `size` points across. `cut` is the colour
/// of details inside filled areas.
pub fn paint(p: &Painter, icon: Icon, c: Pos2, size: f32, color: Color32, cut: Color32) {
    let k = size / 24.0;
    let at = |x: f32, y: f32| c + vec2(x - 12.0, y - 12.0) * k;
    let stroke = Stroke::new(2.0 * k, color);
    let line = |a: (f32, f32), b: (f32, f32), s: Stroke| {
        p.line_segment([at(a.0, a.1), at(b.0, b.1)], s);
    };
    let poly = |pts: &[(f32, f32)], fill: Color32| {
        let pts = pts.iter().map(|&(x, y)| at(x, y)).collect();
        p.add(egui::Shape::convex_polygon(pts, fill, Stroke::NONE));
    };
    // Angles in turns, clockwise from 3 o'clock.
    let arc = |cx: f32, cy: f32, r: f32, from: f32, to: f32| {
        let pts = (0..=16)
            .map(|i| {
                let a = (from + (to - from) * i as f32 / 16.0) * TAU;
                at(cx + r * a.cos(), cy + r * a.sin())
            })
            .collect();
        p.add(egui::Shape::line(pts, stroke));
    };
    match icon {
        Icon::Monitor => {
            let screen = Rect::from_min_max(at(2.5, 4.0), at(21.5, 16.5));
            p.rect_stroke(screen, 1.5 * k, stroke, egui::StrokeKind::Middle);
            line((12.0, 16.5), (12.0, 20.5), stroke);
            line((8.0, 20.5), (16.0, 20.5), stroke);
        }
        Icon::Wifi => {
            p.circle_filled(at(12.0, 19.0), 2.0 * k, color);
            for r in [6.0, 10.0, 14.0] {
                arc(12.0, 19.0, r, 0.64, 0.86);
            }
        }
        Icon::Flip => {
            p.rect_filled(Rect::from_min_max(at(2.0, 5.5), at(22.0, 20.5)), 2.5 * k, color);
            poly(&[(9.0, 3.0), (15.0, 3.0), (17.0, 6.0), (7.0, 6.0)], color);
            line((7.5, 13.0), (16.5, 13.0), Stroke::new(1.8 * k, cut));
            poly(&[(5.0, 13.0), (9.0, 9.5), (9.0, 16.5)], cut);
            poly(&[(19.0, 13.0), (15.0, 16.5), (15.0, 9.5)], cut);
        }
        Icon::Bolt => {
            // Overlapping convex pieces of the (concave) bolt.
            poly(&[(7.0, 2.0), (17.0, 2.0), (13.0, 10.2), (7.0, 10.2)], color);
            poly(&[(7.0, 10.0), (17.0, 10.0), (15.25, 13.0), (7.0, 13.0)], color);
            poly(&[(10.0, 12.6), (15.5, 12.6), (10.0, 22.0)], color);
        }
        Icon::Rotate => {
            // Two half-circle arrows chasing each other.
            for start in [0.02, 0.52] {
                arc(12.0, 12.0, 7.5, start, start + 0.37);
                let a = (start + 0.37) * TAU;
                let tip = vec2(a.cos(), a.sin());
                let tangent = Vec2::new(-tip.y, tip.x);
                let base = tip * 7.5;
                let pts = [base + tangent * 4.6, base + tip * 3.6, base - tip * 3.6];
                poly(&pts.map(|v| (12.0 + v.x, 12.0 + v.y)), color);
            }
        }
        Icon::Zoom => {
            p.circle_stroke(at(9.5, 9.5), 6.5 * k, stroke);
            line((14.3, 14.3), (20.5, 20.5), Stroke::new(2.6 * k, color));
            line((6.8, 9.5), (12.2, 9.5), stroke);
            line((9.5, 6.8), (9.5, 12.2), stroke);
        }
        Icon::Close => {
            line((6.0, 6.0), (18.0, 18.0), stroke);
            line((18.0, 6.0), (6.0, 18.0), stroke);
        }
    }
}
