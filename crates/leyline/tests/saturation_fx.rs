//! 64-track Cantrips (`Biquad` + `StereoDelay`) graph saturation & PDC alignment test
//! under a counting `GlobalAlloc` (verifying zero audio-thread allocations/frees).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use cantrips::biquad::{Biquad, BiquadConfig, BiquadMode};
use cantrips::delay::{DelayConfig, StereoDelay};
use leyline::{Config, ConnectOptions, Description, Env, Io, Node, NodeId, Ports, Process, When};

thread_local! {
    static IN_AUDIO: Cell<bool> = const { Cell::new(false) };
}

static AUDIO_ALLOCS: AtomicUsize = AtomicUsize::new(0);
static AUDIO_REALLOCS: AtomicUsize = AtomicUsize::new(0);
static AUDIO_FREES: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

// SAFETY: delegates directly to `System` and only increments atomic counters when `IN_AUDIO` is set.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if IN_AUDIO.with(Cell::get) {
            AUDIO_ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: caller guarantees valid `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if IN_AUDIO.with(Cell::get) {
            AUDIO_FREES.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: caller guarantees `ptr` was allocated with `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if IN_AUDIO.with(Cell::get) {
            AUDIO_REALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: caller guarantees `ptr` and `layout` are valid.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[derive(Clone, PartialEq)]
enum FxKind {
    Impulse { at: u64 },
    BiquadEq { freq_hz: f64 },
    DelaySend { delay_samples: usize },
    LatencySim { samples: u32 },
    Sum2,
}

#[derive(Clone)]
struct FxDesc(FxKind);

enum FxState {
    Impulse { at: u64 },
    BiquadEq { eq: Biquad },
    DelaySend { delay: StereoDelay },
    LatencySim { buf: Vec<f32>, pos: usize },
    Sum2,
}

impl Node for FxDesc {
    type State = FxState;
    type Event = ();

    fn ports(&self) -> Ports<'_> {
        match self.0 {
            FxKind::Impulse { .. } => Ports::new(&[], &[1]),
            FxKind::BiquadEq { .. } | FxKind::DelaySend { .. } | FxKind::LatencySim { .. } => {
                Ports::new(&[1], &[1])
            }
            FxKind::Sum2 => Ports::new(&[1, 1], &[1]),
        }
    }

    fn latency(&self) -> u32 {
        match self.0 {
            FxKind::LatencySim { samples } => samples,
            _ => 0,
        }
    }

    fn compatible_with(&self, older: &Self) -> bool {
        self.0 == older.0
    }

    fn make_state(&self, env: &Env) -> FxState {
        match self.0 {
            FxKind::Impulse { at } => FxState::Impulse { at },
            FxKind::BiquadEq { freq_hz } => FxState::BiquadEq {
                eq: Biquad::new(
                    f64::from(env.sample_rate),
                    BiquadConfig {
                        mode: BiquadMode::LowPass,
                        freq_hz,
                        q: core::f64::consts::FRAC_1_SQRT_2,
                    },
                ),
            },
            FxKind::DelaySend { delay_samples } => FxState::DelaySend {
                delay: StereoDelay::new(
                    delay_samples.max(1),
                    DelayConfig {
                        delay_samples,
                        feedback: 0.25,
                        damping: 0.2,
                        mix: 0.25,
                    },
                ),
            },
            FxKind::LatencySim { samples } => FxState::LatencySim {
                buf: vec![0.0; (samples as usize).max(1)],
                pos: 0,
            },
            FxKind::Sum2 => FxState::Sum2,
        }
    }

    fn process(&self, state: &mut FxState, cx: &mut Process<'_, ()>) {
        let base = cx.frame();
        let frames = cx.frames();
        match state {
            FxState::Impulse { at } => {
                let mut outputs = cx.outputs();
                let mut port = outputs.port(0);
                for ch in port.iter_mut() {
                    for (i, s) in ch.iter_mut().enumerate() {
                        *s = if base + i as u64 == *at { 1.0 } else { 0.0 };
                    }
                }
            }
            FxState::BiquadEq { eq } => {
                let (inputs, mut outputs) = cx.split();
                let in_ch = inputs.port(0).channel(0);
                let mut out_port = outputs.port(0);
                let out_ch = out_port.channel(0);
                out_ch[..frames].copy_from_slice(&in_ch[..frames]);
                eq.process_block(&mut out_ch[..frames]);
            }
            FxState::DelaySend { delay } => {
                let (inputs, mut outputs) = cx.split();
                let in_ch = inputs.port(0).channel(0);
                let mut out_port = outputs.port(0);
                let out_ch = out_port.channel(0);
                for i in 0..frames {
                    let (ol, _) = delay.process_sample(in_ch[i], in_ch[i]);
                    out_ch[i] = ol;
                }
            }
            FxState::LatencySim { buf, pos } => {
                let (inputs, mut outputs) = cx.split();
                let in_ch = inputs.port(0).channel(0);
                let mut out_port = outputs.port(0);
                let out_ch = out_port.channel(0);
                let cap = buf.len();
                for i in 0..frames {
                    let delayed = buf[*pos];
                    buf[*pos] = in_ch[i];
                    *pos = (*pos + 1) % cap;
                    out_ch[i] = delayed;
                }
            }
            FxState::Sum2 => {
                let (inputs, mut outputs) = cx.split();
                let a = inputs.port(0).channel(0);
                let b = inputs.port(1).channel(0);
                let mut out_port = outputs.port(0);
                let out_ch = out_port.channel(0);
                for i in 0..frames {
                    out_ch[i] = a[i] + b[i];
                }
            }
        }
    }
}

