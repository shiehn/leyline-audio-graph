//! What a node reads on its event inputs and pushes to its event outputs.
//!
//! **Inputs.** Each event input is one slice, sorted by the merge order of
//! [`EventIn`]. The runner builds the slices in the plan's event arena before
//! the node runs. The node reads them through a view that exposes only items
//! the runner initialised in this run.
//!
//! **Outputs.** Each event output writes into a region of uninitialised
//! items. A push initialises the next item, and only the pushed prefix is
//! ever read.
//!
//! **Why the views use raw pointers.** One op reads some regions of the
//! arena and writes others, and they interleave. Both views therefore derive
//! from one raw pointer to the arena. They hand out slices only over regions
//! that `Plan::validate` proved pairwise disjoint.

use core::marker::PhantomData;
use core::mem::MaybeUninit;

/// Mutant: a push below the previous frame is accepted.
const MUTANT_PUSH_ORDER_UNCHECKED: bool = cfg!(leyline_mutant = "push_order_unchecked");
/// Mutant: refused pushes are not counted.
const MUTANT_PUSH_REFUSAL_UNCOUNTED: bool = cfg!(leyline_mutant = "push_refusal_uncounted");
/// Mutant: a push is accepted even when a ring the port feeds is full.
const MUTANT_DELAY_FULL_UNCHECKED: bool = cfg!(leyline_mutant = "delay_full_unchecked");

/// Why an event input is told to reset.
///
/// The node decides what a reset means. Typically it releases every note that
/// came through the input, or, for `FeedChanged`, only those of the feeds
/// that changed.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ResetCause {
    /// What feeds this input changed, at the adoption frame of an edit:
    /// - a connection was removed;
    /// - the feeds were reordered;
    /// - a source node was removed or replaced;
    /// - control's feed was removed.
    ///
    /// Delayed events still on their way through a removed connection were
    /// discarded and counted.
    FeedChanged,
    /// This instance left the graph, or was replaced by an incompatible node,
    /// at the adoption frame. It runs on only to fade out.
    Leaving,
    /// Control asked every event input to reset
    /// ([`Control::reset_all`](crate::Control::reset_all) or
    /// [`Control::seek`](crate::Control::seek)), at a frame converted with
    /// this node's lead.
    Seek,
    /// The instance resumes after a suspension of its group, at frame 0 of
    /// its first run. Events that reached it while suspended were dropped and
    /// counted (`DeliveryStats::events_dropped_suspended`). It subsumes the
    /// seek and edit resets that fell during the suspension. See
    /// [`Description::group`](crate::Description::group) for how far ahead
    /// to wake a group that receives timed events.
    Suspended,
}

/// The body of one item on an event input.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum Incoming<E> {
    /// An event.
    Event(E),
    /// A reset notification.
    Reset(ResetCause),
}

/// One item on an event input or output.
///
/// **Order.** An input's slice is sorted by:
/// 1. `frame`;
/// 2. resets before events at the same frame;
/// 3. `feed`;
/// 4. the order the source pushed or control sent.
///
/// **Late and deferred.** An item can be both:
/// - `late`: it was behind its time when it first could be delivered;
/// - `deferred`: this input had no room for it in an earlier run.
///
/// Either way it sits at frame 0 of the run. Each is counted separately in
/// [`DeliveryStats`](crate::DeliveryStats).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct EventIn<E> {
    /// The frame within the run.
    pub frame: u32,
    /// Its frame had already passed when it could first be delivered: a late
    /// send, an adoption, or a lead that grew.
    pub late: bool,
    /// It was due in an earlier run, but the input's room
    /// ([`Config::max_events_per_input`](crate::Config::max_events_per_input))
    /// was full.
    pub deferred: bool,
    /// The feed it came from: its position among the connections into this
    /// port, in description order. A control feed counts at the position of
    /// [`connect_sends`](crate::Description::connect_sends). For `Seek`,
    /// `Leaving` and `Suspended` it is 0. Pushed items carry 0.
    pub feed: u16,
    /// The event or the reset.
    pub kind: Incoming<E>,
}

impl<E> EventIn<E> {
    /// The key that orders one input's items, given `seq`, the item's
    /// position within its feed: frame, then resets before events, then
    /// feed, then `seq`.
    #[allow(dead_code, reason = "the merge orders by the same key")]
    pub(crate) fn order_key(&self, seq: u32) -> (u32, bool, u16, u32) {
        let event = matches!(self.kind, Incoming::Event(_));
        (self.frame, event, self.feed, seq)
    }
}

