/*
 * virtio-gpu-test-pci: a virtio-gpu for the tests of FreeTNU's driver. It is
 * QEMU's own, with two additions:
 *
 * gl=on: a host with 3D as far as the driver can see it: contexts, 3D
 * resources and their transfers, commands (their frame is checked, they draw
 * nothing), two sets of capabilities, blobs, and with hostmem=SIZE (a power of
 * two) the window for the host's memory. The host needs no OpenGL for it.
 *
 * start=FAULT, or at run time in the monitor
 *     qom-set /machine/peripheral/ID/virtio-backend fault FAULT
 * the device breaks. A reset heals it, with "!" behind the name it does not.
 *   silent   it takes commands and never answers
 *   noirq    it answers and does not say so
 *   late     fenced commands are answered after two seconds
 *   slow     ... after eight, all others at once: a host with much to draw
 *   lost     one picture is never answered, and nothing else is wrong
 *   error    every command failed
 *   nomem    ... for want of memory
 *   type     answers of an unknown type
 *   short    answers of four bytes
 *   long     ... of 4 GiB, as it says
 *   fence    answers with somebody else's fence
 *   id       answers to a command that was never given
 *   twice    every answer comes twice
 *   index    the index of the answers jumps
 *   broken   it asks for a reset
 *   config   wild numbers of screens and capabilities
 *   display  screens of 4294967295 x 4294967295
 *   edid     an EDID of 4 GiB, of random bytes
 *   capset   capabilities with wild numbers and sizes
 *   storm    a thousand changes of its configuration a second
 *
 * What the driver does wrong is reported on standard error as "vgpu: ERROR".
 *
 * Goes into hw/misc (system_ss.add(files('dev-testvgpu.c')) in meson.build).
 *
 * SPDX-License-Identifier: GPL-2.0-or-later
 */
#include "qemu/osdep.h"
#include "qemu/iov.h"
#include "qemu/memalign.h"
#include "qemu/module.h"
#include "qemu/timer.h"
#include "qemu/units.h"
#include "qapi/error.h"
#include "system/dma.h"
#include "hw/pci/pci.h"
#include "hw/core/qdev-properties.h"
#include "hw/virtio/virtio.h"
#include "hw/virtio/virtio-bus.h"
#include "hw/virtio/virtio-gpu.h"
#include "hw/virtio/virtio-gpu-bswap.h"
#include "hw/virtio/virtio-gpu-pci.h"

#define VERR(...) do { fprintf(stderr, "vgpu: ERROR: " __VA_ARGS__); fputc('\n', stderr); } while (0)

#define TYPE_VGPU_TEST "virtio-gpu-test-device"
OBJECT_DECLARE_SIMPLE_TYPE(VgpuTest, VGPU_TEST)

enum { F_NONE, F_SILENT, F_NOIRQ, F_LATE, F_SLOW, F_LOST, F_ERROR, F_NOMEM, F_TYPE, F_SHORT, F_LONG, F_FENCE, F_ID, F_TWICE, F_INDEX, F_BROKEN,
       F_CONFIG, F_DISPLAY, F_EDID, F_CAPSET, F_STORM };
static const char *const names[] = { "none", "silent", "noirq", "late", "slow", "lost", "error", "nomem", "type", "short", "long", "fence", "id", "twice",
       "index", "broken", "config", "display", "edid", "capset", "storm" };

#define CONTEXTS 65536
#define PAGE 4096

typedef struct Res {
    uint32_t id, w, h, d, target;
    bool blob;
    uint64_t size;                 /* of what the host keeps, or of the blob */
    uint8_t *data;
    uint64_t *addrs;
    struct iovec *iov;
    uint32_t niov;
    MemoryRegion *mr;              /* seen in the window */
} Res;

