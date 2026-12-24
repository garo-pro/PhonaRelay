// Implementation of the PhonaRelay engine ABI. See include/pr_engine.h.

#include "pr_engine.h"

#include "piper.h"
#include "piper_impl.hpp"

#include <espeak-ng/speak_lib.h>
#include <onnxruntime_cxx_api.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <exception>
#include <future>
#include <memory>
#include <mutex>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

#ifdef _WIN32
#    ifndef NOMINMAX
#        define NOMINMAX
#    endif
#    include <dml_provider_factory.h>
#    include <dxgi.h>
#endif

// One half of a split model.
struct model_half {
    std::unique_ptr<Ort::Session> session;
    std::vector<std::string>      inputs;
    std::string                   output;
};

struct pr_voice {
    piper_synthesizer * synth   = nullptr;
    int                 threads = 1;
    // Set when the model is split; `synth` then only turns text into phoneme ids.
    model_half encoder;
    model_half decoder;
    // The decoder on one thread, to decode several windows side by side.
    model_half decoder_single;
    // The decoder on the graphics card, only with DirectML.
    model_half decoder_gpu;
    // The graphics card needs longer than the CPU for a sentence after a pause.
    bool gpu_starts_slowly = false;

    ~pr_voice() { piper_free(synth); }
};

namespace {

// How many latent frames around a window the decoder looks at. With them, audio decoded
// in windows is the same as audio decoded at once (see STREAM_CONTEXT_FRAMES in piper.cpp).
constexpr int64_t CONTEXT_FRAMES = 12;
// The first window for a listener: about a third of a second at 22050 Hz.
constexpr int64_t FIRST_FRAMES = 32;
// Up to here, one window on all threads is faster than several side by side.
constexpr int64_t WHOLE_FRAMES = 192;
// Bounds the memory one window takes, and for a listener how long the next one takes.
constexpr int64_t MAX_WINDOW_FRAMES        = 256;
constexpr int64_t MAX_STREAM_WINDOW_FRAMES = 128;
constexpr int64_t MAX_GPU_WINDOW_FRAMES    = 1024;
// When the graphics card starts slowly, the CPU speaks this many sentences of a text and
// leaves the others to the card.
constexpr int CPU_SENTENCES = 3;

struct session_config {
    bool directml = false;
    int  device   = 0;
    int  threads  = 1;
    bool split    = false;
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

void append_directml(Ort::SessionOptions & options, int device) {
#ifdef _WIN32
    const OrtDmlApi * dml = nullptr;
    Ort::ThrowOnError(
        Ort::GetApi().GetExecutionProviderApi("DML", ORT_API_VERSION, reinterpret_cast<const void **>(&dml)));
    Ort::ThrowOnError(dml->SessionOptionsAppendExecutionProvider_DML(options, device));
#else
    (void) options;
    (void) device;
#endif
}

model_half load_half(const void * data, int64_t len, int threads, bool directml, int device) {
    static Ort::Env     env{ORT_LOGGING_LEVEL_ERROR, "pr_engine"};
    Ort::SessionOptions options;
    options.DisableMemPattern();
    options.SetExecutionMode(ORT_SEQUENTIAL);
    options.SetGraphOptimizationLevel(ORT_ENABLE_BASIC);
    options.SetInterOpNumThreads(1);
    options.SetIntraOpNumThreads(std::max(1, threads));
    // The threads of one session must not spin while those of another one work.
    options.AddConfigEntry("session.force_spinning_stop", "1");
    if (directml) {
        append_directml(options, device);
    }
    model_half half;
    half.session = std::make_unique<Ort::Session>(env, data, static_cast<size_t>(len), options);
    Ort::AllocatorWithDefaultOptions allocator;
    for (size_t i = 0; i < half.session->GetInputCount(); ++i) {
        half.inputs.emplace_back(half.session->GetInputNameAllocated(i, allocator).get());
    }
    half.output = half.session->GetOutputNameAllocated(0, allocator).get();
    return half;
}

Ort::Value run_half(const model_half & half, const std::vector<Ort::Value> & inputs) {
    std::vector<const char *> names;
    for (size_t i = 0; i < inputs.size(); ++i) {
        names.push_back(half.inputs[i].c_str());
    }
    const char * output  = half.output.c_str();
    auto         outputs = half.session->Run(
        Ort::RunOptions{nullptr}, names.data(), inputs.data(), inputs.size(), &output, 1);
    return std::move(outputs.front());
}

template <typename T> Ort::Value tensor_of(std::vector<T> & data, const std::vector<int64_t> & shape) {
    static const auto memory = Ort::MemoryInfo::CreateCpu(OrtDeviceAllocator, OrtMemTypeDefault);
    return Ort::Value::CreateTensor<T>(memory, data.data(), data.size(), shape.data(), shape.size());
}

// The latent frames of one sentence, channel by channel.
struct latent {
    Ort::Value                value{nullptr};
    ONNXTensorElementDataType type     = ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT;
    int64_t                   channels = 0;
    int64_t                   frames   = 0;
};

latent encode_sentence(const pr_voice & voice, const std::vector<PhonemeId> & ids) {
    const piper_synthesizer & synth = *voice.synth;
    std::vector<int64_t>      input(ids.begin(), ids.end());
    std::vector<int64_t>      length{static_cast<int64_t>(input.size())};
    std::vector<float>        scales{synth.noise_scale, synth.length_scale, synth.noise_w_scale};
    std::vector<int64_t>      speaker{static_cast<int64_t>(synth.speaker_id)};
    std::vector<Ort::Value>   inputs;
    // The halves keep the order of the voice's inputs.
    inputs.push_back(tensor_of(input, {1, length[0]}));
    inputs.push_back(tensor_of(length, {1}));
    inputs.push_back(tensor_of(scales, {3}));
    if (voice.encoder.inputs.size() > 3) {
        inputs.push_back(tensor_of(speaker, {1}));
    }
    latent z;
    z.value         = run_half(voice.encoder, inputs);
    const auto info = z.value.GetTensorTypeAndShapeInfo();
    const auto dims = info.GetShape();
    z.type          = info.GetElementType();
    if (dims.size() != 3 || dims[0] != 1) {
        throw std::runtime_error("the voice's encoder has an unexpected result");
    }
    z.channels = dims[1];
    z.frames   = dims[2];
    return z;
}

// Copies frames [begin, end) of every channel.
template <typename T> std::vector<T> cut(const latent & z, int64_t begin, int64_t end) {
    const T *      data  = z.value.GetTensorData<T>();
    const int64_t  width = end - begin;
    std::vector<T> out(static_cast<size_t>(z.channels * width));
    for (int64_t c = 0; c < z.channels; ++c) {
        std::copy_n(data + c * z.frames + begin, width, out.data() + c * width);
    }
    return out;
}

// The audio of the frames [begin, end).
std::vector<int16_t> decode_window(
    const pr_voice & voice, const model_half & decoder, const latent & z, int64_t begin, int64_t end) {
    const int64_t        from = std::max<int64_t>(0, begin - CONTEXT_FRAMES);
    const int64_t        to   = std::min(z.frames, end + CONTEXT_FRAMES);
    const bool           half = z.type == ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT16;
    std::vector<float>   window;
    std::vector<Ort::Float16_t> window16;
    std::vector<int64_t> speaker{static_cast<int64_t>(voice.synth->speaker_id)};
    std::vector<Ort::Value> inputs;
    if (half) {
        window16 = cut<Ort::Float16_t>(z, from, to);
        inputs.push_back(tensor_of(window16, {1, z.channels, to - from}));
    } else {
        window = cut<float>(z, from, to);
        inputs.push_back(tensor_of(window, {1, z.channels, to - from}));
    }
    if (decoder.inputs.size() > 1) {
        inputs.push_back(tensor_of(speaker, {1}));
    }
    const Ort::Value audio = run_half(decoder, inputs);
    const auto       info  = audio.GetTensorTypeAndShapeInfo();
    const int64_t    count = static_cast<int64_t>(info.GetElementCount());
    const int64_t    hop   = count / (to - from);
    const int64_t    skip  = (begin - from) * hop;

    std::vector<int16_t> pcm(static_cast<size_t>((end - begin) * hop));
    if (info.GetElementType() == ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT16) {
        const auto * data = audio.GetTensorData<Ort::Float16_t>() + skip;
        std::transform(data, data + pcm.size(), pcm.begin(), [](Ort::Float16_t v) { return to_pcm(v.ToFloat()); });
    } else {
        const float * data = audio.GetTensorData<float>() + skip;
        std::transform(data, data + pcm.size(), pcm.begin(), to_pcm);
    }
    return pcm;
}

// Decodes [begin, z.frames) in windows side by side, one thread each, and passes the
// audio on in order. Unlike the decoder's own threads this scales with the cores.
template <typename Emit, typename Aborted>
void decode_parallel(
    const pr_voice & voice, const latent & z, int64_t begin, int64_t max_window, const Emit & emit, const Aborted & aborted) {
    const int64_t rest    = z.frames - begin;
    const int64_t windows = std::max<int64_t>(voice.threads, (rest + max_window - 1) / max_window);

    std::vector<std::vector<int16_t>> done(static_cast<size_t>(windows));
    std::vector<char>                 ready(static_cast<size_t>(windows), 0);
    std::exception_ptr                error;
    std::mutex                        mutex;
    std::condition_variable           changed;
    std::atomic<int64_t>              next{0};
    std::atomic<bool>                 stop{false};

    const auto work = [&] {
        for (int64_t i = next++; i < windows && !stop && !aborted(); i = next++) {
            try {
                auto pcm = decode_window(
                    voice, voice.decoder_single, z, begin + rest * i / windows, begin + rest * (i + 1) / windows);
                const std::lock_guard<std::mutex> lock(mutex);
                done[static_cast<size_t>(i)]  = std::move(pcm);
                ready[static_cast<size_t>(i)] = 1;
            } catch (...) {
                const std::lock_guard<std::mutex> lock(mutex);
                error = std::current_exception();
                stop  = true;
            }
            changed.notify_one();
        }
        // Wakes the caller too when an abort left windows undone.
        const std::lock_guard<std::mutex> lock(mutex);
        changed.notify_one();
    };

    struct joiner {
        std::vector<std::thread> threads;
        std::atomic<bool> &      stop;
        ~joiner() {
            stop = true;
            for (auto & thread : threads) {
                thread.join();
            }
        }
    } workers{{}, stop};
    for (int64_t i = 0; i < std::min<int64_t>(voice.threads, windows); ++i) {
        workers.threads.emplace_back(work);
    }
    for (size_t i = 0; i < done.size(); ++i) {
        std::vector<int16_t> pcm;
        {
            std::unique_lock<std::mutex> lock(mutex);
            changed.wait(lock, [&] { return ready[i] != 0 || error || aborted(); });
            if (error) {
                std::rethrow_exception(error);
            }
            if (ready[i] == 0) {
                return;
            }
            pcm = std::move(done[i]);
        }
        emit(pcm);
    }
}

// Decodes everything from `position` on, wherever the voice is to be spoken.
template <typename Emit, typename Aborted>
void decode_rest(
    const pr_voice & voice, const latent & z, int64_t position, bool gpu, bool stream, const Emit & emit, const Aborted & aborted) {
    if (!gpu && voice.threads > 1 && z.frames - position > WHOLE_FRAMES) {
        decode_parallel(voice, z, position, stream ? MAX_STREAM_WINDOW_FRAMES : MAX_WINDOW_FRAMES, emit, aborted);
        return;
    }
    while (position < z.frames && !aborted()) {
        const int64_t end = std::min(z.frames, position + (gpu ? MAX_GPU_WINDOW_FRAMES : MAX_WINDOW_FRAMES));
        emit(decode_window(voice, gpu ? voice.decoder_gpu : voice.decoder, z, position, end));
        position = end;
    }
}

// Whether to begin a text on the CPU although there is a graphics card. Cards save energy
// while they have nothing to do. Depending on how deeply they sleep, the same sentence
// takes 10 or 100 ms, while a CPU needs about 45 ms for it with a "medium" voice, every
// time. So the card only gets the first sentences of voices that are hard work for the CPU.
bool gpu_starts_slowly(const pr_voice & voice) {
    Ort::AllocatorWithDefaultOptions allocator;
    const auto input = voice.decoder.session->GetInputTypeInfo(0);
    const auto info  = input.GetTensorTypeAndShapeInfo();
    const auto milliseconds = [&](bool gpu, int64_t frames) {
        latent z;
        z.type     = info.GetElementType();
        z.channels = info.GetShape()[1];
        z.frames   = frames;
        const std::vector<int64_t> shape{1, z.channels, z.frames};
        z.value = Ort::Value::CreateTensor(allocator, shape.data(), shape.size(), z.type);
        std::memset(z.value.GetTensorMutableRawData(), 0, z.value.GetTensorSizeInBytes());
        const auto started = std::chrono::steady_clock::now();
        decode_rest(voice, z, 0, gpu, false, [](const std::vector<int16_t> &) {}, [] { return false; });
        return std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - started).count();
    };
    // About four seconds of audio, measured after a round to warm up. Every sentence has
    // another length, which costs a card extra, so every round has one too.
    milliseconds(true, 350);
    milliseconds(false, 350);
    const double cpu = std::min(milliseconds(false, 370), milliseconds(false, 390));
    if (cpu < 100) {
        return true;
    }
    double gpu = 0;
    for (int64_t frames = 370; frames <= 410; frames += 20) {
        std::this_thread::sleep_for(std::chrono::milliseconds(500));
        gpu = std::max(gpu, milliseconds(true, frames));
    }
    return gpu > cpu;
}

// Speaks the queued sentences with the split model. Returns false when aborted.
// While one sentence is decoded, the next one is already encoded: the encoder does not use
// all cores, and with a graphics card the CPU would have nothing to do meanwhile.
template <typename Emit, typename Aborted>
bool speak_split(const pr_voice & voice, bool stream, const Emit & emit, const Aborted & aborted) {
    auto & queue = voice.synth->phoneme_id_queue;
    const bool has_gpu = voice.decoder_gpu.session != nullptr;
    std::future<latent> next; // waits for its thread when it goes out of scope
    const auto encode_next = [&] {
        if (voice.threads > 1 && !queue.empty() && !aborted()) {
            next = std::async(std::launch::async, [&voice, ids = std::move(queue.front().second)] {
                return encode_sentence(voice, ids);
            });
            queue.pop();
        }
    };
    for (int sentence = 0; next.valid() || !queue.empty(); ++sentence) {
        if (aborted()) {
            return false;
        }
        latent z;
        if (next.valid()) {
            z = next.get();
        } else {
            z = encode_sentence(voice, queue.front().second);
            queue.pop();
        }
        bool         start = true;
        const auto   piece = [&](const std::vector<int16_t> & pcm) {
            emit(pcm, start);
            start = false;
        };
        const bool gpu      = has_gpu && (!voice.gpu_starts_slowly || sentence >= CPU_SENTENCES);
        int64_t    position = 0;
        if (stream && z.frames > FIRST_FRAMES + CONTEXT_FRAMES) {
            piece(decode_window(voice, gpu ? voice.decoder_gpu : voice.decoder, z, 0, FIRST_FRAMES));
            position = FIRST_FRAMES;
        }
        // Not earlier: the first audio for a listener gets all cores.
        encode_next();
        decode_rest(voice, z, position, gpu, stream, piece, aborted);
    }
    return !aborted();
}

} // namespace

