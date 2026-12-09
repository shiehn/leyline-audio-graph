//! The audio thread never allocates or frees.
//!
//! A counting global allocator counts allocations, reallocations and frees
//! made while a thread-local "audio" flag is set. The flag is set around
//! every `Audio::process` call, or for a whole audio thread. The scripted
//! sessions exercise every path the audio thread has:
//! - adoption at a block start, at a frame inside a block, and late;
//! - displacement of an untaken plan;
//! - fades in and out, ghosts, `is_silent`, and incompatible crossfades;
//! - delay lines with retaps and growth in bounded steps;
//! - parameters that apply at once, wait for a plan, and carry over;
//! - device blocks shorter and longer than `max_block`;
//! - events: timed sends, delayed connections with fresh rings, rings
//!   attached and detached by request, removed connections, retractions,
//!   resets and seeks.
//!
//! **Locks** cannot be counted portably. The crate denies the lock types and
//! waiting functions through `clippy.toml`. On Linux CI, the ignored test at
//! the end runs under `strace` to show that the audio thread makes no system
//! calls at all.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use common::{EvNode, Log, TestNode, config, ev_config, id};
use leyline::{
    Audio, Change, CompileError, Control, Description, Io, Node, Processed, Retract, Time, When,
};

// ===== the counting allocator =====

thread_local! {
    static ON_AUDIO: Cell<bool> = const { Cell::new(false) };
}

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static FREES: AtomicUsize = AtomicUsize::new(0);

fn on_audio() -> bool {
    // `try_with`: the allocator can run while thread-locals are being torn
    // down. A const-initialised `Cell<bool>` never allocates.
    ON_AUDIO.try_with(Cell::get).unwrap_or(false)
}

struct Counting;

// SAFETY: every method forwards to `System` with the caller's arguments
// unchanged, so `System`'s guarantees carry over. The only addition is a
// thread-local read and a relaxed counter increment, neither of which
// allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if on_audio() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract, which
        // is `System::alloc`'s.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if on_audio() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: as in `alloc`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if on_audio() {
            FREES.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: `ptr` was allocated by this allocator, which is `System`,
        // with `layout` (the caller's contract).
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if on_audio() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            FREES.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: as in `dealloc`, and `new_size` meets `realloc`'s contract
        // (the caller's).
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Marks the current thread as the audio thread while it lives.
struct AudioScope;

impl AudioScope {
    fn enter() -> Self {
        ON_AUDIO.with(|f| f.set(true));
        AudioScope
    }
}

impl Drop for AudioScope {
    fn drop(&mut self) {
        ON_AUDIO.with(|f| f.set(false));
    }
}

fn assert_no_audio_heap_traffic() {
    let (a, f) = (ALLOCS.load(Ordering::SeqCst), FREES.load(Ordering::SeqCst));
    assert_eq!(
        (a, f),
        (0, 0),
        "the audio thread allocated {a} and freed {f} times"
    );
}

// ===== buffers =====

const MAX_CALL: usize = 256;

/// The application's buffers, allocated before any audio call.
struct Buffers {
    in0: Vec<f32>,
    in1: Vec<f32>,
    out0: Vec<f32>,
    out1: Vec<f32>,
}

impl Buffers {
    fn new() -> Self {
        Buffers {
            in0: (0..MAX_CALL).map(|i| (i as f32 * 0.05).sin()).collect(),
            in1: vec![0.25; MAX_CALL],
            out0: vec![0.0; MAX_CALL],
            out1: vec![0.0; MAX_CALL],
        }
    }

    /// One audio call of `frames` frames, with only the call itself inside
    /// the audio scope.
    fn call<N: Node>(&mut self, audio: &mut Audio<N>, frames: usize) -> Processed {
        let Buffers {
            in0,
            in1,
            out0,
            out1,
        } = self;
        let inputs: [&[f32]; 2] = [&in0[..frames], &in1[..frames]];
        let mut outputs: [&mut [f32]; 2] = [&mut out0[..frames], &mut out1[..frames]];
        let done = {
            let _audio = AudioScope::enter();
            audio.process(Io::new(frames, &inputs, &mut outputs))
        };
        assert!(
            self.out0[..frames]
                .iter()
                .chain(&self.out1[..frames])
                .all(|s| s.is_finite()),
            "a NaN reached the outputs: a buffer was read before it was written"
        );
        done
    }
}

// ===== the scripted session =====

