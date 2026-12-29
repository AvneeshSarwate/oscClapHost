// A CLAP plugin around an av::Engine (engine.hpp).
//
// The engine is built in activate(), when the sample rate is known, and gets
// the current parameter values before its first block. State is either this
// shell's own format (below) or, as a convenience for a host, the engine's bare
// blob: a Six Sines .sxsnp file loads as it is.
#include <algorithm>
#include <atomic>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <unordered_map>

#include "engine.hpp"
#include "engine_ext.h"

namespace {
using namespace av;

constexpr char kMagic[] = "avtools-state 1\n";
constexpr uint32_t kMaxEvents = 4096;

const Info& info() {
  static const Info it = describe();
  return it;
}
const std::unordered_map<uint32_t, size_t>& indexById() {
  static const auto it = [] {
    std::unordered_map<uint32_t, size_t> map;
    for (size_t i = 0; i < info().params.size(); ++i) map[info().params[i].id] = i;
    return map;
  }();
  return it;
}

using Bytes = std::vector<uint8_t>;

struct Plugin {
  clap_plugin_t clap;
  const clap_host_t* host;
  std::unique_ptr<Engine> engine;
  std::map<std::string, double> options;
  Bytes blob;
  /** Values, and whether each was ever set: unset ones stay as the engine (or its preset) has them. */
  std::unique_ptr<std::atomic<double>[]> values;
  std::unique_ptr<std::atomic<bool>[]> set;
  std::unique_ptr<Event[]> events{new Event[kMaxEvents]};
  std::vector<float> spare;
  std::atomic<uint32_t> voices{0};
  std::unique_ptr<std::atomic<float>[]> meters;
  std::vector<float> meterScratch;
  /** Structured state on its way to the audio thread, and used up on its way back. */
  std::atomic<Bytes*> inbox{nullptr}, outbox{nullptr};
  double tempo = 0;

