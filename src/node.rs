//! One plugin: loading it with its patch, and the half of it that the audio thread runs.
use crate::plugin::{enumerate_params, load_bundle, select_plugin_id, ParamInfo};
use crate::render::{Ev, EvKind, BLOCK};
use crate::spec::{decode64, Library, NodeSpec};
use anyhow::{anyhow, Context, Result};
use clack_extensions::audio_ports::{AudioPortInfoBuffer, HostAudioPortsImpl, PluginAudioPorts, RescanType};
use clack_extensions::log::{HostLog, HostLogImpl, LogSeverity};
use clack_extensions::note_ports::{HostNotePortsImpl, NoteDialects, NotePortInfoBuffer, NotePortRescanFlags, PluginNotePorts};
use clack_extensions::params::{HostParams, HostParamsImplMainThread, HostParamsImplShared, ParamClearFlags, ParamRescanFlags};
use clack_extensions::state::{HostState, HostStateImpl, PluginState};
use clack_host::events::event_types::TransportEvent;
use clack_host::events::io::EventBuffer;
use clack_host::prelude::*;
use clack_host::process::StartedPluginAudioProcessor;
use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::plugin::clap_plugin;
use crossbeam_channel::Sender;
use std::collections::HashMap;
use std::ffi::{c_char, CString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;

// ---- the host as plugins see it

pub struct GraphHost;
impl HostHandlers for GraphHost {
    type Shared<'a> = HostShared;
    type MainThread<'a> = HostMain;
    type AudioProcessor<'a> = ();

    fn declare_extensions(builder: &mut HostExtensions<Self>, _shared: &Self::Shared<'_>) {
        builder.register::<HostLog>().register::<HostParams>().register::<HostState>();
    }
}

pub struct HostShared {
    slot: usize,
    callbacks: Sender<usize>,
}
impl HostShared {
    pub fn new(slot: usize, callbacks: Sender<usize>) -> Self {
        Self { slot, callbacks }
    }
}
impl<'a> SharedHandler<'a> for HostShared {
    fn request_restart(&self) {}
    fn request_process(&self) {}
    fn request_callback(&self) {
        let _ = self.callbacks.send(self.slot);
    }
}
pub struct HostMain;
impl<'a> MainThreadHandler<'a> for HostMain {}
impl HostStateImpl for HostMain {
    fn mark_dirty(&mut self) {}
}
impl HostLogImpl for HostShared {
    fn log(&self, severity: LogSeverity, message: &str) {
        match severity {
            LogSeverity::Debug => log::debug!("[plugin] {message}"),
            LogSeverity::Info => log::info!("[plugin] {message}"),
            LogSeverity::Warning | LogSeverity::PluginMisbehaving => log::warn!("[plugin] {message}"),
            _ => log::error!("[plugin] {message}"),
        }
    }
}
impl HostAudioPortsImpl for HostMain {
    fn is_rescan_flag_supported(&self, _flag: RescanType) -> bool {
        false
    }
    fn rescan(&mut self, _flag: RescanType) {}
}
impl HostNotePortsImpl for HostMain {
    fn supported_dialects(&self) -> NoteDialects {
        NoteDialects::CLAP
    }
    fn rescan(&mut self, _flags: NotePortRescanFlags) {}
}
impl HostParamsImplMainThread for HostMain {
    fn rescan(&mut self, _flags: ParamRescanFlags) {}
    fn clear(&mut self, _param_id: ClapId, _flags: ParamClearFlags) {}
}
impl HostParamsImplShared for HostShared {
    fn request_flush(&self) {}
}

pub fn host_info() -> HostInfo {
    HostInfo::new("OSC CLAP Host", "OSC CLAP Host", "https://github.com/example/osc-clap-host", "0.2.0").unwrap()
}

// ---- plugins/src/engine_ext.h

#[repr(C)]
#[derive(Clone, Copy)]
struct EngineExt {
    configure: unsafe extern "C" fn(*const clap_plugin, *const c_char, f64) -> bool,
    active_voices: unsafe extern "C" fn(*const clap_plugin) -> u32,
    meters: unsafe extern "C" fn(*const clap_plugin, *mut f32, u32) -> u32,
    message: unsafe extern "C" fn(*const clap_plugin, *const u8, u32) -> bool,
}

/// How "all notes off" is said to a plugin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AllOff {
    /// A choke of everything: what avTools' own plugins take it for.
    Choke,
    /// MIDI controller 123 on every channel.
    Midi,
    NoteOff,
}

