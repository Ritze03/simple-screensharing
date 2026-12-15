# Vulkan headers (core only)

`vulkan/vulkan_core.h`, `vulkan/vk_platform.h` and `vk_video/*.h` (the codec headers vulkan_core.h includes) are unmodified copies of the Khronos Vulkan-Headers 1.4.363 (`VK_HEADER_VERSION 363`),
licensed Apache-2.0 OR MIT (the MIT text is in `LICENSE-MIT.txt`). `vulkan/vulkan.h` is our two-line stand-in that includes just those two.

Why vendored: the frame-generation library (`../frame-gen-ritz`) is built by the `framegen` crate's `build.rs` with a plain C++ compiler; this
keeps the build independent of a system Vulkan-headers package (libvulkan is not linked either: every call goes through function pointers).
