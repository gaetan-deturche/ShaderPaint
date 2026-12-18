//! The D3D12 device, its direct queue, the shader-visible descriptor heap and deferred release. Work goes in as
//! named submissions (`submit`); waits time out and report a lost device (`DeviceLost`) with the submission that
//! was running, from DRED or from the fence.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HSTRING, Interface, PCWSTR};

use crate::descriptors::DescriptorHeap;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AdapterKind {
    /// The first hardware adapter that supports D3D12.
    Hardware,
    /// The software rasterizer that ships with Windows (headless tests).
    Warp,
}

/// Something the GPU may still be reading: released once the frame that last used it has completed.
enum Retired {
    // Held, never read: dropping it releases the resource
    Resource(#[allow(dead_code)] ID3D12Resource),
    /// A pipeline, a root signature: anything a recorded list may still use.
    Object(#[allow(dead_code)] windows::core::IUnknown),
    Descriptor(u32),
}

pub struct Gpu {
    pub factory: IDXGIFactory4,
    pub device: ID3D12Device,
    pub queue: ID3D12CommandQueue,
    pub adapter_name: String,
    /// Shader-visible CBV/SRV/UAV heap shared by every pass: one heap bound per command list.
    pub descriptors: DescriptorHeap,
    fence: ID3D12Fence,
    fence_value: Cell<u64>,
    /// Signalled by `wait`'s fence (waits time out).
    event: HANDLE,
    /// Command lists with their allocators, reused once the GPU has passed their fence.
    recorders: RefCell<Vec<Recorder>>,
    /// Submissions the GPU may not have finished: (fence value, label). The oldest one is what was running.
    in_flight: RefCell<VecDeque<(u64, String)>>,
    /// The fence's last value before any device removal (removal makes it read u64::MAX).
    last_completed: Cell<u64>,
    /// `simulate_loss`'s fence value at the moment of the loss (what was running then is the culprit).
    simulated_at: Cell<Option<u64>>,
    /// Retired since the last `signal_frame`: the frame being recorded may still use them.
    pending: RefCell<Vec<Retired>>,
    /// Retired objects tagged with the fence value after which the GPU no longer uses them.
    retired: RefCell<Vec<(u64, Retired)>>,
    pub kind: AdapterKind,
}

struct Recorder {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: u64,
}

/// How long a fence wait may take before the GPU counts as hung (Windows' TDR is 2 s per submission).
pub const WAIT_TIMEOUT_MS: u32 = 10_000;

/// The device was removed (a hang, a fault, a driver reset) or a wait timed out.
#[derive(Clone, PartialEq, Debug)]
pub struct DeviceLost {
    /// `GetDeviceRemovedReason`, or the timeout.
    pub reason: String,
    /// The label of the submission that was running.
    pub culprit: Option<String>,
    /// DRED: unfinished command lists, page fault.
    pub details: String,
}

impl std::fmt::Display for DeviceLost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "GPU device lost: {}", self.reason)?;
        if let Some(culprit) = &self.culprit {
            write!(formatter, " while running {culprit}")?;
        }
        Ok(())
    }
}

impl std::error::Error for DeviceLost {}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}

/// DRED records every command list's progress and page faults, for `DeviceLost`. Process-wide, before devices.
fn enable_dred() {
    unsafe {
        let mut settings: Option<ID3D12DeviceRemovedExtendedDataSettings1> = None;
        if D3D12GetDebugInterface(&mut settings).is_ok()
            && let Some(settings) = settings
        {
            settings.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
            settings.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
            settings.SetBreadcrumbContextEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
        }
    }
}

fn wide_string(text: PCWSTR) -> Option<String> {
    (!text.is_null()).then(|| unsafe { text.to_string() }.unwrap_or_default())
}

/// WARP (d3d10warp 10.0.26100) crashes in `ExecuteCommandLists` when lists that run pipelines for the first time
/// (its shader JIT) execute on two WARP devices at once, so WARP submissions are serialised process-wide.
static WARP_SUBMIT: Mutex<()> = Mutex::new(());

pub const SHADER_VISIBLE_DESCRIPTORS: u32 = 4096;

