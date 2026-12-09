//! Fade curves, the fade state machine and the mixing kernels.
//!
//! **The curve.** There is one raised-cosine table of `F = fade_frames`
//! entries:
//!
//! ```text
//! gain_in[i]  = (0.5 - 0.5 * cos(pi * (i + 0.5) / F))   computed in f64, rounded to f32
//! gain_out[i] = gain_in[F - 1 - i]
//! ```
//!
//! Fade-in and fade-out are mirror images. Mathematically they sum to
//! exactly 1; in `f32` the sum is within one rounding step of 1.
//! - Past the end of a fade-in, the gain is exactly 1, so the signal passes
//!   unchanged.
//! - Past the end of a fade-out, the gain is exactly 0, and the edge is
//!   skipped.
//!
//! **The first contribution.** The kernels write the first contribution to a
//! sum (`first == true`) instead of adding it to zero. So a single steady
//! connection mixed into a scratch buffer is bit-identical to reading the
//! source directly, including the sign of zero. This keeps rendering
//! independent of whether the compiler chose a direct read or a mix.

/// The direction of a ramp.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Dir {
    /// From 0 up to 1.
    In,
    /// From 1 down to 0.
    Out,
}

/// The precomputed fade curve.
pub(crate) struct FadeTable {
    gains: Box<[f32]>,
}

/// The fade-in gain at index `i` of a fade `frames` long.
pub(crate) fn raised_cosine(i: usize, frames: usize) -> f32 {
    let x = core::f64::consts::PI * (i as f64 + 0.5) / frames as f64;
    (0.5 - 0.5 * x.cos()) as f32
}

impl FadeTable {
    /// Builds the table. This is called once, on the control thread, at
    /// creation.
    pub(crate) fn new(frames: u32) -> Self {
        let f = frames as usize;
        FadeTable {
            gains: (0..f).map(|i| raised_cosine(i, f)).collect(),
        }
    }

    /// The fade length in frames.
    #[inline]
    pub(crate) fn frames(&self) -> u32 {
        self.gains.len() as u32
    }

    /// The gain at position `pos` of a ramp in direction `dir`.
    #[inline]
    #[cfg(test)]
    pub(crate) fn gain(&self, dir: Dir, pos: u32) -> f32 {
        let f = self.gains.len();
        let p = pos as usize;
        match dir {
            Dir::In if p < f => self.gains[p],
            Dir::In => 1.0,
            Dir::Out if p < f => self.gains[f - 1 - p],
            Dir::Out => 0.0,
        }
    }

    /// Mixes `src` into `dst` along a ramp in direction `dir` that is at
    /// position `pos` for the first sample.
    ///
    /// If `first` is true, it writes; otherwise it adds. It processes the
    /// shorter of the two slices.
    pub(crate) fn mix(&self, dst: &mut [f32], src: &[f32], dir: Dir, pos: u32, first: bool) {
        let n = dst.len().min(src.len());
        let f = self.gains.len();
        let p = (pos as usize).min(f);
        let ramp = (f - p).min(n);
        let (dst_ramp, dst_tail) = dst[..n].split_at_mut(ramp);
        let (src_ramp, src_tail) = src[..n].split_at(ramp);
        match dir {
            Dir::In => {
                let gains = &self.gains[p..p + ramp];
                if first {
                    for ((d, s), g) in dst_ramp.iter_mut().zip(src_ramp).zip(gains) {
                        *d = *g * *s;
                    }
                    copy_into(dst_tail, src_tail);
                } else {
                    for ((d, s), g) in dst_ramp.iter_mut().zip(src_ramp).zip(gains) {
                        *d += *g * *s;
                    }
                    add_into(dst_tail, src_tail);
                }
            }
            Dir::Out => {
                // Out at position q uses gain_in[f - 1 - q]. Positions p..p+ramp
                // use gain_in[f-p-ramp .. f-p], read backwards.
                let gains = &self.gains[f - p - ramp..f - p];
                if first {
                    for ((d, s), g) in dst_ramp.iter_mut().zip(src_ramp).zip(gains.iter().rev()) {
                        *d = *g * *s;
                    }
                    dst_tail.fill(0.0);
                } else {
                    for ((d, s), g) in dst_ramp.iter_mut().zip(src_ramp).zip(gains.iter().rev()) {
                        *d += *g * *s;
                    }
                }
            }
        }
    }
}

