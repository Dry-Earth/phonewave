/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* Native OnePlus UFF transport for hummer's JIIOV stack (uff_spi + uff_jv).
 * The QC TEE owns SPI; the TA's persist files are mapped into a private
 * root-owned directory, with factory calibration served read-only. */
#ifndef UFF_JV_CORE_H
#define UFF_JV_CORE_H
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include "qcomtee_object.h"
#include "qcomtee_object_types.h"
#include <linux/uff_fp.h>
#include <linux/tee_fp.h>
#undef MSGV
#undef MSGD
#include "fs_msg.h"
#include "gpfs_msg.h"

#define JV_STATE_DIR "/var/lib/phonewave-fingerprint/jv-state"
#define JV_CALI_DIR "/var/lib/phonewave-fingerprint/calibration"
#define JV_FILE_LIMIT (16u * 1024u * 1024u)

static void (*uff_heartbeat)(void);
static int uff_power_control = -1;
static int uff_cleanup_ok;
static char uff_sensor_name[40] = "G_OPTICAL_JV0301";
static struct qcomtee_object *uff_app_loader;
static char uff_km_path[1024];

static struct qcomtee_param input(void *p, size_t n)
{ return (struct qcomtee_param){.attr = QCOMTEE_UBUF_INPUT, .ubuf = {p, n}}; }
static struct qcomtee_param output(void *p, size_t n)
{ return (struct qcomtee_param){.attr = QCOMTEE_UBUF_OUTPUT, .ubuf = {p, n}}; }
static struct qcomtee_param object_in(struct qcomtee_object *p)
{ return (struct qcomtee_param){.attr = QCOMTEE_OBJREF_INPUT, .object = p}; }
static struct qcomtee_param object_out(void)
{ return (struct qcomtee_param){.attr = QCOMTEE_OBJREF_OUTPUT}; }
static int tee_call(int fd, unsigned long op, ...)
{
    va_list ap; va_start(ap, op); void *p = va_arg(ap, void *); va_end(ap);
    return ioctl(fd, op, p);
}
static int invoke(struct qcomtee_object *o, const char *what, uint32_t op,
                  struct qcomtee_param *p, int n)
{
    qcomtee_result_t result = UINT32_MAX;
    int ret = qcomtee_object_invoke(o, op, p, n, &result);
    if (ret || result) fprintf(stderr, "%s: transport=%d service=%d\n", what, ret, (int32_t)result);
    return ret ? -1 : (int32_t)result;
}
static int device_identity(void)
{
    struct stat st;
    if (!stat("/dev/tee_fp", &st) && S_ISCHR(st.st_mode)) return 0;
    if (!stat("/dev/fingerprint_dev", &st) && S_ISCHR(st.st_mode)) return 0;
    if (!stat("/sys/bus/platform/drivers/oplus-uff-fp", &st) && S_ISDIR(st.st_mode)) return 0;
    if (!stat("/sys/bus/platform/drivers/tee-fp", &st) && S_ISDIR(st.st_mode)) return 0;
    return -1;
}

/* ---- persist listener ------------------------------------------------ */
struct jv_files;
struct jv_listener {
    struct qcomtee_object callback;
    struct qcomtee_object *memory;
    size_t size;
    uint32_t id, is64;
    struct jv_files *files;
};
struct jv_files {
    struct qcomtee_object *registration;
    struct jv_listener *listeners[2];
    pthread_t worker;
    int started, files[8], last_errno;
};

