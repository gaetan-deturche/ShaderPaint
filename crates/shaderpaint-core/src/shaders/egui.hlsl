// egui meshes: premultiplied sRGB-encoded colours, blended in gamma space (what egui expects)

#define ROOT_SIGNATURE \
    "RootFlags(ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT), " \
    "RootConstants(num32BitConstants=3, b0), " \
    "DescriptorTable(SRV(t0), visibility=SHADER_VISIBILITY_PIXEL), " \
    "StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP, visibility=SHADER_VISIBILITY_PIXEL), " \
    "StaticSampler(s1, filter=FILTER_MIN_LINEAR_MAG_MIP_POINT, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP, visibility=SHADER_VISIBILITY_PIXEL), " \
    "StaticSampler(s2, filter=FILTER_MIN_POINT_MAG_LINEAR_MIP_POINT, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP, visibility=SHADER_VISIBILITY_PIXEL), " \
    "StaticSampler(s3, filter=FILTER_MIN_MAG_MIP_POINT, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP, visibility=SHADER_VISIBILITY_PIXEL)"

cbuffer Constants : register(b0)
{
    float2 ScreenSizePoints;
    // bit 0: nearest magnification, bit 1: nearest minification
    uint SamplerIndex;
};

Texture2D<float4> Image : register(t0);
SamplerState LinearSampler : register(s0);
SamplerState NearestMagnifySampler : register(s1);
SamplerState NearestMinifySampler : register(s2);
SamplerState NearestSampler : register(s3);

struct VertexOutput
{
    float4 position : SV_Position;
    float2 uv : TEXCOORD;
    float4 color : COLOR;
};

[RootSignature(ROOT_SIGNATURE)]
VertexOutput VSMain(float2 position : POSITION, float2 uv : TEXCOORD, float4 color : COLOR)
{
    VertexOutput output;
    output.position = float4(position.x / ScreenSizePoints.x * 2.0 - 1.0, 1.0 - position.y / ScreenSizePoints.y * 2.0, 0.0, 1.0);
    output.uv = uv;
    output.color = color;
    return output;
}

[RootSignature(ROOT_SIGNATURE)]
float4 PSMain(VertexOutput input) : SV_Target
{
    float4 texel;
    switch (SamplerIndex)
    {
        case 1: texel = Image.Sample(NearestMagnifySampler, input.uv); break;
        case 2: texel = Image.Sample(NearestMinifySampler, input.uv); break;
        case 3: texel = Image.Sample(NearestSampler, input.uv); break;
        default: texel = Image.Sample(LinearSampler, input.uv); break;
    }
    return input.color * texel;
}
