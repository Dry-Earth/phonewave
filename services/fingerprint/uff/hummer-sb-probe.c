/* SPDX-License-Identifier: GPL-2.0-only */
/* Diagnostic: load the stock eSE/StrongBox TA before keymaster64 and check
 * whether the Stock keymaster64 shared-secret negotiation starts working. */
#define UFF_PROBE_LIBRARY
#include "uff-jv-core.h"
#include "../goodix/keymaster-shared-secret.h"

static struct qcomtee_object *probe_root;

/* OneKeyMint CBOR exchange, as used by the OnePlus 12R Goodix stack. */
static int keymaster_exchange(void *context, const void *request,
                              size_t request_size, void *response,
                              size_t *response_size)
{
    unsigned char request_out[KEYMASTER_REQUEST_CAPACITY] = {0};
    uint32_t offsets[4] = {0}, is64 = 1;
    if (request_size > sizeof(request_out) || *response_size > KEYMASTER_REPLY_CAPACITY)
        return -EMSGSIZE;
    struct qcomtee_param p[] = {
        input((void *)request, request_size), input(response, *response_size),
        input(offsets, sizeof(offsets)), input(&is64, sizeof(is64)),
        output(request_out, request_size), output(response, *response_size),
        object_in(NULL), object_in(NULL), object_in(NULL), object_in(NULL)
    };
    int ret = invoke(context, "Keymaster command", 0, p, 10);
    *response_size = p[5].ubuf.size;
    explicit_bzero(request_out, sizeof(request_out));
    return ret;
}

static struct qcomtee_object *load_named(struct qcomtee_object *loader,
                                         const char *name, const char *path,
                                         int style)
{
    struct qcomtee_object *app = NULL;
    unsigned char *elf = NULL;
    FILE *f = fopen(path, "rb");
    if (!f) { perror(path); return NULL; }
    if (fseek(f, 0, SEEK_END)) goto out;
    long size = ftell(f);
    if (size < 64 || size > 32 * 1024 * 1024 || fseek(f, 0, SEEK_SET)) goto out;
    elf = malloc((size_t)size);
    if (!elf || fread(elf, 1, (size_t)size, f) != (size_t)size) goto out;
    if (memcmp(elf, "\177ELF\002\001", 6)) { fprintf(stderr, "not ELF64: %s\n", path); goto out; }

    if (style == 3) {
        struct qcomtee_object *memory = NULL;
        if (qcomtee_memory_object_alloc((size_t)size, probe_root, &memory)) goto out;
        memcpy(qcomtee_memory_object_addr(memory), elf, (size_t)size);
        struct qcomtee_param args[] = {
            input((void *)name, strlen(name)), object_in(memory), object_out()
        };
        int r = invoke(loader, name, 0, args, 3);
        fprintf(stderr, "load3 %s: ret=%d app=%p\n", name, r, r ? NULL : args[2].object);
        if (!r) app = args[2].object;
        qcomtee_memory_object_release(memory);
    } else {
        char op[96];
        char dist[64] = {0};
        snprintf(op, sizeof(op), "load %s", name);
        struct qcomtee_param args[] = {
            input(elf, (size_t)size), input((void *)name, strlen(name)),
            output(dist, sizeof(dist)), object_out()
        };
        int r = invoke(loader, op, 1, args, 4);
        fprintf(stderr, "load4 %s: ret=%d app=%p dist=%.32s\n", name, r,
                r ? NULL : args[3].object, dist);
        if (!r) app = args[3].object;
    }
out:
    if (elf) free(elf);
    fclose(f);
    return app;
}

static int km_send(struct qcomtee_object *km, void *req, size_t req_len,
                   void *resp, size_t resp_cap, size_t *out_len)
{
    uint32_t is64 = 1;
    struct qcomtee_param args[] = {
        input(req, req_len), input(resp, resp_cap),
        input(&is64, 0), input(&is64, 4),
        output(req, req_len), output(resp, resp_cap),
        object_in(NULL), object_in(NULL), object_in(NULL), object_in(NULL)
    };
    int ret = invoke(km, "keymaster64 sendRequest", 0, args, 10);
    *out_len = ret ? 0 : args[5].ubuf.size;
    return ret;
}

static int32_t le32(const void *p) { uint32_t v; memcpy(&v, p, 4); return (int32_t)v; }

