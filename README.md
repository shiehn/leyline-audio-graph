![Leyline](docs/images/audio-graph.png)

# Leyline

**A realtime audio graph: delay compensation, state that survives changes, and lock-free hand-over to the audio thread.**

Leyline is the component that routes and processes audio through a graph of nodes in realtime, and is part of
**Signals & Sorcery**, an ecosystem of Rust audio components for building high-performance audio applications and
DAWs.

**Status: early.** The graph works and is tested; its interface may change. It is not on crates.io. The compiler from an
edit model to a graph is planned as a separate crate.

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
    Config, Description, Env, Io, Node, NodeId, Offline, ParamIndex, Ports, Process, When,
};

enum Synth {
    Tone(f32),
    Gain,
}

impl Node for Synth {
    type State = f32; // the tone's phase, in turns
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
        .set_param(gain, 0, 0.25, 64)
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
- **Parameters** arrive at a frame offset inside the block and stay with the plan they were meant for, even while a new
  plan is being handed over.
- **Device stop.** After you stop the device, control takes everything back without waiting, even if the device calls
  once more.
- **Offline** rendering runs the same plan and node code, and gives the same output, bit for bit.

The audio thread never allocates, frees, locks or makes a system call.

## Measured

On an Intel i7-7700 (Linux), 1,000 nodes, 128-frame blocks at 48 kHz, from
`cargo test --release -p leyline --test bench -- --ignored --nocapture`:

| Graph | Audio thread, median | Audio thread, 99.9 % | Publishing a change |
|---|---|---|---|
| A chain | 0.33 % of a block | 0.93 % | at most 1.0 ms |
| One wide fan-in | 1.29 % | 2.56 % | at most 1.1 ms |
| A random graph | 2.37 % | 4.19 % | at most 1.5 ms |

## Platforms

| Platform | Status |
|---|---|
| macOS, Linux and Windows | Tests pass |
| Web (wasm32), Android, iOS | Builds |

Only `std` is used, with no required CPU feature.

## Tests

```text
cargo test --release                                   # every test
RUSTFLAGS="--cfg loom" cargo test --release --lib loom # the concurrency models, each run two ways
bash crates/leyline/scripts/mutants.sh                 # each deliberate bug must be caught by a model
cargo +nightly miri test --lib --test state --test delay
```

## Not yet

- Event ports (notes, MIDI) between nodes: planned for the next version.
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
