//! A step sequencer feeding a synthesizer over an event connection, rendered
//! offline.
//!
//! - The sequencer plays a four-step pattern of its own, with its steps on
//!   heard frames. It also forwards the notes control sends to its input.
//! - Control sends two live notes at heard frames. It then takes the second
//!   one back before it is due.
//! - The synthesizer logs every item it receives into atomics, so nothing on
//!   the audio side allocates. `main` prints the log afterwards.
//!
//! Run it with `cargo run -p leyline-notes --example sequencer`.

use std::f32::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use leyline::{
    Config, Description, Env, EventPorts, Incoming, Io, Node, NodeId, Offline, Ports, Process,
    Retract, Time, When,
};
use leyline_notes::{NoteEvent, NoteId};

/// Frames per block.
const BLOCK: usize = 64;
/// The graph's total latency, fixed, as a music app would set it.
const LATENCY: u32 = 32;
/// Heard frames per step of the pattern.
const STEP: u64 = 128;
/// The pattern's keys.
const PATTERN: [u8; 4] = [60, 63, 67, 70];
/// Room in the synthesizer's log.
const LOG: usize = 32;
/// The kinds of item the log records.
const ON: u64 = 0;
const OFF: u64 = 1;
const RESET: u64 = 2;

/// What the synthesizer received, written with atomics only.
///
/// `Offline` renders on the calling thread, and `main` reads the log after
/// rendering, so relaxed atomics suffice.
struct Log {
    items: [AtomicU64; LOG],
    len: AtomicUsize,
}

impl Log {
    fn new() -> Self {
        Log {
            items: core::array::from_fn(|_| AtomicU64::new(0)),
            len: AtomicUsize::new(0),
        }
    }

    /// Records one item at engine frame `frame`.
    fn push(&self, frame: u64, kind: u64, key: u8) {
        let i = self.len.fetch_add(1, Ordering::Relaxed);
        if let Some(item) = self.items.get(i) {
            let word = (frame << 16) | (kind << 8) | u64::from(key);
            item.store(word, Ordering::Relaxed);
        }
    }

    /// Every item recorded: its engine frame, its kind and its key.
    fn items(&self) -> Vec<(u64, u64, u8)> {
        let n = self.len.load(Ordering::Relaxed).min(LOG);
        let mut out = Vec::with_capacity(n);
        for item in &self.items[..n] {
            let v = item.load(Ordering::Relaxed);
            out.push((v >> 16, (v >> 8) & 0xff, v as u8));
        }
        out
    }
}

/// The application's nodes.
enum App {
    /// The step sequencer: one event input, fed by control, and one event
    /// output. No audio.
    Seq,
    /// A monophonic synthesizer: one event input and one mono audio output.
    Synth(Arc<Log>),
}

/// The state of either node: the note it holds, and the synthesizer's
/// oscillator.
#[derive(Default)]
struct Voice {
    held: Option<(NoteId, u8)>,
    phase: f32,
    freq: f32,
}

fn on(id: NoteId, key: u8) -> NoteEvent {
    NoteEvent::On {
        id,
        channel: 0,
        key,
        velocity: 0.8,
    }
}

fn off(id: NoteId, key: u8) -> NoteEvent {
    NoteEvent::Off {
        id,
        channel: 0,
        key,
        velocity: 0.0,
    }
}

impl Node for App {
    type State = Voice;
    type Event = NoteEvent;

    fn ports(&self) -> Ports<'_> {
        match self {
            App::Seq => Ports::NONE,
            App::Synth(_) => Ports::new(&[], &[1]),
        }
    }

    fn event_ports(&self) -> EventPorts {
        match self {
            App::Seq => EventPorts::new(1, 1),
            App::Synth(_) => EventPorts::new(1, 0),
        }
    }

    fn compatible_with(&self, older: &Self) -> bool {
        core::mem::discriminant(self) == core::mem::discriminant(older)
    }

    fn make_state(&self, _env: &Env) -> Voice {
        Voice::default()
    }

    fn process(&self, voice: &mut Voice, cx: &mut Process<'_, NoteEvent>) {
        match self {
            App::Seq => sequence(voice, cx),
            App::Synth(log) => synthesize(voice, log, cx),
        }
    }
}

