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
//! The two classes compare distinct, freshly allocated buffers of the same
//! length and layout, so they differ only in the secret bytes. The equal
//! class never compares a buffer with itself, because a pointer check would
//! short-circuit before the byte loop and hide the comparison. The two classes
//! are measured in a random order, after an untimed warm-up, and both tails of
//! each class are trimmed before the t-test, because a scheduler tick or a
//! cache eviction is a huge sample that carries no information about the
//! comparison but moves the statistic.
//!
//! A control measurement runs the audited `subtle` crate directly through the
//! same harness. `m6_core::constant_time` wraps `subtle`, so if the control
//! leaks while the wrapper does not, the harness is at fault; if both leak,
//! the harness cannot tell the classes apart; if only the wrapper leaks, the
//! wrapper is at fault.
//!
//! These tests are `#[ignore]`: they measure wall-clock time, so they must run
//! alone on a quiet machine. The `timing` job in `.github/workflows/ci.yml`
//! runs them in release mode, one test at a time, and nowhere else runs them.

use std::hint::black_box;
use std::time::Instant;

use rand::Rng;
use subtle::ConstantTimeEq;

/// How many interleaved samples per class. Larger means a tighter t-value at
/// the cost of wall time; the comparison is tiny, so this is cheap.
const SAMPLES: usize = 10_000;

/// How many comparisons one sample times. One comparison is a handful of
/// nanoseconds, below the timer's resolution, so a sample times a batch.
const BATCH: usize = 1024;

/// How many untimed batches run before the measured samples, so the first
/// measured batch does not inherit a cold cache or branch predictor.
const WARMUP: usize = 2_000;

/// The dudect threshold on the absolute t-value. A real leak on a comparison
/// is in the hundreds; measurement noise stays below this.
const THRESHOLD: f64 = 4.5;

/// The fraction of each class trimmed from each tail before the t-test.
const TRIM: f64 = 0.05;

/// The t-value and per-comparison means of one measurement.
struct Report {
    t: f64,
    ns_equal: f64,
    ns_differing: f64,
}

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

/// Drop the `TRIM` fraction from each tail of a sample, sorted by value.
fn trim(mut samples: Vec<f64>) -> Vec<f64> {
    samples.sort_by(f64::total_cmp);
    let cut = ((samples.len() as f64) * TRIM) as usize;
    samples.truncate(samples.len() - cut);
    samples.drain(..cut);
    samples
}

/// Time one batch of `cmp` calls over `base` and `peer`, in nanoseconds.
fn time_batch<T: ?Sized>(base: &T, peer: &T, cmp: &impl Fn(&T, &T) -> bool) -> f64 {
    let start = Instant::now();
    for _ in 0..BATCH {
        black_box(cmp(black_box(base), black_box(peer)));
    }
    start.elapsed().as_nanos() as f64
}

/// Measure `cmp` under the equal and differing classes over the given buffers.
///
/// `differing_peer` differs from `base` in exactly one byte, set by the
/// caller. The equal peer is a fresh clone of `base`, so the equal class
/// compares two distinct buffers and never a buffer with itself.
///
/// Generic over the compared type, so a `&str` comparison is timed on `&str`
/// values built before the timing starts: converting bytes to `&str` inside the
/// timed call measured UTF-8 validation, not the comparison.
fn measure<T: ?Sized + ToOwned>(
    base: &T,
    differing_peer: &T,
    cmp: impl Fn(&T, &T) -> bool,
) -> Report
where
    T::Owned: std::borrow::Borrow<T>,
{
    use std::borrow::Borrow;
    let mut rng = rand::thread_rng();
    let equal_owned = base.to_owned();
    let equal_peer: &T = equal_owned.borrow();

    for _ in 0..WARMUP {
        black_box(cmp(base, equal_peer));
        black_box(cmp(base, differing_peer));
    }

    let mut equal = Vec::with_capacity(SAMPLES);
    let mut differing = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        // Interleave the two classes in a random order, so slow drift or a
        // per-pass cache state cannot favour one class.
        let (eq_ns, diff_ns) = if rng.gen::<bool>() {
            (
                time_batch(base, equal_peer, &cmp),
                time_batch(base, differing_peer, &cmp),
            )
        } else {
            (
                time_batch(base, differing_peer, &cmp),
                time_batch(base, equal_peer, &cmp),
            )
        };
        equal.push(eq_ns);
        differing.push(diff_ns);
    }

    let equal = trim(equal);
    let differing = trim(differing);
    let t = welch_t(&equal, &differing);
    let ns = |x: &[f64]| x.iter().sum::<f64>() / x.len() as f64 / BATCH as f64;
    Report {
        t,
        ns_equal: ns(&equal),
        ns_differing: ns(&differing),
    }
}

/// The t-value for [`m6_core::constant_time::eq`] over `N` bytes.
fn eq_t<const N: usize>() -> f64 {
    let mut rng = rand::thread_rng();
    let base: Vec<u8> = (0..N).map(|_| rng.gen()).collect();
    let mut differing = base.clone();
    differing[rng.gen_range(0..N)] ^= 0xff;
    let report = measure(
        base.as_slice(),
        differing.as_slice(),
        m6_core::constant_time::eq,
    );
    eprintln!(
        "eq({N}): t = {:.2}, equal {:.1} ns, differing {:.1} ns",
        report.t, report.ns_equal, report.ns_differing
    );
    report.t
}

/// The t-value for the audited `subtle` crate measured by the same harness,
/// as the control that tells a harness fault from a wrapper fault.
fn subtle_eq_t<const N: usize>() -> f64 {
    let mut rng = rand::thread_rng();
    let base: Vec<u8> = (0..N).map(|_| rng.gen()).collect();
    let mut differing = base.clone();
    differing[rng.gen_range(0..N)] ^= 0xff;
    let report = measure(
        base.as_slice(),
        differing.as_slice(),
        |a: &[u8], b: &[u8]| bool::from(a.ct_eq(b)),
    );
    eprintln!(
        "subtle({N}): t = {:.2}, equal {:.1} ns, differing {:.1} ns",
        report.t, report.ns_equal, report.ns_differing
    );
    report.t
}

/// The t-value for [`m6_core::constant_time::eq_str`] over `N` ASCII bytes.
fn eq_str_t<const N: usize>() -> f64 {
    let mut rng = rand::thread_rng();
    let base: Vec<u8> = (0..N).map(|_| b'a' + rng.gen_range(0..26)).collect();
    let mut differing = base.clone();
    let pos = rng.gen_range(0..N);
    differing[pos] = if differing[pos] == b'a' { b'z' } else { b'a' };
    let base = String::from_utf8(base).expect("ASCII stays ASCII");
    let differing = String::from_utf8(differing).expect("ASCII stays ASCII");
    let report = measure(
        base.as_str(),
        differing.as_str(),
        m6_core::constant_time::eq_str,
    );
    eprintln!(
        "eq_str({N}): t = {:.2}, equal {:.1} ns, differing {:.1} ns",
        report.t, report.ns_equal, report.ns_differing
    );
    report.t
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

#[test]
#[ignore = "dudect timing test; runs alone in the CI timing job"]
fn subtle_baseline_does_not_leak_through_timing() {
    for t in [
        subtle_eq_t::<1>(),
        subtle_eq_t::<16>(),
        subtle_eq_t::<32>(),
        subtle_eq_t::<64>(),
    ] {
        assert!(
            t.abs() < THRESHOLD,
            "the subtle baseline leaks through timing: |t| = {t:.2} >= {THRESHOLD}"
        );
    }
}
