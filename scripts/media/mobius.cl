
// SPDX-License-Identifier: LGPL-2.1-or-later
extern float3 rgb2yuv(float, float, float);

static float3 sample_mobius(read_only image3d_t lut, float y, float2 uv)
{
    const sampler_t lookup = CLK_NORMALIZED_COORDS_FALSE | CLK_ADDRESS_CLAMP_TO_EDGE | CLK_FILTER_NEAREST;
    float3 rgb = (float3)(y + 1.4746f * uv.y,
                          y - 0.164553f * uv.x - 0.571353f * uv.y,
                          y + 1.8814f * uv.x);
    float3 pos = clamp(rgb, 0.0f, 1.0f) * 32.0f;
    int4 base = (int4)(convert_int3(pos), 0);
    float3 f = pos - floor(pos);
    float hi = max(max(f.x, f.y), f.z);
    float lo = min(min(f.x, f.y), f.z);
    float mid = f.x + f.y + f.z - hi - lo;
    int4 first = base + (int4)((f >= hi) & 1, 0);
    int4 second = base + (int4)((f > lo) & 1, 0);
    float3 sdr = read_imagef(lut, lookup, base).xyz * (1.0f - hi)
               + read_imagef(lut, lookup, first).xyz * (hi - mid)
               + read_imagef(lut, lookup, second).xyz * (mid - lo)
               + read_imagef(lut, lookup, base + (int4)(1,1,1,0)).xyz * lo;
    return rgb2yuv(sdr.x, sdr.y, sdr.z);
}

kernel void viptv_mobius(write_only image2d_t out_y, read_only image2d_t in_y,
                         write_only image2d_t out_uv, read_only image2d_t in_uv,
                         read_only image3d_t lut)
{
    int2 q = (int2)(get_global_id(0), get_global_id(1));
    if (any(q >= get_image_dim(out_uv)))
        return;
    int2 p = q * 2;
    const sampler_t src = CLK_NORMALIZED_COORDS_FALSE | CLK_ADDRESS_CLAMP_TO_EDGE | CLK_FILTER_NEAREST;
    float2 uv = read_imagef(in_uv, src, q).xy;
    float4 y = (float4)(read_imagef(in_y, src, p).x,
                        read_imagef(in_y, src, p + (int2)(1,0)).x,
                        read_imagef(in_y, src, p + (int2)(0,1)).x,
                        read_imagef(in_y, src, p + (int2)(1,1)).x);
    // P010 stores ten bits in the high bits of an unsigned normalized 16-bit channel.
#ifdef FULL_RANGE_IN
    y *= 65535.0f / 65472.0f;
    uv = (uv * 65535.0f - 32768.0f) / 65472.0f;
#else
    y = (y * 65535.0f - 4096.0f) / 56064.0f;
    uv = (uv * 65535.0f - 32768.0f) / 57344.0f;
#endif
    float3 a = sample_mobius(lut, y.x, uv);
    float3 b = sample_mobius(lut, y.y, uv);
    float3 c = sample_mobius(lut, y.z, uv);
    float3 d = sample_mobius(lut, y.w, uv);
    write_imagef(out_y, p, (float4)(a.x));
    write_imagef(out_y, p + (int2)(1,0), (float4)(b.x));
    write_imagef(out_y, p + (int2)(0,1), (float4)(c.x));
    write_imagef(out_y, p + (int2)(1,1), (float4)(d.x));
    write_imagef(out_uv, q, (float4)((a.yz+b.yz+c.yz+d.yz)*0.25f, 0.0f, 1.0f));
}
