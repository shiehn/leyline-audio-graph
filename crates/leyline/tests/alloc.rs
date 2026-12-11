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
//! **Version 0.3 paths**, in the last two sessions:
//! - gate decisions, transitions to suspended, suspended runs with boundary
//!   buffers, boundary lines and application connections;
//! - resumes with collapsed parameter changes, store events and ring events
//!   dropped, `Suspended` resets, and catch-up of in-connections;
//! - membership wakes, and a member replaced while asleep;
//! - the `FromRunStart` peek, and decisions on a `gate_period` grid;
//! - a growth wait and a deferred retap under `TapCrossing::AtAdoption`;
//! - fill crossfades, with and without a fade-in;
//! - prefill writes;
//! - `WriteZero` turns of a waiting connection.
//!
//! **Version 0.5 paths**: values queued from the audio thread, applied,
//! discarded and refused, and adoptions of full carried tables.
//!
//! **Version 0.6 paths**: adoptions with a callback that switches host state,
//! at block starts, inside blocks and after a growth wait.
//!
//! **Locks** cannot be counted portably. The crate denies the lock types and
//! waiting functions through `clippy.toml`. On Linux CI, the ignored test at
//! the end runs under `strace` to show that the audio thread makes no system
//! calls at all.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use common::{EvNode, Log, TestNode, align_switch, config, ev_config, id, quiet};
use leyline::{
    Adoption, Align, Audio, BusyRetap, Change, CompileError, Config, Control, Description,
    EventConnectOptions, FreshLine, GroupId, Io, Node, ParamVisibility, Processed, Retract,
    SilentTurn, Status, TapCrossing, Time, When,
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
        self.guarded(frames, |io| audio.process(io))
    }

    /// As [`call`](Self::call), through `process_with` with `on_adopt`.
    fn call_with<N: Node>(
        &mut self,
        audio: &mut Audio<N>,
        frames: usize,
        on_adopt: &mut impl FnMut(Adoption),
    ) -> Processed {
        self.guarded(frames, |io| audio.process_with(io, on_adopt))
    }

    /// Runs `render` on `frames` frames of the buffers, in the audio scope.
    fn guarded(
        &mut self,
        frames: usize,
        render: impl FnOnce(Io<'_, '_>) -> Processed,
    ) -> Processed {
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
            render(Io::new(frames, &inputs, &mut outputs))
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
    let first = control.publish(stage(1), When::Asap).expect("stage 1").id;
    let done = Arc::new(AtomicBool::new(false));
    // Set once values queued for the first plan have applied in many calls.
    let edit = Arc::new(AtomicBool::new(false));
    let host = Arc::new(Host::new());
    let player = {
        let (done, edit, host) = (done.clone(), edit.clone(), host.clone());
        std::thread::spawn(move || {
            let mut buffers = Buffers::new();
            // Warm up outside the markers: first-touch page faults are not
            // system calls, but keep the traced loop representative.
            for _ in 0..16 {
                buffers.call(&mut audio, 64);
            }
            let _ = std::fs::metadata("/nonexistent/leyline-audio-begin");
            for i in 0..20_000_usize {
                // Applied while the first plan runs, then discarded.
                for n in 0..8_u32 {
                    let node = id(u128::from(1 + n % 2));
                    let _ = audio.queue_param_in_run(first, node, 0, 0.5, n);
                }
                buffers.call_with(&mut audio, [64, 100, 17][i % 3], &mut |a| host.switch(a));
                if i == 1_000 {
                    edit.store(true, Ordering::Release);
                }
            }
            let _ = std::fs::metadata("/nonexistent/leyline-audio-end");
            done.store(true, Ordering::Release);
            audio
        })
    };
    while !edit.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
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
    assert!(host.adopted() > 0, "the callback ran in the traced loop");
    assert_no_audio_heap_traffic();
    control.shutdown().expect("the audio thread has stopped");
    drop(audio);
}

// ===== the new audio paths of version 0.3 =====

const GROUP: GroupId = GroupId(1);
const GATE: u128 = 10;
/// Call lengths around `max_block` (64): shorter, longer and of one frame.
const NEW_SIZES: [usize; 6] = [64, 100, 17, 128, 1, 200];

