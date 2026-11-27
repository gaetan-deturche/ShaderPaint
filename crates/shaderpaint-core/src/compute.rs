//! Compute kernels: SM 6.6, textures reached through `ResourceDescriptorHeap[slot]`, two root CBVs.

use std::ffi::c_void;

use anyhow::{Context, Result, anyhow};
use windows::Win32::Graphics::Direct3D12::*;

use crate::dxc;
use crate::gpu::{Gpu, transition};
use crate::texture::{SHADER_RESOURCE_STATE, Texture};

/// The root signature every ShaderPaint kernel uses (`[RootSignature(KERNEL_ROOT_SIGNATURE)]`): b0 and b1 are
/// root CBVs, s0 is linear/clamp and s1 point/clamp.
pub const KERNEL_ROOT_SIGNATURE: &str = "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), CBV(b0), CBV(b1), \
StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP, \
addressW=TEXTURE_ADDRESS_CLAMP), \
StaticSampler(s1, filter=FILTER_MIN_MAG_MIP_POINT, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP, \
addressW=TEXTURE_ADDRESS_CLAMP)";

pub const KERNEL_TARGET: &str = "cs_6_6";
pub const GROUP_SIZE: u32 = 8;

pub struct Kernel {
    pub root_signature: ID3D12RootSignature,
    pub pipeline: ID3D12PipelineState,
}

/// Constant buffer data rounded up to D3D12's 256-byte CBV alignment.
fn aligned(bytes: usize) -> usize {
    bytes.max(1).div_ceil(256) * 256
}

impl Kernel {
    /// A kernel from signed DXIL carrying its root signature.
    pub fn from_dxil(gpu: &Gpu, dxil: &[u8]) -> Result<Kernel> {
        let root_signature: ID3D12RootSignature =
            unsafe { gpu.device.CreateRootSignature(0, dxil) }.context("kernel root signature")?;
        let description: D3D12_COMPUTE_PIPELINE_STATE_DESC = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: unsafe { std::mem::transmute_copy(&root_signature) },
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: dxil.as_ptr() as *const c_void, BytecodeLength: dxil.len() },
            NodeMask: 0,
            CachedPSO: D3D12_CACHED_PIPELINE_STATE::default(),
            Flags: D3D12_PIPELINE_STATE_FLAG_NONE,
        };
        let pipeline: ID3D12PipelineState =
            unsafe { gpu.device.CreateComputePipelineState(&description) }.context("kernel pipeline")?;
        Ok(Kernel { root_signature, pipeline })
    }

    /// Releases the kernel once the frames that may use it have run.
    pub fn retire(self, gpu: &Gpu) {
        gpu.retire_object(&self.pipeline);
        gpu.retire_object(&self.root_signature);
    }

    pub fn compile(gpu: &Gpu, hlsl: &str, entry_point: &str) -> Result<Kernel> {
        let dxil: Vec<u8> = dxc::compile(hlsl, entry_point, KERNEL_TARGET)?;
        Kernel::from_dxil(gpu, &dxil)
    }

    /// Records a dispatch covering `output` (one thread per pixel) with `b0` / `b1` as constant buffers. The
    /// output goes to UAV state for the dispatch and back to `SHADER_RESOURCE_STATE` after it, so later
    /// dispatches in the same list can read it.
    pub fn record(
        &self,
        gpu: &Gpu,
        list: &ID3D12GraphicsCommandList,
        output: &Texture,
        b0: &[u8],
        b1: &[u8],
    ) -> Result<()> {
        self.record_size(gpu, list, output, [output.width, output.height], b0, b1)
    }

    /// `record` with one thread per pixel of a `size` rectangle (the kernel offsets it itself).
    pub fn record_size(
        &self,
        gpu: &Gpu,
        list: &ID3D12GraphicsCommandList,
        output: &Texture,
        size: [u32; 2],
        b0: &[u8],
        b1: &[u8],
    ) -> Result<()> {
        output.uav.ok_or_else(|| anyhow!("kernel output has no UAV"))?;
        let b1_offset: usize = aligned(b0.len());
        let constants: ID3D12Resource = gpu.create_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            (b1_offset + aligned(b1.len())) as u64,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )?;
        unsafe {
            let mut mapped: *mut c_void = std::ptr::null_mut();
            constants.Map(0, None, Some(&mut mapped)).context("map constants")?;
            std::ptr::copy_nonoverlapping(b0.as_ptr(), mapped as *mut u8, b0.len());
            std::ptr::copy_nonoverlapping(b1.as_ptr(), (mapped as *mut u8).add(b1_offset), b1.len());
            constants.Unmap(0, None);
            let address: u64 = constants.GetGPUVirtualAddress();
            list.SetDescriptorHeaps(&[Some(gpu.descriptors.heap().clone())]);
            list.SetComputeRootSignature(&self.root_signature);
            list.SetPipelineState(&self.pipeline);
            list.SetComputeRootConstantBufferView(0, address);
            list.SetComputeRootConstantBufferView(1, address + b1_offset as u64);
            list.ResourceBarrier(&[transition(
                &output.resource,
                SHADER_RESOURCE_STATE,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
            list.Dispatch(size[0].div_ceil(GROUP_SIZE), size[1].div_ceil(GROUP_SIZE), 1);
            list.ResourceBarrier(&[transition(
                &output.resource,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                SHADER_RESOURCE_STATE,
            )]);
        }
        gpu.retire_resource(constants);
        Ok(())
    }
}

/// Packs 32-bit words into constant buffer bytes.
pub fn words_to_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word: &u32| word.to_le_bytes()).collect()
}
