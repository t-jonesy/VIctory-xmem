// GEM_VA2 kernel test (no Mesa): exercises the proposed AMDGPU_GEM_VA2 ioctl (Natalie Vock's
// "drm/amdgpu: Rework VM update ops for batching and explicit sync" v2) on the running kernel.
// Mappings are checked by SDMA copies out of the test VA range into a CPU-visible buffer; the
// explicit-sync tests hold a GFX job busy (CP DMA copies between always-valid BOs that never touch the
// test range) and look at whether a page-table update's out fence signals before that job is done.
//
//   ./va2_test [--busy N] [--prt] [--destructive] [/dev/dri/renderD128]
//
// --prt          also reads a PRT (unbacked) page back (expects zeros; a VM fault would show in dmesg)
// --destructive  also fails a call that contains a REPLACE (rollback of cleared mappings; this
//                corrupted the kernel's mapping list before LOCAL patch 0012)
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <amdgpu.h>
#include <amdgpu_drm.h>
#include <xf86drm.h>

#ifndef DRM_AMDGPU_GEM_VA2
#define DRM_AMDGPU_GEM_VA2 0x1C
struct drm_amdgpu_gem_va_mapping {
   __u32 handle, operation, flags, _pad;
   __u64 va, offset_in_bo, map_size;
};
struct drm_amdgpu_gem_va2 {
   __u32 num_mappings, _pad;
   __u64 mappings;
   __u32 num_syncobjs_in, num_syncobjs_out;
   __u64 syncobjs_in, timeline_points_in, syncobjs_out, timeline_points_out;
};
#endif

#define PAGE  65536ull
#define RANGE (64ull << 20)

static int fd;
static amdgpu_device_handle dev;
static amdgpu_context_handle ctx;
static int failures, passes, skips;
static unsigned busy_packets = 60000;

#define RESULT(ok, ...)                                                                            \
   do {                                                                                            \
      printf("%s: ", (ok) ? "PASS" : "FAIL");                                                      \
      printf(__VA_ARGS__);                                                                         \
      printf("\n");                                                                                \
      if (ok)                                                                                      \
         passes++;                                                                                 \
      else                                                                                         \
         failures++;                                                                               \
   } while (0)

#define SKIP(...)                                                                                  \
   do {                                                                                            \
      printf("SKIP: ");                                                                            \
      printf(__VA_ARGS__);                                                                         \
      printf("\n");                                                                                \
      skips++;                                                                                     \
   } while (0)

struct bo {
   amdgpu_bo_handle bo;
   uint32_t handle;
   uint64_t size, va;
   amdgpu_va_handle vah;
   uint32_t *map;
};

static struct bo bo_new(uint64_t size, uint32_t domain, uint64_t flags, bool map_own_va)
{
   struct amdgpu_bo_alloc_request req = {.alloc_size = size, .phys_alignment = PAGE, .preferred_heap = domain,
                                         .flags = flags};
   struct bo b = {.size = size};
   if (amdgpu_bo_alloc(dev, &req, &b.bo)) {
      fprintf(stderr, "bo alloc failed\n");
      exit(2);
   }
   amdgpu_bo_export(b.bo, amdgpu_bo_handle_type_kms, &b.handle);
   if (flags & AMDGPU_GEM_CREATE_CPU_ACCESS_REQUIRED)
      amdgpu_bo_cpu_map(b.bo, (void **)&b.map);
   if (map_own_va) {
      amdgpu_va_range_alloc(dev, amdgpu_gpu_va_range_general, size, PAGE, 0, &b.va, &b.vah, 0);
      if (amdgpu_bo_va_op_raw(dev, b.bo, 0, size, b.va,
                              AMDGPU_VM_PAGE_READABLE | AMDGPU_VM_PAGE_WRITEABLE | AMDGPU_VM_PAGE_EXECUTABLE,
                              AMDGPU_VA_OP_MAP)) {
         fprintf(stderr, "bo map failed\n");
         exit(2);
      }
   }
   return b;
}

static void fill(struct bo *b, uint32_t tag)
{
   for (uint64_t i = 0; i < b->size / 4; i++)
      b->map[i] = tag | (uint32_t)(i / (PAGE / 4)) << 12 | (uint32_t)(i & 0xfff);
}

static uint32_t expect_word(uint32_t tag, uint64_t page, uint64_t word)
{
   return tag | (uint32_t)page << 12 | (uint32_t)(word & 0xfff);
}

