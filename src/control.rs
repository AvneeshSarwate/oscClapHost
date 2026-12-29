//! Between the network and the audio thread.
//!
//! `Router` delivers what is urgent (notes, parameters) straight from the
//! network threads to the audio thread's queue, so that loading a plugin never
//! holds up a note. `Control` lives on the main thread, where plugins have to be
//! made and unmade, and turns graphs into what has to change.
use crate::node::{param_id, Loader, Node};
use crate::osc::{Action, Message, Param, Target};
use crate::render::*;
use crate::spec::{decode64, FxSpec, GraphSpec, NodeSpec};
use anyhow::{anyhow, Result};
use base64::Engine as _;
use crossbeam_channel::{Receiver, Sender};
use rosc::{OscMessage, OscPacket, OscType};
use rtrb::{Consumer, Producer};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Where answers to a client go.
#[derive(Clone)]
pub struct Reply {
    /// Tells clients apart.
    pub client: u64,
    /// Whether it may load plugins by path.
    pub trusted: bool,
    pub send: Arc<dyn Fn(&OscPacket) + Send + Sync>,
}
impl Reply {
    pub fn message(&self, addr: &str, args: Vec<OscType>) {
        (self.send)(&OscPacket::Message(OscMessage { addr: addr.into(), args }));
    }
}

/// To the main thread.
pub enum ToMain {
    /// `delivered`: the audio thread has it already, and only the graph's record of itself is behind.
    Message { message: Message, delivered: bool, reply: Reply },
    Gone(u64),
}

/// A node's place: the track (none = master), and the effect (none = the instrument).
type Key = (Option<String>, Option<String>);
fn target_of(key: &Key) -> Target {
    match key.clone() {
        (Some(t), None) => Target::Track(t),
        (Some(t), Some(f)) => Target::Fx(t, f),
        (None, Some(f)) => Target::MasterFx(f),
        (None, None) => Target::Master,
    }
}

struct NodeRoute {
    slot: usize,
    names: HashMap<String, u32>,
    per_note: HashSet<u32>,
}

pub struct Router {
    queue: Producer<Cmd>,
    nodes: HashMap<Key, NodeRoute>,
    strips: HashMap<Option<String>, usize>,
    first: Option<String>,
    main: Sender<ToMain>,
    pub verbose: bool,
}

impl Router {
    fn key(&self, target: &Target) -> Option<Key> {
        Some(match target {
            Target::First => (Some(self.first.clone()?), None),
            Target::Track(t) => (Some(t.clone()), None),
            Target::Fx(t, f) => (Some(t.clone()), Some(f.clone())),
            Target::Master => (None, None),
            Target::MasterFx(f) => (None, Some(f.clone())),
        })
    }

    fn push(&mut self, cmd: Cmd) {
        if self.queue.push(cmd).is_err() {
            log::warn!("Command queue full, dropping OSC message");
        }
    }

    /// What a message means for the audio thread now. False: it has nowhere to go (yet).
    fn deliver(&mut self, target: &Target, action: &Action) -> bool {
        let Some(key) = self.key(target) else { return false };
        if let Action::Gain(gain) = action {
            let Some(&strip) = self.strips.get(&key.0).filter(|_| key.1.is_none()) else { return false };
            self.push(Cmd::Gain { strip, gain: *gain as f32 });
            return true;
        }
        let Some(route) = self.nodes.get(&key) else { return false };
        let slot = route.slot;
        let id = |param: &Param| match param {
            Param::Id(id) => Some(*id),
            Param::Name(name) => param_id(name, &route.names),
        };
        match action {
            Action::Event(ev) => self.push(Cmd::Event { slot, ev: *ev }),
            Action::ParamSet(changes) => {
                let events: Vec<Ev> = changes.iter().filter_map(|(param, value)| Some(Ev::param(id(param)?, *value))).collect();
                if events.len() < changes.len() {
                    log::warn!("{target:?} has no such parameter: {changes:?}");
                }
                events.into_iter().for_each(|ev| self.push(Cmd::Event { slot, ev }));
            }
            Action::ParamMod { param, ev } => match id(param) {
                Some(id) if route.per_note.contains(&id) || ev.note_id < 0 => self.push(Cmd::Event { slot, ev: Ev { id, ..*ev } }),
                _ => log::warn!("Parameter {param:?} does not support per-note modulation, ignoring /param/mod"),
            },
            Action::Bypass(on) => self.push(Cmd::Bypass { slot, on: *on }),
            Action::Data(_) | Action::Watch(_) | Action::Gain(_) => return false,
        }
        true
    }

