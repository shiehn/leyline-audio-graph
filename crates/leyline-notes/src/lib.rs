//! # leyline-notes
//!
//! A standard note event for leyline graphs. Use it as `Node::Event`, or wrap
//! it in your own enum beside region, transport and other application events.
//! Region starts, stops and loop wraps are deliberately left out: they belong
//! to the sequencing crate's own event type.
//!
//! **Why notes carry an id.** Per-note expression (MPE, MIDI 2.0) and
//! overlapping notes on one key need a handle that is not the key. MIDI 1.0
//! input maps to `id = channel << 7 | key`.
//!
//! It depends on nothing, allocates nothing and needs no `std`.
#![no_std]

/// A note's handle, unique among the notes sounding from one source.
///
/// Two sources may reuse an id. Key by `(EventIn::feed, NoteId)` when
/// merging.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NoteId(pub u32);

/// A per-note expression dimension.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Expression {
    /// Pitch offset, in semitones.
    Tuning,
    /// Pressure, 0 to 1.
    Pressure,
    /// Timbre (MPE's slide), 0 to 1.
    Timbre,
    /// Volume gain, 0 to 1.
    Volume,
    /// Pan, −1 (left) to 1 (right).
    Pan,
}

/// A note event. Values are normalised floats, so that MIDI 1.0, MPE and
/// MIDI 2.0 sources all fit.
#[derive(Copy, Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum NoteEvent {
    /// A note starts.
    On {
        /// Its handle.
        id: NoteId,
        /// MIDI channel, 0 to 15.
        channel: u8,
        /// Key, 0 to 127. Middle C is 60.
        key: u8,
        /// Velocity, 0 to 1.
        velocity: f32,
    },
    /// A note is released. It may keep sounding through its release.
    Off {
        /// The handle given at `On`.
        id: NoteId,
        /// Channel.
        channel: u8,
        /// Key.
        key: u8,
        /// Release velocity, 0 to 1.
        velocity: f32,
    },
    /// A note stops at once, without a release (a choke, a voice steal).
    Choke {
        /// The handle given at `On`.
        id: NoteId,
    },
    /// A per-note expression value.
    Expression {
        /// The note.
        id: NoteId,
        /// The dimension.
        kind: Expression,
        /// The value, in the dimension's range.
        value: f32,
    },
    /// A channel-wide controller. Numbers 0 to 127 are MIDI 1.0's. Higher
    /// numbers are free for application use.
    Controller {
        /// Channel.
        channel: u8,
        /// Controller number.
        number: u16,
        /// Value, 0 to 1.
        value: f32,
    },
    /// Channel-wide pitch bend, −1 to 1 of the receiver's range.
    PitchBend {
        /// Channel.
        channel: u8,
        /// The bend.
        value: f32,
    },
    /// Release every note, on one channel or on all.
    AllNotesOff {
        /// The channel, or `None` for every channel.
        channel: Option<u8>,
    },
}

/// Shifts `key` by `semitones`, clamped to 0..=127.
fn shift_key(key: u8, semitones: i8) -> u8 {
    (i16::from(key) + i16::from(semitones)).clamp(0, 127) as u8
}

#[cfg(feature = "midi1")]
mod midi1 {
    use super::NoteId;

    /// MIDI 1.0 controller 123: All Notes Off.
    pub(super) const ALL_NOTES_OFF: u8 = 123;

    /// The note id a MIDI 1.0 note maps to: `channel << 7 | key`.
    pub(super) fn id(channel: u8, key: u8) -> NoteId {
        NoteId((u32::from(channel) << 7) | u32::from(key))
    }

    /// A 7-bit data value as 0 to 1.
    pub(super) fn unit(byte: u8) -> f32 {
        f32::from(byte) / 127.0
    }

    /// 0 to 1 as a 7-bit data value, rounded to nearest. NaN gives 0.
    pub(super) fn byte(value: f32) -> u8 {
        (value.clamp(0.0, 1.0) * 127.0 + 0.5) as u8
    }