static int jv_map(const char *path, char *out, size_t n, int *readonly)
{
    static const char data[] = "/mnt/vendor/persist/data/";
    static const char fp[] = "/mnt/vendor/persist/fingerprint/";
    if (!memchr(path, 0, 256)) { errno = EACCES; return -1; }
    const char *name;
    if (!strncmp(path, data, sizeof(data) - 1)) {
        name = path + sizeof(data) - 1;
        if (!*name || strchr(name, '/') || !strcmp(name, ".") || !strcmp(name, "..")) { errno = EACCES; return -1; }
        if (access("/run/persist/data", F_OK) == 0) {
            if (snprintf(out, n, "/run/persist/data/%s", name) >= (int)n) { errno = ENAMETOOLONG; return -1; }
        } else if (snprintf(out, n, JV_STATE_DIR "/data/%s", name) >= (int)n) { errno = ENAMETOOLONG; return -1; }
        *readonly = 0;
        return 0;
    }
    static const char grp[] = "/denial-fingerprint/uff";
    static const char cache[] = "/var/lib/phonewave-fingerprint/secure-cache";
    if (!strcmp(path, grp)) {
        if (snprintf(out, n, "%s", cache) >= (int)n) { errno = ENAMETOOLONG; return -1; }
        *readonly = 0;
        return 0;
    }
    if (!strncmp(path, grp, sizeof(grp) - 1) && path[sizeof(grp) - 1] == '/') {
        name = path + sizeof(grp);
        if (!*name || strchr(name, '/') || !strcmp(name, ".") || !strcmp(name, "..")) { errno = EACCES; return -1; }
        /* goodix-secure-storage owns the GPFS 0x7000 listener and stores
         * these files as uff-<name> / uff-template-<id> in secure-cache. */
        char mapped[160];
        if (!strncmp(name, "global_finger.db", 16)) {
            if (snprintf(mapped, sizeof(mapped), "uff-%s", name) >= (int)sizeof(mapped)) { errno = ENAMETOOLONG; return -1; }
        } else {
            const char *p = name;
            while (*p >= '0' && *p <= '9') p++;
            if (p == name || strcmp(p, "") && strcmp(p, ".bak") && strcmp(p, ".bak.bak")) { errno = EACCES; return -1; }
            if (snprintf(mapped, sizeof(mapped), "uff-template-%s", name) >= (int)sizeof(mapped)) { errno = ENAMETOOLONG; return -1; }
        }
        if (snprintf(out, n, "%s/%s", cache, mapped) >= (int)n) { errno = ENAMETOOLONG; return -1; }
        *readonly = 0;
        return 0;
    }
    if (!strncmp(path, fp, sizeof(fp) - 1)) {
        name = path + sizeof(fp) - 1;
        if (!strcmp(name, "fingerprint_cali.bin") || !strcmp(name, "fp_cali_serial_number.txt")) {
            if (snprintf(out, n, JV_CALI_DIR "/%s", name) >= (int)n) { errno = ENAMETOOLONG; return -1; }
            *readonly = 1;
            return 0;
        }
        if (!*name || strchr(name, '/') || !strcmp(name, ".") || !strcmp(name, "..")) { errno = EACCES; return -1; }
        if (snprintf(out, n, JV_STATE_DIR "/fingerprint/%s", name) >= (int)n) { errno = ENAMETOOLONG; return -1; }
        *readonly = 0;
        return 0;
    }
    errno = EACCES;
    return -1;
}
static int jv_fd(struct jv_files *f, int handle)
{
    if (handle < 100 || handle > 107 || f->files[handle - 100] < 0) { errno = EBADF; return -1; }
    return f->files[handle - 100];
}
static int jv_open(struct jv_files *f, const char *path, int flags)
{
    char host[256]; int ro = 0;
    fprintf(stderr, "JV FS open path=\"%s\" flags=%#x\n", path, flags);
    if (jv_map(path, host, sizeof(host), &ro)) return -1;
    int acc = flags & O_ACCMODE;
    if ((flags & ~(O_ACCMODE | O_CREAT | O_TRUNC | O_APPEND | O_EXCL | O_NONBLOCK)) ||
        acc == O_ACCMODE || (ro && acc != O_RDONLY) ||
        ((flags & (O_TRUNC | O_APPEND | O_CREAT)) && acc == O_RDONLY)) { errno = EACCES; return -1; }
    int fd = open(host, (flags & ~O_TRUNC) | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (fd < 0) return -1;
    struct stat st;
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size < 0 || (uint64_t)st.st_size > JV_FILE_LIMIT ||
        ((flags & O_TRUNC) && ftruncate(fd, 0))) { int e = errno ? errno : EACCES; close(fd); errno = e; return -1; }
    for (int i = 0; i < 8; i++) {
        if (f->files[i] >= 0) continue;
        f->files[i] = fd;
        return i + 100;
    }
    close(fd); errno = EMFILE; return -1;
}
static int jv_fs_dispatch(struct jv_files *f, void *memory)
{
    unsigned char request[FILE_SERVICE_BUF_LEN];
    memcpy(request, memory, sizeof(request));
    uint32_t command; memcpy(&command, request, 4);
    memset(memory, 0, FILE_SERVICE_BUF_LEN); memcpy(memory, &command, 4);
    int ret = -1; size_t result_offset = 4;
    switch (command) {
    case TZ_FS_MSG_CMD_FILE_OPEN: {
        const tz_file_open_req_t *r = (void *)request;
        ret = jv_open(f, r->pathname, r->flags);
        break;
    }
    case TZ_FS_MSG_CMD_FILE_READ: {
        const tz_file_read_req_t *r = (void *)request;
        tz_file_read_rsp_t *out = memory;
        result_offset = offsetof(tz_file_read_rsp_t, ret);
        int fd = jv_fd(f, r->fd);
        if (fd >= 0 && r->count <= sizeof(out->buf))
            do { ret = read(fd, out->buf, r->count); } while (ret < 0 && errno == EINTR);
        break;
    }
    case TZ_FS_MSG_CMD_FILE_WRITE: {
        const tz_file_write_req_t *r = (void *)request;
        int fd = jv_fd(f, r->fd);
        if (fd >= 0 && r->count <= sizeof(r->buf))
            do { ret = write(fd, r->buf, r->count); } while (ret < 0 && errno == EINTR);
        break;
    }
    case TZ_FS_MSG_CMD_FILE_FSTAT: {
        const tz_file_fstat_req_t *r = (void *)request;
        tz_file_fstat_rsp_t *out = memory;
        result_offset = offsetof(tz_file_fstat_rsp_t, ret);
        int fd = jv_fd(f, r->filedes); struct stat st;
        if (fd >= 0 && !(ret = fstat(fd, &st))) {
            out->buf.st_mode = st.st_mode; out->buf.st_nlink = 1;
            out->buf.st_size = st.st_size; out->buf.st_blksize = st.st_blksize;
            out->buf.st_blocks = st.st_blocks;
        }
        break;
    }
    case TZ_FS_MSG_CMD_FILE_LSTAT: {
        const tz_file_lstat_req_t *r = (void *)request;
        tz_file_lstat_rsp_t *out = memory;
        result_offset = offsetof(tz_file_lstat_rsp_t, ret);
        char host[256]; int ro = 0; struct stat st;
        fprintf(stderr, "JV FS lstat path=\"%s\"\n", r->path);
        if (!jv_map(r->path, host, sizeof(host), &ro) && !(ret = lstat(host, &st))) {
            out->buf.st_mode = st.st_mode; out->buf.st_nlink = st.st_nlink;
            out->buf.st_size = st.st_size; out->buf.st_blksize = st.st_blksize;
            out->buf.st_blocks = st.st_blocks;
        }
        break;
    }
    case TZ_FS_MSG_CMD_FILE_CLOSE: {
        const tz_file_close_req_t *r = (void *)request;
        int fd = jv_fd(f, r->fd);
        if (fd >= 0) { ret = close(fd); f->files[r->fd - 100] = -1; }
        break;
    }
    case TZ_FS_MSG_CMD_FILE_LSEEK: {
        const tz_file_lseek_req_t *r = (void *)request;
        tz_file_lseek_rsp_t *out = memory;
        result_offset = offsetof(tz_file_lseek_rsp_t, ret);
        int fd = jv_fd(f, r->fildes);
        if (fd >= 0) ret = lseek(fd, r->offset, r->whence);
        break;
    }
    case TZ_FS_MSG_CMD_FILE_UNLINK:
    case TZ_FS_MSG_CMD_FILE_UNLINKAT:
    case TZ_FS_MSG_CMD_FILE_REMOVE: {
        const char *pathname = command == TZ_FS_MSG_CMD_FILE_UNLINKAT ?
            ((const tz_file_unlinkat_req_t *)request)->pathname :
            command == TZ_FS_MSG_CMD_FILE_REMOVE ?
            ((const tz_file_remove_req_t *)request)->pathname :
            ((const tz_file_unlink_req_t *)request)->pathname;
        char host[256]; int ro = 0;
        fprintf(stderr, "JV FS unlink path=\"%s\"\n", pathname);
        if (!jv_map(pathname, host, sizeof(host), &ro)) {
            if (ro) errno = EROFS; else ret = unlink(host);
        }
        break;
    }
    case TZ_FS_MSG_CMD_FILE_RENAME: {
        const tz_file_rename_req_t *r = (void *)request;
        char from[256], to[256]; int ro1 = 0, ro2 = 0;
        fprintf(stderr, "JV FS rename \"%s\" -> \"%s\"\n", r->oldfilename, r->newfilename);
        if (!jv_map(r->oldfilename, from, sizeof(from), &ro1) &&
            !jv_map(r->newfilename, to, sizeof(to), &ro2)) {
            if (ro1 || ro2) errno = EROFS; else ret = rename(from, to);
        }
        break;
    }
    case TZ_FS_MSG_CMD_FILE_MKDIR: {
        const tz_file_mkdir_req_t *r = (void *)request;
        char host[256]; int ro = 0;
        fprintf(stderr, "JV FS mkdir path=\"%s\"\n", r->pathname);
        if (!jv_map(r->pathname, host, sizeof(host), &ro)) {
            if (ro) errno = EROFS; else ret = mkdir(host, 0700);
        }
        break;
    }
    case TZ_FS_MSG_CMD_FILE_SYNC: ret = 0; break;
    case TZ_FS_MSG_CMD_FILE_GET_ERRNO: ret = f->last_errno; break;
    default:
        fprintf(stderr, "JV FS unsupported command=%#x\n", command);
        return 2;
    }
    if (ret < 0) f->last_errno = errno;
    memcpy((char *)memory + result_offset, &ret, 4);
    if (ret < 0) fprintf(stderr, "JV FS command=%#x result=%d errno=%d\n", command, ret, f->last_errno);
    return 0;
}
static int jv_gp_map(const char *path, char *host, size_t n, int *ro)
{
    if (path[0] == '/') return jv_map(path, host, n, ro);
    char full[256];
    if (snprintf(full, sizeof(full), "/mnt/vendor/persist/data/%s", path) >= (int)sizeof(full)) { errno = EACCES; return -1; }
    return jv_map(full, host, n, ro);
}
static int jv_gp_dispatch(struct jv_files *f, void *memory)
{
    uint32_t cmd; memcpy(&cmd, memory, 4);
    int is_write = cmd == 1 || cmd == TZ_GPFS_MSG_CMD_DATA_FILE_WRITE || cmd == TZ_GPFS_MSG_CMD_PERSIST_FILE_WRITE;
    if (is_write) {
        const tz_gpfile_write_req_t *w = memory;
        char host[256]; int ro = 0, error = 0; uint32_t written = 0;
        fprintf(stderr, "JV GP write cmd=%#x path=\"%s\" offset=%d count=%u backup=%u\n",
                cmd, w->pathname, w->offset, w->count, w->backup);
        if (jv_gp_map(w->pathname, host, sizeof(host), &ro)) error = errno;
        else if (ro) error = EROFS;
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
        memcpy(memory, &cmd, 4); memcpy((char *)memory + 4, &error, 4);
        memcpy((char *)memory + 8, &written, 4);
        if (error) fprintf(stderr, "JV GP write error=%d written=%u\n", error, written);
        return 0;
    }
    tz_gpfile_read_req_t req;
    memcpy(&req, memory, sizeof(req));
    memset(memory, 0, GPFILE_SERVICE_BUF_LEN);
    tz_gpfile_read_rsp_t *out = memory;
    out->cmd_id = req.cmd_id;
    if (req.cmd_id == TZ_GPFS_MSG_CMD_GPFS_VERSION) {
        tz_gpfile_version_rsp_t *v = memory; v->version = 2; v->err = 0; return 0;
    }
    if (req.cmd_id == 0 || req.cmd_id == TZ_GPFS_MSG_CMD_DATA_FILE_READ ||
        req.cmd_id == TZ_GPFS_MSG_CMD_PERSIST_FILE_READ) {
        char host[256]; int ro = 0, fd = -1;
        fprintf(stderr, "JV GP read cmd=%#x path=\"%s\" offset=%d count=%u\n",
                req.cmd_id, req.pathname, req.offset, req.count);
        if (req.count > GPFILE_SERVICE_BUF_LEN - 0x0c || req.offset < 0) { out->err = EINVAL; return 0; }
        if (jv_gp_map(req.pathname, host, sizeof(host), &ro)) { out->err = errno; return 0; }
        fd = open(host, O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK);
        if (fd < 0) { out->err = errno; return 0; }
        ssize_t n = pread(fd, (unsigned char *)memory + 0x0c, req.count, req.offset);
        out->err = n < 0 ? errno : 0;
        out->num_bytes_read = n < 0 ? 0 : (uint32_t)n;
        close(fd);
        return 0;
    }
    if (req.cmd_id == 2 || req.cmd_id == 3 ||
        req.cmd_id == TZ_GPFS_MSG_CMD_DATA_FILE_REMOVE || req.cmd_id == TZ_GPFS_MSG_CMD_DATA_FILE_RENAME ||
        req.cmd_id == TZ_GPFS_MSG_CMD_PERSIST_FILE_REMOVE || req.cmd_id == TZ_GPFS_MSG_CMD_PERSIST_FILE_RENAME) {
        fprintf(stderr, "JV GP unsupported mutating command=%#x\n", req.cmd_id);
        out->err = EROFS; return 0;
    }
    fprintf(stderr, "JV GP unsupported command=%#x\n", req.cmd_id);
    return 2;
}
static qcomtee_result_t jv_listener_dispatch(struct qcomtee_object *object, qcomtee_op_t op,
                                             struct qcomtee_param *p, int n)
{
    if (op == 1 && !n) return 0;
    if (op || n != 6 || p[0].attr != QCOMTEE_UBUF_OUTPUT || p[1].attr != QCOMTEE_UBUF_OUTPUT ||
        p[1].ubuf.size < 4) return 2;
    for (int i = 2; i < 6; i++) if (p[i].attr != QCOMTEE_OBJREF_OUTPUT) return 2;
    struct jv_listener *l = container_of(object, struct jv_listener, callback);
    void *memory = qcomtee_memory_object_addr(l->memory);
    int ret = l->id == GPFILE_SERVICE_ID ? jv_gp_dispatch(l->files, memory) : jv_fs_dispatch(l->files, memory);
    p[0].ubuf.addr = NULL; p[0].ubuf.size = 0;
    l->is64 = 1; p[1].ubuf.addr = &l->is64; p[1].ubuf.size = 4;
    for (int i = 2; i < 6; i++) p[i].object = NULL;
    return ret;
}
static int jv_listener_supported(qcomtee_op_t op) { return op <= 1 || op == QCOMTEE_OBJREF_OP_RELEASE; }
static void jv_listener_release(struct qcomtee_object *o)
{
    struct jv_listener *l = container_of(o, struct jv_listener, callback);
    if (l->memory) qcomtee_memory_object_release(l->memory);
    free(l);
}
static void jv_listener_error(struct qcomtee_object *o, int e) { (void)o; if (e) fprintf(stderr, "JV listener error=%d\n", e); }
static struct qcomtee_object_ops jv_listener_ops = { .release = jv_listener_release,
    .dispatch = jv_listener_dispatch, .error = jv_listener_error, .supported = jv_listener_supported };