/// Renders `n` calls, with lengths from `sizes` in turn, then collects.
fn run_calls<N: Node>(
    control: &mut Control<N>,
    audio: &mut Audio<N>,
    buffers: &mut Buffers,
    k: &mut usize,
    sizes: &[usize],
    n: usize,
) {
    for _ in 0..n {
        buffers.call(audio, sizes[*k % sizes.len()]);
        *k += 1;
    }
    control.collect();
}

/// The group session's description.
///
/// - Gate `10`, closed by default (parameter 0 is 0).
/// - Members of group `GROUP` from `members`: ramp `1`, delay `2`
///   (10 frames, compatibility `c_compat`), gain `3`, with `1 -> 2 -> 3`
///   and `1 -> 3` through a line read only inside; `3 ->` output 0 is a
///   member's application connection.
/// - Outside: delay `4` reads `1`, and gain `5` reads `4` and `1` through a
///   line that is shared with the outside; `5 ->` output 1.
/// - Constant `6 ->` output 1, which joins the group when listed.
fn group_stage(members: &[u128], c_compat: u32) -> Description<TestNode> {
    let (a, c, b, x, o, j) = (id(1), id(2), id(3), id(4), id(5), id(6));
    let mut d = Description::new();
    d.add(id(GATE), TestNode::gate(0.0))
        .add(a, TestNode::ramp())
        .add(c, TestNode::delay(10).with_compat(c_compat))
        .add(b, TestNode::gain(1))
        .add(x, TestNode::delay(10))
        .add(o, TestNode::gain(1))
        .add(j, TestNode::dc(0.25, 1))
        .connect(a.port(0), c.port(0))
        .connect(c.port(0), b.port(0))
        .connect(a.port(0), b.port(0))
        .connect_output(b.port(0), 0)
        .connect(a.port(0), x.port(0))
        .connect(x.port(0), o.port(0))
        .connect(a.port(0), o.port(0))
        .connect_output(o.port(0), 1)
        .connect_output(j.port(0), 1)
        .group(GROUP, id(GATE), members.iter().map(|&n| id(n)));
    d
}

/// Decisions, suspension, suspended runs with every kind of boundary, a
/// member replaced while asleep (released at once), membership wakes,
/// collapsed parameter changes and resumes by decision.
fn audio_groups(cfg: Config) {
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");
    let mut buffers = Buffers::new();
    let mut k = 0;
    let sizes = &NEW_SIZES;
    let gain = id(3);

    // The new group runs to the first decision, then the closed gate
    // suspends it.
    control
        .publish(group_stage(&[1, 2, 3], 0), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 6);

    // Changes for an asleep member: compacted, then applied at its resume.
    control
        .set_param(gain, 0, Change::Step(0.5), Time::Now)
        .expect("a change");
    let ramp = Change::Ramp {
        to: 0.75,
        frames: 64,
    };
    control
        .set_param(gain, 0, ramp, Time::NowPlus(10))
        .expect("a change");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 6);

    // The delay is replaced while asleep: its ghost is released at once,
    // and the changed member set wakes the group.
    control
        .publish(group_stage(&[1, 2, 3], 1), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 6);

    // Node 6 joins the suspended group: another wake.
    control
        .publish(group_stage(&[1, 2, 3, 6], 1), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 6);

    // The gate opens, then closes again: a resume and a suspension by
    // decision.
    control
        .set_param(id(GATE), 0, Change::Step(1.0), Time::Now)
        .expect("a change");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 6);
    control
        .set_param(id(GATE), 0, Change::Step(0.0), Time::Now)
        .expect("a change");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 6);

    let s = control.status();
    assert!(s.suspended_runs > 0, "the group was suspended");
    assert!(s.group_wakes >= 1, "a plan woke the group");
    assert!(
        s.delivery.params_applied_suspended >= 1,
        "changes were applied at a resume"
    );
    assert_eq!(s.return_overflow, 0);
    assert_eq!(s.queue_full + s.room_full, 0);
    control.shutdown().expect("no callback is running");
}

