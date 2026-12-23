/* SPDX-License-Identifier: GPL-2.0-only */
/* Diagnostic FS/GPFS listeners for hummer's uff_jv. All persist paths are
 * redirected read-only into /tmp/hummer-persist; every request is logged. */
#include <errno.h>
#include <fcntl.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#undef MSGV
#undef MSGD
#include "fs_msg.h"
#include "gpfs_msg.h"

static struct { int files[8], last_errno; } hfs = { .files = {-1,-1,-1,-1,-1,-1,-1,-1} };

static void hlog(const char *direction, const char *path, size_t capacity)
{
    printf("HUMMER %s path=\"", direction);
    for (size_t i = 0; i < capacity && path[i]; i++) {
        unsigned char c = path[i];
        if (c >= 32 && c < 127 && c != '"' && c != '\\') putchar(c);
        else printf("\\x%02x", c);
    }
    puts("\"");
}

static int hmap(const char *path, char *out, size_t n)
{
    static const char prefix[] = "/mnt/vendor/persist/";
    while (*path == '/') path++;
    if (!strncmp(path, "mnt/vendor/persist/", 19)) path += 19;
    else if (!strncmp(path, prefix, sizeof(prefix) - 1)) path += sizeof(prefix) - 1;
    if (!*path || strstr(path, "..")) { errno = EACCES; return -1; }
    int len = snprintf(out, n, "/tmp/hummer-persist/%s", path);
    if (len < 0 || (size_t)len >= n) { errno = ENAMETOOLONG; return -1; }
    return 0;
}

static int hfd(int handle)
{
    if (handle < 100 || handle > 107 || hfs.files[handle - 100] < 0) { errno = EBADF; return -1; }
    return hfs.files[handle - 100];
}

static int hmkdirs(const char *host)
{
    char dir[256]; snprintf(dir, sizeof(dir), "%s", host);
    for (char *p = dir + 1; *p; p++) {
        if (*p != '/') continue;
        *p = 0;
        if (mkdir(dir, 0700) && errno != EEXIST) return -1;
        *p = '/';
    }
    return 0;
}

static int hfs_open(const tz_file_open_req_t *r)
{
    hlog("FS open", r->pathname, sizeof(r->pathname));
    printf("HUMMER FS flags=0x%x\n", r->flags);
    char host[256];
    if (hmap(r->pathname, host, sizeof(host))) return -1;
    int write = r->flags & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC | O_APPEND);
    if (write && hmkdirs(host)) return -1;
    int fd = open(host, (write ? (r->flags | O_CLOEXEC) : O_RDONLY | O_CLOEXEC) | O_NOFOLLOW,
                  write ? 0600 : 0);
    if (fd < 0) { printf("HUMMER FS open host=%s errno=%d\n", host, errno); return -1; }
    struct stat st;
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size > 4 * 1024 * 1024) {
        close(fd); errno = EACCES; return -1;
    }
    for (int i = 0; i < 8; i++) {
        if (hfs.files[i] >= 0) continue;
        hfs.files[i] = fd;
        printf("HUMMER FS opened handle=%d size=%lld\n", i + 100, (long long)st.st_size);
        return i + 100;
    }
    close(fd); errno = EMFILE; return -1;
}

