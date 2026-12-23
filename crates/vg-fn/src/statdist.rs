//! Statistical distributions, hypothesis tests, regression and the remaining statistics not in
//! stat.rs:
//!
//! - normal: NORM.DIST NORM.S.DIST NORM.INV NORM.S.INV (NORMDIST NORMSDIST NORMINV NORMSINV)
//!   STANDARDIZE PHI GAUSS CONFIDENCE.NORM CONFIDENCE.T (CONFIDENCE)
//! - Student t: T.DIST T.DIST.2T T.DIST.RT T.INV T.INV.2T T.TEST (TDIST TINV TTEST)
//! - chi-squared: CHISQ.DIST CHISQ.DIST.RT CHISQ.INV CHISQ.INV.RT CHISQ.TEST
//!   (CHIDIST CHIINV CHITEST)
//! - F: F.DIST F.DIST.RT F.INV F.INV.RT F.TEST (FDIST FINV FTEST)
//! - discrete: BINOM.DIST BINOM.INV BINOM.DIST.RANGE (BINOMDIST CRITBINOM) POISSON.DIST
//!   (POISSON) HYPGEOM.DIST (HYPGEOMDIST) NEGBINOM.DIST (NEGBINOMDIST)
//! - other continuous: EXPON.DIST (EXPONDIST) GAMMA.DIST GAMMA.INV (GAMMADIST GAMMAINV)
//!   BETA.DIST BETA.INV (BETADIST BETAINV) LOGNORM.DIST LOGNORM.INV (LOGNORMDIST LOGINV)
//!   WEIBULL.DIST (WEIBULL)
//! - special functions: GAMMA GAMMALN GAMMALN.PRECISE ERF ERF.PRECISE ERFC ERFC.PRECISE FISHER
//!   FISHERINV
//! - descriptive: COVARIANCE.P COVARIANCE.S COVAR STEYX SKEW SKEW.P KURT PERCENTRANK
//!   PERCENTRANK.INC PERCENTRANK.EXC TRIMMEAN MODE.MULT FREQUENCY PROB
//! - regression: FORECAST FORECAST.LINEAR TREND GROWTH LINEST LOGEST
//!
//! Numerics: erf/erfc/lgamma/tgamma come from `libm`; the inverse normal is Wichura's AS241
//! (PPND16) polished by a Newton step; the regularized incomplete gamma uses its series or a
//! Lentz continued fraction, the regularized incomplete beta a Lentz continued fraction, both with
//! Loader's saddle-point prefactors (`stirlerr`/`bd0`) for large shape parameters; binomial,
//! Poisson and hypergeometric probabilities use Loader's algorithm. Inverses of continuous
//! distributions bracket the root and bisect to machine precision, working in the tail that keeps
//! the most significant digits. Regression (LINEST & co.) is least squares by modified
//! Gram-Schmidt on centred columns, dropping collinear columns like Excel (coefficient 0).
use crate::stat::{mean, nums, var};
use crate::try_v;
use crate::util::{
    arg_bool, err, lift, num, num_r, scalar, spec, to_bool, to_int, to_num, Area, R,
};
use std::f64::consts::{FRAC_1_SQRT_2, PI};
use std::sync::Arc;
use vg_core::{Arg, ArrayVal, CallCtx, ErrorKind, FnFlags, FnSpec, Registry, Value};

/// Registers this family.
pub fn register(r: &mut Registry) {
    let x = |s: FnSpec, f: &'static str| FnSpec {
        file_name: Some(f),
        ..s
    };
    let arr = |s: FnSpec| FnSpec {
        flags: FnFlags::ARRAY_NATIVE,
        ..s
    };
    // Normal.
    r.register(x(spec("Z.TEST", 2, 3, f_ztest), "_xlfn.Z.TEST"));
    r.register(spec("ZTEST", 2, 3, f_ztest));
    r.register(x(spec("NORM.DIST", 4, 4, f_norm_dist), "_xlfn.NORM.DIST"));
    r.register(spec("NORMDIST", 4, 4, f_norm_dist));
    r.register(x(
        spec("NORM.S.DIST", 2, 2, f_norm_s_dist),
        "_xlfn.NORM.S.DIST",
    ));
    r.register(spec("NORMSDIST", 1, 1, f_normsdist));
    r.register(x(spec("NORM.INV", 3, 3, f_norm_inv), "_xlfn.NORM.INV"));
    r.register(spec("NORMINV", 3, 3, f_norm_inv));
    r.register(x(
        spec("NORM.S.INV", 1, 1, f_norm_s_inv),
        "_xlfn.NORM.S.INV",
    ));
    r.register(spec("NORMSINV", 1, 1, f_norm_s_inv));
    r.register(spec("STANDARDIZE", 3, 3, f_standardize));
    r.register(x(spec("PHI", 1, 1, f_phi), "_xlfn.PHI"));
    r.register(x(spec("GAUSS", 1, 1, f_gauss), "_xlfn.GAUSS"));
    r.register(x(
        spec("CONFIDENCE.NORM", 3, 3, f_confidence_norm),
        "_xlfn.CONFIDENCE.NORM",
    ));
    r.register(spec("CONFIDENCE", 3, 3, f_confidence_norm));
    r.register(x(
        spec("CONFIDENCE.T", 3, 3, f_confidence_t),
        "_xlfn.CONFIDENCE.T",
    ));
    // Student t.
    r.register(x(spec("T.DIST", 3, 3, f_t_dist), "_xlfn.T.DIST"));
    r.register(x(spec("T.DIST.2T", 2, 2, f_t_dist_2t), "_xlfn.T.DIST.2T"));
    r.register(x(spec("T.DIST.RT", 2, 2, f_t_dist_rt), "_xlfn.T.DIST.RT"));
    r.register(spec("TDIST", 3, 3, f_tdist));
    r.register(x(spec("T.INV", 2, 2, f_t_inv), "_xlfn.T.INV"));
    r.register(x(spec("T.INV.2T", 2, 2, f_t_inv_2t), "_xlfn.T.INV.2T"));
    r.register(spec("TINV", 2, 2, f_t_inv_2t));
    r.register(x(spec("T.TEST", 4, 4, f_t_test), "_xlfn.T.TEST"));
    r.register(spec("TTEST", 4, 4, f_t_test));
    // Chi-squared.
    r.register(x(
        spec("CHISQ.DIST", 3, 3, f_chisq_dist),
        "_xlfn.CHISQ.DIST",
    ));
    r.register(x(
        spec("CHISQ.DIST.RT", 2, 2, f_chisq_dist_rt),
        "_xlfn.CHISQ.DIST.RT",
    ));
    r.register(spec("CHIDIST", 2, 2, f_chisq_dist_rt));
    r.register(x(spec("CHISQ.INV", 2, 2, f_chisq_inv), "_xlfn.CHISQ.INV"));
    r.register(x(
        spec("CHISQ.INV.RT", 2, 2, f_chisq_inv_rt),
        "_xlfn.CHISQ.INV.RT",
    ));
    r.register(spec("CHIINV", 2, 2, f_chisq_inv_rt));
    r.register(x(
        spec("CHISQ.TEST", 2, 2, f_chisq_test),
        "_xlfn.CHISQ.TEST",
    ));
    r.register(spec("CHITEST", 2, 2, f_chisq_test));
    // F.
    r.register(x(spec("F.DIST", 4, 4, f_f_dist), "_xlfn.F.DIST"));
    r.register(x(spec("F.DIST.RT", 3, 3, f_f_dist_rt), "_xlfn.F.DIST.RT"));
    r.register(spec("FDIST", 3, 3, f_f_dist_rt));
    r.register(x(spec("F.INV", 3, 3, f_f_inv), "_xlfn.F.INV"));
    r.register(x(spec("F.INV.RT", 3, 3, f_f_inv_rt), "_xlfn.F.INV.RT"));
    r.register(spec("FINV", 3, 3, f_f_inv_rt));
    r.register(x(spec("F.TEST", 2, 2, f_f_test), "_xlfn.F.TEST"));
    r.register(spec("FTEST", 2, 2, f_f_test));
    // Discrete.
    r.register(x(
        spec("BINOM.DIST", 4, 4, f_binom_dist),
        "_xlfn.BINOM.DIST",
    ));
    r.register(spec("BINOMDIST", 4, 4, f_binom_dist));
    r.register(x(spec("BINOM.INV", 3, 3, f_binom_inv), "_xlfn.BINOM.INV"));
    r.register(spec("CRITBINOM", 3, 3, f_binom_inv));
    r.register(x(
        spec("BINOM.DIST.RANGE", 3, 4, f_binom_dist_range),
        "_xlfn.BINOM.DIST.RANGE",
    ));
    r.register(x(
        spec("POISSON.DIST", 3, 3, f_poisson_dist),
        "_xlfn.POISSON.DIST",
    ));
    r.register(spec("POISSON", 3, 3, f_poisson_dist));
    r.register(x(
        spec("HYPGEOM.DIST", 5, 5, f_hypgeom_dist),
        "_xlfn.HYPGEOM.DIST",
    ));
    r.register(spec("HYPGEOMDIST", 4, 4, f_hypgeomdist));
    r.register(x(
        spec("NEGBINOM.DIST", 4, 4, f_negbinom_dist),
        "_xlfn.NEGBINOM.DIST",
    ));
    r.register(spec("NEGBINOMDIST", 3, 3, f_negbinomdist));
    // Other continuous.
    r.register(x(
        spec("EXPON.DIST", 3, 3, f_expon_dist),
        "_xlfn.EXPON.DIST",
    ));
    r.register(spec("EXPONDIST", 3, 3, f_expon_dist));
    r.register(x(
        spec("GAMMA.DIST", 4, 4, f_gamma_dist),
        "_xlfn.GAMMA.DIST",
    ));
    r.register(spec("GAMMADIST", 4, 4, f_gamma_dist));
    r.register(x(spec("GAMMA.INV", 3, 3, f_gamma_inv), "_xlfn.GAMMA.INV"));
    r.register(spec("GAMMAINV", 3, 3, f_gamma_inv));
    r.register(x(spec("BETA.DIST", 4, 6, f_beta_dist), "_xlfn.BETA.DIST"));
    r.register(spec("BETADIST", 3, 5, f_betadist));
    r.register(x(spec("BETA.INV", 3, 5, f_beta_inv), "_xlfn.BETA.INV"));
    r.register(spec("BETAINV", 3, 5, f_beta_inv));
    r.register(x(
        spec("LOGNORM.DIST", 4, 4, f_lognorm_dist),
        "_xlfn.LOGNORM.DIST",
    ));
    r.register(spec("LOGNORMDIST", 3, 3, f_lognormdist));
    r.register(x(
        spec("LOGNORM.INV", 3, 3, f_lognorm_inv),
        "_xlfn.LOGNORM.INV",
    ));
    r.register(spec("LOGINV", 3, 3, f_lognorm_inv));
    r.register(x(
        spec("WEIBULL.DIST", 4, 4, f_weibull_dist),
        "_xlfn.WEIBULL.DIST",
    ));
    r.register(spec("WEIBULL", 4, 4, f_weibull_dist));
    // Special functions.
    r.register(x(spec("GAMMA", 1, 1, f_gamma), "_xlfn.GAMMA"));
    r.register(spec("GAMMALN", 1, 1, f_gammaln));
    r.register(x(
        spec("GAMMALN.PRECISE", 1, 1, f_gammaln),
        "_xlfn.GAMMALN.PRECISE",
    ));
    r.register(spec("ERF", 1, 2, f_erf));
    r.register(x(spec("ERF.PRECISE", 1, 1, f_erf), "_xlfn.ERF.PRECISE"));
    r.register(spec("ERFC", 1, 1, f_erfc));
    r.register(x(spec("ERFC.PRECISE", 1, 1, f_erfc), "_xlfn.ERFC.PRECISE"));
    r.register(spec("FISHER", 1, 1, f_fisher));
    r.register(spec("FISHERINV", 1, 1, f_fisherinv));
    // Descriptive.
    r.register(x(
        spec("COVARIANCE.P", 2, 2, f_covariance_p),
        "_xlfn.COVARIANCE.P",
    ));
    r.register(spec("COVAR", 2, 2, f_covariance_p));
    r.register(x(
        spec("COVARIANCE.S", 2, 2, f_covariance_s),
        "_xlfn.COVARIANCE.S",
    ));
    r.register(spec("STEYX", 2, 2, f_steyx));
    r.register(spec("SKEW", 1, 255, f_skew));
    r.register(x(spec("SKEW.P", 1, 255, f_skew_p), "_xlfn.SKEW.P"));
    r.register(spec("KURT", 1, 255, f_kurt));
    r.register(spec("PERCENTRANK", 2, 3, f_percentrank_inc));
    r.register(x(
        spec("PERCENTRANK.INC", 2, 3, f_percentrank_inc),
        "_xlfn.PERCENTRANK.INC",
    ));
    r.register(x(
        spec("PERCENTRANK.EXC", 2, 3, f_percentrank_exc),
        "_xlfn.PERCENTRANK.EXC",
    ));
    r.register(spec("TRIMMEAN", 2, 2, f_trimmean));
    r.register(x(
        arr(spec("MODE.MULT", 1, 255, f_mode_mult)),
        "_xlfn.MODE.MULT",
    ));
    r.register(arr(spec("FREQUENCY", 2, 2, f_frequency)));
    r.register(spec("PROB", 3, 4, f_prob));
    // Regression.
    r.register(spec("FORECAST", 3, 3, f_forecast));
    r.register(x(
        spec("FORECAST.LINEAR", 3, 3, f_forecast),
        "_xlfn.FORECAST.LINEAR",
    ));
    r.register(arr(spec("TREND", 1, 4, f_trend)));
    r.register(arr(spec("GROWTH", 1, 4, f_growth)));
    r.register(arr(spec("LINEST", 1, 4, f_linest)));
    r.register(arr(spec("LOGEST", 1, 4, f_logest)));
}

