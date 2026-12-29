use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug, Clone)]
#[command(name = "clap-osc-host")]
#[command(about = "A CLAP plugin host controlled by OSC: one plugin, or a graph of instruments and effect chains")]
pub struct Args {
    /// Path to a .clap plugin bundle: one instrument, as the track "main"
    pub plugin_path: Option<PathBuf>,

    /// Select plugin by CLAP descriptor id
    #[arg(long)]
    pub plugin_id: Option<String>,

    /// Select plugin by index
    #[arg(long)]
    pub plugin_index: Option<u32>,

    /// Print plugin descriptors and exit
    #[arg(long)]
    pub list_plugins: bool,

    /// Graph of tracks and effects to start with (JSON; see README)
    #[arg(long, conflicts_with = "plugin_path")]
    pub graph: Option<PathBuf>,

    /// Plugins by name [default: plugins/out/library.json of this checkout]
    #[arg(long)]
    pub library: Option<PathBuf>,

    /// OSC UDP port
    #[arg(long, default_value_t = 9000)]
    pub osc_port: u16,

    /// Also take OSC over WebSocket on this port, for web pages. Without a plugin or graph, starts empty
    #[arg(long)]
    pub ws_port: Option<u16>,

    /// Let pages of this origin connect, besides those served from this machine (repeatable)
    #[arg(long)]
    pub allow_origin: Vec<String>,

    /// Exit when standard input closes: with the program that started it, however that ends
    #[arg(long)]
    pub exit_with_stdin: bool,

    /// Print OSC API and parameter table, then exit
    #[arg(long, short = 'p')]
    pub print_osc: bool,

    /// Print available audio output devices and exit
    #[arg(long)]
    pub list_devices: bool,

    /// Audio output device index
    #[arg(long)]
    pub device: Option<u32>,

    /// Sample rate
    #[arg(long)]
    pub sample_rate: Option<u32>,

    /// Buffer size in frames [default: 512 with a plugin path, else 128]
    #[arg(long)]
    pub buffer_size: Option<u32>,

    /// Number of output channels
    #[arg(long)]
    pub channels: Option<u16>,

    /// Threads that render tracks, each its own while there are enough; 1 renders all in the audio callback
    /// [default: the processors less two, at most 16]
    #[arg(long)]
    pub threads: Option<usize>,

    /// Render to this WAV file instead of a device, as fast as it goes, and exit
    #[arg(long)]
    pub render: Option<PathBuf>,

    /// With --render: how long
    #[arg(long, default_value_t = 5.0)]
    pub seconds: f64,

    /// With --render: messages to send, as JSON: [[seconds, "/address", arg, ...], ...]
    #[arg(long, requires = "render")]
    pub score: Option<PathBuf>,

    /// Enable verbose logging of all events
    #[arg(long, short = 'v')]
    pub verbose: bool,
}
