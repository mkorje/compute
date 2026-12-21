// A test double for the driver's process checkpoint API. This exercises
// compute-cuda's calls and records the PID, without simulating GPU memory.
#include <stdio.h>
#include <unistd.h>

#define STATE "/var/lib/compute-queue/parked-pid"

int cuInit(unsigned flags) { return 0; }

int cuCheckpointProcessGetState(int pid, int *state) {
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

int cuCheckpointProcessRestore(int pid, void *args) {
    FILE *file = fopen(STATE, "r");
    if (!file) return 1;
    int saved;
    int valid = fscanf(file, "%d", &saved) == 1 && saved == pid;
    fclose(file);
    return valid ? unlink(STATE) : 1;
}
