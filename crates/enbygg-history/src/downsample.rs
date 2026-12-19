//! Thinning a line to what a graph can show.

use crate::model::Ms;

/// Largest-Triangle-Three-Buckets (Steinarsson 2013): keeps the first and last point, and from
/// each bucket the point that makes the largest triangle with its neighbours. Peaks and dips
/// survive; flat stretches shrink.
pub fn lttb(points: &[(Ms, f64)], target: usize) -> Vec<(Ms, f64)> {
    let n = points.len();
    if target >= n || target < 3 {
        return points.to_vec();
    }
    let mut out = Vec::with_capacity(target);
    out.push(points[0]);
    let every = (n - 2) as f64 / (target - 2) as f64;
    let mut a = 0usize;
    for i in 0..target - 2 {
        let lo = ((i as f64) * every) as usize + 1;
        let hi = (((i + 1) as f64) * every) as usize + 1;
        // The next bucket's average, the third corner.
        let e = ((((i + 2) as f64) * every) as usize + 1).clamp(hi + 1, n);
        let s = hi.min(e - 1);
        let next = &points[s..e];
        let ax = next.iter().map(|p| p.0 as f64).sum::<f64>() / next.len() as f64;
        let ay = next.iter().map(|p| p.1).sum::<f64>() / next.len() as f64;
        let (px, py) = (points[a].0 as f64, points[a].1);
        let mut best = lo;
        let mut best_area = -1.0;
        for (j, p) in points.iter().enumerate().take(hi.min(n - 1)).skip(lo) {
            let area = ((px - ax) * (p.1 - py) - (px - p.0 as f64) * (ay - py)).abs();
            if area > best_area {
                best_area = area;
                best = j;
            }
        }
        out.push(points[best]);
        a = best;
    }
    out.push(points[n - 1]);
    out
}

/// The lowest and highest point of each slice of time (in time order): every extreme survives.
pub fn minmax(points: &[(Ms, f64)], target: usize) -> Vec<(Ms, f64)> {
    let n = points.len();
    if target >= n || target < 4 {
        return points.to_vec();
    }
    let buckets = target / 2;
    let (t0, t1) = (points[0].0, points[n - 1].0);
    let span = (t1 - t0).max(1);
    let mut out = Vec::with_capacity(target + 2);
    let mut i = 0;
    for b in 0..buckets {
        let end = t0 + span * (b as i64 + 1) / buckets as i64;
        let start = i;
        while i < n && (points[i].0 < end || b == buckets - 1) {
            i += 1;
        }
        let slice = &points[start..i];
        if slice.is_empty() {
            continue;
        }
        let (mut lo, mut hi) = (slice[0], slice[0]);
        for p in slice {
            if p.1 < lo.1 {
                lo = *p;
            }
            if p.1 > hi.1 {
                hi = *p;
            }
        }
        if lo.0 <= hi.0 {
            out.push(lo);
            if hi != lo {
                out.push(hi);
            }
        } else {
            out.push(hi);
            out.push(lo);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_ends_and_spikes() {
        let mut pts: Vec<(Ms, f64)> = (0..10_000)
            .map(|i| (i * 1000, (i as f64 / 300.0).sin()))
            .collect();
        pts[5000].1 = 50.0;
        let l = lttb(&pts, 500);
        assert_eq!(l.len(), 500);
        assert_eq!(l[0], pts[0]);
        assert_eq!(l[499], pts[9999]);
        assert!(l.iter().any(|p| p.1 == 50.0), "the spike survives");
        assert!(l.windows(2).all(|w| w[0].0 < w[1].0));
        let m = minmax(&pts, 500);
        assert!(m.len() <= 502);
        assert!(m.iter().any(|p| p.1 == 50.0));
        assert!(m.windows(2).all(|w| w[0].0 <= w[1].0));
        assert_eq!(lttb(&pts[..10], 500).len(), 10);
    }
}
