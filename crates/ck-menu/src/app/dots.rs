//! Draws the dots in front of the module names.
//!
//! What a shape leaves out is transparent, so the same picture fits a light menu, a
//! dark one and a selected row. Every edge that isn't round lies on a whole point,
//! which keeps it sharp at one pixel per point as well as at two. At a scale between
//! them, it is smoothed like a round one.

use crate::model::DotColor;

/// The dot is ten points wide on every system. Only the empty margin differs.
const RADIUS: f64 = 5.0;
/// Points tried per pixel and axis, to smooth the round edges.
const SAMPLES: u32 = 8;

type Rgb = [u8; 3];
const GREEN: Rgb = [31, 157, 69];
const YELLOW: Rgb = [245, 185, 0];
/// Yellow alone would fade into a white menu.
const YELLOW_RIM: Rgb = [176, 122, 0];
const RED: Rgb = [229, 53, 43];
const GREY: Rgb = [138, 138, 138];

/// The ink at a point given in points from the center. `y` grows downwards.
fn ink(color: DotColor, x: f64, y: f64) -> Option<Rgb> {
    let distance = x.hypot(y);
    if distance > RADIUS {
        return None;
    }
    match color {
        DotColor::Green => Some(GREEN),
        // Only the left half is filled.
        DotColor::Yellow if distance > RADIUS - 1.0 => Some(YELLOW_RIM),
        DotColor::Yellow => (x < 0.0).then_some(YELLOW),
        // An exclamation mark is cut out.
        DotColor::Red => {
            let mark = (-3.0..1.0).contains(&y) || (2.0..3.0).contains(&y);
            (x.abs() >= 1.0 || !mark).then_some(RED)
        }
        DotColor::Grey => (distance > RADIUS - 1.5).then_some(GREY),
    }
}

/// A square picture as RGBA pixels: `points` wide, drawn with `side` pixels.
pub(super) fn rgba(color: DotColor, points: u32, side: u32) -> Vec<u8> {
    let scale = f64::from(side) / f64::from(points);
    let position = |pixel: u32, sample: u32| {
        let pixels = f64::from(pixel) + (f64::from(sample) + 0.5) / f64::from(SAMPLES);
        pixels / scale - f64::from(points) / 2.0
    };
    let mut pixels = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..side {
        for x in 0..side {
            let mut sum = [0; 3];
            let mut covered = 0;
            for sample in 0..SAMPLES * SAMPLES {
                let x = position(x, sample % SAMPLES);
                let y = position(y, sample / SAMPLES);
                if let Some(ink) = ink(color, x, y) {
                    covered += 1;
                    for (sum, part) in sum.iter_mut().zip(ink) {
                        *sum += u32::from(part);
                    }
                }
            }
            pixels.extend(sum.map(|sum| (sum / covered.max(1)) as u8));
            pixels.push((covered * 255 / (SAMPLES * SAMPLES)) as u8);
        }
    }
    pixels
}