// =============================================================================================
// Numerical core.

/// ln(sqrt(2*pi)).
const LN_SQRT_2PI: f64 = 0.918_938_533_204_672_8;
/// Machine epsilon used as the convergence criterion of series and continued fractions.
const EPS: f64 = 1e-16;
/// Smallest magnitude allowed in Lentz's algorithm.
const TINY: f64 = 1e-300;
/// Iteration cap of series and continued fractions.
const MAXIT: usize = 100_000;

fn norm_pdf(z: f64) -> f64 {
    libm::exp(-0.5 * z * z) / (2.0 * PI).sqrt()
}

/// Standard normal CDF.
fn norm_cdf(z: f64) -> f64 {
    0.5 * libm::erfc(-z * FRAC_1_SQRT_2)
}

/// Inverse standard normal CDF for 0 < p < 1 (AS241 PPND16, one Newton polish step).
#[allow(clippy::excessive_precision)]
fn norm_inv(p: f64) -> f64 {
    // Work in the lower tail, where p (or 1-p, exact for p >= 0.5) has full relative precision.
    let upper = p > 0.5;
    let pl = if upper { 1.0 - p } else { p };
    let q = pl - 0.5;
    let mut x = if q.abs() <= 0.425 {
        let r = 0.180625 - q * q;
        q * (((((((2.5090809287301226727e3 * r + 3.3430575583588128105e4) * r
            + 6.7265770927008700853e4)
            * r
            + 4.5921953931549871457e4)
            * r
            + 1.3731693765509461125e4)
            * r
            + 1.9715909503065514427e3)
            * r
            + 1.3314166789178437745e2)
            * r
            + 3.3871328727963666080e0)
            / (((((((5.2264952788528545610e3 * r + 2.8729085735721942674e4) * r
                + 3.9307895800092710610e4)
                * r
                + 2.1213794301586595867e4)
                * r
                + 5.3941960214247511077e3)
                * r
                + 6.8718700749205790830e2)
                * r
                + 4.2313330701600911252e1)
                * r
                + 1.0)
    } else {
        let mut r = libm::sqrt(-libm::log(pl));
        let v = if r <= 5.0 {
            r -= 1.6;
            (((((((7.74545014278341407640e-4 * r + 2.27238449892691845833e-2) * r
                + 2.41780725177450611770e-1)
                * r
                + 1.27045825245236838258e0)
                * r
                + 3.64784832476320460504e0)
                * r
                + 5.76949722146069140550e0)
                * r
                + 4.63033784615654529590e0)
                * r
                + 1.42343711074968357734e0)
                / (((((((1.05075007164441684324e-9 * r + 5.47593808499534494600e-4) * r
                    + 1.51986665636164571966e-2)
                    * r
                    + 1.48103976427480074590e-1)
                    * r
                    + 6.89767334985100004550e-1)
                    * r
                    + 1.67638483018380384940e0)
                    * r
                    + 2.05319162663775882187e0)
                    * r
                    + 1.0)
        } else {
            r -= 5.0;
            (((((((2.01033439929228813265e-7 * r + 2.71155556874348757815e-5) * r
                + 1.24266094738807843860e-3)
                * r
                + 2.65321895265761230930e-2)
                * r
                + 2.96560571828504891230e-1)
                * r
                + 1.78482653991729133580e0)
                * r
                + 5.46378491116411436990e0)
                * r
                + 6.65790464350110377720e0)
                / (((((((2.04426310338993978564e-15 * r + 1.42151175831644588870e-7) * r
                    + 1.84631831751005468180e-5)
                    * r
                    + 7.86869131145613259100e-4)
                    * r
                    + 1.48753612908506148525e-2)
                    * r
                    + 1.36929880922735805310e-1)
                    * r
                    + 5.99832206555887937690e-1)
                    * r
                    + 1.0)
        };
        if q < 0.0 {
            -v
        } else {
            v
        }
    };
    // Newton polish in the lower tail (x <= 0 there).
    let d = norm_pdf(x);
    if d > 0.0 {
        x -= (norm_cdf(x) - pl) / d;
    }
    if upper {
        -x
    } else {
        x
    }
}

/// Error of Stirling's approximation: lgamma(n+1) - ((n+0.5) ln n - n + ln sqrt(2 pi)).
fn stirlerr(n: f64) -> f64 {
    if n < 10.0 {
        return libm::lgamma(n + 1.0) - (n + 0.5) * libm::log(n) + n - LN_SQRT_2PI;
    }
    let nn = n * n;
    let s0 = 1.0 / 12.0;
    let s1 = 1.0 / 360.0;
    let s2 = 1.0 / 1260.0;
    let s3 = 1.0 / 1680.0;
    let s4 = 1.0 / 1188.0;
    let s5 = 691.0 / 360360.0;
    (s0 - (s1 - (s2 - (s3 - (s4 - s5 / nn) / nn) / nn) / nn) / nn) / n
}

/// Deviance term x ln(x/np) + np - x, computed without cancellation.
fn bd0(x: f64, np: f64) -> f64 {
    if (x - np).abs() < 0.1 * (x + np) {
        let mut v = (x - np) / (x + np);
        let mut s = (x - np) * v;
        let mut ej = 2.0 * x * v;
        v *= v;
        for j in 1..1000 {
            ej *= v;
            let s1 = s + ej / (2 * j + 1) as f64;
            if s1 == s {
                return s1;
            }
            s = s1;
        }
        return s;
    }
    x * libm::log(x / np) + np - x
}

/// Poisson probability lambda^x e^-lambda / Gamma(x+1) (x may be non-integer).
fn dpois_raw(x: f64, lambda: f64) -> f64 {
    if lambda == 0.0 {
        return if x == 0.0 { 1.0 } else { 0.0 };
    }
    if x == 0.0 {
        return libm::exp(-lambda);
    }
    libm::exp(-stirlerr(x) - bd0(x, lambda)) / libm::sqrt(2.0 * PI * x)
}

/// Binomial probability C(n,x) p^x q^(n-x) (Loader's algorithm), q = 1-p supplied separately.
fn dbinom_raw(x: f64, n: f64, p: f64, q: f64) -> f64 {
    if p == 0.0 {
        return if x == 0.0 { 1.0 } else { 0.0 };
    }
    if q == 0.0 {
        return if x == n { 1.0 } else { 0.0 };
    }
    if x == 0.0 {
        if n == 0.0 {
            return 1.0;
        }
        let lc = if p < 0.1 {
            -bd0(n, n * q) - n * p
        } else {
            n * libm::log(q)
        };
        return libm::exp(lc);
    }
    if x == n {
        let lc = if q < 0.1 {
            -bd0(n, n * p) - n * q
        } else {
            n * libm::log(p)
        };
        return libm::exp(lc);
    }
    if x < 0.0 || x > n {
        return 0.0;
    }
    let lc = stirlerr(n) - stirlerr(x) - stirlerr(n - x) - bd0(x, n * p) - bd0(n - x, n * q);
    let lf = libm::log(2.0 * PI) + libm::log(x) + libm::log1p(-x / n);
    libm::exp(lc - 0.5 * lf)
}

/// x^a e^-x / Gamma(a), the prefactor of the incomplete gamma function.
fn gamma_pref(a: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if a < 10.0 {
        libm::exp(a * libm::log(x) - x - libm::lgamma(a))
    } else {
        a * dpois_raw(a, x)
    }
}

/// Regularized incomplete gamma functions (P(a,x), Q(a,x)), a > 0.
fn gamma_inc(a: f64, x: f64) -> (f64, f64) {
    if x <= 0.0 {
        return (0.0, 1.0);
    }
    if x.is_infinite() {
        return (1.0, 0.0);
    }
    let pref = gamma_pref(a, x);
    if x < a + 1.0 {
        let mut ap = a;
        let mut del = 1.0 / a;
        let mut sum = del;
        for _ in 0..MAXIT {
            ap += 1.0;
            del *= x / ap;
            sum += del;
            if del.abs() < sum.abs() * EPS {
                break;
            }
        }
        let p = (sum * pref).min(1.0);
        (p, 1.0 - p)
    } else {
        let mut b = x + 1.0 - a;
        let mut c = 1.0 / TINY;
        let mut d = 1.0 / b;
        let mut h = d;
        for i in 1..MAXIT {
            let an = -(i as f64) * (i as f64 - a);
            b += 2.0;
            d = an * d + b;
            if d.abs() < TINY {
                d = TINY;
            }
            c = b + an / c;
            if c.abs() < TINY {
                c = TINY;
            }
            d = 1.0 / d;
            let del = d * c;
            h *= del;
            if (del - 1.0).abs() < EPS {
                break;
            }
        }
        let q = (h * pref).min(1.0);
        (1.0 - q, q)
    }
}

/// ln Gamma(a) - ln Gamma(a + d) for a >= 10, d > 0 (no cancellation).
fn lgamma_ratio(a: f64, d: f64) -> f64 {
    -(a - 0.5) * libm::log1p(d / a) - d * libm::log(a + d) + d + stirlerr(a) - stirlerr(a + d)
}

/// ln B(a, b).
fn lbeta(a: f64, b: f64) -> f64 {
    let (small, big) = if a < b { (a, b) } else { (b, a) };
    if big >= 10.0 {
        libm::lgamma(small) + lgamma_ratio(big, small)
    } else {
        libm::lgamma(a) + libm::lgamma(b) - libm::lgamma(a + b)
    }
}

/// Continued fraction of the incomplete beta function (Lentz).
fn betacf(a: f64, b: f64, x: f64) -> f64 {
    let qab = a + b;
    let qap = a + 1.0;
    let qam = a - 1.0;
    let mut c = 1.0;
    let mut d = 1.0 - qab * x / qap;
    if d.abs() < TINY {
        d = TINY;
    }
    d = 1.0 / d;
    let mut h = d;
    for m in 1..MAXIT {
        let m = m as f64;
        let m2 = 2.0 * m;
        let aa = m * (b - m) * x / ((qam + m2) * (a + m2));
        d = 1.0 + aa * d;
        if d.abs() < TINY {
            d = TINY;
        }
        c = 1.0 + aa / c;
        if c.abs() < TINY {
            c = TINY;
        }
        d = 1.0 / d;
        h *= d * c;
        let aa = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2));
        d = 1.0 + aa * d;
        if d.abs() < TINY {
            d = TINY;
        }
        c = 1.0 + aa / c;
        if c.abs() < TINY {
            c = TINY;
        }
        d = 1.0 / d;
        let del = d * c;
        h *= del;
        if (del - 1.0).abs() < EPS {
            break;
        }
    }
    h
}

/// Regularized incomplete beta (I_x(a,b), 1 - I_x(a,b)); `y` = 1 - x given separately so that
/// both tails keep full precision.
fn beta_inc(x: f64, y: f64, a: f64, b: f64) -> (f64, f64) {
    if x <= 0.0 {
        return (0.0, 1.0);
    }
    if y <= 0.0 {
        return (1.0, 0.0);
    }
    let front = libm::exp(a * libm::log(x) + b * libm::log(y) - lbeta(a, b));
    if x < (a + 1.0) / (a + b + 2.0) {
        let v = (front * betacf(a, b, x) / a).min(1.0);
        (v, 1.0 - v)
    } else {
        let v = (front * betacf(b, a, y) / b).min(1.0);
        (1.0 - v, v)
    }
}

/// Upper tail P(T > t) of Student's t for t >= 0.
fn t_upper(t: f64, df: f64) -> f64 {
    let t2 = t * t;
    let x = df / (df + t2);
    let y = t2 / (df + t2);
    0.5 * beta_inc(x, y, df / 2.0, 0.5).0
}

/// Student's t CDF.
fn t_cdf(t: f64, df: f64) -> f64 {
    if t < 0.0 {
        t_upper(-t, df)
    } else {
        let t2 = t * t;
        let x = df / (df + t2);
        let y = t2 / (df + t2);
        0.5 + 0.5 * beta_inc(x, y, df / 2.0, 0.5).1
    }
}

fn t_pdf(t: f64, df: f64) -> f64 {
    libm::exp(-(df + 1.0) / 2.0 * libm::log1p(t * t / df) - lbeta(df / 2.0, 0.5)) / df.sqrt()
}

/// F distribution (CDF, upper tail).
fn f_cdf(x: f64, d1: f64, d2: f64) -> (f64, f64) {
    if x <= 0.0 {
        return (0.0, 1.0);
    }
    let s = d1 * x + d2;
    beta_inc(d1 * x / s, d2 / s, d1 / 2.0, d2 / 2.0)
}