#[test]
fn sixty_four_track_cantrips_biquad_delay_pdc_zero_alloc_saturation() {
    let mut cfg = Config::new(48_000, 128);
    cfg.max_nodes = 512;
    cfg.max_connections = 1024;
    cfg.max_fading_nodes = 512;
    cfg.max_fading_connections = 1024;
    cfg.max_delay_frames = 256;
    cfg.max_delay_lines = 256;
    let (mut control, mut audio) = leyline::new::<FxDesc>(cfg).expect("valid 64-track config");

    let mut d = Description::new();
    let mut next_id = 1u128;
    let mut mk_id = || {
        let id = NodeId(next_id);
        next_id += 1;
        id
    };

    let quiet = ConnectOptions::new().with_fade(false);

    // 64 parallel tracks: Source -> BiquadEq -> StereoDelay -> (half with 19-sample PDC latency)
    let mut track_outs = Vec::with_capacity(64);
    for t in 0..64 {
        let src = mk_id();
        let eq = mk_id();
        let dly = mk_id();
        d.add(src, FxDesc(FxKind::Impulse { at: 10 }))
            .add(eq, FxDesc(FxKind::BiquadEq { freq_hz: 6_000.0 }))
            .add(dly, FxDesc(FxKind::DelaySend { delay_samples: 8 }))
            .connect_with(src.port(0), eq.port(0), quiet)
            .connect_with(eq.port(0), dly.port(0), quiet);
        if t % 2 == 1 {
            let lat = mk_id();
            d.add(lat, FxDesc(FxKind::LatencySim { samples: 19 }))
                .connect_with(dly.port(0), lat.port(0), quiet);
            track_outs.push(lat);
        } else {
            track_outs.push(dly);
        }
    }

    // Balanced binary reduction tree of 63 Sum2 nodes -> graph output 0
    let mut level = track_outs;
    while level.len() > 1 {
        let mut next_level = Vec::with_capacity(level.len() / 2);
        for pair in level.as_chunks::<2>().0 {
            let sum = mk_id();
            d.add(sum, FxDesc(FxKind::Sum2))
                .connect_with(pair[0].port(0), sum.port(0), quiet)
                .connect_with(pair[1].port(0), sum.port(1), quiet);
            next_level.push(sum);
        }
        level = next_level;
    }
    d.connect_output_with(level[0].port(0), 0, quiet);

    let info = control
        .publish(d, When::Asap)
        .expect("64-track graph compiles");
    assert_eq!(info.latency, 19);

    let mut out_buf = [0.0f32; 128];
    let mut out_sil = [0.0f32; 128];
    let mut total_out = Vec::with_capacity(16 * 128);
    AUDIO_ALLOCS.store(0, Ordering::Relaxed);
    AUDIO_REALLOCS.store(0, Ordering::Relaxed);
    AUDIO_FREES.store(0, Ordering::Relaxed);

    IN_AUDIO.with(|f| f.set(true));
    for _ in 0..16 {
        let mut out_refs = [out_buf.as_mut_slice(), out_sil.as_mut_slice()];
        audio.process(Io::new(128, &[], &mut out_refs));
        total_out.extend_from_slice(&out_buf);
    }
    IN_AUDIO.with(|f| f.set(false));

    assert_eq!(AUDIO_ALLOCS.load(Ordering::Relaxed), 0, "audio thread allocated!");
    assert_eq!(
        AUDIO_REALLOCS.load(Ordering::Relaxed),
        0,
        "audio thread reallocated!"
    );
    assert_eq!(AUDIO_FREES.load(Ordering::Relaxed), 0, "audio thread freed!");

    // With PDC = 19 and impulse at frame 10, frames 0..29 must be exact silence, and frame 29 nonzero!
    assert!(
        total_out[..29].iter().all(|&s| s == 0.0),
        "PDC misaligned before frame 29"
    );
    assert!(
        total_out[29] > 1.0,
        "expected 64-track summed impulse at frame 29, got {}",
        total_out[29]
    );
}
