/* SPDX-License-Identifier: GPL-2.0-only */
/* Diagnostic for the OnePlus UFF stack on hummer (uff_spi + uff_jv).
 * Loads uff_spi, runs the 0x198 chip-selection query, unloads it, then
 * loads uff_jv and sends INIT_TA_CONFIG / GET_DCSINFO / INIT. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdarg.h>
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

static struct qcomtee_param in(void *p, size_t n)
{ return (struct qcomtee_param){.attr=QCOMTEE_UBUF_INPUT,.ubuf={p,n}}; }
static struct qcomtee_param out(void *p, size_t n)
{ return (struct qcomtee_param){.attr=QCOMTEE_UBUF_OUTPUT,.ubuf={p,n}}; }
static struct qcomtee_param obj(struct qcomtee_object *p)
{ return (struct qcomtee_param){.attr=QCOMTEE_OBJREF_INPUT,.object=p}; }
static struct qcomtee_param newobj(void)
{ return (struct qcomtee_param){.attr=QCOMTEE_OBJREF_OUTPUT}; }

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
    fprintf(stderr, "%s: transport=%d service=%d\n", what, ret, (int32_t)result);
    return ret ? -1 : (int32_t)result;
}

static struct qcomtee_object *load_app(struct qcomtee_object *root,
                                      struct qcomtee_object *loader,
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
    struct qcomtee_param args[] = { in((void *)name, strlen(name)), obj(memory), newobj() };
    if (!invoke(loader, name, 0, args, 3)) app = args[2].object;
out:
    fclose(f);
    if (memory) qcomtee_memory_object_release(memory);
    return app;
}

/* Shared-buffer command. The giulia uff_jv capture shows QSEECom word 0 is
 * 0xf000 + total length for fpcore commands and plain length for the
 * 0x834/0x835 config queries; the shared buffer capacity (packet[6]) is the
 * exact length the TA checks. */
static int uff_command(struct qcomtee_object *root, struct qcomtee_object *app,
                       uint32_t *packet, size_t size, int qsee_override)
{
    struct qcomtee_object *memory = NULL;
    uint32_t req[16] = {0}, req_out[16] = {0}, rsp[16] = {0};
    uint32_t offsets[4] = {4, 0, 0, 0}, is64 = 1;
    int ret = -1;
    size_t allocation = (size + 4095) & ~(size_t)4095;
    if (qcomtee_memory_object_alloc(allocation, root, &memory)) return -1;
    void *mapping = qcomtee_memory_object_addr(memory);
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    uint64_t us = (uint64_t)now.tv_sec * 1000000 + now.tv_nsec / 1000;
    memcpy((char *)packet + 0x10, &us, 8);
    if (qsee_override >= 0) req[0] = (uint32_t)qsee_override;
    else if (packet[0] == 2 && packet[1] < 2100 && packet[1] >= 1000) req[0] = 0xf000 + (uint32_t)size;
    else req[0] = (uint32_t)size;
    packet[6] = (uint32_t)size; packet[7] = req[0] & 0xf000;
    memset(mapping, 0, allocation); memcpy(mapping, packet, size);
    struct qcomtee_param args[] = {
        in(req, 64), in(rsp, 64), in(offsets, 16), in(&is64, 4),
        out(req_out, 64), out(rsp, 64),
        obj(memory), obj(NULL), obj(NULL), obj(NULL)
    };
    fprintf(stderr, "UFF module=%u command=%u size=%zu qsee=%u\n", packet[0], packet[1], size, req[0]);
    struct timespec t0, t1; clock_gettime(CLOCK_MONOTONIC, &t0);
    if (invoke(app, "UFF sendRequest", 0, args, 10)) goto out;
    if (args[5].ubuf.size < 20) goto out;
    memcpy(packet, mapping, size);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    ret = (int32_t)rsp[4];
    fprintf(stderr, "UFF status=%d packet_status=%u duration_ms=%.3f\n", ret, packet[2],
            (t1.tv_sec - t0.tv_sec) * 1000.0 + (t1.tv_nsec - t0.tv_nsec) / 1000000.0);
out:
    qcomtee_memory_object_release(memory);
    return ret;
}

#include "hummer-fp-files.h"

