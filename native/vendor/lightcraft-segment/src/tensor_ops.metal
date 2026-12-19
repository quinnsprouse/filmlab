#include <metal_tensor>
#include <MetalPerformancePrimitives/MetalPerformancePrimitives.h>
using namespace mpp::tensor_ops;

struct Gemm {
    int rows;
    int columns;
    int inner;
    int epilogue;
};

constant constexpr int TILE_ROWS = 64;
constant constexpr int TILE_COLUMNS = 128;
constant constexpr int EPILOGUE_BIAS = 0;
constant constexpr int EPILOGUE_GELU = 1;
constant constexpr int EPILOGUE_RELU = 2;
constant constexpr int EPILOGUE_RESIDUAL = 3;

inline float finish(float v, int epilogue, device const half* residual, int at) {
    switch (epilogue) {
        case EPILOGUE_GELU: return gelu_erf(v);
        case EPILOGUE_RELU: return max(v, 0.0f);
        case EPILOGUE_RESIDUAL: return v + float(residual[at]);
        default: return v;
    }
}

kernel void linear_f16(
    device half* x [[buffer(0)]],
    device half* weight [[buffer(1)]],
    device const half* bias [[buffer(2)]],
    device const half* residual [[buffer(3)]],
    device half* out [[buffer(4)]],
    constant Gemm& g [[buffer(5)]],
    uint2 tile [[threadgroup_position_in_grid]]
) {
    auto a = tensor<device half, dextents<int32_t, 2>, tensor_inline>(x, dextents<int32_t, 2>(g.inner, g.rows));
    auto w = tensor<device half, dextents<int32_t, 2>, tensor_inline>(weight, dextents<int32_t, 2>(g.inner, g.columns));
    constexpr auto shape = matmul2d_descriptor(TILE_ROWS, TILE_COLUMNS, static_cast<int>(dynamic_extent), false, true, false);
    matmul2d<shape, execution_simdgroups<4>> product;
    auto rows = a.slice(0, int(tile.y) * TILE_ROWS);
    auto columns = w.slice(0, int(tile.x) * TILE_COLUMNS);
    auto sum = product.template get_destination_cooperative_tensor<decltype(rows), decltype(columns), float>();
    for (uint16_t i = 0; i < sum.get_capacity(); ++i) {
        if (sum.is_valid_element(i)) sum[i] = 0.0f;
    }
    product.run(rows, columns, sum);
    for (uint16_t i = 0; i < sum.get_capacity(); ++i) {
        if (!sum.is_valid_element(i)) continue;
        auto at = sum.get_multidimensional_index(i);
        int column = int(tile.x) * TILE_COLUMNS + at[0];
        int row = int(tile.y) * TILE_ROWS + at[1];
        if (row >= g.rows || column >= g.columns) continue;
        int index = row * g.columns + column;
        out[index] = half(finish(sum[i] + float(bias[column]), g.epilogue, residual, index));
    }
}

kernel void channels_f16(
    device half* weight [[buffer(0)]],
    device half* x [[buffer(1)]],
    device const half* bias [[buffer(2)]],
    device half* out [[buffer(3)]],
    constant Gemm& g [[buffer(4)]],
    uint2 tile [[threadgroup_position_in_grid]]
) {
    auto w = tensor<device half, dextents<int32_t, 2>, tensor_inline>(weight, dextents<int32_t, 2>(g.inner, g.rows));
    auto b = tensor<device half, dextents<int32_t, 2>, tensor_inline>(x, dextents<int32_t, 2>(g.columns, g.inner));
    constexpr auto shape = matmul2d_descriptor(TILE_ROWS, TILE_COLUMNS, static_cast<int>(dynamic_extent), false, false, false);
    matmul2d<shape, execution_simdgroups<4>> product;
    auto rows = w.slice(0, int(tile.y) * TILE_ROWS);
    auto columns = b.slice(int(tile.x) * TILE_COLUMNS, 0);
    auto sum = product.template get_destination_cooperative_tensor<decltype(rows), decltype(columns), float>();
    for (uint16_t i = 0; i < sum.get_capacity(); ++i) {
        if (sum.is_valid_element(i)) sum[i] = 0.0f;
    }
    product.run(rows, columns, sum);
    for (uint16_t i = 0; i < sum.get_capacity(); ++i) {
        if (!sum.is_valid_element(i)) continue;
        auto at = sum.get_multidimensional_index(i);
        int column = int(tile.x) * TILE_COLUMNS + at[0];
        int row = int(tile.y) * TILE_ROWS + at[1];
        if (row >= g.rows || column >= g.columns) continue;
        out[row * g.columns + column] = half(sum[i] + float(bias[row]));
    }
}
