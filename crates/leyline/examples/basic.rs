//! A tone through a gain, rendered offline: the smallest complete use of leyline.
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