struct VgpuTest {
    VirtIOGPU parent_obj;
    bool gl, stays;
    char *start;
    int fault;
    QEMUTimer *timer;
    GHashTable *res;               /* 3D resources and blobs, by number */
    GHashTable *seen;              /* every number that was used */
    GHashTable *in;                /* context << 32 | resource */
    uint8_t ctx[CONTEXTS / 8];
    uint64_t fence;
};

static VirtIOGPUClass *parent;     /* QEMU's virtio-gpu */
static void (*parent_reset)(VirtIODevice *);
static void (*parent_config)(VirtIODevice *, uint8_t *);
static uint64_t (*parent_features)(VirtIODevice *, uint64_t, Error **);

/* ---------------------------------------------------------------- answers */

static void answer(VgpuTest *t, struct virtio_gpu_ctrl_command *cmd, void *resp, size_t len)
{
    virtio_gpu_ctrl_response(VIRTIO_GPU(t), cmd, resp, len);
}
static void done(VgpuTest *t, struct virtio_gpu_ctrl_command *cmd, uint32_t type)
{
    virtio_gpu_ctrl_response_nodata(VIRTIO_GPU(t), cmd, type);
}
static bool wrong(VgpuTest *t, struct virtio_gpu_ctrl_command *cmd, uint32_t type) { done(t, cmd, type); return true; }

/* One more entry in the ring of answers, behind QEMU's back */
static void forge(VirtIODevice *vdev, uint32_t id, uint32_t len, uint16_t step)
{
    hwaddr ring = virtio_queue_get_used_addr(vdev, 0);
    uint16_t idx = address_space_lduw_le(&address_space_memory, ring + 2, MEMTXATTRS_UNSPECIFIED, NULL);
    unsigned n = virtio_queue_get_num(vdev, 0);
    address_space_stl_le(&address_space_memory, ring + 4 + idx % n * 8, id, MEMTXATTRS_UNSPECIFIED, NULL);
    address_space_stl_le(&address_space_memory, ring + 8 + idx % n * 8, len, MEMTXATTRS_UNSPECIFIED, NULL);
    address_space_stw_le(&address_space_memory, ring + 2, idx + step, MEMTXATTRS_UNSPECIFIED, NULL);
}

