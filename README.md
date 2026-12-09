![Leyline](docs/images/audio-graph.png)

# Leyline

**A realtime audio graph: delay compensation, state that survives changes, lock-free hand-over to the audio thread, and events and parameter changes delivered at exact frames.**

Leyline is the component that routes and processes audio through a graph of nodes in realtime, and is part of
**Signals & Sorcery**, an ecosystem of Rust audio components for building high-performance audio applications and
DAWs.

**Status: early, version 2 (0.2).** The graph works and is tested; its interface may change. It is not on crates.io.
Version 2 adds event ports and timed delivery, and breaks the version 1 interface: [CHANGELOG.md](CHANGELOG.md) lists
what changed and what a version 1 user must change. The compiler from an edit model to a graph is planned as a separate
crate.

**Documentation:** [signalsandsorcery.com/components/leyline-audio-graph](https://signalsandsorcery.com/components/leyline-audio-graph/) · [all twelve components](https://signalsandsorcery.com/components/) · [for agents](https://signalsandsorcery.com/#for-agents) · [llms.txt](https://signalsandsorcery.com/llms.txt)

## Start

You need [Rust](https://rustup.rs) 1.99.1 or later. On a new Linux machine, also install a C linker (`sudo apt install
build-essential` on Ubuntu). Then, in your project's folder (`cargo new my-app` makes one):

```sh
cargo add leyline --git https://github.com/shiehn/leyline-audio-graph
```

This is a whole `src/main.rs`: a tone through a gain, rendered offline.

```rust
use leyline::{
    Change, Config, Description, Env, Io, Node, NodeId, Offline, ParamIndex, Ports, Process, Time,
    When,
};

enum Synth {
    Tone(f32),
    Gain,
}

impl Node for Synth {
    type State = f32; // the tone's phase, in turns
    type Event = (); // no event ports
    fn ports(&self) -> Ports<'_> {
        match self {
            Synth::Tone(_) => Ports::new(&[], &[1]),
            Synth::Gain => Ports::new(&[1], &[1]),
        }
    }
    fn param_count(&self) -> u16 {
        1
    }
    fn param_default(&self, _index: ParamIndex) -> f64 {
        0.5
    }
    fn compatible_with(&self, older: &Self) -> bool {
        core::mem::discriminant(self) == core::mem::discriminant(older)
    }
    fn make_state(&self, _env: &Env) -> f32 {
        0.0
    }
    fn process(&self, phase: &mut f32, cx: &mut Process<'_>) {
        let (gain, rate) = (cx.param(0) as f32, cx.env().sample_rate as f32);
        let (inputs, mut outputs) = cx.split();
        let mut port = outputs.port(0);
        let out = port.channel(0);
        match self {
            Synth::Tone(freq) => {
                for s in out.iter_mut() {
                    *phase = (*phase + freq / rate).fract();
                    *s = gain * (*phase * core::f32::consts::TAU).sin();
                }
            }
            Synth::Gain => {
                for (s, i) in out.iter_mut().zip(inputs.port(0).channel(0)) {
                    *s = gain * *i
                }
            }
        }
    }
}

fn main() {
    let mut engine = Offline::<Synth>::new(Config::new(48_000, 128)).expect("a valid config");
    let (tone, gain) = (NodeId(1), NodeId(2));
    let mut desc = Description::new();
    desc.add(tone, Synth::Tone(440.0))
        .add(gain, Synth::Gain)
        .connect(tone.port(0), gain.port(0))
        .connect_output(gain.port(0), 0);
    engine
        .control
        .publish(desc, When::Asap)
        .expect("the graph compiles");
    engine
        .control
        .set_param(gain, 0, Change::Step(0.25), Time::NowPlus(64))
        .expect("the change is queued");
    let (mut left, mut right) = ([0.0_f32; 128], [0.0_f32; 128]);
    let mut outputs: [&mut [f32]; 2] = [&mut left, &mut right];
    engine.render(Io::new(128, &[], &mut outputs));
    println!(
        "peak {:.3}",
        left.iter().fold(0.0_f32, |m, s| m.max(s.abs()))
    );
}
```

For events, run the step sequencer example from a clone of this repository: a sequencer node sends notes over an event
connection into a synthesizer node, control sends notes at heard frames and takes one back, and the synthesizer's log is
printed with its frames.

```sh
cargo run -p leyline-notes --example sequencer
```

## What it does

You bring the nodes, usually one enum; Leyline brings the mechanism. It ships no DSP.

- **Compile.** A description (nodes with identities you choose, and connections between their ports) becomes an
  immutable plan: nodes in levels that respect every connection, and buffers reused by liveness. Cycles, missing ports
  and anything over the caps you set are typed errors, and nothing changes.
- **Delay compensation.** Each node reports its latency, and every path into a node is delayed to line up with the
  latest one. A latency change crossfades between the old and new delay, and a delay line that must grow copies its
  history in bounded steps, so the audio thread never stalls.
- **State that survives.** A node keeps its state across new plans while its identity stays and it says it is
  compatible. A new or incompatible node fades in; one that leaves fades out first. Connections fade in and out too.
- **Lock-free hand-over.** A new plan reaches the audio thread through a mailbox, at once or at an exact frame, which
  splits the block there. Plans and states are freed on the control thread only.
- **Event ports.** The application chooses its event type (`Node::Event`: a `Copy` value, never boxed; `()` for none),
  and each node declares event inputs and outputs beside its audio ports. `connect_events` joins an output to an input,
  with fan-in and fan-out; `connect_sends` lets control's timed sends feed an input. Event connections order nodes like
  audio ones, so a cycle is refused, and are delayed by the same compensation, so a node's events stay lined up with its
  audio. Inside a run a node pushes events at frames in order, and a node downstream reads them in the same run, merged
  into one slice sorted by frame, then resets first, then feed in description order. A node without event ports behaves
  exactly as in version 1.
- **Timed delivery.** Control sends an event or a parameter change at one of three kinds of time:
  - a **heard** frame, when its effect should reach the output. Each node converts it with its lead (the total latency
    minus the node's input arrival time, 0 for a node that reaches no output), in the plan running at delivery, so it
    stays lined up after an edit changes the latency. This is the time for timeline content;
  - a **processing** frame, for live input;
  - **now**, the next block, plus an offset inside it.

  Delivery does not depend on how blocks are cut, as long as every send arrives before it is due, no buffer refuses or
  defers an item, and plans are adopted at exact frames. A late event is always delivered, at the first frame of the
  run, flagged and counted; an item an input had no room for comes in a later run, flagged `deferred` and counted apart.
- **Retraction and seek.** `retract` takes back undelivered sends from a frame on, for one node or for all, events,
  parameters or both, in order with the sends. `seek` retracts everything from a position and tells every event input
  to reset, each at the frame lined up with its audio; then send what should already sound there. What is taken back is
  counted apart from losses.
- **Edits never leave a note hanging.** Audio connections fade; events cannot. When what feeds an event input changes (a
  connection or control feed removed, a source removed or replaced, the feeds reordered) or its node leaves, the node
  reads a reset on that input at the adoption frame, and decides what to release.
- **Parameters are changes:** a step to a value, or a ramp to a value over a number of frames, with the same timing,
  delivery and retraction as events. Smoothing stays the node's job: it reads the target, the length and where the last
  change started.
- **Device stop.** After you stop the device, control takes everything back without waiting, even if the device calls
  once more.
- **Offline** rendering runs the same plan and node code, and gives the same output, bit for bit.

The audio thread never allocates, frees, locks or makes a system call. Event delay rings are allocated and freed on the
control thread, like delay lines. Nothing is dropped silently: every refusal, and every late, deferred, retracted, cut
or dropped item, is counted in `Status`.

```rust,ignore
control.send(seq, 0, note_on, Time::Heard(96_000))?; // timeline content
control.set_param(synth, 0, Change::Ramp { to: 0.5, frames: 480 }, Time::Heard(96_000))?;
control.retract(Retract::node(seq, Time::Heard(100_000)))?; // the user edited what follows
control.seek(Time::Heard(192_000))?; // take everything back, reset every event input
```

## Notes between authors: `leyline-notes`

A second, small crate in this repository, `crates/leyline-notes`, defines a standard note event, so that nodes from
different authors interoperate. Use `NoteEvent` as your `Node::Event`, or wrap it in your own enum beside region,
transport and other application events.

- `NoteEvent`: note on and off with an id, a channel, a key and a velocity; a choke; per-note expression; channel
  controllers; pitch bend; all notes off. Values are normalised floats.
- `NoteId`: a note's handle, separate from its key, so overlapping notes on one key and per-note expression work. Key by
  `(EventIn::feed, NoteId)` when merging sources.
- `HeldNotes<N>`: the notes sounding in a node, without allocating, so a reset can release exactly what came through
  one feed or all of them.
- MIDI 1.0 channel-message conversion, behind the `midi1` feature, on by default.

It depends on nothing, allocates nothing and needs no `std`. `leyline` does not depend on it.

## Caps

Everything the audio thread touches is sized at creation from `Config`. A description over a cap is refused with a
typed error, and nothing changes. Version 2 adds these caps (defaults from `Config::new`):

| Cap | Default |
|---|---|
| `max_event_ports_per_node` | 8 inputs, and 8 outputs |
| `max_event_connections`, counting control feeds | 1,024 |
| `max_events_per_output`, per run | 256 |
| `max_events_per_input`, per run, for delayed connections and control's sends | 1,024 |
| `delayed_events_per_connection` | 256 |
| `max_event_delay_bytes`, all event delay rings | 4 MiB |
| `timed_send_capacity`, sends not yet delivered | 8,192 |
| `send_queue_len`, every message from control (replaces `param_queue_len`) | 1,024 |
| `seek_queue_len` | 8 |

`Config::event_bytes` reports what event delivery allocates at creation, and `PlanInfo::event_bytes` each plan's event
buffers.

## Measured

On an Intel i7-7700 (Linux), 1,000 nodes, 128-frame blocks at 48 kHz, from
`cargo test --release -p leyline --test bench -- --ignored --nocapture`:

| Graph | Audio thread, median | Audio thread, 99.9 % | Publishing a change |
|---|---|---|---|
| A chain | 0.33 % of a block | 0.93 % | at most 1.0 ms |
| One wide fan-in | 1.29 % | 2.56 % | at most 1.1 ms |
| A random graph | 2.37 % | 4.19 % | at most 1.5 ms |

These figures are version 1's; version 2 has not been re-measured yet. The benchmark's nodes have no event ports, which
in version 2 cost one branch per node per run.

## Platforms

| Platform | Status |
|---|---|
| macOS, Linux and Windows | Tests pass |
| Web (wasm32), Android, iOS | Builds |

`leyline` uses only `std`, with no required CPU feature and no dependency. `leyline-notes` needs no `std` and has no
dependency.

## Tests

```text
cargo test --workspace --release                       # every test, both crates
cargo run -p leyline-notes --example sequencer          # the event example
RUSTFLAGS="--cfg loom" cargo test --release --lib loom # the concurrency models, each run two ways
bash crates/leyline/scripts/mutants.sh                 # each deliberate bug must be caught
cargo +nightly miri test --lib --test state --test delay
```

- **Delivery** is checked against frames worked out by hand (`tests/sends.rs`): heard and processing times through
  nodes with latency, before and after an edit that changes the latency, and `Now` and `NowPlus`.
- **Block cuts** (`tests/reference.rs`): random graphs, sends and retractions under random block cuts give the same
  delivered events as a small reference model.
- **Events, resets, retraction and parameters** have a file each (`tests/events.rs`, `tests/resets.rs`,
  `tests/retract.rs`, `tests/params.rs`): merging, order on one connection across a delay change, rings, refused
  pushes, late against deferred, every reset cause, seeks, retraction by node, frame and scope, steps and ramps.
- **Memory** (`tests/alloc.rs`): a counting allocator shows the audio thread never allocates or frees, including across
  event ring attach and detach.
- **Caps** (`tests/caps.rs`): every cap, the new event caps included, refuses with a typed error and changes nothing.
- **Concurrency**: the loom models cover the mailbox, the rings, the ownership word, freeing, and in version 2 the
  message ring with its credits, sends following their plan, event-slot reuse and ring attach and detach.

The mutant script has two sections, each with its own unmutated baseline. **Loom**: each mutant is built with
`--cfg loom --cfg leyline_mutant="NAME"` and at least one of its listed models must fail. **Behaviour**: each mutant is
built with `--cfg leyline_mutant="NAME"` into its own target directory and at least one of its listed integration tests
must fail. A mutant that survives, or does not compile, fails the script. `LEYLINE_MUTANTS=loom` or `behaviour` runs one
section; names given as arguments run only those mutants.

## Not yet

- Per-parameter or per-port latency: a node's latency applies to its events and parameters as to its audio.
- Connections from event outputs to parameters.
- Running the levels of a plan in parallel: the plan keeps its levels for that.
- The compiler from an edit model to a graph: a separate crate, later.

## The Signals & Sorcery components

Signals & Sorcery is an ecosystem of twelve Rust audio components ([signalsandsorcery.com](https://signalsandsorcery.com)). Each one is useful on its own, and together they
make a complete engine for audio applications and DAWs. Components meet at small published interfaces (traits, plain
data types, a wire protocol and documented file formats), never at each other's internals, so any one of them can be
replaced by another crate or by your own code.

| Component | Repository | Role | Status |
|---|---|---|---|
| [Runecraft](https://signalsandsorcery.com/components/runecraft-audio-core/) | [runecraft-audio-core](https://github.com/shiehn/runecraft-audio-core) | Shared contracts, realtime safety, process isolation and realtime-safe logging: the floor every other component stands on | Available (0.4, macOS) |
| [Orrery](https://signalsandsorcery.com/components/orrery-musical-time/) | [orrery-musical-time](https://github.com/shiehn/orrery-musical-time) | Tempo and meter, transports, bar, beat and sample maths, timed MIDI | Available (0.4, macOS) |
| [Summoner](https://signalsandsorcery.com/components/summoner-plugin-host/) | [summoner-plugin-host](https://github.com/shiehn/summoner-plugin-host) | Out-of-process VST3 and Audio Unit plugin hosting with crash isolation | Available (0.4, macOS) |
| [Aethergate](https://signalsandsorcery.com/components/aethergate-audio-platform/) | [aethergate-audio-platform](https://github.com/shiehn/aethergate-audio-platform) | Audio devices on macOS, Linux and Windows, and a simulated device for tests | Early |
| [Leyline](https://signalsandsorcery.com/components/leyline-audio-graph/) | [leyline-audio-graph](https://github.com/shiehn/leyline-audio-graph) | A realtime audio graph with delay compensation, state that survives changes and lock-free hand-over | Early |
| [Cantrips](https://signalsandsorcery.com/components/cantrips-audio-dsp/) | [cantrips-audio-dsp](https://github.com/shiehn/cantrips-audio-dsp) | Small audio processors over plain buffers: gain, pan, meters, a compressor, a limiter and a sampler | Early |
| [Scriptorium](https://signalsandsorcery.com/components/scriptorium-audio-media/) | [scriptorium-audio-media](https://github.com/shiehn/scriptorium-audio-media) | Decode and encode, a sample store, streaming from disk, crash-safe recording | Early |
| [Tapestry](https://signalsandsorcery.com/components/tapestry-session-model/) | [tapestry-session-model](https://github.com/shiehn/tapestry-session-model) | Tracks, clips, lanes and scenes; edits with undo; a crash-safe project store | Planned |
| [Procession](https://signalsandsorcery.com/components/procession-timeline-engine/) | [procession-timeline-engine](https://github.com/shiehn/procession-timeline-engine) | What plays in each block: regions, notes, automation, launches | Planned |
| [Grimoire](https://signalsandsorcery.com/components/grimoire-daw-engine/) | [grimoire-daw-engine](https://github.com/shiehn/grimoire-daw-engine) | The assembled engine and its headless JSON-RPC protocol | Planned |
| [Familiar](https://signalsandsorcery.com/components/familiar-plugin-sdk/) | [familiar-plugin-sdk](https://github.com/shiehn/familiar-plugin-sdk) | An SDK for plugins and panels that extend a Signals & Sorcery engine | Planned |
| [Glyphwork](https://signalsandsorcery.com/components/glyphwork-audio-ui/) | [glyphwork-audio-ui](https://github.com/shiehn/glyphwork-audio-ui) | Audio UI widgets: meters, knobs, faders, waveforms | Planned |

Dependencies point down, never up. A component may depend on components in the rows below it, never on one above
it, and most need far less than everything below them.

```text
Extend and display   Familiar, Glyphwork
The engine           Grimoire
Musical structure    Tapestry, Procession
Signal flow          Leyline
Sound and devices    Cantrips, Scriptorium, Aethergate, Summoner
The floor            Runecraft, Orrery
```

## Licence

MIT. See [LICENSE](LICENSE).
