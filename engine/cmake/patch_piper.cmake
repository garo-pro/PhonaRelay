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
    "#include <espeak-ng/speak_lib.h>\n\nvoid pr_configure_session(Ort::SessionOptions & options);")
patch(libpiper/src/piper.cpp
    "  synth->session_options.SetExecutionMode(ExecutionMode::ORT_SEQUENTIAL);"
    "  synth->session_options.SetExecutionMode(ORT_SEQUENTIAL);\n  pr_configure_session(synth->session_options);")

# espeak-ng is global. Unloading one voice must not break the other loaded voices.
patch(libpiper/src/piper.cpp
    "    espeak_Terminate();"
    "    // espeak-ng stays initialized for the other voices.")

# libpiper is not the top-level project here.
patch(libpiper/CMakeLists.txt
    "\${CMAKE_SOURCE_DIR}/../setup.py"
    "\${CMAKE_CURRENT_SOURCE_DIR}/../setup.py")