    /// A 14-bit pitch-bend value as −1 to 1, with 8,192 at the centre.
    ///
    /// Below the centre a step is 1/8,192; above it, 1/8,191, so that both
    /// ends reach exactly −1 and 1.
    pub(super) fn bend(raw: u16) -> f32 {
        let centred = f32::from(raw) - 8_192.0;
        if raw < 8_192 {
            centred / 8_192.0
        } else {
            centred / 8_191.0
        }
    }

    /// −1 to 1 as a 14-bit pitch-bend value, rounded to nearest. NaN gives
    /// the centre.
    pub(super) fn raw_bend(value: f32) -> u16 {
        let x = value.clamp(-1.0, 1.0);
        if x < 0.0 {
            8_192 - ((-x) * 8_192.0 + 0.5) as u16
        } else {
            8_192 + (x * 8_191.0 + 0.5) as u16
        }
    }
}

impl NoteEvent {
    /// The event with its key shifted by `semitones`, clamped to 0..=127.
    /// Events without a key are returned unchanged.
    ///
    /// The id is kept, so the matching `Off` still finds its note.
    #[must_use]
    pub fn transposed(self, semitones: i8) -> Self {
        match self {
            NoteEvent::On {
                id,
                channel,
                key,
                velocity,
            } => NoteEvent::On {
                id,
                channel,
                key: shift_key(key, semitones),
                velocity,
            },
            NoteEvent::Off {
                id,
                channel,
                key,
                velocity,
            } => NoteEvent::Off {
                id,
                channel,
                key: shift_key(key, semitones),
                velocity,
            },
            other => other,
        }
    }

    /// Parses a MIDI 1.0 channel message. A note-on with velocity 0 is an
    /// `Off`. Returns `None` for anything else.
    ///
    /// **Mapping**
    /// - Note on and off become `On` and `Off`, with
    ///   `id = channel << 7 | key` and the velocity divided by 127. A note-on
    ///   with velocity 0 becomes an `Off` with release velocity 64/127, as
    ///   MIDI 1.0 specifies.
    /// - Polyphonic key pressure becomes an `Expression` of kind `Pressure`
    ///   on the same id.
    /// - Controller 123 becomes `AllNotesOff` on the channel. Every other
    ///   controller becomes a `Controller`, its value divided by 127.
    /// - Pitch bend becomes a `PitchBend` from −1 to 1, with 8,192 at 0.
    ///
    /// **Refused (`None`):** program change, channel pressure, system
    /// messages, a first byte that is not a status byte (running status is
    /// not resolved here: pass whole messages), and data bytes with the top
    /// bit set.
    #[cfg(feature = "midi1")]
    #[must_use]
    pub fn from_midi1(bytes: [u8; 3]) -> Option<Self> {
        let [status, d1, d2] = bytes;
        if status & 0x80 == 0 || d1 & 0x80 != 0 || d2 & 0x80 != 0 {
            return None;
        }
        let channel = status & 0x0F;
        match status & 0xF0 {
            0x80 => Some(NoteEvent::Off {
                id: midi1::id(channel, d1),
                channel,
                key: d1,
                velocity: midi1::unit(d2),
            }),
            0x90 if d2 == 0 => Some(NoteEvent::Off {
                id: midi1::id(channel, d1),
                channel,
                key: d1,
                velocity: midi1::unit(64),
            }),
            0x90 => Some(NoteEvent::On {
                id: midi1::id(channel, d1),
                channel,
                key: d1,
                velocity: midi1::unit(d2),
            }),
            0xA0 => Some(NoteEvent::Expression {
                id: midi1::id(channel, d1),
                kind: Expression::Pressure,
                value: midi1::unit(d2),
            }),
            0xB0 if d1 == midi1::ALL_NOTES_OFF => Some(NoteEvent::AllNotesOff {
                channel: Some(channel),
            }),
            0xB0 => Some(NoteEvent::Controller {
                channel,
                number: u16::from(d1),
                value: midi1::unit(d2),
            }),
            0xE0 => Some(NoteEvent::PitchBend {
                channel,
                value: midi1::bend(u16::from(d1) | (u16::from(d2) << 7)),
            }),
            _ => None,
        }
    }

