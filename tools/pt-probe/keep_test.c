// keep-BO test: command pools whose command buffers grow past one IB are created, recorded, run and destroyed
// repeatedly; with VICTORY_DRV_KEEP_BOS=1 their IB BOs are reused instead of unmapped and mapped again.
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <vulkan/vulkan.h>

#define CHECK(x)                                                                                   \
   do {                                                                                            \
      long _r = (long)(x);                                                                         \
      if (_r) {                                                                                    \
         fprintf(stderr, "%s:%d: %s failed (%ld)\n", __FILE__, __LINE__, #x, _r);                  \
         exit(1);                                                                                  \
      }                                                                                            \
   } while (0)

/* ---------------- Vulkan ---------------- */
static VkInstance inst;
static VkPhysicalDevice pdev;
static VkDevice vdev;
static VkQueue vq;
static uint32_t qfam;
static VkPipelineLayout layout;
static VkPipeline cpipe;
static VkCommandPool cpool;
static VkBuffer obuf;
static VkDeviceMemory omem;
static uint32_t *omap;
static VkDeviceAddress oaddr;

struct pc {
   uint64_t out_addr, raw_addr;
   uint32_t mode, iters, stride, pad;
};

static uint32_t find_mem(uint32_t bits, VkMemoryPropertyFlags want)
{
   VkPhysicalDeviceMemoryProperties mp;
   vkGetPhysicalDeviceMemoryProperties(pdev, &mp);
   for (uint32_t i = 0; i < mp.memoryTypeCount; i++)
      if ((bits & (1u << i)) && (mp.memoryTypes[i].propertyFlags & want) == want)
         return i;
   fprintf(stderr, "no memory type\n");
   exit(1);
}

static void *read_file(const char *path, size_t *size)
{
   FILE *f = fopen(path, "rb");
   if (!f) {
      perror(path);
      exit(1);
   }
   fseek(f, 0, SEEK_END);
   *size = ftell(f);
   fseek(f, 0, SEEK_SET);
   void *p = malloc(*size);
   if (fread(p, 1, *size, f) != *size)
      exit(1);
   fclose(f);
   return p;
}

static void vk_init(const char *spv_path)
{
   VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_3};
   VkInstanceCreateInfo ici = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app};
   CHECK(vkCreateInstance(&ici, NULL, &inst));
   uint32_t n = 8;
   VkPhysicalDevice pds[8];
   CHECK(vkEnumeratePhysicalDevices(inst, &n, pds) < 0);
   pdev = VK_NULL_HANDLE;
   for (uint32_t i = 0; i < n; i++) {
      VkPhysicalDeviceProperties p;
      vkGetPhysicalDeviceProperties(pds[i], &p);
      if (p.vendorID == 0x1002 && p.deviceType == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU) {
         pdev = pds[i];
         printf("vulkan device: %s, driver %u.%u.%u\n", p.deviceName, VK_VERSION_MAJOR(p.driverVersion),
                VK_VERSION_MINOR(p.driverVersion), VK_VERSION_PATCH(p.driverVersion));
         break;
      }
   }
   if (!pdev)
      exit(1);
   uint32_t nq = 16;
   VkQueueFamilyProperties qp[16];
   vkGetPhysicalDeviceQueueFamilyProperties(pdev, &nq, qp);
   qfam = UINT32_MAX;
   for (uint32_t i = 0; i < nq; i++)
      if ((qp[i].queueFlags & VK_QUEUE_COMPUTE_BIT) && !(qp[i].queueFlags & VK_QUEUE_GRAPHICS_BIT)) {
         qfam = i;
         break;
      }
   if (qfam == UINT32_MAX)
      exit(1);
   float prio = 1.0f;
   VkDeviceQueueCreateInfo qci = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
                                  .queueFamilyIndex = qfam,
                                  .queueCount = 1,
                                  .pQueuePriorities = &prio};
   VkPhysicalDeviceVulkan12Features f12 = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
                                           .bufferDeviceAddress = VK_TRUE};
   VkPhysicalDeviceFeatures2 f2 = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, .pNext = &f12};
   f2.features.shaderInt64 = VK_TRUE;
   static const char *exts[] = {"VK_EXT_external_memory_host", "VK_KHR_external_memory_fd",
                                "VK_EXT_external_memory_dma_buf", "VK_KHR_map_memory2"};
   VkDeviceCreateInfo dci = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
                             .pNext = &f2,
                             .enabledExtensionCount = 4,
                             .ppEnabledExtensionNames = exts,
                             .queueCreateInfoCount = 1,
                             .pQueueCreateInfos = &qci};
   CHECK(vkCreateDevice(pdev, &dci, NULL, &vdev));
   vkGetDeviceQueue(vdev, qfam, 0, &vq);

   size_t sz;
   void *code = read_file(spv_path, &sz);
   VkShaderModuleCreateInfo smci = {.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO, .codeSize = sz, .pCode = code};
   VkShaderModule sm;
   CHECK(vkCreateShaderModule(vdev, &smci, NULL, &sm));
   VkPushConstantRange pcr = {VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(struct pc)};
   VkPipelineLayoutCreateInfo plci = {.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
                                      .pushConstantRangeCount = 1,
                                      .pPushConstantRanges = &pcr};
   CHECK(vkCreatePipelineLayout(vdev, &plci, NULL, &layout));
   VkComputePipelineCreateInfo cpci = {.sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
                                       .stage = {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                                                 .stage = VK_SHADER_STAGE_COMPUTE_BIT,
                                                 .module = sm,
                                                 .pName = "main"},
                                       .layout = layout};
   CHECK(vkCreateComputePipelines(vdev, VK_NULL_HANDLE, 1, &cpci, NULL, &cpipe));
   VkCommandPoolCreateInfo cpi = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                                  .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
                                  .queueFamilyIndex = qfam};
   CHECK(vkCreateCommandPool(vdev, &cpi, NULL, &cpool));

   VkBufferCreateInfo bci = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
                             .size = 4096,
                             .usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT | VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT};
   CHECK(vkCreateBuffer(vdev, &bci, NULL, &obuf));
   VkMemoryRequirements mr;
   vkGetBufferMemoryRequirements(vdev, obuf, &mr);
   VkMemoryAllocateFlagsInfo mafi = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO,
                                     .flags = VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT};
   VkMemoryAllocateInfo mai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                               .pNext = &mafi,
                               .allocationSize = mr.size,
                               .memoryTypeIndex = find_mem(mr.memoryTypeBits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT |
                                                                                  VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)};
   CHECK(vkAllocateMemory(vdev, &mai, NULL, &omem));
   CHECK(vkBindBufferMemory(vdev, obuf, omem, 0));
   CHECK(vkMapMemory(vdev, omem, 0, 4096, 0, (void **)&omap));
   VkBufferDeviceAddressInfo bdai = {.sType = VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO, .buffer = obuf};
   oaddr = vkGetBufferDeviceAddress(vdev, &bdai);
}

