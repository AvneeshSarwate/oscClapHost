//! The audio thread: tracks (an instrument, then effects, then a gain) into a master chain.
//!
//! Tracks render in parallel (pool.rs), a thread for each while there are enough.
//! What is heard does not depend on it: they are mixed in their order.
//!
//! It allocates and frees nothing. Everything arrives through a queue, made
//! ready by the main thread, and what is no longer used goes back through
//! another. A change of wiring happens under a short fade of what it touches.
use crate::node::{transport_event, AllOff, NodeRt};
use crate::pool::Pool;
use clack_host::events::event_types::*;
use clack_host::events::io::EventBuffer;
use clack_host::events::Pckn;
use clack_host::utils::{ClapId, Cookie};
use rtrb::{Consumer, Producer};
use std::mem;

/// The browser's render quantum: events take effect on this grid.
pub const BLOCK: usize = 128;
pub const SLOTS: usize = 1024;
pub const STRIPS: usize = 256;
pub const MASTER: usize = 0;
const FADE_FRAMES: f32 = 256.0;
const GAIN_SECONDS: f32 = 0.01;
const BYPASS_SECONDS: f32 = 0.01;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EvKind {
    NoteOn,
    NoteOff,
    Choke,
    Expression,
    Param,
    ParamMod,
    Midi,
    AllOff,
}

/// An event for a plugin. `id` is a parameter's, an expression's, or packed MIDI bytes; -1 matches any note.
#[derive(Debug, Clone, Copy)]
pub struct Ev {
    pub kind: EvKind,
    pub note_id: i32,
    pub key: i16,
    pub channel: i16,
    pub port: i16,
    pub id: u32,
    pub value: f64,
}
impl Ev {
    pub fn param(id: u32, value: f64) -> Self {
        Self { kind: EvKind::Param, note_id: -1, key: -1, channel: -1, port: -1, id, value }
    }
    pub fn all_off() -> Self {
        Self { kind: EvKind::AllOff, note_id: -1, key: -1, channel: -1, port: -1, id: 0, value: 0.0 }
    }

    pub fn push_to(&self, buffer: &mut EventBuffer, all_off: AllOff) {
        let note = Pckn::from_raw(self.port, self.channel, self.key, self.note_id);
        match self.kind {
            EvKind::NoteOn => buffer.push(&NoteOnEvent::new(0, note, self.value)),
            EvKind::NoteOff => buffer.push(&NoteOffEvent::new(0, note, self.value)),
            EvKind::Choke => buffer.push(&NoteChokeEvent::new(0, note)),
            EvKind::Expression => {
                let kind = match self.id {
                    0 => NoteExpressionType::Volume,
                    1 => NoteExpressionType::Pan,
                    2 => NoteExpressionType::Tuning,
                    3 => NoteExpressionType::Vibrato,
                    4 => NoteExpressionType::Expression,
                    5 => NoteExpressionType::Brightness,
                    6 => NoteExpressionType::Pressure,
                    _ => return,
                };
                buffer.push(&NoteExpressionEvent::new(0, note, kind, self.value));
            }
            EvKind::Param => {
                if let Some(id) = ClapId::from_raw(self.id) {
                    buffer.push(&ParamValueEvent::new(0, id, note, self.value, Cookie::empty()));
                }
            }
            EvKind::ParamMod => {
                if let Some(id) = ClapId::from_raw(self.id) {
                    buffer.push(&ParamModEvent::new(0, id, note, self.value, Cookie::empty()));
                }
            }
            EvKind::Midi => buffer.push(&MidiEvent::new(0, 0, [self.id as u8, (self.id >> 8) as u8, (self.id >> 16) as u8])),
            EvKind::AllOff => match all_off {
                AllOff::Choke => buffer.push(&NoteChokeEvent::new(0, Pckn::match_all())),
                AllOff::NoteOff => buffer.push(&NoteOffEvent::new(0, Pckn::match_all(), 0.0)),
                AllOff::Midi => (0..16).for_each(|channel| buffer.push(&MidiEvent::new(0, 0, [0xb0 | channel, 123, 0]))),
            },
        }
    }
}