    fn all_notes_off(&mut self) {
        let slots: Vec<usize> = self.nodes.iter().filter(|(key, _)| key.0.is_some() && key.1.is_none()).map(|(_, r)| r.slot).collect();
        slots.into_iter().for_each(|slot| self.push(Cmd::Event { slot, ev: Ev::all_off() }));
    }

    pub fn packet(&mut self, packet: &OscPacket, reply: &Reply) {
        match packet {
            OscPacket::Bundle(bundle) => bundle.content.iter().for_each(|p| self.packet(p, reply)),
            OscPacket::Message(msg) => {
                if self.verbose {
                    log::info!("[OSC] {} {:?}", msg.addr, msg.args);
                }
                match crate::osc::parse(msg) {
                    Ok(message) => self.message(message, reply),
                    Err(e) => {
                        log::warn!("{e}");
                        reply.message("/error", vec![e.into()]);
                    }
                }
            }
        }
    }

    fn message(&mut self, message: Message, reply: &Reply) {
        let delivered = match &message {
            Message::To(target, action) => {
                let delivered = self.deliver(target, action);
                // A note for what is not there is late by now; settings are kept for it.
                if matches!(action, Action::Event(_) | Action::ParamMod { .. }) {
                    if !delivered {
                        log::debug!("no {target:?} for {action:?}");
                    }
                    return;
                }
                delivered
            }
            Message::AllNotesOff => return self.all_notes_off(),
            Message::Tempo(bpm) => {
                self.push(Cmd::Tempo(*bpm));
                true
            }
            _ => false,
        };
        let _ = self.main.send(ToMain::Message { message, delivered, reply: reply.clone() });
    }
}

struct Watch {
    reply: Reply,
    key: Key,
}

pub struct Control {
    pub router: Arc<Mutex<Router>>,
    pub inbox: Receiver<ToMain>,
    /// For `inbox`.
    pub to_main: Sender<ToMain>,
    callbacks: Receiver<usize>,
    trash: Consumer<Trash>,
    loader: Loader,
    pub spec: GraphSpec,
    nodes: HashMap<Key, Node>,
    /// Out of the graph, until the audio thread has let go of them.
    leaving: HashMap<usize, Node>,
    strips: HashMap<Option<String>, usize>,
    /// Set aside until the graph that dropped them is in place.
    free_slots: Vec<usize>,
    free_strips: Vec<usize>,
    watches: Vec<Watch>,
    /// Who set the graph: when it goes, its notes end.
    owner: Option<u64>,
    /// The longest callback since it was last asked for, in thousandths of its time.
    pub load: Arc<AtomicU32>,
}

impl Control {
    pub fn new(library: crate::spec::Library, sample_rate: f64, verbose: bool, pool: crate::pool::Pool) -> (Self, Renderer) {
        let (queue, commands) = rtrb::RingBuffer::new(16384);
        let (trash_in, trash) = rtrb::RingBuffer::new(SLOTS * 2);
        let (main, inbox) = crossbeam_channel::unbounded();
        let (callback, callbacks) = crossbeam_channel::unbounded();
        let strips = HashMap::from([(None, MASTER)]);
        let router = Router { queue, nodes: HashMap::new(), strips: strips.clone(), first: None, main: main.clone(), verbose };
        let control = Self {
            router: Arc::new(Mutex::new(router)),
            inbox,
            to_main: main,
            callbacks,
            trash,
            loader: Loader::new(library, sample_rate, callback),
            spec: GraphSpec { tempo: 120.0, ..Default::default() },
            nodes: HashMap::new(),
            leaving: HashMap::new(),
            strips,
            free_slots: (0..SLOTS).rev().collect(),
            free_strips: (1..STRIPS).rev().collect(),
            watches: Vec::new(),
            owner: None,
            load: Arc::default(),
        };
        (control, Renderer::new(commands, trash_in, sample_rate, pool))
    }