/// Copies `src` into `dst`, over the shorter length.
#[inline]
pub(crate) fn copy_into(dst: &mut [f32], src: &[f32]) {
    let n = dst.len().min(src.len());
    dst[..n].copy_from_slice(&src[..n]);
}

/// Adds `src` into `dst`, over the shorter length.
#[inline]
pub(crate) fn add_into(dst: &mut [f32], src: &[f32]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d += *s;
    }
}

/// The kind of fade an edge is in.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum FadeKind {
    /// Full gain.
    Steady,
    /// Ramping up.
    In,
    /// Ramping down.
    Out,
    /// Finished fading out: gain 0 for good.
    Gone,
    /// Crossfading from the old tap (ramping down) to the new tap (ramping
    /// up).
    Retap,
}

/// The fade state of one edge. It lives in the edge slot, so it survives
/// plan changes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Fade {
    pub(crate) kind: FadeKind,
    /// Frames into the current ramp.
    pub(crate) pos: u32,
}

impl Fade {
    /// Full gain, not fading.
    pub(crate) const STEADY: Fade = Fade {
        kind: FadeKind::Steady,
        pos: 0,
    };

    /// The start state of a fresh edge: fading in, or steady if fades are off
    /// (`frames == 0`) or the edge opted out.
    pub(crate) const fn fresh(fade: bool, frames: u32) -> Fade {
        if fade && frames > 0 {
            Fade {
                kind: FadeKind::In,
                pos: 0,
            }
        } else {
            Fade::STEADY
        }
    }

    /// Starts a fade-in from the current gain.
    ///
    /// An edge that is fading out turns round at the position with the same
    /// gain, so the gain is continuous.
    pub(crate) fn fade_in(self, frames: u32) -> Fade {
        if frames == 0 {
            return Fade::STEADY;
        }
        match self.kind {
            FadeKind::Out => Fade {
                kind: FadeKind::In,
                pos: frames - 1 - self.pos.min(frames - 1),
            },
            FadeKind::Gone => Fade {
                kind: FadeKind::In,
                pos: 0,
            },
            FadeKind::Steady | FadeKind::In | FadeKind::Retap => self,
        }
    }

    /// Starts a fade-out from the current gain.
    ///
    /// - An edge that is fading in turns round at the position with the same
    ///   gain.
    /// - An edge in a retap drops its old tap and fades the new one out from
    ///   full gain. This is rare: a connection removed in the middle of a
    ///   latency change.
    pub(crate) fn fade_out(self, frames: u32) -> Fade {
        if frames == 0 {
            return Fade {
                kind: FadeKind::Gone,
                pos: 0,
            };
        }
        match self.kind {
            FadeKind::In => Fade {
                kind: FadeKind::Out,
                pos: frames - 1 - self.pos.min(frames - 1),
            },
            FadeKind::Steady | FadeKind::Retap => Fade {
                kind: FadeKind::Out,
                pos: 0,
            },
            FadeKind::Out | FadeKind::Gone => self,
        }
    }

    /// Starts a crossfade between two taps.
    ///
    /// It returns `None` unless the edge is steady. The caller then keeps the
    /// request pending, and tries again later. A tap change is never cut into
    /// a running fade.
    pub(crate) fn retap(self, frames: u32) -> Option<Fade> {
        match self.kind {
            FadeKind::Steady if frames == 0 => Some(Fade::STEADY),
            FadeKind::Steady => Some(Fade {
                kind: FadeKind::Retap,
                pos: 0,
            }),
            _ => None,
        }
    }

