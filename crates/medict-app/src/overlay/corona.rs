//! A small polar texture for the microphone. Only new spectrum frames advance it.
use std::f32::consts::TAU;
use std::sync::LazyLock;

const SIDE: usize = 104;
const RAYS: usize = 512;
const BANDS: usize = 16;

// Cache the polar coordinates. The outward bend makes the tips curl away
// from the base without rotating the frequency bands around the microphone.
static POLAR: LazyLock<Vec<(usize, usize, f32)>> = LazyLock::new(|| {
    let mut points = Vec::new();
    for i in 0..SIDE * SIDE {
        let x = (i % SIDE) as f32 + 0.5 - SIDE as f32 / 2.0;
        let y = (i / SIDE) as f32 + 0.5 - SIDE as f32 / 2.0;
        let distance = x.hypot(y) - 20.0;
        if (-1.0..32.0).contains(&distance) {
            let angle = y.atan2(x);
            let curl = distance * distance * 0.00038 * (angle * 3.0).cos();
            let ray = ((angle + curl) / TAU + 1.0) * RAYS as f32;
            points.push((i, ray as usize % RAYS, distance.max(0.0)));
        }
    }
    points
});

#[derive(Default)]
pub struct Corona {
    bands: [f32; BANDS],
    phase: f32,
}

impl Corona {
    /// One 32 ms frame. Fast attack and slower decay let peaks trail the voice.
    pub fn update(&mut self, spectrum: &[f32]) {
        for (i, old) in self.bands.iter_mut().enumerate() {
            let input = spectrum
                .get(i)
                .copied()
                .filter(|x| x.is_finite())
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            *old += (input - *old) * if input > *old { 0.65 } else { 0.24 };
        }
        self.phase = (self.phase + 0.14) % TAU;
    }

    pub fn image(&self) -> slint::Image {
        let side = SIDE as u32;
        let mut frame = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(side, side);
        self.render(frame.make_mut_bytes());
        slint::Image::from_rgba8(frame)
    }

    fn render(&self, rgba: &mut [u8]) {
        // Spread adjacent FFT bins around the ring so a vowel does not light
        // just one quadrant. Interpolate between their peaks.
        let mut rays = [(0.0, 0.0); RAYS];
        let energy = (self.bands.iter().sum::<f32>() / BANDS as f32).sqrt();
        for (i, ray) in rays.iter_mut().enumerate() {
            let angle = i as f32 * TAU / RAYS as f32;
            let sector = i as f32 * BANDS as f32 / RAYS as f32;
            let band = |n: usize| self.bands[(n * 7) % BANDS];
            let n = sector as usize;
            let t = 0.5 - 0.5 * (sector.fract() * TAU * 0.5).cos();
            let peak = band(n) * (1.0 - t) + band(n + 1) * t;
            let wave = (angle * 9.0 + self.phase * 2.0).sin();
            let strand = (angle * 23.0 - self.phase * 3.0 + wave * 2.0).sin();
            let flame = peak.sqrt() * (0.72 + 0.18 * wave + 0.10 * strand);
            *ray = (2.0 + 4.0 * energy + 22.0 * flame, strand);
        }
        for &(index, ray, distance) in POLAR.iter() {
            let (height, strand) = rays[ray];
            let rim = (1.0 - distance / 4.0).max(0.0);
            let glow = (1.0 - distance / (11.0 + height)).max(0.0);
            let edge = (1.0 - (distance - height).abs() / 2.0).max(0.0);
            let body = (1.0 - distance / height).max(0.0);
            let heat = (rim * 0.65 + body * 0.55 + edge * 0.35).min(1.0);
            let fade = ((32.0 - distance) / 6.0).min(1.0);
            let alpha =
                (glow * glow * 0.8 + rim + body * (0.6 + 0.22 * strand) + edge * 0.42 * energy)
                    .min(1.0);
            rgba[index * 4..index * 4 + 4].copy_from_slice(&[
                255,
                (29.0 + 150.0 * heat) as u8,
                (26.0 + 61.0 * rim) as u8,
                (255.0 * alpha * fade) as u8,
            ]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn energy_and_frequency_change_the_glow_without_clipping() {
        let frame = |bands: &[f32]| {
            let mut corona = Corona::default();
            corona.update(bands);
            let mut pixels = vec![0; SIDE * SIDE * 4];
            corona.render(&mut pixels);
            pixels
        };
        let silent = frame(&[]);
        let low = frame(&[1.0]);
        let high = frame(&[0.0, 0.0, 1.0]);
        let energy = |image: &[u8]| {
            image
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| u32::from(p[3]))
                .sum::<u32>()
        };
        assert_ne!(low, high);
        assert!(energy(&low) > energy(&silent));
        let full = frame(&[1.0; BANDS]);
        assert!(energy(&full) > energy(&low));
        for (i, pixel) in full.as_chunks::<4>().0.iter().enumerate() {
            if [0, SIDE - 1].contains(&(i % SIDE)) || [0, SIDE - 1].contains(&(i / SIDE)) {
                assert_eq!(pixel[3], 0);
            }
        }
    }
}
