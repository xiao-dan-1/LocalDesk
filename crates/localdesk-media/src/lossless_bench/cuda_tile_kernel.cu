// Pure freestanding CUDA C kernel compiled with:
//   clang -x cuda --cuda-device-only --cuda-gpu-arch=sm_75 -O3 -Wall -Wextra -nocudalib -nocudainc -S cuda_tile_kernel.cu -o cuda_tile_kernel.ptx
// No CUDA Toolkit headers required.

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef int i32;
typedef unsigned long long u64;

#define TILE_DIM 32u
#define SLOT_STRIDE 4096u

#define FLAG_SKIP 0u
#define FLAG_SOLID 1u
#define FLAG_ROW_CODED 2u
#define FLAG_HYBRID_BC1 3u

#define __global__ __attribute__((global))
#define __shared__ __attribute__((shared))

static inline __attribute__((device)) u32 tid_x() {
    return (u32)__nvvm_read_ptx_sreg_tid_x();
}

static inline __attribute__((device)) u32 ctaid_x() {
    return (u32)__nvvm_read_ptx_sreg_ctaid_x();
}

static inline __attribute__((device)) void sync_threads() {
    asm volatile("bar.sync 0;" ::: "memory");
}

static inline __attribute__((device)) u16 rgb565_pack(u32 r, u32 g, u32 b) {
    u32 r5 = (r * 31u + 127u) / 255u;
    u32 g6 = (g * 63u + 127u) / 255u;
    u32 b5 = (b * 31u + 127u) / 255u;
    return (u16)((r5 << 11) | (g6 << 5) | b5);
}

static inline __attribute__((device)) void rgb565_unpack(u16 c, u32* r, u32* g, u32* b) {
    u32 r5 = ((u32)c >> 11) & 31u;
    u32 g6 = ((u32)c >> 5) & 63u;
    u32 b5 = (u32)c & 31u;
    *r = (r5 << 3) | (r5 >> 2);
    *g = (g6 << 2) | (g6 >> 4);
    *b = (b5 << 3) | (b5 >> 2);
}

static inline __attribute__((device)) u32 clamp_u8_i32(i32 v) {
    if (v < 0) return 0u;
    if (v > 255) return 255u;
    return (u32)v;
}

// Launched with `gridDimX = height`, `blockDimX = 32` (1 warp per row).
// Computes an FNV-1a RGB hash over the central horizontal strip `[w*3/8 .. w*5/8)`.
extern "C" __global__ void cuda_row_hash(
    const u32* __restrict__ curr,
    u32 width,
    u32 height,
    u64* __restrict__ row_hashes_out
) {
    u32 y = ctaid_x();
    if (y >= height) {
        return;
    }
    u32 tid = tid_x();
    u32 strip_x0 = (width * 3u) / 8u;
    u32 strip_x1 = (width * 5u) / 8u;
    if (strip_x1 < strip_x0 + 16u) {
        strip_x1 = strip_x0 + 16u;
    }
    if (strip_x1 > width) {
        strip_x1 = width;
    }

    u64 h = 0xcbf29ce484222325ULL;
    u32 row_base = y * width;
    for (u32 x = strip_x0 + tid; x < strip_x1; x += 32u) {
        u32 rgb = curr[row_base + x] & 0x00FFFFFFu;
        h ^= (u64)rgb;
        h *= 0x100000001b3ULL;
    }

    __shared__ u64 smem_h[32];
    smem_h[tid] = h;
    sync_threads();

    if (tid == 0u) {
        u64 final_h = 0xcbf29ce484222325ULL;
        for (u32 i = 0u; i < 32u; ++i) {
            final_h ^= smem_h[i];
            final_h *= 0x100000001b3ULL;
        }
        row_hashes_out[y] = final_h;
    }
}

