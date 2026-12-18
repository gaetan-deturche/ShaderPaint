// The document on screen: linear RGBA16F × exposure, over a checkerboard, sRGB-encoded for the UNORM back buffer.
// Point sampling (Load) when zoomed in, bilinear when zoomed out. Marching ants where the selection (t1) crosses
// 50%; the mask view shows a mask (read as grey) without exposure. The channel filter (view only): one channel shown
// = grey and opaque (alpha unencoded), colour channels off = 0, alpha off = opaque (no checkerboard), none = all.

#define ROOT_SIGNATURE \
    "RootConstants(num32BitConstants=9, b0), " \
    "DescriptorTable(SRV(t0), visibility=SHADER_VISIBILITY_PIXEL), " \
    "DescriptorTable(SRV(t1), visibility=SHADER_VISIBILITY_PIXEL), " \
    "StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP, visibility=SHADER_VISIBILITY_PIXEL)"

cbuffer Constants : register(b0)
{
    // Render-target pixel position of the image's top-left corner
    float2 ImageOrigin;
    // Render-target pixels per image pixel
    float Zoom;
    // 2^EV
    float ExposureScale;
    uint2 ImageSize;
    // bit 0: draw the selection's edge, bit 1: mask view
    uint Flags;
    // Seconds, for the ants' march
    float Time;
    // Channels shown: bit 0 R, 1 G, 2 B, 3 A
    uint Channels;
};

Texture2D<float4> Image : register(t0);
Texture2D<float> Selection : register(t1);
SamplerState LinearSampler : register(s0);

[RootSignature(ROOT_SIGNATURE)]
float4 VSMain(uint vertexId : SV_VertexID) : SV_Position
{
    // One triangle covering the viewport (the callback rect); the scissor and the pixel shader trim it
    float2 corner = float2((vertexId << 1) & 2, vertexId & 2);
    return float4(corner * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float3 LinearToSrgb(float3 linearColor)
{
    float3 low = linearColor * 12.92;
    float3 high = 1.055 * pow(linearColor, 1.0 / 2.4) - 0.055;
    return select(linearColor <= 0.0031308, low, high);
}

bool Selected(float2 screen)
{
    // Outside the image counts as unselected, so a full selection shows its edge on the image border
    float2 texel = (screen - ImageOrigin) / Zoom;
    if (any(texel < 0.0) || any(texel >= float2(ImageSize)))
    {
        return false;
    }
    return Selection.Load(int3(int2(texel), 0)) >= 0.5;
}

// Whether the selection's 50% contour passes between this screen pixel and a neighbour
bool IsSelectionEdge(float2 screen)
{
    bool inside = Selected(screen);
    return inside != Selected(screen + float2(1.0, 0.0)) || inside != Selected(screen + float2(0.0, 1.0))
        || inside != Selected(screen - float2(1.0, 0.0)) || inside != Selected(screen - float2(0.0, 1.0));
}

[RootSignature(ROOT_SIGNATURE)]
float4 PSMain(float4 position : SV_Position) : SV_Target
{
    float2 texel = (position.xy - ImageOrigin) / Zoom;
    if (any(texel < 0.0) || any(texel >= float2(ImageSize)))
    {
        discard;
    }
    if ((Flags & 1) != 0 && IsSelectionEdge(position.xy))
    {
        // Dashes 4 screen pixels long, marching along the diagonal
        float phase = frac((position.x + position.y) / 8.0 - Time * 2.0);
        return phase < 0.5 ? float4(1.0, 1.0, 1.0, 1.0) : float4(0.0, 0.0, 0.0, 1.0);
    }
    float4 color = Zoom >= 1.0
        ? Image.Load(int3(int2(floor(texel)), 0))
        : Image.SampleLevel(LinearSampler, texel / float2(ImageSize), 0.0);
    if (any(isnan(color)))
    {
        return float4(1.0, 0.0, 1.0, 1.0);
    }
    if ((Flags & 2) != 0)
    {
        return float4(LinearToSrgb(saturate(color.rgb)), 1.0);
    }
    uint channels = Channels == 0 ? 15 : Channels;
    if (channels == 8)
    {
        // Alpha is coverage, not light: 0.5 shows as half grey, unencoded
        return float4(saturate(color.aaa), 1.0);
    }
    if (countbits(channels) == 1)
    {
        float value = channels == 1 ? color.r : channels == 2 ? color.g : color.b;
        return float4(LinearToSrgb(saturate(value.xxx * ExposureScale)), 1.0);
    }
    // select, not a multiply: inf * 0 would be NaN
    color.rgb = select(bool3((channels & 1) != 0, (channels & 2) != 0, (channels & 4) != 0), color.rgb, 0.0);
    if ((channels & 8) == 0)
    {
        color.a = 1.0;
    }
    uint2 cell = uint2(position.xy) / 8;
    float checker = ((cell.x + cell.y) & 1) != 0 ? 0.20 : 0.10;
    float alpha = saturate(color.a);
    float3 shown = color.rgb * ExposureScale * alpha + checker * (1.0 - alpha);
    return float4(LinearToSrgb(saturate(shown)), 1.0);
}
