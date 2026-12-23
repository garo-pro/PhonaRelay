// Implementation of the PhonaRelay engine ABI. See include/pr_engine.h.

#include "pr_engine.h"

#include "piper.h"

#include <espeak-ng/speak_lib.h>
#include <onnxruntime_cxx_api.h>

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <exception>
#include <memory>
#include <string>
#include <vector>

#ifdef _WIN32
#    ifndef NOMINMAX
#        define NOMINMAX
#    endif
#    include <dml_provider_factory.h>
#    include <dxgi.h>
#endif

struct pr_voice {
    piper_synthesizer * synth = nullptr;

    ~pr_voice() { piper_free(synth); }
};

namespace {

struct session_config {
    bool directml = false;
    int  device   = 0;
    int  threads  = 1;
};

// Read by pr_configure_session while piper_create_with_options runs on the same thread.
thread_local session_config g_session_config;

void write_error(char * err, int err_len, const std::string & message) {
    if (err == nullptr || err_len <= 0) {
        return;
    }
    const size_t n = std::min(message.size(), static_cast<size_t>(err_len - 1));
    std::memcpy(err, message.data(), n);
    err[n] = '\0';
}

#ifdef _WIN32
std::string json_escape(const std::string & s) {
    std::string out;
    for (const char ch : s) {
        const unsigned char c = static_cast<unsigned char>(ch);
        if (c == '"' || c == '\\') {
            out += '\\';
            out += ch;
        } else if (c < 0x20) {
            char tmp[8];
            std::snprintf(tmp, sizeof(tmp), "\\u%04x", c);
            out += tmp;
        } else {
            out += ch;
        }
    }
    return out;
}

std::string to_utf8(const wchar_t * text) {
    const int needed = WideCharToMultiByte(CP_UTF8, 0, text, -1, nullptr, 0, nullptr, nullptr);
    if (needed <= 1) {
        return {};
    }
    std::string out(static_cast<size_t>(needed), '\0');
    WideCharToMultiByte(CP_UTF8, 0, text, -1, out.data(), needed, nullptr, nullptr);
    out.resize(static_cast<size_t>(needed) - 1);
    return out;
}

// DXGI adapters in the order onnxruntime numbers them.
std::string list_adapters() {
    std::string     json    = "[";
    IDXGIFactory1 * factory = nullptr;
    if (SUCCEEDED(CreateDXGIFactory1(__uuidof(IDXGIFactory1), reinterpret_cast<void **>(&factory)))) {
        IDXGIAdapter1 * adapter = nullptr;
        for (UINT i = 0; factory->EnumAdapters1(i, &adapter) == S_OK; ++i) {
            DXGI_ADAPTER_DESC1 desc{};
            const bool         known = SUCCEEDED(adapter->GetDesc1(&desc));
            adapter->Release();
            if (!known || (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0) {
                continue;
            }
            // Integrated GPUs only reserve a small slice of the main memory.
            const bool               integrated = desc.DedicatedVideoMemory < (512ULL << 20);
            const unsigned long long memory =
                integrated ? desc.SharedSystemMemory : desc.DedicatedVideoMemory;
            if (json.size() > 1) {
                json += ',';
            }
            json += "{\"index\":" + std::to_string(i) + ",\"name\":\"" + json_escape(to_utf8(desc.Description)) +
                    "\",\"integrated\":" + (integrated ? "true" : "false") +
                    ",\"memory_total\":" + std::to_string(memory) + "}";
        }
        factory->Release();
    }
    return json + "]";
}
#endif

int16_t to_pcm(float sample) {
    const float scaled = std::clamp(sample, -1.0f, 1.0f) * 32767.0f;
    return static_cast<int16_t>(std::lrintf(scaled));
}

} // namespace

// Called from piper.cpp (see cmake/patch_piper.cmake) before it creates a session.
void pr_configure_session(Ort::SessionOptions & options) {
    options.SetIntraOpNumThreads(std::max(1, g_session_config.threads));
#ifdef _WIN32
    if (g_session_config.directml) {
        const OrtDmlApi * dml = nullptr;
        Ort::ThrowOnError(Ort::GetApi().GetExecutionProviderApi(
            "DML", ORT_API_VERSION, reinterpret_cast<const void **>(&dml)));
        Ort::ThrowOnError(dml->SessionOptionsAppendExecutionProvider_DML(options, g_session_config.device));
    }
#endif
}

// Called from piper.cpp for every voice, but espeak-ng is only initialized once.
bool pr_initialize_espeak(const char * data_path) {
    static bool ready = false;
    if (!ready) {
        ready = espeak_Initialize(AUDIO_OUTPUT_SYNCHRONOUS, 0, data_path, 0) >= 0;
    }
    return ready;
}

extern "C" {

int pr_engine_abi_version(void) {
    return PR_ENGINE_ABI_VERSION;
}

const char * pr_engine_piper_version(void) {
    return piper_version();
}

int pr_engine_list_devices(char * buf, int buf_len) {
#ifdef _WIN32
    const std::string json = list_adapters();
#else
    const std::string json = "[]";
#endif
    write_error(buf, buf_len, json);
    return static_cast<int>(json.size());
}

pr_voice * pr_engine_load_voice(
    const char * model_path,
    const char * config_path,
    const char * espeak_data_path,
    const char * backend,
    int          device,
    int          threads,
    char *       err,
    int          err_len) {
    try {
        const std::string name = backend == nullptr ? "cpu" : backend;
#ifdef _WIN32
        const bool known = name == "cpu" || name == "directml";
#else
        const bool known = name == "cpu";
#endif
        if (!known) {
            write_error(err, err_len, "this build has no backend named " + name);
            return nullptr;
        }
        g_session_config = {name == "directml", device, threads};

        piper_create_options options;
        piper_init_create_options(&options);
        options.model_path       = model_path;
        options.config_path      = config_path;
        options.espeak_data_path = espeak_data_path;

        auto voice   = std::make_unique<pr_voice>();
        voice->synth = piper_create_with_options(&options);
        if (voice->synth == nullptr) {
            write_error(err, err_len, "Piper could not load the voice (is espeak-ng-data installed?)");
            return nullptr;
        }
        return voice.release();
    } catch (const std::exception & e) {
        write_error(err, err_len, e.what());
    } catch (...) {
        write_error(err, err_len, "unknown error while loading the voice");
    }
    return nullptr;
}

int pr_engine_speak(
    pr_voice *                voice,
    const char *              text,
    const pr_speak_options *  options,
    pr_audio_callback         callback,
    void *                    user_data,
    const volatile int32_t *  abort_flag,
    char *                    err,
    int                       err_len) {
    if (voice == nullptr || text == nullptr || options == nullptr || callback == nullptr) {
        write_error(err, err_len, "missing argument");
        return 1;
    }
    try {
        piper_synthesize_options piper_options = piper_default_synthesize_options(voice->synth);
        piper_options.speaker_id = options->speaker;
        piper_options.length_scale *= options->length_scale;
        if (options->noise_scale >= 0.0f) {
            piper_options.noise_scale = options->noise_scale;
        }
        if (options->noise_w_scale >= 0.0f) {
            piper_options.noise_w_scale = options->noise_w_scale;
        }
        if (piper_synthesize_start(voice->synth, text, &piper_options) != PIPER_OK) {
            write_error(err, err_len, "Piper could not process the text");
            return 1;
        }
        std::vector<int16_t> pcm;
        for (;;) {
            if (abort_flag != nullptr && *abort_flag != 0) {
                write_error(err, err_len, "aborted");
                return 2;
            }
            piper_audio_chunk chunk{};
            const int         status = piper_synthesize_next(voice->synth, &chunk);
            if (status < 0) {
                write_error(err, err_len, "Piper failed to produce audio");
                return 1;
            }
            if (chunk.num_samples > 0) {
                pcm.resize(chunk.num_samples);
                std::transform(chunk.samples, chunk.samples + chunk.num_samples, pcm.begin(), to_pcm);
                callback(user_data, pcm.data(), static_cast<int64_t>(pcm.size()), chunk.sample_rate);
            }
            if (status == PIPER_DONE) {
                return 0;
            }
        }
    } catch (const std::exception & e) {
        write_error(err, err_len, e.what());
    } catch (...) {
        write_error(err, err_len, "unknown error while speaking");
    }
    return 1;
}

void pr_engine_free_voice(pr_voice * voice) {
    delete voice;
}

} // extern "C"
