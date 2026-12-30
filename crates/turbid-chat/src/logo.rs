//! The logo on the welcome card: letters under water. While the chat loads, drops bend and
//! light them; when it is ready, one last ring crosses them and the water goes still.
//!
//! [`frame`] is a pure function of the clock, so nothing is kept between frames.

const ART: [&str; 5] = [
    r" _____ _   _ ____  ____ ___ ____",
    r"|_   _| | | |  _ \| __ )_ _|  _ \",
    r"  | | | | | | |_) |  _ \| || | | |",
    r"  | | | |_| |  _ <| |_) | || |_| |",
    r"  |_|  \___/|_| \_\____/___|____/",
];
/// The widest row of the letters.
pub const WIDTH: usize = 34;
/// Rows of water, letters included: with room to spare, and the least that fits them.
pub const ROOMY: usize = 9;
pub const SNUG: usize = 6;
/// How long after the chat is ready the water is still.
pub const SETTLE_MS: u64 = 2600;

/// Seconds between two drops, and how many of the latest still show.
const DROP_EVERY: f64 = 0.85;
const DROPS: i32 = 5;
/// How fast a ring grows, in columns a second.
const RING_SPEED: f64 = 21.0;
/// A row is about this many columns tall.
const ROW_ASPECT: f64 = 2.1;

/// One character and how bright it is: 0 is the background, 1 the route's colour, above 1
/// a highlight.
pub type Cell = (char, f64);

struct Drop {
    x: f64,
    y: f64,
    age: f64,
    strength: f64,
}

/// `h` rows of `w` cells at `now_ms`. `ready_ms`: how long the chat has been ready, `None`
/// while it loads.
pub fn frame(w: usize, h: usize, now_ms: u64, ready_ms: Option<u64>) -> Vec<Vec<Cell>> {
    let left = w.saturating_sub(WIDTH) / 2;
    let top = h.saturating_sub(SNUG) / 2;
    let glyph = |x: f64, y: usize| -> char {
        let col = x - left as f64;
        if col < 0.0 {
            return ' ';
        }
        y.checked_sub(top)
            .and_then(|row| ART.get(row))
            .and_then(|l| l.as_bytes().get(col as usize))
            .map_or(' ', |b| char::from(*b))
    };
    if ready_ms.is_some_and(|r| r >= SETTLE_MS) {
        return (0..h)
            .map(|y| (0..w).map(|x| (glyph(x as f64, y), 1.0)).collect())
            .collect();
    }
    let t = now_ms as f64 / 1000.0;
    let since = ready_ms.map(|r| r as f64 / 1000.0);
    let drops = drops(w as f64, h as f64, t, since);
    let fade = since.map_or(1.0, |c| ((2.6 - c) / 0.8).clamp(0.0, 1.0));
    let calm = since.map_or(0.0, |c| smooth(c / 1.6));
    (0..h)
        .map(|y| {
            let row = y as f64;
            let sway = (row * 0.9 + t * 2.4).sin() * 0.75 * (1.0 - calm);
            (0..w)
                .map(|x| {
                    let col = x as f64;
                    let wave = fade * drops.iter().map(|d| d.wave(col, row)).sum::<f64>();
                    let light = noise(col * 0.13 - t * 1.1, row * 0.5 + t * 0.5);
                    // The water bends what is under it.
                    let ch = glyph(col + (wave * 2.4 + sway).round(), y);
                    if ch != ' ' {
                        let base = lerp(0.34 + 0.5 * light, 1.0, calm);
                        return (ch, base + wave.max(0.0) * 0.85);
                    }
                    let height = wave.abs();
                    let ch = match height {
                        a if a > 0.62 => '=',
                        a if a > 0.36 => '~',
                        a if a > 0.22 => '-',
                        a if a > 0.13 => '.',
                        _ if light > 0.7 && calm < 1.0 => return ('.', 0.2 * (1.0 - calm)),
                        _ => return (' ', 0.0),
                    };
                    (ch, 0.1 + height.min(0.8) * 0.6)
                })
                .collect()
        })
        .collect()
}