static void *jv_listener_worker(void *root)
{
    for (;;) { pthread_testcancel(); if (qcomtee_object_process_one(root)) break; }
    return NULL;
}
static int jv_storage_start(struct jv_files *f, struct qcomtee_object *root, struct qcomtee_object *env)
{
    memset(f, 0, sizeof(*f));
    for (int i = 0; i < 8; i++) f->files[i] = -1;
    const char *dirs[] = { JV_STATE_DIR, JV_STATE_DIR "/data", JV_STATE_DIR "/fingerprint" };
    for (size_t i = 0; i < sizeof(dirs) / sizeof(dirs[0]); i++) {
        if (mkdir(dirs[i], 0700) && errno != EEXIST) { perror(dirs[i]); return -1; }
        struct stat st;
        if (lstat(dirs[i], &st) || !S_ISDIR(st.st_mode) || st.st_uid != 0 || (st.st_mode & 077)) {
            fprintf(stderr, "unsafe state dir %s\n", dirs[i]); return -1;
        }
    }
    uint32_t id = 87;
    struct qcomtee_param args[] = { input(&id, 4), object_out() };
    if (invoke(env, "open IRegisterListenerCBO", 0, args, 2)) return -1;
    f->registration = args[1].object;
    int registered = 0;
    for (int i = 0; i < 2; i++) {
        struct jv_listener *l = calloc(1, sizeof(*l));
        if (!l) return -1;
        l->files = f;
        l->id = i ? GPFILE_SERVICE_ID : FILE_SERVICE_ID;
        l->size = i ? GPFILE_SERVICE_BUF_LEN : FILE_SERVICE_BUF_LEN;
        if (qcomtee_object_cb_init(&l->callback, &jv_listener_ops, root)) return -1;
        if (qcomtee_memory_object_alloc(l->size, root, &l->memory)) return -1;
        memset(qcomtee_memory_object_addr(l->memory), 0, l->size);
        qcomtee_object_refs_inc(&l->callback);
        struct qcomtee_param reg[] = { input(&l->id, 4), object_in(&l->callback), object_in(l->memory) };
        qcomtee_result_t result = UINT32_MAX;
        int ret = qcomtee_object_invoke(f->registration, 0, reg, 3, &result);
        if (ret || result) {
            if (ret) qcomtee_object_refs_dec(&l->callback);
            /* goodix-secure-storage owns the GPFS listener (0x7000) while
             * encryption needs it. Keep our own file-service listener (0xa)
             * for the TA's calibration/fingerprint database files. */
            if (i == 1 && access("/run/goodix-secure-storage/gpfs", F_OK) == 0) {
                fprintf(stderr, "GPFS listener %#x served by goodix-secure-storage\n", l->id);
                break;
            }
            fprintf(stderr, "register listener %#x failed (ret=%d result=%u)\n", l->id, ret, result);
            return -1;
        }
        f->listeners[i] = l;
        registered++;
    }
    if (!registered) {
        qcomtee_object_refs_dec(&f->registration);
        f->registration = NULL;
        return 0;
    }
    if (pthread_create(&f->worker, NULL, jv_listener_worker, root)) return -1;
    f->started = 1;
    return 0;
}
static void jv_storage_stop(struct jv_files *f)
{
    if (f->registration) { qcomtee_object_refs_dec(f->registration); f->registration = NULL; }
    if (f->started) { pthread_cancel(f->worker); pthread_join(f->worker, NULL); f->started = 0; }
    for (int i = 0; i < 2; i++) if (f->listeners[i]) { qcomtee_object_refs_dec(&f->listeners[i]->callback); f->listeners[i] = NULL; }
    for (int i = 0; i < 8; i++) if (f->files[i] >= 0) { close(f->files[i]); f->files[i] = -1; }
}