/// Why [`EventOutput::push`] refused an event. Every refusal is also counted
/// in [`PushStats`](crate::PushStats).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PushError {
    /// The frame is not below [`Process::frames`](crate::Process::frames).
    OutOfRun,
    /// The frame is below that of the previous push on this port.
    OutOfOrder,
    /// The port's buffer
    /// ([`Config::max_events_per_output`](crate::Config::max_events_per_output))
    /// is full for this run.
    Full,
    /// A connection from this port that delivers through a delay ring has no
    /// room left in it
    /// ([`Config::delayed_events_per_connection`](crate::Config::delayed_events_per_connection)).
    DelayFull,
}

/// Refused pushes, counted on the audio thread and added to the statistics
/// after each block.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PushTally {
    pub(crate) full: u64,
    pub(crate) delay_full: u64,
    pub(crate) out_of_order: u64,
    pub(crate) out_of_run: u64,
}

/// Counts one refusal.
#[inline]
fn count(counter: &mut u64) {
    if !MUTANT_PUSH_REFUSAL_UNCOUNTED {
        *counter += 1;
    }
}

/// One event output's place in the arena, and what was pushed this run.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutCursor {
    /// The first item of the port's region.
    pub(crate) start: u32,
    /// The region's length in items.
    pub(crate) cap: u32,
    /// The free entries of the fullest delay ring the port feeds, or
    /// `u32::MAX` if it feeds none.
    pub(crate) ring_room: u32,
    /// Items pushed this run.
    pub(crate) pushed: u32,
    /// The frame of the last push.
    pub(crate) last: u32,
}

impl OutCursor {
    /// A port with no room.
    pub(crate) const EMPTY: OutCursor = OutCursor {
        start: 0,
        cap: 0,
        ring_room: u32::MAX,
        pushed: 0,
        last: 0,
    };
}

/// Where one event input's items lie in a plan's event arena, for one run.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct InSpan {
    /// The first item.
    pub(crate) start: u32,
    /// The number of items.
    pub(crate) len: u32,
    /// Whether anything feeds the input.
    pub(crate) fed: bool,
}

/// Where a node's event inputs come from.
enum Source<'a, E> {
    /// Slices built elsewhere.
    Slices {
        ports: &'a [&'a [EventIn<E>]],
        fed: &'a [bool],
    },
    /// Spans of a plan's event arena.
    Arena {
        base: *const MaybeUninit<EventIn<E>>,
        spans: &'a [InSpan],
    },
}

impl<E> Clone for Source<'_, E> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<E> Copy for Source<'_, E> {}

/// A node's event inputs.
pub struct EventInputs<'a, E> {
    len: usize,
    src: Source<'a, E>,
}

impl<E> Clone for EventInputs<'_, E> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<E> Copy for EventInputs<'_, E> {}

impl<'a, E> EventInputs<'a, E> {
    /// `len` event inputs, with the items and feeds of the first ones.
    pub(crate) fn new(len: usize, ports: &'a [&'a [EventIn<E>]], fed: &'a [bool]) -> Self {
        EventInputs {
            len,
            src: Source::Slices { ports, fed },
        }
    }

    /// `len` event inputs, the first ones at `spans` of the arena at `base`.
    ///
    /// # Safety
    ///
    /// For the whole lifetime `'a`, the items each span names must be
    /// initialised, lie in one allocation that lives at least as long, and
    /// not be written by anyone.
    pub(crate) unsafe fn from_raw(
        len: usize,
        base: *const MaybeUninit<EventIn<E>>,
        spans: &'a [InSpan],
    ) -> Self {
        EventInputs {
            len,
            src: Source::Arena { base, spans },
        }
    }
}

