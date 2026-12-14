// LD_PRELOAD interposer: logs which amdgpu context submits to which hardware IP (GFX, COMPUTE, VCN_ENC, ...), per
// process, and can fail chosen submissions the way the kernel does for a guilty context (row 231; not shipped).
//
//   gcc -O2 -shared -fPIC -o <dir>/amdgpu-cs-log.so amdgpu-cs-log.c -ldl -lpthread
//   CLIENT_ENV_1="LD_PRELOAD=<dir>/amdgpu-cs-log.so CSLOG_DIR=<dir>" hs-rig.sh up     (helpers inherit it)
//
// Output: $CSLOG_DIR/cs-<pid>.log: context allocations (with the DSOs on the stack: radeonsi_drv_video = VA,
// libvulkan_radeon = the wgpu renderer), the first submission per (fd, context, IP), a summary every 10 s, failures.
// Fault mode: CSLOG_FAIL_IP=<AMDGPU_HW_IP_* number, 7 = VCN_ENC, also VCN4 decode> CSLOG_FAIL_AFTER=<n>
// [CSLOG_FAIL_ERRNO=62 (ETIME: "guilty of a hard recovery")] [CSLOG_FAIL_WHO=app|helper]: from the n-th submission on
// that IP the ioctl fails without reaching the kernel, and Mesa takes its real reset path (abort for a non-robust
// context). See superdoc/features/stream/encoder-isolation.md "In-process VA users".
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <execinfo.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/prctl.h>
#include <time.h>
#include <unistd.h>
#include <libdrm/drm.h>
#include <libdrm/amdgpu_drm.h>

static int (*real_ioctl)(int, unsigned long, ...);
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static FILE *out;
struct ent { int fd; uint32_t ctx; uint32_t ip; uint64_t n; uint64_t fail; char thread[17]; };
static struct ent ents[256];
static int nents;
static time_t last_dump;

static const char *ipname(uint32_t ip) {
    static const char *n[] = {"GFX", "COMPUTE", "DMA", "UVD", "VCE", "UVD_ENC", "VCN_DEC", "VCN_ENC", "VCN_JPEG", "VPE"};
    return ip < 10 ? n[ip] : "?";
}

static void open_out(void) {
    if (out) return;
    const char *dir = getenv("CSLOG_DIR");
    if (!dir) dir = ".";
    char path[512], comm[64] = {0};
    snprintf(path, sizeof path, "%s/cs-%d.log", dir, getpid());
    out = fopen(path, "a");
    if (out) {
        int fd = open("/proc/self/cmdline", O_RDONLY);
        if (fd >= 0) { ssize_t r = read(fd, comm, sizeof comm - 1); close(fd); for (ssize_t i = 0; i < r; i++) if (!comm[i]) comm[i] = ' '; }
        fprintf(out, "pid %d cmd %s\n", getpid(), comm);
        fflush(out);
    }
}

static void tname(char *buf) { memset(buf, 0, 17); prctl(PR_GET_NAME, buf, 0, 0, 0); }

static void dump(void) {
    if (!out) return;
    fprintf(out, "summary t=%ld:", (long)time(NULL));
    for (int i = 0; i < nents; i++)
        fprintf(out, " [fd %d ctx %u %s n=%lu fail=%lu thr=%s]", ents[i].fd, ents[i].ctx, ipname(ents[i].ip), (unsigned long)ents[i].n, (unsigned long)ents[i].fail, ents[i].thread);
    fprintf(out, "\n");
    fflush(out);
}

static void dsos(void) {
    void *bt[48];
    int n = backtrace(bt, 48);
    fprintf(out, "   via:");
    const char *last = NULL;
    for (int i = 1; i < n; i++) {
        Dl_info di;
        if (dladdr(bt[i], &di) && di.dli_fname) {
            const char *b = strrchr(di.dli_fname, '/');
            b = b ? b + 1 : di.dli_fname;
            if (!last || strcmp(last, b)) { fprintf(out, " %s", b); last = b; }
        }
    }
    fprintf(out, "\n");
}

/* Fault injection: CSLOG_FAIL_IP=<ip number> CSLOG_FAIL_AFTER=<n> [CSLOG_FAIL_ERRNO=62 (ETIME)]
 * [CSLOG_FAIL_WHO=app|helper]: from the n-th CS on that IP on, the CS ioctl fails as after a GPU reset. */