fn f_pdf(x: f64, d1: f64, d2: f64) -> f64 {
    if x == 0.0 {
        return match d1.partial_cmp(&2.0) {
            Some(std::cmp::Ordering::Less) => f64::INFINITY,
            Some(std::cmp::Ordering::Equal) => 1.0,
            _ => 0.0,
        };
    }
    let s = d1 * x + d2;
    libm::exp(
        d1 / 2.0 * libm::log(d1 * x / s) + d2 / 2.0 * libm::log(d2 / s) - lbeta(d1 / 2.0, d2 / 2.0),
    ) / x
}

/// Gamma density with shape `a` and scale `b`.
fn gamma_pdf(x: f64, a: f64, b: f64) -> f64 {
    if x == 0.0 {
        return match a.partial_cmp(&1.0) {
            Some(std::cmp::Ordering::Less) => f64::INFINITY,
            Some(std::cmp::Ordering::Equal) => 1.0 / b,
            _ => 0.0,
        };
    }
    gamma_pref(a, x / b) / x
}

/// Finds x with `f(x) = target` for a monotone `f` (increasing when `inc`) on `[lo, hi]`;
/// `hi = inf` is first bracketed by doubling. Bisects to machine precision (geometric steps
/// while the bracket spans orders of magnitude). None when no bracket is found.
fn solve(f: &dyn Fn(f64) -> f64, target: f64, lo: f64, hi: f64, inc: bool) -> Option<f64> {
    let below = |v: f64| if inc { v < target } else { v > target };
    let (mut lo, mut hi) = (lo, hi);
    if hi.is_infinite() {
        hi = lo.max(0.0) + 1.0;
        let mut n = 0;
        while below(f(hi)) {
            lo = hi;
            hi *= 2.0;
            n += 1;
            if n > 1100 || hi.is_infinite() {
                return None;
            }
        }
    }
    for _ in 0..3000 {
        let mid = if lo == 0.0 && hi > 1e-300 {
            hi / 64.0
        } else if lo > 0.0 && hi / lo > 4.0 {
            libm::sqrt(lo) * libm::sqrt(hi)
        } else {
            0.5 * (lo + hi)
        };
        if mid <= lo || mid >= hi {
            break;
        }
        if below(f(mid)) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some(0.5 * (lo + hi))
}

/// Inverse of a continuous distribution on [lo, hi] given its CDF and upper tail: solves in
/// the tail where the target probability is smaller.
fn inv_cont(cdf: &dyn Fn(f64) -> (f64, f64), p: f64, lo: f64, hi: f64) -> R<f64> {
    let r = if p <= 0.5 {
        solve(&|x| cdf(x).0, p, lo, hi, true)
    } else {
        solve(&|x| cdf(x).1, 1.0 - p, lo, hi, false)
    };
    r.ok_or(ErrorKind::Num).and_then(num_r)
}

/// Like [`inv_cont`] but `q` is the upper-tail probability.
fn inv_cont_rt(cdf: &dyn Fn(f64) -> (f64, f64), q: f64, lo: f64, hi: f64) -> R<f64> {
    let r = if q <= 0.5 {
        solve(&|x| cdf(x).1, q, lo, hi, false)
    } else {
        solve(&|x| cdf(x).0, 1.0 - q, lo, hi, true)
    };
    r.ok_or(ErrorKind::Num).and_then(num_r)
}

// =============================================================================================
// Argument helpers.

/// Numeric argument `i` of a lifted call (absent => 0).
fn g(v: &[Value], i: usize) -> R<f64> {
    v.get(i).map_or(Ok(0.0), to_num)
}

/// Boolean argument `i` of a lifted call (absent => FALSE).
fn gb(v: &[Value], i: usize) -> R<bool> {
    v.get(i).map_or(Ok(false), to_bool)
}

/// Integer-truncated numeric argument `i`.
fn gi(v: &[Value], i: usize) -> R<f64> {
    Ok(to_int(g(v, i)?)? as f64)
}

/// Lifts the scalar function `f` over every argument.
fn lifted(c: &CallCtx<'_>, a: &[Arg], f: fn(&[Value]) -> R<f64>) -> Value {
    lift(c, a, u64::MAX, &|v| match f(v) {
        Ok(x) => num(x),
        Err(e) => err(e),
    })
}

/// Like [`lifted`], with omitted (`Missing`) arguments replaced by the given defaults.
fn lifted_def(
    c: &CallCtx<'_>,
    a: &[Arg],
    defaults: &[(usize, f64)],
    f: fn(&[Value]) -> R<f64>,
) -> Value {
    let a: Vec<Arg> = a
        .iter()
        .enumerate()
        .map(|(i, x)| match (x, defaults.iter().find(|d| d.0 == i)) {
            (Arg::Missing, Some(d)) => Arg::Val(Value::Number(d.1)),
            _ => x.clone(),
        })
        .collect();
    lifted(c, &a, f)
}

fn r2v(r: R<f64>) -> Value {
    match r {
        Ok(x) => num(x),
        Err(e) => err(e),
    }
}

fn check(ok: bool) -> R<()> {
    if ok {
        Ok(())
    } else {
        Err(ErrorKind::Num)
    }
}

/// Truncated degrees of freedom, at least `min` (else #NUM!).
fn dof(x: f64, min: f64) -> R<f64> {
    let d = to_int(x)? as f64;
    check(d >= min && d <= 1e10)?;
    Ok(d)
}

/// (x, y) pairs where both entries are numbers (copy of stat.rs' private helper): different
/// element counts => #N/A; errors in either array propagate.
fn pairs(c: &CallCtx<'_>, ya: &Arg, xa: &Arg) -> R<Vec<(f64, f64)>> {
    let y = Area::of(c, ya);
    let x = Area::of(c, xa);
    if y.len() != x.len() {
        return Err(ErrorKind::NA);
    }
    let mut out = Vec::new();
    let mut push = |yv: Value, xv: Value| -> R<()> {
        if let Value::Error(e) = yv {
            return Err(e);
        }
        if let Value::Error(e) = xv {
            return Err(e);
        }
        if let (Value::Number(yn), Value::Number(xn)) = (yv, xv) {
            out.push((xn, yn));
        }
        Ok(())
    };
    if y.rows() == x.rows() && y.cols() == x.cols() {
        let rows = y.eff_rows().max(x.eff_rows()).min(y.rows());
        let cols = y.eff_cols().max(x.eff_cols()).min(y.cols());
        for r in 0..rows {
            for col in 0..cols {
                push(y.get(r, col), x.get(r, col))?;
            }
        }
    } else {
        for i in 0..y.len() {
            push(y.get_linear(i), x.get_linear(i))?;
        }
    }
    Ok(out)
}

/// (n, sxx, syy, sxy, mean x, mean y) of (x, y) pairs.
fn moments(p: &[(f64, f64)]) -> (f64, f64, f64, f64, f64, f64) {
    let n = p.len() as f64;
    let mx = p.iter().fold(0.0, |a, q| a + q.0) / n;
    let my = p.iter().fold(0.0, |a, q| a + q.1) / n;
    let (mut sxx, mut syy, mut sxy) = (0.0, 0.0, 0.0);
    for &(x, y) in p {
        sxx += (x - mx) * (x - mx);
        syy += (y - my) * (y - my);
        sxy += (x - mx) * (y - my);
    }
    (n, sxx, syy, sxy, mx, my)
}

// =============================================================================================
// Normal family.

fn norm_dist(v: &[Value]) -> R<f64> {
    let (x, m, s, cum) = (g(v, 0)?, g(v, 1)?, g(v, 2)?, gb(v, 3)?);
    check(s > 0.0)?;
    let z = (x - m) / s;
    Ok(if cum { norm_cdf(z) } else { norm_pdf(z) / s })
}

/// Z.TEST(array, x, [sigma]): the one-tailed probability `1 - NORM.S.DIST((mean-x)/(sigma/sqrt(n)))`;
/// sigma defaults to the sample standard deviation. Unverified: a zero sigma gives #DIV/0! and a
/// negative one #NUM!.
fn f_ztest(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let data = try_v!(nums(c, &a[..1], false));
    if data.is_empty() {
        return err(ErrorKind::NA);
    }
    let x = try_v!(crate::util::arg_num(c, &a[1]));
    let n = data.len() as f64;
    let m = try_v!(mean(&data));
    let sigma = if a.len() > 2 && !matches!(a[2], Arg::Missing) {
        try_v!(crate::util::arg_num(c, &a[2]))
    } else {
        try_v!(crate::stat::stdev(&data, true))
    };
    if sigma < 0.0 {
        return err(ErrorKind::Num);
    }
    if sigma == 0.0 {
        return err(ErrorKind::Div0);
    }
    num(norm_cdf(-(m - x) / (sigma / n.sqrt())))
}

fn f_norm_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, norm_dist)
}

fn f_norm_s_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (z, cum) = (g(v, 0)?, gb(v, 1)?);
        Ok(if cum { norm_cdf(z) } else { norm_pdf(z) })
    })
}

fn f_normsdist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| Ok(norm_cdf(g(v, 0)?)))
}

fn f_norm_inv(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (p, m, s) = (g(v, 0)?, g(v, 1)?, g(v, 2)?);
        check(p > 0.0 && p < 1.0 && s > 0.0)?;
        Ok(m + s * norm_inv(p))
    })
}

fn f_norm_s_inv(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let p = g(v, 0)?;
        check(p > 0.0 && p < 1.0)?;
        Ok(norm_inv(p))
    })
}

fn f_standardize(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, m, s) = (g(v, 0)?, g(v, 1)?, g(v, 2)?);
        check(s > 0.0)?;
        Ok((x - m) / s)
    })
}

fn f_phi(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| Ok(norm_pdf(g(v, 0)?)))
}

fn f_gauss(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| Ok(0.5 * libm::erf(g(v, 0)? * FRAC_1_SQRT_2)))
}

fn f_confidence_norm(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (alpha, s, n) = (g(v, 0)?, g(v, 1)?, gi(v, 2)?);
        check(alpha > 0.0 && alpha < 1.0 && s > 0.0 && n >= 1.0)?;
        Ok(norm_inv(1.0 - alpha / 2.0) * s / n.sqrt())
    })
}

fn f_confidence_t(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (alpha, s, n) = (g(v, 0)?, g(v, 1)?, gi(v, 2)?);
        check(alpha > 0.0 && alpha < 1.0 && s > 0.0 && n >= 1.0)?;
        if n == 1.0 {
            return Err(ErrorKind::Div0);
        }
        Ok(t_inv_2t(alpha, n - 1.0)? * s / n.sqrt())
    })
}

// =============================================================================================
// Student t.

fn f_t_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, df, cum) = (g(v, 0)?, dof(g(v, 1)?, 1.0)?, gb(v, 2)?);
        Ok(if cum { t_cdf(x, df) } else { t_pdf(x, df) })
    })
}

fn f_t_dist_2t(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, df) = (g(v, 0)?, dof(g(v, 1)?, 1.0)?);
        check(x >= 0.0)?;
        Ok((2.0 * t_upper(x, df)).min(1.0))
    })
}

fn f_t_dist_rt(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, df) = (g(v, 0)?, dof(g(v, 1)?, 1.0)?);
        Ok(if x >= 0.0 {
            t_upper(x, df)
        } else {
            t_cdf(-x, df)
        })
    })
}

fn f_tdist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, df, tails) = (g(v, 0)?, dof(g(v, 1)?, 1.0)?, gi(v, 2)?);
        check(x >= 0.0 && (tails == 1.0 || tails == 2.0))?;
        Ok((tails * t_upper(x, df)).min(1.0))
    })
}

/// t with P(T > t) = q, 0 < q <= 0.5.
fn t_inv_upper(q: f64, df: f64) -> R<f64> {
    if q == 0.5 {
        return Ok(0.0);
    }
    solve(&|t| t_upper(t, df), q, 0.0, f64::INFINITY, false).ok_or(ErrorKind::Num)
}

fn t_inv_2t(p: f64, df: f64) -> R<f64> {
    check(p > 0.0 && p <= 1.0)?;
    t_inv_upper(p / 2.0, df)
}

fn f_t_inv(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (p, df) = (g(v, 0)?, dof(g(v, 1)?, 1.0)?);
        check(p > 0.0 && p < 1.0)?;
        if p < 0.5 {
            Ok(-t_inv_upper(p, df)?)
        } else {
            t_inv_upper(1.0 - p, df)
        }
    })
}

fn f_t_inv_2t(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (p, df) = (g(v, 0)?, dof(g(v, 1)?, 1.0)?);
        t_inv_2t(p, df)
    })
}

/// Numbers of one array argument (references/arrays: numbers only; scalars coerced).
fn data(c: &CallCtx<'_>, a: &Arg) -> R<Vec<f64>> {
    nums(c, std::slice::from_ref(a), false)
}