impl<'a, E: Copy> EventInputs<'a, E> {
    /// The number of event inputs.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the node has no event inputs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Everything on event input `port` in this run, sorted. It is empty for
    /// an unfed port.
    ///
    /// # Panics
    ///
    /// If `port` is not below [`len`](Self::len).
    #[must_use]
    pub fn port(&self, port: usize) -> &'a [EventIn<E>] {
        assert!(port < self.len, "event input {port} is out of range");
        match self.src {
            Source::Slices { ports, .. } => ports.get(port).copied().unwrap_or(&[]),
            Source::Arena { base, spans } => match spans.get(port) {
                Some(s) if s.len > 0 => {
                    // SAFETY: by the contract of `from_raw`, the span's items
                    // are initialised, lie in one allocation that lives for
                    // `'a`, and are not written while `'a` lasts.
                    // `MaybeUninit<T>` has the layout of `T`.
                    unsafe {
                        core::slice::from_raw_parts(
                            base.add(s.start as usize).cast::<EventIn<E>>(),
                            s.len as usize,
                        )
                    }
                }
                _ => &[],
            },
        }
    }

    /// Whether nothing feeds event input `port`.
    ///
    /// # Panics
    ///
    /// If `port` is not below [`len`](Self::len).
    #[must_use]
    pub fn is_unfed(&self, port: usize) -> bool {
        assert!(port < self.len, "event input {port} is out of range");
        match self.src {
            Source::Slices { fed, .. } => !fed.get(port).copied().unwrap_or(false),
            Source::Arena { spans, .. } => !spans.get(port).is_some_and(|s| s.fed),
        }
    }
}

/// A node's event outputs.
pub struct EventOutputs<'a, E> {
    len: usize,
    /// The start of the arena holding every port's region.
    base: *mut MaybeUninit<EventIn<E>>,
    /// The arena's length in items.
    arena_len: usize,
    /// The cursor of each port. A port past the end has no room.
    ports: &'a mut [OutCursor],
    /// Frames in the run.
    frames: u32,
    tally: &'a mut PushTally,
    /// The cursor lent out for a port past the end.
    spare: OutCursor,
    _arena: PhantomData<&'a mut [MaybeUninit<EventIn<E>>]>,
}

impl<'a, E> EventOutputs<'a, E> {
    /// `len` event outputs over `arena`, with the cursors of the first ones.
    pub(crate) fn new(
        len: usize,
        arena: &'a mut [MaybeUninit<EventIn<E>>],
        ports: &'a mut [OutCursor],
        frames: u32,
        tally: &'a mut PushTally,
    ) -> Self {
        EventOutputs {
            len,
            base: arena.as_mut_ptr(),
            arena_len: arena.len(),
            ports,
            frames,
            tally,
            spare: OutCursor::EMPTY,
            _arena: PhantomData,
        }
    }

    /// `len` event outputs over the arena at `base`, `arena_len` items long.
    ///
    /// # Safety
    ///
    /// For the whole lifetime `'a`, `base` must be valid for reads and writes
    /// of `arena_len` items, distinct cursors must name disjoint regions, and
    /// nobody else may access the items of those regions.
    pub(crate) unsafe fn from_raw(
        len: usize,
        base: *mut MaybeUninit<EventIn<E>>,
        arena_len: usize,
        ports: &'a mut [OutCursor],
        frames: u32,
        tally: &'a mut PushTally,
    ) -> Self {
        EventOutputs {
            len,
            base,
            arena_len,
            ports,
            frames,
            tally,
            spare: OutCursor::EMPTY,
            _arena: PhantomData,
        }
    }

    /// The same outputs, borrowed for a shorter time.
    pub(crate) fn reborrow(&mut self) -> EventOutputs<'_, E> {
        EventOutputs {
            len: self.len,
            base: self.base,
            arena_len: self.arena_len,
            ports: &mut *self.ports,
            frames: self.frames,
            tally: &mut *self.tally,
            spare: OutCursor::EMPTY,
            _arena: PhantomData,
        }
    }
}

impl<E: Copy> EventOutputs<'_, E> {
    /// The number of event outputs.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the node has no event outputs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Event output `port`.
    ///
    /// # Panics
    ///
    /// If `port` is not below [`len`](Self::len).
    pub fn port(&mut self, port: usize) -> EventOutput<'_, E> {
        assert!(port < self.len, "event output {port} is out of range");
        let EventOutputs {
            base,
            arena_len,
            ports,
            frames,
            tally,
            spare,
            ..
        } = self;
        let cur = match ports.get_mut(port) {
            Some(cur) => cur,
            None => {
                *spare = OutCursor::EMPTY;
                spare
            }
        };
        let start = (cur.start as usize).min(*arena_len);
        let end = start.saturating_add(cur.cap as usize).min(*arena_len);
        let ptr = *base;
        // SAFETY: `start..end` lies inside the arena, which `base` is valid
        // for (the constructors' contracts). Distinct ports name disjoint
        // regions that nobody else touches, and the returned output borrows
        // `self` mutably, so this is the only slice of the region alive.
        let items = unsafe { core::slice::from_raw_parts_mut(ptr.add(start), end - start) };
        EventOutput {
            items,
            cur,
            frames: *frames,
            tally,
        }
    }
}

