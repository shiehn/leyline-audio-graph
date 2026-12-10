//! Delay lines: power-of-two rings, tapped reads, and growth in bounded
//! steps.
//!
//! # A line
//!
//! A line is one mono ring whose length is a power of two, plus a write
//! position `pos`.
//! - `pos` counts every frame ever written and wraps at `usize::MAX`. Ring
//!   lengths divide `usize::MAX + 1`, so `frame & (len - 1)` stays correct
//!   across the wrap, for rings of any length at once.
//! - `written` counts the frames written since the line started, as a
//!   saturating `u64`. It never wraps, and growth carries it across, because
//!   growth carries the history across. It measures *valid history*: a read
//!   at tap `d` of a run of `n` frames reads only frames the line holds when
//!   `d + n <= written` (`FreshLine::DirectUntilFilled`).
//! - The source writes each run right after it is produced.
//! - A read at tap `d` for `n` frames returns frames `pos - n - d .. pos - d`.
//!   This is valid while `d + n <= len`. The compiler sizes rings to hold the
//!   longest tap plus `max_block`, and edges wait until that holds.
//!
//! # Growth, without copying a whole ring at once
//!
//! Control allocates the larger ring. When the request applies at write
//! position `p0`, the runner:
//! 1. **writes every new frame to both rings** from then on;
//! 2. **copies the history** `[p0 - c, p0)` from the old ring to the new one,
//!    oldest first, at most `max_block` frames per step. It takes one step per
//!    chunk, at the chunk's start, for every plan it holds that grows the
//!    line, so a line grown by both its running and its scheduled plan takes
//!    two steps. `c` is the requested copy, clamped to the old ring's length;
//! 3. **installs the new ring** after the last step. The old ring goes back
//!    to control.
//!
//! Until step 3, readers see the old ring with the old taps. Installing is
//! transparent to them: the copy covers every tap they read, and the new
//! ring is longer.
//!
//! **Why no frame is overwritten before it is copied**
//! - At step `k` (counted from 0), at most `k · B` frames have been written
//!   since `p0`, because a chunk writes at most `B = max_block` frames.
//! - The old ring therefore still holds every frame from `p0 + k·B - Lo` on,
//!   where `Lo` is its length.
//! - Step `k` copies from `p0 - c + k·B`, or further on when more than one
//!   step was taken in a chunk. Since `c <= Lo`, that frame is still intact.
//!
//! The copy takes at most `max(1, ceil(c / B))` steps, which
//! [`Config::worst_case_growth_blocks`](crate::Config::worst_case_growth_blocks)
//! bounds.

use crate::fade::{Dir, FadeTable, add_into, copy_into};
use crate::plan::LineGrow;
use crate::shared::newer;

/// Mutant: the first contribution of a mix is added to the stale scratch
/// instead of written.
const MUTANT_MIX_FIRST_ADDS: bool = cfg!(leyline_mutant = "mix_first_adds");

/// The gain a read is mixed with.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Gain {
    /// Full gain.
    Unity,
    /// A ramp in direction `Dir` at this position for the first sample.
    Ramp(Dir, u32),
    /// The product of a level ramp (the first pair) and a crossfade ramp
    /// (the second pair), each at its position for the first sample. See
    /// [`FadeTable::mix2`].
    Product(Dir, u32, Dir, u32),
}

impl Gain {
    /// The gain `by` frames later.
    #[inline]
    pub(crate) fn advanced(self, by: usize) -> Gain {
        let by = u32::try_from(by).unwrap_or(u32::MAX);
        match self {
            Gain::Unity => Gain::Unity,
            Gain::Ramp(dir, pos) => Gain::Ramp(dir, pos.saturating_add(by)),
            Gain::Product(a, pa, b, pb) => {
                Gain::Product(a, pa.saturating_add(by), b, pb.saturating_add(by))
            }
        }
    }
}

/// Mixes `src` into `dst` with `gain`. It writes if `first` is set, and adds
/// otherwise.
///
/// A first contribution at unity gain is a plain copy, which is bit-identical
/// to a direct read.
#[inline]
pub(crate) fn mix_slice(fades: &FadeTable, dst: &mut [f32], src: &[f32], gain: Gain, first: bool) {
    let first = first && !MUTANT_MIX_FIRST_ADDS;
    match gain {
        Gain::Unity if first => copy_into(dst, src),
        Gain::Unity => add_into(dst, src),
        Gain::Ramp(dir, pos) => fades.mix(dst, src, dir, pos, first),
        Gain::Product(a, pa, b, pb) => fades.mix2(dst, src, (a, pa), (b, pb), first),
    }
}