// Called from piper.cpp (see cmake/patch_piper.cmake) before it creates a session.
void pr_configure_session(Ort::SessionOptions & options) {
    options.SetIntraOpNumThreads(std::max(1, g_session_config.threads));
    // Without it, the system hands out and takes back the memory of every operation.
    options.EnableCpuMemArena();
    if (g_session_config.directml) {
        append_directml(options, g_session_config.device);
    }
}

// Also called from piper.cpp: whether to leave the model to load_half.
bool pr_has_split_model() {
    return g_session_config.split;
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
    const void * encoder,
    int64_t      encoder_len,
    const void * decoder,
    int64_t      decoder_len,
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
        const bool directml = name == "directml";
        const bool split    = encoder != nullptr && decoder != nullptr;
        g_session_config    = {directml, device, threads, split};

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
        voice->threads = std::max(1, threads);
        if (split) {
            // The encoder's shapes depend on its values. A GPU has to wait for the CPU at
            // every step of it and takes several times as long as the CPU alone.
            voice->encoder = load_half(encoder, encoder_len, threads, false, 0);
            voice->decoder = load_half(decoder, decoder_len, threads, false, 0);
            if (threads > 1) {
                voice->decoder_single = load_half(decoder, decoder_len, 1, false, 0);
            }
            if (directml) {
                voice->decoder_gpu       = load_half(decoder, decoder_len, 1, true, device);
                voice->gpu_starts_slowly = gpu_starts_slowly(*voice);
            }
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
        const auto aborted = [&] { return abort_flag != nullptr && *abort_flag != 0; };
        if (voice->encoder.session != nullptr) {
            const int32_t rate = voice->synth->sample_rate;
            const auto    emit = [&](const std::vector<int16_t> & pcm, bool sentence_start) {
                callback(user_data, pcm.data(), static_cast<int64_t>(pcm.size()), rate, sentence_start ? 1 : 0);
            };
            if (!speak_split(*voice, options->stream != 0, emit, aborted)) {
                write_error(err, err_len, "aborted");
                return 2;
            }
            return 0;
        }
        std::vector<int16_t> pcm;
        for (;;) {
            if (aborted()) {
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
                callback(user_data, pcm.data(), static_cast<int64_t>(pcm.size()), chunk.sample_rate, 1);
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
