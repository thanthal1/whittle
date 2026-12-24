//! Is a difference real, or just noise?
//!
//! Every workload gives one number per run, where lower is better. Two setups are
//! compared by the ratio of their numbers, so results read as percentages and a
//! few slow runs do not dominate.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Better,
    Worse,
    /// Any difference is smaller than one worth having.
    Same,
    /// Too noisy to say.
    Unclear,
}

/// How B differs from A, as fractions: -0.10 means B took 10% less time.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Change {
    pub estimate: f64,
    pub low: f64,
    pub high: f64,
    pub verdict: Verdict,
}

/// Compare runs taken in pairs. Each pair ran close together, so anything that
/// drifts slowly, like temperature, affects both halves and cancels out.
///
/// `alpha` is the accepted chance of a false alarm, and `min` the smallest change
/// worth reporting. Needs two pairs or more.
pub fn paired(a: &[f64], b: &[f64], alpha: f64, min: f64) -> Option<Change> {
    let logs: Vec<f64> = a.iter().zip(b).map(|(a, b)| (b / a).ln()).collect();
    let (mean, var) = mean_var(&logs)?;
    let n = logs.len();
    let margin = t_quantile(1.0 - alpha / 2.0, n as u32 - 1) * (var / n as f64).sqrt();
    Some(judge(mean, margin, min))
}

/// Compare two separate groups, such as kernels that each need their own boot.
/// Give one number per boot: runs within a boot resemble each other, and counting
/// them all would claim more certainty than there is.
pub fn unpaired(a: &[f64], b: &[f64], alpha: f64, min: f64) -> Option<Change> {
    let logs = |v: &[f64]| v.iter().map(|x| x.ln()).collect::<Vec<_>>();
    let ((ma, va), (mb, vb)) = (mean_var(&logs(a))?, mean_var(&logs(b))?);
    let (ea, eb) = (va / a.len() as f64, vb / b.len() as f64);
    // Welch's degrees of freedom, rounded down to stay on the careful side.
    let spread = ea * ea / (a.len() - 1) as f64 + eb * eb / (b.len() - 1) as f64;
    let df = if spread > 0.0 { ((ea + eb).powi(2) / spread) as u32 } else { 1 };
    let margin = t_quantile(1.0 - alpha / 2.0, df.max(1)) * (ea + eb).sqrt();
    Some(judge(mb - ma, margin, min))
}

fn judge(log: f64, margin: f64, min: f64) -> Change {
    let [estimate, low, high] = [log, log - margin, log + margin].map(f64::exp_m1);
    let verdict = if low > -min && high < min {
        Verdict::Same
    } else if high < 0.0 && estimate <= -min {
        Verdict::Better
    } else if low > 0.0 && estimate >= min {
        Verdict::Worse
    } else {
        Verdict::Unclear
    };
    Change { estimate, low, high, verdict }
}

fn mean_var(v: &[f64]) -> Option<(f64, f64)> {
    if v.len() < 2 || v.iter().any(|x| !x.is_finite()) {
        return None;
    }
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    let var = v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (v.len() - 1) as f64;
    Some((mean, var))
}

pub fn median(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    match v.len() {
        0 => f64::NAN,
        n if n % 2 == 1 => v[n / 2],
        n => (v[n / 2 - 1] + v[n / 2]) / 2.0,
    }
}

/// The value a Student t variable stays below with probability `p` (0.5 or more).
fn t_quantile(p: f64, df: u32) -> f64 {
    let (mut low, mut high) = (0.0, 1e6);
    for _ in 0..100 {
        let mid = (low + high) / 2.0;
        if t_cdf(mid, df) < p { low = mid } else { high = mid }
    }
    high
}

/// Exact for whole degrees of freedom (Abramowitz and Stegun 26.7.3 and 26.7.4).
fn t_cdf(t: f64, df: u32) -> f64 {
    let angle = (t / (df as f64).sqrt()).atan();
    let (sin, cos) = angle.sin_cos();
    let odd = df % 2 == 1;
    let mut term = if odd { cos } else { 1.0 };
    let mut sum = if df == 1 { 0.0 } else { term };
    let mut k = if odd { 3 } else { 2 };
    while k + 2 <= df {
        term *= cos * cos * (k - 1) as f64 / k as f64;
        sum += term;
        k += 2;
    }
    let inside = if odd { (angle + sin * sum) * std::f64::consts::FRAC_2_PI } else { sin * sum };
    0.5 + inside / 2.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_matches_published_tables() {
        for (df, want) in
            [(1, 12.706), (2, 4.303), (3, 3.182), (4, 2.776), (5, 2.571), (9, 2.262), (30, 2.042)]
        {
            let got = t_quantile(0.975, df);
            assert!((got - want).abs() < 0.001, "df {df}: {got} instead of {want}");
        }
    }

    /// Repeatable, roughly normal noise around zero.
    struct Noise(u64);
    impl Noise {
        fn next(&mut self) -> f64 {
            (0..12)
                .map(|_| {
                    self.0 ^= self.0 << 13;
                    self.0 ^= self.0 >> 7;
                    self.0 ^= self.0 << 17;
                    (self.0 >> 11) as f64 / (1u64 << 53) as f64
                })
                .sum::<f64>()
                - 6.0
        }
        fn runs(&mut self, n: usize, center: f64, spread: f64) -> Vec<f64> {
            (0..n).map(|_| center * (spread * self.next()).exp()).collect()
        }
    }

    #[test]
    fn false_alarms_are_as_rare_as_promised() {
        let mut noise = Noise(42);
        let mut alarms = [0, 0];
        for _ in 0..4000 {
            let (a, b) = (noise.runs(10, 1.0, 0.05), noise.runs(10, 1.0, 0.05));
            for (i, c) in [paired(&a, &b, 0.05, 0.0), unpaired(&a, &b, 0.05, 0.0)].iter().enumerate()
            {
                alarms[i] += matches!(c.unwrap().verdict, Verdict::Better | Verdict::Worse) as u32;
            }
        }
        for count in alarms {
            assert!((140..=260).contains(&count), "{count} of 4000, expected about 200");
        }
    }

    #[test]
    fn verdicts() {
        let mut noise = Noise(7);
        let a = noise.runs(10, 1.0, 0.02);
        let v = |b: &[f64]| paired(&a, b, 0.05, 0.02).unwrap().verdict;
        assert_eq!(v(&noise.runs(10, 0.8, 0.02)), Verdict::Better);
        assert_eq!(v(&noise.runs(10, 1.2, 0.02)), Verdict::Worse);
        assert_eq!(v(&a), Verdict::Same);
        assert_eq!(v(&noise.runs(10, 1.0, 0.5)), Verdict::Unclear);
        assert!(paired(&[1.0], &[1.0], 0.05, 0.02).is_none());
    }
}