static int hfs_dispatch(void *memory)
{
    unsigned char request[FILE_SERVICE_BUF_LEN];
    memcpy(request, memory, sizeof(request));
    uint32_t command; memcpy(&command, request, 4);
    memset(memory, 0, FILE_SERVICE_BUF_LEN); memcpy(memory, &command, 4);
    int ret = -1; size_t result_offset = 4;
    switch (command) {
    case TZ_FS_MSG_CMD_FILE_OPEN:
        ret = hfs_open((void *)request); break;
    case TZ_FS_MSG_CMD_FILE_READ: {
        const tz_file_read_req_t *r = (void *)request;
        tz_file_read_rsp_t *out = memory;
        result_offset = offsetof(tz_file_read_rsp_t, ret);
        int fd = hfd(r->fd);
        if (fd >= 0 && r->count <= sizeof(out->buf)) {
            do { ret = read(fd, out->buf, r->count); } while (ret < 0 && errno == EINTR);
            printf("HUMMER FS read handle=%d count=%u -> %d\n", r->fd, r->count, ret);
        }
        break;
    }
    case TZ_FS_MSG_CMD_FILE_FSTAT: {
        const tz_file_fstat_req_t *r = (void *)request;
        tz_file_fstat_rsp_t *out = memory;
        result_offset = offsetof(tz_file_fstat_rsp_t, ret);
        int fd = hfd(r->filedes); struct stat st;
        if (fd >= 0) {
            ret = fstat(fd, &st);
            if (!ret) {
                out->buf.st_mode = st.st_mode; out->buf.st_nlink = 1;
                out->buf.st_size = st.st_size; out->buf.st_blksize = st.st_blksize;
                out->buf.st_blocks = st.st_blocks;
            }
        }
        break;
    }
    case TZ_FS_MSG_CMD_FILE_CLOSE: {
        const tz_file_close_req_t *r = (void *)request;
        int fd = hfd(r->fd);
        if (fd >= 0) { ret = close(fd); hfs.files[r->fd - 100] = -1; }
        break;
    }
    case TZ_FS_MSG_CMD_FILE_WRITE: {
        const tz_file_write_req_t *r = (void *)request;
        int fd = hfd(r->fd);
        if (fd >= 0 && r->count <= sizeof(r->buf)) {
            do { ret = write(fd, r->buf, r->count); } while (ret < 0 && errno == EINTR);
            printf("HUMMER FS write handle=%d count=%u -> %d\n", r->fd, r->count, ret);
        }
        break;
    }
    case TZ_FS_MSG_CMD_FILE_LSTAT: {
        const tz_file_lstat_req_t *r = (void *)request;
        tz_file_lstat_rsp_t *out = memory;
        result_offset = offsetof(tz_file_lstat_rsp_t, ret);
        hlog("FS lstat", r->path, sizeof(r->path));
        char host[256]; struct stat st;
        if (!hmap(r->path, host, sizeof(host))) {
            ret = lstat(host, &st);
            if (!ret) {
                out->buf.st_mode = st.st_mode; out->buf.st_nlink = st.st_nlink;
                out->buf.st_size = st.st_size; out->buf.st_blksize = st.st_blksize;
                out->buf.st_blocks = st.st_blocks;
            }
        }
        break;
    }
    case TZ_FS_MSG_CMD_FILE_RENAME: {
        const tz_file_rename_req_t *r = (void *)request;
        hlog("FS rename-from", r->oldfilename, sizeof(r->oldfilename));
        hlog("FS rename-to", r->newfilename, sizeof(r->newfilename));
        char from[256], to[256];
        if (!hmap(r->oldfilename, from, sizeof(from)) && !hmap(r->newfilename, to, sizeof(to)))
            ret = rename(from, to);
        break;
    }
    case TZ_FS_MSG_CMD_FILE_UNLINK:
    case TZ_FS_MSG_CMD_FILE_UNLINKAT:
    case TZ_FS_MSG_CMD_FILE_REMOVE: {
        const char *pathname;
        if (command == TZ_FS_MSG_CMD_FILE_UNLINKAT) pathname = ((const tz_file_unlinkat_req_t *)request)->pathname;
        else if (command == TZ_FS_MSG_CMD_FILE_REMOVE) pathname = ((const tz_file_remove_req_t *)request)->pathname;
        else pathname = ((const tz_file_unlink_req_t *)request)->pathname;
        hlog("FS unlink", pathname, 256);
        char host[256];
        if (!hmap(pathname, host, sizeof(host))) ret = unlink(host);
        break;
    }
    case TZ_FS_MSG_CMD_FILE_MKDIR: {
        const tz_file_mkdir_req_t *r = (void *)request;
        hlog("FS mkdir", r->pathname, sizeof(r->pathname));
        char host[256];
        if (!hmap(r->pathname, host, sizeof(host))) ret = mkdir(host, 0700);
        break;
    }
    case TZ_FS_MSG_CMD_FILE_LSEEK: {
        const tz_file_lseek_req_t *r = (void *)request;
        tz_file_lseek_rsp_t *out = memory;
        result_offset = offsetof(tz_file_lseek_rsp_t, ret);
        int fd = hfd(r->fildes);
        if (fd >= 0) ret = lseek(fd, r->offset, r->whence);
        break;
    }
    case TZ_FS_MSG_CMD_FILE_SYNC: ret = 0; break;
    case TZ_FS_MSG_CMD_FILE_GET_ERRNO:
        ret = hfs.last_errno; break;
    default:
        printf("HUMMER FS unsupported command=0x%x\n", command);
        return 2;
    }
    if (ret < 0) hfs.last_errno = errno;
    memcpy((char *)memory + result_offset, &ret, 4);
    printf("HUMMER FS command=0x%x result=%d errno=%d\n", command, ret, ret < 0 ? hfs.last_errno : 0);
    return 0;
}

