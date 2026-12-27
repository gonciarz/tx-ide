//! The water's surface: ripples, food pellets and the wake the fish leave. Positions are in
//! pixels relative to the pond's area; ripples and pellets are drawn as glyph cells over it.

use std::f32::consts::{FRAC_PI_8, PI, TAU};
use std::iter::once;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use tx_client::palette::palette;
use tx_home_backdrop::{dim, is_text};

/// Pixels per second a ripple's ring grows.
const RIPPLE_SPEED: f32 = 9.0;
const PELLET_LIFETIME: f32 = 12.0;
const WAKE_DECAY: f32 = 0.98;

const RIPPLE_LIGHT: Color = Color::Rgb(112, 130, 196);
const PELLET: Color = Color::Rgb(222, 158, 82);

pub struct Ripple {
    pub centre: (f32, f32),
    pub born: f64,
    pub strength: f32,
}

pub struct Pellet {
    pub position: (f32, f32),
    pub born: f64,
}

/// The cell over pixel `point`, unless it is outside `area` or one of home's text cells.
fn surface_cell(area: Rect, text: &Buffer, point: (f32, f32)) -> Option<(u16, u16)> {
    let (x, y) = (point.0.floor(), (point.1 / 2.0).floor());
    if x < 0.0 || y < 0.0 || x >= f32::from(area.width) || y >= f32::from(area.height) {
        return None;
    }
    let cell = (area.x + x as u16, area.y + y as u16);
    (!is_text(&text[cell])).then_some(cell)
}

/// The glyph along a ring's tangent at `angle` around its centre (y grows downwards).
fn tangent(angle: f32) -> char {
    let direction = (angle + PI / 2.0).rem_euclid(PI);
    match direction {
        direction if direction < FRAC_PI_8 => '-',
        direction if direction < 3.0 * FRAC_PI_8 => '\\',
        direction if direction < 5.0 * FRAC_PI_8 => '|',
        direction if direction < 7.0 * FRAC_PI_8 => '/',
        _ => '-',
    }
}

impl Ripple {
    /// A weak ring dies small: a ring repaints its whole circumference every frame.
    fn lifetime(&self) -> f32 {
        0.6 + 2.6 * self.strength
    }

    pub fn alive(&self, now: f64) -> bool {
        ((now - self.born) as f32) < self.lifetime()
    }

    pub fn draw(&self, now: f64, area: Rect, text: &Buffer, buffer: &mut Buffer) {
        let age = (now - self.born) as f32;
        let radius = RIPPLE_SPEED * age;
        let brightness = (0.4 + 0.6 * self.strength) * (1.0 - age / self.lifetime());
        let color = palette(dim(RIPPLE_LIGHT, brightness));
        // About one sample per pixel of circumference.
        let samples = (TAU * radius).ceil().max(8.0) as usize;
        for sample in 0..samples {
            let angle = TAU * sample as f32 / samples as f32;
            let point = (
                self.centre.0 + radius * angle.cos(),
                self.centre.1 + radius * angle.sin(),
            );
            if let Some(cell) = surface_cell(area, text, point) {
                buffer[cell].set_char(tangent(angle)).set_fg(color);
            }
        }
    }
}

impl Pellet {
    pub fn alive(&self, now: f64) -> bool {
        ((now - self.born) as f32) < PELLET_LIFETIME
    }

    /// Darkens as it sinks.
    pub fn draw(&self, now: f64, area: Rect, text: &Buffer, buffer: &mut Buffer) {
        if let Some(cell) = surface_cell(area, text, self.position) {
            let sunk = (now - self.born) as f32 / PELLET_LIFETIME;
            buffer[cell]
                .set_char('·')
                .set_fg(palette(dim(PELLET, 1.0 - 0.7 * sunk)));
        }
    }
}

/// Energy per pixel, deposited by the fish and spreading out as it fades.
#[derive(Default)]
pub struct Wake {
    width: usize,
    height: usize,
    energy: Vec<f32>,
    /// The next step's energy, kept to avoid allocating every step.
    scratch: Vec<f32>,
    /// A row without energy: what lies above the top row and below the bottom one.
    still: Vec<f32>,
}