/// Writes `src` into `ring` with its first sample at frame `pos`.
fn write_ring(ring: &mut [f32], pos: usize, src: &[f32]) {
    let len = ring.len();
    if len == 0 {
        return;
    }
    // A run longer than the ring keeps only its newest `len` frames.
    let skip = src.len().saturating_sub(len);
    let src = &src[skip..];
    let at = pos.wrapping_add(skip) & (len - 1);
    let first = src.len().min(len - at);
    ring[at..at + first].copy_from_slice(&src[..first]);
    ring[..src.len() - first].copy_from_slice(&src[first..]);
}

/// Writes `n` zeros into `ring` with the first at frame `pos`.
fn zero_ring(ring: &mut [f32], pos: usize, n: usize) {
    let len = ring.len();
    if len == 0 {
        return;
    }
    if n >= len {
        ring.fill(0.0);
        return;
    }
    let at = pos & (len - 1);
    let first = n.min(len - at);
    ring[at..at + first].fill(0.0);
    ring[..n - first].fill(0.0);
}

/// A growth in progress.
struct Growth {
    ring: Box<[f32]>,
    generation: u32,
    /// The next frame to copy.
    next: usize,
    /// The first frame not to copy: the write position when the growth
    /// started.
    end: usize,
}

/// A completed growth: the ring it replaced, for control to free.
pub(crate) struct Grown {
    pub(crate) generation: u32,
    pub(crate) len: u32,
    pub(crate) old: Box<[f32]>,
}

/// One mono delay line.
pub(crate) struct Line {
    ring: Box<[f32]>,
    pos: usize,
    /// Frames written since the line started, saturating.
    written: u64,
    /// The last growth generation applied.
    generation: u32,
    growth: Option<Growth>,
}

impl Line {
    /// An unused line, with no ring. It owns no memory.
    pub(crate) fn empty() -> Line {
        Line {
            ring: Box::default(),
            pos: 0,
            written: 0,
            generation: 0,
            growth: None,
        }
    }

    /// A fresh line on `ring`, which control zeroed. Its length must be a
    /// power of two. Nothing has been written to it.
    pub(crate) fn fresh(ring: Box<[f32]>) -> Line {
        debug_assert!(ring.is_empty() || ring.len().is_power_of_two());
        Line {
            ring,
            pos: 0,
            written: 0,
            generation: 0,
            growth: None,
        }
    }

