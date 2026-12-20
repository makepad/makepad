#include <metal_stdlib>
using namespace metal;

// Model-specific kernels use packed f32 rows. Norm reductions use one group
// of eight SIMD groups, regardless of embedding width.
inline float group_sum(float x, uint t, threadgroup float *partial) {
    float s = simd_sum(x);
    if ((t & 31) == 0) partial[t / 32] = s;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float total = simd_sum((t & 31) < 8 ? partial[t & 31] : 0.0f);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    return total;
}

inline float sigmoid(float x) { return 1.0f / (1.0f + exp(-x)); }

kernel void wide_res_read_rms(constant uint4 &a, device const float *streams,
        device const float *read_w, device const float *norm, device float *dst,
        uint t [[thread_index_in_threadgroup]]) {
    threadgroup float partial[8];
    float sum = 0;
    for (uint j = t; j < a.x; j += 256) {
        float v = streams[j] * read_w[0] + streams[j+a.x] * read_w[1] + streams[j+2*a.x] * read_w[2];
        dst[j] = v;
        sum += v*v;
    }
    float inv = rsqrt(group_sum(sum, t, partial) / float(a.x) + as_type<float>(a.y));
    for (uint j = t; j < a.x; j += 256) dst[j] *= inv * norm[j];
}

kernel void wide_res_write(constant uint4 &a, device float *streams, device const float *mix_w,
        device const float *write_w, device const float *y, uint j [[thread_position_in_grid]]) {
    if (j >= a.x) return;
    float3 prev = float3(streams[j], streams[j+a.x], streams[j+2*a.x]);
    for (uint s = 0; s < 3; ++s) {
        float3 w = float3(mix_w[3*s], mix_w[3*s+1], mix_w[3*s+2]);
        streams[j+s*a.x] = dot(prev, w) + write_w[s]*y[j];
    }
}

kernel void relu_sqr_clamp(constant uint4 &a, device float *x, uint j [[thread_position_in_grid]]) {
    if (j >= a.x) return;
    float v = 16.0f * tanh(max(x[j], 0.0f) / 16.0f);
    x[j] = v*v;
}

kernel void nemo_add(constant uint4 &a, device float *x, device const float *y,
        uint j [[thread_position_in_grid]]) {
    if (j < a.x) x[j] += y[j];
}

kernel void nemo_route(constant uint4 &a, device float *logits, device const float *bias,
        device uint *ids, device float *weights, uint lane [[thread_index_in_simdgroup]]) {
    float total = 0;
    for (uint k = 0; k < a.y; ++k) {
        float best = -INFINITY;
        uint id = 0xffffffffu;
        for (uint j = lane; j < a.x; j += 32) {
            float l = logits[j];
            if (l == -INFINITY) continue;
            float score = ((a.z & 1u) ? l : sigmoid(l)) + bias[j];
            if (score > best) { best = score; id = j; }
        }
        float top = simd_max(best);
        // Keep even non-finite projections from producing an invalid tensor index.
        uint pick = min(simd_min(best == top ? id : 0xffffffffu), a.x-1);
        if (lane == 0) {
            float p = sigmoid(logits[pick]);
            logits[pick] = -INFINITY;
            ids[k] = pick;
            weights[k] = p;
            total += p;
        }
        simdgroup_barrier(mem_flags::mem_device);
    }
    total = simd_sum(total);
    float scale = as_type<float>(a.w) / ((a.z & 2u) ? max(total, 1e-20f) : 1.0f);
    for (uint j = lane; j < a.y; j += 32) weights[j] *= scale;
}

kernel void nemo_reduce_rms(constant uint4 &a, device const float *x, device const float *weights,
        device const float *norm, device float *dst, uint t [[thread_index_in_threadgroup]]) {
    threadgroup float partial[8];
    float sum = 0;
    for (uint j = t; j < a.x; j += 256) {
        float v = 0;
        for (uint k = 0; k < a.z; ++k) v += x[k*a.x+j] * weights[k];
        dst[j] = v;
        sum += v*v;
    }
    float inv = rsqrt(group_sum(sum, t, partial) / float(a.x) + as_type<float>(a.y));
    for (uint j = t; j < a.x; j += 256) dst[j] *= inv * norm[j];
}