/* ---- TA transport ---------------------------------------------------- */
static struct qcomtee_object *jv_load_app(struct qcomtee_object *root, struct qcomtee_object *loader,
                                         const char *name, const char *path)
{
    struct qcomtee_object *memory = NULL, *app = NULL;
    FILE *f = fopen(path, "rb");
    if (!f) { perror(path); return NULL; }
    if (fseek(f, 0, SEEK_END)) goto out;
    long size = ftell(f);
    if (size < 64 || size > 32 * 1024 * 1024 || fseek(f, 0, SEEK_SET)) goto out;
    if (qcomtee_memory_object_alloc((size_t)size, root, &memory)) goto out;
    void *p = qcomtee_memory_object_addr(memory);
    if (fread(p, 1, size, f) != (size_t)size || memcmp(p, "\177ELF\002\001", 6)) goto out;
    struct qcomtee_param args[] = { input((void *)name, strlen(name)), object_in(memory), object_out() };
    if (!invoke(loader, name, 0, args, 3)) app = args[2].object;
out:
    fclose(f);
    if (memory) qcomtee_memory_object_release(memory);
    return app;
}

static int jv_identify(struct qcomtee_object *root, struct qcomtee_object *spi, char *sensor, size_t sensor_size)
{
    struct qcomtee_object *memory = NULL;
    int ret = -1;
    uint32_t request[16] = {0}, request_out[16] = {0}, response[16] = {0};
    uint32_t offsets[4] = {4, 0, 0, 0}, is64 = 1;
    if (qcomtee_memory_object_alloc(4096, root, &memory)) return -1;
    uint32_t *packet = qcomtee_memory_object_addr(memory);
    memset(packet, 0, 4096);
    packet[1] = UINT32_MAX; packet[6] = 0x198;
    struct timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts);
    uint64_t us = (uint64_t)ts.tv_sec * 1000000 + ts.tv_nsec / 1000;
    memcpy((char *)packet + 0x10, &us, sizeof(us));
    request[0] = 0x198;
    struct qcomtee_param args[] = {
        input(request, sizeof(request)), input(response, sizeof(response)),
        input(offsets, sizeof(offsets)), input(&is64, sizeof(is64)),
        output(request_out, sizeof(request_out)), output(response, sizeof(response)),
        object_in(memory), object_in(NULL), object_in(NULL), object_in(NULL)
    };
    if (invoke(spi, "UFF SPI selection", 0, args, 10)) goto out;
    uint32_t count = packet[0xbc / 4];
    if (packet[2] || count < 1 || count > 6) { fprintf(stderr, "SPI selection status=%u count=%u\n", packet[2], count); goto out; }
    for (uint32_t i = 0; i < count; i++) {
        const char *s = (const char *)packet + 0xd8 + 32 * i;
        fprintf(stderr, "UFF candidate %u ta_id=%u sensor=%.32s\n", i, packet[0xc0 / 4 + i], s);
        if (i == 0) snprintf(sensor, sensor_size, "%.32s", s);
    }
    ret = 0;