/* The device is broken: true if the command has been dealt with */
static bool nonsense(VgpuTest *t, struct virtio_gpu_ctrl_command *cmd)
{
    VirtIODevice *vdev = VIRTIO_DEVICE(t);
    struct virtio_gpu_ctrl_hdr r = { .type = VIRTIO_GPU_RESP_OK_NODATA, .flags = cmd->cmd_hdr.flags & VIRTIO_GPU_FLAG_FENCE,
                                     .fence_id = cmd->cmd_hdr.fence_id, .ctx_id = cmd->cmd_hdr.ctx_id };
    uint32_t type = cmd->cmd_hdr.type, index = cmd->elem.index, len = sizeof r;
    bool tell = true;

    switch (t->fault) {
    case F_SILENT: cmd->finished = true; return true;
    case F_LATE: case F_SLOW:
        if (!(cmd->cmd_hdr.flags & VIRTIO_GPU_FLAG_FENCE)) { return false; }
        if (!timer_pending(t->timer)) { timer_mod(t->timer, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + (t->fault == F_SLOW ? 8000 : 2000)); }
        return true;
    case F_LOST: {
        struct virtio_gpu_resource_flush q;
        /* (FreeTNU's simple driver, which has the device first, has number 1) */
        if (type != VIRTIO_GPU_CMD_RESOURCE_FLUSH || iov_to_buf(cmd->elem.out_sg, cmd->elem.out_num, 0, &q, sizeof q) != sizeof q || q.resource_id == 1) { return false; }
        t->fault = F_NONE;
        cmd->finished = true;
        return true;
    }
    case F_BROKEN: cmd->finished = true; virtio_error(vdev, "vgpu: broken on request"); return true;
    case F_NOIRQ: tell = false; break;
    case F_ERROR: r.type = VIRTIO_GPU_RESP_ERR_UNSPEC; break;
    case F_NOMEM: r.type = VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY; break;
    case F_TYPE: r.type = 0xdeadbeef; break;
    case F_SHORT: len = 4; break;
    case F_LONG: len = 0xffffffff; break;
    case F_FENCE: r.flags = VIRTIO_GPU_FLAG_FENCE | 0xfff0; r.fence_id = ~0ull; r.ctx_id = 0xffffffff; break;
    case F_ID: cmd->elem.index = 0x7fff; break;
    case F_TWICE: case F_INDEX: break;
    case F_DISPLAY:
        if (type == VIRTIO_GPU_CMD_GET_DISPLAY_INFO) {
            struct virtio_gpu_resp_display_info d;
            memset(&d, 0xff, sizeof d);
            d.hdr = r; d.hdr.type = VIRTIO_GPU_RESP_OK_DISPLAY_INFO;
            answer(t, cmd, &d, sizeof d);
            return true;
        }
        return false;
    case F_EDID:
        if (type == VIRTIO_GPU_CMD_GET_EDID) {
            struct virtio_gpu_resp_edid e;
            e.hdr = r; e.hdr.type = VIRTIO_GPU_RESP_OK_EDID;
            e.size = 0xffffffff;
            for (int i = 0; i < sizeof e.edid; i++) { e.edid[i] = i < 8 ? (i % 7 ? 0xff : 0) : i * 73 + (i >> 3); }
            answer(t, cmd, &e, sizeof e);
            return true;
        }
        return false;
    case F_CAPSET:
        if (type == VIRTIO_GPU_CMD_GET_CAPSET_INFO) {
            struct virtio_gpu_resp_capset_info i = { .hdr = r, .capset_id = 0xffffffff, .capset_max_version = 0xffffffff, .capset_max_size = 0xffffffff };
            i.hdr.type = VIRTIO_GPU_RESP_OK_CAPSET_INFO;
            answer(t, cmd, &i, sizeof i);
            return true;
        }
        return false;
    default: return false;
    }
    iov_from_buf(cmd->elem.in_sg, cmd->elem.in_num, 0, &r, MIN(len, sizeof r));
    virtqueue_push(cmd->vq, &cmd->elem, len);
    if (t->fault == F_TWICE) { forge(vdev, index, len, 1); }
    if (t->fault == F_INDEX) { forge(vdev, index, len, 5000); }
    if (tell) { virtio_notify(vdev, cmd->vq); }
    cmd->finished = true;
    return true;
}

static void vgpu_tick(void *opaque)
{
    VgpuTest *t = opaque;
    VirtIOGPUBase *b = VIRTIO_GPU_BASE(t);
    if (t->fault == F_STORM) {
        b->virtio_config.events_read |= VIRTIO_GPU_EVENT_DISPLAY;
        virtio_notify_config(VIRTIO_DEVICE(t));
        timer_mod(t->timer, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 1);
    } else {
        VIRTIO_GPU_BASE_CLASS(parent)->gl_flushed(b); /* (answers what waits for its fence) */
    }
}

static void set_fault(VgpuTest *t, const char *v, Error **errp)
{
    size_t n = strlen(v);
    bool stays = n && v[n - 1] == '!';
    for (int i = 0; i < ARRAY_SIZE(names); i++) {
        if (strlen(names[i]) != n - stays || strncmp(names[i], v, n - stays)) { continue; }
        t->fault = i;
        t->stays = stays;
        if (t->timer && i == F_STORM) { timer_mod(t->timer, qemu_clock_get_ms(QEMU_CLOCK_VIRTUAL) + 1); }
        return;
    }
    error_setg(errp, "no fault is called '%s'", v);
}
static void prop_set_fault(Object *o, const char *v, Error **errp) { set_fault(VGPU_TEST(o), v, errp); }
static char *prop_get_fault(Object *o, Error **errp) { return g_strdup(names[VGPU_TEST(o)->fault]); }

/* ---------------------------------------------------------------- 3D */