    /// Encodes as a MIDI 1.0 channel message, where one exists.
    ///
    /// **Mapping** (the inverse of [`from_midi1`](Self::from_midi1))
    /// - `On` and `Off` become note on and off. Values are rounded to the
    ///   nearest step of 1/127. An `On` whose velocity rounds to 0 is sent
    ///   with velocity 1, so that it is not read as a release.
    /// - An `Expression` of kind `Pressure` whose id is below 2,048 becomes
    ///   polyphonic key pressure on channel `id >> 7`, key `id & 127`.
    /// - A `Controller` numbered 0 to 127 becomes a control change.
    /// - A `PitchBend` becomes a 14-bit pitch bend, rounded to the nearest
    ///   step.
    /// - `AllNotesOff` on one channel becomes controller 123 with value 0.
    ///
    /// **Precision.** Every message parsed by `from_midi1` encodes back to
    /// itself (apart from the two normalisations it documents). An event
    /// whose values lie between MIDI 1.0's steps comes back rounded to the
    /// nearest step.
    ///
    /// **No message (`None`):** `Choke`, other expressions, controllers above
    /// 127, `AllNotesOff` on every channel, and any channel above 15 or key
    /// above 127.
    #[cfg(feature = "midi1")]
    #[must_use]
    pub fn to_midi1(&self) -> Option<[u8; 3]> {
        let ok = |channel: u8, data: u8| channel <= 15 && data <= 127;
        match *self {
            NoteEvent::On {
                channel,
                key,
                velocity,
                ..
            } if ok(channel, key) => Some([0x90 | channel, key, midi1::byte(velocity).max(1)]),
            NoteEvent::Off {
                channel,
                key,
                velocity,
                ..
            } if ok(channel, key) => Some([0x80 | channel, key, midi1::byte(velocity)]),
            NoteEvent::Expression {
                id,
                kind: Expression::Pressure,
                value,
            } if id.0 < 2_048 => {
                let channel = (id.0 >> 7) as u8;
                let key = (id.0 & 0x7F) as u8;
                Some([0xA0 | channel, key, midi1::byte(value)])
            }
            NoteEvent::Controller {
                channel,
                number,
                value,
            } if channel <= 15 && number <= 127 => {
                Some([0xB0 | channel, number as u8, midi1::byte(value)])
            }
            NoteEvent::PitchBend { channel, value } if channel <= 15 => {
                let raw = midi1::raw_bend(value);
                Some([0xE0 | channel, (raw & 0x7F) as u8, (raw >> 7) as u8])
            }
            NoteEvent::AllNotesOff {
                channel: Some(channel),
            } if channel <= 15 => Some([0xB0 | channel, midi1::ALL_NOTES_OFF, 0]),
            _ => None,
        }
    }
}

/// A sounding note, as [`HeldNotes`] records it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Held {
    /// The feed it came from (`leyline::EventIn::feed`).
    pub feed: u16,
    /// Its handle.
    pub id: NoteId,
    /// Its channel.
    pub channel: u8,
    /// Its key.
    pub key: u8,
}

impl Held {
    const EMPTY: Held = Held {
        feed: 0,
        id: NoteId(0),
        channel: 0,
        key: 0,
    };
}

/// The notes sounding in a node, without allocating, so that a reset can
/// release exactly what came through.
///
/// It holds at most `N` notes, in the order they started. An `On` beyond
/// that is refused by [`track`](Self::track), which returns `false`; the
/// node decides whether to ignore the note or steal a voice.
pub struct HeldNotes<const N: usize> {
    notes: [Held; N],
    len: usize,
}