static void probe_km(struct qcomtee_object *loader, const char *km_path)
{
    struct qcomtee_object *km = load_named(loader, "keymaster64", km_path, 4);
    if (!km) { fprintf(stderr, "keymaster64 did not load\n"); return; }

    unsigned char *resp = calloc(1, 4096), *req = calloc(1, 4096);
    size_t out = 0;
    int sret;
    uint32_t getreq[2] = { 0x205, 2 };

    /* Sequence from the Galaxy Tab S9 secure-owner broker, sent before the
     * auth-token-key query to put keymaster64 into its configured state. */
    for (int step = 0; step < 5; step++) {
        uint32_t *q = (uint32_t *)req;
        size_t qlen = 0;
        memset(req, 0, 4096);
        if (step == 0) { q[0] = 0x200; qlen = 4; }
        else if (step == 1) {
            q[0] = 0x207; q[1] = 4; q[2] = 5; q[3] = 4; q[4] = 5; qlen = 24;
        } else if (step == 2) { q[0] = 0x215; qlen = 12; }
        else if (step == 3) {
            q[0] = 0x3121; memcpy(req + 4, "\xa1\x0b\x18\xc8", 4); qlen = 8;
        } else {
            static const unsigned char params[] = {
                0xa4, 0x16, 0x03,
                0x1a, 0x30, 0x00, 0x02, 0xc1, 0x00,
                0x1a, 0x30, 0x00, 0x02, 0xc2, 0x00,
                0x1a, 0x30, 0x00, 0x02, 0xce, 0x00
            };
            q[0] = 0x2116; memcpy(req + 4, params, sizeof(params));
            qlen = 4 + sizeof(params);
        }
        memset(resp, 0, 4096); out = 0;
        sret = km_send(km, req, qlen, resp, 4096, &out);
        int32_t is = (!sret && out >= 12) ? le32(resp) : -1;
        fprintf(stderr, "KEYMASTER init 0x%x: transport=%d out=%zu status=%d\n",
                q[0], sret, out, is);
    }
    {
        struct qcomtee_object *mem = NULL;
        unsigned char *inbuf = calloc(1, 40944), *outbuf = calloc(1, 40944), upd[16] = {0};
        uint32_t spu_req[4] = { 0x20d, 0, 0, 20480 }, offset = 4, arch = 1;
        if (!qcomtee_memory_object_alloc(20480, probe_root, &mem)) {
            struct qcomtee_param sp[] = {
                input(spu_req, sizeof(spu_req)), input(inbuf, 40944),
                input(&offset, 4), input(&arch, 4),
                output(upd, sizeof(upd)), output(outbuf, 40944),
                object_in(mem), object_in(NULL), object_in(NULL), object_in(NULL)
            };
            int sr = invoke(km, "keymaster64 sendRequest", 0, sp, 10);
            fprintf(stderr, "KEYMASTER 0x20d memory-object: transport=%d status=%d\n",
                    sr, (!sr && outbuf) ? le32(outbuf) : -1);
            qcomtee_memory_object_release(mem);
        } else {
            fprintf(stderr, "KEYMASTER 0x20d: memory object alloc failed\n");
        }
        free(inbuf); free(outbuf);
    }

    {
        static const unsigned char clockreq[] = { 0xad, 0xde, 0, 0, 0x82, 0x18, 0x61, 0x81, 0 };
        unsigned char clockrsp[32768];
        size_t clocklen = sizeof(clockrsp);
        memset(clockrsp, 0, sizeof(clockrsp));
        int cr = keymaster_exchange(km, clockreq, sizeof(clockreq), clockrsp, &clocklen);
        fprintf(stderr, "ONEKEYMINT clock raw: ret=%d size=%zu first=", cr, clocklen);
        for (int i = 0; i < 32 && (size_t)i < clocklen; i++)
            fprintf(stderr, "%02x", clockrsp[i]);
        fprintf(stderr, "\n");
    }

    struct keymaster_agreement_result agreement;
    int ksr = keymaster_shared_secret_agree_single_tee(keymaster_exchange, km, &agreement);
    fprintf(stderr, "ONEKEYMINT shared-secret: ret=%d stage=%s exchange=%d keymint=%d already_ready=%u\n",
            ksr, agreement.stage ? agreement.stage : "?", agreement.exchange_status,
            agreement.keymint_status, (unsigned)agreement.already_ready);

    memset(resp, 0, 4096); out = 0;
    sret = km_send(km, getreq, 8, resp, 4096, &out);
    int32_t st = (!sret && out >= 12) ? le32(resp) : -1;
    int32_t off = (!sret && out >= 12) ? le32(resp + 4) : 0;
    int32_t len = (!sret && out >= 12) ? le32(resp + 8) : 0;
    fprintf(stderr, "KEYMASTER 0x205/2: transport=%d out=%zu status=%d off=%d len=%d first=",
            sret, out, st, off, len);
    for (int i = 0; i < 64 && (size_t)i < out; i++) fprintf(stderr, "%02x", resp[i]);
    fprintf(stderr, "\n");

    for (int a = 0; a < 2; a++) {
        uint32_t pre[2] = { 0x210, (uint32_t)a };
        memset(resp, 0, 4096); out = 0;
        sret = km_send(km, pre, 8, resp, 4096, &out);
        int32_t ps = (!sret && out >= 12) ? le32(resp) : -1;
        int32_t poff = (!sret && out >= 12) ? le32(resp + 4) : 0;
        int32_t plen = (!sret && out >= 12) ? le32(resp + 8) : 0;
        fprintf(stderr, "KEYMASTER 0x210/%d: transport=%d out=%zu status=%d off=%d len=%d\n",
                a, sret, out, ps, poff, plen);
    }

    sret = 0;
    if (st == -10020) {
        uint32_t *g = (uint32_t *)req;
        g[0] = 0x220e; g[1] = 4;
        memset(resp, 0, 4096); out = 0;
        sret = km_send(km, req, 8, resp, 4096, &out);
        int32_t gs = (!sret && out >= 8) ? le32(resp) : -1;
        uint32_t glen = (gs == 0) ? (uint32_t)le32(resp + 4) : 0;
        fprintf(stderr, "KEYMASTER 0x220e: transport=%d out=%zu status=%d len=%u first=",
                sret, out, gs, glen);
        for (int i = 0; i < 96 && (size_t)i < out; i++) fprintf(stderr, "%02x", resp[i]);
        fprintf(stderr, "\n");

        unsigned char seed[32] = {0}, nonce[32] = {0};
        int have_params = 0;
        if (!sret && gs == 0 && glen == 73 && 8 + glen <= out) {
            const unsigned char *d = resp + 8;
            if (d[0] == 0xa2 && d[1] == 0x18 && d[2] == 0x29 && d[3] == 0x58 && d[4] == 0x20 &&
                d[37] == 0x18 && d[38] == 0x2a && d[39] == 0x58 && d[40] == 0x20) {
                memcpy(seed, d + 5, 32);
                memcpy(nonce, d + 41, 32);
                have_params = 1;
                fprintf(stderr, "KEYMASTER 0x220e: parsed CBOR seed+nonce (32+32)\n");
            }
        }
        if (!have_params && !sret && gs == 0 && glen == 73) {
            /* Fallback to the fixed QCBOR layout {41: bstr32(seed), 42: bstr32(nonce)}. */
            memcpy(seed, resp + 8 + 5, 32);
            memcpy(nonce, resp + 8 + 41, 32);
            have_params = 1;
            fprintf(stderr, "KEYMASTER 0x220e: parsed raw CBOR seed+nonce fallback\n");
        }

        if (have_params) {
            for (int variant = 0; variant < 2; variant++) {
                unsigned char raw[0x48];
                memset(raw, 0, sizeof(raw));
                size_t raw_len = variant == 0 ? 0x48 : 0x40;
                memcpy(raw, seed, 32);
                memcpy(raw + 32, nonce, 32);
                if (variant == 0) {
                    uint64_t seed_len = 32;
                    memcpy(raw + 64, &seed_len, sizeof(seed_len));
                }
                memset(req, 0, 4096);
                uint32_t *h = (uint32_t *)req;
                h[0] = 0x220f;
                unsigned char *cbor = req + 4;
                size_t c = 0;
                cbor[c++] = 0xa1; cbor[c++] = 0x18; cbor[c++] = 0x2b; cbor[c++] = 0x58; cbor[c++] = (unsigned char)raw_len;
                memcpy(cbor + c, raw, raw_len); c += raw_len;
                memset(resp, 0, 4096); out = 0;
                sret = km_send(km, req, 4 + c, resp, 4096, &out);
                int32_t cs = (!sret && out >= 8) ? le32(resp) : -1;
                uint32_t clen = (cs == 0) ? (uint32_t)le32(resp + 4) : 0;
                fprintf(stderr, "KEYMASTER 0x220f cbor %s: transport=%d out=%zu status=%d len=%u first=",
                        variant == 0 ? "0x48" : "0x40", sret, out, cs, clen);
                for (int i = 0; i < 48 && (size_t)i < out; i++) fprintf(stderr, "%02x", resp[i]);
                fprintf(stderr, "\n");
                memset(resp, 0, 4096); out = 0;
                sret = km_send(km, getreq, 8, resp, 4096, &out);
                st = (!sret && out >= 12) ? le32(resp) : -1;
                off = (!sret && out >= 12) ? le32(resp + 4) : 0;
                len = (!sret && out >= 12) ? le32(resp + 8) : 0;
                fprintf(stderr, "KEYMASTER retry 0x205/2 after %s: transport=%d out=%zu status=%d off=%d len=%d first=",
                        variant == 0 ? "0x48" : "0x40", sret, out, st, off, len);
                for (int i = 0; i < 64 && (size_t)i < out; i++) fprintf(stderr, "%02x", resp[i]);
                fprintf(stderr, "\n");
                if (st == 0) break;
            }
            explicit_bzero(seed, sizeof(seed)); explicit_bzero(nonce, sizeof(nonce));
        }
    }
    explicit_bzero(resp, 4096); explicit_bzero(req, 4096);
    free(resp); free(req);
    if (invoke(km, "unload keymaster64", 2, NULL, 0))
        fprintf(stderr, "keymaster64 unload failed\n");
    qcomtee_object_refs_dec(km);
}