/* ---- GEM_VA2 ---- */
static uint32_t va2_syncobj;
static uint64_t va2_point;

static int va2_call(const struct drm_amdgpu_gem_va_mapping *m, uint32_t n, const uint32_t *in, const uint64_t *in_pts,
                    uint32_t n_in, uint64_t *out_point, unsigned ioctl_size)
{
   union {
      struct drm_amdgpu_gem_va2 a;
      uint8_t pad[64];
   } args;
   uint64_t point = va2_point + 1;
   memset(&args, 0, sizeof(args));
   args.a.num_mappings = n;
   args.a.mappings = (uintptr_t)m;
   args.a.num_syncobjs_in = n_in;
   args.a.syncobjs_in = (uintptr_t)in;
   args.a.timeline_points_in = (uintptr_t)in_pts;
   if (out_point) {
      args.a.num_syncobjs_out = 1;
      args.a.syncobjs_out = (uintptr_t)&va2_syncobj;
      args.a.timeline_points_out = (uintptr_t)&point;
   }
   int r = drmCommandWrite(fd, DRM_AMDGPU_GEM_VA2, &args, ioctl_size ? ioctl_size : sizeof(args.a));
   if (!r && out_point) {
      va2_point = point;
      *out_point = point;
   }
   return r;
}

static int va2(const struct drm_amdgpu_gem_va_mapping *m, uint32_t n, uint64_t *out_point)
{
   return va2_call(m, n, NULL, NULL, 0, out_point, 0);
}

static struct drm_amdgpu_gem_va_mapping op(uint32_t operation, const struct bo *b, uint64_t offset, uint64_t va,
                                           uint64_t size)
{
   return (struct drm_amdgpu_gem_va_mapping){
      .handle = b ? b->handle : 0,
      .operation = operation,
      .flags = b ? AMDGPU_VM_PAGE_READABLE | AMDGPU_VM_PAGE_WRITEABLE : 0,
      .va = va,
      .offset_in_bo = offset,
      .map_size = size,
   };
}

static bool point_signaled(uint32_t syncobj, uint64_t point)
{
   uint64_t value = 0;
   amdgpu_cs_syncobj_query(dev, &syncobj, &value, 1);
   return value >= point;
}

static bool point_wait(uint32_t syncobj, uint64_t point, int64_t ms)
{
   struct timespec ts;
   clock_gettime(CLOCK_MONOTONIC, &ts);
   int64_t deadline = ts.tv_sec * 1000000000ll + ts.tv_nsec + ms * 1000000ll;
   return !amdgpu_cs_syncobj_timeline_wait(dev, &syncobj, &point, 1, deadline,
                                           DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
                                           NULL);
}

/* ---- submissions ---- */
static struct bo ib_sdma, ib_gfx;

static uint64_t submit(uint32_t ip, struct bo *ib, unsigned dwords, uint32_t signal_syncobj, uint64_t signal_point)
{
   struct drm_amdgpu_cs_chunk chunks[2];
   struct drm_amdgpu_cs_chunk_ib ibc = {.va_start = ib->va, .ib_bytes = dwords * 4, .ip_type = ip};
   struct drm_amdgpu_cs_chunk_syncobj sig = {.handle = signal_syncobj, .point = signal_point};
   unsigned n = 0;
   chunks[n++] = (struct drm_amdgpu_cs_chunk){AMDGPU_CHUNK_ID_IB, sizeof(ibc) / 4, (uintptr_t)&ibc};
   if (signal_syncobj)
      chunks[n++] = (struct drm_amdgpu_cs_chunk){AMDGPU_CHUNK_ID_SYNCOBJ_TIMELINE_SIGNAL, sizeof(sig) / 4,
                                                 (uintptr_t)&sig};
   uint64_t seq = 0;
   int r = amdgpu_cs_submit_raw2(dev, ctx, 0, n, chunks, &seq);
   if (r) {
      fprintf(stderr, "CS failed (%d)\n", r);
      exit(2);
   }
   return seq;
}

static bool job_done(uint32_t ip, uint64_t seq, uint64_t timeout_ns)
{
   struct amdgpu_cs_fence f = {.context = ctx, .ip_type = ip, .fence = seq};
   uint32_t expired = 0;
   amdgpu_cs_query_fence_status(&f, timeout_ns, 0, &expired);
   return expired;
}