/// Written by the audio thread.
#[derive(Default)]
pub struct Status {
    pub failed: AtomicBool,
    /// Notes begun less notes ended, for plugins that report ends.
    pub notes: AtomicI32,
}

// ---- the main thread's half

pub struct Node {
    pub slot: usize,
    pub spec: NodeSpec,
    pub params: Vec<ParamInfo>,
    pub names: HashMap<String, u32>,
    pub status: Arc<Status>,
    ext: Option<EngineExt>,
    // Dropped before the bundle it comes from.
    pub instance: PluginInstance<GraphHost>,
    _bundle: PluginBundle,
}

pub struct Loader {
    pub library: Library,
    pub sample_rate: f64,
    pub callbacks: Sender<usize>,
    /// Kept: loading one again would run its set-up again.
    bundles: HashMap<PathBuf, PluginBundle>,
}

impl Loader {
    pub fn new(library: Library, sample_rate: f64, callbacks: Sender<usize>) -> Self {
        Self { library, sample_rate, callbacks, bundles: HashMap::new() }
    }

    /// Loads a plugin with its patch, and runs it briefly here, so that its first block
    /// on the audio thread finds it settled.
    pub fn load(&mut self, slot: usize, spec: &NodeSpec, tempo: f64) -> Result<(Node, Box<NodeRt>)> {
        let entry = self.library.plugins.get(&spec.plugin);
        let path = entry.map_or_else(|| PathBuf::from(&spec.plugin), |e| e.path.clone());
        let wanted_id = spec.plugin_id.clone().or_else(|| entry.and_then(|e| e.id.clone()));
        let names = entry.map(|e| e.params.clone()).unwrap_or_default();
        let bundle = match self.bundles.get(&path) {
            Some(bundle) => bundle.clone(),
            None => {
                let bundle = load_bundle(Path::new(&path)).with_context(|| path.display().to_string())?;
                self.bundles.insert(path.clone(), bundle.clone());
                bundle
            }
        };
        let id = select_plugin_id(&bundle, wanted_id.as_deref(), None)?;
        let callbacks = self.callbacks.clone();
        let mut instance = PluginInstance::<GraphHost>::new(|_| HostShared::new(slot, callbacks), |_| HostMain, &bundle, &id, &host_info())?;

        let ext = engine_ext(&instance);
        for (key, value) in &spec.options {
            let ext = ext.ok_or_else(|| anyhow!("{} takes no options", spec.plugin))?;
            let key = CString::new(key.as_str())?;
            // SAFETY: the plugin exists, is not active, and this is the main thread.
            unsafe { (ext.configure)(instance.raw_instance(), key.as_ptr(), *value) };
        }
        let mut state = spec.state_bytes()?;
        if let Some(data) = &spec.data {
            if ext.is_none() || state.is_some() {
                return Err(anyhow!("{} takes no \"data\"", spec.plugin));
            }
            state = Some(decode64(data)?);
        }
        if let Some(state) = state {
            let plugin_state: PluginState = instance.plugin_handle().get_extension().ok_or_else(|| anyhow!("{} takes no state", spec.plugin))?;
            plugin_state.load(&mut instance.plugin_handle(), &mut &state[..]).map_err(|_| anyhow!("{} did not take its state", spec.plugin))?;
        }

        let params = enumerate_params(&mut instance);
        let mut initial = Vec::new();
        for (key, value) in &spec.params {
            let id = param_id(key, &names).ok_or_else(|| anyhow!("{} has no parameter \"{key}\"", spec.plugin))?;
            initial.push(Ev::param(id, *value));
        }

        let (inputs, outputs) = (audio_ports(&mut instance, true), audio_ports(&mut instance, false));
        if outputs.is_empty() || outputs[0] == 0 {
            return Err(anyhow!("{} has no audio output", spec.plugin));
        }
        let all_off = if ext.is_some() {
            AllOff::Choke
        } else if takes_midi(&mut instance) {
            AllOff::Midi
        } else {
            AllOff::NoteOff
        };

        let stopped = instance.activate(
            |_, _| (),
            PluginAudioConfiguration { sample_rate: self.sample_rate, min_frames_count: 1, max_frames_count: BLOCK as u32 },
        )?;
        let processor = match stopped.start_processing() {
            Ok(processor) => processor,
            Err(e) => {
                let message = format!("{} did not start: {e:?}", spec.plugin);
                instance.deactivate(e.into_stopped_processor());
                return Err(anyhow!(message));
            }
        };
        let status = Arc::new(Status::default());
        let mut rt = Box::new(NodeRt {
            processor,
            inputs: Ports::new(&inputs),
            outputs: Ports::new(&outputs),
            events: EventBuffer::with_capacity(4096),
            out_events: EventBuffer::with_capacity(4096),
            all_off,
            transport: spec.transport,
            status: status.clone(),
        });
        // In parts, as an event list has room for so many.
        let transport = transport_event(tempo);
        for chunk in initial.chunks(256) {
            chunk.iter().for_each(|ev| rt.push(ev));
            rt.process(BLOCK, &transport, 0);
        }
        for _ in 0..8 {
            rt.process(BLOCK, &transport, 0);
        }
        if status.failed.load(Ordering::Relaxed) {
            instance.deactivate(rt.processor.stop_processing());
            return Err(anyhow!("{} failed to process", spec.plugin));
        }
        rt.processor.reset();
        // A plugin that asked for its main thread while loading gets it from the main loop.
        let node = Node { slot, spec: spec.clone(), params, names, status, ext, instance, _bundle: bundle };
        Ok((node, rt))
    }
}