/// A transition barrier that borrows `resource` (no AddRef, and the ManuallyDrop field never releases it).
pub fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// Bytes per pixel of the formats ShaderPaint uploads or reads back.
pub fn bytes_per_pixel(format: DXGI_FORMAT) -> Result<u32> {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB | DXGI_FORMAT_B8G8R8A8_UNORM => Ok(4),
        DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R16G16B16A16_UNORM => Ok(8),
        DXGI_FORMAT_R32G32B32A32_FLOAT => Ok(16),
        DXGI_FORMAT_R16_UNORM | DXGI_FORMAT_R16_FLOAT => Ok(2),
        DXGI_FORMAT_R32_FLOAT => Ok(4),
        _ => Err(anyhow!("no pixel size for format {format:?}")),
    }
}

/// Bytes per 4×4 block of a block-compressed (BC) format.
pub fn block_bytes(format: DXGI_FORMAT) -> Option<u32> {
    match format {
        DXGI_FORMAT_BC1_UNORM | DXGI_FORMAT_BC1_UNORM_SRGB | DXGI_FORMAT_BC4_UNORM | DXGI_FORMAT_BC4_SNORM => Some(8),
        DXGI_FORMAT_BC2_UNORM
        | DXGI_FORMAT_BC2_UNORM_SRGB
        | DXGI_FORMAT_BC3_UNORM
        | DXGI_FORMAT_BC3_UNORM_SRGB
        | DXGI_FORMAT_BC5_UNORM
        | DXGI_FORMAT_BC5_SNORM
        | DXGI_FORMAT_BC6H_UF16
        | DXGI_FORMAT_BC6H_SF16
        | DXGI_FORMAT_BC7_UNORM
        | DXGI_FORMAT_BC7_UNORM_SRGB => Some(16),
        _ => None,
    }
}

const ROW_PITCH_ALIGNMENT: u32 = D3D12_TEXTURE_DATA_PITCH_ALIGNMENT;

fn aligned_row_pitch(row_bytes: u32) -> u32 {
    row_bytes.div_ceil(ROW_PITCH_ALIGNMENT) * ROW_PITCH_ALIGNMENT
}

