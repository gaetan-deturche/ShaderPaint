// Decodes a block-compressed texture: one Load per pixel into an RGBA16F target (the hardware decoder does the
// work; sRGB views return linear values).

cbuffer Decode : register(b0)
{
    uint SourceSlot; // SRV in the BC format
    uint TargetSlot; // UAV, RGBA16F
    uint Width;
    uint Height;
};

[RootSignature(KERNEL_ROOT_SIGNATURE)]
[numthreads(8, 8, 1)]
void DecodeMain(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= Width || id.y >= Height)
    {
        return;
    }
    Texture2D<float4> source = ResourceDescriptorHeap[SourceSlot];
    RWTexture2D<float4> target = ResourceDescriptorHeap[TargetSlot];
    target[id.xy] = source.Load(int3(id.xy, 0));
}
