// The browser port's headless facade rather than the full plugin: it can be
// built with more than 64 voices, and wavetable changes behave as in the browser.
#include <clap/clap.h>

#include "engine.hpp"
#include "headless/headless_api.h"

namespace av {
static_assert(sizeof(Event) == sizeof(sx_event));

struct SixSines final : Engine {
  sx_handle h;
  SixSines(double sr, uint32_t voices) : h(sx_create_with_voices(sr, voices)) {}
  ~SixSines() override { sx_destroy(h); }
  void process(const float* const*, float* l, float* r, uint32_t n, const Event* e, uint32_t count) override {
    if (!sx_process(h, n, nullptr, nullptr, l, r, reinterpret_cast<const sx_event*>(e), count))
      for (uint32_t i = 0; i < n; ++i) l[i] = r[i] = 0.f;
  }
  void reset() override {
    Event off{};
    off.type = AllNotesOff;
    float l[32], r[32];
    process(nullptr, l, r, 32, &off, 1);
  }
  uint32_t voices() override { return sx_get_active_voice_count(h); }
};

Info describe() {
  Info info{"org.avtools.six-sines", "Six Sines (engine)", true};
  SixSines p(48000, 1);
  sx_param_info it;
  for (uint32_t i = 0; i < sx_get_param_count(p.h); ++i)
    if (sx_get_param_info(p.h, i, &it))
      info.params.push_back({it.id, it.name, it.min_value, it.max_value, it.default_value, bool(it.flags & CLAP_PARAM_IS_STEPPED), bool(it.flags & CLAP_PARAM_IS_MODULATABLE)});
  return info;
}
std::unique_ptr<Engine> make(const Setup& s) {
  const auto voices = s.options.find("voices");
  auto p = std::make_unique<SixSines>(s.sampleRate, voices == s.options.end() ? 0 : uint32_t(voices->second));
  if (!p->h || (!s.blob.empty() && !sx_load_preset_utf8(p->h, s.blob.data(), uint32_t(s.blob.size())))) return nullptr;
  return p;
}
}  // namespace av