pub struct FxRt {
    pub slot: usize,
    /// Index of the track whose dry sound drives the sidechain.
    pub sidechain: Option<usize>,
}
pub struct TrackRt {
    pub slot: usize,
    pub strip: usize,
    pub fx: Vec<FxRt>,
    /// The instrument's sound.
    pub dry: [Vec<f32>; 2],
    /// After the effects and the gain.
    pub wet: [Vec<f32>; 2],
}
/// What is connected to what; made whole by the main thread.
pub struct Topology {
    pub tracks: Vec<TrackRt>,
    pub master: Vec<FxRt>,
    /// Strips to fade out before it is taken on: those whose wiring it changes.
    pub fades: Vec<usize>,
    /// Plugins no longer in it.
    pub remove: Vec<usize>,
}
pub fn silence() -> [Vec<f32>; 2] {
    [vec![0.0; BLOCK], vec![0.0; BLOCK]]
}

pub enum Cmd {
    Node { slot: usize, node: Box<NodeRt>, wet: bool },
    Topology(Box<Topology>),
    Event { slot: usize, ev: Ev },
    Gain { strip: usize, gain: f32 },
    Bypass { slot: usize, on: bool },
    Tempo(f64),
}
pub enum Trash {
    Node(usize, Box<NodeRt>),
    Topology(#[allow(dead_code)] Box<Topology>),
}

struct Slot {
    node: Option<Box<NodeRt>>,
    wet: f32,
    wet_target: f32,
}
struct Strip {
    gain: f32,
    gain_target: f32,
    fade: f32,
    fade_target: f32,
}

pub struct Renderer {
    queue: Consumer<Cmd>,
    trash: Producer<Trash>,
    slots: Vec<Slot>,
    strips: Vec<Strip>,
    topology: Box<Topology>,
    pending: Option<Box<Topology>>,
    transport: TransportEvent,
    steady: u64,
    gain_step: f32,
    bypass_step: f32,
    pool: Pool,
    mix: [Vec<f32>; 2],
}

impl Renderer {
    pub fn new(queue: Consumer<Cmd>, trash: Producer<Trash>, sample_rate: f64, pool: Pool) -> Self {
        Self {
            queue,
            trash,
            slots: (0..SLOTS).map(|_| Slot { node: None, wet: 1.0, wet_target: 1.0 }).collect(),
            strips: (0..STRIPS).map(|_| Strip { gain: 1.0, gain_target: 1.0, fade: 1.0, fade_target: 1.0 }).collect(),
            topology: Box::new(Topology { tracks: Vec::new(), master: Vec::new(), fades: Vec::new(), remove: Vec::new() }),
            pending: None,
            transport: transport_event(120.0),
            steady: 0,
            gain_step: 1.0 - (-1.0 / (GAIN_SECONDS * sample_rate as f32)).exp(),
            bypass_step: 1.0 / (BYPASS_SECONDS * sample_rate as f32),
            pool,
            mix: silence(),
        }
    }

    /// Fills `left` and `right`, of any one length.
    pub fn render(&mut self, left: &mut [f32], right: &mut [f32]) {
        for (left, right) in left.chunks_mut(BLOCK).zip(right.chunks_mut(BLOCK)) {
            let n = left.len();
            self.block(n);
            left.copy_from_slice(&self.mix[0][..n]);
            right.copy_from_slice(&self.mix[1][..n]);
        }
    }

    fn take_commands(&mut self) {
        // One change of wiring at a time: the next waits, and what came after it.
        while let Ok(cmd) = self.queue.peek() {
            if self.pending.is_some() && matches!(cmd, Cmd::Topology(_) | Cmd::Node { .. }) {
                return;
            }
            let Ok(cmd) = self.queue.pop() else { return };
            match cmd {
                Cmd::Node { slot, node, wet } => {
                    let level = if wet { 1.0 } else { 0.0 };
                    let old = mem::replace(&mut self.slots[slot], Slot { node: Some(node), wet: level, wet_target: level });
                    debug_assert!(old.node.is_none());
                }
                Cmd::Topology(next) => {
                    for &strip in &next.fades {
                        self.strips[strip].fade_target = 0.0;
                    }
                    self.pending = Some(next);
                }
                Cmd::Event { slot, ev } => {
                    if let Some(node) = &mut self.slots[slot].node {
                        node.push(&ev);
                    }
                }
                Cmd::Gain { strip, gain } => self.strips[strip].gain_target = gain,
                Cmd::Bypass { slot, on } => self.slots[slot].wet_target = if on { 0.0 } else { 1.0 },
                Cmd::Tempo(bpm) => self.transport.tempo = bpm,
            }
        }
    }

