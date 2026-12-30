# OSC CLAP Host

A CLI CLAP audio plugin host that receives OSC messages for note and parameter control: one plugin, or a graph of instruments with effect chains, each track rendered in its own thread. Allows modulation of an arbitrary number of parameters per-note, as defined by the Clap standard (and the plugin used)

## Features

- Loads and runs any CLAP plugin from a `.clap` bundle
- Outputs audio to any system audio device via CPAL
- Listens for OSC messages on a configurable UDP port, and over WebSocket for web pages
- Any number of tracks (an instrument, a chain of effects, a gain) into a master chain, with sidechains, changed while it plays
- Supports:
  - Note on/off with explicit `note_id`
  - Global parameter value changes
  - Per-note parameter modulation (for plugins that support it)
- Prints OSC API and parameter table with `--print-osc`

## Building

```bash
cargo build --release
```

The binary will be at `target/release/clap-osc-host`.

## Usage

### List audio devices

```bash
clap-osc-host --list-devices
```

### List plugins in a bundle

```bash
clap-osc-host --list-plugins /path/to/plugin.clap
```

### Print OSC API and parameters

```bash
clap-osc-host --print-osc /path/to/plugin.clap
```

### Run the host

```bash
clap-osc-host /path/to/plugin.clap --osc-port 9000 --device 0
```

### Run a graph

```bash
node plugins/build.mjs                       # once: the avTools instruments and effects as CLAPs (see below)
clap-osc-host --graph examples/graph.json    # start with a graph
clap-osc-host --ws-port 9294                 # start empty; a client sets the graph
```

`examples/graph.json` shows the format; `src/spec.rs` documents every field:

- `tracks`: each an `id`, an `instrument`, `fx` in order, and a `gain` after them (0 mutes).
- `master`: a `gain`, then `fx`.
- An instrument or effect is a `plugin` (a name in the library, or the path of a `.clap`, with `pluginId` if it holds
  several), `params` by id or name, and optionally the plugin's own `state`: text, `{"base64": ...}`, or `{"file": ...}`
  beside the graph.
- An effect also has an `id`, `bypass`, and `sidechain`: the track whose sound before its effects drives it.

Setting a graph is declarative. Plugins that are still in it keep running (matched by track and effect id); only what
differs is loaded, moved or let go, under a fade of a few milliseconds on the tracks concerned. Loading happens off the
audio thread and does not hold up notes. A plugin that cannot be loaded is reported and left out.

**Threads.** Tracks render in parallel, each in a thread of its own while there are enough (`--threads`, by default the
processors less two); then the mix and the master chain. The result is the same, bit for bit, whatever the number. A
sidechain makes every chain wait for all instruments.

**Without a device:** `--render out.wav --seconds 10 --score score.json` renders as fast as it can. A score is
`[[seconds, "/address", args...], ...]`.

The WebSocket listens on this machine only and takes pages served from it; `--allow-origin` adds others. Its clients can
load only what is in the library, never a path. There is one graph per host: run one host per app, on ports of its own.

## The avTools plugins

`plugins/build.mjs` builds the web sketches' engines natively from the sources of their browser ports
(`../browserSynthPorts`, or `$SYNTH_PORTS`), which it does not change: `plaits`, `lxr`, `six-sines` (the engine without
its editor, with a `voices` option up to 1024) and every fx-kit effect as `fx/<name>`. `library.json` beside them gives
their names, and `circuit` for avTools' own Circuit Synth. Parameter ids are those of the browser engines. After changing
an effect's source: `node plugins/build.mjs fx/<name>`, then restart the host.

`browserSynthPorts` holds `fx-kit` (with its submodules) and the `browser-audio-worklet` branches of the forks
`six-sines` (with submodules), `maquina` and `eurorack` (with `stmlib`).

**On Windows** the host builds with MSVC as usual. The plugins are built with
[llvm-mingw](https://github.com/mstorsjo/llvm-mingw/releases) (a `ucrt-x86_64` zip, unpacked to `~/llvm-mingw` or
`$LLVM_MINGW`); also needed are Git for Windows, Python, and CMake and Ninja, which are taken from Visual Studio's Build
Tools if not on the path. Clone the sources with `-c core.autocrlf=false -c core.longpaths=true`.

## OSC API

A target's address goes before those below: `/track/<id>`, `/track/<id>/fx/<id>`, `/master` or `/master/fx/<id>`. With
none, a message goes to the first track's instrument, so everything written for a single plugin still works.

