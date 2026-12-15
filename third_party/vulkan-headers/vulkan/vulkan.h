// Minimal replacement of the Khronos vulkan.h: only the core API (no platform / window-system headers). The vendored frame-gen library uses core types
// only and loads every function through vkGetDeviceProcAddr, so a build needs nothing from the system's Vulkan packages.
#ifndef VULKAN_H_
#define VULKAN_H_ 1
#include "vk_platform.h"
#include "vulkan_core.h"
#endif