struct probe_listener {
    struct qcomtee_object callback;
    struct qcomtee_object *memory;
    size_t size;
    uint32_t id, is64;
};
static qcomtee_result_t listener_dispatch(struct qcomtee_object *object, qcomtee_op_t op,
                                          struct qcomtee_param *p, int n)
{
    if (op == 1 && !n) return 0;
    if (op || n != 6 || p[0].attr != QCOMTEE_UBUF_OUTPUT || p[1].attr != QCOMTEE_UBUF_OUTPUT || p[1].ubuf.size < 4) return 2;
    for (int i = 2; i < 6; i++) if (p[i].attr != QCOMTEE_OBJREF_OUTPUT) return 2;
    struct probe_listener *l = container_of(object, struct probe_listener, callback);
    void *memory = qcomtee_memory_object_addr(l->memory);
    int ret = l->id == GPFILE_SERVICE_ID ? hg_dispatch(memory) : hfs_dispatch(memory);
    p[0].ubuf.addr = NULL; p[0].ubuf.size = 0;
    l->is64 = 1; p[1].ubuf.addr = &l->is64; p[1].ubuf.size = 4;
    for (int i = 2; i < 6; i++) p[i].object = NULL;
    return ret;
}
static int listener_supported(qcomtee_op_t op) { return op <= 1 || op == QCOMTEE_OBJREF_OP_RELEASE; }
static void listener_release(struct qcomtee_object *o)
{
    struct probe_listener *l = container_of(o, struct probe_listener, callback);
    if (l->memory) qcomtee_memory_object_release(l->memory);
    free(l);
}
static void listener_error(struct qcomtee_object *o, int e) { (void)o; if (e) fprintf(stderr, "listener error=%d\n", e); }
static struct qcomtee_object_ops listener_ops = { .release = listener_release, .dispatch = listener_dispatch,
    .error = listener_error, .supported = listener_supported };
static void *listener_worker(void *root)
{
    for (;;) { pthread_testcancel(); if (qcomtee_object_process_one(root)) break; }
    return NULL;
}
struct probe_files { struct qcomtee_object *registration; struct probe_listener *listeners[2]; pthread_t thread; int started; };
static int files_start(struct probe_files *f, struct qcomtee_object *root, struct qcomtee_object *env)
{
    uint32_t id = 87;
    struct qcomtee_param args[] = { in(&id, 4), newobj() };
    if (invoke(env, "open IRegisterListenerCBO", 0, args, 2)) return -1;
    f->registration = args[1].object;
    if (pthread_create(&f->thread, NULL, listener_worker, root)) return -1;
    f->started = 1;
    for (int i = 0; i < 2; i++) {
        struct probe_listener *l = calloc(1, sizeof(*l));
        if (!l) return -1;
        l->id = i ? GPFILE_SERVICE_ID : FILE_SERVICE_ID;
        l->size = i ? GPFILE_SERVICE_BUF_LEN : FILE_SERVICE_BUF_LEN;
        if (qcomtee_object_cb_init(&l->callback, &listener_ops, root)) return -1;
        f->listeners[i] = l;
        if (qcomtee_memory_object_alloc(l->size, root, &l->memory)) return -1;
        memset(qcomtee_memory_object_addr(l->memory), 0, l->size);
        qcomtee_object_refs_inc(&l->callback);
        struct qcomtee_param reg[] = { in(&l->id, 4), obj(&l->callback), obj(l->memory) };
        qcomtee_result_t status = UINT32_MAX;
        int r = qcomtee_object_invoke(f->registration, 0, reg, 3, &status);
        fprintf(stderr, "register listener %#x: transport=%d service=%d\n", l->id, r, (int32_t)status);
        if (r) qcomtee_object_refs_dec(&l->callback);
        if (r || status) return -1;
    }
    return 0;
}
static void files_stop(struct probe_files *f)
{
    if (f->registration) { qcomtee_object_refs_dec(f->registration); f->registration = NULL; }
    if (f->started) { pthread_cancel(f->thread); pthread_join(f->thread, NULL); f->started = 0; }
    for (int i = 0; i < 2; i++) if (f->listeners[i]) { qcomtee_object_refs_dec(&f->listeners[i]->callback); f->listeners[i] = NULL; }
    for (int i = 0; i < 8; i++) if (hfs.files[i] >= 0) { close(hfs.files[i]); hfs.files[i] = -1; }
}