#define TAKE(x) (iov_to_buf(cmd->elem.out_sg, cmd->elem.out_num, 0, &x, sizeof x) == sizeof x)
#define NUM(x) GUINT_TO_POINTER(x)

static bool has_ctx(VgpuTest *t, uint32_t c) { return c && c < CONTEXTS && t->ctx[c / 8] >> c % 8 & 1; }
static gpointer pair(uint32_t c, uint32_t r) { return (gpointer)(uintptr_t)((uint64_t)c << 32 | r); }
static Res *find(VgpuTest *t, uint32_t id) { return g_hash_table_lookup(t->res, NUM(id)); }

static void unmap(VgpuTest *t, Res *r)
{
    if (!r->mr) { return; }
    memory_region_del_subregion(&VIRTIO_GPU_BASE(t)->hostmem, r->mr);
    object_unparent(OBJECT(r->mr));
    r->mr = NULL;
}
static void no_backing(VgpuTest *t, Res *r)
{
    if (r->iov) { virtio_gpu_cleanup_mapping_iov(VIRTIO_GPU(t), r->iov, r->niov); }
    g_free(r->addrs);
    r->iov = NULL; r->addrs = NULL; r->niov = 0;
}
static void drop(VgpuTest *t, Res *r)
{
    unmap(t, r);
    no_backing(t, r);
    if (r->data) { qemu_vfree(r->data); }
    g_hash_table_remove(t->res, NUM(r->id));
    g_free(r);
}
static gboolean of_res(gpointer k, gpointer v, gpointer id) { return (uint32_t)(uintptr_t)k == GPOINTER_TO_UINT(id); }
static gboolean of_ctx(gpointer k, gpointer v, gpointer id) { return (uint64_t)(uintptr_t)k >> 32 == GPOINTER_TO_UINT(id); }

/* Is the number new? */
static bool new_id(VgpuTest *t, uint32_t id)
{
    if (id && g_hash_table_add(t->seen, NUM(id))) { return true; }
    VERR("resource %u is made twice", id);
    return false;
}

/* A box of a resource without tiling: line by line */
static bool transfer(VgpuTest *t, Res *r, struct virtio_gpu_transfer_host_3d *x, bool to)
{
    uint64_t bpp = r->target ? 4 : 1, line = x->box.w * bpp;
    uint64_t stride = x->stride ? x->stride : line, layer = x->layer_stride ? x->layer_stride : stride * x->box.h;
    if (r->blob || x->level) { return true; }
    if ((uint64_t)x->box.x + x->box.w > r->w || (uint64_t)x->box.y + x->box.h > r->h || (uint64_t)x->box.z + x->box.d > r->d) { return false; }
    for (uint32_t z = 0; z < x->box.d; z++) {
        for (uint32_t y = 0; y < x->box.h; y++) {
            uint8_t *at = r->data + ((((uint64_t)x->box.z + z) * r->h + x->box.y + y) * r->w + x->box.x) * bpp;
            uint64_t off = x->offset + z * layer + y * stride;
            size_t n = to ? iov_to_buf(r->iov, r->niov, off, at, line) : iov_from_buf(r->iov, r->niov, off, at, line);
            if (n != line) { return false; }
        }
    }
    return true;
}

