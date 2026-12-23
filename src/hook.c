// DMTCP calls PRECHECKPOINT with application threads stopped, before it
// writes the image, and RESUME with the new image installed.
// Keep filesystem operations outside the checkpointed address space.
#define _GNU_SOURCE
#include <version.h>
#include <dmtcp.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

static int write_all(int fd, const char *data, size_t len) {
    while (len > 0) {
        ssize_t count = write(fd, data, len);
        if (count < 0 && errno == EINTR) {
            continue;
        }
        if (count <= 0) {
            return -1;
        }
        data += count;
        len -= (size_t)count;
    }
    return 0;
}

// Record the clocks that the image's absolute deadlines refer to. No thread
// of the job can read a later time before the image is written, so the
// record bounds them, and compute restores the job's clocks from it. It is
// durable before the image, and a failure keeps an earlier record.
static void record_clocks(void) {
    const char *dir = dmtcp_get_ckpt_dir();
    char path[PATH_MAX], temp[PATH_MAX], text[96];
    struct timespec monotonic, boottime;
    if (clock_gettime(CLOCK_MONOTONIC, &monotonic) != 0 ||
        clock_gettime(CLOCK_BOOTTIME, &boottime) != 0) {
        fprintf(stderr, "compute: cannot read the job's clocks: %s\n", strerror(errno));
        return;
    }
    int text_len = snprintf(text, sizeof(text), "monotonic %lld %ld\nboottime %lld %ld\n",
                            (long long)monotonic.tv_sec, monotonic.tv_nsec,
                            (long long)boottime.tv_sec, boottime.tv_nsec);
    int path_len = snprintf(path, sizeof(path), "%s/clock", dir);
    int temp_len = snprintf(temp, sizeof(temp), "%s/clock.new", dir);
    if (text_len <= 0 || (size_t)text_len >= sizeof(text) || path_len <= 0 ||
        (size_t)path_len >= sizeof(path) || temp_len <= 0 || (size_t)temp_len >= sizeof(temp)) {
        fprintf(stderr, "compute: cannot record the job's clocks: path too long\n");
        return;
    }
    int fd = open(temp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC | O_NOFOLLOW, 0600);
    int ok = fd >= 0 && write_all(fd, text, (size_t)text_len) == 0 && fsync(fd) == 0;
    int error = errno;
    if (fd >= 0 && close(fd) != 0 && ok) {
        ok = 0;
        error = errno;
    }
    if (ok && rename(temp, path) != 0) {
        ok = 0;
        error = errno;
    }
    if (ok) {
        int parent = open(dir, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
        ok = parent >= 0 && fsync(parent) == 0;
        error = errno;
        if (parent >= 0) {
            close(parent);
        }
    }
    if (!ok) {
        fprintf(stderr, "compute: cannot record the job's clocks: %s\n", strerror(error));
    }
}

// A paired job waits until compute has copied its working tree.
static void confirm_snapshot(void) {
    const char *dir = dmtcp_get_ckpt_dir();
    char paired[PATH_MAX];
    int paired_len = snprintf(paired, sizeof(paired), "%s/paired", dir);
    if (paired_len <= 0 || (size_t)paired_len >= sizeof(paired) || access(paired, F_OK) != 0) {
        return;
    }
    struct sockaddr_un addr = { .sun_family = AF_UNIX };
    int len = snprintf(addr.sun_path, sizeof(addr.sun_path), "%s/snapshot.sock", dir);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    char ack;
    ssize_t count = -1;
    if (fd >= 0 && len > 0 && (size_t)len < sizeof(addr.sun_path) &&
        connect(fd, (struct sockaddr *)&addr, sizeof(addr)) == 0) {
        do {
            count = read(fd, &ack, 1);
        } while (count < 0 && errno == EINTR);
    }
    if (fd >= 0) {
        close(fd);
    }
    if (count != 1 || ack != '1') {
        fprintf(stderr, "compute: checkpoint has no confirmed filesystem snapshot\n");
    }
}

static void on_event(DmtcpEvent_t event, DmtcpEventData_t *data) {
    if (event == DMTCP_EVENT_PRECHECKPOINT) {
        record_clocks();
    } else if (event == DMTCP_EVENT_RESUME) {
        confirm_snapshot();
    }
}

static DmtcpPluginDescriptor_t plugin = {
    DMTCP_PLUGIN_API_VERSION, DMTCP_PACKAGE_VERSION,
    "compute", "compute", "", "Record the job's clocks and pair its files with each image",
    on_event
};
DMTCP_DECL_PLUGIN(plugin)