out:
    qcomtee_memory_object_release(memory);
    return ret;
}

/* One shared-buffer command. Returns the TA status (0 success). Plain length framing on the shared UFF request. */
static int uff_command(struct qcomtee_object *root, struct qcomtee_object *app,
                       uint32_t *packet, size_t size)
{
    struct qcomtee_object *memory = NULL;
    uint32_t req[16] = {0}, req_out[16] = {0}, rsp[16] = {0};
    uint32_t offsets[4] = {4, 0, 0, 0}, is64 = 1;
    int ret = -1;
    size_t allocation = (size + 4095) & ~(size_t)4095;
    if (qcomtee_memory_object_alloc(allocation, root, &memory)) return -1;
    void *mapping = qcomtee_memory_object_addr(memory);
    struct timespec now; clock_gettime(CLOCK_MONOTONIC, &now);
    uint64_t us = (uint64_t)now.tv_sec * 1000000 + now.tv_nsec / 1000;
    memcpy((char *)packet + 0x10, &us, 8);
    req[0] = (uint32_t)size;
    packet[6] = (uint32_t)size; packet[7] = 0;
    memset(mapping, 0, allocation); memcpy(mapping, packet, size);
    struct qcomtee_param args[] = {
        input(req, 64), input(rsp, 64), input(offsets, 16), input(&is64, 4),
        output(req_out, 64), output(rsp, 64),
        object_in(memory), object_in(NULL), object_in(NULL), object_in(NULL)
    };
    if (uff_heartbeat) uff_heartbeat();
    if (invoke(app, "UFF sendRequest", 0, args, 10)) goto out;
    if (args[5].ubuf.size < 20) goto out;
    memcpy(packet, mapping, size);
    if (packet[0] == 2) {
        fprintf(stderr, "JV cmd=%u rsp:", packet[1]);
        for (int i = 0; i < 16; i++) fprintf(stderr, " %08x", rsp[i]);
        fprintf(stderr, "\nJV cmd=%u data:", packet[1]);
        for (int i = 0; i < 48; i++) fprintf(stderr, " %08x", packet[i]);
        fprintf(stderr, "\n");
        fprintf(stderr, "JV cmd=%u map:", packet[1]);
        int shown = 0;
        for (int i = 0; i < 1024 && shown < 64; i++) {
            uint32_t v = ((uint32_t *)mapping)[i];
            if (v) { fprintf(stderr, " %x=%08x", i * 4, v); shown++; }
        }
        fprintf(stderr, "\nJV cmd=%u args: req_out:", packet[1]);
        for (int i = 0; i < 16; i++) fprintf(stderr, " %08x", req_out[i]);
        fprintf(stderr, " req:");
        for (int i = 0; i < 16; i++) fprintf(stderr, " %08x", req[i]);
        fprintf(stderr, " offs=%u,%u,%u,%u is64=%u\n", offsets[0], offsets[1], offsets[2], offsets[3], is64);
        fprintf(stderr, "JV cmd=%u ubufs: a0=%p s0=%zu a1=%p s1=%zu a4=%p s4=%zu a5=%p s5=%zu rsp=%p\n",
                packet[1], args[0].ubuf.addr, args[0].ubuf.size, args[1].ubuf.addr, args[1].ubuf.size,
                args[4].ubuf.addr, args[4].ubuf.size, args[5].ubuf.addr, args[5].ubuf.size, (void *)rsp);
        if (args[5].ubuf.addr && args[5].ubuf.addr != (void *)rsp) {
            fprintf(stderr, "JV cmd=%u a5data:", packet[1]);
            for (int i = 0; i < 32; i++) fprintf(stderr, " %08x", ((uint32_t *)args[5].ubuf.addr)[i]);
            fprintf(stderr, "\n");
        }
    }
    if (packet[0] == 2) {
        int32_t qres = (int32_t)rsp[4];
        if (qres != 0 && qres != 0x65) ret = qres ? qres : (int32_t)packet[2];
        else ret = (int32_t)packet[2];
    } else {
        ret = ((int32_t)packet[2] == 0 || (int32_t)packet[2] == 0x65 || (int32_t)rsp[4] == 0x65) ? 0 : (int32_t)packet[2];
    }
    if (ret) fprintf(stderr, "UFF module=%u command=%u failed status=%d rsp=%d\n",
                     packet[0], packet[1], ret, (int32_t)rsp[4]);
out:
    qcomtee_memory_object_release(memory);
    if (uff_heartbeat) uff_heartbeat();
    return ret;
}

