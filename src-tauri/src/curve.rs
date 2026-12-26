//! The speed of a transfer at every point of its way, as both windows draw it. It is noted while the
//! files are copied, whichever window is open.

use std::sync::{Mutex, MutexGuard};

/// The speed curve has a value for every so much of the way.
const CURVE_STEP: f32 = 0.004;
/// Share of the box it uses at the highest speed.
const CURVE_HEIGHT: f32 = 0.6;

pub fn read(curve: &Mutex<Curve>) -> MutexGuard<'_, Curve> {
    curve.lock().unwrap_or_else(|e| e.into_inner())
}

/// The speed at every point of the way.
#[derive(Default)]
pub struct Curve {
    /// Share of the bytes from 0 to 1, and bytes per second there.
    points: Vec<(f32, f32)>,
    pub peak: f32,
}

impl Curve {
    pub fn add(&mut self, share: f32, speed: f32) {
        self.peak = self.peak.max(speed);
        let before = self.points.len().checked_sub(2).map(|i| self.points[i].0);
        match self.points.last_mut() {
            Some(last) if share < last.0 => {} // a retry begins earlier; its files are not in order
            // The last point moves along until it is far enough from the one before.
            Some(last) if before.is_some_and(|before| share - before < CURVE_STEP) => {
                *last = (share, last.1 * 0.7 + speed * 0.3);
            }
            _ => self.points.push((share, speed)),
        }
    }

    /// Goes on to where the transfer stands: the last files are quicker than the updates.
    pub fn finish(&mut self, share: f32) -> bool {
        let last = self.points.last().copied().filter(|last| last.0 < share);
        self.points.extend(last.map(|last| (share, last.1)));
        last.is_some()
    }

    /// In pixels, in the lower part of the box: the texts are above it. `mirrored` starts on the right.
    pub fn outline(&self, (width, height): (f32, f32), closed: bool, mirrored: bool, corner: f32) -> String {
        let (Some(first), Some(last)) = (self.points.first(), self.points.last()) else { return String::new() };
        if self.points.len() < 2 {
            return String::new();
        }
        let highest = self.points.iter().map(|point| point.1).fold(50.0 * 1_048_576.0, f32::max);
        let x = |share: f32| if mirrored { width - share * width } else { share * width };
        let rise = |speed: f32| speed / highest * height * CURVE_HEIGHT;
        let mut outline = String::new();
        for (i, &(share, speed)) in self.points.iter().enumerate() {
            let letter = if i == 0 { 'M' } else { 'L' };
            outline += &format!("{letter}{:.1} {:.1} ", x(share), height - rise(speed));
        }
        if closed {
            // Down, back along the lower edge and up again, around the corners of the box.
            let inwards = if mirrored { -1.0 } else { 1.0 };
            let bend = |share: f32, speed| (corner - share * width).min(rise(speed)).clamp(0.0, last.0 * width / 2.0);
            let (front, behind) = (bend(1.0 - last.0, last.1), bend(first.0, first.1));
            let (end, start) = (x(last.0), x(first.0));
            outline += &format!("L{end:.1} {:.1} Q{end:.1} {height:.1} {:.1} {height:.1} ", height - front, end - inwards * front);
            outline += &format!("L{:.1} {height:.1} Q{start:.1} {height:.1} {start:.1} {:.1} Z", start + inwards * behind, height - behind);
        }
        outline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_speed_curve_goes_as_far_as_the_transfer() {
        let mut curve = Curve::default();
        assert_eq!(curve.outline((200.0, 100.0), true, false, 14.0), "");
        curve.add(0.0, 0.0);
        curve.add(0.5, 100.0 * 1_048_576.0);
        assert_eq!(curve.outline((200.0, 100.0), false, false, 14.0), "M0.0 100.0 L100.0 40.0 ");
        assert_eq!(curve.outline((200.0, 100.0), false, true, 14.0), "M200.0 100.0 L100.0 40.0 ");
        let closed = curve.outline((200.0, 100.0), true, false, 14.0);
        assert!(closed.ends_with("L100.0 100.0 Q100.0 100.0 100.0 100.0 L0.0 100.0 Q0.0 100.0 0.0 100.0 Z"), "{closed}");
        let square = curve.outline((200.0, 100.0), true, false, 0.0);
        assert!(square.ends_with("L100.0 100.0 Q100.0 100.0 100.0 100.0 L0.0 100.0 Q0.0 100.0 0.0 100.0 Z"), "{square}");
        curve.add(1.0, 100.0 * 1_048_576.0);
        assert!(curve.outline((200.0, 100.0), true, false, 14.0).contains("L200.0 86.0 Q200.0 100.0 186.0 100.0 "));
    }

    #[test]
    fn the_speed_curve_stays_small_during_long_transfers() {
        let mut curve = Curve::default();
        (0..=100_000).for_each(|i| curve.add(i as f32 / 100_000.0, i as f32));
        assert!(curve.points.len() < 300, "{} points", curve.points.len());
        assert_eq!((curve.points.last().unwrap().0, curve.peak), (1.0, 100_000.0));
        curve.add(0.2, 5.0);
        assert_eq!(curve.points.last().unwrap().0, 1.0);
        assert!(!curve.finish(1.0));
        let mut short = Curve::default();
        short.add(0.3, 7.0);
        assert!(short.finish(1.0) && short.points[1] == (1.0, 7.0));
    }
}
