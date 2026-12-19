struct Columns {
    uint count;
    uint columns;
};

struct Planes {
    uint count;
    uint plane;
    uint channels;
};

struct Image {
    uint channels;
    uint height;
    uint width;
};

struct BoxBias {
    uint queries;
    uint side;
    uint heads;
};

struct Shuffle {
    uint channels;
    uint height;
    uint width;
    uint gelu;
};

struct ChannelNorm {
    uint channels;
    uint pixels;
    float eps;
};

struct HeadLayout {
    uint side;
    uint window;
    uint heads;
    uint head_dim;
    uint part;
};

inline uint window_of(uint token, constant HeadLayout& l) {
    uint row = token / l.side;
    uint col = token % l.side;
    uint across = l.side / l.window;
    return (row / l.window) * across + col / l.window;
}

inline uint place_in_window(uint token, constant HeadLayout& l) {
    uint row = token / l.side;
    uint col = token % l.side;
    return (row % l.window) * l.window + col % l.window;
}

template <typename T>
kernel void add_bias(device const T* x, device const T* bias, device T* out, constant Columns& shape, uint i [[thread_position_in_grid]]) {
    if (i >= shape.count) return;
    out[i] = T(float(x[i]) + float(bias[i % shape.columns]));
}

template <typename T>
kernel void add_bias_gelu(device const T* x, device const T* bias, device T* out, constant Columns& shape, uint i [[thread_position_in_grid]]) {
    if (i >= shape.count) return;
    out[i] = T(gelu_erf(float(x[i]) + float(bias[i % shape.columns])));
}

template <typename T>
kernel void add_bias_relu(device const T* x, device const T* bias, device T* out, constant Columns& shape, uint i [[thread_position_in_grid]]) {
    if (i >= shape.count) return;
    out[i] = T(max(float(x[i]) + float(bias[i % shape.columns]), 0.0f));
}

template <typename T>
kernel void box_bias(device const float* rows, device const float* columns, device T* out, constant BoxBias& p, uint i [[thread_position_in_grid]]) {
    uint cells = p.side * p.side;
    uint lines = p.queries + 1;
    if (i >= p.heads * lines * cells) return;
    uint head = i / (lines * cells);
    uint line = i / cells % lines;
    uint cell = i % cells;
    if (line == 0) {
        out[i] = T(0.0f);
        return;
    }
    uint query = line - 1;
    float y = rows[(query * p.side + cell / p.side) * p.heads + head];
    float x = columns[(query * p.side + cell % p.side) * p.heads + head];
    out[i] = T(y + x);
}

template <typename T>
kernel void channel_bias(device const T* x, device const T* bias, device T* out, constant Planes& p, uint i [[thread_position_in_grid]]) {
    if (i >= p.count) return;
    out[i] = T(float(x[i]) + float(bias[i / p.plane % p.channels]));
}

template <typename T>
kernel void channel_affine_relu(device const T* x, device const T* scale, device const T* shift, device T* out, constant Planes& p, uint i [[thread_position_in_grid]]) {
    if (i >= p.count) return;
    uint c = i / p.plane % p.channels;
    out[i] = T(max(float(x[i]) * float(scale[c]) + float(shift[c]), 0.0f));
}

template <typename T>
kernel void padded_rows(device const T* x, device T* out, constant Image& p, uint i [[thread_position_in_grid]]) {
    uint row = p.width + 2;
    if (i >= (p.height + 3) * row * p.channels) return;
    uint c = i % p.channels;
    uint cell = i / p.channels;
    int y = int(cell / row) - 1;
    int xx = int(cell % row) - 1;
    bool inside = y >= 0 && y < int(p.height) && xx >= 0 && xx < int(p.width);
    out[i] = inside ? x[(c * p.height + uint(y)) * p.width + uint(xx)] : T(0.0f);
}

template <typename T>
kernel void rows_to_channels(device const T* rows, device const T* bias, device T* out, constant Image& p, uint i [[thread_position_in_grid]]) {
    uint cells = p.height * p.width;
    if (i >= p.channels * cells) return;
    uint c = i / cells;
    uint y = i % cells / p.width;
    uint xx = i % p.width;
    out[i] = T(float(rows[(y * (p.width + 2) + xx) * p.channels + c]) + float(bias[c]));
}

template <typename T>
kernel void add_bias_residual(device const T* x, device const T* bias, device const T* residual, device T* out, constant Columns& shape, uint i [[thread_position_in_grid]]) {
    if (i >= shape.count) return;
    out[i] = T(float(residual[i]) + float(x[i]) + float(bias[i % shape.columns]));
}