    fn rewire_when_quiet(&mut self) {
        let Some(next) = &self.pending else { return };
        if next.fades.iter().any(|&s| self.strips[s].fade > 0.0) {
            return;
        }
        // All of what it lets go must fit, or it is lost to this thread's deallocator.
        if self.trash.slots() < next.remove.len() + 1 {
            return;
        }
        let next = self.pending.take().unwrap();
        for &strip in &next.fades {
            self.strips[strip].fade_target = 1.0;
        }
        for &slot in &next.remove {
            if let Some(node) = self.slots[slot].node.take() {
                let _ = self.trash.push(Trash::Node(slot, node));
            }
        }
        let old = mem::replace(&mut self.topology, next);
        let _ = self.trash.push(Trash::Topology(old));
    }

    fn block(&mut self, n: usize) {
        self.take_commands();
        self.rewire_when_quiet();
        let Self { slots, strips, topology, transport, steady, pool, mix, gain_step, bypass_step, .. } = self;

        let keyed = topology.tracks.iter().any(|t| t.fx.iter().any(|f| f.sidechain.is_some()));
        let count = topology.tracks.len();
        let block = TrackBlock {
            tracks: topology.tracks.as_mut_ptr(),
            slots: slots.as_mut_ptr(),
            strips: strips.as_mut_ptr(),
            transport,
            steady: *steady,
            n,
            gain_step: *gain_step,
            bypass_step: *bypass_step,
        };
        // SAFETY: each job is another track, and tracks share no slot or strip.
        // Another track's `dry` is read only in the second of two phases, when no one writes it.
        if keyed {
            pool.run(count, |t| unsafe { block.instrument(t) });
            pool.run(count, |t| unsafe { block.chain(t) });
        } else {
            pool.run(count, |t| unsafe {
                block.instrument(t);
                block.chain(t);
            });
        }

        mix.iter_mut().for_each(|c| c[..n].fill(0.0));
        for track in &topology.tracks {
            for c in 0..2 {
                for (out, x) in mix[c][..n].iter_mut().zip(&track.wet[c][..n]) {
                    *out += x;
                }
            }
        }

        let master = &mut strips[MASTER];
        for i in 0..n {
            master.gain += (master.gain_target - master.gain) * *gain_step;
            mix[0][i] *= master.gain;
            mix[1][i] *= master.gain;
        }
        for fx in &topology.master {
            // With no key it hears itself.
            let key = fx.sidechain.map(|t| &topology.tracks[t].dry);
            effect(&mut slots[fx.slot], key, mix, n, transport, *steady, *bypass_step);
        }
        for i in 0..n {
            let fade = strips[MASTER].next_fade();
            mix[0][i] *= fade;
            mix[1][i] *= fade;
        }
        // Strips without a track have no block to fade in.
        if let Some(next) = &self.pending {
            for &s in &next.fades {
                if s != MASTER && !topology.tracks.iter().any(|t| t.strip == s) {
                    strips[s].fade = 0.0;
                }
            }
        }
        *steady += n as u64;
    }
}

/// One block of every track, for whichever threads render them.
struct TrackBlock<'a> {
    tracks: *mut TrackRt,
    slots: *mut Slot,
    strips: *mut Strip,
    transport: &'a TransportEvent,
    steady: u64,
    n: usize,
    gain_step: f32,
    bypass_step: f32,
}
// SAFETY: see its two methods; what it points to can go between threads.
unsafe impl Sync for TrackBlock<'_> {}

