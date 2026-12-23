// A test double for the driver's process checkpoint API. This exercises
// compute-cuda's calls and records the PID, without simulating GPU memory.
#include <dirent.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// compute passes the job's directory as XDG_STATE_HOME. compute-cuda runs
// in the job's Landlock domain, which may write the job's home, and unlike
// the runtime directory, the home survives a reboot.
static const char *state_path(void) {
    static char path[4096];
    const char *dir = getenv("XDG_STATE_HOME");
    snprintf(path, sizeof path, "%s/home/parked-pid", dir ? dir : ".");
    return path;
}
#define STATE state_path()

int cuInit(unsigned flags) { return 0; }

// libcuda names a helper thread by writing /proc/self/task/TID/comm and
// ignores a failure, but the driver finds a process's CUDA state through
// that thread. Like it, the double sees only processes with such a thread.
static int uses_cuda(int pid) {
    char path[64];
    snprintf(path, sizeof path, "/proc/%d/task", pid);
    DIR *tasks = opendir(path);
    if (!tasks) return 0;
    int found = 0;
    struct dirent *task;
    while (!found && (task = readdir(tasks))) {
        char name[320], comm[32] = "";
        snprintf(name, sizeof name, "%s/%s/comm", path, task->d_name);
        FILE *file = fopen(name, "r");
        if (file) {
            found = fgets(comm, sizeof comm, file) && strcmp(comm, "cuda-test\n") == 0;
            fclose(file);
        }
    }
    closedir(tasks);
    return found;
}

int cuCheckpointProcessGetState(int pid, int *state) {
    if (!uses_cuda(pid)) return 3; // CUDA_ERROR_NOT_INITIALIZED
    *state = access(STATE, F_OK) == 0 ? 2 : 0;
    return 0;
}

int cuCheckpointProcessLock(int pid, void *args) { return 0; }
int cuCheckpointProcessUnlock(int pid, void *args) { return 0; }

int cuCheckpointProcessCheckpoint(int pid, void *args) {
    FILE *file = fopen(STATE, "wx");
    if (!file) return 1;
    fprintf(file, "%d\n", pid);
    return fclose(file);
}

// While this file exists, restoring fails as if VRAM had run out.
int cuCheckpointProcessRestore(int pid, void *args) {
    if (access("/etc/compute-test-oom", F_OK) == 0) return 2;
    FILE *file = fopen(STATE, "r");
    if (!file) return 1;
    int saved;
    int valid = fscanf(file, "%d", &saved) == 1 && saved == pid;
    fclose(file);
    return valid ? unlink(STATE) : 1;
}

int cuGetErrorName(int error, const char **text) {
    *text = error == 2 ? "CUDA_ERROR_OUT_OF_MEMORY" : "CUDA_ERROR_UNKNOWN";
    return 0;
}