/// A parameter by number, or by its name in the library.
pub fn param_id(key: &str, names: &HashMap<String, u32>) -> Option<u32> {
    names.get(key).copied().or_else(|| key.parse().ok())
}

fn engine_ext(instance: &PluginInstance<GraphHost>) -> Option<EngineExt> {
    let plugin = instance.raw_instance();
    // SAFETY: the plugin is initialized; the extension's layout is given by its name.
    unsafe {
        let ext = (plugin.get_extension?)(plugin, c"org.avtools.engine/1".as_ptr());
        (ext as *const EngineExt).as_ref().copied()
    }
}

fn audio_ports(instance: &mut PluginInstance<GraphHost>, input: bool) -> Vec<usize> {
    let mut handle = instance.plugin_handle();
    let Some(ext) = handle.get_extension::<PluginAudioPorts>() else { return Vec::new() };
    let mut buffer = AudioPortInfoBuffer::new();
    (0..ext.count(&mut handle, input))
        .map(|i| ext.get(&mut handle, i, input, &mut buffer).map_or(0, |info| info.channel_count as usize))
        .collect()
}

fn takes_midi(instance: &mut PluginInstance<GraphHost>) -> bool {
    let mut handle = instance.plugin_handle();
    let Some(ext) = handle.get_extension::<PluginNotePorts>() else { return false };
    let mut buffer = NotePortInfoBuffer::new();
    ext.get(&mut handle, 0, true, &mut buffer).is_some_and(|info| info.supported_dialects.supports(clack_extensions::note_ports::NoteDialect::Midi))
}

impl Node {
    /// Structured state, while it runs.
    pub fn message(&mut self, bytes: &[u8]) -> bool {
        // SAFETY: this is the main thread, and the plugin copies the bytes.
        self.ext.is_some_and(|ext| unsafe { (ext.message)(self.instance.raw_instance(), bytes.as_ptr(), bytes.len() as u32) })
    }
    pub fn voices(&self) -> u32 {
        match self.ext {
            // SAFETY: thread-safe by its contract.
            Some(ext) => unsafe { (ext.active_voices)(self.instance.raw_instance()) },
            None => self.status.notes.load(Ordering::Relaxed).max(0) as u32,
        }
    }
    pub fn meters(&self) -> Vec<f32> {
        let Some(ext) = self.ext else { return Vec::new() };
        let mut out = vec![0.0; 1024];
        // SAFETY: thread-safe by its contract, and told the capacity.
        let n = unsafe { (ext.meters)(self.instance.raw_instance(), out.as_mut_ptr(), out.len() as u32) };
        out.truncate(n as usize);
        out
    }
    pub fn default_of(&self, id: u32) -> Option<f64> {
        self.params.iter().find(|p| p.id == id).map(|p| p.default_value)
    }
    /// Once the audio thread has given its half back.
    pub fn retire(mut self, rt: Box<NodeRt>) {
        self.instance.deactivate(rt.processor.stop_processing());
    }
}

// ---- the audio thread's half

/// Audio ports with their own memory, laid out once.
pub struct Ports {
    channels: Vec<Vec<Vec<f32>>>,
    /// Pointers into `channels`, whose innermost buffers never move.
    _pointers: Vec<Vec<*mut f32>>,
    raw: Vec<clap_audio_buffer>,
}
// SAFETY: the pointers are into memory this owns.
unsafe impl Send for Ports {}

