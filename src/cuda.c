// Move the GPU state of processes into host memory and back with the CUDA
// driver's checkpoint API, as NVIDIA's cuda-checkpoint does. compute runs
// this around CRIU dumps, because CRIU cannot save device memory.
//
// Usage: compute-cuda suspend|resume PID...
//
// suspend skips processes that do not use CUDA and prints each PID whose
// state is in host memory at the end. If one fails, it resumes the others
// that it suspended, and the exit status is 1. Those it still prints could
// not go back, or were suspended before. Without memory it touches nothing,
// prints no PID and exits with 1 too. Exit status 3 means there is no usable
// driver, so no process can be using CUDA.
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef int CUresult;
typedef CUresult (*operation)(int pid, void *args);

enum { RUNNING, LOCKED, CHECKPOINTED, FAILED };

static void *cuda;

static void *symbol(const char *name) {
    void *found = dlsym(cuda, name);
    if (!found) {
        fprintf(stderr, "compute-cuda: the driver lacks %s\n", name);
        exit(3);
    }
    return found;
}

static int call(const char *name, int pid, unsigned timeout_ms) {
    // Each argument struct is 64 bytes. The lock takes a timeout in its
    // first field, and zero selects defaults everywhere else.
    unsigned long long args[8] = {timeout_ms};
    CUresult result = ((operation)symbol(name))(pid, args);
    if (result != 0) {
        CUresult (*error_name)(CUresult, const char **) = dlsym(cuda, "cuGetErrorName");
        const char *text = "unknown error";
        if (error_name) {
            error_name(result, &text);
        }
        fprintf(stderr, "compute-cuda: %s(%d) failed: %s\n", name, pid, text);
    }
    return result == 0;
}

static int resume(int pid) {
    return call("cuCheckpointProcessRestore", pid, 0) &&
           call("cuCheckpointProcessUnlock", pid, 0);
}

int main(int argc, char **argv) {
    if (argc < 2 || (strcmp(argv[1], "suspend") && strcmp(argv[1], "resume"))) {
        fprintf(stderr, "usage: compute-cuda suspend|resume PID...\n");
        return 2;
    }
    int count = argc - 2;
    int *pids = calloc(count + 1, sizeof(int));
    // Allocate and check everything before any state moves. A failure after
    // that would strand state in host memory that compute never hears of.
    char *moved = calloc(count + 1, 1);
    if (!pids || !moved) {
        fprintf(stderr, "compute-cuda: out of memory\n");
        return 1;
    }
    for (int i = 0; i < count; i++) {
        char *end;
        long pid = strtol(argv[i + 2], &end, 10);
        if (*end || pid <= 0 || pid > 0x3fffffff) {
            fprintf(stderr, "compute-cuda: invalid PID %s\n", argv[i + 2]);
            return 2;
        }
        pids[i] = (int)pid;
    }
    cuda = dlopen("libcuda.so.1", RTLD_NOW);
    if (!cuda) {
        fprintf(stderr, "compute-cuda: no CUDA driver: %s\n", dlerror());
        return 3;
    }
    CUresult (*init)(unsigned) = symbol("cuInit");
    if (init(0) != 0) {
        fprintf(stderr, "compute-cuda: cuInit failed\n");
        return 3;
    }

    CUresult (*get_state)(int, int *) = symbol("cuCheckpointProcessGetState");
    if (strcmp(argv[1], "resume") == 0) {
        int ok = 1;
        for (int i = 0; i < count; i++) {
            int state;
            // A retry skips processes that an earlier attempt resumed.
            if (get_state(pids[i], &state) == 0 && state == RUNNING) {
                continue;
            }
            if (get_state(pids[i], &state) == 0 && state == LOCKED) {
                ok &= call("cuCheckpointProcessUnlock", pids[i], 0);
            } else {
                ok &= resume(pids[i]);
            }
        }
        return ok ? 0 : 1;
    }

    int done = 0, failed = 0;
    for (int i = 0; i < count; i++) {
        int state;
        if (get_state(pids[i], &state) != 0) {
            continue; // Not a CUDA process.
        }
        if (state == CHECKPOINTED) {
            pids[done++] = pids[i];
            continue;
        }
        if (failed) {
            continue;
        }
        // Wait at most a minute for running kernels before giving up.
        if ((state != RUNNING || call("cuCheckpointProcessLock", pids[i], 60000)) &&
            call("cuCheckpointProcessCheckpoint", pids[i], 0)) {
            moved[done] = 1;
            pids[done++] = pids[i];
            continue;
        }
        failed = 1;
        if (get_state(pids[i], &state) == 0 && state == LOCKED) {
            call("cuCheckpointProcessUnlock", pids[i], 0);
        }
    }
    for (int i = 0; i < done; i++) {
        int state;
        if (failed && moved[i] && (resume(pids[i]) || get_state(pids[i], &state) != 0)) {
            continue; // Back on the device, or gone.
        }
        printf("%d\n", pids[i]);
    }
    return failed;
}
