![Leyline](docs/images/audio-graph.png)

# Leyline

**A realtime audio graph with delay compensation, and a compiler from an edit model to a graph.**

Leyline is the component that routes and processes audio through a graph of nodes in realtime, and is part of
**Signals & Sorcery**, an ecosystem of Rust audio components for building high-performance audio applications and
DAWs.

**Status: Planned: no code yet. This repository holds the design.**

**Documentation:** [signalsandsorcery.com/components/leyline-audio-graph](https://signalsandsorcery.com/components/leyline-audio-graph/) · [all twelve components](https://signalsandsorcery.com/components/) · [for agents](https://signalsandsorcery.com/#for-agents) · [llms.txt](https://signalsandsorcery.com/llms.txt)

## What it does

A graph describes nodes (a sampler, a plugin chain, a fader, a bus) and the connections between them. Leyline takes
that description and turns it into something the audio thread can run every block, then keeps it running while the
description changes.

- **Compile.** A graph description becomes a schedule: nodes in an order that respects every connection, buffers
  assigned to slots so memory is reused, and parallel levels where nodes don't depend on each other.
- **Plugin delay compensation.** Each node reports its latency. Leyline adds the delays that keep every path to a
  mixing point aligned, so a plugin with a lookahead doesn't smear the mix.
- **Incremental recompile.** When the description changes, Leyline compares it with the running schedule. Nodes are
  matched by a stable identity you give them, so a reverb's tail, a compressor's envelope or a sampler's voices
  survive the change.
- **Lock-free publish.** The new schedule is handed to the audio thread through a mailbox. The audio thread swaps it
  in at a block boundary, and the old one is retired on a control thread. No lock, no allocation on the audio side.
- **Parameter commands.** Parameter changes travel on a ring to the audio thread and land at a sample offset.
- **One code path for live and offline.** Offline render runs the same schedule, faster than realtime, so a bounce
  matches what you heard.
- **The edit-model compiler.** A separate, swappable compiler turns a mixer description (channels, folders, sends,
  plugin chains) into a graph description. Leyline defines that description, so
  [Tapestry](https://github.com/shiehn/tapestry-session-model) can produce one from a project and any other model
  can too. It's a pure function, so the same input always gives the same graph.

## How it will be used

```rust
// Illustrative sketch: planned, not final.
use leyline::{GraphDesc, Node, NodeId, PrepareCfg, ProcessIo, BlockCtx};

// A custom node: prepared on a control thread, processed on the audio thread.
struct Tremolo { phase: f32, rate: f32 }

impl Node for Tremolo {
    fn prepare(&mut self, cfg: &PrepareCfg) { /* may allocate here */ }
    fn latency(&self) -> u32 { 0 }
    fn process(&mut self, io: &mut ProcessIo<'_>, ctx: &BlockCtx) {
        // audio thread: no allocation, no lock, no system call
    }
}

let mut desc = GraphDesc::new();
let player = desc.add(NodeId::from("track-1/player"), sampler_node);
let trem = desc.add(NodeId::from("track-1/tremolo"), Box::new(Tremolo::new()));
desc.connect(player, trem);
desc.connect(trem, desc.output());

let mut graph = leyline::Graph::new(48_000.0, 256);
graph.publish(&desc)?;              // compile, diff against the running schedule, hand it over

// Later, offline, with the same description:
let wav = graph.render_offline(&desc, 0..total_frames)?;
```

## Design principles

- **Realtime contracts are written down.** Every trait method says which thread may call it and whether it may
  allocate, lock or block. Tests run the audio path inside [Runecraft](https://github.com/shiehn/runecraft-audio-core)'s
  allocation guard.
- **Built-in nodes stay fast.** Common nodes are a closed set for speed; custom nodes are one extra variant, so they
  cost one indirect call.
- **Live equals offline.** The same graph rendered live and offline gives the same samples. That is a test, not a hope.
- **No global state.** A graph is a value; two graphs in one process are independent.
- **Headless.** No user interface, no devices: Leyline runs wherever its `process` is called.
- **Platforms.** macOS, Windows and Linux. Running a graph inside a Web Audio worklet through WebAssembly is a later
  exploration.

## How it fits

Leyline is the "signal flow" row of Signals & Sorcery. Its core depends only on the floor:
[Runecraft](https://github.com/shiehn/runecraft-audio-core) for the handoffs and arena, and
[Orrery](https://github.com/shiehn/orrery-musical-time) for transports. Its built-in mixer nodes wrap
[Cantrips](https://github.com/shiehn/cantrips-audio-dsp), and an optional adapter turns a
[Summoner](https://github.com/shiehn/summoner-plugin-host) chain into a plugin node, so the graph's own code names
neither. Above it,
[Procession](https://github.com/shiehn/procession-timeline-engine) feeds it what plays and
[Grimoire](https://github.com/shiehn/grimoire-daw-engine) owns its life.

What Leyline deliberately doesn't do:

- **No tracks or clips.** The graph knows nodes and edges. Tracks are Tapestry's, and the compiler between them is
  replaceable, and needs nothing from Tapestry.
- **No scheduling of musical events.** Which notes and regions fall in a block is Procession's job.
- **No devices.** It runs inside a callback someone else owns, such as
  [Aethergate](https://github.com/shiehn/aethergate-audio-platform)'s.
- **No large DSP library.** fundsp, dasp and others are welcome as custom nodes; an adapter for Firewheel nodes may
  come later.

## The Signals & Sorcery components

Signals & Sorcery is an ecosystem of twelve Rust audio components ([signalsandsorcery.com](https://signalsandsorcery.com)). Each one is useful on its own, and together they
make a complete engine for audio applications and DAWs. Components meet at small published interfaces (traits, plain
data types, a wire protocol and documented file formats), never at each other's internals, so any one of them can be
replaced by another crate or by your own code.

| Component | Repository | Role | Status |
|---|---|---|---|
| [Runecraft](https://signalsandsorcery.com/components/runecraft-audio-core/) | [runecraft-audio-core](https://github.com/shiehn/runecraft-audio-core) | Shared contracts, realtime safety, process isolation and realtime-safe logging: the floor every other component stands on | Available (0.1, macOS) |
| [Orrery](https://signalsandsorcery.com/components/orrery-musical-time/) | [orrery-musical-time](https://github.com/shiehn/orrery-musical-time) | Tempo and meter, transports, bar, beat and sample maths, timed MIDI | Available (0.1, macOS) |
| [Summoner](https://signalsandsorcery.com/components/summoner-plugin-host/) | [summoner-plugin-host](https://github.com/shiehn/summoner-plugin-host) | Out-of-process VST3 and Audio Unit plugin hosting with crash isolation | Available (0.1, macOS) |
| [Aethergate](https://signalsandsorcery.com/components/aethergate-audio-platform/) | [aethergate-audio-platform](https://github.com/shiehn/aethergate-audio-platform) | Audio devices (cpal, CoreAudio, a fake device for tests) and shared-memory meters | Planned |
| [Leyline](https://signalsandsorcery.com/components/leyline-audio-graph/) | [leyline-audio-graph](https://github.com/shiehn/leyline-audio-graph) | A realtime audio graph with delay compensation, and a compiler from an edit model to a graph | Planned |
| [Cantrips](https://signalsandsorcery.com/components/cantrips-audio-dsp/) | [cantrips-audio-dsp](https://github.com/shiehn/cantrips-audio-dsp) | Built-in mixer DSP: sampler, fader, pan, meters, compressor | Planned |
| [Scriptorium](https://signalsandsorcery.com/components/scriptorium-audio-media/) | [scriptorium-audio-media](https://github.com/shiehn/scriptorium-audio-media) | Decode and encode, a sample store, streaming voices, crash-safe recording | Planned |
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