    /// Advances by `n` rendered frames of a fade `frames` long.
    #[inline]
    pub(crate) fn advance(&mut self, n: u32, frames: u32) {
        match self.kind {
            FadeKind::In | FadeKind::Out | FadeKind::Retap => {
                self.pos = self.pos.saturating_add(n);
                if self.pos >= frames {
                    self.kind = match self.kind {
                        FadeKind::Out => FadeKind::Gone,
                        _ => FadeKind::Steady,
                    };
                    self.pos = 0;
                }
            }
            FadeKind::Steady | FadeKind::Gone => {}
        }
    }

    /// Whether a ramp is running.
    #[inline]
    #[cfg(test)]
    pub(crate) fn is_active(self) -> bool {
        matches!(self.kind, FadeKind::In | FadeKind::Out | FadeKind::Retap)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn table_is_symmetric_and_monotonic() {
        let t = FadeTable::new(240);
        assert_eq!(t.frames(), 240);
        for i in 0..240 {
            let a = t.gain(Dir::In, i);
            let b = t.gain(Dir::Out, i);
            assert!((a + b - 1.0).abs() <= 2.0 * f32::EPSILON, "i = {i}");
            assert_eq!(a, raised_cosine(i as usize, 240));
            if i > 0 {
                assert!(a >= t.gain(Dir::In, i - 1));
            }
        }
        assert!(t.gain(Dir::In, 0) > 0.0);
        assert!(t.gain(Dir::In, 239) < 1.0);
        assert_eq!(t.gain(Dir::In, 240), 1.0);
        assert_eq!(t.gain(Dir::Out, 240), 0.0);
    }

    #[test]
    fn mix_matches_gain_sample_by_sample() {
        let t = FadeTable::new(8);
        let src = [1.0_f32; 12];
        let mut dst = [7.0_f32; 12];
        t.mix(&mut dst, &src, Dir::In, 3, true);
        for (i, d) in dst.iter().enumerate() {
            assert_eq!(*d, t.gain(Dir::In, 3 + i as u32), "i = {i}");
        }
        let mut dst = [0.5_f32; 12];
        t.mix(&mut dst, &src, Dir::Out, 3, false);
        for (i, d) in dst.iter().enumerate() {
            assert_eq!(*d, 0.5 + t.gain(Dir::Out, 3 + i as u32), "i = {i}");
        }
        let mut dst = [7.0_f32; 12];
        t.mix(&mut dst, &src, Dir::Out, 3, true);
        assert_eq!(&dst[5..], &[0.0; 7]);
    }

    #[test]
    fn first_contribution_is_bit_identical_to_a_copy() {
        let t = FadeTable::new(4);
        let src = [-0.0_f32, 1.5, -2.25, f32::MIN_POSITIVE];
        let mut dst = [9.0_f32; 4];
        t.mix(&mut dst, &src, Dir::In, 4, true);
        for (d, s) in dst.iter().zip(&src) {
            assert_eq!(d.to_bits(), s.to_bits());
        }
    }

    #[test]
    fn turning_round_keeps_the_gain() {
        let t = FadeTable::new(100);
        let mut f = Fade::fresh(true, 100);
        f.advance(30, 100);
        let before = t.gain(Dir::In, f.pos);
        let g = f.fade_out(100);
        assert_eq!(g.kind, FadeKind::Out);
        assert_eq!(t.gain(Dir::Out, g.pos), before);
        let h = g.fade_in(100);
        assert_eq!(h, f);
    }

    #[test]
    fn state_machine_ends() {
        let mut f = Fade::fresh(true, 10);
        f.advance(9, 10);
        assert!(f.is_active());
        f.advance(1, 10);
        assert_eq!(f, Fade::STEADY);
        assert_eq!(f.retap(10).map(|r| r.kind), Some(FadeKind::Retap));
        let mut o = f.fade_out(10);
        assert_eq!(o.retap(10), None, "no retap during a fade");
        o.advance(25, 10);
        assert_eq!(o.kind, FadeKind::Gone);
        assert_eq!(Fade::fresh(true, 0), Fade::STEADY);
        assert_eq!(Fade::STEADY.fade_out(0).kind, FadeKind::Gone);
    }
}
