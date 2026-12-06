//! Dudect-style statistical timing tests for m6's constant-time comparisons.
//!
//! The dudect method (Reparaz, Balasch and Verbauwhede, "Dude, is my code
//! constant time?") measures one operation under two classes of input and
//! asks whether the two timing distributions differ, with Welch's t-test as
//! the statistic and a fixed threshold for the answer. Here the two classes
//! are the two outcomes of a comparison: equal inputs and inputs that differ
//! at one byte. A comparison that short-circuits at the first differing byte
//! takes less time on the differing class, and the t-value shows it.
//!
//! The two classes are measured in a random order and over two distinct
//! buffers, so the test cannot be fooled by the address of the buffer or by
//! drift between the two classes.
//!
//! These tests are `#[ignore]`: they measure wall-clock time, so they must run
//! alone on a quiet machine. The `timing` job in `.github/workflows/ci.yml`
//! runs them in release mode, one test at a time, and nowhere else runs them.

use std::hint::black_box;
use std::time::Instant;

use rand::Rng;

/// How many interleaved samples per class. Larger means a tighter t-value at
/// the cost of wall time; the comparison is tiny, so this is cheap.
const SAMPLES: usize = 10_000;

/// How many comparisons one sample times. One comparison is a handful of
/// nanoseconds, below the timer's resolution, so a sample times a batch.
const BATCH: usize = 1024;

/// The dudect threshold on the absolute t-value. A real leak on a comparison
/// is in the hundreds; measurement noise stays below this.
const THRESHOLD: f64 = 4.5;

/// Welch's t-test between two equal-length samples. Higher magnitude means the
/// two means are farther apart relative to their spread.
fn welch_t(a: &[f64], b: &[f64]) -> f64 {
    let (n, m) = (a.len() as f64, b.len() as f64);
    let mean = |x: &[f64]| x.iter().sum::<f64>() / x.len() as f64;
    let var = |x: &[f64]| {
        let mu = mean(x);
        x.iter().map(|v| (v - mu) * (v - mu)).sum::<f64>() / (x.len() as f64 - 1.0)
    };
    (mean(a) - mean(b)) / (var(a) / n + var(b) / m).sqrt()
}

/// Time one batch of `run` calls, in nanoseconds.
fn time_batch(mut run: impl FnMut() -> bool) -> f64 {
    let start = Instant::now();
    for _ in 0..BATCH {
        black_box(run());
    }
    start.elapsed().as_nanos() as f64
}

/// The t-value for [`m6_core::constant_time::eq`] over `N` bytes.
fn eq_t<const N: usize>() -> f64 {
    let a: [u8; N] = core::array::from_fn(|i| (i as u8).wrapping_mul(31).wrapping_add(7));
    let mut rng = rand::thread_rng();
    let mut equal = Vec::with_capacity(SAMPLES);
    let mut differing = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let b = a;
        let mut c = a;
        c[rng.gen_range(0..N)] ^= 0xff;
        let (t_eq, t_diff) = if rng.gen::<bool>() {
            (
                time_batch(|| m6_core::constant_time::eq(&a, &b)),
                time_batch(|| m6_core::constant_time::eq(&a, &c)),
            )
        } else {
            (
                time_batch(|| m6_core::constant_time::eq(&a, &c)),
                time_batch(|| m6_core::constant_time::eq(&a, &b)),
            )
        };
        equal.push(t_eq);
        differing.push(t_diff);
    }
    let t = welch_t(&equal, &differing);
    let ns = |x: &[f64]| x.iter().sum::<f64>() / x.len() as f64 / BATCH as f64;
    eprintln!(
        "eq({N}): t = {t:.2}, equal {:.1} ns, differing {:.1} ns",
        ns(&equal),
        ns(&differing)
    );
    t
}

/// The t-value for [`m6_core::constant_time::eq_str`] over `N` characters.
fn eq_str_t<const N: usize>() -> f64 {
    let a: String = (0..N as u64)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect();
    let mut rng = rand::thread_rng();
    let mut equal = Vec::with_capacity(SAMPLES);
    let mut differing = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let b = a.clone();
        let mut c = a.clone().into_bytes();
        let pos = rng.gen_range(0..N);
        c[pos] = if c[pos] == b'a' { b'z' } else { b'a' };
        let c = String::from_utf8(c).expect("ASCII stays ASCII");
        let (t_eq, t_diff) = if rng.gen::<bool>() {
            (
                time_batch(|| m6_core::constant_time::eq_str(&a, &b)),
                time_batch(|| m6_core::constant_time::eq_str(&a, &c)),
            )
        } else {
            (
                time_batch(|| m6_core::constant_time::eq_str(&a, &c)),
                time_batch(|| m6_core::constant_time::eq_str(&a, &b)),
            )
        };
        equal.push(t_eq);
        differing.push(t_diff);
    }
    let t = welch_t(&equal, &differing);
    let ns = |x: &[f64]| x.iter().sum::<f64>() / x.len() as f64 / BATCH as f64;
    eprintln!(
        "eq_str({N}): t = {t:.2}, equal {:.1} ns, differing {:.1} ns",
        ns(&equal),
        ns(&differing)
    );
    t
}

#[test]
#[ignore = "dudect timing test; runs alone in the CI timing job"]
fn constant_time_eq_does_not_leak_through_timing() {
    for t in [eq_t::<1>(), eq_t::<16>(), eq_t::<32>(), eq_t::<64>()] {
        assert!(
            t.abs() < THRESHOLD,
            "eq leaks through timing: |t| = {t:.2} >= {THRESHOLD}"
        );
    }
}

#[test]
#[ignore = "dudect timing test; runs alone in the CI timing job"]
fn constant_time_eq_str_does_not_leak_through_timing() {
    for t in [
        eq_str_t::<1>(),
        eq_str_t::<16>(),
        eq_str_t::<32>(),
        eq_str_t::<64>(),
    ] {
        assert!(
            t.abs() < THRESHOLD,
            "eq_str leaks through timing: |t| = {t:.2} >= {THRESHOLD}"
        );
    }
}
