# Boot image (ADR-15): the seL4 kernel plus seL4_tools' elfloader, which carries kernel, DTB and
# init in its CPIO archive. xtask configures it with `-C config.cmake -DROOTSERVER=<init.elf>` and
# builds the `elfloader` target. libsel4 for the Rust crates comes from the standalone kernel build,
# configured from the same config.cmake.
cmake_minimum_required(VERSION 3.16.0)

set(tools ${CMAKE_CURRENT_LIST_DIR}/seL4_tools)
# xtask passes the kernel source: kernel/seL4 (patched), or the assured build's clean copy.
if(NOT SEL4_DIR)
    set(SEL4_DIR ${CMAKE_CURRENT_LIST_DIR}/seL4)
endif()
list(APPEND CMAKE_MODULE_PATH ${SEL4_DIR} ${tools}/cmake-tool/helpers
     ${tools}/elfloader-tool)
find_package(seL4 REQUIRED)
sel4_configure_platform_settings() # picks the cross toolchain, so it must come before project()
project(boot C ASM)
find_package(elfloader-tool REQUIRED)

sel4_import_kernel()
sel4_import_libsel4() # provides sel4_autoconf, which the elfloader needs
# The elfloader takes the root server from this target's property.
add_custom_target(rootserver_image)
set_property(TARGET rootserver_image PROPERTY ROOTSERVER_IMAGE ${ROOTSERVER})
add_subdirectory(${CMAKE_CURRENT_LIST_DIR}/util_libs/libcpio libcpio) # the elfloader's archive reader
elfloader_import_project()