/* Pipelined: a command pool and a 1 MiB buffer per round; round r-2's pool and memory are freed once
 * its fence has signalled while rounds r-1 and r still run, so the deferred frees' records name
 * submissions in flight and the reaper has to wait for the card. */
#define DEPTH 3
static int pipelined(int rounds, uint32_t iters)
{
   VkCommandPool pools[DEPTH] = {0};
   VkFence fences[DEPTH] = {0};
   VkDeviceMemory mems[DEPTH] = {0};
   VkBuffer bufs[DEPTH] = {0};
   int ok = 1;
   for (int round = 0; round < rounds + DEPTH; round++) {
      const int s = round % DEPTH;
      if (pools[s]) {
         CHECK(vkWaitForFences(vdev, 1, &fences[s], VK_TRUE, UINT64_MAX));
         vkDestroyCommandPool(vdev, pools[s], NULL);
         vkDestroyBuffer(vdev, bufs[s], NULL);
         vkFreeMemory(vdev, mems[s], NULL);
         vkDestroyFence(vdev, fences[s], NULL);
         pools[s] = VK_NULL_HANDLE;
      }
      if (round >= rounds)
         continue;
      VkBufferCreateInfo bci = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
                                .size = 1 << 20,
                                .usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT | VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT};
      CHECK(vkCreateBuffer(vdev, &bci, NULL, &bufs[s]));
      VkMemoryRequirements mr;
      vkGetBufferMemoryRequirements(vdev, bufs[s], &mr);
      VkMemoryAllocateFlagsInfo mafi = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO,
                                        .flags = VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT};
      VkMemoryAllocateInfo mai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .pNext = &mafi,
                                  .allocationSize = mr.size,
                                  .memoryTypeIndex = find_mem(mr.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)};
      CHECK(vkAllocateMemory(vdev, &mai, NULL, &mems[s]));
      CHECK(vkBindBufferMemory(vdev, bufs[s], mems[s], 0));
      VkBufferDeviceAddressInfo bdai = {.sType = VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO, .buffer = bufs[s]};
      const VkDeviceAddress scratch = vkGetBufferDeviceAddress(vdev, &bdai);

      VkCommandPoolCreateInfo cpi = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .queueFamilyIndex = qfam};
      CHECK(vkCreateCommandPool(vdev, &cpi, NULL, &pools[s]));
      VkCommandBufferAllocateInfo cbai = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
                                          .commandPool = pools[s], .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
                                          .commandBufferCount = 1};
      VkCommandBuffer cb;
      CHECK(vkAllocateCommandBuffers(vdev, &cbai, &cb));
      VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                                     .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
      CHECK(vkBeginCommandBuffer(cb, &bi));
      vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_COMPUTE, cpipe);
      for (int i = 0; i < 3000; i++) {
         /* even: write the round's own buffer (mode 1); odd: spin and write the shared output (mode 0) */
         struct pc pc = (i & 1) ? (struct pc){oaddr, 0, 0, iters, 0, (uint32_t)i}
                                : (struct pc){oaddr, scratch, 1, 0, 1, (uint32_t)i};
         vkCmdPushConstants(cb, layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(pc), &pc);
         vkCmdDispatch(cb, 1, 1, 1);
      }
      CHECK(vkEndCommandBuffer(cb));
      VkFenceCreateInfo fci = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
      CHECK(vkCreateFence(vdev, &fci, NULL, &fences[s]));
      VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cb};
      CHECK(vkQueueSubmit(vq, 1, &si, fences[s]));
   }
   CHECK(vkQueueWaitIdle(vq));
   for (int i = 0; i < 64; i++)
      ok &= omap[i] != 0;
   return ok;
}