/* A command of the 3D part, or for a resource of it: true if it was one */
static bool three_d(VgpuTest *t, struct virtio_gpu_ctrl_command *cmd)
{
    VirtIOGPU *g = VIRTIO_GPU(t);
    VirtIOGPUBase *b = VIRTIO_GPU_BASE(t);
    uint32_t c = cmd->cmd_hdr.ctx_id, type = cmd->cmd_hdr.type;
    Res *r;

    switch (type) {
    case VIRTIO_GPU_CMD_GET_CAPSET_INFO: {
        struct virtio_gpu_get_capset_info q;
        struct virtio_gpu_resp_capset_info i = { .hdr.type = VIRTIO_GPU_RESP_OK_CAPSET_INFO };
        if (!TAKE(q)) { break; }
        if (q.capset_index > 1) { VERR("capability set %u of 2", q.capset_index); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER); }
        i.capset_id = q.capset_index + 1;
        i.capset_max_version = q.capset_index + 1;
        i.capset_max_size = q.capset_index ? 1384 : 308;
        answer(t, cmd, &i.hdr, sizeof i);
        return true;
    }
    case VIRTIO_GPU_CMD_GET_CAPSET: {
        struct virtio_gpu_get_capset q;
        struct { struct virtio_gpu_ctrl_hdr hdr; uint8_t d[1384]; } a = { .hdr.type = VIRTIO_GPU_RESP_OK_CAPSET };
        if (!TAKE(q)) { break; }
        if (q.capset_id < 1 || q.capset_id > 2) { VERR("capability set with the number %u", q.capset_id); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER); }
        a.d[0] = q.capset_id;
        answer(t, cmd, &a.hdr, sizeof a.hdr + (q.capset_id == 1 ? 308 : 1384));
        return true;
    }
    case VIRTIO_GPU_CMD_CTX_CREATE:
        if (!c || c >= CONTEXTS || has_ctx(t, c)) { VERR("context %u is made again, or cannot be", c); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID); }
        t->ctx[c / 8] |= 1 << c % 8;
        return wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA);
    case VIRTIO_GPU_CMD_CTX_DESTROY:
        if (!has_ctx(t, c)) { VERR("context %u ends and was not there", c); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID); }
        t->ctx[c / 8] &= ~(1 << c % 8);
        g_hash_table_foreach_remove(t->in, of_ctx, NUM(c));
        return wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA);
    case VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE:
    case VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE: {
        struct virtio_gpu_ctx_resource q;
        if (!TAKE(q)) { break; }
        if (!has_ctx(t, c) || !g_hash_table_contains(t->seen, NUM(q.resource_id))) { VERR("context %u or resource %u is not there", c, q.resource_id); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID); }
        if (type == VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE) { g_hash_table_add(t->in, pair(c, q.resource_id)); }
        else if (!g_hash_table_remove(t->in, pair(c, q.resource_id))) { VERR("resource %u leaves context %u and was not in it", q.resource_id, c); }
        return wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA);
    }
    case VIRTIO_GPU_CMD_RESOURCE_CREATE_3D: {
        struct virtio_gpu_resource_create_3d q;
        if (!TAKE(q)) { break; }
        uint64_t size = (uint64_t)q.width * q.height * MAX(q.depth, 1);
        if (!q.width || !q.height || q.width > 65536 * 1024 || q.height > 16384 || q.depth > 2048 || size > 64 * MiB) { return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER); }
        if (!new_id(t, q.resource_id)) { return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID); }
        r = g_new0(Res, 1);
        r->id = q.resource_id; r->w = q.width; r->h = q.height; r->d = MAX(q.depth, 1); r->target = q.target;
        r->size = ROUND_UP(size * (q.target ? 4 : 1), PAGE);
        r->data = qemu_memalign(PAGE, r->size);
        memset(r->data, 0, r->size);
        g_hash_table_insert(t->res, NUM(r->id), r);
        return wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA);
    }
    case VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB: {
        struct virtio_gpu_resource_create_blob q;
        if (!TAKE(q)) { break; }
        if (!q.size || q.size > 256 * MiB || q.size % PAGE || q.blob_mem < 1 || q.blob_mem > 3) { VERR("a blob of kind %u with %" PRIu64 " bytes", q.blob_mem, (uint64_t)q.size); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER); }
        if (q.blob_mem != VIRTIO_GPU_BLOB_MEM_GUEST && !has_ctx(t, c)) { VERR("a blob of the host without a context"); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID); }
        if (!new_id(t, q.resource_id)) { return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID); }
        r = g_new0(Res, 1);
        r->id = q.resource_id; r->blob = true; r->size = q.size;
        if (q.nr_entries && virtio_gpu_create_mapping_iov(g, q.nr_entries, sizeof q, cmd, &r->addrs, &r->iov, &r->niov)) {
            VERR("the pages of blob %u", r->id);
            g_free(r);
            return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_UNSPEC);
        }
        if (iov_size(r->iov, r->niov) < (q.blob_mem == VIRTIO_GPU_BLOB_MEM_HOST3D ? 0 : r->size)) { VERR("blob %u has fewer pages than bytes", r->id); }
        g_hash_table_insert(t->res, NUM(r->id), r);
        return wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA);
    }
    case VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB: {
        struct virtio_gpu_resource_map_blob q;
        struct virtio_gpu_resp_map_info i = { .hdr.type = VIRTIO_GPU_RESP_OK_MAP_INFO, .map_info = VIRTIO_GPU_MAP_CACHE_CACHED };
        if (!TAKE(q)) { break; }
        r = find(t, q.resource_id);
        if (!r || !r->blob || r->mr || q.offset % PAGE || q.offset > b->conf.hostmem || r->size > b->conf.hostmem - q.offset) { VERR("blob %u cannot be mapped at %#" PRIx64, q.resource_id, (uint64_t)q.offset); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER); }
        if (memory_region_find(&b->hostmem, q.offset, r->size).mr) { VERR("the place of blob %u in the window is taken", r->id); }
        g_autofree char *name = g_strdup_printf("vgpu-blob-%u", r->id);
        r->mr = g_new0(MemoryRegion, 1);
        if (!r->data) { r->data = qemu_memalign(qemu_real_host_page_size(), ROUND_UP(r->size, qemu_real_host_page_size())); memset(r->data, 0, r->size); }
        memory_region_init_ram_ptr(r->mr, OBJECT(t), name, r->size, r->data);
        OBJECT(r->mr)->free = g_free;
        memory_region_add_subregion(&b->hostmem, q.offset, r->mr);
        answer(t, cmd, &i.hdr, sizeof i);
        return true;
    }
    case VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB: {
        struct virtio_gpu_resource_unmap_blob q;
        if (!TAKE(q)) { break; }
        r = find(t, q.resource_id);
        if (!r || !r->mr) { VERR("blob %u is not mapped", q.resource_id); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID); }
        unmap(t, r);
        return wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA);
    }
    case VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: {
        struct virtio_gpu_resource_attach_backing q;
        if (!TAKE(q) || !(r = find(t, q.resource_id))) { return false; }
        if (r->iov) { VERR("resource %u has pages", r->id); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_UNSPEC); }
        return wrong(t, cmd, virtio_gpu_create_mapping_iov(g, q.nr_entries, sizeof q, cmd, &r->addrs, &r->iov, &r->niov) ? VIRTIO_GPU_RESP_ERR_UNSPEC : VIRTIO_GPU_RESP_OK_NODATA);
    }
    case VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING: {
        struct virtio_gpu_resource_detach_backing q;
        if (!TAKE(q) || !(r = find(t, q.resource_id))) { return false; }
        no_backing(t, r);
        return wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA);
    }
    case VIRTIO_GPU_CMD_RESOURCE_UNREF: {
        struct virtio_gpu_resource_unref q;
        if (!TAKE(q)) { break; }
        if (g_hash_table_foreach_remove(t->in, of_res, NUM(q.resource_id))) { VERR("resource %u ends and is still in a context", q.resource_id); }
        if (!(r = find(t, q.resource_id))) { return false; }
        if (r->mr) { VERR("blob %u ends and is still mapped", r->id); }
        drop(t, r);
        return wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA);
    }
    case VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: {
        struct virtio_gpu_resource_create_2d q;
        if (TAKE(q)) { new_id(t, q.resource_id); }
        return false;
    }
    case VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: {
        struct virtio_gpu_transfer_to_host_2d q;
        /* (nothing to do for a blob of the guest's pages, and no mistake) */
        return TAKE(q) && (r = find(t, q.resource_id)) && r->blob ? wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA) : false;
    }
    case VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D:
    case VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D: {
        struct virtio_gpu_transfer_host_3d q;
        if (!TAKE(q)) { break; }
        r = find(t, q.resource_id);
        if (!r || (c && !g_hash_table_contains(t->in, pair(c, r->id)))) { VERR("a transfer of resource %u, which context %u has not", q.resource_id, c); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID); }
        return wrong(t, cmd, transfer(t, r, &q, type == VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D) ? VIRTIO_GPU_RESP_OK_NODATA : VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
    }
    case VIRTIO_GPU_CMD_SUBMIT_3D: {
        struct virtio_gpu_cmd_submit q;
        if (!TAKE(q)) { break; }
        if (!has_ctx(t, c)) { VERR("commands for context %u, which is not there", c); return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID); }
        if (iov_size(cmd->elem.out_sg, cmd->elem.out_num) != sizeof q + (uint64_t)q.size) { VERR("%u bytes of commands, %zu are there", q.size, iov_size(cmd->elem.out_sg, cmd->elem.out_num) - sizeof q); }
        return wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA);
    }
    case VIRTIO_GPU_CMD_SET_SCANOUT: {
        struct virtio_gpu_set_scanout q;
        /* (a 3D resource is taken and not shown) */
        return TAKE(q) && find(t, q.resource_id) ? wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA) : false;
    }
    case VIRTIO_GPU_CMD_SET_SCANOUT_BLOB:
        return wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA);
    case VIRTIO_GPU_CMD_RESOURCE_FLUSH: {
        struct virtio_gpu_resource_flush q;
        return TAKE(q) && find(t, q.resource_id) ? wrong(t, cmd, VIRTIO_GPU_RESP_OK_NODATA) : false;
    }
    default: return false;
    }
    VERR("command %#x is too short", type);
    return wrong(t, cmd, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
}

