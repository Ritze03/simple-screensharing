// Same driver compiled against the original and the vendored library: prints a hash of every generated frame.
#include <vulkan/vulkan.h>
#include <cstdio>
#include <cstdlib>
#include <vector>
#include <cstring>
#include <functional>
#include "framegen.h"
using namespace framegen;
#define CK(x) do { VkResult r_ = (x); if (r_ != VK_SUCCESS) { fprintf(stderr, "%s failed %d\n", #x, r_); exit(2); } } while (0)
static VkInstance inst; static VkPhysicalDevice phys; static VkDevice dev; static VkQueue q; static uint32_t qfi; static VkCommandPool pool;
static uint32_t memType(uint32_t bits, VkMemoryPropertyFlags f) { VkPhysicalDeviceMemoryProperties p; vkGetPhysicalDeviceMemoryProperties(phys, &p); for (uint32_t i = 0; i < p.memoryTypeCount; i++) if ((bits & (1u << i)) && (p.memoryTypes[i].propertyFlags & f) == f) return i; exit(3); }
struct Img { VkImage i; VkImageView v; };
static Img mk(uint32_t w, uint32_t h) {
    VkImageCreateInfo ci{VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO}; ci.imageType = VK_IMAGE_TYPE_2D; ci.format = VK_FORMAT_R8G8B8A8_UNORM; ci.extent = {w, h, 1}; ci.mipLevels = 1; ci.arrayLayers = 1; ci.samples = VK_SAMPLE_COUNT_1_BIT;
    ci.usage = VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT; ci.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    Img r; CK(vkCreateImage(dev, &ci, nullptr, &r.i)); VkMemoryRequirements rq; vkGetImageMemoryRequirements(dev, r.i, &rq);
    VkMemoryAllocateInfo ai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO}; ai.allocationSize = rq.size; ai.memoryTypeIndex = memType(rq.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    VkDeviceMemory m; CK(vkAllocateMemory(dev, &ai, nullptr, &m)); CK(vkBindImageMemory(dev, r.i, m, 0));
    VkImageViewCreateInfo vi{VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO}; vi.image = r.i; vi.viewType = VK_IMAGE_VIEW_TYPE_2D; vi.format = ci.format; vi.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    CK(vkCreateImageView(dev, &vi, nullptr, &r.v)); return r;
}
struct Buf { VkBuffer b; void* p; };
static Buf hb(size_t n, VkBufferUsageFlags u) { Buf r; VkBufferCreateInfo bi{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO}; bi.size = n; bi.usage = u; CK(vkCreateBuffer(dev, &bi, nullptr, &r.b)); VkMemoryRequirements rq; vkGetBufferMemoryRequirements(dev, r.b, &rq);
    VkMemoryAllocateInfo ai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO}; ai.allocationSize = rq.size; ai.memoryTypeIndex = memType(rq.memoryTypeBits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
    VkDeviceMemory m; CK(vkAllocateMemory(dev, &ai, nullptr, &m)); CK(vkBindBufferMemory(dev, r.b, m, 0)); CK(vkMapMemory(dev, m, 0, VK_WHOLE_SIZE, 0, &r.p)); return r; }