fn t_test(x: &[f64], y: &[f64], paired: &[(f64, f64)], tails: f64, ty: f64) -> R<f64> {
    check(tails == 1.0 || tails == 2.0)?;
    check((1.0..=3.0).contains(&ty))?;
    let (t, df) = if ty == 1.0 {
        let d: Vec<f64> = paired.iter().map(|p| p.0 - p.1).collect();
        if d.len() < 2 {
            return Err(ErrorKind::Div0);
        }
        let n = d.len() as f64;
        let s = var(&d, true)?;
        if s == 0.0 {
            return Err(ErrorKind::Div0);
        }
        (mean(&d)? / (s / n).sqrt(), n - 1.0)
    } else {
        if x.len() < 2 || y.len() < 2 {
            return Err(ErrorKind::Div0);
        }
        let (n1, n2) = (x.len() as f64, y.len() as f64);
        let (m1, m2) = (mean(x)?, mean(y)?);
        let (v1, v2) = (var(x, true)?, var(y, true)?);
        if ty == 2.0 {
            let sp = ((n1 - 1.0) * v1 + (n2 - 1.0) * v2) / (n1 + n2 - 2.0);
            let se = (sp * (1.0 / n1 + 1.0 / n2)).sqrt();
            if se == 0.0 {
                return Err(ErrorKind::Div0);
            }
            ((m1 - m2) / se, n1 + n2 - 2.0)
        } else {
            let (a1, a2) = (v1 / n1, v2 / n2);
            if a1 + a2 == 0.0 {
                return Err(ErrorKind::Div0);
            }
            let df = (a1 + a2) * (a1 + a2) / (a1 * a1 / (n1 - 1.0) + a2 * a2 / (n2 - 1.0));
            ((m1 - m2) / (a1 + a2).sqrt(), df)
        }
    };
    Ok((tails * t_upper(t.abs(), df)).min(1.0))
}

fn f_t_test(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let ty = to_num(&scalar(c, &a[3])).map(|t| t.trunc());
    let input = if ty == Ok(1.0) {
        pairs(c, &a[1], &a[0]).map(|p| (Vec::new(), Vec::new(), p))
    } else {
        data(c, &a[0]).and_then(|x| data(c, &a[1]).map(|y| (x, y, Vec::new())))
    };
    lift(c, &a[2..], 0b11, &|v| {
        let (x, y, p) = match &input {
            Ok(d) => d,
            Err(e) => return err(*e),
        };
        let r = gi(v, 0).and_then(|tails| {
            let ty = gi(v, 1)?;
            t_test(x, y, p, tails, ty)
        });
        r2v(r)
    })
}

// =============================================================================================
// Chi-squared.

fn f_chisq_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, k, cum) = (g(v, 0)?, dof(g(v, 1)?, 1.0)?, gb(v, 2)?);
        check(x >= 0.0)?;
        Ok(if cum {
            gamma_inc(k / 2.0, x / 2.0).0
        } else {
            gamma_pdf(x, k / 2.0, 2.0)
        })
    })
}

fn f_chisq_dist_rt(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, k) = (g(v, 0)?, dof(g(v, 1)?, 1.0)?);
        check(x >= 0.0)?;
        Ok(gamma_inc(k / 2.0, x / 2.0).1)
    })
}

fn chisq_inv(p: f64, k: f64) -> R<f64> {
    if p == 0.0 {
        return Ok(0.0);
    }
    check(p < 1.0)?;
    inv_cont(&|x| gamma_inc(k / 2.0, x / 2.0), p, 0.0, f64::INFINITY)
}

fn f_chisq_inv(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (p, k) = (g(v, 0)?, dof(g(v, 1)?, 1.0)?);
        check((0.0..=1.0).contains(&p))?;
        chisq_inv(p, k)
    })
}

fn f_chisq_inv_rt(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (p, k) = (g(v, 0)?, dof(g(v, 1)?, 1.0)?);
        check(p > 0.0 && p <= 1.0)?;
        if p == 1.0 {
            return Ok(0.0);
        }
        inv_cont_rt(&|x| gamma_inc(k / 2.0, x / 2.0), p, 0.0, f64::INFINITY)
    })
}

fn f_chisq_test(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let act = Area::of(c, &a[0]);
    let exp = Area::of(c, &a[1]);
    let (r, cl) = (act.rows(), act.cols());
    if r != exp.rows() || cl != exp.cols() {
        return err(ErrorKind::NA);
    }
    let df = if r > 1 && cl > 1 {
        (r - 1) * (cl - 1)
    } else {
        (r * cl).saturating_sub(1)
    };
    if df == 0 {
        return err(ErrorKind::NA);
    }
    let rows = act.eff_rows().max(exp.eff_rows()).min(r);
    let cols = act.eff_cols().max(exp.eff_cols()).min(cl);
    let mut chi = 0.0;
    for i in 0..rows {
        for j in 0..cols {
            match (act.get(i, j), exp.get(i, j)) {
                (Value::Error(e), _) | (_, Value::Error(e)) => return err(e),
                (Value::Number(o), Value::Number(e)) => {
                    if e == 0.0 {
                        return err(ErrorKind::Div0);
                    }
                    chi += (o - e) * (o - e) / e;
                }
                _ => {}
            }
        }
    }
    num(gamma_inc(df as f64 / 2.0, chi / 2.0).1)
}

// =============================================================================================
// F.

fn f_args(v: &[Value]) -> R<(f64, f64, f64)> {
    Ok((g(v, 0)?, dof(g(v, 1)?, 1.0)?, dof(g(v, 2)?, 1.0)?))
}

fn f_f_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, d1, d2) = f_args(v)?;
        let cum = gb(v, 3)?;
        check(x >= 0.0)?;
        Ok(if cum {
            f_cdf(x, d1, d2).0
        } else {
            f_pdf(x, d1, d2)
        })
    })
}

fn f_f_dist_rt(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, d1, d2) = f_args(v)?;
        check(x >= 0.0)?;
        Ok(f_cdf(x, d1, d2).1)
    })
}

fn f_f_inv(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (p, d1, d2) = f_args(v)?;
        check((0.0..1.0).contains(&p))?;
        if p == 0.0 {
            return Ok(0.0);
        }
        inv_cont(&|x| f_cdf(x, d1, d2), p, 0.0, f64::INFINITY)
    })
}

fn f_f_inv_rt(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (p, d1, d2) = f_args(v)?;
        check(p > 0.0 && p <= 1.0)?;
        if p == 1.0 {
            return Ok(0.0);
        }
        inv_cont_rt(&|x| f_cdf(x, d1, d2), p, 0.0, f64::INFINITY)
    })
}

fn f_f_test(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let x = try_v!(data(c, &a[0]));
    let y = try_v!(data(c, &a[1]));
    if x.len() < 2 || y.len() < 2 {
        return err(ErrorKind::Div0);
    }
    let (v1, v2) = (try_v!(var(&x, true)), try_v!(var(&y, true)));
    if v1 == 0.0 || v2 == 0.0 {
        return err(ErrorKind::Div0);
    }
    let (l, u) = f_cdf(v1 / v2, x.len() as f64 - 1.0, y.len() as f64 - 1.0);
    num((2.0 * l.min(u)).min(1.0))
}

// =============================================================================================
// Discrete distributions.

fn binom_cdf(k: f64, n: f64, p: f64) -> f64 {
    if k < 0.0 {
        return 0.0;
    }
    if k >= n {
        return 1.0;
    }
    beta_inc(1.0 - p, p, n - k, k + 1.0).0
}

fn f_binom_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (s, n, p, cum) = (gi(v, 0)?, gi(v, 1)?, g(v, 2)?, gb(v, 3)?);
        check(s >= 0.0 && s <= n && (0.0..=1.0).contains(&p))?;
        Ok(if cum {
            binom_cdf(s, n, p)
        } else {
            dbinom_raw(s, n, p, 1.0 - p)
        })
    })
}

fn f_binom_inv(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (n, p, alpha) = (gi(v, 0)?, g(v, 1)?, g(v, 2)?);
        check(n >= 0.0 && (0.0..=1.0).contains(&p) && (0.0..=1.0).contains(&alpha))?;
        // Smallest k with CDF(k) >= alpha (binary search; the CDF is monotone in k).
        let (mut lo, mut hi) = (0.0f64, n);
        while lo < hi {
            let mid = libm::floor((lo + hi) / 2.0);
            if binom_cdf(mid, n, p) >= alpha {
                hi = mid;
            } else {
                lo = mid + 1.0;
            }
        }
        Ok(lo)
    })
}

fn f_binom_dist_range(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (n, p, s) = (gi(v, 0)?, g(v, 1)?, gi(v, 2)?);
        let s2 = if v.len() > 3 && !matches!(v[3], Value::Empty) {
            gi(v, 3)?
        } else {
            s
        };
        check(n >= 0.0 && (0.0..=1.0).contains(&p))?;
        check(s >= 0.0 && s <= n && s2 >= s && s2 <= n)?;
        if s2 - s <= 10_000.0 {
            let mut sum = 0.0;
            let mut k = s;
            while k <= s2 {
                sum += dbinom_raw(k, n, p, 1.0 - p);
                k += 1.0;
            }
            Ok(sum.min(1.0))
        } else {
            Ok((binom_cdf(s2, n, p) - binom_cdf(s - 1.0, n, p)).max(0.0))
        }
    })
}

fn f_poisson_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, m, cum) = (gi(v, 0)?, g(v, 1)?, gb(v, 2)?);
        check(x >= 0.0 && m >= 0.0)?;
        Ok(if cum {
            if m == 0.0 {
                1.0
            } else {
                gamma_inc(x + 1.0, m).1
            }
        } else {
            dpois_raw(x, m)
        })
    })
}

/// Hypergeometric probability of `x` successes in a sample of `n` from `r` successes and `b`
/// failures.
fn dhyper(x: f64, r: f64, b: f64, n: f64) -> f64 {
    let p = n / (r + b);
    let q = (r + b - n) / (r + b);
    let p1 = dbinom_raw(x, r, p, q);
    let p2 = dbinom_raw(n - x, b, p, q);
    let p3 = dbinom_raw(n, r + b, p, q);
    if p3 == 0.0 {
        0.0
    } else {
        p1 * p2 / p3
    }
}

/// Hypergeometric CDF P(X <= x) (R's phyper: sum of term ratios from the nearer tail).
fn phyper(x: f64, r: f64, b: f64, n: f64) -> f64 {
    let (mut x, mut r, mut b, mut lower) = (x, r, b, true);
    if x * (r + b) > n * r {
        std::mem::swap(&mut r, &mut b);
        x = n - x - 1.0;
        lower = false;
    }
    if x < 0.0 {
        return if lower { 0.0 } else { 1.0 };
    }
    if x >= r || x >= n {
        return if lower { 1.0 } else { 0.0 };
    }
    let d = dhyper(x, r, b, n);
    let (mut sum, mut term, mut k) = (0.0, 1.0, x);
    while k > 0.0 && term >= f64::EPSILON * sum {
        term *= k * (b - n + k) / (n + 1.0 - k) / (r + 1.0 - k);
        sum += term;
        k -= 1.0;
    }
    let pd = d * (1.0 + sum);
    if lower {
        pd.min(1.0)
    } else {
        (1.0 - pd).max(0.0)
    }
}

fn hypgeom(v: &[Value], cum: bool) -> R<f64> {
    let (s, n, m, pop) = (gi(v, 0)?, gi(v, 1)?, gi(v, 2)?, gi(v, 3)?);
    check(pop > 0.0 && n > 0.0 && n <= pop && m > 0.0 && m <= pop)?;
    check(s >= 0.0 && s <= n.min(m) && s >= (n - pop + m).max(0.0))?;
    Ok(if cum {
        phyper(s, m, pop - m, n)
    } else {
        dhyper(s, m, pop - m, n)
    })
}

fn f_hypgeom_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| hypgeom(v, gb(v, 4)?))
}

fn f_hypgeomdist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| hypgeom(v, false))
}

fn negbinom(v: &[Value], cum: bool) -> R<f64> {
    let (f, s, p) = (gi(v, 0)?, gi(v, 1)?, g(v, 2)?);
    check(f >= 0.0 && s >= 1.0 && (0.0..=1.0).contains(&p))?;
    Ok(if cum {
        beta_inc(p, 1.0 - p, s, f + 1.0).0
    } else {
        s / (s + f) * dbinom_raw(s, s + f, p, 1.0 - p)
    })
}

fn f_negbinom_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| negbinom(v, gb(v, 3)?))
}

fn f_negbinomdist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| negbinom(v, false))
}

// =============================================================================================
// Other continuous distributions.

fn f_expon_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, l, cum) = (g(v, 0)?, g(v, 1)?, gb(v, 2)?);
        check(x >= 0.0 && l > 0.0)?;
        Ok(if cum {
            -libm::expm1(-l * x)
        } else {
            l * libm::exp(-l * x)
        })
    })
}

fn f_gamma_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, al, be, cum) = (g(v, 0)?, g(v, 1)?, g(v, 2)?, gb(v, 3)?);
        check(x >= 0.0 && al > 0.0 && be > 0.0)?;
        Ok(if cum {
            gamma_inc(al, x / be).0
        } else {
            gamma_pdf(x, al, be)
        })
    })
}

fn f_gamma_inv(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (p, al, be) = (g(v, 0)?, g(v, 1)?, g(v, 2)?);
        check((0.0..1.0).contains(&p) && al > 0.0 && be > 0.0)?;
        if p == 0.0 {
            return Ok(0.0);
        }
        Ok(inv_cont(&|x| gamma_inc(al, x), p, 0.0, f64::INFINITY)? * be)
    })
}