static void vgpu_process(VirtIOGPU *g, struct virtio_gpu_ctrl_command *cmd)
{
    VgpuTest *t = VGPU_TEST(g);
    if (!TAKE(cmd->cmd_hdr)) { VERR("a command without a header"); done(t, cmd, VIRTIO_GPU_RESP_ERR_UNSPEC); return; }
    if (cmd->cmd_hdr.flags & VIRTIO_GPU_FLAG_FENCE) {
        if (cmd->cmd_hdr.fence_id <= t->fence) { VERR("fence %" PRIu64 " after %" PRIu64, (uint64_t)cmd->cmd_hdr.fence_id, t->fence); }
        t->fence = cmd->cmd_hdr.fence_id;
    }
    if (t->fault && nonsense(t, cmd)) { return; }
    if (t->gl && three_d(t, cmd)) { return; }
    parent->process_cmd(g, cmd);
}

/* ---------------------------------------------------------------- the device */

static void vgpu_reset(VirtIODevice *vdev)
{
    VgpuTest *t = VGPU_TEST(vdev);
    GHashTableIter i;
    gpointer v;
    if (!t->stays) { t->fault = F_NONE; }
    if (t->fault != F_STORM) { timer_del(t->timer); }
    for (g_hash_table_iter_init(&i, t->res); g_hash_table_iter_next(&i, NULL, &v); g_hash_table_iter_init(&i, t->res)) { drop(t, v); }
    g_hash_table_remove_all(t->seen);
    g_hash_table_remove_all(t->in);
    memset(t->ctx, 0, sizeof t->ctx);
    t->fence = 0;
    parent_reset(vdev);
}