impl Gpu {
    pub fn new(kind: AdapterKind) -> Result<Gpu> {
        unsafe {
            let debug: bool = std::env::var_os("SHADERPAINT_D3D12_DEBUG").is_some();
            if debug {
                let mut debug_interface: Option<ID3D12Debug> = None;
                if D3D12GetDebugInterface(&mut debug_interface).is_ok()
                    && let Some(debug_interface) = debug_interface
                {
                    debug_interface.EnableDebugLayer();
                }
            }
            enable_dred();
            let flags: DXGI_CREATE_FACTORY_FLAGS =
                if debug { DXGI_CREATE_FACTORY_DEBUG } else { DXGI_CREATE_FACTORY_FLAGS(0) };
            let factory: IDXGIFactory4 = CreateDXGIFactory2(flags).context("DXGI factory")?;
            let (adapter, device): (IDXGIAdapter1, ID3D12Device) = match kind {
                AdapterKind::Warp => {
                    let adapter: IDXGIAdapter1 = factory.EnumWarpAdapter().context("WARP adapter")?;
                    let device: ID3D12Device = create_device(&adapter)?;
                    (adapter, device)
                }
                AdapterKind::Hardware => first_hardware_device(&factory)?,
            };
            let description: DXGI_ADAPTER_DESC1 = adapter.GetDesc1()?;
            let name_length: usize =
                description.Description.iter().position(|&character| character == 0).unwrap_or(128);
            let adapter_name: String = String::from_utf16_lossy(&description.Description[..name_length]);

            let queue_description: D3D12_COMMAND_QUEUE_DESC =
                D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&queue_description).context("command queue")?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).context("fence")?;
            let event: HANDLE = CreateEventW(None, false, false, None).context("fence event")?;
            let descriptors: DescriptorHeap =
                DescriptorHeap::new(&device, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, SHADER_VISIBLE_DESCRIPTORS, true)?;
            Ok(Gpu {
                factory,
                device,
                queue,
                adapter_name,
                descriptors,
                fence,
                fence_value: Cell::new(0),
                event,
                recorders: RefCell::new(Vec::new()),
                in_flight: RefCell::new(VecDeque::new()),
                last_completed: Cell::new(0),
                simulated_at: Cell::new(None),
                pending: RefCell::new(Vec::new()),
                retired: RefCell::new(Vec::new()),
                kind,
            })
        }
    }

    /// Signals the queue; returns the value the fence reaches once everything submitted so far has run.
    pub fn signal(&self) -> Result<u64> {
        let value: u64 = self.fence_value.get() + 1;
        unsafe { self.queue.Signal(&self.fence, value) }.context("signal")?;
        self.fence_value.set(value);
        Ok(value)
    }

    /// `signal` at the end of a frame: objects retired while recording it are released once it has run.
    pub fn signal_frame(&self) -> Result<u64> {
        let value: u64 = self.signal()?;
        let mut retired = self.retired.borrow_mut();
        retired.extend(self.pending.borrow_mut().drain(..).map(|object| (value, object)));
        Ok(value)
    }

    pub fn completed_value(&self) -> u64 {
        let value: u64 = unsafe { self.fence.GetCompletedValue() };
        if value != u64::MAX {
            self.last_completed.set(value);
        }
        value
    }

    /// Blocks until the fence reaches `value`; a removed device or a wait past `WAIT_TIMEOUT_MS` is `DeviceLost`.
    pub fn wait(&self, value: u64) -> Result<()> {
        if self.completed_value() < value {
            unsafe { self.fence.SetEventOnCompletion(value, self.event) }.context("fence wait")?;
            if unsafe { WaitForSingleObject(self.event, WAIT_TIMEOUT_MS) } == WAIT_TIMEOUT {
                self.check_removed()?;
                return Err(self.lost(format!("the GPU didn't finish within {} s", WAIT_TIMEOUT_MS / 1000)).into());
            }
        }
        self.check_removed()
    }

    /// The labels of the submissions the GPU hasn't finished.
    pub fn unfinished(&self) -> Vec<String> {
        let completed: u64 = self.completed_value();
        self.in_flight.borrow().iter().filter(|(value, _)| *value > completed).map(|(_, label)| label.clone()).collect()
    }

    /// `DeviceLost` if the device was removed.
    pub fn check_removed(&self) -> Result<()> {
        match unsafe { self.device.GetDeviceRemovedReason() } {
            Ok(()) => Ok(()),
            Err(error) => Err(self.lost(format!("{} ({:#010x})", error.message(), error.code().0)).into()),
        }
    }

    fn lost(&self, reason: String) -> DeviceLost {
        let (dred_culprit, details) = self.dred_report();
        let last_completed: u64 = self.simulated_at.get().unwrap_or(self.last_completed.get());
        let oldest_unfinished: Option<String> =
            self.in_flight.borrow().iter().find(|(value, _)| *value > last_completed).map(|(_, label)| label.clone());
        DeviceLost { reason, culprit: dred_culprit.or(oldest_unfinished), details }
    }

    /// DRED's unfinished command lists (the first one that started is the culprit) and page fault.
    fn dred_report(&self) -> (Option<String>, String) {
        let Ok(dred) = self.device.cast::<ID3D12DeviceRemovedExtendedData1>() else {
            return (None, "DRED unavailable".into());
        };
        let mut lines: Vec<String> = Vec::new();
        let mut started: Option<String> = None;
        let mut waiting: Option<String> = None;
        if let Ok(output) = unsafe { dred.GetAutoBreadcrumbsOutput1() } {
            let mut node: *const D3D12_AUTO_BREADCRUMB_NODE1 = output.pHeadAutoBreadcrumbNode;
            while let Some(current) = unsafe { node.as_ref() } {
                let done: u32 = unsafe { current.pLastBreadcrumbValue.as_ref() }.copied().unwrap_or(0);
                if done < current.BreadcrumbCount {
                    let name: String =
                        wide_string(current.pCommandListDebugNameW).unwrap_or_else(|| "(unnamed list)".into());
                    lines.push(format!("unfinished: {name} ({done}/{} operations)", current.BreadcrumbCount));
                    let slot: &mut Option<String> = if done > 0 { &mut started } else { &mut waiting };
                    slot.get_or_insert(name);
                }
                node = current.pNext;
            }
        }
        if let Ok(fault) = unsafe { dred.GetPageFaultAllocationOutput1() }
            && fault.PageFaultVA != 0
        {
            lines.push(format!("page fault at {:#x}", fault.PageFaultVA));
            let mut node: *const D3D12_DRED_ALLOCATION_NODE1 = fault.pHeadExistingAllocationNode;
            while let Some(current) = unsafe { node.as_ref() } {
                lines.push(format!("  near {}", wide_string(current.ObjectNameW).unwrap_or_default()));
                node = current.pNext;
            }
        }
        (started.or(waiting), lines.join("\n"))
    }

    /// Removes the device as a hang would (tests, `--script`): later calls fail with `DeviceLost`, whose culprit is
    /// what was running now. A removed WARP device keeps running the work already queued while the app releases
    /// what it uses (a real TDR stops it), so that work finishes first.
    pub fn simulate_loss(&self) -> Result<()> {
        self.simulated_at.set(Some(self.completed_value()));
        let value: u64 = self.signal()?;
        self.wait(value)?;
        let device: ID3D12Device5 = self.device.cast().context("ID3D12Device5")?;
        unsafe { device.RemoveDevice() };
        Ok(())
    }

    /// Waits for everything submitted; also releases what was retired since (not while a frame is recorded).
    pub fn wait_idle(&self) -> Result<()> {
        let value: u64 = self.signal_frame()?;
        self.wait(value)?;
        self.collect_garbage();
        Ok(())
    }

    /// Releases the retired objects whose frame has completed.
    pub fn collect_garbage(&self) {
        let completed: u64 = self.completed_value();
        let mut retired = self.retired.borrow_mut();
        let mut index: usize = 0;
        while index < retired.len() {
            if retired[index].0 <= completed {
                let (_, object) = retired.swap_remove(index);
                if let Retired::Descriptor(slot) = object {
                    self.descriptors.free(slot);
                }
            } else {
                index += 1;
            }
        }
    }

    /// A 1×1 texture with no views, to stand in for a texture moved out before it is retired.
    pub fn placeholder_texture(&self) -> crate::texture::Texture {
        let resource: ID3D12Resource = self
            .create_texture(1, 1, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON)
            .expect("1×1 texture");
        crate::texture::Texture {
            resource,
            width: 1,
            height: 1,
            format: DXGI_FORMAT_R8G8B8A8_UNORM,
            srv: u32::MAX,
            uav: None,
            state: D3D12_RESOURCE_STATE_COMMON,
        }
    }

    pub fn retire_resource(&self, resource: ID3D12Resource) {
        self.pending.borrow_mut().push(Retired::Resource(resource));
    }

    pub fn retire_object(&self, object: &impl Interface) {
        if let Ok(object) = object.cast::<windows::core::IUnknown>() {
            self.pending.borrow_mut().push(Retired::Object(object));
        }
    }

    pub fn retire_descriptor(&self, slot: u32) {
        self.pending.borrow_mut().push(Retired::Descriptor(slot));
    }

    /// Closes and runs `list`; returns the fence value reached once it has run.
    pub fn execute(&self, list: &ID3D12GraphicsCommandList, label: &str) -> Result<u64> {
        unsafe {
            list.Close().context("close command list")?;
            let list: ID3D12CommandList = list.cast()?;
            let warp: bool = self.kind == AdapterKind::Warp;
            let _serial = warp.then(|| WARP_SUBMIT.lock().unwrap_or_else(PoisonError::into_inner));
            self.queue.ExecuteCommandLists(&[Some(list)]);
        }
        let value: u64 = self.signal()?;
        let completed: u64 = self.completed_value();
        let mut in_flight = self.in_flight.borrow_mut();
        while in_flight.front().is_some_and(|(done, _)| *done <= completed) {
            in_flight.pop_front();
        }
        in_flight.push_back((value, label.to_string()));
        Ok(value)
    }

    /// Records `record` into a command list of its own, named `label` (DRED, PIX), and runs it without waiting.
    /// Returns the fence value reached once it has run.
    pub fn submit(&self, label: &str, record: impl FnOnce(&ID3D12GraphicsCommandList) -> Result<()>) -> Result<u64> {
        let completed: u64 = self.completed_value();
        let reusable: Option<Recorder> = {
            let mut recorders = self.recorders.borrow_mut();
            let index: Option<usize> = recorders.iter().position(|recorder: &Recorder| recorder.fence <= completed);
            index.map(|index: usize| recorders.swap_remove(index))
        };
        let mut recorder: Recorder = match reusable {
            Some(recorder) => unsafe {
                recorder.allocator.Reset().context("allocator reset")?;
                recorder.list.Reset(&recorder.allocator, None).context("command list reset")?;
                recorder
            },
            None => unsafe {
                let allocator: ID3D12CommandAllocator =
                    self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).context("command allocator")?;
                let list: ID3D12GraphicsCommandList = self
                    .device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .context("command list")?;
                Recorder { allocator, list, fence: 0 }
            },
        };
        let name: HSTRING = HSTRING::from(label);
        let outcome: Result<()> = unsafe {
            recorder.list.SetName(&name)?;
            recorder.list.SetDescriptorHeaps(&[Some(self.descriptors.heap().clone())]);
            // A PIX event (metadata 0 = UTF-16 string): the label in captures and DRED's breadcrumbs
            let event: Vec<u16> = label.encode_utf16().chain([0]).collect();
            recorder.list.BeginEvent(0, Some(event.as_ptr() as *const c_void), (event.len() * 2) as u32);
            let outcome: Result<()> = record(&recorder.list);
            recorder.list.EndEvent();
            outcome
        };
        let executed: Result<u64> = match outcome {
            Ok(()) => self.execute(&recorder.list, label),
            Err(error) => {
                let _ = unsafe { recorder.list.Close() };
                Err(error)
            }
        };
        recorder.fence = *executed.as_ref().unwrap_or(&0);
        self.recorders.borrow_mut().push(recorder);
        executed
    }

    /// `submit` and wait for it (uploads, readbacks, tests).
    pub fn immediate(&self, record: impl FnOnce(&ID3D12GraphicsCommandList) -> Result<()>) -> Result<()> {
        let value: u64 = self.submit("immediate", record)?;
        self.wait(value)
    }

    pub fn create_buffer(
        &self,
        heap: D3D12_HEAP_TYPE,
        bytes: u64,
        state: D3D12_RESOURCE_STATES,
    ) -> Result<ID3D12Resource> {
        let properties: D3D12_HEAP_PROPERTIES = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
        let description: D3D12_RESOURCE_DESC = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: bytes.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut resource: Option<ID3D12Resource> = None;
        unsafe {
            self.device
                .CreateCommittedResource(&properties, D3D12_HEAP_FLAG_NONE, &description, state, None, &mut resource)
                .context("buffer")?;
        }
        resource.ok_or_else(|| anyhow!("no buffer"))
    }

    pub fn create_texture(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        flags: D3D12_RESOURCE_FLAGS,
        state: D3D12_RESOURCE_STATES,
    ) -> Result<ID3D12Resource> {
        let properties: D3D12_HEAP_PROPERTIES =
            D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let description: D3D12_RESOURCE_DESC = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: width as u64,
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: flags,
        };
        let mut resource: Option<ID3D12Resource> = None;
        unsafe {
            self.device
                .CreateCommittedResource(&properties, D3D12_HEAP_FLAG_NONE, &description, state, None, &mut resource)
                .with_context(|| format!("{width}x{height} texture"))?;
        }
        resource.ok_or_else(|| anyhow!("no texture"))
    }

    /// Records a copy of tightly packed `pixels` into the `width`×`height` rectangle at (`x`, `y`) of `texture`
    /// (which must be in COPY_DEST). Returns the upload buffer: keep it alive until the list has run. For a
    /// block-compressed format `pixels` holds rows of 4×4 blocks and the texture's size is a multiple of 4.
    #[allow(clippy::too_many_arguments)]
    pub fn record_upload(
        &self,
        list: &ID3D12GraphicsCommandList,
        texture: &ID3D12Resource,
        format: DXGI_FORMAT,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Result<ID3D12Resource> {
        let (row_bytes, rows, footprint_width, footprint_height): (u32, u32, u32, u32) = match block_bytes(format) {
            Some(bytes) => {
                (width.div_ceil(4) * bytes, height.div_ceil(4), width.div_ceil(4) * 4, height.div_ceil(4) * 4)
            }
            None => (width * bytes_per_pixel(format)?, height, width, height),
        };
        if pixels.len() != (row_bytes * rows) as usize {
            return Err(anyhow!("upload of {width}x{height}: {} bytes instead of {}", pixels.len(), row_bytes * rows));
        }
        let row_pitch: u32 = aligned_row_pitch(row_bytes);
        let upload: ID3D12Resource = self.create_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            row_pitch as u64 * rows as u64,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )?;
        unsafe {
            let mut mapped: *mut c_void = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut mapped)).context("map upload")?;
            for row in 0..rows as usize {
                std::ptr::copy_nonoverlapping(
                    pixels.as_ptr().add(row * row_bytes as usize),
                    (mapped as *mut u8).add(row * row_pitch as usize),
                    row_bytes as usize,
                );
            }
            upload.Unmap(0, None);
            let source: D3D12_TEXTURE_COPY_LOCATION = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&upload),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: format,
                            Width: footprint_width,
                            Height: footprint_height,
                            Depth: 1,
                            RowPitch: row_pitch,
                        },
                    },
                },
            };
            let destination: D3D12_TEXTURE_COPY_LOCATION = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.CopyTextureRegion(&destination, x, y, 0, &source, None);
        }
        Ok(upload)
    }

    /// Copies a whole texture back to the CPU, tightly packed. `state` is the texture's current state (restored).
    pub fn read_texture(
        &self,
        texture: &ID3D12Resource,
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
        state: D3D12_RESOURCE_STATES,
    ) -> Result<Vec<u8>> {
        self.read_texture_region(texture, format, 0, 0, width, height, state)
    }

    /// `read_texture` for the `width`×`height` rectangle at (`x`, `y`).
    #[allow(clippy::too_many_arguments)]
    pub fn read_texture_region(
        &self,
        texture: &ID3D12Resource,
        format: DXGI_FORMAT,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        state: D3D12_RESOURCE_STATES,
    ) -> Result<Vec<u8>> {
        let row_bytes: u32 = width * bytes_per_pixel(format)?;
        let row_pitch: u32 = aligned_row_pitch(row_bytes);
        let readback: ID3D12Resource = self.create_buffer(
            D3D12_HEAP_TYPE_READBACK,
            row_pitch as u64 * height as u64,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        self.immediate(|list: &ID3D12GraphicsCommandList| {
            unsafe {
                if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    list.ResourceBarrier(&[transition(texture, state, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                }
                let source: D3D12_TEXTURE_COPY_LOCATION = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let destination: D3D12_TEXTURE_COPY_LOCATION = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&readback),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: format,
                                Width: width,
                                Height: height,
                                Depth: 1,
                                RowPitch: row_pitch,
                            },
                        },
                    },
                };
                let region: D3D12_BOX =
                    D3D12_BOX { left: x, top: y, front: 0, right: x + width, bottom: y + height, back: 1 };
                list.CopyTextureRegion(&destination, 0, 0, 0, &source, Some(&region));
                if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    list.ResourceBarrier(&[transition(texture, D3D12_RESOURCE_STATE_COPY_SOURCE, state)]);
                }
            }
            Ok(())
        })?;
        let mut pixels: Vec<u8> = vec![0; (row_bytes * height) as usize];
        unsafe {
            let mut mapped: *mut c_void = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut mapped)).context("map readback")?;
            for row in 0..height as usize {
                std::ptr::copy_nonoverlapping(
                    (mapped as *const u8).add(row * row_pitch as usize),
                    pixels.as_mut_ptr().add(row * row_bytes as usize),
                    row_bytes as usize,
                );
            }
            readback.Unmap(0, None);
        }
        Ok(pixels)
    }
}

