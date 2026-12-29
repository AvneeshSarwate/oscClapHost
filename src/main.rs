mod args;
mod control;
mod device;
mod engine;
mod net;
mod node;
mod osc;
mod plugin;
mod pool;
mod render;
mod spec;

use anyhow::{bail, Context, Result};
use clack_host::prelude::*;
use clap::Parser;
use cpal::traits::DeviceTrait;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use args::Args;
use control::Control;
use device::{get_cpal_host, get_device_config, print_devices, select_device};
use node::{host_info, GraphHost};
use pool::Pool;
use plugin::{enumerate_params, load_bundle, print_osc_api, print_plugins, select_plugin_id};
use spec::{GraphSpec, Library, MasterSpec, NodeSpec, TrackSpec};

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();

    if args.list_devices {
        return print_devices(&get_cpal_host());
    }
    let default_library = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/out/library.json");
    let library = match &args.library {
        Some(path) => Library::from_file(path)?,
        None if default_library.exists() => Library::from_file(&default_library)?,
        None => Library::default(),
    };

    let mut graph = GraphSpec { tempo: 120.0, ..Default::default() };
    if let Some(path) = &args.plugin_path {
        let bundle = load_bundle(path)?;
        if args.list_plugins {
            return print_plugins(&bundle);
        }
        let id = select_plugin_id(&bundle, args.plugin_id.as_deref(), args.plugin_index)?;
        if args.print_osc {
            return print_api(&bundle, &id);
        }
        let instrument = NodeSpec {
            plugin: path.to_string_lossy().into_owned(),
            plugin_id: Some(id.to_string_lossy().into_owned()),
            params: BTreeMap::new(),
            state: None,
            data: None,
            options: BTreeMap::new(),
            // As this host always was with one plugin.
            transport: false,
        };
        graph.tracks.push(TrackSpec { id: "main".into(), instrument, fx: Vec::new(), gain: 1.0 });
        graph.master = MasterSpec::default();
    } else if let Some(path) = &args.graph {
        graph = GraphSpec::from_file(path)?;
    } else if args.ws_port.is_none() && args.score.is_none() {
        bail!("Plugin path is required (or --graph, or --ws-port to start empty)");
    }

    let threads = args.threads.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(2)).min(16)).max(1);
    if let Some(path) = &args.render {
        let sample_rate = args.sample_rate.unwrap_or(48000);
        let (mut control, renderer) = Control::new(library, sample_rate as f64, args.verbose, Pool::new(threads - 1, None));
        check(control.set_graph(graph))?;
        let mut renderer = engine::render_file(path, args.score.as_deref(), args.seconds, sample_rate, &mut control, renderer)?;
        control.close();
        while !control.is_closed() {
            renderer.render(&mut [0.0; 128], &mut [0.0; 128]);
            control.tidy();
        }
        return Ok(());
    }

    let cpal_host = get_cpal_host();
    let device = select_device(&cpal_host, args.device)?;
    log::info!("Using audio device: {}", device.name().unwrap_or_default());
    let buffer_size = args.buffer_size.or(args.plugin_path.is_none().then_some(128));
    let audio = get_device_config(&device, args.sample_rate, args.channels, buffer_size)?;
    log::info!("Audio config: {}Hz, {} channels, buffer size {}", audio.sample_rate, audio.channels, audio.buffer_size);

    let block = Duration::from_secs_f64(audio.buffer_size as f64 / audio.sample_rate as f64);
    let (mut control, renderer) = Control::new(library, audio.sample_rate as f64, args.verbose, Pool::new(threads - 1, Some(block)));
    let config = cpal::StreamConfig { channels: audio.channels, sample_rate: cpal::SampleRate(audio.sample_rate), buffer_size: cpal::BufferSize::Fixed(audio.buffer_size) };
    let stream = engine::play(&device, &config, audio.sample_format, renderer, control.load.clone())?;
    check(control.set_graph(graph))?;

    net::start_udp(args.osc_port, control.router.clone())?;
    if let Some(port) = args.ws_port {
        net::start_websocket(port, args.allow_origin.clone(), control.router.clone(), control.to_main.clone())?;
    }
    log::info!("OSC CLAP Host running. Listening for OSC on 127.0.0.1:{}", args.osc_port);
    log::info!("Press Ctrl+C to stop.");

    let (stop, stopped) = crossbeam_channel::bounded(1);
    if args.exit_with_stdin {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            let _ = stop.try_send(());
        });
    }
    ctrlc::set_handler(move || {
        let _ = stop.try_send(());
    })
    .context("Error setting Ctrl+C handler")?;

    let mut metered = Instant::now();
    loop {
        let wait = if control.has_watches() { 10 } else { 20 };
        crossbeam_channel::select! {
            recv(control.inbox) -> message => if let Ok(message) = message { control.handle(message) },
            recv(stopped) -> _ => break,
            default(Duration::from_millis(wait)) => {}
        }
        control.tidy();
        if metered.elapsed() >= Duration::from_millis(33) {
            metered = Instant::now();
            control.send_meters();
        }
    }

    log::info!("Shutting down...");
    control.close();
    let give_up = Instant::now() + Duration::from_secs(1);
    while !control.is_closed() && Instant::now() < give_up {
        std::thread::sleep(Duration::from_millis(5));
        control.tidy();
    }
    drop(stream);
    Ok(())
}

fn check(errors: Vec<String>) -> Result<()> {
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }
    Ok(())
}

fn print_api(bundle: &PluginBundle, id: &std::ffi::CStr) -> Result<()> {
    let (callbacks, _asked) = crossbeam_channel::unbounded();
    let mut instance = PluginInstance::<GraphHost>::new(|_| node::HostShared::new(0, callbacks), |_| node::HostMain, bundle, id, &host_info())?;
    print_osc_api(&enumerate_params(&mut instance));
    Ok(())
}