template <typename T>
kernel void split_rotary_heads(
    device const T* qkv,
    device const T* rope,
    device T* out,
    constant HeadLayout& l,
    uint pair [[thread_position_in_grid]]
) {
    uint hidden = l.heads * l.head_dim;
    uint tokens = l.side * l.side;
    if (pair >= tokens * hidden / 2) return;
    uint token = pair * 2 / hidden;
    uint within = pair * 2 % hidden;
    uint channel = l.part * hidden + within;
    uint head = within / l.head_dim;
    uint d = within % l.head_dim;
    uint length = l.window * l.window;
    uint w = window_of(token, l);
    uint p = place_in_window(token, l);
    float a = float(qkv[token * 3 * hidden + channel]);
    float b = float(qkv[token * 3 * hidden + channel + 1]);
    if (l.part < 2) {
        uint at = p * l.head_dim + d;
        uint sines = length * l.head_dim;
        float ra = a * float(rope[at]) - b * float(rope[sines + at]);
        float rb = b * float(rope[at + 1]) + a * float(rope[sines + at + 1]);
        a = ra;
        b = rb;
    }
    uint o = ((w * l.heads + head) * length + p) * l.head_dim + d;
    out[o] = T(a);
    out[o + 1] = T(b);
}

template <typename T>
kernel void merge_window_heads(device const T* heads, device T* out, constant HeadLayout& l, uint i [[thread_position_in_grid]]) {
    uint hidden = l.heads * l.head_dim;
    uint tokens = l.side * l.side;
    if (i >= tokens * hidden) return;
    uint token = i / hidden;
    uint channel = i % hidden;
    uint head = channel / l.head_dim;
    uint d = channel % l.head_dim;
    uint length = l.window * l.window;
    out[i] = heads[((window_of(token, l) * l.heads + head) * length + place_in_window(token, l)) * l.head_dim + d];
}

template <typename T>
kernel void shuffle_add(device const T* cells, device const T* skip, device T* out, constant Shuffle& p, uint i [[thread_position_in_grid]]) {
    uint wide = 2 * p.width;
    uint tall = 2 * p.height;
    if (i >= p.channels * tall * wide) return;
    uint c = i / (tall * wide);
    uint y = i / wide % tall;
    uint x = i % wide;
    float v = float(cells[(c * 4 + (y % 2) * 2 + x % 2) * p.height * p.width + (y / 2) * p.width + x / 2]) + float(skip[i]);
    out[i] = T(p.gelu != 0 ? gelu_erf(v) : v);
}

template <typename T>
kernel void channel_norm_gelu(device const T* x, device const T* weight, device const T* bias, device T* out, constant ChannelNorm& p, uint pixel [[thread_position_in_grid]]) {
    if (pixel >= p.pixels) return;
    float sum = 0.0f;
    for (uint c = 0; c < p.channels; ++c) sum += float(x[c * p.pixels + pixel]);
    float mean = sum / float(p.channels);
    float spread = 0.0f;
    for (uint c = 0; c < p.channels; ++c) {
        float d = float(x[c * p.pixels + pixel]) - mean;
        spread += d * d;
    }
    float inverse = rsqrt(spread / float(p.channels) + p.eps);
    for (uint c = 0; c < p.channels; ++c) {
        uint at = c * p.pixels + pixel;
        out[at] = T(gelu_erf((float(x[at]) - mean) * inverse * float(weight[c]) + float(bias[c])));
    }
}

#define INSTANTIATE(T, suffix) \
    template [[host_name("add_bias_" #suffix)]] kernel void add_bias<T>(device const T*, device const T*, device T*, constant Columns&, uint); \
    template [[host_name("add_bias_gelu_" #suffix)]] kernel void add_bias_gelu<T>(device const T*, device const T*, device T*, constant Columns&, uint); \
    template [[host_name("add_bias_relu_" #suffix)]] kernel void add_bias_relu<T>(device const T*, device const T*, device T*, constant Columns&, uint); \
    template [[host_name("box_bias_" #suffix)]] kernel void box_bias<T>(device const float*, device const float*, device T*, constant BoxBias&, uint); \
    template [[host_name("channel_bias_" #suffix)]] kernel void channel_bias<T>(device const T*, device const T*, device T*, constant Planes&, uint); \
    template [[host_name("channel_affine_relu_" #suffix)]] kernel void channel_affine_relu<T>(device const T*, device const T*, device const T*, device T*, constant Planes&, uint); \
    template [[host_name("padded_rows_" #suffix)]] kernel void padded_rows<T>(device const T*, device T*, constant Image&, uint); \
    template [[host_name("rows_to_channels_" #suffix)]] kernel void rows_to_channels<T>(device const T*, device const T*, device T*, constant Image&, uint); \
    template [[host_name("add_bias_residual_" #suffix)]] kernel void add_bias_residual<T>(device const T*, device const T*, device const T*, device T*, constant Columns&, uint); \
    template [[host_name("split_rotary_heads_" #suffix)]] kernel void split_rotary_heads<T>(device const T*, device const T*, device T*, constant HeadLayout&, uint); \
    template [[host_name("merge_window_heads_" #suffix)]] kernel void merge_window_heads<T>(device const T*, device T*, constant HeadLayout&, uint); \
    template [[host_name("shuffle_add_" #suffix)]] kernel void shuffle_add<T>(device const T*, device const T*, device T*, constant Shuffle&, uint); \
    template [[host_name("channel_norm_gelu_" #suffix)]] kernel void channel_norm_gelu<T>(device const T*, device const T*, device const T*, device T*, constant ChannelNorm&, uint);

INSTANTIATE(float, f32)
INSTANTIATE(half, f16)
