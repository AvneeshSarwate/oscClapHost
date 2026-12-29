// An fx-kit effect (fx_api.hpp's C functions) as an engine. fx_info.hpp is made by build.mjs from its def.js.
#include <algorithm>
#include <cmath>
#include <cstring>
#include <random>

#include "engine.hpp"
#include "fx_info.hpp"

extern "C" {
void* fx_create(double);
void fx_destroy(void*);
float* fx_in(void*, int);
float* fx_out(void*, int);
void fx_set(void*, int, double);
void fx_set_done(void*);
void fx_process(void*, int);
void fx_reset(void*);
void fx_tempo(void*, double);
void fx_seed(void*, uint32_t);
int fx_latency(void*);
float* fx_meters(void*);
uint8_t* fx_bytes(void*, int);
void fx_message(void*, int);
}

namespace av {
constexpr uint32_t kBlock = 128;

struct Fx final : Engine {
  void* h;
  explicit Fx(double sr) : h(fx_create(sr)) { fx_bytes(h, 1 << 17); /* so that messages do not allocate */ }
  ~Fx() override { fx_destroy(h); }
  void process(const float* const* in, float* l, float* r, uint32_t n, const Event* e, uint32_t count) override {
    uint32_t next = 0;
    for (uint32_t at = 0; at < n; at += kBlock) {
      const uint32_t size = std::min(kBlock, n - at);
      bool set = false;
      for (; next < count && (e[next].frame < at + size || at + size == n); ++next)
        if (e[next].type == ParamValue) { fx_set(h, int(e[next].paramId), e[next].value); set = true; }
      if (set) fx_set_done(h);
      for (int c = 0; c < 4; ++c) std::memcpy(fx_in(h, c), in[c] + at, size * sizeof(float));
      fx_process(h, int(size));
      const float *left = fx_out(h, 0), *right = fx_out(h, 1);
      if (!std::isfinite(left[size - 1] + right[size - 1])) {
        // A blown-up filter never comes back by itself.
        fx_reset(h);
        std::fill_n(l + at, size, 0.f);
        std::fill_n(r + at, size, 0.f);
        continue;
      }
      std::memcpy(l + at, left, size * sizeof(float));
      std::memcpy(r + at, right, size * sizeof(float));
    }
  }
  void reset() override { fx_reset(h); }
  void tempo(double bpm) override { fx_tempo(h, bpm); }
  void meters(float* out) override { std::memcpy(out, fx_meters(h), FX_METERS * sizeof(float)); }
  uint32_t latency() override { return uint32_t(std::max(0, fx_latency(h))); }
  void message(const uint8_t* bytes, uint32_t size) override {
    std::memcpy(fx_bytes(h, int(size)), bytes, size);
    fx_message(h, int(size));
  }
};

Info describe() {
  Info info{FX_ID, FX_TITLE, false};
  info.sidechain = FX_SIDECHAIN;
  info.meters = FX_METERS;
  uint32_t id = 0;
  for (const auto& p : fxParams) info.params.push_back({id++, p.name, p.min, p.max, p.def, p.stepped, false});
  return info;
}
std::unique_ptr<Engine> make(const Setup& s) {
  auto fx = std::make_unique<Fx>(s.sampleRate);
  const auto seed = s.options.find("seed");
  fx_seed(fx->h, seed == s.options.end() ? std::random_device{}() : uint32_t(seed->second));
  if (!s.blob.empty()) fx->message(s.blob.data(), uint32_t(s.blob.size()));
  return fx;
}
}  // namespace av
