// Brush strokes. ClearMain zeroes the stroke's coverage; DabMain adds dabs to it, order-independently:
// coverage = 1 - (1 - coverage) * prod(1 - falloff * flow). ApplyColorMain / ApplyMaskMain rewrite the target from
// its pre-stroke copy: a lerp in premultiplied space toward the brush source (colour, transparent for the eraser,
// the effect's result for the shader brush), weighted by coverage * opacity * selection. Weight 0 keeps the
// pixel bit-exact.

cbuffer Brush : register(b0)
{
    uint OutputSlot;    // UAV: coverage (Clear, Dab) or the target (Apply)
    uint OriginX;
    uint OriginY;
    uint SizeX;
    uint SizeY;
    uint DabCount;
    float Hardness;
    uint OriginalSlot;  // SRV of the target's pre-stroke copy
    uint CoverageSlot;  // SRV
    uint SelectionSlot; // R16_UNORM SRV, when HasSelection != 0
    uint HasSelection;
    uint Source;        // 0 colour, 1 transparent (eraser), 2 texture (shader brush)
    uint SourceSlot;    // SRV, when Source == 2
    float Opacity;
    float ColorR;
    float ColorG;
    float ColorB;
};

// x, y (image pixels), radius, flow
cbuffer Dabs : register(b1)
{
    float4 Dabs[256];
};

float Falloff(float distance, float radius)
{
    float width = max(radius * (1.0 - Hardness), 1.0);
    float t = saturate((radius - distance) / width);
    return t * t * (3.0 - 2.0 * t);
}

bool Pixel(uint3 id, out uint2 pixel)
{
    pixel = uint2(OriginX, OriginY) + id.xy;
    return all(id.xy < uint2(SizeX, SizeY));
}

[RootSignature(KERNEL_ROOT_SIGNATURE)]
[numthreads(8, 8, 1)]
void ClearMain(uint3 id : SV_DispatchThreadID)
{
    uint2 pixel;
    if (!Pixel(id, pixel))
    {
        return;
    }
    RWTexture2D<float> coverage = ResourceDescriptorHeap[OutputSlot];
    coverage[pixel] = 0.0;
}

[RootSignature(KERNEL_ROOT_SIGNATURE)]
[numthreads(8, 8, 1)]
void DabMain(uint3 id : SV_DispatchThreadID)
{
    uint2 pixel;
    if (!Pixel(id, pixel))
    {
        return;
    }
    RWTexture2D<float> coverage = ResourceDescriptorHeap[OutputSlot];
    float2 center = float2(pixel) + 0.5;
    float remaining = 1.0 - coverage[pixel];
    for (uint index = 0; index < DabCount; ++index)
    {
        float4 dab = Dabs[index];
        remaining *= 1.0 - Falloff(distance(center, dab.xy), dab.z) * dab.w;
    }
    coverage[pixel] = 1.0 - remaining;
}

float Weight(uint2 pixel)
{
    Texture2D<float> coverage = ResourceDescriptorHeap[CoverageSlot];
    float weight = saturate(coverage.Load(int3(pixel, 0))) * Opacity;
    if (HasSelection != 0)
    {
        Texture2D<float> selection = ResourceDescriptorHeap[SelectionSlot];
        weight *= selection.Load(int3(pixel, 0));
    }
    return weight;
}

// Premultiplied
float4 SourceColor(uint2 pixel)
{
    if (Source == 1)
    {
        return 0.0;
    }
    if (Source == 2)
    {
        Texture2D<float4> source = ResourceDescriptorHeap[SourceSlot];
        float4 color = source.Load(int3(pixel, 0));
        float alpha = saturate(color.a);
        return float4(color.rgb * alpha, alpha);
    }
    return float4(ColorR, ColorG, ColorB, 1.0);
}

[RootSignature(KERNEL_ROOT_SIGNATURE)]
[numthreads(8, 8, 1)]
void ApplyColorMain(uint3 id : SV_DispatchThreadID)
{
    uint2 pixel;
    if (!Pixel(id, pixel))
    {
        return;
    }
    Texture2D<float4> original = ResourceDescriptorHeap[OriginalSlot];
    RWTexture2D<float4> output = ResourceDescriptorHeap[OutputSlot];
    float4 before = original.Load(int3(pixel, 0));
    float weight = Weight(pixel);
    if (weight <= 0.0)
    {
        output[pixel] = before;
        return;
    }
    float beforeAlpha = saturate(before.a);
    float4 after = lerp(float4(before.rgb * beforeAlpha, beforeAlpha), SourceColor(pixel), weight);
    output[pixel] = float4(after.a > 0.0 ? after.rgb / after.a : 0.0, after.a);
}

float Luminance(float3 color)
{
    return dot(color, float3(0.2126, 0.7152, 0.0722));
}

[RootSignature(KERNEL_ROOT_SIGNATURE)]
[numthreads(8, 8, 1)]
void ApplyMaskMain(uint3 id : SV_DispatchThreadID)
{
    uint2 pixel;
    if (!Pixel(id, pixel))
    {
        return;
    }
    Texture2D<float> original = ResourceDescriptorHeap[OriginalSlot];
    RWTexture2D<float> output = ResourceDescriptorHeap[OutputSlot];
    float before = original.Load(int3(pixel, 0));
    float weight = Weight(pixel);
    float4 source = SourceColor(pixel);
    float value = source.a > 0.0 ? saturate(Luminance(source.rgb / source.a)) : 0.0;
    output[pixel] = weight <= 0.0 ? before : lerp(before, value, weight);
}