/* SDMA linear copy, waited for. */
static void sdma_copy(uint64_t src, uint64_t dst, uint64_t bytes)
{
   unsigned n = 0;
   for (uint64_t done = 0; done < bytes;) {
      uint64_t chunk = bytes - done < (1u << 21) ? bytes - done : (1u << 21);
      ib_sdma.map[n++] = 0x00000001; /* SDMA_OPCODE_COPY, SUB_OPCODE_LINEAR */
      ib_sdma.map[n++] = (uint32_t)chunk - 1;
      ib_sdma.map[n++] = 0;
      ib_sdma.map[n++] = (uint32_t)(src + done);
      ib_sdma.map[n++] = (uint32_t)((src + done) >> 32);
      ib_sdma.map[n++] = (uint32_t)(dst + done);
      ib_sdma.map[n++] = (uint32_t)((dst + done) >> 32);
      done += chunk;
   }
   while (n & 15)
      ib_sdma.map[n++] = 0; /* SDMA NOP */
   __sync_synchronize();
   uint64_t seq = submit(AMDGPU_HW_IP_DMA, &ib_sdma, n, 0, 0);
   if (!job_done(AMDGPU_HW_IP_DMA, seq, 5000000000ull)) {
      fprintf(stderr, "SDMA copy timed out\n");
      exit(2);
   }
}

/* A GFX job that stays busy for a while: CP DMA copies between two always-valid BOs. */
static struct bo busy_a, busy_b;

static uint64_t gfx_busy(uint32_t signal_syncobj, uint64_t signal_point)
{
   unsigned n = 0;
   const unsigned max = (unsigned)(ib_gfx.size / 4) - 16;
   for (unsigned i = 0; i < busy_packets && n + 7 < max; i++) {
      const uint64_t src = (i & 1) ? busy_a.va : busy_b.va, dst = (i & 1) ? busy_b.va : busy_a.va;
      ib_gfx.map[n++] = (3u << 30) | (5u << 16) | (0x50u << 8); /* PKT3(DMA_DATA, 5) */
      ib_gfx.map[n++] = (3u << 20) | (3u << 29) | ((i & 255) == 255 ? 1u << 31 : 0); /* DST/SRC via L2, CP_SYNC now and then */
      ib_gfx.map[n++] = (uint32_t)src;
      ib_gfx.map[n++] = (uint32_t)(src >> 32);
      ib_gfx.map[n++] = (uint32_t)dst;
      ib_gfx.map[n++] = (uint32_t)(dst >> 32);
      ib_gfx.map[n++] = 32768 - 256;
   }
   while (n & 7)
      ib_gfx.map[n++] = 0xffff1000; /* type-3 NOP filler */
   __sync_synchronize();
   return submit(AMDGPU_HW_IP_GFX, &ib_gfx, n, signal_syncobj, signal_point);
}

static int64_t now_us(void)
{
   struct timespec ts;
   clock_gettime(CLOCK_MONOTONIC, &ts);
   return ts.tv_sec * 1000000ll + ts.tv_nsec / 1000;
}

/* ---- checks ---- */
static struct bo dst;
static uint64_t test_va;
static amdgpu_va_handle test_vah;

/* Copies `pages` pages at va into dst and checks them against (tag, first page of the source BO). */
static bool check(uint64_t va, uint64_t pages, const uint32_t *tags, const uint64_t *src_pages)
{
   memset(dst.map, 0x5a, pages * PAGE);
   sdma_copy(va, dst.va, pages * PAGE);
   for (uint64_t p = 0; p < pages; p++) {
      for (uint64_t w = 0; w < PAGE / 4; w += 509) {
         uint32_t want = tags[p] ? expect_word(tags[p], src_pages[p], w) : 0;
         uint32_t got = dst.map[p * PAGE / 4 + w];
         if (got != want) {
            printf("   page %" PRIu64 " word %" PRIu64 ": got 0x%08x, want 0x%08x\n", p, w, got, want);
            return false;
         }
      }
   }
   return true;
}