// Launched with `gridDimX = 1`, `blockDimX = 128`.
// `scroll_meta_out` = [has_scroll, x, y, w, h, (u32)dy].
extern "C" __global__ void cuda_detect_scroll(
    const u32* __restrict__ curr,
    const u32* __restrict__ prev,
    const u64* __restrict__ curr_hashes,
    const u64* __restrict__ prev_hashes,
    u32 width,
    u32 height,
    u32 is_keyframe,
    u32* __restrict__ scroll_meta_out
) {
    u32 tid = tid_x();
    if (is_keyframe != 0u || width < 128u || height < 128u) {
        if (tid == 0u) {
            scroll_meta_out[0] = 0u;
            scroll_meta_out[1] = 0u;
            scroll_meta_out[2] = 0u;
            scroll_meta_out[3] = 0u;
            scroll_meta_out[4] = 0u;
            scroll_meta_out[5] = 0u;
        }
        return;
    }

    u32 y_probe_start = height / 8u;
    u32 y_probe_end = (height * 7u) / 8u;
    i32 cand_dy = (i32)tid - 64;

    u32 matches = 0u;
    for (u32 y = y_probe_start; y < y_probe_end; y += 2u) {
        i32 py = (i32)y - cand_dy;
        if (py >= 0 && (u32)py < height) {
            if (curr_hashes[y] == prev_hashes[(u32)py]) {
                matches += 1u;
            }
        }
    }

    __shared__ u32 smem_matches[128];
    smem_matches[tid] = matches;
    sync_threads();

    if (tid != 0u) {
        return;
    }

    u32 static_rows = smem_matches[64];
    u32 probe_total = (y_probe_end - y_probe_start + 1u) / 2u;

    if (static_rows * 100u >= probe_total * 80u) {
        scroll_meta_out[0] = 0u;
        return;
    }

    i32 best_dy = 0;
    u32 best_matches = 0u;
    for (u32 t = 0u; t < 128u; ++t) {
        if (t == 64u) {
            continue;
        }
        u32 m = smem_matches[t];
        if (m > best_matches) {
            best_matches = m;
            best_dy = (i32)t - 64;
        }
    }

    if (best_dy == 0 || best_matches * 4u < probe_total || best_matches <= static_rows / 4u) {
        scroll_meta_out[0] = 0u;
        return;
    }

    // Refine longest contiguous matching vertical run across all rows (gap tolerance <= 16).
    u32 run_start = 0u;
    u32 run_len = 0u;
    u32 best_y0 = 0u;
    u32 best_y_len = 0u;
    u32 gap = 0u;

    for (u32 y = 0u; y < height; ++y) {
        i32 py = (i32)y - best_dy;
        u32 matched = 0u;
        if (py >= 0 && (u32)py < height && curr_hashes[y] == prev_hashes[(u32)py]) {
            matched = 1u;
        }
        if (matched != 0u) {
            if (run_len == 0u) {
                run_start = y;
            }
            run_len = y - run_start + 1u;
            gap = 0u;
            if (run_len > best_y_len) {
                best_y0 = run_start;
                best_y_len = run_len;
            }
        } else if (run_len > 0u) {
            gap += 1u;
            if (gap > 16u) {
                run_len = 0u;
            }
        }
    }

    if (best_y_len < 64u) {
        scroll_meta_out[0] = 0u;
        return;
    }

    u32 y0 = best_y0;
    u32 y1 = best_y0 + best_y_len;
    if (best_dy > 0) {
        if (y0 < (u32)best_dy) {
            y0 = (u32)best_dy;
        }
    } else {
        u32 max_y1 = height - (u32)(-best_dy);
        if (y1 > max_y1) {
            y1 = max_y1;
        }
    }
    if (y1 <= y0 + 32u) {
        scroll_meta_out[0] = 0u;
        return;
    }

    u32 span_y = y1 - y0;
    u32 sample_y[5] = {
        y0 + span_y / 6u,
        y0 + span_y / 3u,
        y0 + span_y / 2u,
        y0 + (span_y * 2u) / 3u,
        y0 + (span_y * 5u) / 6u,
    };

    u32 strip_x0 = (width * 3u) / 8u;
    u32 strip_x1 = (width * 5u) / 8u;
    if (strip_x1 < strip_x0 + 16u) {
        strip_x1 = strip_x0 + 16u;
    }
    if (strip_x1 > width) {
        strip_x1 = width;
    }

    u32 x0 = strip_x0;
    u32 x1 = strip_x1;
    while (x0 > 0u) {
        u32 nx = x0 - 1u;
        u32 eq = 0u;
        for (u32 i = 0u; i < 5u; ++i) {
            u32 sy = sample_y[i];
            u32 py = (u32)((i32)sy - best_dy);
            if ((curr[sy * width + nx] & 0x00FFFFFFu) == (prev[py * width + nx] & 0x00FFFFFFu)) {
                eq += 1u;
            }
        }
        if (eq >= 3u) {
            x0 = nx;
        } else {
            break;
        }
    }
    while (x1 < width) {
        u32 eq = 0u;
        for (u32 i = 0u; i < 5u; ++i) {
            u32 sy = sample_y[i];
            u32 py = (u32)((i32)sy - best_dy);
            if ((curr[sy * width + x1] & 0x00FFFFFFu) == (prev[py * width + x1] & 0x00FFFFFFu)) {
                eq += 1u;
            }
        }
        if (eq >= 3u) {
            x1 += 1u;
        } else {
            break;
        }
    }

    if (x1 <= x0 + 32u) {
        scroll_meta_out[0] = 0u;
        return;
    }

    scroll_meta_out[0] = 1u;
    scroll_meta_out[1] = x0;
    scroll_meta_out[2] = y0;
    scroll_meta_out[3] = x1 - x0;
    scroll_meta_out[4] = y1 - y0;
    scroll_meta_out[5] = (u32)best_dy;
}

