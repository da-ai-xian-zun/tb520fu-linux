// SPDX-License-Identifier: MIT
// Runtime-dlopen KDE KWin `zkde_screencast_unstable_v1` virtual monitor + PipeWire
// 120Hz zero-dialog frame & decoupled metadata-cursor capture shim (`x86_64` host).
// Zero DT_NEEDED dependencies on libpipewire-0.3.so or libwayland-client.so.

#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <wayland-client-core.h>
#include <pipewire/pipewire.h>
#include <spa/buffer/meta.h>
#include <spa/param/video/format-utils.h>

struct t5dp_damage_rect {
    int32_t x;
    int32_t y;
    uint32_t w;
    uint32_t h;
};

typedef void (*t5dp_on_frame_fn)(
    void *userdata,
    const uint8_t *bgra,
    uint32_t width,
    uint32_t height,
    uint32_t stride,
    uint32_t is_rgba,
    const struct t5dp_damage_rect *rects,
    uint32_t num_rects
);

typedef void (*t5dp_on_cursor_fn)(
    void *userdata,
    int32_t visible,
    int32_t x,
    int32_t y,
    int32_t hot_x,
    int32_t hot_y,
    const uint8_t *argb_bitmap,
    uint32_t bmp_w,
    uint32_t bmp_h,
    uint32_t bmp_stride,
    uint32_t bmp_format
);

/* Wayland dynamic function pointers */
struct wl_dyn {
    void *handle;
    struct wl_display *(*display_connect)(const char *);
    void (*display_disconnect)(struct wl_display *);
    int (*display_roundtrip)(struct wl_display *);
    int (*display_dispatch)(struct wl_display *);
    struct wl_proxy *(*proxy_marshal_flags)(
        struct wl_proxy *, uint32_t, const struct wl_interface *,
        uint32_t, uint32_t, ...);
    int (*proxy_add_listener)(struct wl_proxy *, void (**)(void), void *);
    uint32_t (*proxy_get_version)(struct wl_proxy *);
    const struct wl_interface *registry_iface;
};

/* PipeWire dynamic function pointers */
struct pw_dyn {
    void *handle;
    void (*init)(int *, char ***);
    struct pw_main_loop *(*main_loop_new)(const struct spa_dict *);
    void (*main_loop_destroy)(struct pw_main_loop *);
    struct pw_loop *(*main_loop_get_loop)(struct pw_main_loop *);
    int (*main_loop_run)(struct pw_main_loop *);
    int (*main_loop_quit)(struct pw_main_loop *);
    struct pw_properties *(*properties_new)(const char *, ...);
    struct pw_stream *(*stream_new_simple)(
        struct pw_loop *, const char *, struct pw_properties *,
        const struct pw_stream_events *, void *);
    void (*stream_destroy)(struct pw_stream *);
    int (*stream_connect)(
        struct pw_stream *, enum pw_direction, uint32_t,
        enum pw_stream_flags, const struct spa_pod **, uint32_t);
    int (*stream_update_params)(
        struct pw_stream *, const struct spa_pod **, uint32_t);
    struct pw_buffer *(*stream_dequeue_buffer)(struct pw_stream *);
    int (*stream_queue_buffer)(struct pw_stream *, struct pw_buffer *);
    void (*deinit)(void);
};

#define T5DP_MAX_CURSOR_DIM 256u

/* Inline zkde_screencast_unstable_v1 (v4) Wayland interface definitions */
static const struct wl_interface zkde_stream_iface;
static const struct wl_interface *virt_desc_types[] = {
    &zkde_stream_iface, NULL, NULL, NULL, NULL, NULL, NULL
};
static const struct wl_interface *null_types[8] = { NULL };

static const struct wl_message zkde_stream_reqs[] = {
    { "close", "", null_types },
};
static const struct wl_message zkde_stream_evts[] = {
    { "closed", "", null_types },
    { "created", "u", null_types },
    { "failed", "s", null_types },
};
static const struct wl_interface zkde_stream_iface = {
    "zkde_screencast_stream_unstable_v1", 4,
    1, zkde_stream_reqs,
    3, zkde_stream_evts,
};