kernel void nemo_layer_norm(constant uint4 &a, device const float *x, device const float *norm,
        device const float *bias, device float *dst, uint t [[thread_index_in_threadgroup]]) {
    threadgroup float partial[8];
    float sum = 0;
    for (uint j = t; j < a.x; j += 256) sum += x[j];
    float mean = group_sum(sum, t, partial) / float(a.x);
    sum = 0;
    for (uint j = t; j < a.x; j += 256) {
        float v = x[j]-mean;
        sum += v*v;
    }
    float inv = rsqrt(group_sum(sum, t, partial) / float(a.x) + as_type<float>(a.y));
    for (uint j = t; j < a.x; j += 256) dst[j] = (x[j]-mean) * inv * norm[j] + bias[j];
}

// One SIMD group per 128 consecutive channels. Only Q and K are normalized.
kernel void gdp_conv(constant uint4 &a, device const float *q, device const float *k,
        device const float *v, device const float4 *taps, device float *history,
        device float *mixed, uint t [[thread_position_in_grid]]) {
    uint n = a.x, qend = a.y, kend = 4*qend;
    float4 out = 0;
    for (uint i = 0; i < 4; ++i) {
        uint j = 4*t + i;
        if (j >= n) break;
        float z = j < qend ? q[j] : (j < kend ? k[j-qend] : v[j-kend]);
        float4 prev = float4(history[j], history[n+j], history[2*n+j], z);
        history[j] = prev.y;
        history[n+j] = prev.z;
        history[2*n+j] = prev.w;
        float u = dot(prev, taps[j]);
        out[i] = u * sigmoid(u);
    }
    if (4*t < kend) out /= max(1e-6f, sqrt(simd_sum(dot(out,out))));
    if (4*t < n) ((device float4 *)mixed)[t] = out;
}

// Each SIMD group owns a 128-element column of H. Decay only once, then
// keep all three rank-one updates and the readout in registers.
kernel void gdp_recurrence_r3_d128_v64(constant uint4 &a, device const float4 *mixed,
        device const float *beta, device const float *alpha, device const float *ssm_a,
        device const float *bias, device float4 *memory, device float *dst,
        uint col [[threadgroup_position_in_grid]], uint lane [[thread_index_in_simdgroup]]) {
    uint h = col / 64;
    float dt = alpha[h] + bias[h];
    float decay = (max(0.0f, dt) + log(1.0f + exp(-abs(dt)))) * ssm_a[h];
    float floor_g = as_type<float>(a.y);
    if (floor_g < 0) decay = clamp(decay, floor_g, 0.0f);
    float4 state = memory[col*32 + lane] * exp(decay);
    device const float *values = (device const float *)(mixed + 4*a.x*32);
    for (uint r = 0; r < 3; ++r) {
        uint row = r*a.x + h;
        float4 key = mixed[(a.x + row)*32 + lane];
        float residual = values[row*64 + col%64] - simd_sum(dot(state, key));
        state += key * (sigmoid(beta[row]) * residual);
    }
    memory[col*32 + lane] = state;
    float result = simd_sum(dot(state, mixed[h*32 + lane]));
    if (lane == 0) dst[col] = result * rsqrt(128.0f);
}

kernel void gdp_gate_norm(constant uint4 &a, device float2 *dst, device const float2 *gate,
        device const float2 *norm, uint t [[thread_position_in_grid]]) {
    float2 g = gate[t];
    float2 y = dst[t] * (g / (1.0f + exp(-g)));
    float inv = rsqrt(simd_sum(dot(y,y)) / 64.0f + as_type<float>(a.x));
    dst[t] = y * inv * norm[t];
}

kernel void nemo_cache(constant uint4 &a, device const float *k, device const float *v,
        device const float *ik, device half *keys, device half *values, device half *indices,
        uint t [[thread_index_in_threadgroup]]) {
    keys[a.x*256 + t] = half(k[t]);
    values[a.x*256 + t] = half(v[t]);
    if (t < 128) indices[a.x*128 + t] = half(ik[t]);
}

kernel void nemochonk_indexer_score(constant uint4 &a, device const float4 *q, device const float *w,
        device const half4 *indices, device float *scores, uint t [[thread_position_in_grid]]) {
    uint row = t / 32, lane = t % 32;
    if (row > a.x) return;
    float4 key = float4(indices[t]);
    float score = 0;
    for (uint h = 0; h < a.y; ++h) {
        float product = simd_sum(dot(q[h*32 + lane], key));
        score += w[h] * max(0.0f, product);
    }
    if (lane == 0) scores[row] = score * rsqrt(float(a.y * 128));
}