/// The description at each stage of the session.
///
/// **Stage 1**
/// - `1` is a stereo constant and `2` a stereo gain, sent to the outputs.
/// - `3` is a ramp into a delay `4` of 10 frames, then into the mixer `6`.
/// - The application input goes through `5` into `6`.
/// - The paths into `6` and into the outputs are aligned with delay lines.
///
/// **Stage 2**
/// - `4` becomes a 300-frame delay fed by input 1. That is an incompatible
///   change, so it crossfades through a ghost, and the lines grow.
/// - `3` is removed and becomes a ghost feeding the ghost of `4`.
/// - `7` is new, and fades in.
///
/// **Stage 3**
/// - `2` changes incompatibly.
/// - The silent `8` is added on output 1.
///
/// **Stage 4** removes `8`, which `is_silent` then releases at once.
fn stage(n: u8) -> Description<TestNode> {
    let mut d = Description::new();
    d.add(id(1), TestNode::dc(0.5, 2));
    d.add(id(2), TestNode::gain(2).with_compat(u32::from(n >= 3)));
    d.add(id(5), TestNode::gain(1));
    d.add(id(6), TestNode::gain(1));
    d.connect(id(1).port(0), id(2).port(0))
        .connect_output(id(2).port(0), 0)
        .connect_input(0, id(5).port(0))
        .connect(id(5).port(0), id(6).port(0))
        .connect_output(id(6).port(0), 0);
    if n == 1 {
        d.add(id(3), TestNode::ramp())
            .add(id(4), TestNode::delay(10))
            .connect(id(3).port(0), id(4).port(0))
            .connect(id(4).port(0), id(6).port(0));
    } else {
        d.add(id(4), TestNode::delay(300))
            .add(id(7), TestNode::dc(0.1, 1))
            .connect_input(1, id(4).port(0))
            .connect(id(4).port(0), id(6).port(0))
            .connect(id(7).port(0), id(6).port(0));
    }
    if n == 3 {
        d.add(id(8), TestNode::silent())
            .connect_output(id(8).port(0), 1);
    }
    d
}

fn engine() -> (Control<TestNode>, Audio<TestNode>) {
    let mut cfg = config(64);
    cfg.fade_frames = 32;
    cfg.max_delay_frames = 1_024;
    leyline::new::<TestNode>(cfg).expect("a valid config")
}

/// Publishes, retrying while the audio side has not caught up.
fn publish_retrying(control: &mut Control<TestNode>, make: impl Fn() -> Description<TestNode>) {
    for _ in 0..1_000_000 {
        match control.publish(make(), When::Asap) {
            Ok(_) => return,
            Err(e)
                if matches!(
                    e.error,
                    CompileError::PlanPoolExhausted | CompileError::FadeCapacity { .. }
                ) =>
            {
                control.collect();
                std::thread::yield_now();
            }
            Err(e) => panic!("{e}"),
        }
    }
    panic!("the audio thread never caught up");
}

#[test]
#[cfg_attr(
    miri,
    ignore = "slow under Miri; the unsafe parts have their own Miri tests"
)]
fn the_audio_thread_never_allocates_or_frees() {
    let (mut control, mut audio) = engine();
    let mut buffers = Buffers::new();
    let sizes = [64_usize, 100, 17, 128, 1, 200];
    let mut k = 0;
    let mut run = |audio: &mut Audio<TestNode>, calls: usize| {
        for _ in 0..calls {
            buffers.call(audio, sizes[k % sizes.len()]);
            k += 1;
        }
    };
    let mut states_dropped = 0;

    // Before any plan: silence.
    run(&mut audio, 2);

    let v1 = control.publish(stage(1), When::Asap).expect("stage 1");
    assert_eq!(v1.latency, 10);
    run(&mut audio, 8);
    control.collect();

    // A live change, and one whose offset passes a 17-frame call.
    control
        .set_param(id(2), 0, Change::Step(0.25), Time::NowPlus(5))
        .expect("a live change");
    control
        .set_param(id(1), 0, Change::Step(0.3), Time::NowPlus(40))
        .expect("a carried change");
    run(&mut audio, 8);
    states_dropped += control.collect().states_dropped;

    // Adopted inside a block, with growth, ghosts and a held change.
    let at = control.status().frame + 37;
    let v2 = control
        .publish(stage(2), When::AtFrame(at))
        .expect("stage 2");
    assert!(v2.grown_lines > 0, "the longer delay grows its lines");
    assert!(v2.fading_nodes >= 2, "the old delay and the ramp fade out");
    control
        .set_param(id(7), 0, Change::Step(0.2), Time::NowPlus(3))
        .expect("held for stage 2");
    run(&mut audio, 16);
    states_dropped += control.collect().states_dropped;

    // Adopted late, with an incompatible crossfade.
    control
        .publish(stage(3), When::AtFrame(0))
        .expect("stage 3");
    run(&mut audio, 8);
    states_dropped += control.collect().states_dropped;

    // Published twice before the audio side runs: the first is displaced.
    control.publish(stage(4), When::Asap).expect("stage 4");
    control
        .publish(stage(4), When::Asap)
        .expect("stage 4 again");
    run(&mut audio, 24);
    states_dropped += control.collect().states_dropped;

    // Back and forth, so lines retap without growing.
    control
        .publish(stage(1), When::Asap)
        .expect("stage 1 again");
    run(&mut audio, 24);
    states_dropped += control.collect().states_dropped;

    let s = control.status();
    assert!(s.late_adoptions >= 1, "stage 3 was adopted late");
    assert_eq!(s.return_overflow, 0);
    assert_eq!(s.queue_full + s.room_full, 0);
    assert!(
        states_dropped > 0,
        "ghosts were released and dropped on control"
    );
    assert_no_audio_heap_traffic();
    control.shutdown().expect("no callback is running");
}

