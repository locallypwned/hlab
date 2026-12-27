// gpu-load.hip — render-class GPU saturation for bus telemetry tests.
//
// Not a benchmark and not a game: a dense FMA loop across the whole card,
// sustained, so junction temperature climbs the way it does under a render.
// Build: hipcc -O3 gpu-load.hip -o gpu-load && ./gpu-load 60
// Needs HIP (AMD) or CUDA via hipcc; exits non-zero when no device is usable.

#include <hip/hip_runtime.h>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <vector>

__global__ void burn(float* a, int n, int iters) {
    int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i >= n) return;
    float x = a[i];
    for (int k = 0; k < iters; k++) {
        x = fmaf(x, 1.000001f, 0.0000001f);
        if (x > 1e6f) x = 1.0f;
    }
    a[i] = x;
}

int main(int argc, char** argv) {
    int seconds = argc > 1 ? atoi(argv[1]) : 30;
    int dev = 0;
    if (hipGetDeviceCount(&dev) != hipSuccess || dev == 0) {
        fprintf(stderr, "gpu-load: no HIP device\n");
        return 2;
    }
    hipDeviceProp_t p{};
    hipGetDeviceProperties(&p, 0);
    printf("gpu-load: %s (%s), %d s\n", p.name, p.gcnArchName, seconds);
    fflush(stdout);

    const size_t n = size_t(256) << 20;  // 1 GiB of floats
    float* a = nullptr;
    if (hipMalloc(&a, n * sizeof(float)) != hipSuccess) {
        fprintf(stderr, "gpu-load: hipMalloc failed\n");
        return 3;
    }
    std::vector<float> h(n, 1.0f);
    hipMemcpy(a, h.data(), n * sizeof(float), hipMemcpyHostToDevice);

    int block = 256, grid = int((n + block - 1) / block);
    auto t0 = std::chrono::steady_clock::now();
    long launches = 0;
    double dsec = 0;
    while (dsec < seconds) {
        burn<<<grid, block>>>(a, int(n), 64);
        hipDeviceSynchronize();
        launches++;
        dsec = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
    }
    float first = 0;
    hipMemcpy(&first, a, sizeof(float), hipMemcpyDeviceToHost);
    printf("gpu-load: done launches=%ld elapsed=%.1fs sink=%.3f\n", launches, dsec, first);
    hipFree(a);
    return 0;
}