impl<const N: usize> HeldNotes<N> {
    /// An empty set.
    #[must_use]
    pub const fn new() -> Self {
        HeldNotes {
            notes: [Held::EMPTY; N],
            len: 0,
        }
    }

    /// The most notes it holds: `N`.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        N
    }

    /// The number of notes sounding.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether no note is sounding.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Records `event` from `feed`:
    /// - `On` adds a note;
    /// - `Off` and `Choke` remove one;
    /// - `AllNotesOff` removes the matching notes;
    /// - anything else changes nothing.
    ///
    /// `Off`, `Choke` and `AllNotesOff` act only on notes from the same
    /// feed. `Off` and `Choke` remove the oldest note with that id; one with
    /// no match changes nothing.
    ///
    /// Returns `false` if an `On` did not fit. The note was then not
    /// recorded.
    pub fn track(&mut self, feed: u16, event: &NoteEvent) -> bool {
        match *event {
            NoteEvent::On {
                id, channel, key, ..
            } => {
                if self.len >= N {
                    return false;
                }
                self.notes[self.len] = Held {
                    feed,
                    id,
                    channel,
                    key,
                };
                self.len += 1;
            }
            NoteEvent::Off { id, .. } | NoteEvent::Choke { id } => {
                if let Some(i) = self.notes[..self.len]
                    .iter()
                    .position(|h| h.feed == feed && h.id == id)
                {
                    self.notes.copy_within(i + 1..self.len, i);
                    self.len -= 1;
                }
            }
            NoteEvent::AllNotesOff { channel } => {
                self.remove_where(
                    |h| h.feed == feed && channel.is_none_or(|c| c == h.channel),
                    |_| {},
                );
            }
            _ => {}
        }
        true
    }

    /// Removes every note, calling `release` for each, oldest first.
    pub fn release_all(&mut self, mut release: impl FnMut(Held)) {
        for &h in &self.notes[..self.len] {
            release(h);
        }
        self.len = 0;
    }

    /// Removes the notes of one feed, calling `release` for each, oldest
    /// first.
    pub fn release_feed(&mut self, feed: u16, release: impl FnMut(Held)) {
        self.remove_where(|h| h.feed == feed, release);
    }

    /// The notes sounding now, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = Held> + '_ {
        self.notes[..self.len].iter().copied()
    }

    /// Removes the notes `matches` selects, in order, calling `release` for
    /// each, and keeps the others in order.
    fn remove_where(&mut self, matches: impl Fn(&Held) -> bool, mut release: impl FnMut(Held)) {
        let mut kept = 0;
        for i in 0..self.len {
            let h = self.notes[i];
            if matches(&h) {
                release(h);
            } else {
                self.notes[kept] = h;
                kept += 1;
            }
        }
        self.len = kept;
    }
}