    /// The length of the ring readers see.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.ring.len()
    }

    /// Frames written since the line started, saturating. Growth does not
    /// change it.
    #[inline]
    pub(crate) fn written(&self) -> u64 {
        self.written
    }

    /// Whether a growth is in progress.
    #[cfg(test)]
    pub(crate) fn is_growing(&self) -> bool {
        self.growth.is_some()
    }

    /// Whether growth request `generation` is complete: it was started, and
    /// its ring is installed (or a newer growth replaced it). A request not
    /// yet started is not complete.
    #[inline]
    pub(crate) fn growth_done(&self, generation: u32) -> bool {
        !newer(generation, self.generation)
            && self
                .growth
                .as_ref()
                .is_none_or(|g| g.generation != generation)
    }

    /// Writes one run, to the new ring as well while growing.
    #[inline]
    pub(crate) fn write(&mut self, src: &[f32]) {
        write_ring(&mut self.ring, self.pos, src);
        if let Some(g) = self.growth.as_mut() {
            write_ring(&mut g.ring, self.pos, src);
        }
        self.pos = self.pos.wrapping_add(src.len());
        self.written = self.written.saturating_add(src.len() as u64);
    }

    /// Writes `n` frames of silence, to the new ring as well while growing.
    ///
    /// It is exactly [`write`](Self::write) of `n` zeros, without needing a
    /// buffer of them.
    #[inline]
    pub(crate) fn write_zeros(&mut self, n: usize) {
        zero_ring(&mut self.ring, self.pos, n);
        if let Some(g) = self.growth.as_mut() {
            zero_ring(&mut g.ring, self.pos, n);
        }
        self.pos = self.pos.wrapping_add(n);
        self.written = self.written.saturating_add(n as u64);
    }

    /// Mixes the `dst.len()` frames delayed by `tap` into `dst`, with `gain`.
    ///
    /// It writes if `first` is set, and adds otherwise. A line with no ring
    /// reads silence.
    pub(crate) fn mix_tap(
        &self,
        fades: &FadeTable,
        dst: &mut [f32],
        tap: u32,
        gain: Gain,
        first: bool,
    ) {
        let len = self.ring.len();
        if len == 0 {
            if first {
                dst.fill(0.0);
            }
            return;
        }
        let n = dst.len();
        debug_assert!(
            n + tap as usize <= len,
            "tap {tap} + {n} exceeds ring {len}"
        );
        let m = n.min(len);
        let start = self.pos.wrapping_sub(n).wrapping_sub(tap as usize) & (len - 1);
        let a = m.min(len - start);
        let (d1, rest) = dst.split_at_mut(a);
        mix_slice(fades, d1, &self.ring[start..start + a], gain, first);
        let b = m - a;
        let (d2, d3) = rest.split_at_mut(b);
        mix_slice(fades, d2, &self.ring[..b], gain.advanced(a), first);
        if first {
            d3.fill(0.0);
        }
    }

    /// Starts growth request `req`, if it is newer than the last one applied.
    ///
    /// It moves the new ring out of the request. Returns the ring of a growth
    /// it abandoned, which the caller hands to control. It never frees.
    pub(crate) fn start_growth(&mut self, req: &mut LineGrow) -> Option<Box<[f32]>> {
        if !newer(req.generation, self.generation) {
            return None;
        }
        let ring = req.ring.take()?;
        debug_assert!(ring.len().is_power_of_two());
        self.generation = req.generation;
        let copy = (req.copy as usize).min(self.ring.len());
        let abandoned = self.growth.take().map(|g| g.ring);
        self.growth = Some(Growth {
            ring,
            generation: req.generation,
            next: self.pos.wrapping_sub(copy),
            end: self.pos,
        });
        abandoned
    }

    /// One growth step: copies at most `max_block` frames of history.
    ///
    /// Call it once per chunk and per plan that grows the line, at the
    /// chunk's start. It returns the completed growth when the new ring was
    /// installed by this step.
    pub(crate) fn step(&mut self, max_block: usize) -> Option<Grown> {
        let g = self.growth.as_mut()?;
        let old = &self.ring;
        let mut todo = g.end.wrapping_sub(g.next).min(max_block.max(1));
        if old.is_empty() || g.ring.is_empty() {
            g.next = g.end;
        } else {
            let (omask, nmask) = (old.len() - 1, g.ring.len() - 1);
            while todo > 0 {
                let oi = g.next & omask;
                let ni = g.next & nmask;
                let c = todo.min(old.len() - oi).min(g.ring.len() - ni);
                g.ring[ni..ni + c].copy_from_slice(&old[oi..oi + c]);
                g.next = g.next.wrapping_add(c);
                todo -= c;
            }
        }
        if g.next != g.end {
            return None;
        }
        let g = self.growth.take()?;
        let old = core::mem::replace(&mut self.ring, g.ring);
        Some(Grown {
            generation: g.generation,
            len: self.ring.len() as u32,
            old,
        })
    }

    /// Takes every ring out, and leaves an unused line with nothing written.
    /// Control calls this, and frees the rings.
    pub(crate) fn take_rings(&mut self) -> (Box<[f32]>, Option<Box<[f32]>>) {
        let ring = core::mem::take(&mut self.ring);
        let growth = self.growth.take().map(|g| g.ring);
        self.pos = 0;
        self.written = 0;
        self.generation = 0;
        (ring, growth)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    fn read(line: &Line, tap: u32, n: usize) -> Vec<f32> {
        let mut v = vec![9.0; n];
        line.mix_tap(&FadeTable::new(0), &mut v, tap, Gain::Unity, true);
        v
    }

    fn zeros(n: usize) -> Box<[f32]> {
        vec![0.0; n].into_boxed_slice()
    }

    #[test]
    fn an_impulse_arrives_at_its_tap() {
        let mut line = Line::fresh(zeros(16));
        line.write(&[1.0, 0.0, 0.0, 0.0]);
        assert_eq!(read(&line, 5, 4), vec![0.0; 4]);
        line.write(&[0.0; 4]);
        assert_eq!(read(&line, 5, 4), vec![0.0, 1.0, 0.0, 0.0]);
        assert_eq!(read(&line, 0, 4), vec![0.0; 4]);
        assert_eq!(read(&line, 4, 4), vec![1.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn a_ramp_continues_across_the_wrap() {
        let fades = FadeTable::new(8);
        let mut line = Line::fresh(zeros(8));
        for _ in 0..3 {
            line.write(&[1.0; 3]);
        }
        // pos = 9: tap 0 over 4 frames reads frames 5..9, wrapping at 8.
        let mut dst = [0.0_f32; 4];
        line.mix_tap(&fades, &mut dst, 0, Gain::Ramp(Dir::In, 2), true);
        for (i, d) in dst.iter().enumerate() {
            assert_eq!(*d, fades.gain(Dir::In, 2 + i as u32), "i = {i}");
        }
    }

    #[test]
    fn a_product_continues_across_the_wrap() {
        let fades = FadeTable::new(8);
        let mut line = Line::fresh(zeros(8));
        for _ in 0..3 {
            line.write(&[1.0; 3]);
        }
        let mut dst = [0.0_f32; 4];
        let gain = Gain::Product(Dir::In, 2, Dir::Out, 1);
        line.mix_tap(&fades, &mut dst, 0, gain, true);
        for (i, d) in dst.iter().enumerate() {
            let i = i as u32;
            let g = fades.gain(Dir::In, 2 + i) * fades.gain(Dir::Out, 1 + i);
            assert_eq!(d.to_bits(), g.to_bits(), "i = {i}");
        }
        assert_eq!(
            Gain::Product(Dir::In, 2, Dir::Out, 1).advanced(3),
            Gain::Product(Dir::In, 5, Dir::Out, 4)
        );
    }

    #[test]
    fn an_empty_line_reads_silence() {
        let line = Line::empty();
        assert_eq!(read(&line, 3, 4), vec![0.0; 4]);
    }

    #[test]
    fn growth_keeps_history_and_takes_bounded_steps() {
        let block = 4;
        let mut line = Line::fresh(zeros(8));
        let mut history: Vec<f32> = Vec::new();
        let mut next = 1.0_f32;
        let mut write_block = |line: &mut Line, history: &mut Vec<f32>| {
            let b: Vec<f32> = (0..block)
                .map(|_| {
                    let v = next;
                    next += 1.0;
                    v
                })
                .collect();
            line.write(&b);
            history.extend_from_slice(&b);
        };
        for _ in 0..3 {
            write_block(&mut line, &mut history);
        }
        // p0 = 12. Grow to 32 frames, copying 8 frames of history.
        let mut req = LineGrow {
            line: 0,
            generation: 1,
            ring: Some(zeros(32)),
            copy: 8,
        };
        assert!(line.start_growth(&mut req).is_none());
        assert!(req.ring.is_none(), "the ring moved into the line");
        assert!(line.is_growing());

        let mut steps = 0;
        let grown = loop {
            steps += 1;
            assert!(steps <= 4, "growth must end in ceil(8 / 4) = 2 steps");
            let done = line.step(block);
            if done.is_none() {
                assert_eq!(line.len(), 8, "the old ring plays until the copy ends");
                assert_eq!(
                    read(&line, 3, 4),
                    history[history.len() - 7..history.len() - 3]
                );
            }
            write_block(&mut line, &mut history);
            if let Some(g) = done {
                break g;
            }
        };
        assert_eq!(steps, 2);
        assert_eq!((grown.generation, grown.len, grown.old.len()), (1, 32, 8));
        assert_eq!(line.len(), 32);
        // pos = 20. The new ring holds frames 4..20: the copied history plus
        // everything written since the growth started.
        let h = history.len();
        for tap in 0..=12_usize {
            assert_eq!(
                read(&line, tap as u32, 4),
                history[h - 4 - tap..h - tap],
                "tap {tap}"
            );
        }
        // Older frames were never copied, so they read as silence.
        assert_eq!(read(&line, 14, 4), vec![0.0, 0.0, history[4], history[5]]);
    }

    #[test]
    fn the_copy_is_clamped_to_the_old_ring() {
        let mut line = Line::fresh(zeros(8));
        line.write(&[1.0; 8]);
        let mut req = LineGrow {
            line: 0,
            generation: 1,
            ring: Some(zeros(64)),
            copy: 1_000,
        };
        assert!(line.start_growth(&mut req).is_none());
        assert!(line.step(4).is_none());
        assert!(line.step(4).is_some(), "8 frames at 4 per step");
    }

    #[test]
    fn a_newer_growth_abandons_an_older_one() {
        let mut line = Line::fresh(zeros(8));
        let mut g1 = LineGrow {
            line: 0,
            generation: 1,
            ring: Some(zeros(16)),
            copy: 8,
        };
        let mut g2 = LineGrow {
            line: 0,
            generation: 2,
            ring: Some(zeros(32)),
            copy: 8,
        };
        assert!(line.start_growth(&mut g1).is_none());
        let back = line.start_growth(&mut g2).expect("the abandoned ring");
        assert_eq!(back.len(), 16);
        assert!(
            line.start_growth(&mut g1).is_none(),
            "an older generation is ignored"
        );
        let mut stale = LineGrow {
            line: 0,
            generation: 2,
            ring: Some(zeros(64)),
            copy: 0,
        };
        assert!(line.start_growth(&mut stale).is_none());
        assert!(stale.ring.is_some(), "an ignored request keeps its ring");
        let (ring, growth) = line.take_rings();
        assert_eq!(ring.len(), 8);
        assert_eq!(growth.map(|g| g.len()), Some(32));
        assert_eq!(line.len(), 0);
    }

    #[test]
    fn a_zero_copy_installs_on_the_first_step() {
        let mut line = Line::fresh(zeros(8));
        let mut req = LineGrow {
            line: 0,
            generation: 1,
            ring: Some(zeros(16)),
            copy: 0,
        };
        assert!(line.start_growth(&mut req).is_none());
        let grown = line.step(4).expect("installed at once");
        assert_eq!(grown.len, 16);
    }

    #[test]
    fn written_counts_frames_and_survives_growth() {
        let mut line = Line::fresh(zeros(8));
        assert_eq!(line.written(), 0);
        line.write(&[1.0; 4]);
        line.write_zeros(3);
        assert_eq!(line.written(), 7);
        let mut req = LineGrow {
            line: 0,
            generation: 1,
            ring: Some(zeros(32)),
            copy: 8,
        };
        assert!(!line.growth_done(1), "not started");
        // The growth starts at pos 7, at a chunk start: as the protocol
        // requires, the chunk's step comes before the chunk writes.
        assert!(line.start_growth(&mut req).is_none());
        assert!(!line.growth_done(1), "in progress");
        // Step 1 copies frames -1..3: new ring values 0, 1, 1, 1.
        assert!(line.step(4).is_none(), "8 frames take two steps of 4");
        assert!(!line.growth_done(1), "still in progress");
        line.write(&[2.0; 4]);
        assert_eq!(line.written(), 11);
        // Step 2 copies frames 3..7 from old indices 3..6, still intact
        // (1, 0, 0, 0), and installs the ring.
        let grown = line.step(4).expect("installed by the second step");
        assert_eq!((grown.generation, grown.len, grown.old.len()), (1, 32, 8));
        assert!(line.growth_done(1));
        assert_eq!(line.written(), 11, "growth carries the count across");
        let expect = [1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 2.0, 2.0, 2.0, 2.0];
        assert_eq!(read(&line, 0, 11), expect);
        let _ = line.take_rings();
        assert_eq!(line.written(), 0, "an unused line has nothing written");
    }

    #[test]
    fn writing_zeros_is_writing_silence() {
        let mut line = Line::fresh(zeros(8));
        line.write(&[5.0; 8]);
        line.write_zeros(3);
        assert_eq!(read(&line, 0, 4), vec![5.0, 0.0, 0.0, 0.0]);
        line.write_zeros(20);
        assert_eq!(read(&line, 0, 8), vec![0.0; 8], "longer than the ring");
        assert_eq!(line.written(), 31);
    }
}
