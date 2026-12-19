// Standalone check for the timeline-semaphore layer.
//
// Creates a Vulkan device *without* VK_KHR_timeline_semaphore and reports
// whether the entry points exist. Run it twice:
//
//   ./probe            -> timeline semaphore entry points MISSING
//   UNITY_OPENXR_SHIM_VULKAN_LAYER=1 ./probe
//                      -> vkWaitSemaphoresKHR resolves (the layer added it)
//
// Build: gcc -o probe probe.c -lvulkan

#include <vulkan/vulkan.h>

#include <stdio.h>
#include <string.h>
#include <stdlib.h>

int main(void) {
    VkApplicationInfo app = {
        .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
        .pApplicationName = "timeline-layer-probe",
        .apiVersion = VK_API_VERSION_1_1,
    };
    VkInstanceCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pApplicationInfo = &app,
    };

    VkInstance instance = VK_NULL_HANDLE;
    if (vkCreateInstance(&ici, NULL, &instance) != VK_SUCCESS) {
        fprintf(stderr, "vkCreateInstance failed\n");
        return 1;
    }

    uint32_t count = 0;
    vkEnumeratePhysicalDevices(instance, &count, NULL);
    if (count == 0) {
        fprintf(stderr, "no physical device\n");
        return 1;
    }
    VkPhysicalDevice gpu = VK_NULL_HANDLE;
    vkEnumeratePhysicalDevices(instance, &count, &gpu);

    float priority = 1.0f;
    VkDeviceQueueCreateInfo qci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
        .queueCount = 1,
        .pQueuePriorities = &priority,
    };
    VkDeviceCreateInfo dci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .queueCreateInfoCount = 1,
        .pQueueCreateInfos = &qci,
        // Deliberately does NOT ask for VK_KHR_timeline_semaphore.
    };

    VkDevice device = VK_NULL_HANDLE;
    VkResult res = vkCreateDevice(gpu, &dci, NULL, &device);
    if (res != VK_SUCCESS) {
        fprintf(stderr, "vkCreateDevice failed: %d\n", res);
        return 1;
    }

    PFN_vkVoidFunction wait_khr = vkGetDeviceProcAddr(device, "vkWaitSemaphoresKHR");
    PFN_vkVoidFunction signal_khr = vkGetDeviceProcAddr(device, "vkSignalSemaphoreKHR");

    printf("vkWaitSemaphoresKHR:         %s\n", wait_khr ? "present" : "MISSING");
    printf("vkSignalSemaphoreKHR:        %s\n", signal_khr ? "present" : "MISSING");

    vkDestroyDevice(device, NULL);
    vkDestroyInstance(instance, NULL);

    int ok = 0;
    if (getenv("EXPECT_TIMELINE") != NULL) {
        ok = (wait_khr != NULL && signal_khr != NULL) ? 0 : 2;
    }
    return ok;
}