static const struct wl_message zkde_mgr_reqs[] = {
    { "stream_output", "nou", null_types },
    { "stream_window", "nsu", null_types },
    { "stream_virtual_output", "2nsiifu", null_types },
    { "stream_region", "3niiuufu", null_types },
    { "destroy", "", null_types },
    { "stream_virtual_output_with_description", "4nssiifu", virt_desc_types },
};
static const struct wl_interface zkde_mgr_iface = {
    "zkde_screencast_unstable_v1", 4,
    6, zkde_mgr_reqs,
    0, NULL,
};

struct t5dp_kwin_session {
    struct wl_dyn wl;
    struct pw_dyn pw;
    struct wl_display *dpy;
    struct wl_proxy *reg;
    struct wl_proxy *mgr;
    struct wl_proxy *wl_stream;
    uint32_t mgr_ver;
    uint32_t pw_node;
    int got_node;
    int wl_failed;
    int pw_inited;
    char wl_err[128];

    uint32_t req_w;
    uint32_t req_h;
    double req_scale;

    t5dp_on_frame_fn on_frame;
    t5dp_on_cursor_fn on_cursor;
    void *userdata;

    struct pw_main_loop *loop;
    struct pw_stream *pw_stream;
    struct spa_video_info_raw fmt;
    int configured_buffers;
    int first_frame_delivered;
    atomic_int stop_flag;
    atomic_int stream_dead;
    pthread_t worker;
    int worker_started;
};

static int load_wl_dyn(struct wl_dyn *w, char *err, size_t cap) {
    w->handle = dlopen("libwayland-client.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!w->handle) {
        snprintf(err, cap, "dlopen libwayland-client.so.0 failed");
        return -1;
    }
    #define LOAD_WL(field, sym) do { \
        w->field = dlsym(w->handle, sym); \
        if (!w->field) { snprintf(err, cap, "missing symbol %s", sym); return -1; } \
    } while (0)
    LOAD_WL(display_connect, "wl_display_connect");
    LOAD_WL(display_disconnect, "wl_display_disconnect");
    LOAD_WL(display_roundtrip, "wl_display_roundtrip");
    LOAD_WL(display_dispatch, "wl_display_dispatch");
    LOAD_WL(proxy_marshal_flags, "wl_proxy_marshal_flags");
    LOAD_WL(proxy_add_listener, "wl_proxy_add_listener");
    LOAD_WL(proxy_get_version, "wl_proxy_get_version");
    LOAD_WL(registry_iface, "wl_registry_interface");
    #undef LOAD_WL
    return 0;
}

static int load_pw_dyn(struct pw_dyn *p, char *err, size_t cap) {
    p->handle = dlopen("libpipewire-0.3.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!p->handle) {
        snprintf(err, cap, "dlopen libpipewire-0.3.so.0 failed");
        return -1;
    }
    #define LOAD_PW(field, sym) do { \
        p->field = dlsym(p->handle, sym); \
        if (!p->field) { snprintf(err, cap, "missing symbol %s", sym); return -1; } \
    } while (0)
    LOAD_PW(init, "pw_init");
    LOAD_PW(main_loop_new, "pw_main_loop_new");
    LOAD_PW(main_loop_destroy, "pw_main_loop_destroy");
    LOAD_PW(main_loop_get_loop, "pw_main_loop_get_loop");
    LOAD_PW(main_loop_run, "pw_main_loop_run");
    LOAD_PW(main_loop_quit, "pw_main_loop_quit");
    LOAD_PW(properties_new, "pw_properties_new");
    LOAD_PW(stream_new_simple, "pw_stream_new_simple");
    LOAD_PW(stream_destroy, "pw_stream_destroy");
    LOAD_PW(stream_connect, "pw_stream_connect");
    LOAD_PW(stream_update_params, "pw_stream_update_params");
    LOAD_PW(stream_dequeue_buffer, "pw_stream_dequeue_buffer");
    LOAD_PW(stream_queue_buffer, "pw_stream_queue_buffer");
    LOAD_PW(deinit, "pw_deinit");
    #undef LOAD_PW
    return 0;
}