/// (x, alpha, beta, A, B) for the BETA functions, with A/B defaults 0/1.
fn beta_args(v: &[Value], ia: usize) -> R<(f64, f64, f64, f64, f64)> {
    let lo = if v.len() > ia { g(v, ia)? } else { 0.0 };
    let hi = if v.len() > ia + 1 { g(v, ia + 1)? } else { 1.0 };
    let (x, al, be) = (g(v, 0)?, g(v, 1)?, g(v, 2)?);
    check(al > 0.0 && be > 0.0 && lo < hi)?;
    Ok((x, al, be, lo, hi))
}

fn beta_dist(v: &[Value], cum: bool, ia: usize) -> R<f64> {
    let (x, al, be, lo, hi) = beta_args(v, ia)?;
    check(x >= lo && x <= hi)?;
    let w = hi - lo;
    let (z, y) = ((x - lo) / w, (hi - x) / w);
    if cum {
        return Ok(beta_inc(z, y, al, be).0);
    }
    if z == 0.0 || y == 0.0 {
        let (e, s) = if z == 0.0 { (al, be) } else { (be, al) };
        return match e.partial_cmp(&1.0) {
            Some(std::cmp::Ordering::Less) => Err(ErrorKind::Num),
            Some(std::cmp::Ordering::Equal) => Ok(s / w),
            _ => Ok(0.0),
        };
    }
    Ok(libm::exp((al - 1.0) * libm::log(z) + (be - 1.0) * libm::log(y) - lbeta(al, be)) / w)
}

fn f_beta_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted_def(c, a, &[(4, 0.0), (5, 1.0)], |v| beta_dist(v, gb(v, 3)?, 4))
}

fn f_betadist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted_def(c, a, &[(3, 0.0), (4, 1.0)], |v| beta_dist(v, true, 3))
}

fn f_beta_inv(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted_def(c, a, &[(3, 0.0), (4, 1.0)], |v| {
        let (p, al, be, lo, hi) = beta_args(v, 3)?;
        check(p > 0.0 && p <= 1.0)?;
        if p == 1.0 {
            return Ok(hi);
        }
        let z = inv_cont(&|z| beta_inc(z, 1.0 - z, al, be), p, 0.0, 1.0)?;
        Ok(lo + z * (hi - lo))
    })
}

fn lognorm(v: &[Value], cum: bool) -> R<f64> {
    let (x, m, s) = (g(v, 0)?, g(v, 1)?, g(v, 2)?);
    check(x > 0.0 && s > 0.0)?;
    let z = (libm::log(x) - m) / s;
    Ok(if cum {
        norm_cdf(z)
    } else {
        norm_pdf(z) / (x * s)
    })
}

fn f_lognorm_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| lognorm(v, gb(v, 3)?))
}

fn f_lognormdist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| lognorm(v, true))
}

fn f_lognorm_inv(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (p, m, s) = (g(v, 0)?, g(v, 1)?, g(v, 2)?);
        check(p > 0.0 && p < 1.0 && s > 0.0)?;
        Ok(libm::exp(m + s * norm_inv(p)))
    })
}

fn f_weibull_dist(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let (x, al, be, cum) = (g(v, 0)?, g(v, 1)?, g(v, 2)?, gb(v, 3)?);
        check(x >= 0.0 && al > 0.0 && be > 0.0)?;
        let t = libm::pow(x / be, al);
        Ok(if cum {
            -libm::expm1(-t)
        } else {
            al / be * libm::pow(x / be, al - 1.0) * libm::exp(-t)
        })
    })
}

// =============================================================================================
// Special functions.

fn f_gamma(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let x = g(v, 0)?;
        check(!(x <= 0.0 && x == x.trunc()))?;
        Ok(libm::tgamma(x))
    })
}

fn f_gammaln(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let x = g(v, 0)?;
        check(x > 0.0)?;
        Ok(libm::lgamma(x))
    })
}

fn f_erf(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    if matches!(a.get(1), Some(Arg::Missing)) {
        return f_erf(c, &a[..1]);
    }
    lifted(c, a, |v| {
        let lo = g(v, 0)?;
        if v.len() > 1 {
            let hi = g(v, 1)?;
            Ok(libm::erf(hi) - libm::erf(lo))
        } else {
            Ok(libm::erf(lo))
        }
    })
}

fn f_erfc(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| Ok(libm::erfc(g(v, 0)?)))
}

fn f_fisher(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| {
        let x = g(v, 0)?;
        check(x > -1.0 && x < 1.0)?;
        Ok(libm::atanh(x))
    })
}

fn f_fisherinv(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, |v| Ok(libm::tanh(g(v, 0)?)))
}

// =============================================================================================
// Descriptive statistics.

fn covariance(c: &CallCtx<'_>, a: &[Arg], sample: bool) -> R<f64> {
    let p = pairs(c, &a[0], &a[1])?;
    let n = p.len();
    if n == 0 || (sample && n < 2) {
        return Err(ErrorKind::Div0);
    }
    let (_, _, _, sxy, _, _) = moments(&p);
    num_r(sxy / if sample { n - 1 } else { n } as f64)
}

fn f_covariance_p(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(covariance(c, a, false))
}

fn f_covariance_s(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(covariance(c, a, true))
}

fn f_steyx(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let p = try_v!(pairs(c, &a[0], &a[1]));
    if p.len() < 3 {
        return err(ErrorKind::Div0);
    }
    let (n, sxx, syy, sxy, _, _) = moments(&p);
    if sxx == 0.0 {
        return err(ErrorKind::Div0);
    }
    num(((syy - sxy * sxy / sxx).max(0.0) / (n - 2.0)).sqrt())
}

/// Sum of ((x - mean)/s)^k with s the sample (or population) standard deviation.
fn std_moment(xs: &[f64], k: i32, sample: bool) -> R<f64> {
    let m = mean(xs)?;
    let s = var(xs, sample)?.sqrt();
    if s == 0.0 {
        return Err(ErrorKind::Div0);
    }
    Ok(xs
        .iter()
        .fold(0.0, |a, x| a + libm::pow((x - m) / s, k as f64)))
}

fn f_skew(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let xs = try_v!(nums(c, a, false));
    if xs.len() < 3 {
        return err(ErrorKind::Div0);
    }
    let n = xs.len() as f64;
    r2v(std_moment(&xs, 3, true).map(|s| s * n / ((n - 1.0) * (n - 2.0))))
}

fn f_skew_p(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let xs = try_v!(nums(c, a, false));
    if xs.is_empty() {
        return err(ErrorKind::Div0);
    }
    let n = xs.len() as f64;
    r2v(std_moment(&xs, 3, false).map(|s| s / n))
}

fn f_kurt(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let xs = try_v!(nums(c, a, false));
    if xs.len() < 4 {
        return err(ErrorKind::Div0);
    }
    let n = xs.len() as f64;
    r2v(std_moment(&xs, 4, true).map(|s| {
        s * n * (n + 1.0) / ((n - 1.0) * (n - 2.0) * (n - 3.0))
            - 3.0 * (n - 1.0) * (n - 1.0) / ((n - 2.0) * (n - 3.0))
    }))
}

/// PERCENTRANK of `x` in sorted `v`, inclusive or exclusive, truncated to `sig` digits.
fn percentrank(v: &[f64], x: f64, sig: f64, inclusive: bool) -> R<f64> {
    check(sig >= 1.0)?;
    let n = v.len();
    if n == 0 {
        return Err(ErrorKind::Num);
    }
    if x < v[0] || x > v[n - 1] {
        return Err(ErrorKind::NA);
    }
    let less = v.partition_point(|&y| y < x);
    let nf = n as f64;
    let r = if v[less] == x {
        if inclusive {
            if n == 1 {
                1.0
            } else {
                less as f64 / (nf - 1.0)
            }
        } else {
            (less as f64 + 1.0) / (nf + 1.0)
        }
    } else {
        // v[less - 1] < x < v[less]; interpolate between their positions.
        let frac = (x - v[less - 1]) / (v[less] - v[less - 1]);
        if inclusive {
            (less as f64 - 1.0 + frac) / (nf - 1.0)
        } else {
            (less as f64 + frac) / (nf + 1.0)
        }
    };
    let f = libm::pow(10.0, sig.min(300.0));
    let y = r * f;
    Ok(libm::floor(y + y.abs() * 1e-12) / f)
}

fn percentrank_fn(c: &CallCtx<'_>, a: &[Arg], inclusive: bool) -> Value {
    let mut v = try_v!(data(c, &a[0]));
    v.sort_by(f64::total_cmp);
    let mut rest: Vec<Arg> = a[1..].to_vec();
    if matches!(rest.get(1), Some(Arg::Missing)) {
        rest[1] = Arg::Val(Value::Number(3.0));
    }
    lift(c, &rest, u64::MAX, &|w| {
        let r = g(w, 0).and_then(|x| {
            let sig = if w.len() > 1 { gi(w, 1)? } else { 3.0 };
            percentrank(&v, x, sig, inclusive)
        });
        r2v(r)
    })
}

fn f_percentrank_inc(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    percentrank_fn(c, a, true)
}

fn f_percentrank_exc(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    percentrank_fn(c, a, false)
}

fn f_trimmean(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let mut v = try_v!(data(c, &a[0]));
    v.sort_by(f64::total_cmp);
    lift(c, &a[1..], 1, &|w| {
        let r = g(w, 0).and_then(|pct| {
            check((0.0..1.0).contains(&pct) && !v.is_empty())?;
            let excl = libm::floor(v.len() as f64 * pct / 2.0) as usize;
            mean(&v[excl..v.len() - excl])
        });
        r2v(r)
    })
}

fn f_mode_mult(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let xs = try_v!(nums(c, a, false));
    let mut counts: Vec<(f64, usize)> = Vec::new();
    let mut idx: std::collections::HashMap<u64, usize> = Default::default();
    for &x in &xs {
        let key = if x == 0.0 { 0 } else { x.to_bits() };
        match idx.get(&key) {
            Some(&i) => counts[i].1 += 1,
            None => {
                idx.insert(key, counts.len());
                counts.push((x, 1));
            }
        }
    }
    let best = counts.iter().map(|c| c.1).max().unwrap_or(0);
    if best < 2 {
        return err(ErrorKind::NA);
    }
    let data: Vec<Value> = counts
        .iter()
        .filter(|c| c.1 == best)
        .map(|c| Value::Number(c.0))
        .collect();
    column(data)
}

fn column(data: Vec<Value>) -> Value {
    Value::Array(Arc::new(ArrayVal {
        rows: data.len() as u32,
        cols: 1,
        data,
    }))
}

fn f_frequency(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let xs = try_v!(data(c, &a[0]));
    let bins = try_v!(data(c, &a[1]));
    let mut order: Vec<usize> = (0..bins.len()).collect();
    order.sort_by(|&i, &j| bins[i].total_cmp(&bins[j]));
    let sorted: Vec<f64> = order.iter().map(|&i| bins[i]).collect();
    let mut counts = vec![0u64; bins.len() + 1];
    for x in xs {
        let k = sorted.partition_point(|&b| b < x);
        let slot = if k < sorted.len() {
            order[k]
        } else {
            bins.len()
        };
        counts[slot] += 1;
    }
    column(
        counts
            .into_iter()
            .map(|n| Value::Number(n as f64))
            .collect(),
    )
}

fn f_prob(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let p = pairs(c, &a[1], &a[0]).and_then(|p| {
        let mut sum = 0.0;
        for &(_, pr) in &p {
            check(pr > 0.0 && pr <= 1.0)?;
            sum += pr;
        }
        check((sum - 1.0).abs() <= 1e-9)?;
        Ok(p)
    });
    lift(c, &a[2..], u64::MAX, &|w| {
        let p = match &p {
            Ok(p) => p,
            Err(e) => return err(*e),
        };
        let r = g(w, 0).and_then(|lo| {
            let hi = if w.len() > 1 && !matches!(w[1], Value::Empty) {
                g(w, 1)?
            } else {
                lo
            };
            Ok(p.iter()
                .filter(|q| q.0 >= lo && q.0 <= hi)
                .fold(0.0, |s, q| s + q.1))
        });
        r2v(r)
    })
}

// =============================================================================================
// Regression.

fn f_forecast(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let line = pairs(c, &a[1], &a[2]).and_then(|p| {
        if p.is_empty() {
            return Err(ErrorKind::Div0);
        }
        let (_, sxx, _, sxy, mx, my) = moments(&p);
        if sxx == 0.0 {
            return Err(ErrorKind::Div0);
        }
        let b = sxy / sxx;
        Ok((b, my - b * mx))
    });
    lift(c, &a[..1], 1, &|w| match &line {
        Ok((b, a0)) => r2v(g(w, 0).map(|x| a0 + b * x)),
        Err(e) => err(*e),
    })
}

/// A dense numeric matrix (row-major).
struct Mat {
    rows: usize,
    cols: usize,
    d: Vec<f64>,
}

impl Mat {
    fn at(&self, r: usize, c: usize) -> f64 {
        self.d[r * self.cols + c]
    }
}