// Monotone unsigned representation. Collapse signed zero for tie breaking.
inline uint score_key(float s) {
    uint u = s == 0 ? 0u : as_type<uint>(s);
    return u ^ ((u >> 31) ? 0xffffffffu : 0x80000000u);
}

// Radix selection of the kth score needs only 256 bins for any prefix.
// Compact in position order, admitting earlier rows first at the threshold.
kernel void nemo_select(constant uint4 &a, device const float *scores, device uint *selected,
        uint t [[thread_index_in_threadgroup]]) {
    threadgroup atomic_uint bins[256];
    threadgroup uint threshold, needed;
    if (t == 0) { threshold = 0; needed = a.y; }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint n = a.x + 1;
    uint mask = 0;
    for (int bit = 24; bit >= 0; bit -= 8) {
        atomic_store_explicit(&bins[t], 0u, memory_order_relaxed);
        threadgroup_barrier(mem_flags::mem_threadgroup);
        for (uint i = t; i < n; i += 256) {
            uint key = score_key(scores[i]);
            if ((key & mask) == threshold)
                atomic_fetch_add_explicit(&bins[(key >> bit) & 255], 1u, memory_order_relaxed);
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        if (t == 0) {
            for (int i = 255; i >= 0; --i) {
                uint count = atomic_load_explicit(&bins[i], memory_order_relaxed);
                if (needed <= count) { threshold |= uint(i) << bit; break; }
                needed -= count;
            }
        }
        mask |= 255u << bit;
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }

    threadgroup uint2 offsets[256];
    uint span = (n+255)/256, end = min(n, (t+1)*span);
    uint2 count = 0;
    for (uint i = t*span; i < end; ++i) {
        uint key = score_key(scores[i]);
        count += uint2(key > threshold, key == threshold);
    }
    offsets[t] = count;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (t == 0) {
        uint2 next = uint2(0, a.y-needed);
        for (uint i = 0; i < 256; ++i) {
            uint2 step = offsets[i];
            offsets[i] = next;
            next += step;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint2 offset = offsets[t];
    for (uint i = t*span; i < end; ++i) {
        uint key = score_key(scores[i]);
        if (key > threshold) selected[offset.x++] = i;
        if (key == threshold && offset.y < a.y) selected[offset.y++] = i;
    }
}

// One group per query head. Each SIMD group computes an online softmax
// over every eighth position, followed by a group-wide merge.
kernel void nemochonk_sparse_mqa_d256(constant uint4 &a, device const float4 *queries,
        device const half4 *keys, device const half4 *values, device const uint *selected,
        device float4 *dst, uint h [[threadgroup_position_in_grid]],
        uint g [[simdgroup_index_in_threadgroup]], uint lane [[thread_index_in_simdgroup]]) {
    threadgroup float4 partial[8][64];
    threadgroup float2 stats[8];
    float4 q0 = queries[h*64+lane], q1 = queries[h*64+lane+32];
    float4 y0 = 0, y1 = 0;
    float peak = -INFINITY, sum = 0;
    for (uint i = g; i < min(a.x+1, a.y); i += 8) {
        uint row = a.x < a.y ? i : selected[i];
        uint j = row*64 + lane;
        float dot_k = dot(q0, float4(keys[j])) + dot(q1, float4(keys[j+32]));
        float s = simd_sum(dot_k) / 16.0f;
        float next = max(peak, s);
        float keep = exp(peak-next), p = exp(s-next);
        sum = sum*keep + p;
        y0 = y0*keep + p*float4(values[j]);
        y1 = y1*keep + p*float4(values[j+32]);
        peak = next;
    }
    partial[g][lane] = y0;
    partial[g][lane+32] = y1;
    if (lane == 0) stats[g] = float2(peak, sum);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint col = 32*g + lane;
    if (col >= 64) return;
    float global_peak = stats[0].x;
    for (uint i = 1; i < 8; ++i) global_peak = max(global_peak, stats[i].x);
    float4 y = 0;
    float denom = 0;
    for (uint i = 0; i < 8; ++i) {
        float p = exp(stats[i].x - global_peak);
        y += p * partial[i][col];
        denom += p * stats[i].y;
    }
    dst[h*64+col] = y / denom;
}