static void close_pw_dyn(struct t5dp_kwin_session *s) {
    if (s->pw_inited && s->pw.deinit) {
        s->pw.deinit();
        s->pw_inited = 0;
    }
    if (s->pw.handle) {
        dlclose(s->pw.handle);
        s->pw.handle = NULL;
    }
}

static void close_wl_dyn(struct t5dp_kwin_session *s) {
    if (s->wl.handle) {
        dlclose(s->wl.handle);
        s->wl.handle = NULL;
    }
}

static void on_wl_stream_closed(void *data, struct wl_proxy *p) {
    struct t5dp_kwin_session *s = data;
    s->wl_failed = 1;
    atomic_store(&s->stream_dead, 1);
}
static void on_wl_stream_created(void *data, struct wl_proxy *p, uint32_t node) {
    struct t5dp_kwin_session *s = data;
    s->pw_node = node;
    s->got_node = 1;
}
static void on_wl_stream_failed(void *data, struct wl_proxy *p, const char *msg) {
    struct t5dp_kwin_session *s = data;
    if (msg) snprintf(s->wl_err, sizeof(s->wl_err), "%s", msg);
    s->wl_failed = 1;
    atomic_store(&s->stream_dead, 1);
}
static void (*wl_stream_listener[])(void) = {
    (void (*)(void))on_wl_stream_closed,
    (void (*)(void))on_wl_stream_created,
    (void (*)(void))on_wl_stream_failed,
};

static void on_reg_global(void *data, struct wl_proxy *reg, uint32_t name, const char *iface, uint32_t ver) {
    struct t5dp_kwin_session *s = data;
    if (strcmp(iface, "zkde_screencast_unstable_v1") == 0 && !s->mgr) {
        uint32_t bv = ver < 4 ? ver : 4;
        s->mgr_ver = bv;
        /* wl_registry::bind is opcode 0 with signature "usun" */
        s->mgr = s->wl.proxy_marshal_flags(
            reg, 0, &zkde_mgr_iface, bv, 0,
            name, zkde_mgr_iface.name, bv, NULL);
    }
}
static void on_reg_remove(void *data, struct wl_proxy *reg, uint32_t name) {}
static void (*wl_reg_listener[])(void) = {
    (void (*)(void))on_reg_global,
    (void (*)(void))on_reg_remove,
};

static void on_pw_state_changed(void *data, enum pw_stream_state old, enum pw_stream_state state, const char *err) {
    struct t5dp_kwin_session *s = data;
    if (state == PW_STREAM_STATE_ERROR ||
        (old == PW_STREAM_STATE_STREAMING && state == PW_STREAM_STATE_UNCONNECTED)) {
        atomic_store(&s->stream_dead, 1);
        s->pw.main_loop_quit(s->loop);
    }
}

static void on_pw_param_changed(void *data, uint32_t id, const struct spa_pod *param) {
    struct t5dp_kwin_session *s = data;
    if (!s->pw_stream) return;
    if (!param || id != SPA_PARAM_Format) return;
    struct spa_video_info_raw nf;
    memset(&nf, 0, sizeof(nf));
    if (spa_format_video_raw_parse(param, &nf) < 0) return;
    if (s->configured_buffers &&
        nf.format == s->fmt.format &&
        nf.size.width == s->fmt.size.width &&
        nf.size.height == s->fmt.size.height) {
        s->fmt = nf;
        return;
    }
    s->fmt = nf;
    s->configured_buffers = 1;

    uint8_t bbuf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(bbuf, sizeof(bbuf));
    const struct spa_pod *params[3];
    params[0] = spa_pod_builder_add_object(&b,
        SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 6),
        SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(
            (1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr)));
    params[1] = spa_pod_builder_add_object(&b,
        SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_VideoDamage),
        SPA_PARAM_META_size, SPA_POD_CHOICE_RANGE_Int(
            sizeof(struct spa_meta_region) * 16,
            sizeof(struct spa_meta_region) * 1,
            sizeof(struct spa_meta_region) * 32));
    params[2] = spa_pod_builder_add_object(&b,
        SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Cursor),
        SPA_PARAM_META_size, SPA_POD_CHOICE_RANGE_Int(
            sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + 128 * 128 * 4,
            sizeof(struct spa_meta_cursor),
            sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + 384 * 384 * 4));
    s->pw.stream_update_params(s->pw_stream, params, 3);
}