/// The event group session's description.
///
/// - Gate `10`, closed by default.
/// - Member `4`: a sink with audio from source `1` (latency 10), whose one
///   event input is fed by relay `2` (unaligned, undelayed), relay `3`
///   (aligned, tap 10, through a ring) and control.
/// - Sink `5`, fed by control, joins the group with `extra`.
fn ev_group_stage(log: &Arc<Log>, extra: bool) -> Description<EvNode> {
    let (src, r1, r2, m, m2) = (id(1), id(2), id(3), id(4), id(5));
    let mut d = Description::new();
    d.add(id(GATE), EvNode::gate(None))
        .add(src, EvNode::src(10))
        .add(r1, EvNode::relay())
        .add(r2, EvNode::relay())
        .add(m, EvNode::sink(log).with_audio_in().with_params(1))
        .add(m2, EvNode::sink(log))
        .connect(src.port(0), m.port(0))
        .connect_sends(r1.port(0))
        .connect_sends(r2.port(0))
        .connect_events_with(
            r1.port(0),
            m.port(0),
            EventConnectOptions::new().with_align(Align::Unaligned),
        )
        .connect_events(r2.port(0), m.port(0))
        .connect_sends(m.port(0))
        .connect_sends(m2.port(0))
        .connect_output(m.port(0), 0)
        .connect_output(m2.port(0), 1);
    let members: &[u128] = if extra { &[4, 5] } else { &[4] };
    d.group(GROUP, id(GATE), members.iter().map(|&n| id(n)));
    d
}

/// Store, ring and undelayed events into asleep members (dropped and
/// counted), `Suspended` resets, parameter compaction, membership wakes and
/// resumes by decision.
fn event_groups(period: Option<u32>, visibility: ParamVisibility) {
    let log = Log::new(1 << 14);
    let mut cfg = ev_config(64);
    cfg.fade_frames = 32;
    cfg.gate_period = period;
    cfg.param_visibility = visibility;
    let (mut control, mut audio) = leyline::new::<EvNode>(cfg).expect("a valid config");
    let mut buffers = Buffers::new();
    let mut k = 0;
    let sizes = &NEW_SIZES;
    let (r1, r2, m, m2) = (id(2), id(3), id(4), id(5));
    for (i, &extra) in [false, true, false, true].iter().enumerate() {
        control
            .publish(ev_group_stage(&log, extra), When::Asap)
            .expect("compiles");
        for round in 0..3_u32 {
            let now = control.status().frame;
            let c = 10 * i as u32 + round;
            control.send(r1, 0, c, Time::Now).expect("a send");
            control
                .send(r2, 0, 100 + c, Time::NowPlus(5))
                .expect("a send");
            control
                .send(m, 0, 200 + c, Time::Processing(now + 50))
                .expect("a send");
            control
                .send(m2, 0, 300 + c, Time::Processing(now + 20))
                .expect("a send");
            control
                .set_param(m, 0, Change::Step(f64::from(c)), Time::Processing(now + 30))
                .expect("a change");
            let open = if round == 1 { 1.0 } else { 0.0 };
            control
                .set_param(id(GATE), 0, Change::Step(open), Time::Now)
                .expect("a change");
            run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 3);
            let _ = log.take();
        }
    }
    let s = control.status();
    assert!(
        s.delivery.events_dropped_suspended > 0,
        "events reached asleep members"
    );
    assert!(s.delivery.resets > 0, "members resumed with a reset");
    assert_eq!(s.return_overflow, 0);
    assert_eq!(s.queue_full + s.room_full, 0);
    control.shutdown().expect("no callback is running");
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn group_paths_never_allocate_or_free() {
    // Decisions at every run start, the FromRunStart peek and WriteZero
    // turns.
    let mut first = config(64);
    first.fade_frames = 32;
    first.param_visibility = ParamVisibility::FromRunStart;
    first.silent_turn = SilentTurn::WriteZero;
    audio_groups(first);
    event_groups(None, ParamVisibility::FromRunStart);

    // Decisions on a grid, with runs cut on it.
    let mut second = config(64);
    second.fade_frames = 32;
    second.gate_period = Some(48);
    audio_groups(second);
    event_groups(Some(48), ParamVisibility::AfterRun);

    assert_no_audio_heap_traffic();
}