/// Forwards control's notes, and plays the pattern: on each step's heard
/// frame, the previous note off and the next one on.
fn sequence(voice: &mut Voice, cx: &mut Process<'_, NoteEvent>) {
    // The heard frame of this run's first sample.
    let heard = cx.frame() + cx.lead();
    let frames = cx.frames();
    let mut p = cx.parts();
    let live = p.events_in.port(0);
    let mut out = p.events_out.port(0);
    let mut next = 0;
    for i in 0..frames {
        let at = i as u32;
        // Pushes must not go back in time, so live notes and steps are
        // interleaved frame by frame. A refused push is counted in
        // `Status::pushes`.
        while let Some(e) = live.get(next).filter(|e| e.frame <= at) {
            if let Incoming::Event(event) = e.kind {
                let _ = out.push(at, event);
            }
            next += 1;
        }
        let h = heard + i as u64;
        if h.is_multiple_of(STEP) {
            if let Some((id, key)) = voice.held.take() {
                let _ = out.push(at, off(id, key));
            }
            let step = (h / STEP) as usize;
            let key = PATTERN[step % PATTERN.len()];
            let id = NoteId(step as u32);
            let _ = out.push(at, on(id, key));
            voice.held = Some((id, key));
        }
    }
}

/// Logs every item it receives at its engine frame, and plays the last note
/// on as a sine. A reset releases it.
fn synthesize(voice: &mut Voice, log: &Log, cx: &mut Process<'_, NoteEvent>) {
    let start = cx.frame();
    let rate = cx.env().sample_rate as f32;
    let mut p = cx.parts();
    let items = p.events_in.port(0);
    let mut port = p.outputs.port(0);
    let mut next = 0;
    for (i, sample) in port.channel(0).iter_mut().enumerate() {
        while let Some(e) = items.get(next).filter(|e| e.frame as usize <= i) {
            let frame = start + u64::from(e.frame);
            match e.kind {
                Incoming::Event(NoteEvent::On { id, key, .. }) => {
                    log.push(frame, ON, key);
                    voice.held = Some((id, key));
                    voice.freq = 440.0 * ((f32::from(key) - 69.0) / 12.0).exp2();
                }
                Incoming::Event(NoteEvent::Off { id, key, .. }) => {
                    log.push(frame, OFF, key);
                    if voice.held.is_some_and(|(held, _)| held == id) {
                        voice.held = None;
                    }
                }
                Incoming::Event(_) => {}
                Incoming::Reset(_) => {
                    log.push(frame, RESET, 0);
                    voice.held = None;
                }
            }
            next += 1;
        }
        if voice.held.is_some() {
            voice.phase = (voice.phase + voice.freq / rate).fract();
            *sample = 0.2 * (voice.phase * TAU).sin();
        } else {
            *sample = 0.0;
        }
    }
}

fn main() {
    let mut config = Config::new(48_000, BLOCK as u32);
    config.fixed_latency = Some(LATENCY);
    let mut engine = Offline::<App>::new(config).expect("a valid config");
    let log = Arc::new(Log::new());
    let (seq, synth) = (NodeId(1), NodeId(2));
    let mut desc = Description::new();
    desc.add(seq, App::Seq)
        .add(synth, App::Synth(log.clone()))
        .connect_sends(seq.port(0))
        .connect_events(seq.port(0), synth.port(0))
        .connect_output(synth.port(0), 0);
    engine
        .control
        .publish(desc, When::AtFrame(0))
        .expect("the graph compiles");
    let lead = engine.control.lead(synth).expect("a live node");

    // Two live notes at heard frames. Each reaches the sequencer `lead`
    // frames earlier, lined up with the latency the graph compensates.
    let sends = [
        (200, on(NoteId(100), 72)),
        (260, off(NoteId(100), 72)),
        (400, on(NoteId(101), 76)),
        (460, off(NoteId(101), 76)),
    ];
    for (heard, event) in sends {
        engine
            .control
            .send(seq, 0, event, Time::Heard(heard))
            .expect("queued");
    }
    // The second live note is taken back before it is due: everything sent
    // to the sequencer for heard frame 400 on.
    let second = Retract::node(seq, Time::Heard(400)).events_only();
    engine.control.retract(second).expect("queued");

    let (mut left, mut right) = ([0.0_f32; BLOCK], [0.0_f32; BLOCK]);
    for _ in 0..8 {
        let mut outputs: [&mut [f32]; 2] = [&mut left, &mut right];
        engine.render(Io::new(BLOCK, &[], &mut outputs));
    }

    println!("the synthesizer's lead: {lead} frames");
    for (frame, kind, key) in log.items() {
        let what = match kind {
            ON => "note on",
            OFF => "note off",
            RESET => "reset",
            _ => "unknown",
        };
        let heard = frame + lead;
        println!("frame {frame:>4} (heard {heard:>4}): {what:<8} key {key}");
    }
    let d = engine.control.status().delivery;
    println!("retracted {}, late {}", d.events_retracted, d.events_late);
}