impl TrackBlock<'_> {
    /// Fills track `t`'s `dry`.
    ///
    /// # Safety
    /// One call per track at a time, and none to `chain` for a track with a sidechain meanwhile.
    unsafe fn instrument(&self, t: usize) {
        let n = self.n;
        // SAFETY: as above; only the fields used here are borrowed.
        let (dry, slot) = unsafe {
            let track = self.tracks.add(t);
            (&mut (*track).dry, &mut *self.slots.add((*track).slot))
        };
        let Some(node) = &mut slot.node else { return };
        node.process(n, self.transport, self.steady);
        let (left, right) = node.outputs.stereo();
        dry[0][..n].copy_from_slice(&left[..n]);
        dry[1][..n].copy_from_slice(&right[..n]);
    }

    /// Track `t`'s `dry` through its effects and gain, to `wet`.
    ///
    /// # Safety
    /// One call per track at a time, after `instrument` for it, and for the tracks that key its effects.
    unsafe fn chain(&self, t: usize) {
        let n = self.n;
        // SAFETY: as above.
        let (dry, wet, fx, strip) = unsafe {
            let track = self.tracks.add(t);
            (&(*track).dry, &mut (*track).wet, &(*track).fx, &mut *self.strips.add((*track).strip))
        };
        for c in 0..2 {
            wet[c][..n].copy_from_slice(&dry[c][..n]);
        }
        for fx in fx {
            // SAFETY: the slot is this track's; the key's sound is finished.
            let (slot, key) = unsafe { (&mut *self.slots.add(fx.slot), fx.sidechain.map(|k| &(*self.tracks.add(k)).dry)) };
            effect(slot, key, wet, n, self.transport, self.steady, self.bypass_step);
        }
        for i in 0..n {
            strip.gain += (strip.gain_target - strip.gain) * self.gain_step;
            let level = strip.gain * strip.next_fade();
            wet[0][i] *= level;
            wet[1][i] *= level;
        }
    }
}

impl Strip {
    fn next_fade(&mut self) -> f32 {
        let step = 1.0 / FADE_FRAMES;
        self.fade += (self.fade_target - self.fade).clamp(-step, step);
        self.fade
    }
}

/// One effect, in place on `bus`, with its crossfade to and from the sound going by.
fn effect(slot: &mut Slot, key: Option<&[Vec<f32>; 2]>, bus: &mut [Vec<f32>; 2], n: usize, transport: &TransportEvent, steady: u64, step: f32) {
    let Some(node) = &mut slot.node else { return };
    let ports = node.inputs.count();
    for port in 0..ports {
        node.inputs.write(port, key.filter(|_| port > 0).unwrap_or(bus), n);
    }
    node.process(n, transport, steady);
    let (left, right) = node.outputs.stereo();
    if slot.wet == 1.0 && slot.wet_target == 1.0 {
        bus[0][..n].copy_from_slice(&left[..n]);
        bus[1][..n].copy_from_slice(&right[..n]);
        return;
    }
    for i in 0..n {
        slot.wet += (slot.wet_target - slot.wet).clamp(-step, step);
        bus[0][i] += (left[i] - bus[0][i]) * slot.wet;
        bus[1][i] += (right[i] - bus[1][i]) * slot.wet;
    }
}

/// Dying tails would otherwise make some plugins crawl. For the calling thread.
pub fn flush_denormals() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: sets the flush-to-zero bit of this thread's floating-point control register.
    unsafe {
        let mut fpcr: u64;
        std::arch::asm!("mrs {}, fpcr", out(reg) fpcr);
        fpcr |= 1 << 24;
        std::arch::asm!("msr fpcr, {}", in(reg) fpcr);
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: sets flush-to-zero and denormals-are-zero of this thread's MXCSR.
    unsafe {
        let mut mxcsr: u32 = 0;
        std::arch::asm!("stmxcsr [{}]", in(reg) &mut mxcsr);
        mxcsr |= 0x8040;
        std::arch::asm!("ldmxcsr [{}]", in(reg) &mxcsr);
    }
}
