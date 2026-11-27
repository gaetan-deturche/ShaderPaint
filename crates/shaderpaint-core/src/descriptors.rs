use std::cell::{Cell, RefCell};

use anyhow::{Context, Result, anyhow};
use windows::Win32::Graphics::Direct3D12::*;

/// A descriptor heap handing out single slots (free list). Freeing is immediate: callers retire slots through
/// `Gpu::retire_descriptor` while the GPU may still read them. In a shader-visible CBV/SRV/UAV heap every slot not
/// in use holds a null SRV, so a stray index reads zeros instead of a released resource.
pub struct DescriptorHeap {
    device: ID3D12Device,
    heap: ID3D12DescriptorHeap,
    nulls: bool,
    increment: u32,
    capacity: u32,
    shader_visible: bool,
    next: Cell<u32>,
    free: RefCell<Vec<u32>>,
}

impl DescriptorHeap {
    pub fn new(
        device: &ID3D12Device,
        kind: D3D12_DESCRIPTOR_HEAP_TYPE,
        capacity: u32,
        shader_visible: bool,
    ) -> Result<DescriptorHeap> {
        let description: D3D12_DESCRIPTOR_HEAP_DESC = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: kind,
            NumDescriptors: capacity,
            Flags: if shader_visible {
                D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE
            } else {
                D3D12_DESCRIPTOR_HEAP_FLAG_NONE
            },
            NodeMask: 0,
        };
        let heap: ID3D12DescriptorHeap =
            unsafe { device.CreateDescriptorHeap(&description) }.context("descriptor heap")?;
        let increment: u32 = unsafe { device.GetDescriptorHandleIncrementSize(kind) };
        let nulls: bool = shader_visible && kind == D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let descriptors: DescriptorHeap = DescriptorHeap {
            device: device.clone(),
            heap,
            nulls,
            increment,
            capacity,
            shader_visible,
            next: Cell::new(0),
            free: RefCell::new(Vec::new()),
        };
        for slot in 0..capacity {
            descriptors.write_null(slot);
        }
        Ok(descriptors)
    }

    fn write_null(&self, slot: u32) {
        if !self.nulls {
            return;
        }
        let description: D3D12_SHADER_RESOURCE_VIEW_DESC = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            },
        };
        unsafe { self.device.CreateShaderResourceView(None, Some(&description), self.cpu(slot)) };
    }

    pub fn heap(&self) -> &ID3D12DescriptorHeap {
        &self.heap
    }

    pub fn allocate(&self) -> Result<u32> {
        if let Some(slot) = self.free.borrow_mut().pop() {
            return Ok(slot);
        }
        let slot: u32 = self.next.get();
        if slot >= self.capacity {
            return Err(anyhow!("descriptor heap full ({} slots)", self.capacity));
        }
        self.next.set(slot + 1);
        Ok(slot)
    }

    pub fn free(&self, slot: u32) {
        self.write_null(slot);
        self.free.borrow_mut().push(slot);
    }

    pub fn cpu(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let start: D3D12_CPU_DESCRIPTOR_HANDLE = unsafe { self.heap.GetCPUDescriptorHandleForHeapStart() };
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + (slot * self.increment) as usize }
    }

    pub fn gpu(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        debug_assert!(self.shader_visible);
        let start: D3D12_GPU_DESCRIPTOR_HANDLE = unsafe { self.heap.GetGPUDescriptorHandleForHeapStart() };
        D3D12_GPU_DESCRIPTOR_HANDLE { ptr: start.ptr + (slot * self.increment) as u64 }
    }
}