/// The drops whose rings still show, the last one (at the centre, once ready) included.
fn drops(w: f64, h: f64, t: f64, since: Option<f64>) -> Vec<Drop> {
    let latest = (t / DROP_EVERY) as i32;
    let ready_at = since.map_or(f64::INFINITY, |c| t - c);
    let mut out: Vec<Drop> = ((latest - DROPS + 1).max(0)..=latest)
        .map(|j| (j, f64::from(j) * DROP_EVERY))
        .filter(|(_, at)| *at <= ready_at)
        .map(|(j, at)| Drop {
            x: hash(j, 11) * w,
            y: hash(j, 12) * h,
            age: t - at,
            strength: 0.95 * (-1.5 * since.unwrap_or(0.0)).exp(),
        })
        .collect();
    if let Some(age) = since {
        out.push(Drop {
            x: w / 2.0,
            y: h / 2.0,
            age,
            strength: 1.9,
        });
    }
    out
}

impl Drop {
    /// How high this drop's ring lifts the water here.
    fn wave(&self, x: f64, y: f64) -> f64 {
        let from_ring = (x - self.x).hypot((y - self.y) * ROW_ASPECT) - self.age * RING_SPEED;
        self.strength
            * (-0.95 * self.age).exp()
            * (-(from_ring / 4.5).powi(2)).exp()
            * (from_ring * 0.75).cos()
    }
}

fn lerp(a: f64, b: f64, f: f64) -> f64 {
    a + (b - a) * f
}

fn smooth(v: f64) -> f64 {
    let v = v.clamp(0.0, 1.0);
    v * v * (3.0 - 2.0 * v)
}

/// A fixed pseudo-random number in `0..1` for each pair.
fn hash(x: i32, y: i32) -> f64 {
    let n = x
        .wrapping_mul(374_761_393)
        .wrapping_add(y.wrapping_mul(668_265_263)) as u32;
    let n = (n ^ (n >> 13)).wrapping_mul(1_274_126_177);
    f64::from(n ^ (n >> 16)) / 4_294_967_296.0
}

/// Smooth noise in `0..1`.
fn noise(x: f64, y: f64) -> f64 {
    let (cx, cy) = (x.floor(), y.floor());
    let (u, v) = (smooth(x - cx), smooth(y - cy));
    let (i, j) = (cx as i32, cy as i32);
    let (i1, j1) = (i.wrapping_add(1), j.wrapping_add(1));
    lerp(
        lerp(hash(i, j), hash(i1, j), u),
        lerp(hash(i, j1), hash(i1, j1), u),
        v,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(f: &[Vec<Cell>]) -> Vec<String> {
        f.iter()
            .map(|r| r.iter().map(|c| c.0).collect::<String>())
            .collect()
    }

    #[test]
    fn the_width_is_the_widest_row() {
        assert_eq!(ART.iter().map(|l| l.len()).max(), Some(WIDTH));
        assert!(ART.iter().all(|l| l.is_ascii()));
    }

    /// The last moving frame already looks like the still one: no jump when it stops.
    #[test]
    fn the_water_settles_without_a_jump() {
        for h in [SNUG, ROOMY] {
            for now in [SETTLE_MS, 7_777, 3_600_000] {
                let still = frame(60, h, now, Some(SETTLE_MS));
                let last = frame(60, h, now, Some(SETTLE_MS - 1));
                assert_eq!(rows(&still), rows(&last));
                for (a, b) in still.iter().flatten().zip(last.iter().flatten()) {
                    assert!(a.0 == ' ' || (a.1 - b.1).abs() < 0.02);
                }
            }
        }
    }

    #[test]
    fn a_long_wait_keeps_moving() {
        let day = 86_400_000;
        assert_ne!(
            frame(60, ROOMY, day, None),
            frame(60, ROOMY, day + 100, None)
        );
    }
}
