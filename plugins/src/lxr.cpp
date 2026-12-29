#include <algorithm>
#include <cmath>
#include <random>

#include "engine.hpp"
#include "lxr_api.h"
#include "lxr_browser.hpp"

namespace av {
using namespace lxr_browser;
using maquina::ParamKind;

struct Lxr final : Engine {
  void* h;
  /** Frames it still counts as sounding, as its worklet has it. */
  static constexpr uint32_t holdFrames = 12 * 128;
  uint32_t hold = 0;
  Lxr(double sr, uint32_t seed) : h(lxrb_create(sr, seed)) {}
  ~Lxr() override { lxrb_destroy(h); }

  void apply(const Event& e, uint32_t offset) {
    const auto unit = [](double v) { return std::clamp(v, 0.0, 1.0); };
    if (e.type == NoteOn) lxrb_note_on(h, offset, uint32_t(std::clamp<int>(e.key, 0, 127)), uint32_t(std::max(1.0, std::round(127 * unit(e.value)))));
    else if (e.type == ParamValue) lxrb_set_param(h, e.paramId, float(e.value));
    else if (e.type == Midi1 && (e.paramId & 0xf0) == 0x90 && (e.paramId >> 16 & 0x7f)) lxrb_note_on(h, offset, e.paramId >> 8 & 0x7f, e.paramId >> 16 & 0x7f);
    // One-shot drums: nothing else means anything to them.
  }
  void process(const float* const*, float* l, float* r, uint32_t n, const Event* e, uint32_t count) override {
    uint32_t next = 0;
    float peak = 0;
    for (uint32_t at = 0; at < n;) {
      while (next < count && e[next].frame <= at) apply(e[next++], 0);
      uint32_t to = std::min(n, at + 128);
      if (next < count) to = std::min(to, e[next].frame);
      lxrb_process(h, l + at, r + at, to - at);
      peak = std::max(peak, lxrb_last_peak(h));
      at = to;
    }
    hold = peak > 5e-4f ? holdFrames : hold - std::min(hold, n);
  }
  uint32_t voices() override { return hold > 0; }
};

Info describe() {
  Info info{"org.avtools.lxr", "LXR Drums", true};
  info.params = {{kParamVoice, "Voice", 0, kNumVoiceTypes - 1, 0, true, false}, {kParamKeyTrack, "Key Track", 0, 1, 1, true, false},
    {kParamGain, "Gain", -24, 12, 0, true, false}, {kParamTempo, "Tempo", 20, 300, 120, false, false}};
  Lxr p(48000, 1);
  for (uint32_t v = 0; v < kNumVoiceTypes; ++v)
    for (uint32_t k = 0; k < voiceDef(v).numParams; ++k) {
      const auto& it = voiceDef(v).params[k];
      const uint32_t id = voiceParamId(v, k);
      const bool isInt = it.kind == ParamKind::Int || it.kind == ParamKind::Note;
      const double lo = isInt ? it.fwMin + it.offset : 0;
      const double hi = isInt ? it.fwMax + it.offset : it.numLabels ? it.numLabels - 1 : 1;
      info.params.push_back({id, std::string(voiceDef(v).name) + " " + it.name, lo, hi, lxrb_default_value(p.h, id), true, false});
    }
  return info;
}
std::unique_ptr<Engine> make(const Setup& s) {
  const auto seed = s.options.find("seed");
  return std::make_unique<Lxr>(s.sampleRate, seed == s.options.end() ? std::random_device{}() : uint32_t(seed->second));
}
}  // namespace av
