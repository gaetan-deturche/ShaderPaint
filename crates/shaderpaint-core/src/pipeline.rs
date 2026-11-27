use std::ffi::c_void;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{FALSE, TRUE};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::dxc;
use crate::gpu::Gpu;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Blend {
    Opaque,
    /// egui's: premultiplied colour, `1 - dst alpha` for alpha.
    PremultipliedAlpha,
}

/// A vertex + pixel shader pipeline drawing triangles into one render target, no depth. The root signature comes
/// from the vertex shader's `[RootSignature(...)]` attribute.
pub struct GraphicsPipeline {
    pub root_signature: ID3D12RootSignature,
    pub state: ID3D12PipelineState,
}

fn bytecode(code: &[u8]) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr() as *const c_void, BytecodeLength: code.len() }
}

impl GraphicsPipeline {
    pub fn new(
        gpu: &Gpu,
        hlsl: &str,
        vertex_entry: &str,
        pixel_entry: &str,
        input_layout: &[D3D12_INPUT_ELEMENT_DESC],
        target_format: DXGI_FORMAT,
        blend: Blend,
    ) -> Result<GraphicsPipeline> {
        let vertex_shader: Vec<u8> = dxc::compile(hlsl, vertex_entry, "vs_6_0")?;
        let pixel_shader: Vec<u8> = dxc::compile(hlsl, pixel_entry, "ps_6_0")?;
        let root_signature: ID3D12RootSignature =
            unsafe { gpu.device.CreateRootSignature(0, &vertex_shader) }.context("root signature")?;

        let mut render_target: D3D12_RENDER_TARGET_BLEND_DESC = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: FALSE,
            LogicOpEnable: FALSE,
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_ZERO,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_ZERO,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        if blend == Blend::PremultipliedAlpha {
            render_target.BlendEnable = TRUE;
            render_target.DestBlend = D3D12_BLEND_INV_SRC_ALPHA;
            render_target.SrcBlendAlpha = D3D12_BLEND_INV_DEST_ALPHA;
            render_target.DestBlendAlpha = D3D12_BLEND_ONE;
        }
        let mut render_target_formats: [DXGI_FORMAT; 8] = [DXGI_FORMAT_UNKNOWN; 8];
        render_target_formats[0] = target_format;
        let description: D3D12_GRAPHICS_PIPELINE_STATE_DESC = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: unsafe { std::mem::transmute_copy(&root_signature) },
            VS: bytecode(&vertex_shader),
            PS: bytecode(&pixel_shader),
            BlendState: D3D12_BLEND_DESC {
                AlphaToCoverageEnable: FALSE,
                IndependentBlendEnable: FALSE,
                RenderTarget: [render_target; 8],
            },
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: TRUE,
                ..Default::default()
            },
            DepthStencilState: D3D12_DEPTH_STENCIL_DESC::default(),
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: if input_layout.is_empty() { std::ptr::null() } else { input_layout.as_ptr() },
                NumElements: input_layout.len() as u32,
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            RTVFormats: render_target_formats,
            DSVFormat: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let state: ID3D12PipelineState =
            unsafe { gpu.device.CreateGraphicsPipelineState(&description) }.context("graphics pipeline")?;
        Ok(GraphicsPipeline { root_signature, state })
    }
}