  explicit Plugin(const clap_host_t* h) : host(h) {
    const size_t n = info().params.size();
    values.reset(new std::atomic<double>[n]);
    set.reset(new std::atomic<bool>[n]);
    for (size_t i = 0; i < n; ++i) { values[i] = info().params[i].def; set[i] = false; }
    meters.reset(new std::atomic<float>[info().meters + 1]);
    for (int i = 0; i <= info().meters; ++i) meters[i] = 0.f;
    meterScratch.resize(info().meters + 1);
  }
  ~Plugin() { delete inbox.load(); delete outbox.load(); }
};
Plugin& self(const clap_plugin_t* p) { return *static_cast<Plugin*>(p->plugin_data); }

void store(Plugin& p, uint32_t id, double value) {
  const auto at = indexById().find(id);
  if (at == indexById().end()) return;
  p.values[at->second].store(value, std::memory_order_relaxed);
  p.set[at->second].store(true, std::memory_order_relaxed);
}

/** A CLAP event as the engine's; false if it has no use for it. */
bool convert(Plugin& p, const clap_event_header_t* h, Event& e) {
  if (h->space_id != CLAP_CORE_EVENT_SPACE_ID) return false;
  e = {};
  switch (h->type) {
    case CLAP_EVENT_NOTE_ON:
    case CLAP_EVENT_NOTE_OFF:
    case CLAP_EVENT_NOTE_CHOKE: {
      const auto* n = reinterpret_cast<const clap_event_note_t*>(h);
      e.noteId = n->note_id; e.port = n->port_index; e.channel = n->channel; e.key = n->key; e.value = n->velocity;
      if (h->type == CLAP_EVENT_NOTE_ON) e.type = NoteOn;
      else if (h->type == CLAP_EVENT_NOTE_CHOKE && n->note_id < 0 && n->key < 0) e.type = AllNotesOff;
      else e.type = NoteOff;
      return true;
    }
    case CLAP_EVENT_NOTE_EXPRESSION: {
      const auto* n = reinterpret_cast<const clap_event_note_expression_t*>(h);
      e.type = Expression;
      e.noteId = n->note_id; e.port = n->port_index; e.channel = n->channel; e.key = n->key;
      e.expressionId = n->expression_id; e.value = n->value;
      return true;
    }
    case CLAP_EVENT_PARAM_VALUE: {
      const auto* v = reinterpret_cast<const clap_event_param_value_t*>(h);
      store(p, v->param_id, v->value);
      e.type = ParamValue; e.noteId = -1; e.key = -1; e.paramId = v->param_id; e.value = v->value;
      return true;
    }
    case CLAP_EVENT_PARAM_MOD: {
      const auto* v = reinterpret_cast<const clap_event_param_mod_t*>(h);
      e.type = ParamMod;
      e.noteId = v->note_id; e.port = v->port_index; e.channel = v->channel; e.key = v->key;
      e.paramId = v->param_id; e.value = v->amount;
      return true;
    }
    case CLAP_EVENT_MIDI: {
      const auto* m = reinterpret_cast<const clap_event_midi_t*>(h);
      e.type = Midi1; e.noteId = -1; e.port = int16_t(m->port_index);
      e.paramId = m->data[0] | uint32_t(m->data[1] & 0x7f) << 8 | uint32_t(m->data[2] & 0x7f) << 16;
      return true;
    }
    default: return false;
  }
}

// ---- the plugin

bool CLAP_ABI init(const clap_plugin_t*) { return true; }
void CLAP_ABI destroy(const clap_plugin_t* p) { delete &self(p); }

bool CLAP_ABI activate(const clap_plugin_t* plugin, double sampleRate, uint32_t, uint32_t maxFrames) {
  Plugin& p = self(plugin);
  try {
    p.engine = make({sampleRate, p.options, p.blob});
    if (!p.engine) return false;
    std::vector<Event> events;
    for (size_t i = 0; i < info().params.size(); ++i) {
      if (!p.set[i]) continue;
      Event e{};
      e.type = ParamValue; e.noteId = -1; e.key = -1; e.paramId = info().params[i].id; e.value = p.values[i];
      events.push_back(e);
    }
    // Settled at its patch, and silent, before the first block a host hears.
    float left[32] = {}, right[32] = {};
    const float* in[4] = {left, right, left, right};
    float outLeft[32], outRight[32];
    for (size_t at = 0; at < events.size() || at == 0; at += 512)
      p.engine->process(in, outLeft, outRight, 32, events.data() + std::min(at, events.size()), uint32_t(std::min<size_t>(512, events.size() - std::min(at, events.size()))));
    p.engine->reset();
    p.spare.assign(maxFrames, 0.f);
    p.tempo = 0;
  } catch (...) {
    p.engine.reset();
    return false;
  }
  return true;
}
void CLAP_ABI deactivate(const clap_plugin_t* p) { self(p).engine.reset(); }
bool CLAP_ABI start(const clap_plugin_t*) { return true; }
void CLAP_ABI stop(const clap_plugin_t*) {}
void CLAP_ABI reset(const clap_plugin_t* p) { if (self(p).engine) self(p).engine->reset(); }

clap_process_status CLAP_ABI process(const clap_plugin_t* plugin, const clap_process_t* process) {
  Plugin& p = self(plugin);
  const uint32_t frames = process->frames_count;
  if (!p.engine || process->audio_outputs_count < 1 || !process->audio_outputs[0].data32) return CLAP_PROCESS_ERROR;
  if (process->transport && (process->transport->flags & CLAP_TRANSPORT_HAS_TEMPO) && process->transport->tempo != p.tempo) {
    p.tempo = process->transport->tempo;
    p.engine->tempo(p.tempo);
  }
  if (!p.outbox.load(std::memory_order_acquire)) {
    if (Bytes* bytes = p.inbox.exchange(nullptr, std::memory_order_acq_rel)) {
      p.engine->message(bytes->data(), uint32_t(bytes->size()));
      p.outbox.store(bytes, std::memory_order_release);
    }
  }
  uint32_t count = 0;
  if (const auto* events = process->in_events) {
    const uint32_t size = events->size(events);
    for (uint32_t i = 0; i < size && count < kMaxEvents; ++i) {
      const auto* h = events->get(events, i);
      if (!h || !convert(p, h, p.events[count])) continue;
      p.events[count++].frame = frames ? std::min(h->time, frames - 1) : 0;
    }
  }
  if (!frames) return CLAP_PROCESS_CONTINUE;

  const float* in[4] = {};
  if (!info().instrument) {
    if (process->audio_inputs_count < 1 || !process->audio_inputs[0].data32) return CLAP_PROCESS_ERROR;
    const auto& main = process->audio_inputs[0];
    in[0] = main.data32[0];
    in[1] = main.channel_count > 1 ? main.data32[1] : in[0];
    const bool key = process->audio_inputs_count > 1 && process->audio_inputs[1].data32 && process->audio_inputs[1].channel_count > 0;
    in[2] = key ? process->audio_inputs[1].data32[0] : in[0];
    in[3] = key ? process->audio_inputs[1].data32[process->audio_inputs[1].channel_count > 1 ? 1 : 0] : in[1];
  }
  const auto& out = process->audio_outputs[0];
  float* left = out.data32[0];
  float* right = out.channel_count > 1 ? out.data32[1] : p.spare.data();
  p.engine->process(in, left, right, frames, p.events.get(), count);

  p.voices.store(p.engine->voices(), std::memory_order_relaxed);
  if (info().meters) {
    p.engine->meters(p.meterScratch.data());
    for (int i = 0; i < info().meters; ++i) p.meters[i].store(p.meterScratch[i], std::memory_order_relaxed);
  }
  return CLAP_PROCESS_CONTINUE;
}

// ---- ports

uint32_t CLAP_ABI audioCount(const clap_plugin_t*, bool input) { return !input ? 1 : info().instrument ? 0 : info().sidechain ? 2 : 1; }
bool CLAP_ABI audioGet(const clap_plugin_t* p, uint32_t index, bool input, clap_audio_port_info_t* out) {
  if (index >= audioCount(p, input)) return false;
  *out = {};
  out->id = (input ? 10 : 0) + index;
  snprintf(out->name, sizeof out->name, "%s", !input ? "Out" : index ? "Sidechain" : "In");
  out->flags = index ? 0 : CLAP_AUDIO_PORT_IS_MAIN;
  out->channel_count = 2;
  out->port_type = CLAP_PORT_STEREO;
  out->in_place_pair = CLAP_INVALID_ID;
  return true;
}
const clap_plugin_audio_ports_t kAudioPorts = {audioCount, audioGet};

uint32_t CLAP_ABI noteCount(const clap_plugin_t*, bool input) { return input && info().instrument; }
bool CLAP_ABI noteGet(const clap_plugin_t* p, uint32_t index, bool input, clap_note_port_info_t* out) {
  if (index >= noteCount(p, input)) return false;
  *out = {};
  out->supported_dialects = CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI | CLAP_NOTE_DIALECT_MIDI_MPE;
  out->preferred_dialect = CLAP_NOTE_DIALECT_CLAP;
  snprintf(out->name, sizeof out->name, "Notes");
  return true;
}
const clap_plugin_note_ports_t kNotePorts = {noteCount, noteGet};

// ---- parameters

uint32_t CLAP_ABI paramCount(const clap_plugin_t*) { return uint32_t(info().params.size()); }
bool CLAP_ABI paramInfo(const clap_plugin_t*, uint32_t index, clap_param_info_t* out) {
  if (index >= info().params.size()) return false;
  const Param& p = info().params[index];
  *out = {};
  out->id = p.id;
  out->flags = CLAP_PARAM_IS_AUTOMATABLE | (p.stepped ? CLAP_PARAM_IS_STEPPED : 0) |
    (p.perNote ? CLAP_PARAM_IS_MODULATABLE | CLAP_PARAM_IS_MODULATABLE_PER_NOTE_ID : 0);
  snprintf(out->name, sizeof out->name, "%s", p.name.c_str());
  out->min_value = p.min; out->max_value = p.max; out->default_value = p.def;
  return true;
}
bool CLAP_ABI paramValue(const clap_plugin_t* plugin, clap_id id, double* out) {
  const auto at = indexById().find(id);
  if (at == indexById().end()) return false;
  *out = self(plugin).values[at->second];
  return true;
}
bool CLAP_ABI valueToText(const clap_plugin_t*, clap_id, double value, char* out, uint32_t size) { snprintf(out, size, "%.6g", value); return true; }
bool CLAP_ABI textToValue(const clap_plugin_t*, clap_id, const char* text, double* out) {
  char* end;
  *out = strtod(text, &end);
  return end != text;
}
void CLAP_ABI flush(const clap_plugin_t* plugin, const clap_input_events_t* in, const clap_output_events_t*) {
  // An engine that runs takes them with one frame nobody hears.
  Plugin& p = self(plugin);
  const uint32_t size = in ? in->size(in) : 0;
  for (uint32_t i = 0; i < size; ++i) {
    Event e;
    if (!convert(p, in->get(in, i), e) || e.type != ParamValue || !p.engine) continue;
    float zero[1] = {}, left[1], right[1];
    const float* none[4] = {zero, zero, zero, zero};
    e.frame = 0;
    p.engine->process(none, left, right, 1, &e, 1);
  }
}
const clap_plugin_params_t kParams = {paramCount, paramInfo, paramValue, valueToText, textToValue, flush};

// ---- state

bool writeAll(const clap_ostream_t* stream, const void* bytes, size_t size) {
  const char* at = static_cast<const char*>(bytes);
  while (size) {
    const int64_t n = stream->write(stream, at, size);
    if (n <= 0) return false;
    at += n;
    size -= size_t(n);
  }
  return true;
}
bool CLAP_ABI save(const clap_plugin_t* plugin, const clap_ostream_t* stream) {
  Plugin& p = self(plugin);
  std::string text = kMagic;
  char line[128];
  for (const auto& [key, value] : p.options) { snprintf(line, sizeof line, "option %s %.17g\n", key.c_str(), value); text += line; }
  for (size_t i = 0; i < info().params.size(); ++i) {
    if (!p.set[i]) continue;
    snprintf(line, sizeof line, "param %u %.17g\n", info().params[i].id, p.values[i].load());
    text += line;
  }
  snprintf(line, sizeof line, "blob %zu\n", p.blob.size());
  text += line;
  return writeAll(stream, text.data(), text.size()) && writeAll(stream, p.blob.data(), p.blob.size());
}
bool CLAP_ABI load(const clap_plugin_t* plugin, const clap_istream_t* stream) {
  Plugin& p = self(plugin);
  Bytes bytes;
  uint8_t chunk[4096];
  for (;;) {
    const int64_t n = stream->read(stream, chunk, sizeof chunk);
    if (n < 0) return false;
    if (!n) break;
    bytes.insert(bytes.end(), chunk, chunk + n);
  }
  auto options = p.options;
  std::vector<std::pair<uint32_t, double>> params;
  const size_t magic = sizeof kMagic - 1;
  if (bytes.size() >= magic && !memcmp(bytes.data(), kMagic, magic)) {
    size_t at = magic;
    for (bool done = false; !done;) {
      const auto end = std::find(bytes.begin() + at, bytes.end(), '\n');
      if (end == bytes.end()) return false;
      const std::string line(bytes.begin() + at, end);
      at = size_t(end - bytes.begin()) + 1;
      char key[64];
      double value;
      unsigned id;
      size_t size;
      if (sscanf(line.c_str(), "option %63s %lf", key, &value) == 2) options[key] = value;
      else if (sscanf(line.c_str(), "param %u %lf", &id, &value) == 2) params.push_back({id, value});
      else if (sscanf(line.c_str(), "blob %zu", &size) == 1) {
        if (bytes.size() - at != size) return false;
        bytes.erase(bytes.begin(), bytes.begin() + at);
        done = true;
      } else return false;
    }
  }
  // An engine that runs keeps what it was built from: only a restart takes on a new state.
  if (p.engine) {
    if (p.host && p.host->request_restart) p.host->request_restart(p.host);
  }
  p.options = options;
  p.blob = std::move(bytes);
  for (size_t i = 0; i < info().params.size(); ++i) { p.values[i] = info().params[i].def; p.set[i] = false; }
  for (const auto& [id, value] : params) store(p, id, value);
  return true;
}
const clap_plugin_state_t kState = {save, load};

uint32_t CLAP_ABI latency(const clap_plugin_t* p) { return self(p).engine ? self(p).engine->latency() : 0; }
const clap_plugin_latency_t kLatency = {latency};

// ---- engine_ext.h

bool CLAP_ABI configure(const clap_plugin_t* p, const char* key, double value) {
  if (self(p).engine) return false;
  self(p).options[key] = value;
  return true;
}
uint32_t CLAP_ABI activeVoices(const clap_plugin_t* p) { return self(p).voices; }
uint32_t CLAP_ABI readMeters(const clap_plugin_t* p, float* out, uint32_t capacity) {
  for (uint32_t i = 0; i < std::min<uint32_t>(capacity, uint32_t(info().meters)); ++i) out[i] = self(p).meters[i];
  return uint32_t(info().meters);
}
bool CLAP_ABI message(const clap_plugin_t* plugin, const uint8_t* bytes, uint32_t size) {
  Plugin& p = self(plugin);
  p.blob.assign(bytes, bytes + size);
  delete p.outbox.exchange(nullptr, std::memory_order_acq_rel);
  if (p.engine) delete p.inbox.exchange(new Bytes(p.blob), std::memory_order_acq_rel);
  return true;
}
const avtools_plugin_engine_t kEngine = {configure, activeVoices, readMeters, message};

const void* CLAP_ABI extension(const clap_plugin_t*, const char* id) {
  if (!strcmp(id, CLAP_EXT_AUDIO_PORTS)) return &kAudioPorts;
  if (!strcmp(id, CLAP_EXT_NOTE_PORTS)) return &kNotePorts;
  if (!strcmp(id, CLAP_EXT_PARAMS)) return &kParams;
  if (!strcmp(id, CLAP_EXT_STATE)) return &kState;
  if (!strcmp(id, CLAP_EXT_LATENCY)) return &kLatency;
  if (!strcmp(id, AVTOOLS_EXT_ENGINE)) return &kEngine;
  return nullptr;
}
void CLAP_ABI onMainThread(const clap_plugin_t*) {}

// ---- factory and entry

const clap_plugin_descriptor_t* descriptor() {
  static const char* const instrument[] = {CLAP_PLUGIN_FEATURE_INSTRUMENT, CLAP_PLUGIN_FEATURE_STEREO, nullptr};
  static const char* const effect[] = {CLAP_PLUGIN_FEATURE_AUDIO_EFFECT, CLAP_PLUGIN_FEATURE_STEREO, nullptr};
  static const clap_plugin_descriptor_t it = {
    CLAP_VERSION, info().id.c_str(), info().name.c_str(), "avTools", "", "", "", "0.1.0", "", info().instrument ? instrument : effect};
  return &it;
}
uint32_t CLAP_ABI pluginCount(const clap_plugin_factory_t*) { return 1; }
const clap_plugin_descriptor_t* CLAP_ABI pluginAt(const clap_plugin_factory_t*, uint32_t index) { return index ? nullptr : descriptor(); }
const clap_plugin_t* CLAP_ABI create(const clap_plugin_factory_t*, const clap_host_t* host, const char* id) {
  if (strcmp(id, descriptor()->id)) return nullptr;
  auto* p = new Plugin(host);
  p->clap = {descriptor(), p, init, destroy, activate, deactivate, start, stop, reset, process, extension, onMainThread};
  return &p->clap;
}
const clap_plugin_factory_t kFactory = {pluginCount, pluginAt, create};

bool CLAP_ABI entryInit(const char*) { return true; }
void CLAP_ABI entryDeinit() {}
const void* CLAP_ABI entryFactory(const char* id) { return strcmp(id, CLAP_PLUGIN_FACTORY_ID) ? nullptr : &kFactory; }
}  // namespace

extern "C" CLAP_EXPORT const clap_plugin_entry_t clap_entry = {CLAP_VERSION, entryInit, entryDeinit, entryFactory};