// ===== the event session =====

/// The event description at each stage.
///
/// - Every stage: source `11` feeds the audio of sink `13`, which goes to
///   output 0; control feeds relay `12` and the sink.
/// - Stages 1 to 4: `12` feeds the sink's events. Its delay is the source's
///   latency: 0, except 20 in stage 2, so stage 2 attaches a ring to the
///   continuing connection and stage 3 drains it until a detach.
/// - Stage 2 also adds relay `14` with a fresh delayed connection, so a
///   fresh ring; stage 3 removes it again.
/// - Stage 5 removes `12 -> 13`: a feed change, and its ring, if any, goes.
fn ev_stage(n: u8, log: &Arc<Log>) -> Description<EvNode> {
    let lat = if n == 2 { 20 } else { 0 };
    let (src, seq, sink, seq2) = (id(11), id(12), id(13), id(14));
    let mut d = Description::new();
    d.add(src, EvNode::src(lat))
        .add(seq, EvNode::relay().with_copies(2))
        .add(sink, EvNode::sink(log).with_audio_in().with_params(1))
        .connect(src.port(0), sink.port(0))
        .connect_output(sink.port(0), 0)
        .connect_sends(seq.port(0))
        .connect_sends(sink.port(0));
    if n != 5 {
        d.connect_events(seq.port(0), sink.port(0));
    }
    if n == 2 {
        d.add(seq2, EvNode::relay())
            .connect_sends(seq2.port(0))
            .connect_events(seq2.port(0), sink.port(0));
    }
    d
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn event_delivery_never_allocates_or_frees_on_the_audio_thread() {
    let log = Log::new(1 << 16);
    let mut cfg = ev_config(64);
    cfg.fade_frames = 32;
    let (mut control, mut audio) = leyline::new::<EvNode>(cfg).expect("a valid config");
    let mut buffers = Buffers::new();
    let sizes = [64_usize, 100, 17, 128, 1, 200];
    let mut k = 0;
    let mut freed = 0;
    let (seq, sink, seq2) = (id(12), id(13), id(14));
    let stages = [1_u8, 2, 3, 4, 4, 4, 5, 1, 2, 2, 1];
    for (i, &n) in stages.iter().enumerate() {
        control
            .publish(ev_stage(n, &log), When::Asap)
            .expect("compiles");
        let now = control.status().frame;
        let c = i as u32;
        control
            .send(seq, 0, c, Time::Heard(now + 300))
            .expect("a send");
        control
            .send(sink, 0, 100 + c, Time::Processing(now + 50))
            .expect("a send");
        if n == 2 {
            control.send(seq2, 0, 200 + c, Time::Now).expect("a send");
        }
        let ramp = Change::Ramp {
            to: 0.5,
            frames: 32,
        };
        control
            .set_param(sink, 0, ramp, Time::Heard(now + 100))
            .expect("a change");
        control
            .set_param(sink, 0, Change::Step(0.25), Time::NowPlus(3))
            .expect("a change");
        for _ in 0..3 {
            buffers.call(&mut audio, sizes[k % sizes.len()]);
            k += 1;
        }
        freed += control.collect().event_rings_freed;
        control
            .retract(Retract::node(seq, Time::Heard(now + 250)))
            .expect("a retraction");
        control
            .reset_all(Time::Processing(now + 10))
            .expect("a reset");
        for _ in 0..3 {
            buffers.call(&mut audio, sizes[k % sizes.len()]);
            k += 1;
        }
        control.seek(Time::Heard(now + 400)).expect("a seek");
        for _ in 0..3 {
            buffers.call(&mut audio, sizes[k % sizes.len()]);
            k += 1;
        }
        freed += control.collect().event_rings_freed;
        let _ = log.take();
    }
    assert!(freed > 0, "event rings came back and were freed on control");
    let s = control.status();
    assert_eq!(s.return_overflow, 0);
    assert_eq!(s.queue_full + s.room_full, 0);
    assert_no_audio_heap_traffic();
    control.shutdown().expect("no callback is running");
}

/// The same work with a real audio thread, flagged for its whole life, while
/// control edits concurrently.
#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn a_separate_audio_thread_never_allocates_or_frees() {
    let (mut control, mut audio) = engine();
    control.publish(stage(1), When::Asap).expect("stage 1");
    let stop = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let player = {
        let (stop, calls) = (stop.clone(), calls.clone());
        std::thread::spawn(move || {
            let mut buffers = Buffers::new();
            let sizes = [64_usize, 100, 17, 128];
            let mut k = 0;
            let _audio = AudioScope::enter();
            while !stop.load(Ordering::Acquire) {
                buffers.call(&mut audio, sizes[k % sizes.len()]);
                k += 1;
                calls.fetch_add(1, Ordering::Relaxed);
                std::thread::yield_now();
            }
            drop(_audio);
            audio
        })
    };
    for i in 0..60_u32 {
        let n = [1, 2, 3, 4][(i % 4) as usize];
        publish_retrying(&mut control, || stage(n));
        let value = 0.5 + f64::from(i) * 0.01;
        let _ = control.set_param(id(2), 0, Change::Step(value), Time::NowPlus(i % 64));
        for _ in 0..50 {
            control.collect();
            std::thread::yield_now();
        }
    }
    stop.store(true, Ordering::Release);
    let audio = player.join().expect("the audio thread panicked");
    control.collect();
    assert!(calls.load(Ordering::Relaxed) > 0, "the audio thread ran");
    assert_eq!(control.status().return_overflow, 0);
    assert_no_audio_heap_traffic();
    control.shutdown().expect("the audio thread has stopped");
    drop(audio);
}

