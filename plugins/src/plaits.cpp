#include "engine.hpp"
#include "plaits/browser/src/plaits_api.h"

namespace av {
static_assert(sizeof(Event) == sizeof(pl_event) && sizeof(Event) == 40);

struct Plaits final : Engine {
  pl_handle h;
  explicit Plaits(double sr) : h(pl_create(sr)) {}
  ~Plaits() override { pl_destroy(h); }
  void process(const float* const*, float* l, float* r, uint32_t n, const Event* e, uint32_t count) override {
    pl_process(h, n, l, r, reinterpret_cast<const pl_event*>(e), count);
  }
  void reset() override {
    Event off{};
    off.type = AllNotesOff;
    float l[1], r[1];
    process(nullptr, l, r, 1, &off, 1);
  }
  uint32_t voices() override { return pl_get_active_voice_count(h); }
};

Info describe() {
  Info info{"org.avtools.plaits", "Plaits", true};
  Plaits p(48000);
  for (uint32_t i = 0; i < pl_get_param_count(p.h); ++i) {
    pl_param_info it;
    if (pl_get_param_info(p.h, i, &it)) info.params.push_back({it.id, it.name, it.min_value, it.max_value, it.default_value, bool(it.flags & 1), bool(it.flags & 2)});
  }
  return info;
}
std::unique_ptr<Engine> make(const Setup& s) {
  auto p = std::make_unique<Plaits>(s.sampleRate);
  return p->h ? std::move(p) : nullptr;
}
}  // namespace av