int main(int argc, char **argv)
{
   /* keep_test [spin.spv] [--pipelined [rounds [iters]]] */
   vk_init(argc > 1 ? argv[1] : "spin.spv");
   if (argc > 2 && !strcmp(argv[2], "--pipelined")) {
      int ok = pipelined(argc > 3 ? atoi(argv[3]) : 60, argc > 4 ? (uint32_t)atoi(argv[4]) : 4000);
      printf("%s\n", ok ? "PASS" : "FAIL");
      vkDestroyDevice(vdev, NULL);
      return !ok;
   }
   for (int round = 0; round < 40; round++) {
      VkCommandPoolCreateInfo cpi = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .queueFamilyIndex = qfam};
      CHECK(vkCreateCommandPool(vdev, &cpi, NULL, &cpool));
      VkCommandBufferAllocateInfo cbai = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
                                          .commandPool = cpool, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
                                          .commandBufferCount = 1};
      VkCommandBuffer cb;
      CHECK(vkAllocateCommandBuffers(vdev, &cbai, &cb));
      VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                                     .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
      CHECK(vkBeginCommandBuffer(cb, &bi));
      vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_COMPUTE, cpipe);
      for (int i = 0; i < 6000; i++) {
         struct pc pc = {oaddr, 0, 0, 1, 0, (uint32_t)i};
         vkCmdPushConstants(cb, layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(pc), &pc);
         vkCmdDispatch(cb, 1, 1, 1);
      }
      CHECK(vkEndCommandBuffer(cb));
      VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cb};
      CHECK(vkQueueSubmit(vq, 1, &si, VK_NULL_HANDLE));
      CHECK(vkQueueWaitIdle(vq));
      vkFreeCommandBuffers(vdev, cpool, 1, &cb);
      vkDestroyCommandPool(vdev, cpool, NULL);
   }
   int ok = 1;
   for (int i = 0; i < 64; i++)
      ok &= omap[i] != 0;
   printf("%s\n", ok ? "PASS" : "FAIL");
   vkDestroyDevice(vdev, NULL);
   return !ok;
}
