// Composites one layer onto the composite below it. Straight alpha in and out, linear colour.
// Over (pixel and generator layers): W3C compositing with the separable blend modes.
// Replace (shader layers, like adjustment layers): lerp(below, blend(below, effect), opacity), alpha included.
// A layer mask multiplies the opacity per pixel in both cases.

cbuffer Blend : register(b0)
{
    uint BelowSlot;   // SRV slot, unused when HasBelow == 0
    uint LayerSlot;   // SRV slot
    uint OutputSlot;  // UAV slot
    uint Mode;
    float Opacity;
    uint Replace;
    uint HasBelow;
    uint HasMask;
    uint2 Size;
    uint MaskSlot;    // R16_UNORM layer mask SRV slot, when HasMask != 0
    uint OriginX;     // the tile this dispatch covers
    uint OriginY;
    uint TileWidth;
    uint TileHeight;
};

float3 BlendColor(float3 below, float3 layer)
{
    switch (Mode)
    {
        case 1: return below * layer;                                   // Multiply
        case 2: return below + layer - below * layer;                   // Screen
        case 3: return select(below <= 0.5, 2.0 * below * layer,         // Overlay
                              1.0 - 2.0 * (1.0 - below) * (1.0 - layer));
        case 4: return min(below, layer);                               // Darken
        case 5: return max(below, layer);                               // Lighten
        case 6: return below + layer;                                   // Add
        case 7: return below - layer;                                   // Subtract
        case 8: return abs(below - layer);                              // Difference
        default: return layer;                                          // Normal
    }
}

[RootSignature(KERNEL_ROOT_SIGNATURE)]
[numthreads(8, 8, 1)]
void BlendMain(uint3 threadId : SV_DispatchThreadID)
{
    uint3 id = uint3(uint2(OriginX, OriginY) + threadId.xy, 0);
    if (any(threadId.xy >= uint2(TileWidth, TileHeight)) || any(id.xy >= Size))
    {
        return;
    }
    Texture2D<float4> layerTexture = ResourceDescriptorHeap[LayerSlot];
    RWTexture2D<float4> output = ResourceDescriptorHeap[OutputSlot];
    float4 below = 0.0;
    if (HasBelow != 0)
    {
        Texture2D<float4> belowTexture = ResourceDescriptorHeap[BelowSlot];
        below = belowTexture.Load(int3(id.xy, 0));
    }
    float4 layer = layerTexture.Load(int3(id.xy, 0));
    // The layer mask scales the opacity per pixel
    float opacity = Opacity;
    if (HasMask != 0)
    {
        Texture2D<float> mask = ResourceDescriptorHeap[MaskSlot];
        opacity *= mask.Load(int3(id.xy, 0));
    }
    if (Replace != 0)
    {
        float4 blended = float4(BlendColor(below.rgb, layer.rgb), layer.a);
        output[id.xy] = lerp(below, blended, opacity);
        return;
    }
    float layerAlpha = saturate(layer.a) * opacity;
    float belowAlpha = saturate(below.a);
    float3 mixed = (1.0 - belowAlpha) * layer.rgb + belowAlpha * BlendColor(below.rgb, layer.rgb);
    float alpha = layerAlpha + belowAlpha * (1.0 - layerAlpha);
    float3 premultiplied = layerAlpha * mixed + (1.0 - layerAlpha) * belowAlpha * below.rgb;
    output[id.xy] = float4(alpha > 0.0 ? premultiplied / alpha : 0.0, alpha);
}