static void hexdump(const void *buf, size_t len)
{
    const uint8_t *p = buf;
    for (size_t i = 0; i < len; i++) {
        if (!(i % 16)) fprintf(stderr, "\n%04zx:", i);
        fprintf(stderr, " %02x", p[i]);
    }
    fprintf(stderr, "\n");
}

static int identify_spi(struct qcomtee_object *root, struct qcomtee_object *app)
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
        in(request, sizeof(request)), in(response, sizeof(response)),
        in(offsets, sizeof(offsets)), in(&is64, sizeof(is64)),
        out(request_out, sizeof(request_out)), out(response, sizeof(response)),
        obj(memory), obj(NULL), obj(NULL), obj(NULL)
    };
    if (invoke(app, "UFF SPI selection query", 0, args, 10)) goto out;
    fprintf(stderr, "identify rsp size=%zu rsp4=%u\n", args[5].ubuf.size, response[4]);
    hexdump(packet, 0x100);
    if (args[5].ubuf.size < 20) goto out;
    uint32_t count = packet[0xbc / 4];
    printf("SPI selection: packet_status=%u candidates=%u\n", packet[2], count);
    for (uint32_t i = 0; i < count && i < 6; i++) {
        const char *sensor = (const char *)packet + 0xd8 + 32 * i;
        printf("candidate %u ta_id=%u sensor=%.32s\n", i, packet[0xc0 / 4 + i], sensor);
    }
    ret = 0;
out:
    qcomtee_memory_object_release(memory);
    return ret;
}