int main(int argc, char **argv)
{
   const char *node = "/dev/dri/renderD128";
   bool prt = false, destructive = false;
   for (int i = 1; i < argc; i++) {
      if (!strcmp(argv[i], "--prt"))
         prt = true;
      else if (!strcmp(argv[i], "--destructive"))
         destructive = true;
      else if (!strcmp(argv[i], "--busy") && i + 1 < argc)
         busy_packets = atoi(argv[++i]);
      else
         node = argv[i];
   }

   uint32_t major, minor;
   fd = open(node, O_RDWR | O_CLOEXEC);
   if (fd < 0 || amdgpu_device_initialize(fd, &major, &minor, &dev)) {
      perror(node);
      return 2;
   }
   printf("amdgpu KMS %u.%u on %s\n", major, minor, node);
   if (major != 3 || minor < 67)
      printf("note: GEM_VA2 is announced by 3.67 (patch 10/10); trying anyway\n");

   amdgpu_cs_ctx_create(dev, &ctx);
   amdgpu_cs_create_syncobj2(dev, 0, &va2_syncobj);

   /* T0: the ioctl exists, and both size encodings are accepted. */
   int r56 = va2_call(NULL, 0, NULL, NULL, 0, NULL, 56), r64 = va2_call(NULL, 0, NULL, NULL, 0, NULL, 64);
   RESULT(!r56, "empty GEM_VA2 call, struct size 56 encoded (%d)", r56);
   printf("      (64-byte encoding: %d; the v2 uapi header encoded the old 64-byte struct)\n", r64);
   if (r56 && r64) {
      printf("no GEM_VA2 on this kernel\n");
      return 1;
   }

   const uint64_t av = AMDGPU_GEM_CREATE_VM_ALWAYS_VALID | AMDGPU_GEM_CREATE_CPU_ACCESS_REQUIRED;
   ib_sdma = bo_new(1 << 20, AMDGPU_GEM_DOMAIN_GTT, av, true);
   ib_gfx = bo_new(4 << 20, AMDGPU_GEM_DOMAIN_GTT, av, true);
   dst = bo_new(8 * PAGE, AMDGPU_GEM_DOMAIN_GTT, av, true);
   busy_a = bo_new(PAGE, AMDGPU_GEM_DOMAIN_VRAM, AMDGPU_GEM_CREATE_VM_ALWAYS_VALID, true);
   busy_b = bo_new(PAGE, AMDGPU_GEM_DOMAIN_VRAM, AMDGPU_GEM_CREATE_VM_ALWAYS_VALID, true);
   struct bo A = bo_new(PAGE, AMDGPU_GEM_DOMAIN_GTT, av, false);
   struct bo B = bo_new(PAGE, AMDGPU_GEM_DOMAIN_GTT, av, false);
   struct bo C = bo_new(4 * PAGE, AMDGPU_GEM_DOMAIN_GTT, av, false);
   struct bo N = bo_new(PAGE, AMDGPU_GEM_DOMAIN_GTT, AMDGPU_GEM_CREATE_CPU_ACCESS_REQUIRED, false); /* not always valid */
   fill(&A, 0xa0000000);
   fill(&B, 0xb0000000);
   fill(&C, 0xc0000000);
   fill(&N, 0xd0000000);
   amdgpu_va_range_alloc(dev, amdgpu_gpu_va_range_general, RANGE, 2 << 20, 0, &test_va, &test_vah, 0);
   const uint64_t V = test_va;

   /* T1: two maps in one call, out timeline point. */
   {
      struct drm_amdgpu_gem_va_mapping m[2] = {op(AMDGPU_VA_OP_MAP, &A, 0, V, PAGE),
                                               op(AMDGPU_VA_OP_MAP, &B, 0, V + PAGE, PAGE)};
      uint64_t pt = 0;
      int r = va2(m, 2, &pt);
      bool sig = !r && point_wait(va2_syncobj, pt, 2000);
      uint32_t tags[2] = {0xa0000000, 0xb0000000};
      uint64_t pages[2] = {0, 0};
      RESULT(!r && sig && check(V, 2, tags, pages), "MAP x2 in one call (r=%d, point %" PRIu64 " signalled=%d)", r,
             pt, sig);
   }

   /* T2: swap both pages with two REPLACEs in one call. */
   {
      struct drm_amdgpu_gem_va_mapping m[2] = {op(AMDGPU_VA_OP_REPLACE, &B, 0, V, PAGE),
                                               op(AMDGPU_VA_OP_REPLACE, &A, 0, V + PAGE, PAGE)};
      uint64_t pt = 0;
      int r = va2(m, 2, &pt);
      point_wait(va2_syncobj, pt, 2000);
      uint32_t tags[2] = {0xb0000000, 0xa0000000};
      uint64_t pages[2] = {0, 0};
      RESULT(!r && check(V, 2, tags, pages), "REPLACE x2 (swap) in one call (r=%d)", r);
   }

   /* T3: REPLACE one page inside a 4-page mapping: the rest must stay mapped. */
   {
      const uint64_t W = V + 4 * PAGE;
      struct drm_amdgpu_gem_va_mapping m1 = op(AMDGPU_VA_OP_MAP, &C, 0, W, 4 * PAGE);
      struct drm_amdgpu_gem_va_mapping m2 = op(AMDGPU_VA_OP_REPLACE, &B, 0, W + PAGE, PAGE);
      uint64_t pt = 0;
      int r = va2(&m1, 1, &pt);
      if (!r)
         r = va2(&m2, 1, &pt);
      point_wait(va2_syncobj, pt, 2000);
      uint32_t tags[4] = {0xc0000000, 0xb0000000, 0xc0000000, 0xc0000000};
      uint64_t pages[4] = {0, 0, 2, 3};
      RESULT(!r && check(W, 4, tags, pages), "REPLACE inside a larger mapping keeps the rest (r=%d)", r);
      printf("      (patch 04 frees the whole old mapping and maps the remainder again: with explicit sync work\n"
             "       in flight can see the remainder unmapped for a moment; see the dmesg check in the plan)\n");
   }

   /* T4: CLEAR, then another BO can be mapped there. */
   {
      struct drm_amdgpu_gem_va_mapping c = op(AMDGPU_VA_OP_CLEAR, NULL, 0, V + PAGE, PAGE);
      struct drm_amdgpu_gem_va_mapping m = op(AMDGPU_VA_OP_MAP, &B, 0, V + PAGE, PAGE);
      uint64_t pt = 0;
      int r = va2(&c, 1, &pt);
      int r2 = r ? -1 : va2(&m, 1, &pt);
      point_wait(va2_syncobj, pt, 2000);
      uint32_t tags[1] = {0xb0000000};
      uint64_t pages[1] = {0};
      RESULT(!r && !r2 && check(V + PAGE, 1, tags, pages), "CLEAR then MAP at the same VA (r=%d, %d)", r, r2);
   }

   /* T5: UNMAP by (handle, va); then the VA is free. */
   {
      const uint64_t U = V + 8 * PAGE;
      struct drm_amdgpu_gem_va_mapping m = op(AMDGPU_VA_OP_MAP, &A, 0, U, PAGE);
      struct drm_amdgpu_gem_va_mapping u = op(AMDGPU_VA_OP_UNMAP, &A, 0, U, PAGE);
      struct drm_amdgpu_gem_va_mapping m2 = op(AMDGPU_VA_OP_MAP, &B, 0, U, PAGE);
      uint64_t pt = 0;
      int r = va2(&m, 1, &pt), r2 = va2(&u, 1, &pt), r3 = r2 ? -1 : va2(&m2, 1, &pt);
      point_wait(va2_syncobj, pt, 2000);
      uint32_t tags[1] = {0xb0000000};
      uint64_t pages[1] = {0};
      RESULT(!r && !r2 && !r3 && check(U, 1, tags, pages), "UNMAP (r=%d, %d, %d)%s", r, r2, r3,
             r2 == -ENOENT ? " -- -ENOENT: patch 09 passes .flags as the address (fixed by LOCAL 0012)" : "");
   }

   /* T6: a failing call is rolled back: its first MAP must not stay. */
   {
      const uint64_t X = V + 9 * PAGE;
      struct drm_amdgpu_gem_va_mapping m[2] = {op(AMDGPU_VA_OP_MAP, &A, 0, X, PAGE),
                                               op(AMDGPU_VA_OP_MAP, &A, 0, V, PAGE) /* V is mapped */};
      int r = va2(m, 2, NULL);
      int r2 = amdgpu_bo_va_op_raw(dev, B.bo, 0, PAGE, X, AMDGPU_VM_PAGE_READABLE, AMDGPU_VA_OP_MAP);
      RESULT(r && !r2, "failing call rolled back (call %d, GEM_VA MAP at the first op's VA afterwards %d)", r, r2);
      if (destructive) {
         struct drm_amdgpu_gem_va_mapping d[2] = {op(AMDGPU_VA_OP_REPLACE, &A, 0, V, PAGE),
                                                  op(AMDGPU_VA_OP_MAP, &A, 0, X, PAGE) /* X is mapped */};
         int rd = va2(d, 2, NULL);
         struct drm_amdgpu_gem_va_mapping rp = op(AMDGPU_VA_OP_REPLACE, &C, 0, V, PAGE);
         uint64_t pt = 0;
         int rr = va2(&rp, 1, &pt);
         point_wait(va2_syncobj, pt, 2000);
         uint32_t tags[1] = {0xc0000000};
         uint64_t pages[1] = {0};
         RESULT(rd && !rr && check(V, 1, tags, pages),
                "failing call with a REPLACE rolled back, the old mapping can be replaced later (%d, %d)", rd, rr);
      }
   }

   /* T7: explicit sync. A GFX job keeps busy (always-valid BOs only, nothing in the test range). */
   {
      const uint64_t E = V + 16 * PAGE;
      struct drm_amdgpu_gem_va_mapping m = op(AMDGPU_VA_OP_MAP, &A, 0, E, PAGE);
      struct drm_amdgpu_gem_va_mapping n = op(AMDGPU_VA_OP_MAP, &N, 0, E + PAGE, PAGE);
      uint64_t pt = 0;
      va2(&m, 1, &pt);
      va2(&n, 1, &pt);
      point_wait(va2_syncobj, pt, 2000);

      /* a) GEM_VA2 REPLACE of an always-valid mapping: should not wait for the busy job. */
      int64_t t0 = now_us();
      uint64_t seq = gfx_busy(0, 0);
      struct drm_amdgpu_gem_va_mapping rep = op(AMDGPU_VA_OP_REPLACE, &B, 0, E, PAGE);
      int r = va2(&rep, 1, &pt);
      bool early = !r && point_wait(va2_syncobj, pt, 1000) && !job_done(AMDGPU_HW_IP_GFX, seq, 0);
      bool ok_job = job_done(AMDGPU_HW_IP_GFX, seq, 5000000000ull);
      int64_t busy_us = now_us() - t0;
      if (!early && ok_job && busy_us < 20000)
         SKIP("explicit REPLACE: the busy job only lasted %" PRId64 " us; use --busy %u", busy_us, busy_packets * 4);
      else
         RESULT(early, "GEM_VA2 REPLACE (always-valid) done while a GFX job still ran (busy job %" PRId64 " us)",
                busy_us);

      /* b) the same with GEM_VA and its timeline out fence: implicit, waits for the job. */
      uint32_t old_sync = 0;
      amdgpu_cs_create_syncobj2(dev, 0, &old_sync);
      t0 = now_us();
      seq = gfx_busy(0, 0);
      struct drm_amdgpu_gem_va va = {.handle = A.handle, .operation = AMDGPU_VA_OP_REPLACE,
                                     .flags = AMDGPU_VM_PAGE_READABLE | AMDGPU_VM_PAGE_WRITEABLE, .va_address = E,
                                     .map_size = PAGE, .vm_timeline_point = 1, .vm_timeline_syncobj_out = old_sync};
      r = drmCommandWriteRead(fd, DRM_AMDGPU_GEM_VA, &va, sizeof(va));
      bool waited = !r && !point_signaled(old_sync, 1) && !job_done(AMDGPU_HW_IP_GFX, seq, 0);
      job_done(AMDGPU_HW_IP_GFX, seq, 5000000000ull);
      point_wait(old_sync, 1, 2000);
      printf("INFO: GEM_VA REPLACE out fence %s the busy job (r=%d, %" PRId64 " us)\n",
             waited ? "waited for" : "did not wait for", r, now_us() - t0);

      /* c) GEM_VA2 that takes away a mapping of a BO that is not always valid: implicit again. */
      t0 = now_us();
      seq = gfx_busy(0, 0);
      struct drm_amdgpu_gem_va_mapping rn = op(AMDGPU_VA_OP_REPLACE, &B, 0, E + PAGE, PAGE);
      r = va2(&rn, 1, &pt);
      bool waited2 = !r && !point_signaled(va2_syncobj, pt) && !job_done(AMDGPU_HW_IP_GFX, seq, 0);
      job_done(AMDGPU_HW_IP_GFX, seq, 5000000000ull);
      point_wait(va2_syncobj, pt, 2000);
      RESULT(waited2, "GEM_VA2 that unmaps a non-always-valid BO waits for the busy job (r=%d, %" PRId64 " us)", r,
             now_us() - t0);

      /* d) in-syncobj: GEM_VA2 waiting for the busy job's timeline point. */
      uint32_t job_sync = 0;
      amdgpu_cs_create_syncobj2(dev, 0, &job_sync);
      t0 = now_us();
      seq = gfx_busy(job_sync, 1);
      uint64_t in_pt = 1;
      struct drm_amdgpu_gem_va_mapping ra = op(AMDGPU_VA_OP_REPLACE, &A, 0, E, PAGE);
      r = va2_call(&ra, 1, &job_sync, &in_pt, 1, &pt, 0);
      bool held = !r && !point_signaled(va2_syncobj, pt) && !job_done(AMDGPU_HW_IP_GFX, seq, 0);
      job_done(AMDGPU_HW_IP_GFX, seq, 5000000000ull);
      bool after = point_wait(va2_syncobj, pt, 2000);
      RESULT(held && after, "GEM_VA2 with an in-syncobj waits for it (r=%d, %" PRId64 " us)", r, now_us() - t0);

      uint32_t tags[1] = {0xa0000000};
      uint64_t pages[1] = {0};
      RESULT(check(E, 1, tags, pages), "mapping after the explicit-sync tests");
   }

   /* T8: PRT: map a PRT range, put a page into it, read it back. */
   {
      const uint64_t P = V + 32 * PAGE;
      struct drm_amdgpu_gem_va_mapping m = {.operation = AMDGPU_VA_OP_MAP, .flags = AMDGPU_VM_PAGE_PRT, .va = P,
                                            .map_size = 8 * PAGE};
      struct drm_amdgpu_gem_va_mapping rp = op(AMDGPU_VA_OP_REPLACE, &A, 0, P + 2 * PAGE, PAGE);
      uint64_t pt = 0;
      int r = va2(&m, 1, &pt);
      int r2 = r ? -1 : va2(&rp, 1, &pt);
      point_wait(va2_syncobj, pt, 2000);
      uint32_t tags[1] = {0xa0000000};
      uint64_t pages[1] = {0};
      RESULT(!r && !r2 && check(P + 2 * PAGE, 1, tags, pages), "PRT MAP, then a page REPLACEd into it (%d, %d)", r,
             r2);
      if (prt) {
         uint32_t z[1] = {0};
         RESULT(check(P + 3 * PAGE, 1, z, pages), "PRT page reads zeros");
      }
      struct drm_amdgpu_gem_va_mapping un = {.operation = AMDGPU_VA_OP_REPLACE, .flags = AMDGPU_VM_PAGE_PRT,
                                             .va = P + 2 * PAGE, .map_size = PAGE};
      r = va2(&un, 1, &pt);
      RESULT(!r && point_wait(va2_syncobj, pt, 2000), "PRT REPLACE back over the page (%d)", r);
   }

   /* T9: a big batch: 256 REPLACEs alternating A/B over 256 pages, one call. */
   {
      const uint64_t Bv = V + 128 * PAGE;
      static struct drm_amdgpu_gem_va_mapping m[256];
      uint64_t pt = 0;
      struct drm_amdgpu_gem_va_mapping z = {.operation = AMDGPU_VA_OP_MAP, .flags = AMDGPU_VM_PAGE_PRT, .va = Bv,
                                            .map_size = 256 * PAGE};
      int r = va2(&z, 1, &pt);
      for (int i = 0; i < 256; i++)
         m[i] = op(AMDGPU_VA_OP_REPLACE, (i % 3) ? &A : &B, 0, Bv + i * PAGE, PAGE);
      int64_t t0 = now_us();
      int r2 = r ? -1 : va2(m, 256, &pt);
      int64_t call_us = now_us() - t0;
      point_wait(va2_syncobj, pt, 2000);
      bool ok = !r && !r2;
      for (int i = 0; ok && i < 256; i += 37) {
         uint32_t tags[1] = {(i % 3) ? 0xa0000000 : 0xb0000000};
         uint64_t pages[1] = {0};
         ok = check(Bv + i * PAGE, 1, tags, pages);
      }
      RESULT(ok, "256 REPLACEs into a PRT range in one call (%d, %d; ioctl %" PRId64 " us)", r, r2, call_us);
   }

   printf("%d passed, %d failed, %d skipped\n", passes, failures, skips);
   return failures ? 1 : 0;
}