// Each block = 32 threads (1 warp) owning one 32x32 tile.
// Thread `r` (`0..31`) owns row `r` of the tile.
extern "C" __global__ void cuda_encode_tiles(
    const u32* __restrict__ curr,
    const u32* __restrict__ prev,
    const u32* __restrict__ scroll_meta,
    u32 width,
    u32 height,
    u32 tiles_x,
    u32 is_keyframe,
    u32 hybrid_mode,
    u32* __restrict__ tile_flags,
    u32* __restrict__ tile_sizes,
    u8* __restrict__ tile_slots
) {
    u32 tile_id = ctaid_x();
    u32 row = tid_x();
    u32 tx = tile_id % tiles_x;
    u32 ty = tile_id / tiles_x;
    u32 x0 = tx * TILE_DIM;
    u32 y0 = ty * TILE_DIM;
    u32 tw = (width - x0) < TILE_DIM ? (width - x0) : TILE_DIM;
    u32 th = (height - y0) < TILE_DIM ? (height - y0) : TILE_DIM;

    __shared__ u32 smem_dirty[32];
    __shared__ u32 smem_solid[32];
    __shared__ u32 smem_exact_runs[32];
    __shared__ u32 smem_flat_edges[32];
    __shared__ u32 smem_first_px;
    __shared__ u32 smem_row_len[32];
    __shared__ u32 smem_row_off[32];
    __shared__ u32 smem_tile_mode;
    __shared__ u32 smem_scroll[6];
    __shared__ u8 smem_rows[32][98];

    if (row == 0u) {
        smem_first_px = curr[y0 * width + x0] & 0x00FFFFFFu;
    }
    if (row < 6u) {
        smem_scroll[row] = scroll_meta[row];
    }
    sync_threads();

    u32 first_px = smem_first_px;
    u32 has_scroll = smem_scroll[0];
    u32 sx0 = smem_scroll[1];
    u32 sy0 = smem_scroll[2];
    u32 sx1 = sx0 + smem_scroll[3];
    u32 sy1 = sy0 + smem_scroll[4];
    i32 sdy = (i32)smem_scroll[5];

    u32 row_dirty = 0u;
    u32 row_solid = 1u;
    u32 row_exact_runs = 0u;
    u32 row_flat_edges = 0u;

    if (row < th) {
        u32 y = y0 + row;
        u32 base = y * width + x0;
        u32 row_in_scroll_y = (has_scroll != 0u && y >= sy0 && y < sy1) ? 1u : 0u;
        u32 prev_y = (row_in_scroll_y != 0u) ? (u32)((i32)y - sdy) : y;
        u32 prev_scroll_base = prev_y * width + x0;

        u32 prev_c = 0u;
        u32 flat_len = 0u;
        u32 pending_sharp = 0u;

        for (u32 x = 0u; x < tw; ++x) {
            u32 c = curr[base + x] & 0x00FFFFFFu;
            if (c != first_px) {
                row_solid = 0u;
            }
            if (is_keyframe != 0u) {
                row_dirty = 1u;
            } else {
                u32 x_abs = x0 + x;
                u32 p;
                if (row_in_scroll_y != 0u && x_abs >= sx0 && x_abs < sx1) {
                    p = prev[prev_scroll_base + x] & 0x00FFFFFFu;
                } else {
                    p = prev[base + x] & 0x00FFFFFFu;
                }
                if (c != p) {
                    row_dirty = 1u;
                }
            }

            if (hybrid_mode != 0u) {
                if (x == 0u) {
                    prev_c = c;
                    flat_len = 1u;
                } else if (c == prev_c) {
                    row_exact_runs += 1u;
                    flat_len += 1u;
                    if (pending_sharp != 0u && flat_len == 2u) {
                        row_flat_edges += 1u;
                        pending_sharp = 0u;
                    }
                } else {
                    i32 db = (i32)(c & 0xFFu) - (i32)(prev_c & 0xFFu);
                    i32 dg = (i32)((c >> 8) & 0xFFu) - (i32)((prev_c >> 8) & 0xFFu);
                    i32 dr = (i32)((c >> 16) & 0xFFu) - (i32)((prev_c >> 16) & 0xFFu);
                    if (db < 0) db = -db;
                    if (dg < 0) dg = -dg;
                    if (dr < 0) dr = -dr;
                    u32 max_d = (u32)db;
                    if ((u32)dg > max_d) max_d = (u32)dg;
                    if ((u32)dr > max_d) max_d = (u32)dr;
                    if (max_d >= 48u) {
                        if (flat_len >= 2u) {
                            row_flat_edges += 1u;
                        }
                        pending_sharp = 1u;
                    } else {
                        pending_sharp = 0u;
                    }
                    flat_len = 1u;
                    prev_c = c;
                }
            }
        }
    }

    smem_dirty[row] = row_dirty;
    smem_solid[row] = row_solid;
    smem_exact_runs[row] = row_exact_runs;
    smem_flat_edges[row] = row_flat_edges;
    sync_threads();

    if (row == 0u) {
        u32 any_dirty = 0u;
        u32 all_solid = 1u;
        u32 total_exact_runs = 0u;
        u32 total_flat_edges = 0u;
        for (u32 i = 0u; i < th; ++i) {
            any_dirty |= smem_dirty[i];
            all_solid &= smem_solid[i];
            total_exact_runs += smem_exact_runs[i];
            total_flat_edges += smem_flat_edges[i];
        }
        if (is_keyframe == 0u && any_dirty == 0u) {
            tile_flags[tile_id] = FLAG_SKIP;
            tile_sizes[tile_id] = 0u;
            smem_tile_mode = 0u;
        } else if (all_solid != 0u) {
            tile_flags[tile_id] = FLAG_SOLID;
            tile_sizes[tile_id] = 4u;
            u8* slot = tile_slots + tile_id * SLOT_STRIDE;
            slot[0] = (u8)(first_px & 0xFFu);
            slot[1] = (u8)((first_px >> 8) & 0xFFu);
            slot[2] = (u8)((first_px >> 16) & 0xFFu);
            slot[3] = 255u;
            smem_tile_mode = 0u;
        } else if (hybrid_mode != 0u) {
            u32 is_text_or_ui =
                (tw < 4u || th < 4u || total_exact_runs * 16u >= tw * th || total_flat_edges >= 4u)
                    ? 1u
                    : 0u;
            if (is_text_or_ui != 0u) {
                tile_flags[tile_id] = FLAG_ROW_CODED;
                smem_tile_mode = 1u;
            } else {
                tile_flags[tile_id] = FLAG_HYBRID_BC1;
                smem_tile_mode = 2u;
            }
        } else {
            tile_flags[tile_id] = FLAG_ROW_CODED;
            smem_tile_mode = 1u;
        }
    }
    sync_threads();

    if (smem_tile_mode == 0u) {
        return;
    }

    if (smem_tile_mode == 2u) {
        u32 bx_count = (tw + 3u) >> 2;
        u32 by_count = (th + 3u) >> 2;
        u32 num_blocks = bx_count * by_count;
        u8* slot = tile_slots + tile_id * SLOT_STRIDE;
        if (row == 0u) {
            tile_sizes[tile_id] = num_blocks * 8u;
        }

        for (u32 blk = row; blk < num_blocks; blk += 32u) {
            u32 bx = blk % bx_count;
            u32 by = blk / bx_count;
            u32 pr[16];
            u32 pg[16];
            u32 pb[16];

            u32 min_r = 255u, min_g = 255u, min_b = 255u;
            u32 max_r = 0u, max_g = 0u, max_b = 0u;
            u32 sum_r = 0u, sum_g = 0u, sum_b = 0u;

            for (u32 ly = 0u; ly < 4u; ++ly) {
                u32 py = by * 4u + ly;
                if (py >= th) py = th - 1u;
                u32 row_off = (y0 + py) * width + x0;
                for (u32 lx = 0u; lx < 4u; ++lx) {
                    u32 px_x = bx * 4u + lx;
                    if (px_x >= tw) px_x = tw - 1u;
                    u32 c = curr[row_off + px_x];
                    u32 b = c & 0xFFu;
                    u32 g = (c >> 8) & 0xFFu;
                    u32 r = (c >> 16) & 0xFFu;
                    u32 idx = ly * 4u + lx;
                    pr[idx] = r;
                    pg[idx] = g;
                    pb[idx] = b;
                    if (r < min_r) min_r = r;
                    if (g < min_g) min_g = g;
                    if (b < min_b) min_b = b;
                    if (r > max_r) max_r = r;
                    if (g > max_g) max_g = g;
                    if (b > max_b) max_b = b;
                    sum_r += r;
                    sum_g += g;
                    sum_b += b;
                }
            }

            i32 mean_r = (i32)((sum_r + 8u) >> 4);
            i32 mean_g = (i32)((sum_g + 8u) >> 4);
            i32 mean_b = (i32)((sum_b + 8u) >> 4);

            u32 range_r = max_r - min_r;
            u32 range_g = max_g - min_g;
            u32 range_b = max_b - min_b;
            u32 dom = 0u;
            if (range_g >= range_r && range_g >= range_b) {
                dom = 1u;
            } else if (range_b >= range_r && range_b >= range_g) {
                dom = 2u;
            }

            i32 cov_r = 0;
            i32 cov_g = 0;
            i32 cov_b = 0;
            for (u32 k = 0u; k < 16u; ++k) {
                i32 dr = (i32)pr[k] - mean_r;
                i32 dg = (i32)pg[k] - mean_g;
                i32 db = (i32)pb[k] - mean_b;
                i32 d_dom = (dom == 0u) ? dr : ((dom == 1u) ? dg : db);
                cov_r += dr * d_dom;
                cov_g += dg * d_dom;
                cov_b += db * d_dom;
            }

            u32 e0_r = (dom == 0u || cov_r >= 0) ? min_r : max_r;
            u32 e1_r = (dom == 0u || cov_r >= 0) ? max_r : min_r;
            u32 e0_g = (dom == 1u || cov_g >= 0) ? min_g : max_g;
            u32 e1_g = (dom == 1u || cov_g >= 0) ? max_g : min_g;
            u32 e0_b = (dom == 2u || cov_b >= 0) ? min_b : max_b;
            u32 e1_b = (dom == 2u || cov_b >= 0) ? max_b : min_b;

            u32 max_range = range_r;
            if (range_g > max_range) max_range = range_g;
            if (range_b > max_range) max_range = range_b;
            if (max_range < 96u) {
                i32 inset_r = ((i32)e1_r - (i32)e0_r) / 16;
                i32 inset_g = ((i32)e1_g - (i32)e0_g) / 16;
                i32 inset_b = ((i32)e1_b - (i32)e0_b) / 16;
                e0_r = clamp_u8_i32((i32)e0_r + inset_r);
                e1_r = clamp_u8_i32((i32)e1_r - inset_r);
                e0_g = clamp_u8_i32((i32)e0_g + inset_g);
                e1_g = clamp_u8_i32((i32)e1_g - inset_g);
                e0_b = clamp_u8_i32((i32)e0_b + inset_b);
                e1_b = clamp_u8_i32((i32)e1_b - inset_b);
            }

            u16 c0_565 = rgb565_pack(e0_r, e0_g, e0_b);
            u16 c1_565 = rgb565_pack(e1_r, e1_g, e1_b);

            u32 pal_r[4];
            u32 pal_g[4];
            u32 pal_b[4];
            rgb565_unpack(c0_565, &pal_r[0], &pal_g[0], &pal_b[0]);
            rgb565_unpack(c1_565, &pal_r[3], &pal_g[3], &pal_b[3]);
            pal_r[1] = (2u * pal_r[0] + pal_r[3] + 1u) / 3u;
            pal_g[1] = (2u * pal_g[0] + pal_g[3] + 1u) / 3u;
            pal_b[1] = (2u * pal_b[0] + pal_b[3] + 1u) / 3u;
            pal_r[2] = (pal_r[0] + 2u * pal_r[3] + 1u) / 3u;
            pal_g[2] = (pal_g[0] + 2u * pal_g[3] + 1u) / 3u;
            pal_b[2] = (pal_b[0] + 2u * pal_b[3] + 1u) / 3u;

            u32 indices = 0u;
            for (u32 k = 0u; k < 16u; ++k) {
                u32 best_idx = 0u;
                u32 best_err = 0xFFFFFFFFu;
                for (u32 p_i = 0u; p_i < 4u; ++p_i) {
                    i32 dr = (i32)pr[k] - (i32)pal_r[p_i];
                    i32 dg = (i32)pg[k] - (i32)pal_g[p_i];
                    i32 db = (i32)pb[k] - (i32)pal_b[p_i];
                    u32 err = (u32)(dr * dr + dg * dg + db * db);
                    if (err < best_err) {
                        best_err = err;
                        best_idx = p_i;
                    }
                }
                indices |= (best_idx << (k * 2u));
            }

            u8* dst = slot + blk * 8u;
            dst[0] = (u8)(c0_565 & 0xFFu);
            dst[1] = (u8)((c0_565 >> 8) & 0xFFu);
            dst[2] = (u8)(c1_565 & 0xFFu);
            dst[3] = (u8)((c1_565 >> 8) & 0xFFu);
            dst[4] = (u8)(indices & 0xFFu);
            dst[5] = (u8)((indices >> 8) & 0xFFu);
            dst[6] = (u8)((indices >> 16) & 0xFFu);
            dst[7] = (u8)((indices >> 24) & 0xFFu);
        }
        return;
    }

    u32 out_len = 0u;
    u32 is_raw = 0u;
    if (row < th) {
        u32 y = y0 + row;
        u32 base = y * width + x0;
        u32 raw_limit = tw * 3u;

        u32 prev_b = 0u;
        u32 prev_g = 0u;
        u32 prev_r = 0u;
        u32 run = 0u;
        u32 pos = 0u;
        u32 overflow = 0u;

        for (u32 x = 0u; x < tw; ++x) {
            u32 px = curr[base + x];
            u32 b = px & 0xFFu;
            u32 g = (px >> 8) & 0xFFu;
            u32 r = (px >> 16) & 0xFFu;

            if (x > 0u && b == prev_b && g == prev_g && r == prev_r) {
                run += 1u;
            } else {
                if (run > 0u) {
                    if (pos + 1u >= raw_limit) {
                        overflow = 1u;
                        break;
                    }
                    smem_rows[row][pos++] = (u8)(0x00u | (run - 1u));
                    run = 0u;
                }
                i32 db = (i32)b - (i32)prev_b;
                i32 dg = (i32)g - (i32)prev_g;
                i32 dr = (i32)r - (i32)prev_r;

                if (x > 0u && dr >= -2 && dr <= 1 && dg >= -2 && dg <= 1 && db >= -2 && db <= 1) {
                    if (pos + 1u >= raw_limit) {
                        overflow = 1u;
                        break;
                    }
                    smem_rows[row][pos++] = (u8)(0x40u | (((u32)(dr + 2)) << 4) | (((u32)(dg + 2)) << 2) | ((u32)(db + 2)));
                } else {
                    i32 dr_dg = dr - dg;
                    i32 db_dg = db - dg;
                    if (x > 0u && dg >= -32 && dg <= 31 && dr_dg >= -8 && dr_dg <= 7 && db_dg >= -8 && db_dg <= 7) {
                        if (pos + 2u >= raw_limit) {
                            overflow = 1u;
                            break;
                        }
                        smem_rows[row][pos++] = (u8)(0x80u | ((u32)(dg + 32)));
                        smem_rows[row][pos++] = (u8)((((u32)(dr_dg + 8)) << 4) | ((u32)(db_dg + 8)));
                    } else {
                        if (pos + 4u >= raw_limit) {
                            overflow = 1u;
                            break;
                        }
                        smem_rows[row][pos++] = 0xFFu;
                        smem_rows[row][pos++] = (u8)b;
                        smem_rows[row][pos++] = (u8)g;
                        smem_rows[row][pos++] = (u8)r;
                    }
                }
                prev_b = b;
                prev_g = g;
                prev_r = r;
            }
        }
        if (overflow == 0u && run > 0u) {
            if (pos + 1u >= raw_limit) {
                overflow = 1u;
            } else {
                smem_rows[row][pos++] = (u8)(0x00u | (run - 1u));
            }
        }

        if (overflow != 0u || pos >= raw_limit) {
            is_raw = 1u;
            out_len = raw_limit;
            for (u32 x = 0u; x < tw; ++x) {
                u32 px = curr[base + x];
                smem_rows[row][x * 3u + 0u] = (u8)(px & 0xFFu);
                smem_rows[row][x * 3u + 1u] = (u8)((px >> 8) & 0xFFu);
                smem_rows[row][x * 3u + 2u] = (u8)((px >> 16) & 0xFFu);
            }
        } else {
            out_len = pos;
        }
    }

    smem_row_len[row] = out_len;
    smem_dirty[row] = (is_raw != 0u) ? 1u : 0u;
    sync_threads();

    u8* slot = tile_slots + tile_id * SLOT_STRIDE;
    if (row == 0u) {
        u32 mask = 0u;
        u32 off = 4u + th;
        for (u32 i = 0u; i < th; ++i) {
            if (smem_dirty[i] != 0u) {
                mask |= (1u << i);
            }
            smem_row_off[i] = off;
            slot[4u + i] = (u8)smem_row_len[i];
            off += smem_row_len[i];
        }
        slot[0] = (u8)(mask & 0xFFu);
        slot[1] = (u8)((mask >> 8) & 0xFFu);
        slot[2] = (u8)((mask >> 16) & 0xFFu);
        slot[3] = (u8)((mask >> 24) & 0xFFu);
        tile_sizes[tile_id] = off;
    }
    sync_threads();

    if (row < th) {
        u32 dst_off = smem_row_off[row];
        u32 len = smem_row_len[row];
        for (u32 i = 0u; i < len; ++i) {
            slot[dst_off + i] = smem_rows[row][i];
        }
    }
}

