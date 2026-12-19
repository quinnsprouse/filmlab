#include <metal_stdlib>
#include <MetalPerformancePrimitives/MetalPerformancePrimitives.h>
using namespace metal;
using namespace mpp::tensor_ops;

struct WindowAttention {
    uint side;
    uint window;
    uint heads;
    float scale;
};

constant constexpr short ROWS = 16;
constant constexpr short QUERIES = 64;
constant constexpr short KEYS = 32;
constant constexpr short HEAD = 64;
constant constexpr short THREADS = 128;
constant constexpr short QUADS_PER_ROW = HEAD / 4;
constant constexpr short LANES_PER_ROW = 2;
constant constexpr short KEYS_PER_LANE = KEYS / LANES_PER_ROW;

typedef tensor<threadgroup half, dextents<int32_t, 2>, tensor_inline> tile;

inline uint token_of(uint window_index, uint place, constant WindowAttention& a) {
    uint across = a.side / a.window;
    uint row = (window_index / across) * a.window + place / a.window;
    uint column = (window_index % across) * a.window + place % a.window;
    return row * a.side + column;
}

inline half4 rotate(half4 pairs, half4 cosine, half4 sine) {
    float4 x = float4(pairs);
    float4 c = float4(cosine);
    float4 s = float4(sine);
    return half4(x[0] * c[0] - x[1] * s[0], x[1] * c[1] + x[0] * s[1], x[2] * c[2] - x[3] * s[2], x[3] * c[3] + x[2] * s[3]);
}

template <short Rows, bool Rotated>
inline void stage(threadgroup half* destination, device const half* source, device const half* rope, uint length, uint stride, uint window_index, uint first_place, ushort thread_index, constant WindowAttention& a) {
    #pragma unroll
    for (short n = 0; n < Rows * QUADS_PER_ROW / THREADS; ++n) {
        ushort item = thread_index + n * THREADS;
        ushort row = item / QUADS_PER_ROW;
        ushort column = (item % QUADS_PER_ROW) * 4;
        uint place = first_place + row;
        half4 values = *reinterpret_cast<device const half4*>(source + token_of(window_index, place, a) * stride + column);
        if (Rotated) {
            half4 cosine = *reinterpret_cast<device const half4*>(rope + place * HEAD + column);
            half4 sine = *reinterpret_cast<device const half4*>(rope + (length + place) * HEAD + column);
            values = rotate(values, cosine, sine);
        }
        *reinterpret_cast<threadgroup half4*>(destination + row * HEAD + column) = values;
    }
}