static void vgpu_config(VirtIODevice *vdev, uint8_t *config)
{
    VgpuTest *t = VGPU_TEST(vdev);
    struct virtio_gpu_config *c = (void *)config;
    parent_config(vdev, config);
    if (t->gl) { c->num_capsets = cpu_to_le32(2); }
    if (t->fault == F_CONFIG) { c->num_scanouts = c->num_capsets = 0xffffffff; }
}

static uint64_t vgpu_features(VirtIODevice *vdev, uint64_t f, Error **errp)
{
    VgpuTest *t = VGPU_TEST(vdev);
    f = parent_features(vdev, f, errp);
    if (t->gl) { f |= 1 << VIRTIO_GPU_F_VIRGL | 1 << VIRTIO_GPU_F_RESOURCE_BLOB | 1 << VIRTIO_GPU_F_CONTEXT_INIT; }
    return f;
}

static void vgpu_realize(DeviceState *dev, Error **errp)
{
    VgpuTest *t = VGPU_TEST(dev);
    t->timer = timer_new_ms(QEMU_CLOCK_VIRTUAL, vgpu_tick, t);
    t->res = g_hash_table_new(NULL, NULL);
    t->seen = g_hash_table_new(NULL, NULL);
    t->in = g_hash_table_new(NULL, NULL);
    VIRTIO_DEVICE_CLASS(parent)->realize(dev, errp);
    if (t->start && !*errp) {
        /* (the firmware and the kernel reset the device before they use it) */
        g_autofree char *s = g_strdup_printf("%s%s", t->start, g_str_has_suffix(t->start, "!") ? "" : "!");
        set_fault(t, s, errp);
    }
}

