# Applied to the downloaded libpiper sources. Every replacement must match, so a
# Piper update that changes these places fails loudly instead of losing a patch.
#
#   cmake -DPIPER_SOURCE_DIR=<dir> -P patch_piper.cmake

function(patch file anchor replacement)
    set(path "${PIPER_SOURCE_DIR}/${file}")
    file(READ "${path}" content)
    string(FIND "${content}" "${replacement}" done)
    if (NOT done EQUAL -1)
        return()
    endif()
    string(FIND "${content}" "${anchor}" found)
    if (found EQUAL -1)
        message(FATAL_ERROR "${path}: '${anchor}' not found; update engine/cmake/patch_piper.cmake")
    endif()
    string(REPLACE "${anchor}" "${replacement}" content "${content}")
    file(WRITE "${path}" "${content}")
endfunction()

# Let the engine choose the execution provider and the number of threads.
patch(libpiper/src/piper.cpp
    "#include <espeak-ng/speak_lib.h>"
    "#include <espeak-ng/speak_lib.h>\n\nvoid pr_configure_session(Ort::SessionOptions & options);\nbool pr_has_split_model();\nbool pr_initialize_espeak(const char * data_path);")
patch(libpiper/src/piper.cpp
    "  synth->session_options.SetExecutionMode(ExecutionMode::ORT_SEQUENTIAL);"
    "  synth->session_options.SetExecutionMode(ORT_SEQUENTIAL);\n  pr_configure_session(synth->session_options);")

# The engine has its own sessions for a voice whose model is split.
patch(libpiper/src/piper.cpp
    "#if !defined(WIN32)\n  const auto *model_path_ort = model_path;"
    "  if (pr_has_split_model()) {\n    return synth;\n  }\n\n#if !defined(WIN32)\n  const auto *model_path_ort = model_path;")

# espeak-ng is global. Initializing it again frees phoneme data that is still in use:
# the next text sounds wrong or the process crashes.
patch(libpiper/src/piper.cpp
    "      espeak_Initialize(AUDIO_OUTPUT_SYNCHRONOUS, 0, final_espeak_data_path,\n                        0) < 0) {"
    "      !pr_initialize_espeak(final_espeak_data_path)) {")

# For the same reason, unloading one voice leaves espeak-ng to the others.
patch(libpiper/src/piper.cpp
    "    espeak_Terminate();"
    "    // espeak-ng stays initialized for the other voices.")

# libpiper is not the top-level project here.
patch(libpiper/CMakeLists.txt
    "\${CMAKE_SOURCE_DIR}/../setup.py"
    "\${CMAKE_CURRENT_SOURCE_DIR}/../setup.py")