static void on_pw_process(void *data) {
    struct t5dp_kwin_session *s = data;
    if (atomic_load_explicit(&s->stop_flag, memory_order_relaxed)) {
        s->pw.main_loop_quit(s->loop);
        return;
    }
    /* Drain queue to keep only the freshest buffer if multiple accumulated! */
    struct pw_buffer *latest = NULL;
    uint64_t latest_off = 0;
    uint64_t latest_chunk_sz = 0;
    struct t5dp_damage_rect accum_rects[64];
    uint32_t accum_count = 0;
    int accum_full = 0;

    while (1) {
        struct pw_buffer *b = s->pw.stream_dequeue_buffer(s->pw_stream);
        if (!b) break;
        struct spa_buffer *sb = b->buffer;
        /* validate buffer/data/chunk pointers before any dereference. */
        if (!sb || sb->n_datas == 0 || !sb->datas || !sb->datas[0].chunk ||
            (sb->n_metas > 0 && !sb->metas)) {
            s->pw.stream_queue_buffer(s->pw_stream, b);
            continue;
        }
        struct spa_data *d = &sb->datas[0];
        struct spa_chunk *ch = d->chunk;

        /* 1. Always process cursor metadata immediately (bounds-checked against meta->size) */
        struct spa_meta *cmeta = spa_buffer_find_meta(sb, SPA_META_Cursor);
        if (cmeta && cmeta->data && cmeta->size >= sizeof(struct spa_meta_cursor) && s->on_cursor) {
            struct spa_meta_cursor *cur = (struct spa_meta_cursor *)cmeta->data;
            if (spa_meta_cursor_is_valid(cur)) {
                int vis = 1;
                int has_bmp = 0;
                const uint8_t *bmp_ptr = NULL;
                uint32_t bw = 0, bh = 0, bstride = 0, bfmt = 0;
                uint32_t boff = cur->bitmap_offset;
                if (boff > 0) {
                    /* bitmap_offset must fit inside meta->size with room for the header. */
                    if (boff >= sizeof(struct spa_meta_cursor) &&
                        boff <= cmeta->size - sizeof(struct spa_meta_bitmap)) {
                        struct spa_meta_bitmap *bmp = SPA_PTROFF(cur, boff, struct spa_meta_bitmap);
                        if (spa_meta_bitmap_is_valid(bmp)) {
                            if (bmp->offset == 0) {
                                /* Valid bitmap header with offset 0 explicitly means invisible. */
                                vis = 0;
                            } else if (bmp->size.width > 0 && bmp->size.height > 0 &&
                                       bmp->size.width <= T5DP_MAX_CURSOR_DIM &&
                                       bmp->size.height <= T5DP_MAX_CURSOR_DIM &&
                                       bmp->stride > 0 &&
                                       (uint32_t)bmp->stride >= bmp->size.width * 4 &&
                                       bmp->offset >= sizeof(struct spa_meta_bitmap)) {
                                uint64_t avail = (uint64_t)cmeta->size - (uint64_t)boff;
                                if ((uint64_t)bmp->offset <= avail) {
                                    avail -= (uint64_t)bmp->offset;
                                    uint64_t need =
                                        (uint64_t)(bmp->size.height - 1) * (uint64_t)bmp->stride +
                                        (uint64_t)bmp->size.width * 4;
                                    if (need <= avail) {
                                        bmp_ptr = SPA_PTROFF(bmp, bmp->offset, const uint8_t);
                                        bw = bmp->size.width;
                                        bh = bmp->size.height;
                                        bstride = (uint32_t)bmp->stride;
                                        bfmt = bmp->format;
                                        has_bmp = 1;
                                    }
                                }
                            }
                        }
                    }
                }
                /* Pure position frames (bitmap_offset == 0) pass hotspot 0 and bmp_w=0; the Rust
                 * side keeps its cached hotspot and never overwrites it with zeros. */
                s->on_cursor(
                    s->userdata, vis,
                    cur->position.x, cur->position.y,
                    has_bmp ? cur->hotspot.x : 0,
                    has_bmp ? cur->hotspot.y : 0,
                    bmp_ptr, bw, bh, bstride, has_bmp ? bfmt : 0);
            } else {
                s->on_cursor(s->userdata, 0, 0, 0, 0, 0, NULL, 0, 0, 0, 0);
            }
        }

        if ((ch->flags & (SPA_CHUNK_FLAG_CORRUPTED | SPA_CHUNK_FLAG_EMPTY)) != 0 ||
            !d->data || d->maxsize == 0 || ch->offset > d->maxsize) {
            s->pw.stream_queue_buffer(s->pw_stream, b);
            continue;
        }
        uint64_t max_avail = (uint64_t)d->maxsize - (uint64_t)ch->offset;
        uint64_t chunk_sz = (uint64_t)ch->size <= max_avail ? (uint64_t)ch->size : max_avail;

        /* Collect damage from this buffer before superseding an older queued frame */
        struct spa_meta *dmg = spa_buffer_find_meta(sb, SPA_META_VideoDamage);
        if (dmg && dmg->data && dmg->size >= sizeof(struct spa_meta_region) && !accum_full) {
            struct spa_meta_region *r;
            int got_any = 0;
            spa_meta_for_each(r, dmg) {
                if (!spa_meta_region_is_valid(r)) break;
                if (r->region.size.width == 0 || r->region.size.height == 0) continue;
                got_any = 1;
                if (accum_count < 64) {
                    accum_rects[accum_count++] = (struct t5dp_damage_rect){
                        .x = r->region.position.x,
                        .y = r->region.position.y,
                        .w = r->region.size.width,
                        .h = r->region.size.height,
                    };
                } else {
                    accum_full = 1;
                }
            }
            if (!got_any && !s->first_frame_delivered) {
                accum_full = 1;
            }
        } else {
            accum_full = 1;
        }

        if (latest) {
            s->pw.stream_queue_buffer(s->pw_stream, latest);
        }
        latest = b;
        latest_off = (uint64_t)ch->offset;
        latest_chunk_sz = chunk_sz;
    }

    if (latest) {
        s->first_frame_delivered = 1;
        struct spa_buffer *sb = latest->buffer;
        struct spa_data *d = &sb->datas[0];
        struct spa_chunk *ch = d->chunk;
        uint32_t w = s->fmt.size.width ? s->fmt.size.width : s->req_w;
        uint32_t h = s->fmt.size.height ? s->fmt.size.height : s->req_h;
        int stride_ok = ch->stride >= 0 &&
                        (ch->stride == 0 || (uint64_t)(uint32_t)ch->stride >= (uint64_t)w * 4);
        uint64_t stride = ch->stride > 0 ? (uint64_t)ch->stride : (uint64_t)w * 4;
        int geom_ok = 0;
        if (w > 0 && h > 0 && stride_ok) {
            uint64_t need = (uint64_t)(h - 1) * stride + (uint64_t)w * 4;
            geom_ok = need <= latest_chunk_sz;
        }
        if (geom_ok) {
            uint32_t is_rgba = (s->fmt.format == SPA_VIDEO_FORMAT_RGBx ||
                                s->fmt.format == SPA_VIDEO_FORMAT_RGBA) ? 1u : 0u;
            const uint8_t *base = (const uint8_t *)d->data + latest_off;
            if (accum_full) {
                struct t5dp_damage_rect full = { 0, 0, w, h };
                s->on_frame(s->userdata, base, w, h, (uint32_t)stride, is_rgba, &full, 1);
            } else if (accum_count > 0) {
                s->on_frame(s->userdata, base, w, h, (uint32_t)stride, is_rgba, accum_rects, accum_count);
            }
        }
        s->pw.stream_queue_buffer(s->pw_stream, latest);
    }
}

