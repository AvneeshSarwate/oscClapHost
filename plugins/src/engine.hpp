// What an engine gives the CLAP shell (shell.cpp): its description and a class.
#pragma once
#include <cstdint>
#include <map>
#include <memory>
#include <string>
#include <vector>

namespace av {

// The layout of pl_event and sx_event.
struct Event {
  uint32_t frame, type;
  int32_t noteId;
  int16_t port, channel, key, reserved;
  uint32_t paramId;
  int32_t expressionId;
  double value;
};
enum : uint32_t { NoteOn = 1, NoteOff, Expression, ParamValue, ParamMod, AllNotesOff, Midi1 };

struct Param {
  uint32_t id;
  std::string name;
  double min, max, def;
  bool stepped, perNote;
};

struct Info {
  std::string id, name;
  bool instrument;
  bool sidechain = false;
  int meters = 0;
  std::vector<Param> params;
};

/** What an engine is built from. */
struct Setup {
  double sampleRate;
  std::map<std::string, double> options;
  /** A native preset, or structured state. */
  std::vector<uint8_t> blob;
};

struct Engine {
  virtual ~Engine() = default;
  /** Any number of frames; `events` sorted, each frame < n. in: main L R, sidechain L R (null for instruments). */
  virtual void process(const float* const* in, float* left, float* right, uint32_t n, const Event* events, uint32_t count) = 0;
  virtual void reset() {}
  virtual void tempo(double) {}
  virtual uint32_t voices() { return 0; }
  virtual void meters(float*) {}
  virtual uint32_t latency() { return 0; }
  /** Audio thread. */
  virtual void message(const uint8_t*, uint32_t) {}
};

/** Called once, off the audio thread. */
Info describe();
/** Null if it cannot be made (a preset that does not parse). */
std::unique_ptr<Engine> make(const Setup&);
}  // namespace av