int main(int argc, char **argv)
{
    if (argc < 3) {
        fprintf(stderr, "usage: %s uff_spi.elf uff_jv.elf [project] [panel] [sensor] [extra]\n", argv[0]);
        return 2;
    }
    const char *project = argc > 3 ? argv[3] : "24811";
    const char *panel = argc > 4 ? argv[4] : "BOE";
    const char *sensor = argc > 5 ? argv[5] : "G_OPTICAL_JV0301";
    const char *extra = argc > 6 ? argv[6] : "NULL";
    const char *cali_path = argc > 7 ? argv[7] : "/tmp/fingerprint_cali.bin";
    int control = open("/dev/fingerprint_dev", O_RDWR | O_CLOEXEC | O_NOFOLLOW);
    if (control < 0) { perror("/dev/fingerprint_dev"); return 1; }
    if (ioctl(control, UFF_FP_IOC_ENABLE_POWER)) { perror("power on"); return 1; }
    int ret = 1;
    struct qcomtee_object *root = NULL, *env = NULL, *loader = NULL, *spi = NULL, *jv = NULL;
    root = qcomtee_object_root_init("/dev/tee0", tee_call, NULL, NULL);
    if (!root) { fprintf(stderr, "root init failed\n"); goto out; }
    uint32_t uid = geteuid();
    const char client[] = "hummer-jv-probe";
    unsigned char cred[] = { 0xa2, 1, 0x1a, uid >> 24, uid >> 16, uid >> 8, uid, 3,
                             (unsigned char)(0x60 + sizeof(client) - 1) };
    unsigned char cred_full[sizeof(cred) + sizeof(client) - 1];
    memcpy(cred_full, cred, sizeof(cred));
    memcpy(cred_full + sizeof(cred), client, sizeof(client) - 1);
    struct qcomtee_param reg[] = { in(cred_full, sizeof(cred_full)), newobj() };
    if (invoke(root, "registerLegacy", 1, reg, 2)) goto out;
    env = reg[1].object;
    uint32_t id = 122;
    struct qcomtee_param open_args[] = { in(&id, 4), newobj() };
    if (invoke(env, "open IQSEEComCompatAppLoader", 0, open_args, 2)) goto out;
    loader = open_args[1].object;
    const char *names[] = { "uff_spi", "uff_jv" };
    for (int i = 0; i < 2; i++) {
        uint32_t arch = 0;
        struct qcomtee_param a[] = { in((void *)names[i], strlen(names[i])), out(&arch, 4), newobj() };
        int st = invoke(loader, "lookup", 2, a, 3);
        fprintf(stderr, "lookup %s: %d\n", names[i], st);
        if (!st && a[2].object) qcomtee_object_refs_dec(a[2].object);
    }
    spi = load_app(root, loader, "uff_spi", argv[1]);
    if (!spi) { fprintf(stderr, "load uff_spi failed\n"); goto out; }
    identify_spi(root, spi);
    if (invoke(spi, "unload uff_spi", 2, NULL, 0)) { fprintf(stderr, "unload uff_spi failed\n"); }
    qcomtee_object_refs_dec(spi); spi = NULL;
    usleep(100000);
    struct probe_files files = {0};
    files_start(&files, root, env);
    jv = load_app(root, loader, "uff_jv", argv[2]);
    if (!jv) { fprintf(stderr, "load uff_jv failed\n"); files_stop(&files); goto out; }
    uint32_t config[0xb0 / 4] = { 2, 0x834 };
    memcpy((char *)config + 0x30, project, strlen(project) + 1);
    memcpy((char *)config + 0x50, panel, strlen(panel) + 1);
    memcpy((char *)config + 0x70, sensor, strlen(sensor) + 1);
    memcpy((char *)config + 0x90, extra, strlen(extra) + 1);
    printf("INIT_TA_CONFIG project=%s panel=%s sensor=%s extra=%s\n", project, panel, sensor, extra);
    if (uff_command(root, jv, config, sizeof(config), -1)) goto jv_out;
    for (int i = 0; i < 2; i++) {
        uint32_t dcs[0x240 / 4] = { 2, 0x835 };
        dcs[0x30 / 4] = i;
        uff_command(root, jv, dcs, sizeof(dcs), -1);
    }
    uint32_t init[0x1c0 / 4] = { 2, 0x7d0 };
    int st = uff_command(root, jv, init, sizeof(init), -1);
    /* The compat layer returns 0x65 (101) in response word 4 on success;
     * the TA's own result is packet[2]. */
    printf("INIT qsee=%d ta_status=%u calibration_ready=%u algorithm=%.32s\n",
           st, init[2], init[0xdc / 4], (char *)init + 0xe0);
    hexdump(init, 0x100);
    if (init[0xdc / 4]) goto pre;
    {
        int fd = open(cali_path, O_RDONLY | O_CLOEXEC);
        if (fd < 0) { perror(cali_path); goto pre; }
        struct stat sb;
        if (fstat(fd, &sb) || sb.st_size <= 0 || sb.st_size > 4 * 1024 * 1024) { close(fd); goto pre; }
        size_t total = (size_t)sb.st_size, offset = 0;
        unsigned char *data = malloc(total);
        if (!data) { close(fd); goto pre; }
        if (read(fd, data, total) != (ssize_t)total) { free(data); close(fd); goto pre; }
        close(fd);
        printf("import calibration %s size=%zu\n", cali_path, total);
        while (offset < total) {
            size_t count = total - offset;
            if (count > 1024 * 1024) count = 1024 * 1024;
            size_t bytes = count + 0x38;
            uint32_t *p = calloc(1, bytes);
            p[0] = 5; p[1] = 0x15;
            p[8] = (uint32_t)total; p[9] = (uint32_t)offset; p[12] = (uint32_t)count;
            memcpy((char *)p + 0x34, data + offset, count);
            int ist = uff_command(root, jv, p, bytes, -1);
            printf("calibration chunk offset=%zu count=%zu qsee=%d ta_status=%u\n", offset, count, ist, p[2]);
            free(p);
            offset += count;
        }
        free(data);
    }
    {
        uint32_t init2[0x1c0 / 4] = { 2, 0x7d0 };
        int st2 = uff_command(root, jv, init2, sizeof(init2), -1);
        printf("REINIT qsee=%d ta_status=%u calibration_ready=%u algorithm=%.32s\n",
               st2, init2[2], init2[0xdc / 4], (char *)init2 + 0xe0);
    }
pre:
    {
        uint32_t group[0x100 / 4] = { 2, 2002 };
        group[0x30 / 4] = 941002;
        memcpy((char *)group + 0x34, "/denial-fingerprint/uff", sizeof("/denial-fingerprint/uff"));
        int gst = uff_command(root, jv, group, sizeof(group), -1);
        printf("SET_ACTIVE_GROUP qsee=%d ta_status=%u\n", gst, group[2]);
    }
    {
        uint32_t pre[0x80 / 4] = { 2, 0x7d5 };
        int pst = uff_command(root, jv, pre, sizeof(pre), -1);
        printf("PRE_ENROLL qsee=%d ta_status=%u\n", pst, pre[2]);
        hexdump(pre, 0x80);
    }
    {
        uint32_t authid[0x80 / 4] = { 2, 0x7db };
        int ast = uff_command(root, jv, authid, sizeof(authid), -1);
        printf("AUTH_ID qsee=%d ta_status=%u id=%u\n", ast, authid[2], authid[0x30 / 4]);
    }
    {
        uint32_t en[0x98 / 4] = { 2, 0x7e2 };
        int est = uff_command(root, jv, en, sizeof(en), -1);
        printf("ENUMERATE qsee=%d ta_status=%u count80=%u\n", est, en[2], en[0x80 / 4]);
    }
    {
        uint32_t pre2[0x80 / 4] = { 2, 0x7d5 };
        int pst2 = uff_command(root, jv, pre2, sizeof(pre2), -1);
        uint64_t challenge = 0, native_user = 941002;
        memcpy(&challenge, (char *)pre2 + 0x78, 8);
        printf("PRE2 qsee=%d ta_status=%u challenge=0x%016llx\n", pst2, pre2[2], (unsigned long long)challenge);
        uint32_t start[0xc8 / 4] = { 2, 0x7d6 };
        start[0x30 / 4] = 941002; start[0x7c / 4] = 120;
        memcpy((char *)start + 0x36, &challenge, 8);
        memcpy((char *)start + 0x3e, &native_user, 8);
        int sst = uff_command(root, jv, start, sizeof(start), -1);
        printf("ENROLL qsee=%d ta_status=%u\n", sst, start[2]);
        hexdump(start, 0x80);
        uint32_t down[0x90 / 4] = { 2, 0x7d7 };
        down[0x44 / 4] = 1000;
        int dst = uff_command(root, jv, down, sizeof(down), -1);
        printf("ENROLL_DOWN qsee=%d ta_status=%u\n", dst, down[2]);
        uint32_t capture[0xb8 / 4] = { 2, 0x7d4 };
        capture[0x34 / 4] = 2; capture[0x38 / 4] = 1;
        time_t now = time(NULL); struct tm tm;
        localtime_r(&now, &tm);
        capture[0x4c / 4] = (tm.tm_year << 16) | (tm.tm_mon << 8) | tm.tm_mday;
        int cst = uff_command(root, jv, capture, sizeof(capture), -1);
        printf("CAPTURE qsee=%d ta_status=%u kind6c=%u\n", cst, capture[2], capture[0x6c / 4]);
        uint32_t feature[0xa0 / 4] = { 2, 0x7d3 };
        feature[0x34 / 4] = 2;
        int fst = uff_command(root, jv, feature, sizeof(feature), -1);
        printf("GET_FEATURE qsee=%d ta_status=%u kind58=%u\n", fst, feature[2], feature[0x58 / 4]);
        uint32_t image[0xb0 / 4] = { 2, 0x7d8 };
        int ist = uff_command(root, jv, image, sizeof(image), -1);
        printf("ENROLL_IMAGE qsee=%d ta_status=%u st54=%u remaining8c=%u id84=%u\n",
               ist, image[2], image[0x54 / 4], image[0x8c / 4], image[0x84 / 4]);
        uint32_t cancel[0x30 / 4] = { 2, 0x7e3 };
        int xst = uff_command(root, jv, cancel, sizeof(cancel), -1);
        printf("CANCEL qsee=%d ta_status=%u\n", xst, cancel[2]);
        uint32_t post[0x78 / 4] = { 2, 0x7da };
        int postst = uff_command(root, jv, post, sizeof(post), -1);
        printf("POST_ENROLL qsee=%d ta_status=%u\n", postst, post[2]);
    }
    ret = init[2] ? 1 : 0;
jv_out:
    invoke(jv, "unload uff_jv", 2, NULL, 0);
    qcomtee_object_refs_dec(jv);
    files_stop(&files);
out:
    if (spi) qcomtee_object_refs_dec(spi);
    if (loader) qcomtee_object_refs_dec(loader);
    if (env) qcomtee_object_refs_dec(env);
    if (root) qcomtee_object_refs_dec(root);
    if (ioctl(control, UFF_FP_IOC_DISABLE_POWER)) perror("power off");
    close(control);
    return ret;
}
