// A CUDA workload whose progress lives in device memory. Step k leaves
// k * (i + 1) in element i, and the host verifies every element each step.
// It uses the driver API through dlopen, so it needs no CUDA toolkit.
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUmodule;
typedef void *CUfunction;
typedef unsigned long long CUdeviceptr;

static const char ptx[] =
    ".version 7.0\n"
    ".target sm_52\n"
    ".address_size 64\n"
    ".visible .entry step(.param .u64 data, .param .u32 n)\n"
    "{\n"
    "    .reg .pred %p<2>;\n"
    "    .reg .b32 %r<8>;\n"
    "    .reg .b64 %rd<5>;\n"
    "    ld.param.u64 %rd1, [data];\n"
    "    ld.param.u32 %r1, [n];\n"
    "    mov.u32 %r2, %ctaid.x;\n"
    "    mov.u32 %r3, %ntid.x;\n"
    "    mov.u32 %r4, %tid.x;\n"
    "    mad.lo.s32 %r5, %r2, %r3, %r4;\n"
    "    setp.ge.u32 %p1, %r5, %r1;\n"
    "    @%p1 bra DONE;\n"
    "    cvta.to.global.u64 %rd2, %rd1;\n"
    "    mul.wide.u32 %rd3, %r5, 4;\n"
    "    add.s64 %rd4, %rd2, %rd3;\n"
    "    ld.global.u32 %r6, [%rd4];\n"
    "    add.s32 %r7, %r5, 1;\n"
    "    add.s32 %r6, %r6, %r7;\n"
    "    st.global.u32 [%rd4], %r6;\n"
    "DONE:\n"
    "    ret;\n"
    "}\n";

static void *cuda;

static void *symbol(const char *name) {
    void *found = dlsym(cuda, name);
    if (!found) {
        fprintf(stderr, "counter: missing %s\n", name);
        exit(2);
    }
    return found;
}

static void check(CUresult result, const char *what) {
    if (result != 0) {
        fprintf(stderr, "counter: %s failed with CUDA error %d\n", what, result);
        exit(2);
    }
}

int main(int argc, char **argv) {
    const unsigned n = 1u << 20;
    int steps = argc > 1 ? atoi(argv[1]) : 300;
    cuda = dlopen("libcuda.so.1", RTLD_NOW);
    if (!cuda) {
        fprintf(stderr, "counter: %s\n", dlerror());
        return 2;
    }
    CUresult (*init)(unsigned) = symbol("cuInit");
    CUresult (*device_get)(CUdevice *, int) = symbol("cuDeviceGet");
    CUresult (*retain)(CUcontext *, CUdevice) = symbol("cuDevicePrimaryCtxRetain");
    CUresult (*set_current)(CUcontext) = symbol("cuCtxSetCurrent");
    CUresult (*load)(CUmodule *, const void *) = symbol("cuModuleLoadData");
    CUresult (*function)(CUfunction *, CUmodule, const char *) = symbol("cuModuleGetFunction");
    CUresult (*alloc)(CUdeviceptr *, size_t) = symbol("cuMemAlloc_v2");
    CUresult (*fill)(CUdeviceptr, unsigned, size_t) = symbol("cuMemsetD32_v2");
    CUresult (*launch)(CUfunction, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned,
                       unsigned, void *, void **, void **) = symbol("cuLaunchKernel");
    CUresult (*synchronize)(void) = symbol("cuCtxSynchronize");
    CUresult (*copy)(void *, CUdeviceptr, size_t) = symbol("cuMemcpyDtoH_v2");

    CUdevice device;
    CUcontext context;
    CUmodule module;
    CUfunction step;
    CUdeviceptr data;
    check(init(0), "cuInit");
    check(device_get(&device, 0), "cuDeviceGet");
    check(retain(&context, device), "cuDevicePrimaryCtxRetain");
    check(set_current(context), "cuCtxSetCurrent");
    check(load(&module, ptx), "cuModuleLoadData");
    check(function(&step, module, "step"), "cuModuleGetFunction");
    check(alloc(&data, n * sizeof(unsigned)), "cuMemAlloc");
    check(fill(data, 0, n), "cuMemsetD32");
    unsigned *host = malloc(n * sizeof(unsigned));
    for (int k = 1; k <= steps; k++) {
        unsigned count = n;
        void *params[] = {&data, &count};
        check(launch(step, (n + 255) / 256, 1, 1, 256, 1, 1, 0, NULL, params, NULL),
              "cuLaunchKernel");
        check(synchronize(), "cuCtxSynchronize");
        check(copy(host, data, n * sizeof(unsigned)), "cuMemcpyDtoH");
        for (unsigned i = 0; i < n; i++) {
            if (host[i] != (unsigned)k * (i + 1)) {
                fprintf(stderr, "counter: step %d found %u at %u\n", k, host[i], i);
                return 1;
            }
        }
        printf("%d\n", k);
        fflush(stdout);
        usleep(100000);
    }
    return 0;
}