/// Ramp `1` into delay `2` (`d` frames), to output 1, both quiet. With
/// `out0`, the ramp also goes to output 0 with the default fade, at tap `d`.
fn tri(d: u32, out0: bool) -> Description<TestNode> {
    let (a, dl) = (id(1), id(2));
    let mut desc = Description::new();
    desc.add(a, TestNode::ramp())
        .add(dl, TestNode::delay(d))
        .connect_with(a.port(0), dl.port(0), quiet())
        .connect_output_with(dl.port(0), 1, quiet());
    if out0 {
        desc.connect_output(a.port(0), 0);
    }
    desc
}

/// A deferred retap and growth waits under `TapCrossing::AtAdoption`.
fn growth_and_deferral() {
    let mut cfg = config(64);
    cfg.fade_frames = 128;
    cfg.max_delay_frames = 1_024;
    cfg.tap_crossing = TapCrossing::AtAdoption;
    cfg.busy_retap = BusyRetap::Defer;
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");
    let mut buffers = Buffers::new();
    let mut k = 0;
    let sizes = &[64_usize];
    control
        .publish(tri(10, false), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 2);
    // A fresh connection fading in over 128 frames ...
    control
        .publish(tri(10, true), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 1);
    // ... is retapped half way through: deferred to the fade's end.
    control.publish(tri(5, true), When::Asap).expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 6);
    // The line grows from a ring of 128 frames to one of 512: two blocks,
    // so the Asap adoption waits.
    let info = control
        .publish(tri(300, true), When::Asap)
        .expect("compiles");
    assert!(info.grown_lines >= 1, "the line grows");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 8);
    // Back down, without growth.
    control
        .publish(tri(10, true), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 6);
    let s = control.status();
    assert!(s.retaps_deferred >= 1, "a retap was deferred");
    assert!(s.adoptions_waited_for_growth >= 1, "an adoption waited");
    assert_eq!(s.return_overflow, 0);
    control.shutdown().expect("no callback is running");
}

/// Fill crossfades: a fresh connection with a fade-in, then a retap from 0.
fn fill_crossfades() {
    let mut cfg = config(64);
    cfg.fade_frames = 32;
    cfg.fresh_line = FreshLine::DirectUntilFilled;
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");
    let mut buffers = Buffers::new();
    let mut k = 0;
    let sizes = &NEW_SIZES;
    control
        .publish(tri(10, true), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 4);
    control
        .publish(align_switch(false), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 4);
    control
        .publish(align_switch(true), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 4);
    let s = control.status();
    assert!(s.fill_crossfades >= 1, "a fill crossfade ran");
    assert_eq!(s.return_overflow, 0);
    control.shutdown().expect("no callback is running");
}

/// Prefill writes from the take to the adoption.
fn prefill() {
    let mut cfg = config(64);
    cfg.fade_frames = 32;
    cfg.fresh_line = FreshLine::Prefill;
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");
    let mut buffers = Buffers::new();
    let mut k = 0;
    let sizes = &NEW_SIZES;
    control
        .publish(align_switch(false), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 2);
    let at = control.status().frame + 200;
    let info = control
        .publish(align_switch(true), When::AtFrame(at))
        .expect("compiles");
    assert_eq!(info.prefilled_lines, 1, "the fresh line is prefilled");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 8);
    assert_eq!(control.status().return_overflow, 0);
    control.shutdown().expect("no callback is running");
}

/// As `silent_turn::waiting`: constant `-0.0` into a 1,000-frame delay read
/// by a gain; with `fresh`, the constant also feeds that gain first, at
/// tap 1,000, on a line that must grow, so the connection waits.
fn waiting(fresh: bool) -> Description<TestNode> {
    let (z, x, b, y, w) = (id(1), id(2), id(3), id(4), id(5));
    let mut d = Description::new();
    d.add(z, TestNode::dc(-0.0, 1))
        .add(x, TestNode::delay(1_000))
        .add(b, TestNode::gain(1))
        .add(y, TestNode::delay(10))
        .add(w, TestNode::gain(1))
        .connect_with(z.port(0), x.port(0), quiet());
    if fresh {
        d.connect_with(z.port(0), b.port(0), quiet());
    }
    d.connect_with(x.port(0), b.port(0), quiet())
        .connect_output_with(b.port(0), 0, quiet())
        .connect_with(z.port(0), y.port(0), quiet())
        .connect_with(y.port(0), w.port(0), quiet())
        .connect_with(z.port(0), w.port(0), quiet())
        .connect_output_with(w.port(0), 1, quiet());
    d
}