static int jv_km64_send(struct qcomtee_object *km, void *req, size_t req_len,
                        void *resp, size_t resp_cap, size_t *out_len)
{
    uint32_t is64 = 1;
    struct qcomtee_param send_args[] = {
        input(req, req_len), input(resp, resp_cap),
        input(&is64, 0), input(&is64, 4),
        output(req, req_len), output(resp, resp_cap),
        object_in(NULL), object_in(NULL), object_in(NULL), object_in(NULL)
    };
    int ret = invoke(km, "keymaster64 sendRequest", 0, send_args, 10);
    *out_len = ret ? 0 : send_args[5].ubuf.size;
    return ret;
}
static int32_t jv_le32(const void *p) { uint32_t v; memcpy(&v, p, 4); return (int32_t)v; }

/* Parse the keymaster64 TA's 0x205/2 response, then forward the whole
 * 256-byte response to uff_jv as SET_HMACKEY, exactly like the HAL. If the
 * auth-token key is not ready, negotiate the single-participant sharing as
 * the giulia mainline work documented (0x220e GET, 0x220f COMPUTE). */
static int jv_set_hmac_key(struct qcomtee_object *root, struct qcomtee_object *app)
{
    if (!uff_app_loader || !uff_km_path[0]) return -1;
    FILE *f = fopen(uff_km_path, "rb");
    if (!f) { perror(uff_km_path); return -1; }
    if (fseek(f, 0, SEEK_END)) { fclose(f); return -1; }
    long size = ftell(f);
    if (size < 64 || size > 4 * 1024 * 1024 || fseek(f, 0, SEEK_SET)) { fclose(f); return -1; }
    unsigned char *elf = malloc((size_t)size);
    if (!elf) { fclose(f); return -1; }
    if (fread(elf, 1, (size_t)size, f) != (size_t)size || memcmp(elf, "\177ELF\002\001", 6)) { free(elf); fclose(f); return -1; }
    fclose(f);
    char dist[64] = {0};
    struct qcomtee_param load_args[] = {
        input(elf, (size_t)size), input((void *)"keymaster64", 13), output(dist, sizeof(dist)), object_out()
    };
    int lret = invoke(uff_app_loader, "load keymaster64", 1, load_args, 4);
    if (lret || !load_args[3].object) { free(elf); fprintf(stderr, "keymaster64 load failed (%d)\n", lret); return -1; }
    free(elf);
    struct qcomtee_object *km = load_args[3].object;
    unsigned char *resp = calloc(1, 4096), *req = calloc(1, 4096);
    size_t out = 0;
    int32_t km_status = -1, off = 0, len = 0;
    int sret = -1;
    if (!resp || !req) goto done;
    uint32_t getreq[2] = { 0x205, 2 };
    /* OneKeyMint/keymaster64 init sequence before the auth-token-key query. */
    for (int step = 0; step < 5; step++) {
        uint32_t *q = (uint32_t *)req;
        size_t qlen = 0;
        memset(req, 0, 4096);
        if (step == 0) { q[0] = 0x200; qlen = 4; }
        else if (step == 1) { q[0] = 0x207; q[1] = 4; q[2] = 5; q[3] = 4; q[4] = 5; qlen = 24; }
        else if (step == 2) { q[0] = 0x215; qlen = 12; }
        else if (step == 3) { q[0] = 0x3121; memcpy(req + 4, "\xa1\x0b\x18\xc8", 4); qlen = 8; }
        else {
            static const unsigned char params[] = {
                0xa4, 0x16, 0x03,
                0x1a, 0x30, 0x00, 0x02, 0xc1, 0x00,
                0x1a, 0x30, 0x00, 0x02, 0xc2, 0x00,
                0x1a, 0x30, 0x00, 0x02, 0xce, 0x00
            };
            q[0] = 0x2116; memcpy(req + 4, params, sizeof(params)); qlen = 4 + sizeof(params);
        }
        memset(resp, 0, 4096); out = 0;
        sret = jv_km64_send(km, req, qlen, resp, 4096, &out);
        int32_t is = (!sret && out >= 12) ? jv_le32(resp) : -1;
        fprintf(stderr, "keymaster64 init 0x%x ret=%d status=%d\n", q[0], sret, is);
    }
    sret = jv_km64_send(km, getreq, 8, resp, 4096, &out);
    km_status = (!sret && out >= 12) ? jv_le32(resp) : -1;
    if (!sret) { off = jv_le32(resp + 4); len = jv_le32(resp + 8); }
    fprintf(stderr, "keymaster64 0x205/2 ret=%d out=%zu status=%d off=%d len=%d\n", sret, out, km_status, off, len);
    if (!sret && km_status != 0) {
        uint32_t *g = (uint32_t *)req;
        memset(req, 0, 4096); g[0] = 0x220e; g[1] = 4;
        memset(resp, 0, 4096); out = 0;
        sret = jv_km64_send(km, req, 8, resp, 4096, &out);
        int32_t gs = (!sret && out >= 8) ? jv_le32(resp) : -1;
        uint32_t glen = (gs == 0) ? (uint32_t)jv_le32(resp + 4) : 0;
        fprintf(stderr, "keymaster64 0x220e ret=%d out=%zu status=%d len=%u\n", sret, out, gs, glen);
        unsigned char seed[32] = {0}, nonce[32] = {0};
        int have_params = 0;
        if (!sret && gs == 0 && glen == 73 && 8 + glen <= out) {
            const unsigned char *d = resp + 8;
            if (d[0] == 0xa2 && d[1] == 0x18 && d[2] == 0x29 && d[3] == 0x58 && d[4] == 0x20 &&
                d[37] == 0x18 && d[38] == 0x2a && d[39] == 0x58 && d[40] == 0x20) {
                memcpy(seed, d + 5, 32);
                memcpy(nonce, d + 41, 32);
                have_params = 1;
            }
        }
        if (have_params) {
            for (int variant = 0; variant < 2; variant++) {
                unsigned char raw[0x48];
                size_t raw_len = variant == 0 ? 0x48 : 0x40;
                memset(raw, 0, sizeof(raw));
                memcpy(raw, seed, 32);
                memcpy(raw + 32, nonce, 32);
                if (variant == 0) {
                    uint64_t seed_len = 32;
                    memcpy(raw + 64, &seed_len, 8);
                }
                memset(req, 0, 4096);
                g = (uint32_t *)req;
                g[0] = 0x220f;
                unsigned char *cbor = req + 4;
                size_t c = 0;
                cbor[c++] = 0xa1; cbor[c++] = 0x18; cbor[c++] = 0x2b;
                cbor[c++] = 0x58; cbor[c++] = (unsigned char)raw_len;
                memcpy(cbor + c, raw, raw_len); c += raw_len;
                memset(resp, 0, 4096); out = 0;
                sret = jv_km64_send(km, req, 4 + c, resp, 4096, &out);
                int32_t cs = (!sret && out >= 8) ? jv_le32(resp) : -1;
                uint32_t clen = (cs == 0) ? (uint32_t)jv_le32(resp + 4) : 0;
                fprintf(stderr, "keymaster64 0x220f cbor %s ret=%d out=%zu status=%d len=%u\n",
                        variant == 0 ? "0x48" : "0x40", sret, out, cs, clen);
                if (!sret && cs == 0) {
                    memset(resp, 0, 4096); out = 0;
                    sret = jv_km64_send(km, getreq, 8, resp, 4096, &out);
                    km_status = (!sret && out >= 12) ? jv_le32(resp) : -1;
                    off = (!sret && out >= 12) ? jv_le32(resp + 4) : 0;
                    len = (!sret && out >= 12) ? jv_le32(resp + 8) : 0;
                    fprintf(stderr, "keymaster64 retry 0x205/2 ret=%d out=%zu status=%d off=%d len=%d\n",
                            sret, out, km_status, off, len);
                    if (!sret && km_status == 0 && len > 0) break;
                }
            }
            explicit_bzero(seed, sizeof(seed)); explicit_bzero(nonce, sizeof(nonce));
        }
    }
done:
    {
        int uret = invoke(km, "unload keymaster64", 2, NULL, 0);
        qcomtee_object_refs_dec(km);
        if (uret) fprintf(stderr, "keymaster64 unload failed\n");
    }
    int result = -1;
    if (!sret && km_status == 0 && len > 0 && (uint32_t)(off + len) <= 256 && off >= 0) {
        uint32_t msg[0x130 / 4] = { 2, 0x7e4 };
        memcpy((char *)msg + 0x30, resp, 256);
        int st = uff_command(root, app, msg, sizeof(msg));
        fprintf(stderr, "SET_HMACKEY status=%d\n", st);
        explicit_bzero(msg, sizeof(msg));
        result = st ? -1 : 0;
    }
    if (resp) explicit_bzero(resp, 4096);
    if (req) explicit_bzero(req, 4096);
    free(resp); free(req);
    return result;
}