impl Ports {
    fn new(layout: &[usize]) -> Self {
        let mut channels: Vec<Vec<Vec<f32>>> = layout.iter().map(|&n| vec![vec![0.0; BLOCK]; n]).collect();
        let mut pointers: Vec<Vec<*mut f32>> = channels.iter_mut().map(|port| port.iter_mut().map(|c| c.as_mut_ptr()).collect()).collect();
        let raw = pointers
            .iter_mut()
            .map(|port| clap_audio_buffer {
                data32: port.as_mut_ptr() as _,
                data64: std::ptr::null_mut(),
                channel_count: port.len() as u32,
                latency: 0,
                constant_mask: 0,
            })
            .collect();
        Self { channels, _pointers: pointers, raw }
    }
    pub fn count(&self) -> usize {
        self.channels.len()
    }
    /// Copies a stereo signal in; to one channel, both.
    pub fn write(&mut self, port: usize, from: &[Vec<f32>; 2], n: usize) {
        match &mut self.channels[port][..] {
            [] => {}
            [mono] => (0..n).for_each(|i| mono[i] = 0.5 * (from[0][i] + from[1][i])),
            [left, right, ..] => {
                left[..n].copy_from_slice(&from[0][..n]);
                right[..n].copy_from_slice(&from[1][..n]);
            }
        }
    }
    /// The first port as stereo.
    pub fn stereo(&self) -> (&[f32], &[f32]) {
        let port = &self.channels[0];
        (&port[0], port.get(1).unwrap_or(&port[0]))
    }
}

pub struct NodeRt {
    pub processor: StartedPluginAudioProcessor<GraphHost>,
    pub inputs: Ports,
    pub outputs: Ports,
    events: EventBuffer,
    out_events: EventBuffer,
    all_off: AllOff,
    transport: bool,
    status: Arc<Status>,
}

impl NodeRt {
    pub fn push(&mut self, ev: &Ev) {
        match ev.kind {
            EvKind::NoteOn => {
                self.status.notes.fetch_add(1, Ordering::Relaxed);
            }
            EvKind::AllOff => self.status.notes.store(0, Ordering::Relaxed),
            _ => {}
        }
        ev.push_to(&mut self.events, self.all_off);
    }

    /// Runs one block; what it leaves is in `outputs`. A plugin that failed stays silent.
    pub fn process(&mut self, n: usize, transport: &TransportEvent, steady: u64) {
        if !self.status.failed.load(Ordering::Relaxed) {
            self.out_events.clear();
            // SAFETY: the raw buffers point at BLOCK samples a channel, and n <= BLOCK.
            let (inputs, mut outputs) = unsafe {
                (InputAudioBuffers::from_raw_buffers(&self.inputs.raw, n as u32), OutputAudioBuffers::from_raw_buffers(&mut self.outputs.raw, n as u32))
            };
            let result = self.processor.process(
                &inputs,
                &mut outputs,
                &InputEvents::from_buffer(&self.events),
                &mut OutputEvents::from_buffer(&mut self.out_events),
                Some(steady),
                self.transport.then_some(transport),
            );
            if result.is_err() {
                self.status.failed.store(true, Ordering::Relaxed);
            }
            for event in self.out_events.iter() {
                if event.as_event::<clack_host::events::event_types::NoteEndEvent>().is_some() {
                    let _ = self.status.notes.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some((v - 1).max(0)));
                }
            }
        }
        self.events.clear();
        if self.status.failed.load(Ordering::Relaxed) {
            self.outputs.channels.iter_mut().flatten().for_each(|c| c.fill(0.0));
        }
    }
}

pub fn transport_event(tempo: f64) -> TransportEvent {
    use clack_host::events::event_types::TransportFlags;
    use clack_host::events::{EventFlags, EventHeader};
    use clack_host::utils::{BeatTime, SecondsTime};
    TransportEvent {
        header: EventHeader::new_core(0, EventFlags::empty()),
        flags: TransportFlags::HAS_TEMPO,
        song_pos_beats: BeatTime::from_int(0),
        song_pos_seconds: SecondsTime::from_int(0),
        tempo,
        tempo_inc: 0.0,
        loop_start_beats: BeatTime::from_int(0),
        loop_end_beats: BeatTime::from_int(0),
        loop_start_seconds: SecondsTime::from_int(0),
        loop_end_seconds: SecondsTime::from_int(0),
        bar_start: BeatTime::from_int(0),
        bar_number: 0,
        time_signature_numerator: 4,
        time_signature_denominator: 4,
    }
}