kernel void window_attention_f16(
    device const half* qkv [[buffer(0)]],
    device const half* rope [[buffer(1)]],
    device half* out [[buffer(2)]],
    constant WindowAttention& a [[buffer(3)]],
    uint2 group [[threadgroup_position_in_grid]],
    ushort simdgroup [[simdgroup_index_in_threadgroup]],
    ushort lane [[thread_index_in_simdgroup]]
) {
    threadgroup half query_tile[QUERIES * HEAD];
    threadgroup half key_tile[KEYS * HEAD];
    threadgroup half value_tile[KEYS * HEAD];
    threadgroup float score_tile[QUERIES * KEYS];
    threadgroup half weight_tile[QUERIES * KEYS];
    threadgroup float row_scale[QUERIES];

    uint length = a.window * a.window;
    uint hidden = a.heads * HEAD;
    uint stride = 3 * hidden;
    uint head = group.y % a.heads;
    uint window_index = group.y / a.heads;
    uint first_query = group.x * QUERIES;
    ushort thread_index = simdgroup * 32 + lane;
    device const half* queries = qkv + head * HEAD;
    device const half* keys = queries + hidden;
    device const half* values = queries + 2 * hidden;

    stage<QUERIES, true>(query_tile, queries, rope, length, stride, window_index, first_query, thread_index, a);

    ushort first_row = simdgroup * ROWS;
    auto q = tile(query_tile + first_row * HEAD, dextents<int32_t, 2>(HEAD, ROWS));
    auto k = tile(key_tile, dextents<int32_t, 2>(HEAD, KEYS));
    auto v = tile(value_tile, dextents<int32_t, 2>(HEAD, KEYS));
    auto p = tile(weight_tile + first_row * KEYS, dextents<int32_t, 2>(KEYS, ROWS));
    constexpr auto score_shape = matmul2d_descriptor(ROWS, KEYS, HEAD, false, true, true);
    matmul2d<score_shape, execution_simdgroup> score_product;
    constexpr auto value_shape = matmul2d_descriptor(ROWS, HEAD, KEYS, false, false, true, matmul2d_descriptor::mode::multiply_accumulate);
    matmul2d<value_shape, execution_simdgroup> value_product;
    auto output = value_product.template get_destination_cooperative_tensor<decltype(p), decltype(v), float>();
    #pragma unroll
    for (uint16_t i = 0; i < output.get_capacity(); ++i) {
        if (output.is_valid_element(i)) output[i] = 0.0f;
    }

    ushort own_row = first_row + lane / LANES_PER_ROW;
    ushort own_keys = (lane % LANES_PER_ROW) * KEYS_PER_LANE;
    threadgroup const float* own_scores = score_tile + own_row * KEYS + own_keys;
    threadgroup half* own_weights = weight_tile + own_row * KEYS + own_keys;
    float scale = a.scale * M_LOG2E_F;
    float best = numeric_limits<float>::lowest();
    float total = 0.0f;

    for (uint start = 0; start < length; start += KEYS) {
        threadgroup_barrier(mem_flags::mem_threadgroup);
        stage<KEYS, true>(key_tile, keys, rope, length, stride, window_index, start, thread_index, a);
        stage<KEYS, false>(value_tile, values, rope, length, stride, window_index, start, thread_index, a);
        threadgroup_barrier(mem_flags::mem_threadgroup);

        auto s = score_product.template get_destination_cooperative_tensor<decltype(q), decltype(k), float>();
        score_product.run(q, k, s);
        #pragma unroll
        for (uint16_t i = 0; i < s.get_capacity(); ++i) {
            if (!s.is_valid_element(i)) continue;
            auto at = s.get_multidimensional_index(i);
            score_tile[(first_row + at[1]) * KEYS + at[0]] = s[i];
        }
        simdgroup_barrier(mem_flags::mem_threadgroup);

        float row[KEYS_PER_LANE];
        float top = numeric_limits<float>::lowest();
        #pragma unroll
        for (short j = 0; j < KEYS_PER_LANE; ++j) {
            row[j] = own_scores[j] * scale;
            top = max(top, row[j]);
        }
        top = max(best, max(top, simd_shuffle_xor(top, ushort(1))));
        float factor = exp2(best - top);
        best = top;
        float sum = 0.0f;
        #pragma unroll
        for (short j = 0; j < KEYS_PER_LANE; ++j) {
            half weight = half(exp2(row[j] - top));
            own_weights[j] = weight;
            sum += float(weight);
        }
        total = total * factor + sum + simd_shuffle_xor(sum, ushort(1));
        if (lane % LANES_PER_ROW == 0) row_scale[own_row] = factor;
        simdgroup_barrier(mem_flags::mem_threadgroup);

        #pragma unroll
        for (uint16_t i = 0; i < output.get_capacity(); ++i) {
            if (output.is_valid_element(i)) output[i] *= row_scale[first_row + output.get_multidimensional_index(i)[1]];
        }
        value_product.run(p, v, output);
    }

    simdgroup_barrier(mem_flags::mem_threadgroup);
    if (lane % LANES_PER_ROW == 0) row_scale[own_row] = 1.0f / total;
    simdgroup_barrier(mem_flags::mem_threadgroup);
    #pragma unroll
    for (uint16_t i = 0; i < output.get_capacity(); ++i) {
        if (!output.is_valid_element(i)) continue;
        auto at = output.get_multidimensional_index(i);
        uint token = token_of(window_index, first_query + first_row + at[1], a);
        out[token * hidden + head * HEAD + at[0]] = half(output[i] * row_scale[first_row + at[1]]);
    }
}
