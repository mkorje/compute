// DMTCP calls RESUME with the new image installed and application threads stopped.
// Keep filesystem operations outside the checkpointed address space.
#define _GNU_SOURCE
#include <version.h>
#include <dmtcp.h>
#include <errno.h>
#include <stdio.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static void on_event(DmtcpEvent_t event, DmtcpEventData_t *data) {
    if (event != DMTCP_EVENT_RESUME) {
        return;
    }

    struct sockaddr_un addr = { .sun_family = AF_UNIX };
    int len = snprintf(addr.sun_path, sizeof(addr.sun_path), "%s/snapshot.sock",
                       dmtcp_get_ckpt_dir());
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

static DmtcpPluginDescriptor_t plugin = {
    DMTCP_PLUGIN_API_VERSION, DMTCP_PACKAGE_VERSION,
    "compute", "compute", "", "Synchronize job files with the process image", on_event
};
DMTCP_DECL_PLUGIN(plugin)