static const struct pw_stream_events pw_stream_evts = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_pw_state_changed,
    .param_changed = on_pw_param_changed,
    .process = on_pw_process,
};

static void on_stop_check_timer(void *data, uint64_t expirations) {
    struct t5dp_kwin_session *s = data;
    if (atomic_load_explicit(&s->stop_flag, memory_order_relaxed)) {
        s->pw.main_loop_quit(s->loop);
    }
}

static void *pw_worker_entry(void *arg) {
    struct t5dp_kwin_session *s = arg;
    struct pw_loop *lp = s->pw.main_loop_get_loop(s->loop);
    if (!lp) {
        atomic_store(&s->stream_dead, 1);
        return NULL;
    }
    struct spa_source *tmr = pw_loop_add_timer(lp, on_stop_check_timer, s);
    if (!tmr) {
        atomic_store(&s->stream_dead, 1);
        return NULL;
    }
    struct timespec ts = { .tv_sec = 0, .tv_nsec = 40000000 }; /* 40ms poll */
    if (pw_loop_update_timer(lp, tmr, &ts, &ts, false) < 0) {
        pw_loop_destroy_source(lp, tmr);
        atomic_store(&s->stream_dead, 1);
        return NULL;
    }

    s->pw.main_loop_run(s->loop);
    pw_loop_destroy_source(lp, tmr);
    return NULL;
}