/// Reads an argument as a numeric matrix; any non-number cell => #VALUE! (errors propagate).
fn matrix(c: &CallCtx<'_>, a: &Arg) -> R<Mat> {
    let ar = Area::of(c, a);
    let (rows, cols) = (ar.rows(), ar.cols());
    if ar.eff_rows() < rows || ar.eff_cols() < cols || rows == 0 || cols == 0 {
        return Err(ErrorKind::Value);
    }
    let mut d = Vec::with_capacity((rows * cols) as usize);
    for r in 0..rows {
        for col in 0..cols {
            match ar.get(r, col) {
                Value::Number(n) => d.push(n),
                Value::Error(e) => return Err(e),
                _ => return Err(ErrorKind::Value),
            }
        }
    }
    Ok(Mat {
        rows: rows as usize,
        cols: cols as usize,
        d,
    })
}

/// How observations are laid out in known_y.
#[derive(Clone, Copy, PartialEq)]
enum Layout {
    /// known_y is a column: variables are the columns of known_x.
    Col,
    /// known_y is a row: variables are the rows of known_x.
    Row,
    /// Single variable with the same 2-D shape as known_y.
    Flat,
}

/// A regression problem: n observations of k variables.
struct Problem {
    y: Vec<f64>,
    /// x[j][i] = variable j, observation i.
    x: Vec<Vec<f64>>,
    layout: Layout,
}

fn problem(c: &CallCtx<'_>, a: &[Arg], log: bool) -> R<Problem> {
    let ym = matrix(c, &a[0])?;
    let mut y = ym.d.clone();
    if log {
        for v in &mut y {
            check(*v > 0.0)?;
            *v = libm::log(*v);
        }
    }
    let n = y.len();
    let layout = if ym.cols == 1 {
        Layout::Col
    } else if ym.rows == 1 {
        Layout::Row
    } else {
        Layout::Flat
    };
    let x = match a.get(1) {
        None | Some(Arg::Missing) => vec![(1..=n).map(|i| i as f64).collect()],
        Some(xa) => {
            let xm = matrix(c, xa)?;
            match layout {
                _ if xm.rows == ym.rows && xm.cols == ym.cols => vec![xm.d],
                Layout::Col if xm.rows == n => (0..xm.cols)
                    .map(|j| (0..n).map(|i| xm.at(i, j)).collect())
                    .collect(),
                Layout::Row if xm.cols == n => (0..xm.rows)
                    .map(|j| (0..n).map(|i| xm.at(j, i)).collect())
                    .collect(),
                _ => return Err(ErrorKind::Ref),
            }
        }
    };
    Ok(Problem { y, x, layout })
}

/// A least-squares fit.
struct Fit {
    /// Coefficients per variable (0 for dropped collinear variables).
    beta: Vec<f64>,
    b: f64,
    /// Standard errors per variable and of b (None without constant or when df = 0).
    se: Vec<f64>,
    se_b: f64,
    r2: f64,
    sey: f64,
    f: f64,
    df: f64,
    ssreg: f64,
    ssresid: f64,
}

/// Ordinary least squares by modified Gram-Schmidt (with re-orthogonalisation) on centred
/// columns when `konst`; collinear columns are dropped (coefficient 0, standard error 0).
fn ols(p: &Problem, konst: bool) -> R<Fit> {
    let n = p.y.len();
    let k = p.x.len();
    let nf = n as f64;
    let my = if konst {
        p.y.iter().sum::<f64>() / nf
    } else {
        0.0
    };
    let mx: Vec<f64> =
        p.x.iter()
            .map(|c| {
                if konst {
                    c.iter().sum::<f64>() / nf
                } else {
                    0.0
                }
            })
            .collect();
    let yc: Vec<f64> = p.y.iter().map(|v| v - my).collect();
    // Q columns and R (upper triangular over kept columns).
    let mut q: Vec<Vec<f64>> = Vec::new();
    let mut rmat: Vec<Vec<f64>> = Vec::new(); // rmat[kept j] = column j of R (len = kept so far + 1)
    let mut kept: Vec<usize> = Vec::new();
    for (j, col) in p.x.iter().enumerate() {
        let mut v: Vec<f64> = col.iter().map(|x| x - mx[j]).collect();
        let norm0 = v.iter().map(|x| x * x).sum::<f64>().sqrt();
        let mut rcol = vec![0.0; q.len() + 1];
        for _ in 0..2 {
            for (i, qi) in q.iter().enumerate() {
                let d: f64 = qi.iter().zip(&v).map(|(a, b)| a * b).sum();
                rcol[i] += d;
                for (vv, qq) in v.iter_mut().zip(qi) {
                    *vv -= d * qq;
                }
            }
        }
        let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
        if norm0 == 0.0 || norm <= 1e-12 * norm0 {
            continue;
        }
        for vv in &mut v {
            *vv /= norm;
        }
        rcol[q.len()] = norm;
        q.push(v);
        rmat.push(rcol);
        kept.push(j);
    }
    let m = q.len();
    // Solve R c = Q^T y.
    let qty: Vec<f64> = q
        .iter()
        .map(|qi| qi.iter().zip(&yc).map(|(a, b)| a * b).sum())
        .collect();
    let mut coef = vec![0.0; m];
    for i in (0..m).rev() {
        let mut s = qty[i];
        for (j, cj) in coef.iter().enumerate().skip(i + 1) {
            s -= rmat[j][i] * cj;
        }
        coef[i] = s / rmat[i][i];
    }
    let mut beta = vec![0.0; k];
    for (i, &j) in kept.iter().enumerate() {
        beta[j] = coef[i];
    }
    let b = if konst {
        my - beta.iter().zip(&mx).map(|(b, m)| b * m).sum::<f64>()
    } else {
        0.0
    };
    let (mut ssresid, mut ssreg) = (0.0, 0.0);
    for i in 0..n {
        let fit = b + (0..k).map(|j| beta[j] * p.x[j][i]).sum::<f64>();
        let e = p.y[i] - fit;
        ssresid += e * e;
        let d = if konst { fit - my } else { fit };
        ssreg += d * d;
    }
    let df = n as f64 - m as f64 - if konst { 1.0 } else { 0.0 };
    let sey = if df > 0.0 {
        (ssresid / df).sqrt()
    } else {
        f64::NAN
    };
    // R^-1 (upper triangular) for the standard errors.
    let mut rinv = vec![vec![0.0; m]; m]; // rinv[row][col]
    for col in 0..m {
        rinv[col][col] = 1.0 / rmat[col][col];
        for row in (0..col).rev() {
            let mut s = 0.0;
            for t in row + 1..=col {
                s += rmat[t][row] * rinv[t][col];
            }
            rinv[row][col] = -s / rmat[row][row];
        }
    }
    let mut se = vec![0.0; k];
    for (i, &j) in kept.iter().enumerate() {
        let d: f64 = rinv[i].iter().map(|v| v * v).sum();
        se[j] = sey * d.sqrt();
    }
    let se_b = if konst {
        // v = R^-T xbar (over kept columns).
        let xb: Vec<f64> = kept.iter().map(|&j| mx[j]).collect();
        let mut s = 0.0;
        for col in 0..m {
            let v: f64 = rinv
                .iter()
                .zip(&xb)
                .take(col + 1)
                .map(|(r, x)| r[col] * x)
                .sum();
            s += v * v;
        }
        sey * (1.0 / nf + s).sqrt()
    } else {
        f64::NAN
    };
    let r2 = if ssreg + ssresid == 0.0 {
        f64::NAN
    } else {
        ssreg / (ssreg + ssresid)
    };
    let f = if m == 0 || df <= 0.0 {
        f64::NAN
    } else {
        (ssreg / m as f64) / (ssresid / df)
    };
    Ok(Fit {
        beta,
        b,
        se,
        se_b,
        r2,
        sey,
        f,
        df,
        ssreg,
        ssresid,
    })
}

fn opt_bool_arg(c: &CallCtx<'_>, a: &[Arg], i: usize) -> R<bool> {
    match a.get(i) {
        None | Some(Arg::Missing) => Ok(true),
        Some(x) => arg_bool(c, x),
    }
}

fn linest_impl(c: &CallCtx<'_>, a: &[Arg], log: bool) -> R<Value> {
    let p = problem(c, a, log)?;
    let konst = opt_bool_arg(c, a, 2)?;
    let stats = match a.get(3) {
        None | Some(Arg::Missing) => false,
        Some(x) => arg_bool(c, x)?,
    };
    let fit = ols(&p, konst)?;
    let k = fit.beta.len();
    let cols = k + 1;
    let tr = |x: f64| if log { libm::exp(x) } else { x };
    let mut data = Vec::new();
    for j in (0..k).rev() {
        data.push(num(tr(fit.beta[j])));
    }
    data.push(num(tr(fit.b)));
    if stats {
        let na = || Value::Error(ErrorKind::NA);
        for j in (0..k).rev() {
            data.push(num(fit.se[j]));
        }
        data.push(if konst { num(fit.se_b) } else { na() });
        data.push(num(fit.r2));
        data.push(num(fit.sey));
        data.extend((2..cols).map(|_| na()));
        data.push(num(fit.f));
        data.push(num(fit.df));
        data.extend((2..cols).map(|_| na()));
        data.push(num(fit.ssreg));
        data.push(num(fit.ssresid));
        data.extend((2..cols).map(|_| na()));
    }
    Ok(Value::Array(Arc::new(ArrayVal {
        rows: if stats { 5 } else { 1 },
        cols: cols as u32,
        data,
    })))
}

fn f_linest(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    try_v!(linest_impl(c, a, false))
}

fn f_logest(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    try_v!(linest_impl(c, a, true))
}

fn trend_impl(c: &CallCtx<'_>, a: &[Arg], log: bool) -> R<Value> {
    let p = problem(c, a, log)?;
    let konst = opt_bool_arg(c, a, 3)?;
    let fit = ols(&p, konst)?;
    let k = fit.beta.len();
    let tr = |x: f64| if log { libm::exp(x) } else { x };
    let new_x = match a.get(2) {
        Some(na) if !matches!(na, Arg::Missing) => Some(matrix(c, na)?),
        _ => None,
    };
    let (rows, cols, data): (usize, usize, Vec<Value>) = match new_x {
        None => {
            // Fitted values at the known x, in known_y's shape.
            let ym = Area::of(c, &a[0]);
            let n = p.y.len();
            let data = (0..n)
                .map(|i| {
                    num(tr(
                        fit.b + (0..k).map(|j| fit.beta[j] * p.x[j][i]).sum::<f64>()
                    ))
                })
                .collect();
            (ym.rows() as usize, ym.cols() as usize, data)
        }
        Some(m) if k == 1 => (
            m.rows,
            m.cols,
            m.d.iter()
                .map(|x| num(tr(fit.b + fit.beta[0] * x)))
                .collect(),
        ),
        Some(m) => match p.layout {
            Layout::Col if m.cols == k => (
                m.rows,
                1,
                (0..m.rows)
                    .map(|i| {
                        num(tr(
                            fit.b + (0..k).map(|j| fit.beta[j] * m.at(i, j)).sum::<f64>()
                        ))
                    })
                    .collect(),
            ),
            Layout::Row if m.rows == k => (
                1,
                m.cols,
                (0..m.cols)
                    .map(|i| {
                        num(tr(
                            fit.b + (0..k).map(|j| fit.beta[j] * m.at(j, i)).sum::<f64>()
                        ))
                    })
                    .collect(),
            ),
            _ => return Err(ErrorKind::Ref),
        },
    };
    Ok(Value::Array(Arc::new(ArrayVal {
        rows: rows as u32,
        cols: cols as u32,
        data,
    })))
}

fn f_trend(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    try_v!(trend_impl(c, a, false))
}

