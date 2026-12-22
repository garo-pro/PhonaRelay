cmake_minimum_required(VERSION 3.28)
project(phonarelay_engine LANGUAGES C CXX)

# Builds pr_engine (a small C ABI) together with libpiper and espeak-ng as one
# shared library, next to Microsoft's prebuilt onnxruntime:
#
#   cmake -S engine -B build/engine -DCMAKE_BUILD_TYPE=Release
#   cmake --build build/engine --config Release
#   cmake --install build/engine --config Release --prefix dist/engine
#
# All runtime files end up in the install prefix ("bin" on Windows, "lib"
# elsewhere), next to the client executable. Windows gets the onnxruntime build
# with DirectML, which runs on every DirectX 12 GPU and uses the DirectML.dll of
# the operating system; everything else runs on the CPU.

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
if (NOT CMAKE_BUILD_TYPE AND NOT CMAKE_CONFIGURATION_TYPES)
    set(CMAKE_BUILD_TYPE Release)
endif()

set(PR_PIPER_COMMIT "d38c23a6bfcd8f35341a01f44136883a622402bd" CACHE STRING "piper1-gpl commit to build (v1.9.2)")
set(PR_ONNXRUNTIME_VERSION "1.24.4" CACHE STRING "onnxruntime version to download")
if (WIN32)
    set(PR_ONNXRUNTIME_PACKAGE microsoft.ml.onnxruntime.directml)
    set(PR_ONNXRUNTIME_SHA256 57e9f11b73437bef7a309496135d4c1f96b1a8e9ddba60013fa27bfc1d788681 CACHE STRING "")
else()
    set(PR_ONNXRUNTIME_PACKAGE microsoft.ml.onnxruntime)
    set(PR_ONNXRUNTIME_SHA256 4b978d5065b85e7004b6c6f60ca494bd978fbe6836cbf0a0b52d82b61ab99638 CACHE STRING "")
endif()

# Make the library find onnxruntime in its own directory.
set(CMAKE_BUILD_WITH_INSTALL_RPATH ON)
if (APPLE)
    set(CMAKE_INSTALL_RPATH "@loader_path")
else()
    set(CMAKE_INSTALL_RPATH "$ORIGIN")
endif()

# ---- onnxruntime ----

if (WIN32)
    set(rid win-x64)
elseif (APPLE)
    set(rid osx-arm64)
elseif (CMAKE_SYSTEM_PROCESSOR MATCHES "^(aarch64|arm64)$")
    set(rid linux-arm64)
else()
    set(rid linux-x64)
endif()

set(ort_name "${PR_ONNXRUNTIME_PACKAGE}.${PR_ONNXRUNTIME_VERSION}")
set(ort_archive "${CMAKE_BINARY_DIR}/${ort_name}.nupkg")
set(ort_package "${CMAKE_BINARY_DIR}/${ort_name}")
set(ONNXRUNTIME_DIR "${CMAKE_BINARY_DIR}/onnxruntime")
if (NOT EXISTS "${ONNXRUNTIME_DIR}/complete")
    file(DOWNLOAD
        "https://api.nuget.org/v3-flatcontainer/${PR_ONNXRUNTIME_PACKAGE}/${PR_ONNXRUNTIME_VERSION}/${ort_name}.nupkg"
        "${ort_archive}" TLS_VERIFY ON EXPECTED_HASH "SHA256=${PR_ONNXRUNTIME_SHA256}")
    file(REMOVE_RECURSE "${ort_package}" "${ONNXRUNTIME_DIR}")
    file(ARCHIVE_EXTRACT INPUT "${ort_archive}" DESTINATION "${ort_package}"
        PATTERNS "build/native/include/*" "runtimes/${rid}/native/*" "LICENSE" "ThirdPartyNotices.txt")
    set(native "${ort_package}/runtimes/${rid}/native")
    file(COPY "${ort_package}/build/native/include/" DESTINATION "${ONNXRUNTIME_DIR}/include")
    # Use the file names that the libraries' embedded names refer to.
    if (WIN32)
        file(COPY "${native}/onnxruntime.dll" "${native}/onnxruntime.lib" DESTINATION "${ONNXRUNTIME_DIR}/lib")
    elseif (APPLE)
        set(ort_file "libonnxruntime.${PR_ONNXRUNTIME_VERSION}.dylib")
        file(COPY_FILE "${native}/libonnxruntime.dylib" "${native}/${ort_file}")
        file(COPY "${native}/${ort_file}" DESTINATION "${ONNXRUNTIME_DIR}/lib")
        file(CREATE_LINK "${ort_file}" "${ONNXRUNTIME_DIR}/lib/libonnxruntime.dylib" SYMBOLIC)
    else()
        file(COPY_FILE "${native}/libonnxruntime.so" "${native}/libonnxruntime.so.1")
        file(COPY "${native}/libonnxruntime.so.1" DESTINATION "${ONNXRUNTIME_DIR}/lib")
        file(CREATE_LINK "libonnxruntime.so.1" "${ONNXRUNTIME_DIR}/lib/libonnxruntime.so" SYMBOLIC)
    endif()
    file(TOUCH "${ONNXRUNTIME_DIR}/complete")
endif()

# ---- libpiper ----

include(FetchContent)
FetchContent_Declare(
    piper1
    GIT_REPOSITORY https://github.com/OHF-Voice/piper1-gpl.git
    GIT_TAG        ${PR_PIPER_COMMIT}
    PATCH_COMMAND  ${CMAKE_COMMAND} -DPIPER_SOURCE_DIR=<SOURCE_DIR> -P ${CMAKE_CURRENT_SOURCE_DIR}/cmake/patch_piper.cmake
    UPDATE_DISCONNECTED TRUE
    SOURCE_SUBDIR  libpiper
    EXCLUDE_FROM_ALL
)
FetchContent_MakeAvailable(piper1)

# The engine lives in the same library as libpiper.
target_sources(piper PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/src/pr_engine.cpp)
target_include_directories(piper PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/include)
set_target_properties(piper PROPERTIES OUTPUT_NAME pr_engine)
if (WIN32)
    target_link_libraries(piper dxgi)
endif()
add_custom_target(pr_engine ALL DEPENDS piper)

# ---- install ----

if (WIN32)
    set(dest bin)
    install(FILES "${ONNXRUNTIME_DIR}/lib/onnxruntime.dll" DESTINATION ${dest})
elseif (APPLE)
    set(dest lib)
    install(FILES "${ONNXRUNTIME_DIR}/lib/libonnxruntime.${PR_ONNXRUNTIME_VERSION}.dylib" DESTINATION ${dest})
else()
    set(dest lib)
    install(FILES "${ONNXRUNTIME_DIR}/lib/libonnxruntime.so.1" DESTINATION ${dest})
endif()
install(FILES $<TARGET_FILE:piper> DESTINATION ${dest})
install(DIRECTORY "${CMAKE_BINARY_DIR}/espeak_ng-install/share/espeak-ng-data" DESTINATION ${dest})
install(FILES "${piper1_SOURCE_DIR}/COPYING" DESTINATION ${dest}/licenses RENAME GPL-3.0.txt)
install(FILES "${ort_package}/LICENSE" DESTINATION ${dest}/licenses RENAME onnxruntime-LICENSE.txt)
install(FILES "${ort_package}/ThirdPartyNotices.txt" DESTINATION ${dest}/licenses RENAME onnxruntime-ThirdPartyNotices.txt)