/// D3D12 hands out one device per adapter and process: after a loss it stays the removed one until every reference
/// to it is gone (a driver may still hold it briefly), so a removed device is retried for a while.
fn create_device(adapter: &IDXGIAdapter1) -> Result<ID3D12Device> {
    for _ in 0..50 {
        let mut device: Option<ID3D12Device> = None;
        match unsafe { D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, &mut device) } {
            Err(error) if error.code() == DXGI_ERROR_DEVICE_REMOVED => {}
            created => {
                created.context("D3D12 device")?;
                let device: ID3D12Device = device.ok_or_else(|| anyhow!("no D3D12 device"))?;
                if unsafe { device.GetDeviceRemovedReason() }.is_ok() {
                    return Ok(device);
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(anyhow!("the D3D12 device stays removed: something still holds the lost device"))
}

fn first_hardware_device(factory: &IDXGIFactory4) -> Result<(IDXGIAdapter1, ID3D12Device)> {
    let factory6: Option<IDXGIFactory6> = factory.cast().ok();
    for index in 0.. {
        let adapter: IDXGIAdapter1 = match &factory6 {
            Some(factory6) => unsafe {
                factory6.EnumAdapterByGpuPreference(index, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)
            },
            None => unsafe { factory.EnumAdapters1(index) },
        }
        .map_err(|_| anyhow!("no hardware adapter supports D3D12"))?;
        let description: DXGI_ADAPTER_DESC1 = unsafe { adapter.GetDesc1() }?;
        if (description.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
            continue;
        }
        if let Ok(device) = create_device(&adapter) {
            return Ok((adapter, device));
        }
    }
    unreachable!()
}