int main(int argc, char **argv)
{
    if (argc < 4) {
        fprintf(stderr, "usage: %s strongbox.elf NAME keymaster64.elf [3|4]\n", argv[0]);
        return 2;
    }
    int style = argc > 4 ? atoi(argv[4]) : 4;
    setvbuf(stderr, NULL, _IONBF, 0);
    setvbuf(stdout, NULL, _IONBF, 0);

    struct qcomtee_object *root = qcomtee_object_root_init("/dev/tee0", tee_call, NULL, NULL);
    if (!root) { fprintf(stderr, "/dev/tee0 failed\n"); return 1; }
    probe_root = root;
    uint32_t uid = geteuid();
    const char client[] = "hummer-sb-probe";
    unsigned char cred[] = { 0xa2, 1, 0x1a, uid >> 24, uid >> 16, uid >> 8, uid, 3,
                             (unsigned char)(0x60 + sizeof(client) - 1) };
    unsigned char cred_full[sizeof(cred) + sizeof(client) - 1];
    memcpy(cred_full, cred, sizeof(cred));
    memcpy(cred_full + sizeof(cred), client, sizeof(client) - 1);
    struct qcomtee_param reg[] = { input(cred_full, sizeof(cred_full)), object_out() };
    if (invoke(root, "registerLegacy", 1, reg, 2)) { fprintf(stderr, "registerLegacy failed\n"); return 1; }
    struct qcomtee_object *env = reg[1].object;
    uint32_t id = 122;
    struct qcomtee_param open_args[] = { input(&id, 4), object_out() };
    if (invoke(env, "open IQSEEComCompatAppLoader", 0, open_args, 2)) {
        fprintf(stderr, "open app loader failed\n"); return 1;
    }
    struct qcomtee_object *loader = open_args[1].object;

    struct qcomtee_object *sb = load_named(loader, argv[2], argv[1], style);
    if (sb) {
        /* Give the TA a moment to initialize/register any QSEE service. */
        usleep(200000);
        probe_km(loader, argv[3]);
        char unload[96];
        snprintf(unload, sizeof(unload), "unload %s", argv[2]);
        fprintf(stderr, "unload %s: ret=%d\n", argv[2], invoke(sb, unload, 2, NULL, 0));
        qcomtee_object_refs_dec(sb);
    } else {
        fprintf(stderr, "StrongBox TA did not load with name %s style %d\n", argv[2], style);
        probe_km(loader, argv[3]);
    }

    qcomtee_object_refs_dec(loader);
    qcomtee_object_refs_dec(env);
    qcomtee_object_refs_dec(root);
    return 0;
}