static int jv_load_calibration(struct qcomtee_object *root, struct qcomtee_object *app)
{
    const char *path = JV_CALI_DIR "/fingerprint_cali.bin";
    struct stat st;
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW), ret = -1;
    unsigned char *data = NULL;
    if (fd < 0) { perror("factory calibration"); return -1; }
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_uid != 0 || (st.st_mode & 022) ||
        st.st_size <= 0 || st.st_size > 4 * 1024 * 1024) goto out;
    size_t size = (size_t)st.st_size, done = 0;
    data = malloc(size);
    if (!data) goto out;
    while (done < size) {
        ssize_t n = read(fd, data + done, size - done);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) goto out;
        done += (size_t)n;
    }
    for (size_t offset = 0; offset < size;) {
        size_t count = size - offset;
        if (count > 1024 * 1024) count = 1024 * 1024;
        size_t bytes = count + 0x38;
        uint32_t *packet = calloc(1, bytes);
        if (!packet) goto out;
        packet[0] = 5; packet[1] = 0x15;
        packet[8] = (uint32_t)size; packet[9] = (uint32_t)offset; packet[12] = (uint32_t)count;
        memcpy((char *)packet + 0x34, data + offset, count);
        int status = uff_command(root, app, packet, bytes);
        explicit_bzero(packet, bytes); free(packet);
        if (status) goto out;
        offset += count;
    }
    ret = 0;
out:
    if (data) { explicit_bzero(data, (size_t)st.st_size); free(data); }
    close(fd);
    return ret;
}

static int prepare_sensor(struct qcomtee_object *root, struct qcomtee_object *app)
{
    const char *project = "24811", *panel = "BOE", *extra = "NULL";
    uint32_t config[0xb0 / 4] = { 2, 0x834 };
    memcpy((char *)config + 0x30, project, strlen(project) + 1);
    memcpy((char *)config + 0x50, panel, strlen(panel) + 1);
    memcpy((char *)config + 0x70, uff_sensor_name, strlen(uff_sensor_name) + 1);
    memcpy((char *)config + 0x90, extra, strlen(extra) + 1);
    int dbg = getenv("JV_DEBUG") != NULL;
    if (uff_command(root, app, config, sizeof(config))) { fprintf(stderr, "INIT_TA_CONFIG failed\n"); if (!dbg) return -1; }
    uint32_t init[0x1c0 / 4] = { 2, 0x7d0 };
    if (uff_command(root, app, init, sizeof(init))) { fprintf(stderr, "FPCORE INIT failed\n"); if (!dbg) return -1; }
    struct stat st;
    const char *norm = JV_STATE_DIR "/data/jv_normalized_calibration.bin";
    if (stat(norm, &st)) {
        fprintf(stderr, "importing factory calibration\n");
        if (jv_load_calibration(root, app)) { fprintf(stderr, "calibration import failed\n"); if (!dbg) return -1; }
        uint32_t init2[0x1c0 / 4] = { 2, 0x7d0 };
        if (uff_command(root, app, init2, sizeof(init2))) { fprintf(stderr, "FPCORE REINIT failed\n"); if (!dbg) return -1; }
    }
    if (jv_set_hmac_key(root, app)) fprintf(stderr, "HMAC key setup failed (continuing)\n");
    return 0;
}