// Single-block compaction planner: writes 8-u32 (32-byte) self-contained header at `bitstream[0..]`
// followed by `{tile_id, flag, payload_offset}` descriptors starting at `bitstream_u32[8..]`.
extern "C" __global__ void cuda_compact_plan(
    const u32* __restrict__ tile_flags,
    const u32* __restrict__ tile_sizes,
    const u32* __restrict__ scroll_meta,
    u32 num_tiles,
    u32* __restrict__ dirty_tile_ids,
    u32* __restrict__ dirty_tile_offsets,
    u32* __restrict__ meta_out,
    u32* __restrict__ bitstream_u32
) {
    if (ctaid_x() != 0u || tid_x() != 0u) {
        return;
    }
    u32 dirty_count = 0u;
    for (u32 i = 0u; i < num_tiles; ++i) {
        if (tile_flags[i] != FLAG_SKIP) {
            dirty_count += 1u;
        }
    }
    u32 header_u32s = 8u + dirty_count * 3u;
    u32 byte_cursor = header_u32s * 4u;
    u32 k = 0u;
    for (u32 i = 0u; i < num_tiles; ++i) {
        u32 flag = tile_flags[i];
        if (flag != FLAG_SKIP) {
            u32 sz = tile_sizes[i];
            dirty_tile_ids[k] = i;
            dirty_tile_offsets[k] = byte_cursor;
            bitstream_u32[8u + k * 3u + 0u] = i;
            bitstream_u32[8u + k * 3u + 1u] = flag;
            bitstream_u32[8u + k * 3u + 2u] = byte_cursor;
            byte_cursor += (sz + 3u) & ~3u;
            k += 1u;
        }
    }
    bitstream_u32[0] = byte_cursor;
    bitstream_u32[1] = dirty_count;
    u32 has_scroll = scroll_meta[0];
    bitstream_u32[2] = has_scroll;
    if (has_scroll != 0u) {
        bitstream_u32[3] = scroll_meta[1];
        bitstream_u32[4] = scroll_meta[2];
        bitstream_u32[5] = scroll_meta[3];
        bitstream_u32[6] = scroll_meta[4];
        bitstream_u32[7] = scroll_meta[5];
    } else {
        bitstream_u32[3] = 0u;
        bitstream_u32[4] = 0u;
        bitstream_u32[5] = 0u;
        bitstream_u32[6] = 0u;
        bitstream_u32[7] = 0u;
    }
    meta_out[0] = dirty_count;
    meta_out[1] = byte_cursor;
}

