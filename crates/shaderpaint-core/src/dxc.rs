//! DXC loaded at runtime (adapted from ShaderCalc's `warp_device.rs`).

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Result, anyhow};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::Dxc::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, s};

type DxcCreateInstance = unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;

/// dxcompiler.dll and dxil.dll (the signer, loaded first: dxcompiler finds it by name, in the exe folder only).
struct DxcLibrary {
    create_instance: DxcCreateInstance,
}

/// Where the DXC DLLs are: SHADERPAINT_DXC_DIR, the exe's `dxc` subfolder, the exe's folder, then the
/// repository's `third_party/dxc` (dev builds run from `target/`).
fn dxc_folders() -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = Vec::new();
    if let Some(folder) = std::env::var_os("SHADERPAINT_DXC_DIR") {
        folders.push(PathBuf::from(folder));
    }
    if let Some(exe_folder) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
        folders.push(exe_folder.join("dxc"));
        folders.push(exe_folder);
    }
    folders.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/dxc"));
    folders
}

fn load_library(path: &Path) -> Result<HMODULE> {
    let wide: HSTRING = HSTRING::from(path.as_os_str());
    unsafe { LoadLibraryW(&wide) }.map_err(|error| anyhow!("can't load {}: {}", path.display(), error.message()))
}

static DXC: LazyLock<Result<DxcLibrary, String>> = LazyLock::new(|| {
    let folders: Vec<PathBuf> = dxc_folders();
    let Some(folder) = folders.iter().find(|folder| folder.join("dxcompiler.dll").is_file()) else {
        let searched: Vec<String> = folders.iter().map(|folder| folder.display().to_string()).collect();
        return Err(format!("dxcompiler.dll not found (searched {}); run scripts/fetch-dxc.ps1", searched.join(", ")));
    };
    let signer: PathBuf = folder.join("dxil.dll");
    if signer.is_file() {
        load_library(&signer).map_err(|error| error.to_string())?;
    }
    let compiler: HMODULE = load_library(&folder.join("dxcompiler.dll")).map_err(|error| error.to_string())?;
    let address = unsafe { GetProcAddress(compiler, s!("DxcCreateInstance")) }
        .ok_or_else(|| "dxcompiler.dll has no DxcCreateInstance".to_string())?;
    let create_instance: DxcCreateInstance = unsafe { std::mem::transmute(address) };
    Ok(DxcLibrary { create_instance })
});

fn create_compiler() -> Result<IDxcCompiler3> {
    let library: &DxcLibrary = DXC.as_ref().map_err(|error| anyhow!("{error}"))?;
    let mut instance: *mut c_void = std::ptr::null_mut();
    unsafe { (library.create_instance)(&CLSID_DxcCompiler, &IDxcCompiler3::IID, &mut instance) }
        .ok()
        .map_err(|error| anyhow!("DXC: {}", error.message()))?;
    Ok(unsafe { IDxcCompiler3::from_raw(instance) })
}

fn blob_bytes(blob: &IDxcBlob) -> Vec<u8> {
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()).to_vec() }
}

/// The outcome of a compile DXC could run: signed DXIL, or its messages (clang format, `file:line:col: error:`).
pub type Compiled = std::result::Result<Vec<u8>, String>;

/// Compiles one entry point; fails only when DXC can't run. `target` is a profile like `cs_6_6`.
pub fn compile_messages(hlsl: &str, entry_point: &str, target: &str) -> Result<Compiled> {
    let compiler: IDxcCompiler3 = create_compiler()?;
    let arguments: [&str; 7] = ["-E", entry_point, "-T", target, "-HV", "2021", "-O3"];
    let wide: Vec<HSTRING> = arguments.iter().map(|argument| HSTRING::from(*argument)).collect();
    let pointers: Vec<PCWSTR> = wide.iter().map(|argument| PCWSTR(argument.as_ptr())).collect();
    let source: DxcBuffer =
        DxcBuffer { Ptr: hlsl.as_ptr() as *const c_void, Size: hlsl.len(), Encoding: DXC_CP_UTF8.0 };
    let result: IDxcResult = unsafe { compiler.Compile(&source, Some(&pointers), None) }?;
    let status: HRESULT = unsafe { result.GetStatus() }?;
    if status.is_err() {
        let errors: String = match unsafe { result.GetErrorBuffer() } {
            Ok(buffer) => String::from_utf8_lossy(&blob_bytes(&buffer.cast::<IDxcBlob>()?)).into_owned(),
            Err(_) => format!("{status:?}"),
        };
        return Ok(Err(errors.trim_end_matches('\0').trim().to_string()));
    }
    let object: IDxcBlob = unsafe { result.GetResult() }?;
    Ok(Ok(blob_bytes(&object)))
}

/// Compiles one entry point to signed DXIL, or fails with DXC's messages. `target` is a profile like `vs_6_0`.
pub fn compile(hlsl: &str, entry_point: &str, target: &str) -> Result<Vec<u8>> {
    compile_messages(hlsl, entry_point, target)?.map_err(|errors: String| {
        anyhow!(
            "DXC rejected {entry_point}:
{errors}"
        )
    })
}

/// Creates any DXC object by class ID (e.g. the IntelliSense component).
pub fn create_instance<T: Interface>(clsid: &GUID) -> Result<T> {
    let library: &DxcLibrary = DXC.as_ref().map_err(|error| anyhow!("{error}"))?;
    let mut instance: *mut c_void = std::ptr::null_mut();
    unsafe { (library.create_instance)(clsid, &T::IID, &mut instance) }
        .ok()
        .map_err(|error| anyhow!("DxcCreateInstance: {}", error.message()))?;
    Ok(unsafe { T::from_raw(instance) })
}
