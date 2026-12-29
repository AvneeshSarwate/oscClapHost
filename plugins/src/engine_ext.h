/* What these plugins offer a host beyond CLAP: plugin->get_extension(AVTOOLS_EXT_ENGINE). */
#pragma once
#include <clap/clap.h>
#ifdef __cplusplus
extern "C" {
#endif

#define AVTOOLS_EXT_ENGINE "org.avtools.engine/1"

typedef struct avtools_plugin_engine {
  /* [main-thread & !active] Build options: "voices" (Six Sines), "seed" (LXR, effects). */
  bool(CLAP_ABI *configure)(const clap_plugin_t *, const char *key, double value);
  /* [thread-safe] Voices sounding as of the last block. */
  uint32_t(CLAP_ABI *active_voices)(const clap_plugin_t *);
  /* [thread-safe] The effect's meters as of the last block; returns how many there are. */
  uint32_t(CLAP_ABI *meters)(const clap_plugin_t *, float *out, uint32_t capacity);
  /* [main-thread] Structured state (an effect's encodeData bytes), taken up at the next block. */
  bool(CLAP_ABI *message)(const clap_plugin_t *, const uint8_t *bytes, uint32_t size);
} avtools_plugin_engine_t;

#ifdef __cplusplus
}
#endif
