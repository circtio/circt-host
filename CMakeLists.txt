cmake_minimum_required(VERSION 3.20)
project(circt-host VERSION 0.1.0 HOMEPAGE_URL "https://github.com/circtio/circt-host" LANGUAGES NONE)
include(CTest)
find_program(CARGO cargo REQUIRED)

# Keep the existing build/install entry points. Cargo is the single owner
# of the link set and checks the pinned shared distribution before linking.
set(CIRCT_ROOT "$ENV{CIRCT_ROOT}" CACHE PATH "Path to the unpacked firtool-1.162.0 distribution")
if(NOT CIRCT_ROOT)
  find_program(CIRCT_OPT NAMES circt-opt REQUIRED)
  file(REAL_PATH "${CIRCT_OPT}" CIRCT_OPT)
  get_filename_component(circt_bin "${CIRCT_OPT}" DIRECTORY)
  get_filename_component(CIRCT_ROOT "${circt_bin}" DIRECTORY)
endif()
set(CIRCT_OPT "${CIRCT_ROOT}/bin/circt-opt")
message(STATUS "Using CIRCT at ${CIRCT_ROOT}")

set(CARGO_TARGET_DIR "$ENV{CARGO_TARGET_DIR}" CACHE PATH "Directory for the Cargo build")
if(NOT CARGO_TARGET_DIR)
  set(CARGO_TARGET_DIR "${CMAKE_CURRENT_BINARY_DIR}/target")
endif()
if(CMAKE_BUILD_TYPE STREQUAL "Debug")
  set(profile debug)
else()
  set(profile release)
  set(profile_args --release)
endif()
set(output "${CARGO_TARGET_DIR}/${profile}")
set(lib "libcirctio${CMAKE_SHARED_LIBRARY_SUFFIX}")
set(workers circt-host circt-host-import circt-worker)
add_custom_target(native ALL
  COMMAND "${CMAKE_COMMAND}" -E env "CIRCT_ROOT=${CIRCT_ROOT}"
          "${CARGO}" build --locked --workspace ${profile_args} --target-dir "${CARGO_TARGET_DIR}"
  WORKING_DIRECTORY "${CMAKE_CURRENT_SOURCE_DIR}"
  VERBATIM)
foreach(program IN LISTS workers)
  add_custom_command(TARGET native POST_BUILD
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different "${output}/${program}" "${CMAKE_CURRENT_BINARY_DIR}"
    BYPRODUCTS "${CMAKE_CURRENT_BINARY_DIR}/${program}"
    VERBATIM)
  install(PROGRAMS "${CMAKE_CURRENT_BINARY_DIR}/${program}" DESTINATION bin)
endforeach()
install(FILES "${output}/${lib}" DESTINATION lib)
install(FILES include/circtio.h DESTINATION include)

if(BUILD_TESTING)
  find_package(Python3 REQUIRED COMPONENTS Interpreter)
  add_test(NAME host-smoke COMMAND "${Python3_EXECUTABLE}" "${CMAKE_CURRENT_SOURCE_DIR}/test/smoke.py"
           "${CIRCT_OPT}" "${CMAKE_CURRENT_BINARY_DIR}/circt-host" "${CMAKE_CURRENT_BINARY_DIR}/circt-host-import")
  add_test(NAME host-worker COMMAND "${Python3_EXECUTABLE}" "${CMAKE_CURRENT_SOURCE_DIR}/test/worker.py"
           "${CIRCT_OPT}" "${CMAKE_CURRENT_BINARY_DIR}")
  if(APPLE)
    set(loader "DYLD_LIBRARY_PATH=${CIRCT_ROOT}/lib:$ENV{DYLD_LIBRARY_PATH}")
  else()
    set(loader "LD_LIBRARY_PATH=${CIRCT_ROOT}/lib:$ENV{LD_LIBRARY_PATH}")
  endif()
  set_tests_properties(host-smoke host-worker PROPERTIES ENVIRONMENT "${loader}")
endif()