static void cleanup_session_common(struct t5dp_kwin_session *s) {
    if (s->pw_stream) {
        s->pw.stream_destroy(s->pw_stream);
        s->pw_stream = NULL;
    }
    if (s->loop) {
        s->pw.main_loop_destroy(s->loop);
        s->loop = NULL;
    }
    if (s->wl_stream && s->dpy) {
        /* Opcode 0 = close() */
        s->wl.proxy_marshal_flags(s->wl_stream, 0, NULL, 4, WL_MARSHAL_FLAG_DESTROY);
        s->wl_stream = NULL;
    }
    if (s->mgr && s->dpy) {
        /* Opcode 4 = destroy() */
        s->wl.proxy_marshal_flags(s->mgr, 4, NULL, 4, WL_MARSHAL_FLAG_DESTROY);
        s->mgr = NULL;
    }
    if (s->dpy) {
        s->wl.display_roundtrip(s->dpy);
        s->wl.display_disconnect(s->dpy);
        s->dpy = NULL;
    }
    /* call pw_deinit() while libpipewire is still loaded before dlclose. */
    close_pw_dyn(s);
    close_wl_dyn(s);
}

struct t5dp_kwin_session *t5dp_kwin_start(
    uint32_t width,
    uint32_t height,
    double scale,
    t5dp_on_frame_fn on_frame,
    t5dp_on_cursor_fn on_cursor,
    void *userdata,
    char *err_buf,
    size_t err_cap
) {
    struct t5dp_kwin_session *s = calloc(1, sizeof(*s));
    if (!s) return NULL;
    s->req_w = width;
    s->req_h = height;
    s->req_scale = scale;
    s->on_frame = on_frame;
    s->on_cursor = on_cursor;
    s->userdata = userdata;

    if (load_wl_dyn(&s->wl, err_buf, err_cap) < 0 ||
        load_pw_dyn(&s->pw, err_buf, err_cap) < 0) {
        close_pw_dyn(s);
        close_wl_dyn(s);
        free(s);
        return NULL;
    }

    s->dpy = s->wl.display_connect(NULL);
    if (!s->dpy) {
        snprintf(err_buf, err_cap, "wl_display_connect failed");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }

    /* wl_display::get_registry is opcode 1 */
    s->reg = s->wl.proxy_marshal_flags(
        (struct wl_proxy *)s->dpy, 1, s->wl.registry_iface,
        s->wl.proxy_get_version((struct wl_proxy *)s->dpy), 0, NULL);
    if (!s->reg) {
        snprintf(err_buf, err_cap, "wl_display_get_registry failed");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }
    if (s->wl.proxy_add_listener(s->reg, wl_reg_listener, s) < 0) {
        snprintf(err_buf, err_cap, "wl_proxy_add_listener(registry) failed");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }
    if (s->wl.display_roundtrip(s->dpy) < 0) {
        snprintf(err_buf, err_cap, "wl_display_roundtrip failed");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }

    if (!s->mgr) {
        snprintf(err_buf, err_cap, "zkde_screencast_unstable_v1 unavailable (requires KDE KWin Wayland)");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }
    /* opcode 5 (stream_virtual_output_with_description) only exists in v4. */
    if (s->mgr_ver < 4) {
        snprintf(err_buf, err_cap, "zkde_screencast_unstable_v1 v%d too old (requires v4)", s->mgr_ver);
        cleanup_session_common(s);
        free(s);
        return NULL;
    }

    /* Opcode 5: stream_virtual_output_with_description(new_id, name, desc, w, h, scale_fixed, pointer=4 METADATA) */
    int32_t scale_fixed = (int32_t)(scale * 256.0);
    s->wl_stream = s->wl.proxy_marshal_flags(
        s->mgr, 5, &zkde_stream_iface, 4, 0,
        NULL, "TB520FU", "Lenovo Yoga Pad Pro 12.7",
        (int32_t)width, (int32_t)height, scale_fixed, 4u);
    if (!s->wl_stream) {
        snprintf(err_buf, err_cap, "KWin stream_virtual_output marshal failed");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }
    if (s->wl.proxy_add_listener(s->wl_stream, wl_stream_listener, s) < 0) {
        snprintf(err_buf, err_cap, "wl_proxy_add_listener(stream) failed");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }

    for (int i = 0; i < 40 && !s->got_node && !s->wl_failed; i++) {
        if (s->wl.display_dispatch(s->dpy) < 0) break;
    }
    if (!s->got_node) {
        snprintf(err_buf, err_cap, "KWin virtual output creation failed: %s",
                 s->wl_err[0] ? s->wl_err : "timeout");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }

    s->pw.init(NULL, NULL);
    s->pw_inited = 1;
    s->loop = s->pw.main_loop_new(NULL);
    if (!s->loop) {
        snprintf(err_buf, err_cap, "pw_main_loop_new failed");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }
    struct pw_loop *pl = s->pw.main_loop_get_loop(s->loop);
    if (!pl) {
        snprintf(err_buf, err_cap, "pw_main_loop_get_loop failed");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }
    struct pw_properties *props = s->pw.properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        NULL);
    if (!props) {
        snprintf(err_buf, err_cap, "pw_properties_new failed");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }
    s->pw_stream = s->pw.stream_new_simple(
        pl,
        "tb520fu-ext-display",
        props,
        &pw_stream_evts,
        s);
    if (!s->pw_stream) {
        snprintf(err_buf, err_cap, "pw_stream_new_simple failed");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }

    uint8_t fbuf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(fbuf, sizeof(fbuf));
    const struct spa_pod *params[1];
    params[0] = spa_pod_builder_add_object(&b,
        SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(5,
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBx,
            SPA_VIDEO_FORMAT_RGBA),
        SPA_FORMAT_VIDEO_size, SPA_POD_CHOICE_RANGE_Rectangle(
            &SPA_RECTANGLE(width, height),
            &SPA_RECTANGLE(1, 1),
            &SPA_RECTANGLE(8192, 8192)),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_Fraction(&SPA_FRACTION(0, 1)),
        SPA_FORMAT_VIDEO_maxFramerate, SPA_POD_CHOICE_RANGE_Fraction(
            &SPA_FRACTION(120, 1),
            &SPA_FRACTION(1, 1),
            &SPA_FRACTION(240, 1)));

    if (s->pw.stream_connect(
            s->pw_stream,
            PW_DIRECTION_INPUT,
            s->pw_node,
            PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
            params, 1) < 0) {
        snprintf(err_buf, err_cap, "pw_stream_connect(node=%u) failed", s->pw_node);
        cleanup_session_common(s);
        free(s);
        return NULL;
    }

    if (pthread_create(&s->worker, NULL, pw_worker_entry, s) != 0) {
        snprintf(err_buf, err_cap, "pthread_create failed");
        cleanup_session_common(s);
        free(s);
        return NULL;
    }
    s->worker_started = 1;
    return s;
}

int t5dp_kwin_is_dead(struct t5dp_kwin_session *s) {
    if (!s) return 1;
    return atomic_load_explicit(&s->stream_dead, memory_order_relaxed);
}

void t5dp_kwin_stop(struct t5dp_kwin_session *s) {
    if (!s) return;
    atomic_store(&s->stop_flag, 1);
    if (s->worker_started) {
        pthread_join(s->worker, NULL);
        s->worker_started = 0;
    }
    cleanup_session_common(s);
    free(s);
}