| Address | Arguments | Description |
|---|---|---|
| `/graph/set` | `json:s [request:i]` | Make this the graph; answered by `/graph/ready request errors:s` |
| `/graph/load` | `path:s [request:i]` | The same from a file (UDP only) |
| `/graph/get` | | Answered by `/graph json` |
| `/status` | | Answered by `/status json`: voices per track, failed plugins, the worst load since last asked |
| `/tempo` | `bpm` | For plugins that follow it |
| `/notes/off` | | Every note on every track |
| `<track>/notes/off` | | Every note on one |
| `<track>/note/expr` | `note_id:i name_or_id value [key] [chan] [port]` | Note expression: volume, pan, tuning, vibrato, expression, brightness, pressure |
| `<track>/midi` | `status data1 data2` | A MIDI message (MPE too, if the plugin takes it) |
| `<track>/gain`, `/master/gain` | `gain` | |
| `<fx>/bypass` | `0 or 1` | |
| `<fx>/data` | `blob` | Structured state of an avTools effect |
| `<fx>/meters` | `0 or 1` | Send me `/meters address values...` 30 times a second |

`/param/set` takes any number of `id value` pairs, and names in place of ids where the library has them.


See text_per_note_mod.scd for a quick debug test using supercollider. Parameter ids for the SurgeXT synth are printed in surgeOSC.txt

### Note Control

| Address       | Arguments                                           | Description    |
|---------------|-----------------------------------------------------|----------------|
| `/note/on`    | `note_id:i32 key:i32 vel:f32 [chan:i32] [port:i32]` | Note on event  |
| `/note/off`   | `note_id:i32 key:i32 vel:f32 [chan:i32] [port:i32]` | Note off event |
| `/note/choke` | `note_id:i32 [key:i32] [chan:i32] [port:i32]`       | Note choke     |

### Parameter Control

| Address      | Arguments                                                        | Description              |
|--------------|------------------------------------------------------------------|--------------------------|
| `/param/set` | `param_id:i32 value:f64`                                         | Set global param value   |
| `/param/mod` | `note_id:i32 param_id:i32 amount:f64 [key:i32] [chan:i32] [port:i32]` | Per-note modulation |

**Note:** `/param/mod` only works for parameters that advertise `CLAP_PARAM_IS_MODULATABLE_PER_NOTE_ID`. Use `--print-osc` to see which parameters support per-note modulation.

## CLI Options

```
Usage: clap-osc-host [OPTIONS] [PLUGIN_PATH]

Arguments:
  [PLUGIN_PATH]  Path to a .clap plugin bundle: one instrument, as the track "main"

Options:
      --plugin-id <PLUGIN_ID>        Select plugin by CLAP descriptor id
      --plugin-index <PLUGIN_INDEX>  Select plugin by index
      --list-plugins                 Print plugin descriptors and exit
      --graph <GRAPH>                Graph of tracks and effects to start with (JSON; see README)
      --library <LIBRARY>            Plugins by name [default: plugins/out/library.json of this checkout]
      --osc-port <OSC_PORT>          OSC UDP port [default: 9000]
      --ws-port <WS_PORT>            Also take OSC over WebSocket on this port, for web pages. Without a plugin or graph, starts empty
      --allow-origin <ALLOW_ORIGIN>  Let pages of this origin connect, besides those served from this machine (repeatable)
      --exit-with-stdin              Exit when standard input closes: with the program that started it, however that ends
  -p, --print-osc                    Print OSC API and parameter table, then exit
      --list-devices                 Print available audio output devices and exit
      --device <DEVICE>              Audio output device index
      --sample-rate <SAMPLE_RATE>    Sample rate
      --buffer-size <BUFFER_SIZE>    Buffer size in frames [default: 512 with a plugin path, else 128]
      --channels <CHANNELS>          Number of output channels
      --threads <THREADS>            Threads that render tracks, each its own while there are enough; 1 renders all in the audio callback [default: the processors less two, at most 16]
      --render <RENDER>              Render to this WAV file instead of a device, as fast as it goes, and exit
      --seconds <SECONDS>            With --render: how long [default: 5]
      --score <SCORE>                With --render: messages to send, as JSON: [[seconds, "/address", arg, ...], ...]
  -v, --verbose                      Enable verbose logging of all events
  -h, --help                         Print help
```

## Example with oscsend

```bash
# Start the host
clap-osc-host /Library/Audio/Plug-Ins/CLAP/Surge\ XT.clap --osc-port 9000

# In another terminal, send OSC messages
oscsend localhost 9000 /note/on iii 1 60 0.8    # note_id=1, key=60 (C4), vel=0.8
oscsend localhost 9000 /param/set if 0 0.5      # set param 0 to 0.5
oscsend localhost 9000 /note/off iii 1 60 0.0   # note off
```

## Dependencies

- [Clack](https://github.com/prokopyl/clack) - CLAP hosting in Rust
- [CPAL](https://github.com/RustAudio/cpal) - Cross-platform audio I/O
- [rosc](https://github.com/klingtnet/rosc) - OSC protocol implementation



## TODO 
- [ ] save/load presets