/// One event output.
///
/// Downstream nodes see what is pushed here in the same run, delayed by the
/// compensation of their connection.
pub struct EventOutput<'a, E> {
    items: &'a mut [MaybeUninit<EventIn<E>>],
    cur: &'a mut OutCursor,
    frames: u32,
    tally: &'a mut PushTally,
}

impl<E: Copy> EventOutput<'_, E> {
    /// Pushes `event` at `frame` of this run. Frames must not decrease within
    /// a run.
    ///
    /// # Errors
    ///
    /// See [`PushError`]. Nothing is pushed, and the refusal is counted.
    pub fn push(&mut self, frame: u32, event: E) -> Result<(), PushError> {
        if frame >= self.frames {
            count(&mut self.tally.out_of_run);
            return Err(PushError::OutOfRun);
        }
        if !MUTANT_PUSH_ORDER_UNCHECKED && self.cur.pushed > 0 && frame < self.cur.last {
            count(&mut self.tally.out_of_order);
            return Err(PushError::OutOfOrder);
        }
        let at = self.cur.pushed as usize;
        if at >= self.items.len() {
            count(&mut self.tally.full);
            return Err(PushError::Full);
        }
        if !MUTANT_DELAY_FULL_UNCHECKED && self.cur.pushed >= self.cur.ring_room {
            count(&mut self.tally.delay_full);
            return Err(PushError::DelayFull);
        }
        self.items[at] = MaybeUninit::new(EventIn {
            frame,
            late: false,
            deferred: false,
            feed: 0,
            kind: Incoming::Event(event),
        });
        self.cur.pushed += 1;
        self.cur.last = frame;
        Ok(())
    }

    /// How many more events this run accepts: the smaller of the buffer's
    /// room and the room in the delay rings this port feeds.
    #[must_use]
    pub fn room(&self) -> usize {
        let cap = self.items.len().min(self.cur.ring_room as usize);
        cap.saturating_sub(self.cur.pushed as usize)
    }

    /// Events pushed in this run so far.
    #[must_use]
    pub fn pushed(&self) -> usize {
        self.cur.pushed as usize
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    fn item(frame: u32, feed: u16, kind: Incoming<u8>) -> EventIn<u8> {
        EventIn {
            frame,
            late: false,
            deferred: false,
            feed,
            kind,
        }
    }

    #[test]
    fn the_order_key_sorts_by_frame_reset_feed_then_sequence() {
        let mut items = [
            (item(4, 0, Incoming::Event(1)), 0),
            (item(2, 1, Incoming::Event(2)), 0),
            (item(2, 0, Incoming::Event(3)), 1),
            (item(2, 0, Incoming::Event(4)), 0),
            (item(2, 2, Incoming::Reset(ResetCause::Seek)), 0),
        ];
        items.sort_by_key(|(e, seq)| e.order_key(*seq));
        let order: Vec<Incoming<u8>> = items.iter().map(|(e, _)| e.kind).collect();
        assert_eq!(
            order,
            [
                Incoming::Reset(ResetCause::Seek),
                Incoming::Event(4),
                Incoming::Event(3),
                Incoming::Event(2),
                Incoming::Event(1),
            ]
        );
    }

    #[test]
    fn a_suspended_reset_sorts_before_events_at_frame_zero() {
        let mut items = [
            (item(0, 1, Incoming::Event(9)), 0),
            (item(0, 0, Incoming::Reset(ResetCause::Suspended)), 0),
        ];
        items.sort_by_key(|(e, seq)| e.order_key(*seq));
        assert_eq!(items[0].0.kind, Incoming::Reset(ResetCause::Suspended));
    }

    #[test]
    fn inputs_read_their_slices() {
        let items = [
            item(1, 0, Incoming::Event(7)),
            item(3, 0, Incoming::Event(8)),
        ];
        let ports: [&[EventIn<u8>]; 2] = [&items, &[]];
        let fed = [true, false];
        let inputs = EventInputs::new(3, &ports, &fed);
        assert_eq!(inputs.len(), 3);
        assert!(!inputs.is_empty());
        assert_eq!(inputs.port(0), &items);
        assert!(inputs.port(1).is_empty());
        assert!(inputs.port(2).is_empty(), "a port past the table is empty");
        assert!(!inputs.is_unfed(0));
        assert!(inputs.is_unfed(1));
        assert!(inputs.is_unfed(2));
        let none: EventInputs<'_, u8> = EventInputs::new(0, &[], &[]);
        assert!(none.is_empty());
    }

    #[test]
    fn inputs_read_spans_of_an_arena() {
        let mut arena = [MaybeUninit::<EventIn<u8>>::uninit(); 4];
        arena[1] = MaybeUninit::new(item(2, 0, Incoming::Event(5)));
        arena[2] = MaybeUninit::new(item(3, 1, Incoming::Event(6)));
        let spans = [
            InSpan {
                start: 1,
                len: 2,
                fed: true,
            },
            InSpan::default(),
        ];
        // SAFETY: the spans name initialised items, and the arena is not
        // written while `inputs` lives.
        let inputs = unsafe { EventInputs::from_raw(3, arena.as_ptr(), &spans) };
        assert_eq!(inputs.port(0).len(), 2);
        assert_eq!(inputs.port(0)[1].kind, Incoming::Event(6));
        assert!(inputs.port(1).is_empty());
        assert!(inputs.port(2).is_empty());
        assert!(!inputs.is_unfed(0));
        assert!(inputs.is_unfed(1));
        assert!(inputs.is_unfed(2));
    }

    #[test]
    #[should_panic(expected = "event input 2 is out of range")]
    fn an_input_out_of_range_panics() {
        let inputs: EventInputs<'_, u8> = EventInputs::new(2, &[], &[]);
        let _ = inputs.port(2);
    }

    #[test]
    fn pushes_are_checked_and_refusals_counted() {
        let mut arena = [MaybeUninit::<EventIn<u8>>::uninit(); 4];
        let mut ports = [
            OutCursor {
                start: 0,
                cap: 2,
                ring_room: u32::MAX,
                pushed: 0,
                last: 0,
            },
            OutCursor {
                start: 2,
                cap: 2,
                ring_room: 1,
                pushed: 0,
                last: 0,
            },
        ];
        let mut tally = PushTally::default();
        {
            let mut outs = EventOutputs::new(3, &mut arena, &mut ports, 8, &mut tally);
            assert_eq!(outs.len(), 3);
            {
                let mut o = outs.port(0);
                assert_eq!(o.room(), 2);
                assert_eq!(o.push(3, 1), Ok(()));
                assert_eq!(o.push(2, 2), Err(PushError::OutOfOrder));
                assert_eq!(o.push(8, 2), Err(PushError::OutOfRun));
                assert_eq!(o.push(3, 2), Ok(()), "equal frames are in order");
                assert_eq!(o.push(5, 3), Err(PushError::Full));
                assert_eq!((o.pushed(), o.room()), (2, 0));
            }
            {
                let mut o = outs.port(1);
                assert_eq!(o.room(), 1, "the ring has less room than the buffer");
                assert_eq!(o.push(0, 1), Ok(()));
                assert_eq!(o.push(1, 2), Err(PushError::DelayFull));
            }
            {
                let mut o = outs.port(2);
                assert_eq!(o.room(), 0);
                assert_eq!(o.push(0, 1), Err(PushError::Full));
            }
            let mut again = outs.reborrow();
            assert_eq!(again.port(0).pushed(), 2, "a cursor keeps its pushes");
        }
        assert_eq!(
            tally,
            PushTally {
                full: 2,
                delay_full: 1,
                out_of_order: 1,
                out_of_run: 1
            }
        );
        assert_eq!((ports[0].pushed, ports[0].last), (2, 3));
        assert_eq!(ports[1].pushed, 1);
    }

    #[test]
    #[should_panic(expected = "event output 1 is out of range")]
    fn an_output_out_of_range_panics() {
        let mut tally = PushTally::default();
        let mut arena: [MaybeUninit<EventIn<u8>>; 0] = [];
        let mut outs = EventOutputs::new(1, &mut arena, &mut [], 4, &mut tally);
        let _ = outs.port(1);
    }
}