/// `WriteZero` turns of a connection that waits for its line to grow.
fn write_zero_turns() {
    let mut cfg = config(64);
    cfg.silent_turn = SilentTurn::WriteZero;
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");
    let mut buffers = Buffers::new();
    let mut k = 0;
    let sizes = &[64_usize];
    control
        .publish(waiting(false), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 16);
    let info = control
        .publish(waiting(true), When::Asap)
        .expect("compiles");
    assert!(info.grown_lines >= 1, "the connection waits for growth");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 6);
    assert_eq!(control.status().return_overflow, 0);
    control.shutdown().expect("no callback is running");
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn delay_line_paths_never_allocate_or_free() {
    growth_and_deferral();
    fill_crossfades();
    prefill();
    write_zero_turns();
    assert_no_audio_heap_traffic();
}

// ===== inheriting replacements (version 0.4) =====

/// Ramp `1` into delay `2` (`frames` frames, inheriting) into gain `3`, to
/// output 0.
fn inheriting(frames: u32) -> Description<TestNode> {
    let (a, dl, g) = (id(1), id(2), id(3));
    let mut d = Description::new();
    d.add(a, TestNode::ramp())
        .add(dl, TestNode::delay(frames).with_inherit())
        .add(g, TestNode::gain(1))
        .connect(a.port(0), dl.port(0))
        .connect(dl.port(0), g.port(0))
        .connect_output(g.port(0), 0);
    d
}

/// Inheriting replacements adopted at a block start and inside a block:
/// `Node::adopt_from` copies history into memory both states own, and the
/// older states go back to control.
#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn inheriting_replacements_never_allocate_or_free() {
    let mut cfg = config(64);
    cfg.fade_frames = 32;
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");
    let mut buffers = Buffers::new();
    let mut k = 0;
    let sizes = &NEW_SIZES;
    control
        .publish(inheriting(10), When::Asap)
        .expect("compiles");
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 4);
    let mut inherited = 0;
    for (i, &frames) in [40_u32, 160, 40, 10].iter().enumerate() {
        let when = if i % 2 == 0 {
            When::Asap
        } else {
            When::AtFrame(control.status().frame + 37)
        };
        let info = control.publish(inheriting(frames), when).expect("compiles");
        assert_eq!(
            info.fading_nodes, 0,
            "nothing fades for an inheriting replacement"
        );
        inherited += info.inherited_states;
        run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 6);
    }
    assert_eq!(inherited, 4);
    let s = control.status();
    assert_eq!((s.return_overflow, s.late_adoptions), (0, 0));
    assert_no_audio_heap_traffic();
    control.shutdown().expect("no callback is running");
}

// ===== parameters from the audio thread (version 0.5) =====

/// Constants `1` to `33` to output 0, each with a carried value. `33` is in
/// a group that its gate `40` keeps closed.
fn param_stage(value: f64) -> Description<TestNode> {
    let mut d = Description::new();
    for n in 1..=33 {
        d.add(id(n), TestNode::dc(0.01, 1))
            .connect_output(id(n).port(0), 0)
            .set_param(id(n), 0, value);
    }
    d.add(id(40), TestNode::gate(0.0))
        .group(GROUP, id(40), [id(33)]);
    d
}