typedef int (*uff_operation_fn)(struct qcomtee_object *, struct qcomtee_object *, void *);
static int uff_run_device(const char *mode, const char *firmware,
                          uff_operation_fn operation, void *opaque)
{
    struct qcomtee_object *root = NULL, *env = NULL, *loader = NULL, *spi = NULL, *app = NULL;
    struct jv_files files = {0};
    int ret = 1, control = -1, owned = 0, files_started = 0;
    uff_cleanup_ok = 1;
    int standby = !strcmp(mode, "--standby");
    int database = !strcmp(mode, "--database");
    int prepare = standby || database || !strcmp(mode, "--prepare");
    int inspect = prepare || !strcmp(mode, "--inspect");
    int query = inspect || !strcmp(mode, "--identify");
    char spi_path[1024];
    if (device_identity()) { fputs("No OPLUS UFF sensor driver\n", stderr); return 1; }
    snprintf(spi_path, sizeof(spi_path), "%s", firmware);
    char *slash = strrchr(spi_path, '/');
    if (slash) {
        snprintf(slash + 1, sizeof(spi_path) - (size_t)(slash + 1 - spi_path), "uff_spi.elf");
        snprintf(uff_km_path, sizeof(uff_km_path), "%s", firmware);
        char *ks = strrchr(uff_km_path, '/');
        snprintf(ks + 1, sizeof(uff_km_path) - (size_t)(ks + 1 - uff_km_path), "keymaster64.elf");
    } else {
        snprintf(spi_path, sizeof(spi_path), "uff_spi.elf");
        snprintf(uff_km_path, sizeof(uff_km_path), "keymaster64.elf");
    }
    setvbuf(stderr, NULL, _IONBF, 0); setvbuf(stdout, NULL, _IONBF, 0);
    root = qcomtee_object_root_init("/dev/tee0", tee_call, NULL, NULL);
    if (!root) goto out;
    uint32_t uid = geteuid();
    const char client[] = "hummer-jv-worker";
    unsigned char cred[] = { 0xa2, 1, 0x1a, uid >> 24, uid >> 16, uid >> 8, uid, 3,
                             (unsigned char)(0x60 + sizeof(client) - 1) };
    unsigned char cred_full[sizeof(cred) + sizeof(client) - 1];
    memcpy(cred_full, cred, sizeof(cred));
    memcpy(cred_full + sizeof(cred), client, sizeof(client) - 1);
    struct qcomtee_param reg[] = { input(cred_full, sizeof(cred_full)), object_out() };
    if (invoke(root, "registerLegacy", 1, reg, 2)) goto out;
    env = reg[1].object;
    uint32_t id = 122;
    struct qcomtee_param open_args[] = { input(&id, 4), object_out() };
    if (invoke(env, "open IQSEEComCompatAppLoader", 0, open_args, 2)) goto out;
    loader = open_args[1].object;
    if (!query) { ret = 0; goto out; }
    int tee_fp = access("/dev/tee_fp", R_OK | W_OK) == 0;
    const char *control_path = tee_fp ? "/dev/tee_fp" : "/dev/fingerprint_dev";
    control = open(control_path, O_RDWR | O_CLOEXEC | O_NOFOLLOW);
    if (control < 0) { perror("fingerprint control"); goto out; }
    uff_power_control = control;
    if (!standby && ioctl(control, tee_fp ? TEE_FP_IOC_ENABLE_POWER : UFF_FP_IOC_ENABLE_POWER)) { perror("fingerprint power"); goto out; }
    spi = jv_load_app(root, loader, "uff_spi", spi_path);
    if (!spi) { fprintf(stderr, "load uff_spi failed (%s)\n", spi_path); goto out; }
    if (jv_identify(root, spi, uff_sensor_name, sizeof(uff_sensor_name))) { fprintf(stderr, "uff_spi identify failed\n"); goto out; }
    if (invoke(spi, "unload uff_spi", 2, NULL, 0)) { fprintf(stderr, "unload uff_spi failed\n"); goto out; }
    qcomtee_object_refs_dec(spi); spi = NULL;
    usleep(100000);
    if (prepare && jv_storage_start(&files, root, env)) { fprintf(stderr, "listener setup failed\n"); goto out; }
    files_started = prepare;
    uff_app_loader = loader;
    app = jv_load_app(root, loader, "uff_jv", firmware);
    if (!app) { fprintf(stderr, "load uff_jv failed\n"); goto out; }
    owned = 1;
    if (standby) ret = 0;
    else if (prepare) ret = prepare_sensor(root, app) ? 1 : 0;
    else if (inspect) {
        const char *project = "24811", *panel = "BOE", *extra = "NULL";
        uint32_t config[0xb0 / 4] = { 2, 0x834 };
        memcpy((char *)config + 0x30, project, strlen(project) + 1);
        memcpy((char *)config + 0x50, panel, strlen(panel) + 1);
        memcpy((char *)config + 0x70, uff_sensor_name, strlen(uff_sensor_name) + 1);
        memcpy((char *)config + 0x90, extra, strlen(extra) + 1);
        ret = uff_command(root, app, config, sizeof(config)) ? 1 : 0;
    } else ret = 0;
    if (!ret && operation) ret = operation(root, app, opaque) ? 1 : 0;
out:
    if (owned && invoke(app, "unload uff_jv", 2, NULL, 0)) { fprintf(stderr, "unload uff_jv failed\n"); ret = 1; uff_cleanup_ok = 0; }
    if (app) qcomtee_object_refs_dec(app);
    if (spi) qcomtee_object_refs_dec(spi);
    if (files_started) jv_storage_stop(&files);
    if (control >= 0) {
        if (ioctl(control, tee_fp ? TEE_FP_IOC_DISABLE_POWER : UFF_FP_IOC_DISABLE_POWER)) { perror("fingerprint power off"); ret = 1; uff_cleanup_ok = 0; }
        close(control); uff_power_control = -1;
    }
    if (loader) qcomtee_object_refs_dec(loader);
    if (env) qcomtee_object_refs_dec(env);
    if (root) qcomtee_object_refs_dec(root);
    return ret;
}
#endif