static int fail_ip = -1, fail_errno = 62, fail_init;
static long fail_after, fail_seen;
static int is_helper(void) {
    char buf[4096] = {0};
    int fd = open("/proc/self/cmdline", O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, buf, sizeof buf - 1); close(fd);
    for (ssize_t i = 0; i < n; i++) if (!buf[i]) buf[i] = ' ';
    return strstr(buf, "-helper") != NULL;
}
static int should_fail(union drm_amdgpu_cs *cs) {
    if (!fail_init) {
        fail_init = 1;
        const char *ip = getenv("CSLOG_FAIL_IP"), *after = getenv("CSLOG_FAIL_AFTER"), *er = getenv("CSLOG_FAIL_ERRNO"), *who = getenv("CSLOG_FAIL_WHO");
        if (ip) fail_ip = atoi(ip);
        if (after) fail_after = atol(after);
        if (er) fail_errno = atoi(er);
        if (who && ((!strcmp(who, "app") && is_helper()) || (!strcmp(who, "helper") && !is_helper()))) fail_ip = -1;
    }
    if (fail_ip < 0) return 0;
    uint64_t *chunks = (uint64_t *)(uintptr_t)cs->in.chunks;
    for (uint32_t i = 0; i < cs->in.num_chunks; i++) {
        struct drm_amdgpu_cs_chunk *ch = (void *)(uintptr_t)chunks[i];
        if (ch->chunk_id != AMDGPU_CHUNK_ID_IB) continue;
        struct drm_amdgpu_cs_chunk_ib *ib = (void *)(uintptr_t)ch->chunk_data;
        if ((int)ib->ip_type == fail_ip) return __atomic_add_fetch(&fail_seen, 1, __ATOMIC_SEQ_CST) >= fail_after;
        return 0;
    }
    return 0;
}

int ioctl(int fd, unsigned long req, ...) {
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);
    if (!real_ioctl) real_ioctl = dlsym(RTLD_NEXT, "ioctl");
    if (req != DRM_IOCTL_AMDGPU_CS && req != DRM_IOCTL_AMDGPU_CTX && req != DRM_IOCTL_AMDGPU_USERQ)
        return real_ioctl(fd, req, arg);

    union drm_amdgpu_ctx cin = {0}; union drm_amdgpu_cs csin = {0};
    if (req == DRM_IOCTL_AMDGPU_CTX) cin = *(union drm_amdgpu_ctx *)arg;
    if (req == DRM_IOCTL_AMDGPU_CS) csin = *(union drm_amdgpu_cs *)arg;
    int r, e;
    if (req == DRM_IOCTL_AMDGPU_CS && should_fail(&csin)) {
        r = -1; e = fail_errno;
    } else {
        r = real_ioctl(fd, req, arg);
        e = errno;
    }
    pthread_mutex_lock(&mu);
    open_out();
    char th[17];
    tname(th);
    if (out && req == DRM_IOCTL_AMDGPU_CTX) {
        union drm_amdgpu_ctx *c = arg;
        if (cin.in.op == AMDGPU_CTX_OP_ALLOC_CTX) {
            fprintf(out, "ctx alloc fd=%d -> id %u r=%d thr=%s\n", fd, r == 0 ? c->out.alloc.ctx_id : 0, r, th);
            dsos();
        } else if (cin.in.op == AMDGPU_CTX_OP_FREE_CTX) {
            fprintf(out, "ctx free fd=%d id %u thr=%s\n", fd, cin.in.ctx_id, th);
        }
        fflush(out);
    } else if (out && req == DRM_IOCTL_AMDGPU_USERQ) {
        fprintf(out, "USERQ ioctl r=%d thr=%s\n", r, th);
        dsos();
        fflush(out);
    } else if (out) {
        union drm_amdgpu_cs *cs = &csin;
        uint64_t *chunks = (uint64_t *)(uintptr_t)cs->in.chunks;
        for (uint32_t i = 0; i < cs->in.num_chunks; i++) {
            struct drm_amdgpu_cs_chunk *ch = (void *)(uintptr_t)chunks[i];
            if (ch->chunk_id != AMDGPU_CHUNK_ID_IB) continue;
            struct drm_amdgpu_cs_chunk_ib *ib = (void *)(uintptr_t)ch->chunk_data;
            struct ent *en = NULL;
            for (int k = 0; k < nents; k++) if (ents[k].fd == fd && ents[k].ctx == cs->in.ctx_id && ents[k].ip == ib->ip_type) en = &ents[k];
            if (!en && nents < 256) {
                en = &ents[nents++];
                en->fd = fd; en->ctx = cs->in.ctx_id; en->ip = ib->ip_type; memcpy(en->thread, th, 17);
                fprintf(out, "first CS fd %d ctx %u ip %s thr=%s\n", fd, en->ctx, ipname(en->ip), th);
                fflush(out);
            }
            if (en) { en->n++; if (r) en->fail++; }
            if (r) { fprintf(out, "CS FAILED fd %d ctx %u ip %s errno %d (%s) thr=%s\n", fd, cs->in.ctx_id, ipname(ib->ip_type), e, strerror(e), th); fflush(out); }
            break;
        }
        time_t now = time(NULL);
        if (now - last_dump >= 10) { last_dump = now; dump(); }
    }
    pthread_mutex_unlock(&mu);
    errno = e;
    return r;
}

__attribute__((destructor)) static void fin(void) { pthread_mutex_lock(&mu); dump(); pthread_mutex_unlock(&mu); }