extern "C" __global__ void cuda_pack_bitstream(
    const u32* __restrict__ dirty_tile_ids,
    const u32* __restrict__ dirty_tile_offsets,
    const u32* __restrict__ meta_in,
    const u32* __restrict__ tile_sizes,
    const u8* __restrict__ tile_slots,
    u8* __restrict__ bitstream
) {
    u32 k = ctaid_x();
    u32 dirty_count = meta_in[0];
    if (k >= dirty_count) {
        return;
    }
    u32 tile_id = dirty_tile_ids[k];
    u32 dst_base = dirty_tile_offsets[k];
    u32 sz = tile_sizes[tile_id];
    const u8* src = tile_slots + tile_id * SLOT_STRIDE;
    u8* dst = bitstream + dst_base;
    for (u32 i = tid_x(); i < sz; i += 32u) {
        dst[i] = src[i];
    }
}

// Launched with `gridDimX = height`, `blockDimX = 128`.
// Reads scroll parameters directly from `bitstream_u32[2..8]` and copies shifted rows into `recon_tmp`.
extern "C" __global__ void cuda_apply_scroll_copy(
    const u32* __restrict__ bitstream_u32,
    const u32* __restrict__ recon,
    u32* __restrict__ recon_tmp,
    u32 width,
    u32 height
) {
    u32 has_scroll = bitstream_u32[2];
    if (has_scroll == 0u) {
        return;
    }
    u32 y = ctaid_x();
    u32 sy0 = bitstream_u32[4];
    u32 sh = bitstream_u32[6];
    if (y < sy0 || y >= sy0 + sh || y >= height) {
        return;
    }
    u32 sx0 = bitstream_u32[3];
    u32 sw = bitstream_u32[5];
    i32 sdy = (i32)bitstream_u32[7];
    i32 src_y_i = (i32)y - sdy;
    if (src_y_i < 0 || (u32)src_y_i >= height) {
        return;
    }
    u32 src_row = (u32)src_y_i * width + sx0;
    u32 dst_row = y * width + sx0;
    for (u32 dx = tid_x(); dx < sw && (sx0 + dx) < width; dx += 128u) {
        recon_tmp[dst_row + dx] = recon[src_row + dx];
    }
}