/// Shows on Linux that the audio thread makes **no system calls**: no lock,
/// no wait and no allocation.
///
/// The audio thread marks the start and end of its loop with a `stat` of
/// a nonexistent path. Between the markers, on that thread, the trace must
/// be empty, while control publishes concurrently. On Linux CI:
///
/// ```text
/// cargo test --release --test alloc --no-run
/// strace -f -qq -o trace.txt \
///   cargo test --release --test alloc -- --ignored --exact audio_thread_makes_no_system_calls
/// awk '/leyline-audio-begin/ {tid=$1; on=1; next}
///      on && $1==tid && /leyline-audio-end/ {on=0; next}
///      on && $1==tid {print; bad=1}
///      END {exit bad}' trace.txt
/// ```
#[test]
#[ignore = "run under strace on Linux CI; see the doc comment"]
fn audio_thread_makes_no_system_calls() {
    let (mut control, mut audio) = engine();
    control.publish(stage(1), When::Asap).expect("stage 1");
    let done = Arc::new(AtomicBool::new(false));
    let player = {
        let done = done.clone();
        std::thread::spawn(move || {
            let mut buffers = Buffers::new();
            // Warm up outside the markers: first-touch page faults are not
            // system calls, but keep the traced loop representative.
            for _ in 0..16 {
                buffers.call(&mut audio, 64);
            }
            let _ = std::fs::metadata("/nonexistent/leyline-audio-begin");
            for i in 0..20_000_usize {
                buffers.call(&mut audio, [64, 100, 17][i % 3]);
            }
            let _ = std::fs::metadata("/nonexistent/leyline-audio-end");
            done.store(true, Ordering::Release);
            audio
        })
    };
    let mut i = 0_u8;
    while !done.load(Ordering::Acquire) {
        i = i % 4 + 1;
        publish_retrying(&mut control, || stage(i));
        let _ = control.set_param(id(2), 0, Change::Step(0.5), Time::NowPlus(3));
        control.collect();
        std::thread::yield_now();
    }
    let audio = player.join().expect("the audio thread panicked");
    control.collect();
    assert_no_audio_heap_traffic();
    control.shutdown().expect("the audio thread has stopped");
    drop(audio);
}