    /// Makes the running graph `next`. What cannot be loaded is left out, and said.
    pub fn set_graph(&mut self, next: GraphSpec) -> Vec<String> {
        let mut errors = Vec::new();
        let mut wanted: Vec<(Key, NodeSpec, bool)> = Vec::new();
        for track in &next.tracks {
            wanted.push(((Some(track.id.clone()), None), track.instrument.clone(), false));
            wanted.extend(track.fx.iter().map(|f| ((Some(track.id.clone()), Some(f.id.clone())), f.node.clone(), f.bypass)));
        }
        wanted.extend(next.master.fx.iter().map(|f| ((None, Some(f.id.clone())), f.node.clone(), f.bypass)));

        // Load first, while everything goes on sounding.
        let mut cmds = Vec::new();
        let mut settings = Vec::new();
        let mut removed: Vec<Node> = Vec::new();
        let mut fresh: HashSet<Key> = HashSet::new();
        for (key, mut spec, bypass) in wanted.iter().cloned() {
            if let Some(node) = self.nodes.get_mut(&key).filter(|n| n.spec.same_plugin(&spec) && !(n.spec.state.is_some() && n.spec.params.keys().any(|k| !spec.params.contains_key(k)))) {
                let slot = node.slot;
                for (name, value) in &spec.params {
                    if node.spec.params.get(name) != Some(value) {
                        match param_id(name, &node.names) {
                            Some(id) => settings.push(Cmd::Event { slot, ev: Ev::param(id, *value) }),
                            None => errors.push(format!("{} has no parameter \"{name}\"", spec.plugin)),
                        }
                    }
                }
                for name in node.spec.params.keys().filter(|k| !spec.params.contains_key(*k)) {
                    if let Some((id, value)) = param_id(name, &node.names).and_then(|id| Some((id, node.default_of(id)?))) {
                        settings.push(Cmd::Event { slot, ev: Ev::param(id, value) });
                    }
                }
                if node.spec.data != spec.data {
                    match spec.data.as_deref().map(decode64) {
                        Some(Ok(bytes)) => {
                            node.message(&bytes);
                        }
                        Some(Err(e)) => {
                            errors.push(format!("{key:?}: {e}"));
                            spec.data = node.spec.data.clone();
                        }
                        None => {}
                    }
                }
                settings.push(Cmd::Bypass { slot, on: bypass });
                node.spec = spec;
                continue;
            }
            let Some(slot) = self.free_slots.pop() else {
                errors.push("too many plugins".into());
                continue;
            };
            match self.loader.load(slot, &spec, next.tempo) {
                Ok((node, rt)) => {
                    log::info!("Loaded {} as {}", spec.plugin, address(&key));
                    cmds.push(Cmd::Node { slot, node: rt, wet: !bypass });
                    if let Some(old) = self.nodes.insert(key.clone(), node) {
                        removed.push(old);
                    }
                    fresh.insert(key);
                }
                Err(e) => {
                    self.free_slots.push(slot);
                    errors.push(format!("{}: {e:#}", address(&key)));
                }
            }
        }
        let keep: HashSet<&Key> = wanted.iter().map(|(key, ..)| key).collect();
        let gone: Vec<Key> = self.nodes.keys().filter(|k| !keep.contains(k)).cloned().collect();
        removed.extend(gone.iter().filter_map(|k| self.nodes.remove(k)));

        // Strips.
        let mut fades = HashSet::new();
        let old_strips = self.strips.clone();
        for track in &next.tracks {
            let id = Some(track.id.clone());
            if !self.strips.contains_key(&id) {
                match self.free_strips.pop() {
                    Some(strip) => {
                        self.strips.insert(id, strip);
                        fades.insert(strip);
                    }
                    None => errors.push(format!("no room for track {}", track.id)),
                }
            }
        }
        for (id, strip) in &old_strips {
            if id.as_ref().is_some_and(|id| !next.tracks.iter().any(|t| &t.id == id)) {
                fades.insert(*strip);
                self.strips.remove(id);
            }
        }

        // Wiring.
        let playing: Vec<_> = next
            .tracks
            .iter()
            .filter_map(|t| Some((t, self.nodes.get(&(Some(t.id.clone()), None))?.slot, *self.strips.get(&Some(t.id.clone()))?)))
            .collect();
        let chain = |track: Option<&String>, fx: &[FxSpec]| -> Vec<FxRt> {
            fx.iter()
                .filter_map(|f| {
                    let slot = self.nodes.get(&(track.cloned(), Some(f.id.clone())))?.slot;
                    let sidechain = f.sidechain.as_ref().and_then(|key| playing.iter().position(|(t, ..)| &t.id == key));
                    Some(FxRt { slot, sidechain })
                })
                .collect()
        };
        let mut topology = Topology {
            tracks: playing.iter().map(|&(t, slot, strip)| TrackRt { slot, strip, fx: chain(Some(&t.id), &t.fx), dry: silence(), wet: silence() }).collect(),
            master: chain(None, &next.master.fx),
            fades: Vec::new(),
            remove: removed.iter().map(|n| n.slot).collect(),
        };
        // Only what is wired otherwise than before dips.
        let wiring = |fx: &[FxSpec]| fx.iter().map(|f| (f.id.clone(), f.sidechain.clone())).collect::<Vec<_>>();
        for track in &next.tracks {
            let before = self.spec.tracks.iter().find(|t| t.id == track.id);
            let id = Some(track.id.clone());
            let new_plugin = fresh.iter().any(|(t, _)| *t == id);
            if new_plugin || before.is_none_or(|b| wiring(&b.fx) != wiring(&track.fx)) {
                fades.extend(self.strips.get(&id));
            }
        }
        if fresh.iter().any(|(t, _)| t.is_none()) || wiring(&self.spec.master.fx) != wiring(&next.master.fx) {
            fades.insert(MASTER);
        }
        topology.fades = fades.into_iter().collect();
        let rewired = !topology.fades.is_empty() || !topology.remove.is_empty() || !cmds.is_empty() || self.order() != next.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>();

        cmds.append(&mut settings);
        cmds.push(Cmd::Tempo(next.tempo));
        cmds.push(Cmd::Gain { strip: MASTER, gain: next.master.gain as f32 });
        for track in &next.tracks {
            if let Some(&strip) = self.strips.get(&Some(track.id.clone())) {
                cmds.push(Cmd::Gain { strip, gain: track.gain as f32 });
            }
        }
        if rewired {
            cmds.push(Cmd::Topology(Box::new(topology)));
        }
        let routes = self
            .nodes
            .iter()
            .map(|(key, node)| {
                let per_note = node.params.iter().filter(|p| p.is_modulatable_per_note_id).map(|p| p.id).collect();
                (key.clone(), NodeRoute { slot: node.slot, names: node.names.clone(), per_note })
            })
            .collect();

        {
            let mut router = self.router.lock().unwrap();
            for cmd in cmds {
                let mut cmd = cmd;
                // The audio thread empties it every few milliseconds, unless there is none.
                for attempt in 0.. {
                    match router.queue.push(cmd) {
                        Ok(()) => break,
                        Err(rtrb::PushError::Full(back)) if attempt < 1000 => {
                            cmd = back;
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => {
                            errors.push("the audio thread does not respond".into());
                            break;
                        }
                    }
                }
            }
            router.nodes = routes;
            router.strips = self.strips.clone();
            router.first = next.tracks.first().map(|t| t.id.clone());
        }
        for (id, strip) in old_strips {
            if !self.strips.contains_key(&id) {
                self.free_strips.insert(0, strip);
            }
        }
        self.leaving.extend(removed.into_iter().map(|n| (n.slot, n)));
        self.spec = next;
        errors
    }

    fn order(&self) -> Vec<&str> {
        self.spec.tracks.iter().map(|t| t.id.as_str()).collect()
    }

    /// Unmakes what the audio thread has given back, and runs what plugins asked to have run here.
    pub fn tidy(&mut self) {
        while let Ok(trash) = self.trash.pop() {
            if let Trash::Node(slot, rt) = trash {
                if let Some(node) = self.leaving.remove(&slot) {
                    node.retire(rt);
                    self.free_slots.insert(0, slot);
                }
            }
        }
        let asked: HashSet<usize> = self.callbacks.try_iter().collect();
        for node in self.nodes.values_mut().chain(self.leaving.values_mut()).filter(|n| asked.contains(&n.slot)) {
            node.instance.call_on_main_thread_callback();
        }
    }

    pub fn handle(&mut self, message: ToMain) {
        match message {
            ToMain::Gone(client) => {
                self.watches.retain(|w| w.reply.client != client);
                if self.owner == Some(client) {
                    self.owner = None;
                    self.router.lock().unwrap().all_notes_off();
                }
            }
            ToMain::Message { message, delivered, reply } => {
                if let Err(e) = self.message(message, delivered, &reply) {
                    log::warn!("{e:#}");
                    reply.message("/error", vec![format!("{e:#}").into()]);
                }
            }
        }
    }

    fn message(&mut self, message: Message, delivered: bool, reply: &Reply) -> Result<()> {
        match message {
            Message::GraphSet(json, request) => {
                let spec = GraphSpec::from_json(&json).and_then(|mut spec| {
                    if !reply.trusted {
                        spec.only_library(&self.loader.library)?;
                    }
                    Ok(spec)
                });
                self.answer_graph(spec, request, reply);
            }
            Message::GraphLoad(path, request) => {
                if !reply.trusted {
                    return Err(anyhow!("/graph/load is for local OSC only"));
                }
                self.answer_graph(GraphSpec::from_file(path.as_ref()), request, reply);
            }
            Message::GraphGet => reply.message("/graph", vec![serde_json::to_string(&self.spec)?.into()]),
            Message::Status => {
                let tracks: serde_json::Map<_, _> = self
                    .spec
                    .tracks
                    .iter()
                    .filter_map(|t| Some((t.id.clone(), serde_json::json!({ "voices": self.nodes.get(&(Some(t.id.clone()), None))?.voices() }))))
                    .collect();
                let failed: Vec<String> = self.nodes.iter().filter(|(_, n)| n.status.failed.load(Ordering::Relaxed)).map(|(k, _)| address(k)).collect();
                let status = serde_json::json!({ "tracks": tracks, "failed": failed, "sampleRate": self.loader.sample_rate, "load": self.load.swap(0, Ordering::Relaxed) as f64 / 1000.0 });
                reply.message("/status", vec![status.to_string().into()]);
            }
            Message::DumpPatchState => {
                let first = self.spec.tracks.first().map(|t| (Some(t.id.clone()), None)).ok_or_else(|| anyhow!("no track"))?;
                let node = self.nodes.get_mut(&first).ok_or_else(|| anyhow!("no track"))?;
                let filename = crate::plugin::dump_patch_state(&mut node.instance, &node.params)?;
                log::info!("Patch state saved to: {filename}");
            }
            Message::Tempo(bpm) => self.spec.tempo = bpm,
            Message::AllNotesOff => {}
            Message::To(target, action) => {
                // It named something this graph was still loading when it came.
                if !delivered && !matches!(action, Action::Data(_) | Action::Watch(_)) && !self.router.lock().unwrap().deliver(&target, &action) {
                    return Err(anyhow!("there is no {}", describe(&target)));
                }
                self.record(&target, action, reply)?;
            }
        }
        Ok(())
    }

    fn answer_graph(&mut self, spec: Result<GraphSpec>, request: i32, reply: &Reply) {
        let errors = match spec {
            Ok(spec) => {
                self.owner = Some(reply.client);
                self.set_graph(spec)
            }
            Err(e) => vec![format!("{e:#}")],
        };
        errors.iter().for_each(|e| log::error!("{e}"));
        reply.message("/graph/ready", vec![request.into(), serde_json::to_string(&errors).unwrap().into()]);
    }

    /// Keeps the graph's description true to what single messages changed.
    fn record(&mut self, target: &Target, action: Action, reply: &Reply) -> Result<()> {
        let key = self.router.lock().unwrap().key(target).ok_or_else(|| anyhow!("there is no track"))?;
        if let Action::Gain(gain) = action {
            match &key.0 {
                None => self.spec.master.gain = gain,
                Some(id) => {
                    if let Some(track) = self.spec.tracks.iter_mut().find(|t| &t.id == id) {
                        track.gain = gain;
                    }
                }
            }
            return Ok(());
        }
        if matches!(action, Action::Watch(_)) && !self.nodes.contains_key(&key) {
            // Gone already, or not there yet: a client asks again with the graph that has it.
            self.watches.retain(|w| w.reply.client != reply.client || w.key != key);
            return Ok(());
        }
        let node = self.nodes.get_mut(&key).ok_or_else(|| anyhow!("there is no {}", describe(target)))?;
        match action {
            Action::ParamSet(changes) => {
                for (param, value) in changes {
                    // Under the name the graph has it by, if it does.
                    let id = match &param {
                        Param::Id(id) => Some(*id),
                        Param::Name(name) => param_id(name, &node.names),
                    };
                    let Some(id) = id else { continue };
                    let name = node.names.iter().find(|(_, v)| **v == id).map(|(k, _)| k.clone()).filter(|k| node.spec.params.contains_key(k)).unwrap_or(id.to_string());
                    node.spec.params.insert(name, value);
                }
            }
            Action::Data(bytes) => {
                if !node.message(&bytes) {
                    return Err(anyhow!("{} takes no data", node.spec.plugin));
                }
                node.spec.data = Some(base64::engine::general_purpose::STANDARD.encode(&bytes));
            }
            Action::Watch(on) => {
                self.watches.retain(|w| w.reply.client != reply.client || w.key != key);
                if on {
                    self.watches.push(Watch { reply: reply.clone(), key });
                }
                return Ok(());
            }
            Action::Bypass(on) => {
                let chain = match &key.0 {
                    None => Some(&mut self.spec.master.fx),
                    Some(id) => self.spec.tracks.iter_mut().find(|t| &t.id == id).map(|t| &mut t.fx),
                };
                if let Some(fx) = chain.and_then(|c| c.iter_mut().find(|f| Some(&f.id) == key.1.as_ref())) {
                    fx.bypass = on;
                }
                return Ok(());
            }
            _ => return Ok(()),
        }
        let spec = node.spec.clone();
        let place = match &key {
            (Some(t), None) => self.spec.tracks.iter_mut().find(|x| &x.id == t).map(|t| &mut t.instrument),
            (Some(t), Some(f)) => self.spec.tracks.iter_mut().find(|x| &x.id == t).and_then(|t| t.fx.iter_mut().find(|x| &x.id == f)).map(|f| &mut f.node),
            (None, Some(f)) => self.spec.master.fx.iter_mut().find(|x| &x.id == f).map(|f| &mut f.node),
            (None, None) => None,
        };
        if let Some(place) = place {
            *place = spec;
        }
        Ok(())
    }

    pub fn send_meters(&self) {
        for watch in &self.watches {
            if let Some(node) = self.nodes.get(&watch.key) {
                let mut args: Vec<OscType> = vec![address(&watch.key).into()];
                args.extend(node.meters().into_iter().map(OscType::Float));
                watch.reply.message("/meters", args);
            }
        }
    }
    pub fn has_watches(&self) -> bool {
        !self.watches.is_empty()
    }

    /// Everything unmade, once the renderer is gone or `renderer` has run it out.
    pub fn close(&mut self) {
        self.set_graph(GraphSpec { tempo: self.spec.tempo, ..Default::default() });
    }
    pub fn is_closed(&self) -> bool {
        self.leaving.is_empty()
    }
}

fn describe(target: &Target) -> String {
    match target {
        Target::First => "track".into(),
        Target::Track(t) => format!("track {t}"),
        Target::Fx(t, f) => format!("effect {f} on track {t}"),
        Target::Master => "master".into(),
        Target::MasterFx(f) => format!("effect {f} on the master"),
    }
}
fn address(key: &Key) -> String {
    match target_of(key) {
        Target::Track(t) => format!("/track/{t}"),
        Target::Fx(t, f) => format!("/track/{t}/fx/{f}"),
        Target::MasterFx(f) => format!("/master/fx/{f}"),
        _ => "/master".into(),
    }
}