fn f_growth(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    try_v!(trend_impl(c, a, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use vg_core::ErrorKind::{Div0, Num, Ref, NA};

    #[track_caller]
    fn close(v: Value, want: f64, tol: f64) {
        match v {
            Value::Number(x) => assert!(
                (x - want).abs() <= tol * want.abs().max(1e-300),
                "got {x}, want {want}"
            ),
            other => panic!("got {other:?}, want {want}"),
        }
    }

    #[track_caller]
    fn call(name: &str, args: &[f64]) -> Value {
        let a: Vec<Arg> = args.iter().map(|x| n(*x)).collect();
        Mock::new().call(name, &a)
    }

    #[test]
    fn special_functions_core() {
        assert!((norm_inv(0.975) - 1.959_963_984_540_054).abs() < 1e-15);
        assert!((norm_inv(0.5)).abs() < 1e-16);
        for &p in &[
            1e-300,
            1e-20,
            1e-10,
            0.001,
            0.02425,
            0.3,
            0.7,
            0.99,
            1.0 - 1e-12,
        ] {
            let x = norm_inv(p);
            let back = norm_cdf(x);
            assert!((back - p).abs() <= 1e-14 * p.min(1.0 - p).max(1e-300) * 10.0 + 1e-17);
        }
        // Incomplete gamma: P(1, x) = 1 - e^-x.
        for &x in &[0.1, 1.0, 5.0, 30.0] {
            let (p, q) = gamma_inc(1.0, x);
            assert!((p - (1.0 - (-x).exp())).abs() < 1e-15);
            assert!((q - (-x).exp()).abs() < 1e-15 * (-x).exp().max(1e-300) * 10.0);
        }
        // Large shape: P(a, a) ~ 0.5 + 1/(3 sqrt(2 pi a)).
        let (p, _) = gamma_inc(1e4, 1e4);
        assert!((p - 0.501_329_8).abs() < 1e-6, "{p}");
        // I_x(1, b) = 1 - (1-x)^b.
        let (i, _) = beta_inc(0.3, 0.7, 1.0, 3.0);
        assert!((i - (1.0 - 0.7f64.powi(3))).abs() < 1e-15);
        // dbinom against direct formula.
        let d = dbinom_raw(6.0, 10.0, 0.5, 0.5);
        assert!((d - 210.0 / 1024.0).abs() < 1e-15);
        assert!((dpois_raw(2.0, 5.0) - 12.5 * (-5.0f64).exp()).abs() < 1e-16);
        assert!(
            (lbeta(30.0, 0.5) - (libm::lgamma(30.0) + libm::lgamma(0.5) - libm::lgamma(30.5)))
                .abs()
                < 1e-12
        );
    }

    #[test]
    fn normal_docs() {
        close(
            call("NORM.DIST", &[42.0, 40.0, 1.5, 1.0]),
            0.908_788_780_274_132,
            1e-12,
        );
        close(
            call("NORM.DIST", &[42.0, 40.0, 1.5, 0.0]),
            0.109_340_049_783_996,
            1e-12,
        );
        close(call("NORM.INV", &[0.908789, 40.0, 1.5]), 42.000_002, 1e-7);
        close(call("NORM.S.DIST", &[1.333333, 1.0]), 0.908_788_726, 1e-8);
        close(call("NORM.S.INV", &[0.908789]), 1.333_334_673, 1e-8);
        close(call("NORMSDIST", &[1.333333]), 0.908_788_726, 1e-8);
        close(
            call("STANDARDIZE", &[42.0, 40.0, 1.5]),
            1.333_333_333_333_33,
            1e-12,
        );
        assert_eq!(call("NORM.DIST", &[1.0, 0.0, 0.0, 1.0]), ve(Num));
        assert_eq!(call("NORM.INV", &[0.0, 0.0, 1.0]), ve(Num));
        assert_eq!(call("NORM.S.INV", &[1.0]), ve(Num));
        close(call("PHI", &[0.75]), 0.301_137_432_2, 1e-9);
        close(call("GAUSS", &[2.0]), 0.477_249_868_051_821, 1e-12);
        close(
            call("CONFIDENCE.NORM", &[0.05, 2.5, 50.0]),
            0.692_951_912,
            1e-8,
        );
        close(
            call("CONFIDENCE.T", &[0.05, 1.0, 50.0]),
            0.284_196_855,
            1e-8,
        );
        assert_eq!(call("CONFIDENCE.T", &[0.05, 1.0, 1.0]), ve(Div0));
    }

    #[test]
    fn t_docs() {
        close(call("T.DIST", &[60.0, 1.0, 1.0]), 0.994_695_33, 1e-8);
        close(call("T.DIST", &[8.0, 3.0, 0.0]), 0.000_736_91, 1e-5);
        close(call("T.DIST.2T", &[1.959999998, 60.0]), 0.054_644_93, 1e-7);
        close(call("T.DIST.RT", &[1.959999998, 60.0]), 0.027_322_465, 1e-7);
        close(
            call("TDIST", &[1.959999998, 60.0, 1.0]),
            0.027_322_465,
            1e-7,
        );
        close(call("T.INV", &[0.75, 2.0]), (2.0f64 / 3.0).sqrt(), 1e-12);
        close(call("T.INV.2T", &[0.546449, 60.0]), 0.606_533, 1e-6);
        close(call("TINV", &[0.546449, 60.0]), 0.606_533, 1e-6);
        close(call("T.INV", &[0.25, 2.0]), -(2.0f64 / 3.0).sqrt(), 1e-12);
        // df = 1 is Cauchy: tan(pi (p - 1/2)).
        close(call("T.INV", &[0.9, 1.0]), (PI * 0.4).tan(), 1e-12);
        assert_eq!(call("T.DIST.2T", &[-1.0, 2.0]), ve(Num));
        assert_eq!(call("T.DIST", &[1.0, 0.5, 1.0]), ve(Num));
        assert_eq!(call("TDIST", &[1.0, 2.0, 3.0]), ve(Num));
        close(call("T.DIST.RT", &[-1.0, 1.0]), 0.75, 1e-14);
    }

    #[test]
    fn t_test_docs() {
        let mut m = Mock::new();
        m.col("A1", [3., 4., 5., 8., 9., 1., 2., 4., 5.].map(vn).to_vec());
        m.col(
            "B1",
            [6., 19., 3., 2., 14., 4., 5., 17., 1.].map(vn).to_vec(),
        );
        close(
            m.call("T.TEST", &[r("A1:A9"), r("B1:B9"), n(2.0), n(1.0)]),
            0.196_016,
            1e-5,
        );
        let two = m.call("T.TEST", &[r("A1:A9"), r("B1:B9"), n(2.0), n(2.0)]);
        let three = m.call("T.TEST", &[r("A1:A9"), r("B1:B9"), n(2.0), n(3.0)]);
        assert!(matches!(two, Value::Number(_)) && matches!(three, Value::Number(_)));
        assert_eq!(
            m.call("T.TEST", &[r("A1:A9"), r("B1:B9"), n(3.0), n(1.0)]),
            ve(Num)
        );
        assert_eq!(
            m.call("T.TEST", &[r("A1:A9"), r("B1:B8"), n(2.0), n(1.0)]),
            ve(NA)
        );
    }

    #[test]
    fn chisq_f_docs() {
        close(call("CHISQ.DIST", &[0.5, 1.0, 1.0]), 0.520_499_877_8, 1e-9);
        close(call("CHISQ.DIST", &[2.0, 3.0, 0.0]), 0.207_553_75, 1e-7);
        close(
            call("CHISQ.DIST.RT", &[18.307, 10.0]),
            0.050_000_589_5,
            1e-7,
        );
        close(call("CHISQ.INV", &[0.93, 1.0]), 3.283_020_287, 1e-9);
        close(call("CHISQ.INV", &[0.6, 2.0]), 1.832_581_464, 1e-9);
        close(call("CHISQ.INV.RT", &[0.050001, 10.0]), 18.306_973_46, 1e-9);
        close(call("F.DIST", &[15.2069, 6.0, 4.0, 1.0]), 0.99, 1e-6);
        close(call("F.DIST", &[15.2069, 6.0, 4.0, 0.0]), 0.001_223_8, 1e-4);
        close(call("F.DIST.RT", &[15.2068649, 6.0, 4.0]), 0.01, 1e-6);
        close(call("F.INV", &[0.01, 6.0, 4.0]), 0.109_309_914, 1e-7);
        close(call("F.INV.RT", &[0.01, 6.0, 4.0]), 15.206_864_9, 1e-8);
        let mut m = Mock::new();
        m.col("A1", [6., 7., 9., 15., 21.].map(vn).to_vec());
        m.col("B1", [20., 28., 31., 38., 40.].map(vn).to_vec());
        close(
            m.call("F.TEST", &[r("A1:A5"), r("B1:B5")]),
            0.648_317_85,
            1e-7,
        );
        m.row("D1", vec![vn(58.0), vn(35.0)]);
        m.row("D2", vec![vn(11.0), vn(25.0)]);
        m.row("D3", vec![vn(10.0), vn(23.0)]);
        m.row("F1", vec![vn(45.35), vn(47.65)]);
        m.row("F2", vec![vn(17.56), vn(18.44)]);
        m.row("F3", vec![vn(16.09), vn(16.91)]);
        close(
            m.call("CHISQ.TEST", &[r("D1:E3"), r("F1:G3")]),
            0.000_308_2,
            1e-3,
        );
        assert_eq!(m.call("CHISQ.TEST", &[r("D1:E3"), r("F1:G2")]), ve(NA));
    }

    #[test]
    fn discrete_docs() {
        close(
            call("BINOM.DIST", &[6.0, 10.0, 0.5, 0.0]),
            0.205_078_125,
            1e-14,
        );
        close(call("BINOM.DIST", &[6.0, 10.0, 0.5, 1.0]), 0.828_125, 1e-14);
        assert_num(call("BINOM.INV", &[6.0, 0.5, 0.75]), 4.0);
        assert_num(call("CRITBINOM", &[6.0, 0.5, 0.75]), 4.0);
        close(
            call("BINOM.DIST.RANGE", &[60.0, 0.75, 48.0]),
            0.083_974_967,
            1e-6,
        );
        close(
            call("BINOM.DIST.RANGE", &[60.0, 0.75, 45.0, 50.0]),
            0.523_629_793_471_887,
            1e-12,
        );
        close(call("POISSON.DIST", &[2.0, 5.0, 1.0]), 0.124_652_019, 1e-8);
        close(call("POISSON.DIST", &[2.0, 5.0, 0.0]), 0.084_224_337, 1e-8);
        close(
            call("HYPGEOM.DIST", &[1.0, 4.0, 8.0, 20.0, 1.0]),
            0.465_428_277,
            1e-8,
        );
        close(
            call("HYPGEOM.DIST", &[1.0, 4.0, 8.0, 20.0, 0.0]),
            0.363_261_094,
            1e-8,
        );
        close(
            call("NEGBINOM.DIST", &[10.0, 5.0, 0.25, 1.0]),
            0.313_514_058,
            1e-8,
        );
        close(
            call("NEGBINOM.DIST", &[10.0, 5.0, 0.25, 0.0]),
            0.055_048_660,
            1e-7,
        );
        assert_eq!(call("BINOM.DIST", &[11.0, 10.0, 0.5, 0.0]), ve(Num));
        assert_eq!(call("HYPGEOM.DIST", &[5.0, 4.0, 8.0, 20.0, 0.0]), ve(Num));
        // Hypergeometric CDF summed directly.
        let mut s = 0.0;
        for k in 0..=3 {
            s += dhyper(k as f64, 30.0, 70.0, 20.0);
        }
        close(
            call("HYPGEOM.DIST", &[3.0, 20.0, 30.0, 100.0, 1.0]),
            s,
            1e-12,
        );
        let mut s = 0.0;
        for k in 0..=9 {
            s += dhyper(k as f64, 30.0, 70.0, 20.0);
        }
        close(
            call("HYPGEOM.DIST", &[9.0, 20.0, 30.0, 100.0, 1.0]),
            s,
            1e-12,
        );
    }

    #[test]
    fn continuous_docs() {
        close(call("EXPON.DIST", &[0.2, 10.0, 1.0]), 0.864_664_717, 1e-9);
        close(call("EXPON.DIST", &[0.2, 10.0, 0.0]), 1.353_352_832, 1e-9);
        close(
            call("GAMMA.DIST", &[10.00001131, 9.0, 2.0, 0.0]),
            0.032_639,
            1e-4,
        );
        close(
            call("GAMMA.DIST", &[10.00001131, 9.0, 2.0, 1.0]),
            0.068_094,
            1e-4,
        );
        close(call("GAMMA.INV", &[0.068094, 9.0, 2.0]), 10.000_011_2, 1e-6);
        close(
            call("BETA.DIST", &[2.0, 8.0, 10.0, 1.0, 1.0, 3.0]),
            0.685_470_581,
            1e-8,
        );
        close(
            call("BETA.DIST", &[2.0, 8.0, 10.0, 0.0, 1.0, 3.0]),
            1.483_764_648,
            1e-8,
        );
        close(
            call("BETA.INV", &[0.685470581, 8.0, 10.0, 1.0, 3.0]),
            2.0,
            1e-8,
        );
        close(
            call("LOGNORM.DIST", &[4.0, 3.5, 1.2, 1.0]),
            0.039_083_556,
            1e-7,
        );
        close(
            call("LOGNORM.DIST", &[4.0, 3.5, 1.2, 0.0]),
            0.017_617_597,
            1e-7,
        );
        close(
            call("LOGNORM.INV", &[0.039084, 3.5, 1.2]),
            4.000_025_2,
            1e-7,
        );
        close(
            call("WEIBULL.DIST", &[105.0, 20.0, 100.0, 1.0]),
            0.929_581,
            1e-6,
        );
        close(
            call("WEIBULL.DIST", &[105.0, 20.0, 100.0, 0.0]),
            0.035_589,
            1e-4,
        );
        assert_eq!(call("BETA.DIST", &[4.0, 8.0, 10.0, 1.0, 1.0, 3.0]), ve(Num));
        assert_eq!(call("GAMMA.DIST", &[-1.0, 9.0, 2.0, 1.0]), ve(Num));
    }

    #[test]
    fn special_docs() {
        close(call("GAMMA", &[2.5]), 1.329_340_388, 1e-9);
        close(call("GAMMA", &[-3.75]), 0.267_866_129, 1e-8);
        assert_eq!(call("GAMMA", &[0.0]), ve(Num));
        assert_eq!(call("GAMMA", &[-2.0]), ve(Num));
        close(call("GAMMALN", &[4.0]), 6f64.ln(), 1e-14);
        assert_eq!(call("GAMMALN", &[0.0]), ve(Num));
        close(call("ERF", &[0.745]), 0.707_928_920, 1e-8);
        close(call("ERF", &[0.0, 1.0]), 0.842_700_793, 1e-8);
        close(call("ERFC", &[1.0]), 0.157_299_207, 1e-8);
        close(call("FISHER", &[0.75]), 0.972_955_074, 1e-8);
        close(call("FISHERINV", &[0.972955]), 0.749_999_967, 1e-7);
        assert_eq!(call("FISHER", &[1.0]), ve(Num));
    }

    #[test]
    fn descriptive_docs() {
        let mut m = Mock::new();
        m.col(
            "A1",
            [3., 4., 5., 2., 3., 4., 5., 6., 4., 7.].map(vn).to_vec(),
        );
        close(m.call("SKEW", &[r("A1:A10")]), 0.359_543, 1e-5);
        close(m.call("SKEW.P", &[r("A1:A10")]), 0.303_193_3, 1e-6);
        close(m.call("KURT", &[r("A1:A10")]), -0.151_799_637, 1e-7);
        assert_eq!(m.call("SKEW", &[n(1.0), n(2.0)]), ve(Div0));
        let mut m = Mock::new();
        m.col("A1", [3., 2., 4., 5., 6.].map(vn).to_vec());
        m.col("B1", [9., 7., 12., 15., 17.].map(vn).to_vec());
        assert_num(m.call("COVARIANCE.P", &[r("A1:A5"), r("B1:B5")]), 5.2);
        assert_num(m.call("COVAR", &[r("A1:A5"), r("B1:B5")]), 5.2);
        assert_num(
            m.call(
                "COVARIANCE.S",
                &[
                    arr(vec![vec![vn(2.), vn(4.), vn(8.)]]),
                    arr(vec![vec![vn(5.), vn(11.), vn(12.)]]),
                ],
            ),
            29.0 / 3.0,
        );
        let mut m = Mock::new();
        m.col("A1", [2., 3., 9., 1., 8., 7., 5.].map(vn).to_vec());
        m.col("B1", [6., 5., 11., 7., 5., 4., 4.].map(vn).to_vec());
        close(
            m.call("STEYX", &[r("A1:A7"), r("B1:B7")]),
            3.305_718_950,
            1e-8,
        );
    }

    #[test]
    fn percentrank_trimmean_mode() {
        let mut m = Mock::new();
        m.col(
            "A1",
            [13., 12., 11., 8., 4., 3., 2., 1., 1., 1.].map(vn).to_vec(),
        );
        assert_num(m.call("PERCENTRANK.INC", &[r("A1:A10"), n(2.0)]), 0.333);
        assert_num(m.call("PERCENTRANK.INC", &[r("A1:A10"), n(4.0)]), 0.555);
        assert_num(m.call("PERCENTRANK.INC", &[r("A1:A10"), n(8.0)]), 0.666);
        assert_num(m.call("PERCENTRANK", &[r("A1:A10"), n(5.0)]), 0.583);
        assert_eq!(m.call("PERCENTRANK", &[r("A1:A10"), n(14.0)]), ve(NA));
        let mut m = Mock::new();
        m.col("A1", [1., 2., 3., 6., 6., 6., 7., 8., 9.].map(vn).to_vec());
        assert_num(m.call("PERCENTRANK.EXC", &[r("A1:A9"), n(7.0)]), 0.7);
        assert_num(m.call("PERCENTRANK.EXC", &[r("A1:A9"), n(5.43)]), 0.381);
        assert_num(
            m.call("PERCENTRANK.EXC", &[r("A1:A9"), n(5.43), n(1.0)]),
            0.3,
        );
        let mut m = Mock::new();
        m.col(
            "A1",
            [4., 5., 6., 7., 2., 3., 4., 5., 1., 2., 3.]
                .map(vn)
                .to_vec(),
        );
        close(
            m.call("TRIMMEAN", &[r("A1:A11"), n(0.2)]),
            34.0 / 9.0,
            1e-12,
        );
        assert_eq!(m.call("TRIMMEAN", &[r("A1:A11"), n(1.0)]), ve(Num));
        let mut m = Mock::new();
        m.col(
            "A1",
            [1., 2., 3., 4., 3., 2., 1., 2., 3., 5., 6., 1.]
                .map(vn)
                .to_vec(),
        );
        assert_eq!(
            m.call("MODE.MULT", &[r("A1:A12")]),
            arrv(vec![vec![vn(1.)], vec![vn(2.)], vec![vn(3.)]])
        );
        assert_eq!(m.call("MODE.MULT", &[n(1.0), n(2.0)]), ve(NA));
    }

    #[test]
    fn frequency_prob() {
        let mut m = Mock::new();
        m.col(
            "A1",
            [79., 85., 78., 85., 50., 81., 95., 88., 97.]
                .map(vn)
                .to_vec(),
        );
        m.col("B1", [70., 79., 89.].map(vn).to_vec());
        assert_eq!(
            m.call("FREQUENCY", &[r("A1:A9"), r("B1:B3")]),
            arrv(vec![vec![vn(1.)], vec![vn(2.)], vec![vn(4.)], vec![vn(2.)]])
        );
        m.col("C1", [89., 70., 79.].map(vn).to_vec());
        assert_eq!(
            m.call("FREQUENCY", &[r("A1:A9"), r("C1:C3")]),
            arrv(vec![vec![vn(4.)], vec![vn(1.)], vec![vn(2.)], vec![vn(2.)]])
        );
        let mut m = Mock::new();
        m.col("A1", [0., 1., 2., 3.].map(vn).to_vec());
        m.col("B1", [0.2, 0.3, 0.1, 0.4].map(vn).to_vec());
        close(
            m.call("PROB", &[r("A1:A4"), r("B1:B4"), n(2.0)]),
            0.1,
            1e-14,
        );
        close(
            m.call("PROB", &[r("A1:A4"), r("B1:B4"), n(1.0), n(3.0)]),
            0.8,
            1e-14,
        );
        m.set("B4", vn(0.5));
        assert_eq!(m.call("PROB", &[r("A1:A4"), r("B1:B4"), n(2.0)]), ve(Num));
    }

    fn get(v: &Value, r: usize, c: usize) -> f64 {
        match v {
            Value::Array(a) => match &a.data[r * a.cols as usize + c] {
                Value::Number(x) => *x,
                o => panic!("{o:?}"),
            },
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn regression_docs() {
        let mut m = Mock::new();
        m.col("A1", [1., 9., 5., 7.].map(vn).to_vec());
        m.col("B1", [0., 4., 2., 3.].map(vn).to_vec());
        let v = m.call("LINEST", &[r("A1:A4"), r("B1:B4")]);
        assert!((get(&v, 0, 0) - 2.0).abs() < 1e-12 && (get(&v, 0, 1) - 1.0).abs() < 1e-12);
        let mut m = Mock::new();
        m.col("A1", [6., 7., 9., 15., 21.].map(vn).to_vec());
        m.col("B1", [20., 28., 31., 38., 40.].map(vn).to_vec());
        close(
            m.call("FORECAST", &[n(30.0), r("A1:A5"), r("B1:B5")]),
            10.607_253,
            1e-7,
        );
        // Multiple regression (Microsoft's LINEST example 4).
        let mut m = Mock::new();
        let rows = [
            [2310., 2., 2., 20., 142000.],
            [2333., 2., 2., 12., 144000.],
            [2356., 3., 1.5, 33., 151000.],
            [2379., 3., 2., 43., 150000.],
            [2402., 2., 3., 53., 139000.],
            [2425., 4., 2., 23., 169000.],
            [2448., 2., 1.5, 99., 126000.],
            [2471., 2., 2., 34., 142900.],
            [2494., 3., 3., 23., 163000.],
            [2517., 4., 4., 55., 169000.],
            [2540., 2., 3., 22., 149000.],
        ];
        for (i, row) in rows.iter().enumerate() {
            m.row(&format!("A{}", i + 1), row.iter().map(|x| vn(*x)).collect());
        }
        let v = m.call("LINEST", &[r("E1:E11"), r("A1:D11"), b(true), b(true)]);
        let want = [
            -234.2371645,
            2553.21066,
            12529.76817,
            27.64138737,
            52317.83051,
        ];
        for (j, w) in want.iter().enumerate() {
            assert!(
                (get(&v, 0, j) - w).abs() < 1e-6 * w.abs(),
                "{j}: {}",
                get(&v, 0, j)
            );
        }
        assert!((get(&v, 2, 0) - 0.996747993).abs() < 1e-8);
        assert!((get(&v, 2, 1) - 970.5784629).abs() < 1e-5);
        assert!((get(&v, 3, 0) - 459.7536742).abs() < 1e-5);
        assert_eq!(get(&v, 3, 1), 6.0);
        assert!((get(&v, 4, 0) - 1732393319.0).abs() < 1.0);
        assert!((get(&v, 4, 1) - 5652135.316).abs() < 1e-2);
        // Standard errors from the same docs example.
        let se = [
            13.26801148,
            530.6691519,
            400.0668382,
            5.429374042,
            12237.3616,
        ];
        for (j, w) in se.iter().enumerate() {
            assert!(
                (get(&v, 1, j) - w).abs() < 1e-6 * w.abs(),
                "se {j}: {}",
                get(&v, 1, j)
            );
        }
        if let Value::Array(a) = &v {
            assert_eq!(a.data[12], ve(NA));
        }
    }

    #[test]
    fn trend_growth_logest() {
        let mut m = Mock::new();
        m.col(
            "A1",
            [33100., 47300., 69000., 102000., 150000., 220000.]
                .map(vn)
                .to_vec(),
        );
        m.col("B1", [11., 12., 13., 14., 15., 16.].map(vn).to_vec());
        let v = m.call("LOGEST", &[r("A1:A6"), r("B1:B6")]);
        assert!((get(&v, 0, 0) - 1.463275628).abs() < 1e-8);
        assert!((get(&v, 0, 1) - 495.3047702).abs() < 1e-5);
        let g = m.call(
            "GROWTH",
            &[
                r("A1:A6"),
                r("B1:B6"),
                arr(vec![vec![vn(17.)], vec![vn(18.)]]),
            ],
        );
        assert!(
            (get(&g, 0, 0) - 320196.7184).abs() < 1e-3,
            "{}",
            get(&g, 0, 0)
        );
        assert!((get(&g, 1, 0) - 468536.054).abs() < 1e-2);
        let mut m = Mock::new();
        m.col(
            "A1",
            [3100., 4500., 4400., 5400., 7500., 8100.].map(vn).to_vec(),
        );
        let t = m.call(
            "TREND",
            &[r("A1:A6"), Arg::Missing, arr(vec![vec![vn(9.0)]])],
        );
        assert!((get(&t, 0, 0) - 11000.0).abs() < 1e-8);
        let t = m.call("TREND", &[r("A1:A6")]);
        if let Value::Array(a) = &t {
            assert_eq!((a.rows, a.cols), (6, 1));
        }
        m.col("B1", [1., 2., 3.].map(vn).to_vec());
        assert_eq!(m.call("LINEST", &[r("A1:A6"), r("B1:B3")]), ve(Ref));
        m.set("A3", vt("x"));
        assert_eq!(m.call("LINEST", &[r("A1:A6")]), ve(ErrorKind::Value));
    }

    #[test]
    fn z_test() {
        let mut m = Mock::new();
        m.col(
            "A1",
            [3.0, 6.0, 7.0, 8.0, 6.0, 5.0, 4.0, 2.0, 1.0, 9.0]
                .iter()
                .map(|x| vn(*x))
                .collect(),
        );
        // Excel docs, Z.TEST: Z.TEST(A2:A11,4) = 0.090574; Z.TEST(A2:A11,6) = 0.863043.
        close(m.call("Z.TEST", &[r("A1:A10"), n(4.0)]), 0.090574, 1e-5);
        close(m.call("ZTEST", &[r("A1:A10"), n(6.0)]), 0.863043, 1e-5);
        // Explicit sigma: mean 5.1, sigma 2 => z = (5.1-4)/(2/sqrt(10)).
        close(
            m.call("Z.TEST", &[r("A1:A10"), n(4.0), n(2.0)]),
            0.040995,
            1e-4,
        );
        assert_eq!(m.call("Z.TEST", &[r("Q1:Q3"), n(4.0)]), ve(NA));
        assert_eq!(m.call("Z.TEST", &[n(4.0), n(4.0)]), ve(Div0));
        assert_eq!(m.call("Z.TEST", &[r("A1:A10"), n(4.0), n(0.0)]), ve(Div0));
        assert_eq!(m.call("Z.TEST", &[r("A1:A10"), n(4.0), n(-1.0)]), ve(Num));
    }

    #[test]
    fn lifting() {
        let m = Mock::new();
        let v = m.call("NORM.S.DIST", &[arr(vec![vec![vn(0.0), vn(1.0)]]), b(true)]);
        assert_eq!(get(&v, 0, 0), 0.5);
        let v = m.call("ERF", &[n(0.0), Arg::Missing]);
        assert_num(v, 0.0);
    }
}