static int hg_dispatch(void *memory)
{
    uint32_t cmdid; memcpy(&cmdid, memory, 4);
    if (cmdid == 1 || cmdid == TZ_GPFS_MSG_CMD_DATA_FILE_WRITE || cmdid == TZ_GPFS_MSG_CMD_PERSIST_FILE_WRITE) {
        const tz_gpfile_write_req_t *w = memory;
        hlog("GP write", w->pathname, sizeof(w->pathname));
        printf("HUMMER GP write cmd=0x%x offset=%d count=%u backup=%u\n", cmdid, w->offset, w->count, w->backup);
        char host[256]; uint32_t written = 0; int error = 0;
        if (hmap(w->pathname, host, sizeof(host)) || hmkdirs(host)) error = errno ? errno : EACCES;
        else {
            int fd = open(host, O_WRONLY | O_CREAT | O_CLOEXEC | O_NOFOLLOW, 0600);
            if (fd < 0) error = errno;
            else {
                const unsigned char *payload = (const unsigned char *)memory + 0x110;
                while (written < w->count) {
                    ssize_t n = pwrite(fd, payload + written, w->count - written, w->offset + written);
                    if (n < 0 && errno == EINTR) continue;
                    if (n <= 0) { error = n < 0 ? errno : EIO; break; }
                    written += (uint32_t)n;
                }
                if (!error && fsync(fd)) error = errno;
                close(fd);
            }
        }
        memset(memory, 0, GPFILE_SERVICE_BUF_LEN);
        memcpy(memory, &cmdid, 4); memcpy((char *)memory + 4, &error, 4);
        memcpy((char *)memory + 8, &written, 4);
        printf("HUMMER GP write -> written=%u err=%d\n", written, error);
        return 0;
    }
    tz_gpfile_read_req_t req;
    memcpy(&req, memory, sizeof(req));
    printf("HUMMER GP cmd=0x%x offset=%d count=%u ", req.cmd_id, req.offset, req.count);
    hlog("GP path", req.pathname, sizeof(req.pathname));
    memset(memory, 0, GPFILE_SERVICE_BUF_LEN);
    tz_gpfile_read_rsp_t *out = memory;
    out->cmd_id = req.cmd_id;
    if (req.cmd_id == TZ_GPFS_MSG_CMD_GPFS_VERSION) {
        tz_gpfile_version_rsp_t *v = memory; v->version = 2; v->err = 0; return 0;
    }
    if (req.cmd_id == 2 || req.cmd_id == 3 ||
        req.cmd_id == TZ_GPFS_MSG_CMD_DATA_FILE_REMOVE || req.cmd_id == TZ_GPFS_MSG_CMD_DATA_FILE_RENAME ||
        req.cmd_id == TZ_GPFS_MSG_CMD_PERSIST_FILE_REMOVE || req.cmd_id == TZ_GPFS_MSG_CMD_PERSIST_FILE_RENAME) {
        out->err = EROFS; return 0;
    }
    if (req.cmd_id == 0 || req.cmd_id == TZ_GPFS_MSG_CMD_PERSIST_FILE_READ ||
        req.cmd_id == TZ_GPFS_MSG_CMD_DATA_FILE_READ) {
        char host[256]; int fd = -1;
        if (!hmap(req.pathname, host, sizeof(host))) {
            fd = open(host, O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK);
            if (fd < 0) printf("HUMMER GP open host=%s errno=%d\n", host, errno);
        }
        if (fd < 0) { out->err = errno ? errno : EACCES; return 0; }
        ssize_t n = pread(fd, (unsigned char *)memory + 0x0c, req.count, req.offset);
        out->err = n < 0 ? errno : 0;
        out->num_bytes_read = n < 0 ? 0 : (uint32_t)n;
        close(fd);
        printf("HUMMER GP read -> %d err=%u\n", (int)n, out->err);
        return 0;
    }
    printf("HUMMER GP unsupported\n");
    return 2;
}