impl Wake {
    /// `width` by `height` pixels.
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            energy: vec![0.0; width * height],
            scratch: vec![0.0; width * height],
            still: vec![0.0; width],
        }
    }

    pub fn deposit(&mut self, point: (f32, f32), amount: f32) {
        let (x, y) = (point.0.floor(), point.1.floor());
        if x >= 0.0 && y >= 0.0 && (x as usize) < self.width && (y as usize) < self.height {
            self.energy[y as usize * self.width + x as usize] += amount;
        }
    }

    pub fn energy(&self, x: usize, y: usize) -> f32 {
        self.energy[y * self.width + x]
    }

    /// A 4-neighbour blur and a decay.
    pub fn step(&mut self) {
        // `max`: a wake without width has no rows either, and chunks cannot be empty.
        let width = self.width.max(1);
        let rows = self.energy.chunks_exact(width);
        let above = once(&self.still[..]).chain(rows.clone());
        let below = rows.clone().skip(1).chain(once(&self.still[..]));
        let next = self.scratch.chunks_exact_mut(width);
        for (((next, row), up), down) in next.zip(rows).zip(above).zip(below) {
            blur_row(next, up, row, down);
        }
        std::mem::swap(&mut self.energy, &mut self.scratch);
    }
}

/// The next energies of `row`, which lies between `up` and `down`. The ends are apart so that the
/// loop over the inside has no branches and vectorises.
fn blur_row(next: &mut [f32], up: &[f32], row: &[f32], down: &[f32]) {
    let blurred = |here: f32, left: f32, right: f32, up: f32, down: f32| {
        WAKE_DECAY * (here + left + right + up + down) / 5.0
    };
    let last = row.len() - 1;
    let second = row.get(1).copied().unwrap_or(0.0);
    next[0] = blurred(row[0], 0.0, second, up[0], down[0]);
    let inside = next[1..].iter_mut().zip(row.windows(3));
    for (((next, around), up), down) in inside.zip(&up[1..]).zip(&down[1..]) {
        *next = blurred(around[1], around[0], around[2], *up, *down);
    }
    if last > 0 {
        next[last] = blurred(row[last], row[last - 1], 0.0, up[last], down[last]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ripple_glyphs_follow_the_ring() {
        assert_eq!(tangent(0.0), '|');
        assert_eq!(tangent(PI / 2.0), '-');
        assert_eq!(tangent(PI / 4.0), '/');
        assert_eq!(tangent(-PI / 4.0), '\\');
    }

    #[test]
    fn a_wake_keeps_half_its_energy_for_half_a_second() {
        let mut wake = Wake::new(41, 41);
        wake.deposit((20.5, 20.5), 1.0);
        for _ in 0..30 {
            wake.step();
        }
        let left: f32 = wake.energy.iter().sum();
        assert!(left > 0.5, "{left}");
    }

    /// The blur as first written, pixel by pixel.
    fn original_step(width: usize, energy: &[f32]) -> Vec<f32> {
        (0..energy.len())
            .map(|index| {
                let x = index % width;
                let left = if x > 0 { energy[index - 1] } else { 0.0 };
                let right = if x + 1 < width {
                    energy[index + 1]
                } else {
                    0.0
                };
                let up = index.checked_sub(width).map_or(0.0, |above| energy[above]);
                let down = energy.get(index + width).copied().unwrap_or(0.0);
                WAKE_DECAY * (energy[index] + left + right + up + down) / 5.0
            })
            .collect()
    }

    #[test]
    fn a_step_keeps_the_original_energies_bit_for_bit() {
        let bits = |energy: &[f32]| {
            energy
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        };
        let mut random = fastrand::Rng::with_seed(7);
        let sizes = [
            (0, 0),
            (0, 3),
            (3, 0),
            (1, 1),
            (1, 7),
            (7, 1),
            (2, 2),
            (3, 3),
            (7, 5),
            (81, 47),
        ];
        for (width, height) in sizes {
            let mut wake = Wake::new(width, height);
            wake.energy.fill_with(|| random.f32());
            for _ in 0..5 {
                let expected = original_step(width, &wake.energy);
                wake.step();
                assert_eq!(bits(&wake.energy), bits(&expected), "{width}x{height}");
            }
        }
    }

    #[test]
    fn the_wake_spreads_and_fades() {
        let mut wake = Wake::new(5, 5);
        wake.deposit((2.5, 2.5), 1.0);
        wake.step();
        assert!(wake.energy(2, 1) > 0.0);
        assert!(wake.energy(2, 2) < 1.0);
        for _ in 0..100 {
            wake.step();
        }
        assert!(wake.energy(2, 2) < 0.001);
    }
}