// Launched with `gridDimX = height`, `blockDimX = 128`.
// Commits shifted pixels from `recon_tmp` back into `recon`.
extern "C" __global__ void cuda_apply_scroll_commit(
    const u32* __restrict__ bitstream_u32,
    const u32* __restrict__ recon_tmp,
    u32* __restrict__ recon,
    u32 width,
    u32 height
) {
    u32 has_scroll = bitstream_u32[2];
    if (has_scroll == 0u) {
        return;
    }
    u32 y = ctaid_x();
    u32 sy0 = bitstream_u32[4];
    u32 sh = bitstream_u32[6];
    if (y < sy0 || y >= sy0 + sh || y >= height) {
        return;
    }
    u32 sx0 = bitstream_u32[3];
    u32 sw = bitstream_u32[5];
    u32 row_base = y * width + sx0;
    for (u32 dx = tid_x(); dx < sw && (sx0 + dx) < width; dx += 128u) {
        recon[row_base + dx] = recon_tmp[row_base + dx];
    }
}

extern "C" __global__ void cuda_decode_bitstream(
    const u8* __restrict__ bitstream,
    u32 width,
    u32 height,
    u32 tiles_x,
    u32* __restrict__ recon
) {
    const u32* hdr = (const u32*)bitstream;
    u32 dirty_count = hdr[1];
    u32 k = ctaid_x();
    if (k >= dirty_count) {
        return;
    }

    u32 tile_id = hdr[8u + k * 3u + 0u];
    u32 flag = hdr[8u + k * 3u + 1u];
    u32 payload_off = hdr[8u + k * 3u + 2u];

    u32 tx = tile_id % tiles_x;
    u32 ty = tile_id / tiles_x;
    u32 x0 = tx * TILE_DIM;
    u32 y0 = ty * TILE_DIM;
    u32 tw = (width - x0) < TILE_DIM ? (width - x0) : TILE_DIM;
    u32 th = (height - y0) < TILE_DIM ? (height - y0) : TILE_DIM;

    u32 row = tid_x();
    const u8* slot = bitstream + payload_off;

    if (flag == FLAG_HYBRID_BC1) {
        u32 bx_count = (tw + 3u) >> 2;
        u32 by_count = (th + 3u) >> 2;
        u32 num_blocks = bx_count * by_count;
        for (u32 blk = row; blk < num_blocks; blk += 32u) {
            u32 bx = blk % bx_count;
            u32 by = blk / bx_count;
            const u8* src = slot + blk * 8u;
            u16 c0_565 = (u16)((u32)src[0] | (((u32)src[1]) << 8));
            u16 c1_565 = (u16)((u32)src[2] | (((u32)src[3]) << 8));
            u32 indices = (u32)src[4]
                | (((u32)src[5]) << 8)
                | (((u32)src[6]) << 16)
                | (((u32)src[7]) << 24);

            u32 pal_r[4];
            u32 pal_g[4];
            u32 pal_b[4];
            rgb565_unpack(c0_565, &pal_r[0], &pal_g[0], &pal_b[0]);
            rgb565_unpack(c1_565, &pal_r[3], &pal_g[3], &pal_b[3]);
            pal_r[1] = (2u * pal_r[0] + pal_r[3] + 1u) / 3u;
            pal_g[1] = (2u * pal_g[0] + pal_g[3] + 1u) / 3u;
            pal_b[1] = (2u * pal_b[0] + pal_b[3] + 1u) / 3u;
            pal_r[2] = (pal_r[0] + 2u * pal_r[3] + 1u) / 3u;
            pal_g[2] = (pal_g[0] + 2u * pal_g[3] + 1u) / 3u;
            pal_b[2] = (pal_b[0] + 2u * pal_b[3] + 1u) / 3u;

            for (u32 ly = 0u; ly < 4u; ++ly) {
                u32 py = by * 4u + ly;
                if (py >= th) {
                    continue;
                }
                u32 dst_row = (y0 + py) * width + x0;
                for (u32 lx = 0u; lx < 4u; ++lx) {
                    u32 px_x = bx * 4u + lx;
                    if (px_x >= tw) {
                        continue;
                    }
                    u32 k = ly * 4u + lx;
                    u32 idx = (indices >> (k * 2u)) & 3u;
                    recon[dst_row + px_x] =
                        pal_b[idx] | (pal_g[idx] << 8) | (pal_r[idx] << 16) | 0xFF000000u;
                }
            }
        }
        return;
    }

    if (row >= th) {
        return;
    }
    u32 y = y0 + row;
    u32 dst_base = y * width + x0;

    if (flag == FLAG_SOLID) {
        u32 px = ((u32)slot[0]) | (((u32)slot[1]) << 8) | (((u32)slot[2]) << 16) | 0xFF000000u;
        for (u32 x = 0u; x < tw; ++x) {
            recon[dst_base + x] = px;
        }
        return;
    }

    u32 raw_mask = ((u32)slot[0])
        | (((u32)slot[1]) << 8)
        | (((u32)slot[2]) << 16)
        | (((u32)slot[3]) << 24);

    u32 off = 4u + th;
    for (u32 i = 0u; i < row; ++i) {
        off += (u32)slot[4u + i];
    }
    const u8* rp = slot + off;

    if ((raw_mask & (1u << row)) != 0u) {
        for (u32 x = 0u; x < tw; ++x) {
            u32 b = (u32)rp[x * 3u + 0u];
            u32 g = (u32)rp[x * 3u + 1u];
            u32 r = (u32)rp[x * 3u + 2u];
            recon[dst_base + x] = b | (g << 8) | (r << 16) | 0xFF000000u;
        }
        return;
    }

    u32 prev_b = 0u;
    u32 prev_g = 0u;
    u32 prev_r = 0u;
    u32 si = 0u;
    u32 x = 0u;

    while (x < tw) {
        u8 op = rp[si++];
        if (op == 0xFFu) {
            prev_b = (u32)rp[si++];
            prev_g = (u32)rp[si++];
            prev_r = (u32)rp[si++];
            recon[dst_base + x] = prev_b | (prev_g << 8) | (prev_r << 16) | 0xFF000000u;
            x += 1u;
        } else {
            u32 tag = op & 0xC0u;
            if (tag == 0x00u) {
                u32 run = (u32)(op & 0x3Fu) + 1u;
                u32 px = prev_b | (prev_g << 8) | (prev_r << 16) | 0xFF000000u;
                for (u32 r_i = 0u; r_i < run && x < tw; ++r_i) {
                    recon[dst_base + x] = px;
                    x += 1u;
                }
            } else if (tag == 0x40u) {
                i32 dr = (i32)((op >> 4) & 3u) - 2;
                i32 dg = (i32)((op >> 2) & 3u) - 2;
                i32 db = (i32)(op & 3u) - 2;
                prev_b = (u32)((i32)prev_b + db) & 0xFFu;
                prev_g = (u32)((i32)prev_g + dg) & 0xFFu;
                prev_r = (u32)((i32)prev_r + dr) & 0xFFu;
                recon[dst_base + x] = prev_b | (prev_g << 8) | (prev_r << 16) | 0xFF000000u;
                x += 1u;
            } else {
                u8 b2 = rp[si++];
                i32 dg = (i32)(op & 0x3Fu) - 32;
                i32 dr_dg = (i32)((b2 >> 4) & 0x0Fu) - 8;
                i32 db_dg = (i32)(b2 & 0x0Fu) - 8;
                prev_b = (u32)((i32)prev_b + dg + db_dg) & 0xFFu;
                prev_g = (u32)((i32)prev_g + dg) & 0xFFu;
                prev_r = (u32)((i32)prev_r + dg + dr_dg) & 0xFFu;
                recon[dst_base + x] = prev_b | (prev_g << 8) | (prev_r << 16) | 0xFF000000u;
                x += 1u;
            }
        }
    }
}
