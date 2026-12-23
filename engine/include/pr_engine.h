/*
 * PhonaRelay engine: a small, stable C ABI on top of libpiper.
 *
 * The Rust client never links against Piper directly. It loads this library at
 * runtime (dlopen / LoadLibrary), so the client executable starts even when the
 * native libraries are missing or broken, and so the struct layouts of libpiper
 * never leak into Rust code.
 *
 * All strings are UTF-8. espeak-ng keeps global state, so only one thread may
 * use the library at a time, even with several voices loaded.
 */
#ifndef PR_ENGINE_H
#define PR_ENGINE_H

#include <stdint.h>

#ifdef _WIN32
#    define PR_API __declspec(dllexport)
#else
#    define PR_API __attribute__((visibility("default")))
#endif

#ifdef __cplusplus
extern "C" {
#endif

/* Bumped whenever a signature or struct in this header changes. */
#define PR_ENGINE_ABI_VERSION 2

typedef struct pr_voice pr_voice;

typedef struct pr_speak_options {
    /* Speaker number, ignored by voices with one speaker. */
    int32_t speaker;
    /* Factor on the voice's own pace: 0.5 is twice as fast. */
    float length_scale;
    /* Negative values mean the voice's default. */
    float noise_scale;
    float noise_w_scale;
    /* Not 0: somebody listens while the text is spoken, so the start of a sentence
     * comes first, even if the whole sentence then takes slightly longer. */
    int32_t stream;
} pr_speak_options;

/*
 * Called for every finished piece of audio with 16-bit mono samples, in order.
 * `sentence_start` is 1 for the first piece of a sentence and 0 for the others.
 */
typedef void (*pr_audio_callback)(
    void * user_data, const int16_t * samples, int64_t n_samples, int32_t sample_rate, int32_t sentence_start);

PR_API int pr_engine_abi_version(void);

/* Version string of the bundled Piper. */
PR_API const char * pr_engine_piper_version(void);

/*
 * Writes a JSON array describing the GPUs that DirectML can use into `buf`
 * (always empty except on Windows):
 * [{"index":0,"name":"...","integrated":false,"memory_total":123}]
 * Returns the number of bytes needed (excluding the terminator). If the result is
 * >= buf_len the output was truncated.
 */
PR_API int pr_engine_list_devices(char * buf, int buf_len);

/*
 * Loads a voice. `backend` is "cpu" or "directml"; `device` is an index from
 * pr_engine_list_devices and only used by DirectML. `threads` applies to the CPU.
 * Returns NULL on failure and writes a message into `err`.
 *
 * `encoder` and `decoder` are the two halves of the model as ONNX files in memory:
 * phoneme ids to latent frames, and latent frames to audio. With them the voice
 * speaks much faster and in pieces, and the model file is not read. Both may be
 * NULL; then every sentence comes in one piece from the whole model.
 */
PR_API pr_voice * pr_engine_load_voice(
    const char * model_path,
    const char * config_path,
    const char * espeak_data_path,
    const void * encoder,
    int64_t      encoder_len,
    const void * decoder,
    int64_t      decoder_len,
    const char * backend,
    int          device,
    int          threads,
    char *       err,
    int          err_len);

/*
 * Speaks `text`. When `abort_flag` points to a non-zero value the run stops
 * before the next piece of audio and fails. Returns 0 on success.
 */
PR_API int pr_engine_speak(
    pr_voice *                voice,
    const char *              text,
    const pr_speak_options *  options,
    pr_audio_callback         callback,
    void *                    user_data,
    const volatile int32_t *  abort_flag,
    char *                    err,
    int                       err_len);

PR_API void pr_engine_free_voice(pr_voice * voice);

#ifdef __cplusplus
}
#endif

#endif /* PR_ENGINE_H */