static void sub(const std::function<void(VkCommandBuffer)>& f) {
    VkCommandBufferAllocateInfo ai{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO}; ai.commandPool = pool; ai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY; ai.commandBufferCount = 1; VkCommandBuffer cb; CK(vkAllocateCommandBuffers(dev, &ai, &cb));
    VkCommandBufferBeginInfo bi{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO}; CK(vkBeginCommandBuffer(cb, &bi)); f(cb); CK(vkEndCommandBuffer(cb));
    VkSubmitInfo si{VK_STRUCTURE_TYPE_SUBMIT_INFO}; si.commandBufferCount = 1; si.pCommandBuffers = &cb; CK(vkQueueSubmit(q, 1, &si, VK_NULL_HANDLE)); CK(vkQueueWaitIdle(q)); vkFreeCommandBuffers(dev, pool, 1, &cb);
}
static void layout(VkCommandBuffer cb, VkImage i, VkImageLayout a, VkImageLayout b) { VkImageMemoryBarrier m{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER}; m.srcAccessMask = VK_ACCESS_MEMORY_WRITE_BIT; m.dstAccessMask = VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT; m.oldLayout = a; m.newLayout = b; m.srcQueueFamilyIndex = m.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED; m.image = i; m.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, 0, nullptr, 0, nullptr, 1, &m); }
int main(int argc, char** argv) {
    if (argc < 4) return 1;
    const uint32_t W = atoi(argv[2]), H = atoi(argv[3]); const size_t fs = (size_t)W * H * 4;
    FILE* fp = fopen(argv[1], "rb"); std::vector<uint8_t> data(fs * 3); if (fread(data.data(), 1, data.size(), fp) != data.size()) return 4; fclose(fp);
    VkApplicationInfo app{VK_STRUCTURE_TYPE_APPLICATION_INFO}; app.apiVersion = VK_API_VERSION_1_2; VkInstanceCreateInfo ici{VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO}; ici.pApplicationInfo = &app; CK(vkCreateInstance(&ici, nullptr, &inst));
    uint32_t n = 1; CK(vkEnumeratePhysicalDevices(inst, &n, &phys)); uint32_t nq = 0; vkGetPhysicalDeviceQueueFamilyProperties(phys, &nq, nullptr); std::vector<VkQueueFamilyProperties> qf(nq); vkGetPhysicalDeviceQueueFamilyProperties(phys, &nq, qf.data());
    for (qfi = 0; qfi < nq; qfi++) if (qf[qfi].queueFlags & VK_QUEUE_COMPUTE_BIT) break;
    float pr = 1; VkDeviceQueueCreateInfo qc{VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO}; qc.queueFamilyIndex = qfi; qc.queueCount = 1; qc.pQueuePriorities = &pr; VkDeviceCreateInfo dc{VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO}; dc.queueCreateInfoCount = 1; dc.pQueueCreateInfos = &qc;
    CK(vkCreateDevice(phys, &dc, nullptr, &dev)); vkGetDeviceQueue(dev, qfi, 0, &q); VkCommandPoolCreateInfo pc{VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO}; pc.queueFamilyIndex = qfi; pc.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT; CK(vkCreateCommandPool(dev, &pc, nullptr, &pool));
    Img a = mk(W, H), b = mk(W, H), o = mk(W, H); Buf st = hb(fs, VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT);
    auto up = [&](Img& im, const uint8_t* d) { memcpy(st.p, d, fs); sub([&](VkCommandBuffer cb) { layout(cb, im.i, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL); VkBufferImageCopy r{}; r.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1}; r.imageExtent = {W, H, 1}; vkCmdCopyBufferToImage(cb, st.b, im.i, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &r); layout(cb, im.i, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, VK_IMAGE_LAYOUT_GENERAL); }); };
    up(a, data.data()); up(b, data.data() + 2 * fs); sub([&](VkCommandBuffer cb) { layout(cb, o.i, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_GENERAL); });
    struct Cfg { const char* name; MotionVersion mv; uint32_t fsc; uint8_t blend, v35; };
    Cfg cfgs[] = {{"V1 defaults", MotionVersion::V1, 2, 0, 0}, {"V3 defaults", MotionVersion::V3, 2, 0, 0}, {"V3.5 preset", MotionVersion::V3, 4, 1, 1}, {"V3.5 q", MotionVersion::V3, 2, 2, 1}};
    for (auto& c : cfgs) {
        Interpolator in; InitInfo ii; ii.phys = phys; ii.device = dev; ii.gdpa = vkGetDeviceProcAddr; ii.width = W; ii.height = H; ii.viewFormat = VK_FORMAT_R8G8B8A8_UNORM; ii.getMemProps = vkGetPhysicalDeviceMemoryProperties;
        ii.settings.motionVersion = c.mv; ii.settings.flowScale = c.fsc; ii.settings.v3Blend = c.blend; ii.settings.v3Motion = c.v35; if (c.fsc == 4) ii.settings.subpixel = false;
        if (!in.init(ii)) { printf("%s: init failed: %s\n", c.name, in.initError()); continue; }
        for (float t : {0.5f, 0.25f}) {
            sub([&](VkCommandBuffer cb) { in.beginFrame(); if (!in.record(cb, a.v, b.v, o.v, t)) { fprintf(stderr, "record failed\n"); exit(5); } });
            sub([&](VkCommandBuffer cb) { layout(cb, o.i, VK_IMAGE_LAYOUT_GENERAL, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL); VkBufferImageCopy r{}; r.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1}; r.imageExtent = {W, H, 1}; vkCmdCopyImageToBuffer(cb, o.i, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, st.b, 1, &r); layout(cb, o.i, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, VK_IMAGE_LAYOUT_GENERAL); });
            uint64_t h = 1469598103934665603ull; const uint8_t* p = (const uint8_t*)st.p; for (size_t i = 0; i < fs; i++) h = (h ^ p[i]) * 1099511628211ull;
            printf("%s t=%.2f hash %016llx\n", c.name, t, (unsigned long long)h);
        }
        in.destroy();
    }
}
