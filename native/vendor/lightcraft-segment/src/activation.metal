#include <metal_stdlib>
using namespace metal;

inline float erf_approx(float x) {
    float s = sign(x);
    float a = fabs(x);
    float t = 1.0f / (1.0f + 0.3275911f * a);
    float y = 1.0f - (((((1.061405429f * t - 1.453152027f) * t) + 1.421413741f) * t - 0.284496736f) * t + 0.254829592f) * t * exp(-a * a);
    return s * y;
}

inline float gelu_erf(float x) {
    return 0.5f * x * (1.0f + erf_approx(x * 0.70710678118654752f));
}

