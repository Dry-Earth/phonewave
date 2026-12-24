import sys
from pathlib import Path

p = Path(sys.argv[1]) / "services/fingerprint/goodix/secure-storage-service.c"
s = p.read_text()

helper = r'''
/* Hummer's stock C.15 JIIOV TA uses legacy /mnt/vendor/persist/data/...
 * GPFS paths (cmd 0/read, cmd 1/write). Serve them from canonical persist
 * (and the calibration copy read-only) alongside upstream's newer paths. */
static int legacy_jiiov_gp(struct service *s, void *memory, size_t size)
{
    uint8_t *b = memory;
    uint32_t cmd;
    memcpy(&cmd, b, 4);
    if (size < sizeof(tz_gpfile_read_req_t)) return 0;
    tz_gpfile_read_req_t req;
    memcpy(&req, b, sizeof(req));
    static const char data_prefix[] = "/mnt/vendor/persist/data/";
    static const char fp_prefix[] = "/mnt/vendor/persist/fingerprint/";
    const char *name;
    int rootfd, writable;
    if (!strncmp(req.pathname, data_prefix, sizeof(data_prefix) - 1)) {
        name = req.pathname + sizeof(data_prefix) - 1;
        rootfd = s->store.persist;
        writable = 1;
    } else if (!strncmp(req.pathname, fp_prefix, sizeof(fp_prefix) - 1)) {
        name = req.pathname + sizeof(fp_prefix) - 1;
        rootfd = s->goodix.calibration;
        writable = 0;
    } else {
        return 0;
    }
    int err = 0;
    uint32_t moved = 0;
    if (rootfd < 0 || !*name || strlen(name) >= 110 || strchr(name, '/') ||
        !strcmp(name, ".") || !strcmp(name, "..")) {
        err = EACCES;
    } else if (cmd == 1) {
        if (!writable) {
            err = EROFS;
        } else if (size < 0x110) {
            err = EINVAL;
        } else {
            const tz_gpfile_write_req_t *w = memory;
            if (w->offset < 0 || w->count > size - 0x110) {
                err = EINVAL;
            } else {
                int fd = openat(rootfd, name, O_WRONLY | O_CREAT | O_CLOEXEC | O_NOFOLLOW, 0600);
                if (fd < 0) {
                    err = errno;
                } else {
                    const uint8_t *payload = b + 0x110;
                    while (moved < w->count) {
                        ssize_t n = pwrite(fd, payload + moved, w->count - moved, (off_t)w->offset + moved);
                        if (n < 0 && errno == EINTR) continue;
                        if (n <= 0) { err = n < 0 ? errno : EIO; break; }
                        moved += (uint32_t)n;
                    }
                    if (!err && fsync(fd)) err = errno;
                    close(fd);
                }
            }
        }
        memset(b, 0, size);
        memcpy(b, &cmd, 4);
        memcpy(b + 4, &err, 4);
        memcpy(b + 8, &moved, 4);
        fprintf(stderr, "legacy JIIOV GP write status=%d bytes=%u\n", err, moved);
        return 1;
    } else if (cmd == 0 || cmd == TZ_GPFS_MSG_CMD_DATA_FILE_READ ||
               cmd == TZ_GPFS_MSG_CMD_PERSIST_FILE_READ) {
        tz_gpfile_read_rsp_t *out = memory;
        uint8_t *data = malloc(size);
        if (!data) {
            err = ENOMEM;
        } else if (req.offset < 0 || req.count > size - 0x0c) {
            err = EINVAL;
        } else {
            int fd = openat(rootfd, name, O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK);
            if (fd < 0) {
                err = errno;
            } else {
                ssize_t n = pread(fd, data, req.count, req.offset);
                if (n < 0) err = errno;
                else moved = (uint32_t)n;
                close(fd);
            }
        }
        memset(b, 0, size);
        out->cmd_id = cmd;
        out->err = err;
        out->num_bytes_read = moved;
        if (data) {
            if (!err && moved) memcpy(out->buf, data, moved);
            free(data);
        }
        fprintf(stderr, "legacy JIIOV GP read status=%d bytes=%u\n", err, moved);
        return 1;
    } else if (cmd == 2 || cmd == 3) {
        memset(b, 0, size);
        memcpy(b, &cmd, 4);
        err = EROFS;
        memcpy(b + 4, &err, 4);
        fprintf(stderr, "legacy JIIOV GP mutating command=%u refused\n", cmd);
        return 1;
    }
    memset(b, 0, size);
    memcpy(b, &cmd, 4);
    memcpy(b + 4, &err, 4);
    fprintf(stderr, "legacy JIIOV GP command=%u status=%d\n", cmd, err);
    return 1;
}
'''

anchor = "static int rpmb_io(void *opaque"
assert anchor in s
s = s.replace(anchor, helper + "\n" + anchor, 1)

old = "    }else if(jiiov_gp_request(memory)){\n        ret=gp_dispatch(memory);"
new = "    }else if(legacy_jiiov_gp(s,memory,l->size)){\n        ret=0;\n    }else if(jiiov_gp_request(memory)){\n        ret=gp_dispatch(memory);"
assert old in s
s = s.replace(old, new, 1)
p.write_text(s)
