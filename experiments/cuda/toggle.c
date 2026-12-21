// Move another process's CUDA state into host memory and back with the
// driver's checkpoint API, as NVIDIA's cuda-checkpoint utility does.
// Usage: toggle suspend|resume|state PID
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef int CUresult;

static void *cuda;

static void call(const char *name, int pid) {
    CUresult (*operation)(int, void *) = dlsym(cuda, name);
    CUresult (*error_name)(CUresult, const char **) = dlsym(cuda, "cuGetErrorName");
    // Each argument struct is 64 bytes. Zero selects defaults and no timeout.
    unsigned long long args[8] = {0};
    if (!operation) {
        fprintf(stderr, "toggle: driver lacks %s\n", name);
        exit(2);
    }
    CUresult result = operation(pid, args);
    if (result != 0) {
        const char *text = "unknown";
        if (error_name) {
            error_name(result, &text);
        }
        fprintf(stderr, "toggle: %s(%d) failed: %s (%d)\n", name, pid, text, result);
        exit(1);
    }
}

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: toggle suspend|resume|state PID\n");
        return 2;
    }
    int pid = atoi(argv[2]);
    cuda = dlopen("libcuda.so.1", RTLD_NOW);
    if (!cuda) {
        fprintf(stderr, "toggle: %s\n", dlerror());
        return 2;
    }
    CUresult (*init)(unsigned) = dlsym(cuda, "cuInit");
    if (!init || init(0) != 0) {
        fprintf(stderr, "toggle: cuInit failed\n");
        return 2;
    }
    if (strcmp(argv[1], "suspend") == 0) {
        call("cuCheckpointProcessLock", pid);
        call("cuCheckpointProcessCheckpoint", pid);
    } else if (strcmp(argv[1], "resume") == 0) {
        call("cuCheckpointProcessRestore", pid);
        call("cuCheckpointProcessUnlock", pid);
    } else if (strcmp(argv[1], "state") == 0) {
        static const char *names[] = {"running", "locked", "checkpointed", "failed"};
        CUresult (*get_state)(int, int *) = dlsym(cuda, "cuCheckpointProcessGetState");
        int state = -1;
        if (!get_state || get_state(pid, &state) != 0 || state < 0 || state > 3) {
            fprintf(stderr, "toggle: cannot read the state of %d\n", pid);
            return 1;
        }
        printf("%s\n", names[state]);
    } else {
        fprintf(stderr, "usage: toggle suspend|resume|state PID\n");
        return 2;
    }
    return 0;
}