impl<const N: usize> Default for HeldNotes<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(id: u32, channel: u8, key: u8) -> NoteEvent {
        NoteEvent::On {
            id: NoteId(id),
            channel,
            key,
            velocity: 0.5,
        }
    }

    fn off(id: u32, channel: u8, key: u8) -> NoteEvent {
        NoteEvent::Off {
            id: NoteId(id),
            channel,
            key,
            velocity: 0.0,
        }
    }

    fn ids<const N: usize>(h: &HeldNotes<N>) -> ([u32; 8], usize) {
        let mut out = [u32::MAX; 8];
        let mut n = 0;
        for (o, x) in out.iter_mut().zip(h.iter()) {
            *o = x.id.0;
            n += 1;
        }
        (out, n)
    }

    #[test]
    fn transposition_clamps_and_keeps_the_id() {
        assert_eq!(on(7, 0, 60).transposed(12), on(7, 0, 72));
        assert_eq!(on(7, 0, 120).transposed(12), on(7, 0, 127));
        assert_eq!(off(7, 0, 3).transposed(-12), off(7, 0, 0));
        let c = NoteEvent::Choke { id: NoteId(7) };
        assert_eq!(c.transposed(5), c);
        let cc = NoteEvent::Controller {
            channel: 1,
            number: 7,
            value: 0.5,
        };
        assert_eq!(cc.transposed(-3), cc);
    }

    #[test]
    fn held_notes_track_on_off_and_choke() {
        let mut h = HeldNotes::<4>::new();
        assert!(h.is_empty());
        assert_eq!(h.capacity(), 4);
        assert!(h.track(0, &on(1, 0, 60)));
        assert!(h.track(0, &on(2, 0, 62)));
        assert!(h.track(1, &on(1, 0, 64)), "another feed may reuse an id");
        assert_eq!(h.len(), 3);
        assert!(h.track(0, &off(1, 0, 60)));
        let (got, n) = ids(&h);
        assert_eq!((n, &got[..n]), (2, &[2, 1][..]), "feed 1's note 1 stays");
        assert_eq!(h.iter().nth(1).map(|x| x.feed), Some(1));
        assert!(h.track(1, &NoteEvent::Choke { id: NoteId(1) }));
        assert!(h.track(0, &off(9, 0, 0)), "an unmatched Off is harmless");
        let (got, n) = ids(&h);
        assert_eq!(&got[..n], &[2]);
        let cc = NoteEvent::Controller {
            channel: 0,
            number: 1,
            value: 1.0,
        };
        assert!(h.track(0, &cc));
        assert_eq!(h.len(), 1, "other events change nothing");
    }

    #[test]
    fn held_notes_refuse_an_on_beyond_capacity() {
        let mut h = HeldNotes::<2>::default();
        assert!(h.track(0, &on(1, 0, 60)));
        assert!(h.track(0, &on(2, 0, 61)));
        assert!(!h.track(0, &on(3, 0, 62)), "full");
        assert_eq!(h.len(), 2);
        assert!(h.iter().all(|x| x.id != NoteId(3)), "not recorded");
        assert!(h.track(0, &off(1, 0, 60)));
        assert!(h.track(0, &on(3, 0, 62)), "room again");
        let (got, n) = ids(&h);
        assert_eq!(&got[..n], &[2, 3]);

        let mut z = HeldNotes::<0>::new();
        assert!(!z.track(0, &on(1, 0, 60)));
        assert!(z.track(0, &off(1, 0, 60)));
    }

    #[test]
    fn all_notes_off_matches_feed_and_channel() {
        let mut h = HeldNotes::<8>::new();
        h.track(0, &on(1, 0, 60));
        h.track(0, &on(2, 1, 60));
        h.track(1, &on(3, 0, 60));
        h.track(0, &on(4, 0, 61));
        h.track(0, &NoteEvent::AllNotesOff { channel: Some(0) });
        let (got, n) = ids(&h);
        assert_eq!(&got[..n], &[2, 3]);
        h.track(0, &NoteEvent::AllNotesOff { channel: None });
        let (got, n) = ids(&h);
        assert_eq!(&got[..n], &[3], "only feed 0's notes go");
    }

    #[test]
    fn release_feed_and_release_all_call_back_in_order() {
        let mut h = HeldNotes::<8>::new();
        h.track(0, &on(1, 0, 60));
        h.track(1, &on(2, 0, 61));
        h.track(0, &on(3, 0, 62));
        h.track(1, &on(4, 0, 63));
        let mut seen = [0_u32; 4];
        let mut n = 0;
        h.release_feed(1, |x| {
            assert_eq!(x.feed, 1);
            seen[n] = x.id.0;
            n += 1;
        });
        assert_eq!(&seen[..n], &[2, 4]);
        let (got, k) = ids(&h);
        assert_eq!(&got[..k], &[1, 3]);
        let mut n = 0;
        h.release_all(|x| {
            seen[n] = x.id.0;
            n += 1;
        });
        assert_eq!(&seen[..n], &[1, 3]);
        assert!(h.is_empty());
        let mut called = false;
        h.release_all(|_| called = true);
        assert!(!called);
    }

    #[cfg(feature = "midi1")]
    mod midi {
        use super::super::*;

        #[test]
        fn parses_every_channel_message_it_maps() {
            assert_eq!(
                NoteEvent::from_midi1([0x95, 60, 127]),
                Some(NoteEvent::On {
                    id: NoteId(5 << 7 | 60),
                    channel: 5,
                    key: 60,
                    velocity: 1.0
                })
            );
            assert_eq!(
                NoteEvent::from_midi1([0x83, 61, 0]),
                Some(NoteEvent::Off {
                    id: NoteId(3 << 7 | 61),
                    channel: 3,
                    key: 61,
                    velocity: 0.0
                })
            );
            assert_eq!(
                NoteEvent::from_midi1([0xA2, 64, 127]),
                Some(NoteEvent::Expression {
                    id: NoteId(2 << 7 | 64),
                    kind: Expression::Pressure,
                    value: 1.0
                })
            );
            assert_eq!(
                NoteEvent::from_midi1([0xB1, 7, 0]),
                Some(NoteEvent::Controller {
                    channel: 1,
                    number: 7,
                    value: 0.0
                })
            );
            assert_eq!(
                NoteEvent::from_midi1([0xBF, 123, 0]),
                Some(NoteEvent::AllNotesOff { channel: Some(15) })
            );
            assert_eq!(
                NoteEvent::from_midi1([0xE0, 0x00, 0x40]),
                Some(NoteEvent::PitchBend {
                    channel: 0,
                    value: 0.0
                })
            );
            assert_eq!(
                NoteEvent::from_midi1([0xE4, 0x00, 0x00]),
                Some(NoteEvent::PitchBend {
                    channel: 4,
                    value: -1.0
                })
            );
            assert_eq!(
                NoteEvent::from_midi1([0xE4, 0x7F, 0x7F]),
                Some(NoteEvent::PitchBend {
                    channel: 4,
                    value: 1.0
                })
            );
        }

        #[test]
        fn a_note_on_with_velocity_zero_is_an_off() {
            assert_eq!(
                NoteEvent::from_midi1([0x90, 60, 0]),
                Some(NoteEvent::Off {
                    id: NoteId(60),
                    channel: 0,
                    key: 60,
                    velocity: 64.0 / 127.0
                })
            );
            // Its id matches the On it releases.
            let Some(NoteEvent::On { id: a, .. }) = NoteEvent::from_midi1([0x92, 40, 100]) else {
                panic!("an On");
            };
            let Some(NoteEvent::Off { id: b, .. }) = NoteEvent::from_midi1([0x92, 40, 0]) else {
                panic!("an Off");
            };
            assert_eq!(a, b);
        }

        #[test]
        fn running_status_and_other_messages_are_refused() {
            // Running status: the message starts with a data byte.
            assert_eq!(NoteEvent::from_midi1([60, 100, 0]), None);
            assert_eq!(NoteEvent::from_midi1([0x00, 0x00, 0x00]), None);
            // Data bytes with the top bit set.
            assert_eq!(NoteEvent::from_midi1([0x90, 0x80, 1]), None);
            assert_eq!(NoteEvent::from_midi1([0x90, 60, 0x80]), None);
            // Program change, channel pressure, system messages.
            assert_eq!(NoteEvent::from_midi1([0xC0, 5, 0]), None);
            assert_eq!(NoteEvent::from_midi1([0xD0, 5, 0]), None);
            assert_eq!(NoteEvent::from_midi1([0xF0, 0, 0]), None);
            assert_eq!(NoteEvent::from_midi1([0xF8, 0, 0]), None);
        }

        #[test]
        fn encodes_what_has_a_message() {
            assert_eq!(
                NoteEvent::On {
                    id: NoteId(99),
                    channel: 2,
                    key: 60,
                    velocity: 1.0
                }
                .to_midi1(),
                Some([0x92, 60, 127])
            );
            assert_eq!(
                NoteEvent::On {
                    id: NoteId(99),
                    channel: 2,
                    key: 60,
                    velocity: 0.0
                }
                .to_midi1(),
                Some([0x92, 60, 1]),
                "an On is never sent with velocity 0"
            );
            assert_eq!(
                NoteEvent::Off {
                    id: NoteId(99),
                    channel: 2,
                    key: 60,
                    velocity: 0.5
                }
                .to_midi1(),
                Some([0x82, 60, 64])
            );
            assert_eq!(
                NoteEvent::Expression {
                    id: NoteId(3 << 7 | 70),
                    kind: Expression::Pressure,
                    value: 1.0
                }
                .to_midi1(),
                Some([0xA3, 70, 127])
            );
            assert_eq!(
                NoteEvent::Controller {
                    channel: 9,
                    number: 74,
                    value: 2.0
                }
                .to_midi1(),
                Some([0xB9, 74, 127]),
                "values are clamped"
            );
            assert_eq!(
                NoteEvent::PitchBend {
                    channel: 1,
                    value: 0.0
                }
                .to_midi1(),
                Some([0xE1, 0x00, 0x40])
            );
            assert_eq!(
                NoteEvent::PitchBend {
                    channel: 1,
                    value: f32::NAN
                }
                .to_midi1(),
                Some([0xE1, 0x00, 0x40]),
                "NaN bends to the centre"
            );
            assert_eq!(
                NoteEvent::AllNotesOff { channel: Some(4) }.to_midi1(),
                Some([0xB4, 123, 0])
            );
        }

        #[test]
        fn what_has_no_message_encodes_to_none() {
            assert_eq!(NoteEvent::Choke { id: NoteId(1) }.to_midi1(), None);
            assert_eq!(NoteEvent::AllNotesOff { channel: None }.to_midi1(), None);
            let ex = |kind, id| NoteEvent::Expression {
                id: NoteId(id),
                kind,
                value: 0.5,
            };
            assert_eq!(ex(Expression::Tuning, 1).to_midi1(), None);
            assert_eq!(ex(Expression::Timbre, 1).to_midi1(), None);
            assert_eq!(ex(Expression::Volume, 1).to_midi1(), None);
            assert_eq!(ex(Expression::Pan, 1).to_midi1(), None);
            assert_eq!(ex(Expression::Pressure, 2_048).to_midi1(), None);
            let cc = NoteEvent::Controller {
                channel: 0,
                number: 128,
                value: 0.5,
            };
            assert_eq!(cc.to_midi1(), None);
            assert_eq!(on_at(16, 60).to_midi1(), None, "channel out of range");
            assert_eq!(on_at(0, 128).to_midi1(), None, "key out of range");
            let pb = NoteEvent::PitchBend {
                channel: 16,
                value: 0.0,
            };
            assert_eq!(pb.to_midi1(), None);
            let all = NoteEvent::AllNotesOff { channel: Some(16) };
            assert_eq!(all.to_midi1(), None);
        }

        fn on_at(channel: u8, key: u8) -> NoteEvent {
            NoteEvent::On {
                id: NoteId(0),
                channel,
                key,
                velocity: 0.5,
            }
        }

        #[test]
        fn bytes_round_trip_through_events() {
            for channel in 0..16_u8 {
                for d1 in 0..128_u8 {
                    for d2 in [0_u8, 1, 63, 64, 100, 127] {
                        let off = [0x80 | channel, d1, d2];
                        assert_eq!(
                            NoteEvent::from_midi1(off).and_then(|e| e.to_midi1()),
                            Some(off)
                        );
                        let pressure = [0xA0 | channel, d1, d2];
                        assert_eq!(
                            NoteEvent::from_midi1(pressure).and_then(|e| e.to_midi1()),
                            Some(pressure)
                        );
                        let cc = [0xB0 | channel, d1, d2];
                        let want = if d1 == 123 {
                            [0xB0 | channel, 123, 0]
                        } else {
                            cc
                        };
                        assert_eq!(
                            NoteEvent::from_midi1(cc).and_then(|e| e.to_midi1()),
                            Some(want)
                        );
                        let on = [0x90 | channel, d1, d2];
                        let want = if d2 == 0 {
                            [0x80 | channel, d1, 64]
                        } else {
                            on
                        };
                        assert_eq!(
                            NoteEvent::from_midi1(on).and_then(|e| e.to_midi1()),
                            Some(want)
                        );
                    }
                }
            }
            for raw in 0..16_384_u16 {
                let msg = [0xE7, (raw & 0x7F) as u8, (raw >> 7) as u8];
                assert_eq!(
                    NoteEvent::from_midi1(msg).and_then(|e| e.to_midi1()),
                    Some(msg),
                    "bend {raw}"
                );
            }
        }

        #[test]
        fn events_on_the_midi_grid_round_trip_through_bytes() {
            for v in 0..=127_u8 {
                let velocity = f32::from(v) / 127.0;
                let e = NoteEvent::Off {
                    id: NoteId(3 << 7 | 64),
                    channel: 3,
                    key: 64,
                    velocity,
                };
                assert_eq!(e.to_midi1().and_then(NoteEvent::from_midi1), Some(e));
                if v > 0 {
                    let e = NoteEvent::On {
                        id: NoteId(3 << 7 | 64),
                        channel: 3,
                        key: 64,
                        velocity,
                    };
                    assert_eq!(e.to_midi1().and_then(NoteEvent::from_midi1), Some(e));
                }
            }
            // Bend steps are 1/8,192 below the centre and 1/8,191 above it.
            for value in [-1.0_f32, -0.5, -1.0 / 8_192.0, 0.0, 4_096.0 / 8_191.0, 1.0] {
                let e = NoteEvent::PitchBend { channel: 2, value };
                assert_eq!(e.to_midi1().and_then(NoteEvent::from_midi1), Some(e));
            }
            let e = NoteEvent::AllNotesOff { channel: Some(9) };
            assert_eq!(e.to_midi1().and_then(NoteEvent::from_midi1), Some(e));
        }

        #[test]
        fn events_off_the_grid_come_back_at_the_nearest_step() {
            for value in [0.5_f32, -0.3, 0.1234, 0.999, -0.999] {
                let e = NoteEvent::PitchBend { channel: 2, value };
                let bytes = e.to_midi1();
                let back = bytes.and_then(NoteEvent::from_midi1);
                let Some(NoteEvent::PitchBend {
                    channel: 2,
                    value: got,
                }) = back
                else {
                    panic!("a pitch bend on channel 2");
                };
                assert!(
                    (got - value).abs() <= 0.5 / 8_191.0 + 1e-6,
                    "{value} came back as {got}"
                );
                assert_eq!(
                    back.and_then(|b| b.to_midi1()),
                    bytes,
                    "re-encoding is stable"
                );
            }
            for value in [0.5_f32, 0.003, 0.996] {
                let e = NoteEvent::Controller {
                    channel: 0,
                    number: 7,
                    value,
                };
                let bytes = e.to_midi1();
                let Some(NoteEvent::Controller { value: got, .. }) =
                    bytes.and_then(NoteEvent::from_midi1)
                else {
                    panic!("a controller");
                };
                assert!((got - value).abs() <= 0.5 / 127.0 + 1e-6);
            }
        }
    }
}