static void vgpu_init(Object *o) { object_property_add_str(o, "fault", prop_get_fault, prop_set_fault); }

static const Property vgpu_props[] = {
    DEFINE_PROP_BOOL("gl", VgpuTest, gl, false),
    DEFINE_PROP_STRING("start", VgpuTest, start),
};

static void vgpu_class_init(ObjectClass *k, const void *data)
{
    VirtioDeviceClass *v = VIRTIO_DEVICE_CLASS(k);
    parent = VIRTIO_GPU_CLASS(object_class_get_parent(k));
    parent_reset = v->reset;
    parent_config = v->get_config;
    parent_features = v->get_features;
    v->realize = vgpu_realize;
    v->reset = vgpu_reset;
    v->get_config = vgpu_config;
    v->get_features = vgpu_features;
    VIRTIO_GPU_CLASS(k)->process_cmd = vgpu_process;
    device_class_set_props(DEVICE_CLASS(k), vgpu_props);
}

static const TypeInfo vgpu_info = {
    .name = TYPE_VGPU_TEST,
    .parent = TYPE_VIRTIO_GPU,
    .instance_size = sizeof(VgpuTest),
    .instance_init = vgpu_init,
    .class_init = vgpu_class_init,
};

#define TYPE_VGPU_TEST_PCI "virtio-gpu-test-pci"
typedef struct VgpuTestPCI { VirtIOGPUPCIBase parent_obj; VgpuTest vdev; } VgpuTestPCI;
DECLARE_INSTANCE_CHECKER(VgpuTestPCI, VGPU_TEST_PCI, TYPE_VGPU_TEST_PCI)

static void vgpu_pci_init(Object *o)
{
    VgpuTestPCI *d = VGPU_TEST_PCI(o);
    virtio_instance_init_common(o, &d->vdev, sizeof(d->vdev), TYPE_VGPU_TEST);
    VIRTIO_GPU_PCI_BASE(o)->vgpu = VIRTIO_GPU_BASE(&d->vdev);
}

static const VirtioPCIDeviceTypeInfo vgpu_pci_info = {
    .generic_name = TYPE_VGPU_TEST_PCI,
    .parent = TYPE_VIRTIO_GPU_PCI_BASE,
    .instance_size = sizeof(VgpuTestPCI),
    .instance_init = vgpu_pci_init,
};

static void vgpu_types(void)
{
    type_register_static(&vgpu_info);
    virtio_pci_types_register(&vgpu_pci_info);
}
type_init(vgpu_types)
