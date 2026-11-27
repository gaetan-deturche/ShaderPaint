//! Flip-model swapchain with one command allocator per back buffer.

use std::ffi::c_void;

use anyhow::{Context, Result};
use shaderpaint_core::descriptors::DescriptorHeap;
use shaderpaint_core::gpu::{Gpu, transition};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

pub const FRAME_COUNT: usize = 2;
/// Holds sRGB-encoded values: egui blends in gamma space and the canvas shader encodes itself.
pub const BACK_BUFFER_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;
const CLEAR_COLOR: [f32; 4] = [0.1, 0.1, 0.1, 1.0];

pub struct Swapchain {
    swapchain: IDXGISwapChain3,
    rtv_heap: DescriptorHeap,
    buffers: Vec<ID3D12Resource>,
    allocators: Vec<ID3D12CommandAllocator>,
    list: ID3D12GraphicsCommandList,
    /// The fence value each back buffer's last frame signalled.
    fence_values: [u64; FRAME_COUNT],
    pub size: [u32; 2],
}

/// A frame being recorded.
pub struct Frame {
    pub slot: usize,
    pub rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
}

impl Swapchain {
    pub fn new(gpu: &Gpu, window: HWND, size: [u32; 2]) -> Result<Swapchain> {
        let description: DXGI_SWAP_CHAIN_DESC1 = DXGI_SWAP_CHAIN_DESC1 {
            Width: size[0].max(1),
            Height: size[1].max(1),
            Format: BACK_BUFFER_FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: FRAME_COUNT as u32,
            Scaling: DXGI_SCALING_NONE,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_UNSPECIFIED,
            Flags: 0,
            ..Default::default()
        };
        let swapchain: IDXGISwapChain3 = unsafe {
            let swapchain: IDXGISwapChain1 = gpu
                .factory
                .CreateSwapChainForHwnd(&gpu.queue, window, &description, None, None)
                .context("swapchain")?;
            // The app handles Alt+Enter itself (it doesn't)
            gpu.factory.MakeWindowAssociation(window, DXGI_MWA_NO_ALT_ENTER)?;
            swapchain.cast()?
        };
        let rtv_heap: DescriptorHeap =
            DescriptorHeap::new(&gpu.device, D3D12_DESCRIPTOR_HEAP_TYPE_RTV, FRAME_COUNT as u32, false)?;
        // Slots 0..FRAME_COUNT, one per back buffer
        for _ in 0..FRAME_COUNT {
            rtv_heap.allocate()?;
        }
        let allocators: Vec<ID3D12CommandAllocator> = (0..FRAME_COUNT)
            .map(|_| unsafe { gpu.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) })
            .collect::<windows::core::Result<_>>()?;
        let list: ID3D12GraphicsCommandList =
            unsafe { gpu.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocators[0], None) }?;
        unsafe { list.Close() }?;
        let mut swapchain: Swapchain = Swapchain {
            swapchain,
            rtv_heap,
            buffers: Vec::new(),
            allocators,
            list,
            fence_values: [0; FRAME_COUNT],
            size: [description.Width, description.Height],
        };
        swapchain.create_views(gpu)?;
        Ok(swapchain)
    }

    fn create_views(&mut self, gpu: &Gpu) -> Result<()> {
        self.buffers.clear();
        for slot in 0..FRAME_COUNT {
            let buffer: ID3D12Resource = unsafe { self.swapchain.GetBuffer(slot as u32) }?;
            unsafe { gpu.device.CreateRenderTargetView(&buffer, None, self.rtv_heap.cpu(slot as u32)) };
            self.buffers.push(buffer);
        }
        Ok(())
    }

    pub fn resize(&mut self, gpu: &Gpu, size: [u32; 2]) -> Result<()> {
        let size: [u32; 2] = [size[0].max(1), size[1].max(1)];
        if size == self.size {
            return Ok(());
        }
        gpu.wait_idle()?;
        self.buffers.clear();
        unsafe {
            self.swapchain
                .ResizeBuffers(FRAME_COUNT as u32, size[0], size[1], BACK_BUFFER_FORMAT, DXGI_SWAP_CHAIN_FLAG(0))
                .context("resize swapchain")?
        };
        self.size = size;
        self.create_views(gpu)
    }

    pub fn list(&self) -> &ID3D12GraphicsCommandList {
        &self.list
    }

    /// Waits until the next back buffer's previous frame has run, opens the command list and clears the target.
    pub fn begin(&mut self, gpu: &Gpu) -> Result<Frame> {
        let slot: usize = unsafe { self.swapchain.GetCurrentBackBufferIndex() } as usize;
        gpu.wait(self.fence_values[slot])?;
        gpu.collect_garbage();
        let rtv: D3D12_CPU_DESCRIPTOR_HANDLE = self.rtv_heap.cpu(slot as u32);
        unsafe {
            self.allocators[slot].Reset()?;
            self.list.Reset(&self.allocators[slot], None)?;
            self.list.ResourceBarrier(&[transition(
                &self.buffers[slot],
                D3D12_RESOURCE_STATE_PRESENT,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
            )]);
            self.list.ClearRenderTargetView(rtv, &CLEAR_COLOR, None);
        }
        Ok(Frame { slot, rtv })
    }

    /// Submits and presents the frame. With `capture`, also returns the back buffer's RGBA8 pixels.
    pub fn end(&mut self, gpu: &Gpu, frame: Frame, capture: bool) -> Result<Option<Vec<u8>>> {
        let buffer: &ID3D12Resource = &self.buffers[frame.slot];
        let width: u32 = self.size[0];
        let height: u32 = self.size[1];
        let row_pitch: u32 =
            (width * 4).div_ceil(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT) * D3D12_TEXTURE_DATA_PITCH_ALIGNMENT;
        let readback: Option<ID3D12Resource> = if capture {
            Some(gpu.create_buffer(
                D3D12_HEAP_TYPE_READBACK,
                (row_pitch * height) as u64,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )?)
        } else {
            None
        };
        unsafe {
            if let Some(readback) = &readback {
                self.list.ResourceBarrier(&[transition(
                    buffer,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                let source: D3D12_TEXTURE_COPY_LOCATION = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(buffer),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let destination: D3D12_TEXTURE_COPY_LOCATION = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(readback),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: BACK_BUFFER_FORMAT,
                                Width: width,
                                Height: height,
                                Depth: 1,
                                RowPitch: row_pitch,
                            },
                        },
                    },
                };
                self.list.CopyTextureRegion(&destination, 0, 0, 0, &source, None);
                self.list.ResourceBarrier(&[transition(
                    buffer,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_PRESENT,
                )]);
            } else {
                self.list.ResourceBarrier(&[transition(
                    buffer,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_PRESENT,
                )]);
            }
        }
        gpu.execute(&self.list, "frame")?;
        // DXGI_STATUS_OCCLUDED (minimised, hidden desktop) is a success code: nothing to do
        unsafe { self.swapchain.Present(1, DXGI_PRESENT(0)) }.ok().context("present")?;
        self.fence_values[frame.slot] = gpu.signal_frame()?;
        let Some(readback) = readback else {
            return Ok(None);
        };
        gpu.wait(self.fence_values[frame.slot])?;
        let mut pixels: Vec<u8> = vec![0; (width * height * 4) as usize];
        unsafe {
            let mut mapped: *mut c_void = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut mapped))?;
            for row in 0..height as usize {
                std::ptr::copy_nonoverlapping(
                    (mapped as *const u8).add(row * row_pitch as usize),
                    pixels.as_mut_ptr().add(row * width as usize * 4),
                    width as usize * 4,
                );
            }
            readback.Unmap(0, None);
        }
        Ok(Some(pixels))
    }
}