/// Queueing, refusing, applying and discarding values, to awake and asleep
/// nodes, with a full carried table adopted at a block start or inside one.
#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn audio_parameters_never_allocate_or_free() {
    let (mut control, mut audio) = engine();
    let mut buffers = Buffers::new();
    let mut k = 0;
    let sizes = &NEW_SIZES;
    let mut old = control
        .publish(param_stage(0.1), When::Asap)
        .expect("compiles")
        .id;
    run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 3);
    let mut refused = 0_u64;
    for round in 0..24_u32 {
        let when = if round % 2 == 0 {
            When::Asap
        } else {
            When::AtFrame(control.status().frame + 37)
        };
        let desc = param_stage(f64::from(round) * 0.01);
        let new = control.publish(desc, when).expect("compiles").id;
        {
            let _audio = AudioScope::enter();
            // 300 values for nodes 1 to 34 of both plans; 34 is unknown.
            for i in 0..300_u32 {
                let plan = if i % 3 == 0 { old } else { new };
                let n = id(u128::from(1 + i % 34));
                let done = if i % 5 == 0 {
                    audio.queue_param(plan, n, 0, 0.02)
                } else {
                    audio.queue_param_in_run(plan, n, 0, 0.03, i % 70)
                };
                refused += u64::from(done.is_err());
            }
        }
        run_calls(&mut control, &mut audio, &mut buffers, &mut k, sizes, 2);
        old = new;
    }
    // 300 - 256 refused in each round.
    assert_eq!(refused, 24 * 44);
    let s = control.status();
    assert_eq!(s.params_queue_full, refused);
    assert!(s.params_discarded > 0, "some values named nothing");
    assert_eq!(s.return_overflow, 0);
    assert_no_audio_heap_traffic();
    control.shutdown().expect("no callback is running");
}

// ===== the adoption callback (version 0.6) =====

/// Host state the callback switches at an adoption, as a transport, a routing
/// table and a set of meters would.
struct Host {
    adoptions: AtomicUsize,
    plan: AtomicU64,
    call_start: AtomicU64,
    meters: [AtomicU64; 32],
}

impl Host {
    fn new() -> Self {
        Host {
            adoptions: AtomicUsize::new(0),
            plan: AtomicU64::new(0),
            call_start: AtomicU64::new(0),
            meters: core::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    /// What the callback does.
    fn switch(&self, a: Adoption) {
        self.plan.store(a.plan.get(), Ordering::Release);
        self.call_start
            .store(a.frame - u64::from(a.offset), Ordering::Release);
        for (meter, n) in self.meters.iter().zip(0..) {
            meter.store(a.frame + n, Ordering::Release);
        }
        self.adoptions.fetch_add(1, Ordering::Release);
    }

    fn adopted(&self) -> usize {
        self.adoptions.load(Ordering::Acquire)
    }
}

/// Adopts `plans` in turn, at block starts and inside blocks, with a callback
/// that runs inside the audio scope.
fn callback_session(cfg: Config, plans: Vec<Description<TestNode>>) -> Status {
    let (mut control, mut audio) = leyline::new::<TestNode>(cfg).expect("a valid config");
    let mut buffers = Buffers::new();
    let host = Host::new();
    for (i, desc) in plans.into_iter().enumerate() {
        let when = if i % 2 == 0 {
            When::Asap
        } else {
            When::AtFrame(control.status().frame + 37)
        };
        let plan = control.publish(desc, when).expect("compiles").id;
        for _ in 0..2 {
            for n in NEW_SIZES {
                buffers.call_with(&mut audio, n, &mut |a| host.switch(a));
            }
        }
        control.collect();
        assert_eq!(host.adopted(), i + 1, "one call for each adoption");
        assert_eq!(host.plan.load(Ordering::Acquire), plan.get());
    }
    let s = control.status();
    assert_eq!(s.return_overflow, 0);
    control.shutdown().expect("no callback is running");
    s
}

#[test]
#[cfg_attr(miri, ignore = "slow under Miri")]
fn the_adoption_callback_never_allocates_or_frees() {
    let mut cfg = config(64);
    cfg.fade_frames = 32;
    cfg.max_delay_frames = 1_024;
    callback_session(cfg.clone(), [1, 2, 3, 4, 1].map(stage).into());
    callback_session(cfg.clone(), [10, 40, 160].map(inheriting).into());
    cfg.tap_crossing = TapCrossing::AtAdoption;
    let plans = [10, 10, 300].map(|d| tri(d, true)).into();
    let s = callback_session(cfg, plans);
    assert!(s.adoptions_waited_for_growth >= 1, "an adoption waited");
    assert_no_audio_heap_traffic();
}
