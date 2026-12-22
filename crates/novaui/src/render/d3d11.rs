//! D3D11 backend. Canvas and layers are RGBA8 premultiplied textures; every draw scissors to the
//! damage rectangle and issues one instanced draw per run of equal primitives. Presentation copies
//! only damage into a flip-model swap chain (plus the previous frame's damage, for the other
//! buffer) and calls `Present1` with dirty rectangles. The host waits on the frame-latency object.
//! The swap chain is shown through DirectComposition (`compose`) or is the window's (`attach`).
//!
//! On an HDR output (`set_output`) the canvas, layers and blur chain are half floats holding the
//! same sRGB-encoded colour, an HDR image's above 1.0; the swap chain is half floats in scRGB
//! (linear, 1.0 = 80 nits), and the present decodes each pixel and scales it to the output's SDR
//! white (`fs_present`) instead of copying it.

mod timing;

use crate::geom::*;
use crate::render::batch::{self as gpu, Batch, DepthMode, Inst, Tex as TexRef, INST_SIZE};
use crate::render::primitive::*;
use windows::core::{Interface, PCSTR};

type HashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;

struct ImageEntry {
    sdr: Tex,
    hdr: Option<Tex>,
}

type DepthEntry = ((i32, i32), ID3D11Texture2D, ID3D11DepthStencilView, Option<Damage>);

const MAX_DEPTHS: usize = 4;
use windows::Win32::Foundation::{E_FAIL, E_POINTER, HANDLE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::{IDCompositionDevice, IDCompositionTarget, IDCompositionVisual};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

pub const ATLAS: i32 = crate::text::ATLAS;

struct Tex {
    tex: ID3D11Texture2D,
    rtv: Option<ID3D11RenderTargetView>,
    srv: ID3D11ShaderResourceView,
    w: i32,
    h: i32,
}

/// Textures of large images, made on a thread of their own: creating a 480 x 480 cover's texture
/// took 0.8-1.2 ms of the UI thread. The device is free-threaded (not created
/// `SINGLETHREADED`), so the thread makes them with it directly; the UI thread takes them in
/// at the start of a turn (`images_made`).
struct Maker {
    /// The image, its ticket generation, its wake, and the headroom its HDR rendition is made for.
    jobs: std::sync::mpsc::Sender<(crate::image::ImageHandle, u64, Wake, Option<f32>)>,
    done: std::sync::mpsc::Receiver<(u32, u64, Option<Made>)>,
    /// Next ticket generation.
    next_gen: u64,
    /// Asked for and not taken in yet, paired with its ticket generation so a stale result from
    /// an earlier headroom cannot replace a newer request.
    making: HashMap<u32, u64>,
}

/// A texture the maker's thread made, and its HDR rendition's.
struct Made(Tex, Option<Tex>);
/// The device, for the maker's thread.
struct FreeDevice(ID3D11Device);
// SAFETY: the device is free-threaded (created without `D3D11_CREATE_DEVICE_SINGLETHREADED`):
// its methods, and the resources and views it makes, may be used and released on any thread.
unsafe impl Send for Made {}
// SAFETY: as for `Made`.
unsafe impl Send for FreeDevice {}

impl Maker {
    fn start(dev: &ID3D11Device) -> Option<Maker> {
        let (jobs, rx) = std::sync::mpsc::channel::<(crate::image::ImageHandle, u64, Wake, Option<f32>)>();
        let (tx, done) = std::sync::mpsc::channel();
        let dev = FreeDevice(dev.clone());
        std::thread::Builder::new()
            .name("novaui-images".into())
            .spawn(move || {
                let dev = dev;
                // Ends when the backend (the sender) goes.
                for (img, gen, wake, headroom) in rx {
                    let (w, h) = (img.width(), img.height());
                    let t = D3d11::image_tex(&dev.0, w, h, img.pixels())
                        .ok()
                        .map(|t| Made(t, headroom.and_then(|hr| hdr_tex(&dev.0, &img, hr))));
                    if tx.send((img.id(), gen, t)).is_err() {
                        return;
                    }
                    wake();
                }
            })
            .ok()?;
        Some(Maker { jobs, done, next_gen: 1, making: HashMap::default() })
    }
}

/// Cached immediate-context pipeline bindings, kept across `draw()` calls and reset only on
/// `ClearState` (`release_pools`). Raw COM pointer keys stay valid while bound because the
/// device context retains a reference to every bound resource and view.
#[derive(Default)]
struct StateCache {
    pipeline_bound: bool,
    vb: usize,
    rtv: usize,
    dsv: usize,
    viewport: (i32, i32),
    scissor: Option<Rect>,
    ps: usize,
    ds: Option<DepthMode>,
    blend: Option<bool>,
    srv2: usize,
    srv3: usize,
    srv5: usize,
    cb: Option<[u32; 4]>,
}

impl StateCache {
    fn reset(&mut self) {
        *self = Self::default();
    }
}

pub struct D3d11 {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    state: StateCache,
    vs: ID3D11VertexShader,
    /// One per program; `None` for an image effect that did not compile (its draws are skipped).
    ps: Vec<Option<ID3D11PixelShader>>,
    /// Image effects `ps` covers (`image::effect`); more registered later are added at the next
    /// draw.
    effects: usize,
    layout: ID3D11InputLayout,
    blend_over: ID3D11BlendState,
    ds_off: ID3D11DepthStencilState,
    ds_write: ID3D11DepthStencilState,
    ds_test: ID3D11DepthStencilState,
    raster: ID3D11RasterizerState,
    samp_lin: ID3D11SamplerState,
    cb: ID3D11Buffer,
    vb: ID3D11Buffer,
    vb_cap: usize,
    vb_used: usize,
    atlas: Tex,
    /// Lazily allocated 1024×256 `RGBA32F` Slug curve/band table (allocated on first `upload_slug`).
    slug: Option<Tex>,
    canvas: Tex,
    layers: HashMap<u32, Tex>,
    /// Depth buffers (`D16_UNORM`) keyed by exact physical `(w, h)` to match the bound RTV
    /// (D3D11 requires equal RTV/DSV dimensions); created lazily on depth-enabled draws, capped at
    /// `MAX_DEPTHS`, and cleared in `trim`. Each entry tracks written regions since its last full
    /// clear (`None` means uninitialized and must be cleared before use).
    depths: Vec<DepthEntry>,
    /// Uploaded images: SDR texture paired with its optional HDR rendition on HDR outputs.
    images: HashMap<u32, ImageEntry>,
    /// The output is HDR: targets are `fmt` (half floats), the swap chain scRGB.
    hdr: Option<HdrOutput>,
    /// The canvas's, layers' and blur chain's format.
    fmt: DXGI_FORMAT,
    /// The HDR present's program (`fs_present`).
    present_ps: ID3D11PixelShader,
    /// Makes large images' textures off the UI thread; started by the first.
    maker: Option<Maker>,
    /// The material's blur chain (level 0 = the backdrop region), grown on demand in buckets.
    blur: Vec<Tex>,
    insts: Vec<Inst>,
    batches: Vec<Batch>,
    present_damage: Damage,
    present_rects: Vec<RECT>,
    present_insts: Vec<Inst>,
    /// Cached HDR swap chain back-buffer RTVs keyed by `ID3D11Texture2D` pointer (cleared before
    /// `ResizeBuffers` and when the swap chain is replaced).
    present_rtvs: Vec<(usize, ID3D11RenderTargetView)>,
    swap: Option<IDXGISwapChain1>,
    /// The swap chain's buffer size: the window's client size for a window swap chain; at least
    /// that for a composition one (`composition_size`).
    swap_wh: (i32, i32),
    /// Frames reach the screen through DirectComposition (`compose`), else through a swap chain
    /// on the window (`attach`).
    comp: Option<Composition>,
    /// Swap chain presentation state: brand-new unshown buffers, full-canvas next present, or
    /// incremental damage carrying the previous frame's dirty rectangles.
    present: PresentState,
    /// A texture was released this frame: flush so the driver frees it now (D3D11 destroys
    /// lazily; without a flush a drag through many sizes kept every freed buffer alive).
    released: bool,
    latency: Option<Event>,
    /// Signals of the frame-latency object not yet consumed: one per present (and one for the
    /// swap chain's start). The object is a semaphore released as each present retires; a
    /// present made without a wait (a live resize frame) still releases it. Consuming only one
    /// signal per wait then leaves the surplus counted up: after a resize storm, every wait
    /// returned at once and dozens of frames went into the present queue in a few ms, each
    /// shown a refresh later, so the next animation played in slow motion.
    owed: u32,
    /// When the newest present was made: a signal not there 34 ms after it will not come.
    presented_at: std::time::Instant,
    /// The GPU's time per frame, while a trace asks (`gpu_frames`).
    timing: timing::Timing,
    adapter: String,
    lost: bool,
    immediate: bool,
    /// The canvas's used size (its texture is allocated in 256-px buckets).
    cw: i32,
    ch: i32,
    /// `finish`'s wait (made on first use).
    completion: Option<Completion>,
}

/// Swap chain presentation state for flip-model damage tracking.
enum PresentState {
    /// Swap chain buffers were just (re)allocated and have not been presented into yet.
    Unshown,
    /// Buffers are shown, but the next present must copy the whole canvas.
    NeedFull,
    /// Normal flip-model damage tracking with the previous frame's dirty rectangles.
    Incremental(Vec<Rect>),
}

/// How `finish` waits for the GPU: a fence whose completion sets an event the thread sleeps on
/// (D3D11.4); else an event query polled with short sleeps.
enum Completion {
    Fence { fence: ID3D11Fence, ctx: ID3D11DeviceContext4, event: Event, value: u64 },
    Query(ID3D11Query),
}

/// An owned Win32 event handle.
struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle is this value's own, from `CreateEventW`, closed once here.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// The DirectComposition objects that show a composition swap chain in a window. The target binds
/// the visual to the window until it is dropped; a window takes one target.
struct Composition {
    device: IDCompositionDevice,
    visual: IDCompositionVisual,
    /// Set by `compose_into`.
    target: Option<(IDCompositionTarget, HWND)>,
}

/// `DCompositionCreateDevice` (Windows 8+), looked up at run time: the binary starts where
/// dcomp.dll is missing, and the caller presents through the window instead.
fn dcomp_device(dxgi: &IDXGIDevice) -> windows::core::Result<IDCompositionDevice> {
    use std::sync::OnceLock;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    type Create = unsafe extern "system" fn(
        *mut std::ffi::c_void,
        *const windows::core::GUID,
        *mut *mut std::ffi::c_void,
    ) -> windows::core::HRESULT;
    static CREATE: OnceLock<Option<Create>> = OnceLock::new();
    let create = *CREATE.get_or_init(|| {
        // SAFETY: dcomp.dll stays loaded for the process (never freed); the symbol is the
        // documented export with the signature above.
        unsafe {
            let lib = LoadLibraryW(windows::core::w!("dcomp.dll")).ok()?;
            let f = GetProcAddress(lib, windows::core::s!("DCompositionCreateDevice"))?;
            Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, Create>(f))
        }
    });
    let create = create.ok_or_else(|| failed("no DCompositionCreateDevice".into()))?;
    // SAFETY: `create` is the resolved `DCompositionCreateDevice` export; `out` receives an
    // owned reference to the asked interface, which `from_raw` takes over.
    unsafe {
        let mut out = std::ptr::null_mut();
        create(dxgi.as_raw(), &IDCompositionDevice::IID, &mut out).ok()?;
        if out.is_null() {
            return Err(E_POINTER.into());
        }
        Ok(IDCompositionDevice::from_raw(out))
    }
}

/// Shows the top-left `w`×`h` of `bw`×`bh` buffers at 1:1. A composition swap chain stretches
/// its source region over the buffer size (as a window's does under any scaling mode, which is
/// why only composition swap chains are oversized); the matrix scales it back. Both apply at the
/// next present, with its content.
fn crop(sc: &IDXGISwapChain1, w: i32, h: i32, bw: i32, bh: i32) -> windows::core::Result<()> {
    let (w, h) = (w.max(1), h.max(1));
    let sc2: IDXGISwapChain2 = sc.cast()?;
    let m = DXGI_MATRIX_3X2_F { _11: w as f32 / bw as f32, _22: h as f32 / bh as f32, ..Default::default() };
    // SAFETY: our swap chain; the region lies inside its buffers.
    unsafe {
        sc2.SetSourceSize(w as u32, h as u32)?;
        sc2.SetMatrixTransform(&m)
    }
}

/// The size of the monitor `hwnd` is mostly on.
fn monitor_size(hwnd: HWND) -> (i32, i32) {
    use windows::Win32::Graphics::Gdi::*;
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: a live local structure with its size set.
    if unsafe { GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi) }.as_bool() {
        (mi.rcMonitor.right - mi.rcMonitor.left, mi.rcMonitor.bottom - mi.rcMonitor.top)
    } else {
        (0, 0)
    }
}

/// `img`'s HDR rendition for `headroom` as a half-float texture; `None` without a gain map.
fn hdr_tex(dev: &ID3D11Device, img: &crate::image::ImageHandle, headroom: f32) -> Option<Tex> {
    let px = img.hdr_pixels(headroom)?;
    #[cfg(target_endian = "little")]
    let bytes: &[u8] =
        // SAFETY: `u16` has no padding or invalid bit patterns; its byte length is `len * 2`.
        unsafe { std::slice::from_raw_parts(px.as_ptr().cast::<u8>(), std::mem::size_of_val(px.as_slice())) };
    #[cfg(not(target_endian = "little"))]
    let bytes_owned: Vec<u8> = px.iter().flat_map(|v| v.to_le_bytes()).collect();
    #[cfg(not(target_endian = "little"))]
    let bytes: &[u8] = &bytes_owned;
    let w = img.width();
    D3d11::tex(dev, w, img.height(), DXGI_FORMAT_R16G16B16A16_FLOAT, false, Some((bytes, (w * 8) as u32))).ok()
}

/// Whether `t` is reused for a `w`×`h` target (`batch::fits`).
fn fits(t: &Tex, w: i32, h: i32) -> bool {
    gpu::fits((t.w, t.h), w, h)
}

/// What a D3D11 create call wrote to its out-parameter; a call that succeeded without writing
/// one is a driver fault, reported as one.
fn made<T>(out: Option<T>) -> windows::core::Result<T> {
    out.ok_or_else(|| windows::core::Error::from(E_POINTER))
}

fn failed(message: String) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, message)
}

/// `r` as a copy box.
fn box_of(r: Rect) -> D3D11_BOX {
    D3D11_BOX { left: r.x as u32, top: r.y as u32, front: 0, right: r.r() as u32, bottom: r.b() as u32, back: 1 }
}

/// `r` as a scissor or dirty rectangle.
fn rect_of(r: Rect) -> RECT {
    RECT { left: r.x, top: r.y, right: r.r(), bottom: r.b() }
}

/// A viewport covering a `w`×`h` target.
fn viewport(w: i32, h: i32) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 }
}

/// Rewrites naga's D3D12 sampler-heap indirection into direct Shader Model 5.0 sampler register
/// bindings (`SamplerState <name> : register(s<n>);`) for `D3DCompile`. Returns `Cow::Borrowed`
/// when the HLSL already uses direct bindings.
fn lower_samplers_sm50(src: &str) -> std::borrow::Cow<'_, str> {
    if !src.contains("nagaSamplerHeap") {
        return std::borrow::Cow::Borrowed(src);
    }
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("SamplerState nagaSamplerHeap[")
            || trimmed.starts_with("SamplerComparisonState nagaComparisonSamplerHeap[")
            || (trimmed.starts_with("StructuredBuffer<uint> nagaGroup") && trimmed.contains("SamplerIndexArray"))
        {
            continue;
        }
        let direct = trimmed
            .strip_prefix("static const SamplerState ")
            .map(|r| ("SamplerState", r))
            .or_else(|| {
                trimmed.strip_prefix("static const SamplerComparisonState ").map(|r| ("SamplerComparisonState", r))
            })
            .and_then(|(ty, rest)| {
                let (name, rhs) = rest.split_once(" = ")?;
                let (_, after) = rhs.split_once("SamplerIndexArray[")?;
                let reg = after.strip_suffix("]];")?.trim().trim_end_matches('u');
                Some((ty, name.trim(), reg))
            });
        if let Some((ty, name, reg)) = direct {
            out.push_str(ty);
            out.push(' ');
            out.push_str(name);
            out.push_str(" : register(s");
            out.push_str(reg);
            out.push_str(");\n");
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    std::borrow::Cow::Owned(out)
}

fn compile(src: &str, entry: &str, target: &str) -> windows::core::Result<Vec<u8>> {
    let src = lower_samplers_sm50(src);
    let entry_c = format!("{entry}\0");
    let target_c = format!("{target}\0");
    let mut code = None;
    let mut err = None;
    // SAFETY: `src` is read for `src.len()` bytes; `entry_c` / `target_c` are NUL-terminated and
    // outlive the call; the blobs are returned owned.
    let r = unsafe {
        D3DCompile(
            src.as_ptr() as _,
            src.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry_c.as_ptr()),
            PCSTR(target_c.as_ptr()),
            0,
            0,
            &mut code,
            Some(&mut err),
        )
    };
    if r.is_err() {
        // SAFETY: the blob's pointer and size describe its own buffer, alive while `b` is.
        let e = err.map(|b: ID3DBlob| unsafe {
            String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()))
                .into_owned()
        });
        return Err(failed(format!("D3DCompile {entry}: {r:?} {}", e.unwrap_or_default())));
    }
    let b = made(code)?;
    // SAFETY: the blob's pointer and size describe its own buffer, alive while `b` is.
    Ok(unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec() })
}

/// The built-in programs' bytecode: the vertex program, each `gpu::FS` pixel program in order, and
/// the present one. `D3DCompile` is the slow half of making a device (130 ms of 350 on a
/// laptop GPU, its 11 programs one after another): they compile once a process, each
/// on its own thread, and every device after the first (an overlay, a device made again after a
/// loss) takes them as they are.
struct Programs {
    vs: Vec<u8>,
    ps: Vec<Vec<u8>>,
    present: Vec<u8>,
}

static PROGRAMS: std::sync::OnceLock<Result<Programs, String>> = std::sync::OnceLock::new();

/// The built-in programs, compiled the first time (see `Programs`); a caller while another
/// compiles waits for it.
fn programs() -> windows::core::Result<&'static Programs> {
    let made = PROGRAMS.get_or_init(|| {
        let lowered = lower_samplers_sm50(gpu::HLSL);
        let src: &str = &lowered;
        let entries: Vec<(&str, &str)> = std::iter::once(("vs", "vs_5_0"))
            .chain(gpu::FS.iter().map(|e| (*e, "ps_5_0")))
            .chain(std::iter::once(("fs_present", "ps_5_0")))
            .collect();
        let mut out: Vec<Result<Vec<u8>, String>> = std::thread::scope(|s| {
            let jobs: Vec<_> =
                entries.iter().map(|&(e, t)| s.spawn(move || compile(src, e, t).map_err(|e| e.message()))).collect();
            jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Err("a shader compile panicked".into()))).collect()
        });
        let present = out.pop().ok_or("no programs")??;
        let vs = out.remove(0)?;
        let ps = out.into_iter().collect::<Result<Vec<_>, _>>()?;
        Ok(Programs { vs, ps, present })
    });
    made.as_ref().map_err(|e| failed(e.clone()))
}

/// Starts compiling the built-in programs on a thread of their own (`programs`), so they are
/// ready by the time the window's device is made (the driver's own start, ~180 ms, runs beside
/// them). Once a process; a no-op after.
pub fn warm() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("novaui-d3d11-programs".into()).spawn(|| {
            let _ = programs();
        });
    });
}

impl D3d11 {
    pub fn new(w: i32, h: i32) -> windows::core::Result<Self> {
        Self::with_driver(w, h, D3D_DRIVER_TYPE_HARDWARE)
    }

    pub(crate) fn warp(w: i32, h: i32) -> windows::core::Result<Self> {
        let backend = Self::with_driver(w, h, D3D_DRIVER_TYPE_WARP)?;
        eprintln!("novaui: D3D11 WARP: {}", backend.adapter);
        Ok(backend)
    }

    fn with_driver(w: i32, h: i32, driver: D3D_DRIVER_TYPE) -> windows::core::Result<Self> {
        // SAFETY: device and resource creation on this thread; every description passed is a
        // live local (the semantic name a static C string), every out-parameter a local `Option`
        // read through `made`.
        unsafe {
            let mut dev = None;
            let mut ctx = None;
            D3D11CreateDevice(
                None,
                driver,
                None,
                // The driver submits on this thread rather than its own worker: a UI's few draws
                // a frame cost more in the hand-off (a wake of the driver's thread per present)
                // than they save (measured: −22 % CPU at 240 fps, a quarter fewer context switches).
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?;
            let dev: ID3D11Device = made(dev)?;
            let adapter = dev
                .cast::<IDXGIDevice>()
                .and_then(|d| d.GetAdapter())
                .and_then(|a| a.GetDesc())
                .map(|d| {
                    String::from_utf16_lossy(&d.Description[..d.Description.iter().position(|&c| c == 0).unwrap_or(0)])
                })
                .unwrap_or_default();
            let ctx: ID3D11DeviceContext = made(ctx)?;
            // The built-in programs (HLSL made when novaui was built); image effects come with the
            // first draw, one by one, so one that does not compile here costs only its own draws
            // (`draw`).
            let programs = programs()?;
            let vsb = &programs.vs;
            let mut vs = None;
            dev.CreateVertexShader(vsb, None, Some(&mut vs))?;
            let mut ps = Vec::new();
            for b in &programs.ps {
                let mut p = None;
                dev.CreatePixelShader(b, None, Some(&mut p))?;
                ps.push(Some(made(p)?));
            }
            let mut present_ps = None;
            dev.CreatePixelShader(&programs.present, None, Some(&mut present_ps))?;
            let sem = PCSTR(c"LOC".as_ptr().cast());
            let elems: Vec<D3D11_INPUT_ELEMENT_DESC> = (0..gpu::INST_ATTRS)
                .map(|i| D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: sem,
                    SemanticIndex: i,
                    Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: i * 16,
                    InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
                    InstanceDataStepRate: 1,
                })
                .collect();
            let mut layout = None;
            dev.CreateInputLayout(&elems, vsb, Some(&mut layout))?;
            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend_over = None;
            dev.CreateBlendState(&bd, Some(&mut blend_over))?;
            let make_ds = |enable: bool, write: D3D11_DEPTH_WRITE_MASK, func: D3D11_COMPARISON_FUNC| {
                let dsd = D3D11_DEPTH_STENCIL_DESC {
                    DepthEnable: enable.into(),
                    DepthWriteMask: write,
                    DepthFunc: func,
                    StencilEnable: false.into(),
                    ..Default::default()
                };
                let mut out = None;
                dev.CreateDepthStencilState(&dsd, Some(&mut out))?;
                made(out)
            };
            let ds_off = make_ds(false, D3D11_DEPTH_WRITE_MASK_ZERO, D3D11_COMPARISON_ALWAYS)?;
            let ds_write = make_ds(true, D3D11_DEPTH_WRITE_MASK_ALL, D3D11_COMPARISON_LESS)?;
            let ds_test = make_ds(true, D3D11_DEPTH_WRITE_MASK_ZERO, D3D11_COMPARISON_LESS)?;
            let rd = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                ..Default::default()
            };
            let mut raster = None;
            dev.CreateRasterizerState(&rd, Some(&mut raster))?;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut samp_lin = None;
            dev.CreateSamplerState(&sd, Some(&mut samp_lin))?;
            let cbd = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            dev.CreateBuffer(&cbd, None, Some(&mut cb))?;
            let atlas = Self::tex(&dev, ATLAS, ATLAS, DXGI_FORMAT_R8_UNORM, false, None)?;
            let canvas = Self::tex(&dev, gpu::bucket(w), gpu::bucket(h), DXGI_FORMAT_R8G8B8A8_UNORM, true, None)?;
            let vb_cap = 16384;
            let vb = Self::vbuf(&dev, vb_cap)?;
            Ok(D3d11 {
                dev,
                ctx,
                state: StateCache::default(),
                vs: made(vs)?,
                ps,
                effects: 0,
                layout: made(layout)?,
                blend_over: made(blend_over)?,
                ds_off,
                ds_write,
                ds_test,
                raster: made(raster)?,
                samp_lin: made(samp_lin)?,
                cb: made(cb)?,
                vb,
                vb_cap,
                vb_used: 0,
                atlas,
                slug: None,
                canvas,
                layers: HashMap::default(),
                depths: Vec::new(),
                images: HashMap::default(),
                hdr: None,
                fmt: DXGI_FORMAT_R8G8B8A8_UNORM,
                present_ps: made(present_ps)?,
                maker: None,
                blur: Vec::new(),
                insts: Vec::new(),
                batches: Vec::new(),
                present_damage: Damage::default(),
                present_rects: Vec::new(),
                present_insts: Vec::new(),
                present_rtvs: Vec::new(),
                swap: None,
                comp: None,
                present: PresentState::NeedFull,
                latency: None,
                swap_wh: (0, 0),
                released: false,
                owed: 0,
                presented_at: std::time::Instant::now(),
                timing: Default::default(),
                adapter,
                lost: false,
                immediate: false,
                cw: w,
                ch: h,

                completion: None,
            })
        }
    }

    fn vbuf(dev: &ID3D11Device, n: usize) -> windows::core::Result<ID3D11Buffer> {
        let bytes = u32::try_from(n.saturating_mul(INST_SIZE))
            .map_err(|_| failed(format!("instance buffer too large: {n}")))?;
        let d = D3D11_BUFFER_DESC {
            ByteWidth: bytes,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut b = None;
        // SAFETY: `d` and `b` are live locals; no initial data.
        unsafe { dev.CreateBuffer(&d, None, Some(&mut b))? };
        made(b)
    }

    fn tex(
        dev: &ID3D11Device,
        w: i32,
        h: i32,
        fmt: DXGI_FORMAT,
        rt: bool,
        init: Option<(&[u8], u32)>,
    ) -> windows::core::Result<Tex> {
        let d = D3D11_TEXTURE2D_DESC {
            Width: w.max(1) as u32,
            Height: h.max(1) as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: fmt,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | if rt { D3D11_BIND_RENDER_TARGET.0 } else { 0 }) as u32,
            ..Default::default()
        };
        // The initial data is read for `Height` rows of `pitch` bytes: it must hold them.
        if let Some((p, pitch)) = init {
            if (p.len() as u64) < pitch as u64 * d.Height as u64 {
                return Err(failed(format!("texture data: {} bytes for {w}x{h} at pitch {pitch}", p.len())));
            }
        }
        // SAFETY: `d` and the out-parameters are live locals; the initial data, when given, holds
        // `Height` rows of `pitch` bytes (checked above) and outlives the call, which copies it.
        unsafe {
            let mut t = None;
            let sd = init.map(|(p, pitch)| D3D11_SUBRESOURCE_DATA {
                pSysMem: p.as_ptr() as _,
                SysMemPitch: pitch,
                SysMemSlicePitch: 0,
            });
            dev.CreateTexture2D(&d, sd.as_ref().map(|s| s as *const _), Some(&mut t))?;
            let t: ID3D11Texture2D = made(t)?;
            let mut srv = None;
            dev.CreateShaderResourceView(&t, None, Some(&mut srv))?;
            let mut rtv = None;
            if rt {
                dev.CreateRenderTargetView(&t, None, Some(&mut rtv))?;
            }
            Ok(Tex { tex: t, rtv, srv: made(srv)?, w, h })
        }
    }

    /// An image's texture: RGBA8 premultiplied, `w * 4` bytes a row, not a render target.
    fn image_tex(dev: &ID3D11Device, w: i32, h: i32, rgba: &[u8]) -> windows::core::Result<Tex> {
        Self::tex(dev, w, h, DXGI_FORMAT_R8G8B8A8_UNORM, false, Some((rgba, (w * 4) as u32)))
    }

    fn acquire_target(&mut self, w: i32, h: i32) -> windows::core::Result<Tex> {
        Self::tex(&self.dev, gpu::bucket(w), gpu::bucket(h), self.fmt, true, None)
    }

    /// Returns the index and `D16_UNORM` depth-stencil view of exact physical size `(w, h)`,
    /// creating and caching it lazily on first use.
    fn depth_view(&mut self, w: i32, h: i32) -> Option<(usize, ID3D11DepthStencilView)> {
        if let Some((idx, (_, _, dsv, _))) = self.depths.iter().enumerate().find(|(_, &(wh, _, _, _))| wh == (w, h)) {
            return Some((idx, dsv.clone()));
        }
        let d = D3D11_TEXTURE2D_DESC {
            Width: w.max(1) as u32,
            Height: h.max(1) as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_D16_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DEPTH_STENCIL.0 as u32,
            ..Default::default()
        };
        // SAFETY: `d` and the out-parameters are live locals on this thread; `self.dev` is our
        // device and owns the created texture and view.
        unsafe {
            let mut tex = None;
            self.dev.CreateTexture2D(&d, None, Some(&mut tex)).ok()?;
            let tex = made(tex).ok()?;
            let mut dsv = None;
            self.dev.CreateDepthStencilView(&tex, None, Some(&mut dsv)).ok()?;
            let dsv = made(dsv).ok()?;
            if self.depths.len() >= MAX_DEPTHS {
                self.prune_depths();
            }
            if self.depths.len() >= MAX_DEPTHS {
                let (_, _, evicted, _) = self.depths.remove(0);
                if self.state.dsv == evicted.as_raw() as usize {
                    self.unbind_targets();
                }
                self.released = true;
            }
            let idx = self.depths.len();
            self.depths.push(((w, h), tex, dsv.clone(), None));
            Some((idx, dsv))
        }
    }

    /// Drops cached depth buffers whose dimensions no longer match the canvas or any live layer.
    fn prune_depths(&mut self) {
        let prev = self.depths.len();
        let (cw, ch) = (self.canvas.w, self.canvas.h);
        let layers = &self.layers;
        let bound_dsv = self.state.dsv;
        let mut unbind = false;
        self.depths.retain(|&((dw, dh), _, ref dsv, _)| {
            let keep = (dw == cw && dh == ch) || layers.values().any(|l| l.w == dw && l.h == dh);
            if !keep && bound_dsv != 0 && dsv.as_raw() as usize == bound_dsv {
                unbind = true;
            }
            keep
        });
        if unbind {
            self.unbind_targets();
        }
        if self.depths.len() < prev {
            self.released = true;
        }
    }

    /// The swap chain's buffers in the format and colour space the output takes: half floats in
    /// scRGB on an HDR output, else RGBA8 sRGB. `false` when the swap chain cannot show that
    /// colour space.
    fn swap_format(&mut self, hdr: bool) -> bool {
        // Headless (no swap chain): only the targets change.
        let Some(sc) = self.swap.clone() else { return true };
        let (fmt, space) = if hdr {
            (DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)
        } else {
            (DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)
        };
        self.present_rtvs.clear();
        // Unbinding and clearing cached back-buffer RTVs first leaves no reference to the buffers
        // ResizeBuffers releases.
        self.unbind_targets();
        let (bw, bh) = self.swap_wh;
        // SAFETY: our swap chain, no buffer of it bound or held.
        let r = unsafe {
            sc.ResizeBuffers(0, bw as u32, bh as u32, fmt, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT)
        };
        if r.is_err() {
            self.check(r);
            return false;
        }
        self.buffers_remade();
        self.show_whole();
        let Ok(sc3) = sc.cast::<IDXGISwapChain3>() else { return !hdr };
        // SAFETY: our swap chain's colour space, asked about and set on this thread.
        let ok = unsafe {
            let flags = sc3.CheckColorSpaceSupport(space).unwrap_or(0);
            flags & DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32 != 0 && sc3.SetColorSpace1(space).is_ok()
        };
        if self.comp.is_some() {
            let r = crop(&sc, self.cw, self.ch, bw, bh);
            self.check(r);
        }
        ok
    }

    /// Takes the latency object's signals now: presents the buffers' remaking discarded never
    /// release theirs (`size_swap`).
    fn drain_latency(&mut self) {
        if let Some(h) = &self.latency {
            // SAFETY: the swap chain's own latency handle, alive with `self.swap`.
            while unsafe { windows::Win32::System::Threading::WaitForSingleObjectEx(h.0, 0, false) }
                == windows::Win32::Foundation::WAIT_OBJECT_0
            {}
        }
        self.owed = 0;
    }

    /// The HDR present: each rectangle drawn from the canvas into the back buffer by
    /// `fs_present` (decoded, scaled by `white`, SDR white over 80 nits) instead of copied.
    fn present_hdr(&mut self, bb: &ID3D11Texture2D, rects: &[Rect], white: f32) {
        let mut insts = std::mem::take(&mut self.present_insts);
        insts.clear();
        insts.extend(rects.iter().filter(|r| !r.is_empty()).map(|r| Inst {
            dst: [r.x as f32, r.y as f32, r.w as f32, r.h as f32],
            c0: [white, 0.0, 0.0, 0.0],
            ..Default::default()
        }));
        let count = insts.len() as u32;
        let start = if count == 0 { None } else { self.upload_ring(&insts) };
        self.present_insts = insts;
        let Some(start) = start else {
            return;
        };
        let (bw, bh) = self.swap_wh;
        let bb_key = bb.as_raw() as usize;
        let rtv = if let Some((_, cached)) = self.present_rtvs.iter().find(|(k, _)| *k == bb_key) {
            cached.clone()
        } else {
            let mut rtv = None;
            // SAFETY: `self.dev` is our device and `bb` a back buffer of our swap chain.
            if let Err(e) = unsafe { self.dev.CreateRenderTargetView(bb, None, Some(&mut rtv)) } {
                self.check(Err(e));
                return;
            }
            let Ok(rtv) = made(rtv) else { return };
            if self.present_rtvs.len() >= 2 {
                self.present_rtvs.remove(0);
            }
            self.present_rtvs.push((bb_key, rtv.clone()));
            rtv
        };
        let canvas_srv = self.canvas.srv.clone();
        let present_ps = self.present_ps.clone();
        self.set_cb([bw as f32, bh as f32, 0.0, 0.0]);
        self.ensure_pipeline();
        self.bind_targets(Some(&rtv), None);
        self.set_viewport(bw, bh);
        self.set_scissor(Rect::new(0, 0, bw, bh));
        self.set_depth(DepthMode::Off);
        self.set_blend(false);
        self.set_ps(&present_ps);
        self.set_srvs23(Some(&canvas_srv), None);
        // SAFETY: the immediate context through `&mut self` on this thread; `count` instances were
        // just uploaded at `start`; `bb`'s RTV and `canvas` SRV are released before `Present1`.
        unsafe {
            self.ctx.DrawInstanced(4, count, 0, start);
        }
        self.clear_srvs23();
        self.unbind_targets();
    }

    /// Updates the dynamic constant buffer when its 16-byte payload differs from the cached value.
    fn set_cb(&mut self, g: [f32; 4]) {
        let bits = g.map(f32::to_bits);
        if self.state.cb == Some(bits) {
            return;
        }
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `self.cb` is a 16-byte `D3D11_USAGE_DYNAMIC` buffer with `CPU_ACCESS_WRITE`;
        // `WRITE_DISCARD` returns writable storage for 16 bytes, unmapped before returning.
        unsafe {
            if self.ctx.Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m)).is_ok() {
                std::ptr::copy_nonoverlapping(g.as_ptr() as *const u8, m.pData as *mut u8, 16);
                self.ctx.Unmap(&self.cb, 0);
                self.state.cb = Some(bits);
            }
        }
    }

    /// Binds the constant instanced-quad pipeline state (RS, topology, input layout, VS, cb slot
    /// 0, linear sampler slot 4, atlas SRV slot 1) once per `ClearState`, and rebinds the vertex
    /// buffer only when it has been replaced.
    fn ensure_pipeline(&mut self) {
        // SAFETY: the immediate context, used only through `&mut self` on this thread; stride and
        // offset are live locals.
        unsafe {
            if !self.state.pipeline_bound {
                self.ctx.RSSetState(&self.raster);
                self.ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                self.ctx.IASetInputLayout(&self.layout);
                self.ctx.VSSetShader(&self.vs, None);
                self.ctx.VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                self.ctx.PSSetSamplers(4, Some(&[Some(self.samp_lin.clone())]));
                self.ctx.PSSetShaderResources(1, Some(&[Some(self.atlas.srv.clone())]));
                self.state.pipeline_bound = true;
            }
            let vb_key = self.vb.as_raw() as usize;
            if self.state.vb != vb_key {
                let stride = INST_SIZE as u32;
                let offset = 0u32;
                self.ctx.IASetVertexBuffers(0, 1, Some(&Some(self.vb.clone())), Some(&stride), Some(&offset));
                self.state.vb = vb_key;
            }
        }
    }

    fn unbind_targets(&mut self) {
        if self.state.rtv != 0 || self.state.dsv != 0 {
            // SAFETY: the immediate context through `&mut self` on this thread.
            unsafe { self.ctx.OMSetRenderTargets(None, None) };
            self.state.rtv = 0;
            self.state.dsv = 0;
        }
    }

    fn clear_srvs23(&mut self) {
        if self.state.srv2 != 0 || self.state.srv3 != 0 {
            // SAFETY: the immediate context through `&mut self` on this thread.
            unsafe { self.ctx.PSSetShaderResources(2, Some(&[None, None])) };
            self.state.srv2 = 0;
            self.state.srv3 = 0;
        }
    }

    fn bind_targets(&mut self, rtv: Option<&ID3D11RenderTargetView>, dsv: Option<&ID3D11DepthStencilView>) {
        let rtv_key = rtv.map_or(0, |r| r.as_raw() as usize);
        let dsv_key = dsv.map_or(0, |d| d.as_raw() as usize);
        if self.state.rtv == rtv_key && self.state.dsv == dsv_key {
            return;
        }
        // Clear dynamic SRV slots 2–3 when switching RTV to avoid RTV/SRV hazards while keeping
        // the immutable atlas SRV bound in slot 1.
        if self.state.rtv != rtv_key {
            self.clear_srvs23();
        }
        // SAFETY: the immediate context through `&mut self` on this thread; `dsv`, when present,
        // matches the bound RTV's dimensions.
        unsafe {
            match rtv {
                Some(r) => self.ctx.OMSetRenderTargets(Some(&[Some(r.clone())]), dsv),
                None => self.ctx.OMSetRenderTargets(None, dsv),
            }
        }
        self.state.rtv = rtv_key;
        self.state.dsv = dsv_key;
    }

    fn set_viewport(&mut self, w: i32, h: i32) {
        if self.state.viewport != (w, h) {
            // SAFETY: the immediate context through `&mut self` on this thread.
            unsafe { self.ctx.RSSetViewports(Some(&[viewport(w, h)])) };
            self.state.viewport = (w, h);
        }
    }

    fn set_scissor(&mut self, r: Rect) {
        if self.state.scissor != Some(r) {
            // SAFETY: the immediate context through `&mut self` on this thread.
            unsafe { self.ctx.RSSetScissorRects(Some(&[rect_of(r)])) };
            self.state.scissor = Some(r);
        }
    }

    fn set_depth(&mut self, dm: DepthMode) {
        if self.state.ds != Some(dm) {
            let ds = match dm {
                DepthMode::Off => &self.ds_off,
                DepthMode::Write => &self.ds_write,
                DepthMode::Test => &self.ds_test,
            };
            // SAFETY: the immediate context through `&mut self` on this thread.
            unsafe { self.ctx.OMSetDepthStencilState(ds, 0) };
            self.state.ds = Some(dm);
        }
    }

    fn set_blend(&mut self, blend: bool) {
        if self.state.blend != Some(blend) {
            // SAFETY: the immediate context through `&mut self` on this thread.
            unsafe { self.ctx.OMSetBlendState(blend.then_some(&self.blend_over), None, 0xffff_ffff) };
            self.state.blend = Some(blend);
        }
    }

    fn set_ps(&mut self, ps: &ID3D11PixelShader) {
        let key = ps.as_raw() as usize;
        if self.state.ps != key {
            // SAFETY: the immediate context through `&mut self` on this thread.
            unsafe { self.ctx.PSSetShader(ps, None) };
            self.state.ps = key;
        }
    }

    fn set_srvs23(&mut self, a: Option<&ID3D11ShaderResourceView>, b: Option<&ID3D11ShaderResourceView>) {
        let ak = a.map_or(0, |s| s.as_raw() as usize);
        let bk = b.map_or(0, |s| s.as_raw() as usize);
        if self.state.srv2 != ak || self.state.srv3 != bk {
            // SAFETY: the immediate context through `&mut self` on this thread.
            unsafe { self.ctx.PSSetShaderResources(2, Some(&[a.cloned(), b.cloned()])) };
            self.state.srv2 = ak;
            self.state.srv3 = bk;
        }
    }

    fn set_srv5(&mut self, s: Option<&ID3D11ShaderResourceView>) {
        let key = s.map_or(0, |v| v.as_raw() as usize);
        if self.state.srv5 != key {
            // SAFETY: the immediate context through `&mut self` on this thread.
            unsafe { self.ctx.PSSetShaderResources(5, Some(&[s.cloned()])) };
            self.state.srv5 = key;
        }
    }

    fn retire_target(&mut self, _target: Tex) {
        self.released = true;
    }

    /// Composition mode, first half: the DirectComposition device, a visual and a flip-model
    /// composition swap chain as its content. None of it needs the window, so this is the probe
    /// the window's style is chosen by (`WS_EX_NOREDIRECTIONBITMAP`, fixed at its creation): it
    /// fails where DirectComposition or `IDXGISwapChain2` is missing (RDP, VMs, old drivers).
    /// `transparent`: the canvas's alpha (premultiplied, as it is drawn) shows what is under the
    /// window (an overlay); else it is ignored.
    pub fn compose(&mut self, transparent: bool) -> windows::core::Result<()> {
        // SAFETY: DXGI and DirectComposition calls on this thread with our device; `d` is a live
        // local; the latency handle is kept with the swap chain that owns it.
        unsafe {
            let dxgi: IDXGIDevice = self.dev.cast()?;
            let device = dcomp_device(&dxgi)?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let (bw, bh) = (gpu::bucket(self.cw), gpu::bucket(self.ch));
            let d = DXGI_SWAP_CHAIN_DESC1 {
                Width: bw as u32,
                Height: bh as u32,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                // Sequential, not discard: a present copies only damage into the back buffer,
                // which must still hold the frame before the last.
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                // The only scaling a composition swap chain takes; `crop` undoes it.
                Scaling: DXGI_SCALING_STRETCH,
                AlphaMode: if transparent { DXGI_ALPHA_MODE_PREMULTIPLIED } else { DXGI_ALPHA_MODE_IGNORE },
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
                ..Default::default()
            };
            let sc = factory.CreateSwapChainForComposition(&self.dev, &d, None)?;
            let sc2: IDXGISwapChain2 = sc.cast()?;
            sc2.SetMaximumFrameLatency(1)?;
            crop(&sc, self.cw, self.ch, bw, bh)?;
            let visual = device.CreateVisual()?;
            visual.SetContent(&sc)?;
            self.comp = Some(Composition { device, visual, target: None });
            self.adopt_swap(sc, &sc2, bw, bh);
            Ok(())
        }
    }

    /// Takes `sc` (`bw`×`bh` buffers) as the swap chain frames are presented to: its latency
    /// object owes the swap chain's start signal, and the first present is whole.
    fn adopt_swap(&mut self, sc: IDXGISwapChain1, sc2: &IDXGISwapChain2, bw: i32, bh: i32) {
        // SAFETY: the swap chain was just made on this thread; its latency handle is kept with it.
        let h = unsafe { sc2.GetFrameLatencyWaitableObject() };
        self.latency = (!h.0.is_null()).then_some(Event(h));
        self.owed = 1;
        self.present_rtvs.clear();
        self.swap = Some(sc);
        self.swap_wh = (bw, bh);
        self.present = PresentState::NeedFull;
    }

    /// Composition mode, second half: shows the visual in `hwnd` (made with
    /// `WS_EX_NOREDIRECTIONBITMAP`), sized `w`x`h`.
    pub fn compose_into(&mut self, hwnd: HWND, w: i32, h: i32) -> windows::core::Result<()> {
        let Some(c) = self.comp.as_mut() else {
            return Err(failed("compose_into before compose".into()));
        };
        // SAFETY: DirectComposition calls on this thread with the caller's live window.
        unsafe {
            let target = c.device.CreateTargetForHwnd(hwnd, true)?;
            target.SetRoot(&c.visual)?;
            c.device.Commit()?;
            c.target = Some((target, hwnd));
        }
        Backend::resize(self, w, h);
        Ok(())
    }

    /// The buffer size of the composition swap chain for a `w`x`h` window. Buffers are kept
    /// while they fit and are not more than twice too large, else made in 256-px buckets.
    /// During a live resize (`immediate`) they never shrink, and when they must grow they grow
    /// to the monitor at once: a drag reallocates at most once. (Each reallocation made that
    /// step's present wait 5-7 ms on a 2560x1440 240 Hz laptop, holding a drag to ~60 steps/s.)
    /// `trim` takes them back to the window's bucket after.
    fn composition_size(&self, w: i32, h: i32) -> (i32, i32) {
        let (bw, bh) = self.swap_wh;
        let inside = w <= bw && h <= bh;
        if (inside && self.immediate) || gpu::fits((bw, bh), w, h) {
            (bw, bh)
        } else if self.immediate {
            let hwnd = self.comp.as_ref().and_then(|c| c.target.as_ref()).map(|t| t.1).unwrap_or_default();
            let (mw, mh) = monitor_size(hwnd);
            (gpu::bucket(w).max(mw).max(bw), gpu::bucket(h).max(mh).max(bh))
        } else {
            (gpu::bucket(w), gpu::bucket(h))
        }
    }

    /// Makes the swap chain's buffers `bw`x`bh` (when they are not) and shows the canvas's
    /// `cw`x`ch` of them.
    fn size_swap(&mut self, bw: i32, bh: i32) {
        let Some(sc) = self.swap.clone() else {
            return;
        };
        if (bw, bh) != self.swap_wh {
            self.present_rtvs.clear();
            // Unbinding and clearing cached back-buffer RTVs first leaves no reference to the
            // buffers ResizeBuffers releases.
            self.unbind_targets();
            // SAFETY: our swap chain, no buffer of it bound or held (just unbound).
            let r = unsafe {
                sc.ResizeBuffers(
                    0,
                    bw as u32,
                    bh as u32,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                )
            };
            let ok = r.is_ok();
            self.check(r);
            if !ok {
                return;
            }
            self.swap_wh = (bw, bh);
            self.buffers_remade();
        }
        if self.comp.is_some() {
            let r = crop(&sc, self.cw, self.ch, self.swap_wh.0, self.swap_wh.1);
            self.check(r);
        }
        self.show_whole();
    }

    /// The swap chain's buffers were made again: the old ones are let go (flushed at the frame's
    /// end), the new ones hold nothing until the canvas is presented into them, and the latency
    /// object's count starts again. The presents queued before were discarded with the old
    /// buffers, and some never release the latency object; counting them would hold every frame
    /// that follows (the modal loop's gate waited for good: an animation froze while the border
    /// was held still). What has been released is consumed now; the count starts again from the
    /// next present.
    fn buffers_remade(&mut self) {
        self.present_rtvs.clear();
        self.released = true;
        self.present = PresentState::Unshown;
        self.drain_latency();
    }

    /// The next present shows the whole canvas, not damage.
    fn show_whole(&mut self) {
        if !matches!(self.present, PresentState::Unshown) {
            self.present = PresentState::NeedFull;
        }
    }

    /// Window mode: flip-model swap chain with a frame-latency waitable object.
    pub fn attach(&mut self, hwnd: HWND, w: i32, h: i32) -> windows::core::Result<()> {
        // SAFETY: DXGI calls on this thread with our device and the caller's live window; `d` is
        // a live local; the latency handle is kept with the swap chain that owns it.
        unsafe {
            let dxgi: IDXGIDevice = self.dev.cast()?;
            let adapter = dxgi.GetAdapter()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;
            let (bw, bh) = (w.max(1), h.max(1));
            let d = DXGI_SWAP_CHAIN_DESC1 {
                Width: bw as u32,
                Height: bh as u32,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                // While the border moves ahead of the next present, DWM shows the last frame
                // anchored top-left instead of stretched.
                Scaling: DXGI_SCALING_NONE,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
                ..Default::default()
            };
            let sc = factory.CreateSwapChainForHwnd(&self.dev, hwnd, &d, None, None)?;
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            let sc2: IDXGISwapChain2 = sc.cast()?;
            sc2.SetMaximumFrameLatency(1)?;
            self.adopt_swap(sc, &sc2, bw, bh);
            Ok(())
        }
    }

    fn target_tex(&self, t: Target) -> Option<&Tex> {
        match t {
            Target::Canvas => Some(&self.canvas),
            Target::Layer(id) => self.layers.get(&id),
        }
    }

    fn srv(&self, t: TexRef) -> Option<&ID3D11ShaderResourceView> {
        match t {
            TexRef::None => None,
            TexRef::Layer(id) => self.layers.get(&id).map(|t| &t.srv),
            TexRef::Image(id) => self.images.get(&id).map(|e| &e.sdr.srv),
            TexRef::ImageHdr(id) => self.images.get(&id).map(|e| &e.hdr.as_ref().unwrap_or(&e.sdr).srv),
        }
    }

    /// Blurs the target under one Backdrop instance and draws the material over it. Appends its
    /// pass and material instances to the persistent instance ring (`NO_OVERWRITE`) so `draw`'s
    /// already-uploaded instances stay intact; leaves the pipeline as `draw` set it.
    fn backdrop(
        &mut self,
        target: Target,
        tw: i32,
        th: i32,
        clip: Rect,
        i: &Inst,
        dsv: Option<&ID3D11DepthStencilView>,
    ) {
        let (rect, levels, extent) = gpu::backdrop_of(i);
        let region = backdrop_region(rect, extent, clip.intersect(&Rect::new(0, 0, tw, th)));
        if region.is_empty() {
            return;
        }
        let Some((src, rtv_target)) = self.target_tex(target).map(|t| (t.tex.clone(), t.rtv.clone())) else { return };
        let levels = levels.min(6);
        let (sizes_arr, sizes_len) = kawase_sizes(region.w, region.h, levels);
        let sizes = &sizes_arr[..sizes_len];
        // Grow the chain to fit.
        for (k, &(w, h)) in sizes.iter().enumerate() {
            // Same reuse rule as the canvas: a chain grown for a large window is let go when the
            // window shrinks to under half of it, instead of being held for good.
            let fits_k = self.blur.get(k).is_some_and(|t| fits(t, w, h));
            if !fits_k {
                if let Ok(t) = self.acquire_target(w, h) {
                    if k < self.blur.len() {
                        let old = std::mem::replace(&mut self.blur[k], t);
                        self.retire_target(old);
                    } else {
                        self.blur.push(t);
                    }
                } else {
                    return;
                }
            }
        }
        // Upload all Kawase passes and the final material instance in one ring append.
        let mut pass_insts = [Inst::default(); 13];
        let mut pass_count = 0usize;
        for (from, to, _) in kawase_passes(levels) {
            pass_insts[pass_count] = gpu::kawase_pass(sizes, from, to);
            pass_count += 1;
        }
        pass_insts[pass_count] = *i;
        let Some(start) = self.upload_ring(&pass_insts[..=pass_count]) else {
            return;
        };
        let b = box_of(region);
        self.clear_srvs23();
        self.unbind_targets();
        // SAFETY: the immediate context, used only through `&mut self` on this thread; `b` lies
        // inside the target (`region` is clipped to it) and level 0 was grown to hold it.
        unsafe {
            self.ctx.CopySubresourceRegion(&self.blur[0].tex, 0, 0, 0, 0, &src, 0, Some(&b));
        }
        // The passes: one full-level quad each, no blending.
        for (idx, (from, to, up)) in kawase_passes(levels).enumerate() {
            let (w, h) = sizes[to];
            let kind = if up { gpu::K_UP } else { gpu::K_DOWN };
            self.draw_one_at(start + idx as u32, to, w, h, kind, from);
        }
        // Back to the target; the material reads level 0 at (p - region origin).
        let blur0_srv = self.blur[0].srv.clone();
        let backdrop_ps = self.builtin(gpu::K_BACKDROP).clone();
        self.bind_targets(rtv_target.as_ref(), dsv);
        self.set_depth(DepthMode::Off);
        self.set_viewport(tw, th);
        self.set_scissor(clip);
        self.set_cb([tw as f32, th as f32, region.x as f32, region.y as f32]);
        self.set_blend(true);
        self.set_ps(&backdrop_ps);
        self.set_srvs23(Some(&blur0_srv), None);
        // SAFETY: the immediate context as above; the material instance was uploaded at
        // `start + pass_count`.
        unsafe {
            self.ctx.DrawInstanced(4, 1, 0, start + pass_count as u32);
        }
        // Restore `draw`'s constants; its instances remain live in the ring buffer.
        self.set_cb([tw as f32, th as f32, 0.0, 0.0]);
    }

    /// Draws the already-uploaded instance at `start` into blur level `to` (viewport w×h) reading
    /// level `from`.
    fn draw_one_at(&mut self, start: u32, to: usize, w: i32, h: i32, kind: u8, from: usize) {
        let to_rtv = self.blur[to].rtv.clone();
        let from_srv = self.blur[from].srv.clone();
        let ps = self.builtin(kind).clone();
        self.bind_targets(to_rtv.as_ref(), None);
        self.set_depth(DepthMode::Off);
        self.set_cb([w as f32, h as f32, 0.0, 0.0]);
        self.set_viewport(w, h);
        self.set_scissor(Rect::new(0, 0, w, h));
        self.set_blend(gpu::blends(kind));
        self.set_ps(&ps);
        self.set_srvs23(Some(&from_srv), None);
        // SAFETY: the immediate context, used only through `&mut self` on this thread; one
        // instance was already uploaded at `start`.
        unsafe {
            self.ctx.DrawInstanced(4, 1, 0, start);
        }
    }

    /// Ensures the instance ring buffer has room for `count` contiguous instances without wrapping
    /// mid-draw: grows the buffer if `count > vb_cap`, or resets the cursor to 0 (causing the next
    /// `upload_ring` to `WRITE_DISCARD`) if the tail cannot fit `count`.
    fn reserve_ring(&mut self, count: usize) -> bool {
        if count > self.vb_cap {
            let cap = count.next_power_of_two().max(16384);
            let Ok(vb) = Self::vbuf(&self.dev, cap) else { return false };
            self.vb = vb;
            self.vb_cap = cap;
            self.vb_used = 0;
            let stride = INST_SIZE as u32;
            let offset = 0u32;
            // SAFETY: the immediate context, used only through `&mut self` on this thread;
            // stride and offset are live locals.
            unsafe { self.ctx.IASetVertexBuffers(0, 1, Some(&Some(self.vb.clone())), Some(&stride), Some(&offset)) };
            self.state.vb = self.vb.as_raw() as usize;
        } else if count > self.vb_cap.saturating_sub(self.vb_used) {
            self.vb_used = 0;
        }
        true
    }

    /// Appends `insts` to the persistent instance ring buffer and returns the
    /// `StartInstanceLocation` offset where they were written. Uses `WRITE_DISCARD` only when
    /// starting at offset 0 and `WRITE_NO_OVERWRITE` for every subsequent append in the cycle.
    fn upload_ring(&mut self, insts: &[Inst]) -> Option<u32> {
        if insts.is_empty() {
            return Some(self.vb_used as u32);
        }
        if !self.reserve_ring(insts.len()) {
            return None;
        }
        let first = self.vb_used;
        let map = if first == 0 { D3D11_MAP_WRITE_DISCARD } else { D3D11_MAP_WRITE_NO_OVERWRITE };
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `reserve_ring` ensured `first + insts.len() <= self.vb_cap` and `self.vb` holds
        // `vb_cap * INST_SIZE` bytes; when `first > 0`, `WRITE_NO_OVERWRITE` writes strictly past
        // all previously drawn instances in this ring cycle; the buffer is unmapped before draw.
        unsafe {
            if self.ctx.Map(&self.vb, 0, map, 0, Some(&mut m)).is_err() {
                return None;
            }
            let dst = (m.pData as *mut u8).add(first * INST_SIZE);
            std::ptr::copy_nonoverlapping(insts.as_ptr() as *const u8, dst, insts.len() * INST_SIZE);
            self.ctx.Unmap(&self.vb, 0);
        }
        self.vb_used = first + insts.len();
        Some(first as u32)
    }

    /// A built-in program's shader: `new` fails unless every one of them compiled.
    fn builtin(&self, kind: u8) -> &ID3D11PixelShader {
        self.ps[kind as usize].as_ref().expect("built-in shaders are compiled by `new`")
    }

    fn check(&mut self, r: windows::core::Result<()>) {
        if let Err(e) = r {
            let c = e.code();
            if c == DXGI_ERROR_DEVICE_REMOVED || c == DXGI_ERROR_DEVICE_RESET || c == DXGI_ERROR_DEVICE_HUNG {
                self.lost = true;
            }
        }
    }
}

impl Backend for D3d11 {
    fn name(&self) -> &'static str {
        "d3d11"
    }
    fn resize(&mut self, w: i32, h: i32) {
        if !fits(&self.canvas, w, h) {
            match self.acquire_target(w, h) {
                Ok(t) => {
                    let old = std::mem::replace(&mut self.canvas, t);
                    self.retire_target(old);
                    self.prune_depths();
                }
                Err(e) => {
                    self.check(Err(e));
                    return;
                }
            }
        }
        self.cw = w;
        self.ch = h;
        // A window swap chain's buffers are exactly the window: DWM stretches a smaller source
        // region (`SetSourceSize`) over them under every scaling mode, `DXGI_SCALING_NONE`
        // included. A composition swap chain's are larger and cropped (`composition_size`). The
        // memory a long drag used to pile up is held by flushing after each reallocation and by
        // gating the modal loop's frames on the last present (win32.rs).
        let (bw, bh) = if self.comp.is_some() { self.composition_size(w, h) } else { (w.max(1), h.max(1)) };
        self.size_swap(bw, bh);
    }
    fn atlas_size(&self) -> i32 {
        ATLAS
    }
    fn upload_atlas(&mut self, r: Rect, atlas: &[u8], aw: i32) {
        let b = box_of(r);
        // The update reads `r.h` rows of `aw` pixels from `r`'s first one: `atlas` must hold them.
        if !atlas_rows_fit(r, aw, atlas.len()) {
            return;
        }
        let first = (r.y * aw + r.x) as usize;
        // SAFETY: `r`'s rows lie inside `atlas` (checked above); the update copies them before
        // returning, on the immediate context through `&mut self`.
        unsafe {
            let p = atlas.as_ptr().add(first);
            self.ctx.UpdateSubresource(&self.atlas.tex, 0, Some(&b), p as _, aw as u32, 0);
        }
    }
    fn upload_slug(&mut self, y0: i32, y1: i32, data: &[[f32; 4]], width: i32) {
        use crate::render::slug::{SLUG_TEX_H, SLUG_TEX_W};
        if width != SLUG_TEX_W || y0 < 0 || y1 <= y0 || y1 > SLUG_TEX_H {
            return;
        }
        let start = (y0 as usize).saturating_mul(SLUG_TEX_W as usize);
        let end = (y1 as usize).saturating_mul(SLUG_TEX_W as usize);
        if end > data.len() {
            return;
        }
        if self.slug.is_none() {
            let Ok(t) = Self::tex(&self.dev, SLUG_TEX_W, SLUG_TEX_H, DXGI_FORMAT_R32G32B32A32_FLOAT, false, None)
            else {
                return;
            };
            self.slug = Some(t);
        }
        let Some(slug) = &self.slug else { return };
        let b = D3D11_BOX { left: 0, top: y0 as u32, front: 0, right: SLUG_TEX_W as u32, bottom: y1 as u32, back: 1 };
        // SAFETY: `y0..y1` lies within `[0, SLUG_TEX_H]` and `data[start..end]` holds
        // `(y1 - y0) * SLUG_TEX_W` `[f32; 4]` texels (16 bytes each), checked above; the
        // immediate context is accessed through `&mut self` on this thread and copies before
        // returning.
        unsafe {
            let ptr = data[start..].as_ptr() as *const std::ffi::c_void;
            self.ctx.UpdateSubresource(&slug.tex, 0, Some(&b), ptr, (SLUG_TEX_W * 16) as u32, 0);
        }
    }
    fn layer_alloc(&mut self, id: u32, w: i32, h: i32) {
        if self.layers.get(&id).is_some_and(|t| fits(t, w, h)) {
            return;
        }
        // Allocation invalidates contents. The tree schedules one full logical-layer draw,
        // whose first operation clears it; clearing the entire bucket here duplicates that work.
        if let Ok(t) = self.acquire_target(w, h) {
            if let Some(old) = self.layers.insert(id, t) {
                self.retire_target(old);
                self.prune_depths();
            }
        }
    }
    fn layer_free(&mut self, id: u32) {
        if let Some(old) = self.layers.remove(&id) {
            self.retire_target(old);
            self.prune_depths();
        }
    }
    fn image_upload(&mut self, id: u32, w: i32, h: i32, rgba: &[u8]) {
        if let Ok(sdr) = Self::image_tex(&self.dev, w, h, rgba) {
            if let Some(old) = self.images.insert(id, ImageEntry { sdr, hdr: None }) {
                self.retire_target(old.sdr);
                if old.hdr.is_some() {
                    self.released = true;
                }
            }
        }
    }
    fn image_make(&mut self, img: &crate::image::ImageHandle, wake: Option<&Wake>) {
        let (id, w, h) = (img.id(), img.width(), img.height());
        if let Some(wake) = wake.filter(|_| make_apart(w, h)) {
            if self.maker.is_none() {
                self.maker = Maker::start(&self.dev);
            }
            let headroom = self.hdr.map(|o| o.headroom()).filter(|_| img.has_gain_map());
            if let Some(m) = &mut self.maker {
                let gen = m.next_gen;
                m.next_gen = m.next_gen.wrapping_add(1).max(1);
                if m.jobs.send((img.clone(), gen, wake.clone(), headroom)).is_ok() {
                    m.making.insert(id, gen);
                    return;
                }
            }
        }
        if let Ok(sdr) = Self::image_tex(&self.dev, w, h, img.pixels()) {
            let hdr = self.hdr.and_then(|o| hdr_tex(&self.dev, img, o.headroom()));
            if let Some(old) = self.images.insert(id, ImageEntry { sdr, hdr }) {
                self.retire_target(old.sdr);
                if old.hdr.is_some() {
                    self.released = true;
                }
            }
        }
    }
    fn images_made(&mut self, made: &mut Vec<u32>) {
        let Some(m) = &mut self.maker else { return };
        while let Ok((id, gen, t)) = m.done.try_recv() {
            if m.making.get(&id).copied() != Some(gen) {
                continue;
            }
            m.making.remove(&id);
            if let Some(Made(t, hdr)) = t {
                // Made for an output that is still HDR (a switch since has every image made
                // again: `set_output`).
                let hdr = hdr.filter(|_| self.hdr.is_some());
                // `retire_target`'s, written out: `m` holds the maker.
                if self.images.insert(id, ImageEntry { sdr: t, hdr }).is_some() {
                    self.released = true;
                }
                made.push(id);
            }
        }
    }
    fn image_free(&mut self, id: u32) {
        if let Some(m) = &mut self.maker {
            m.making.remove(&id);
        }
        if let Some(old) = self.images.remove(&id) {
            self.retire_target(old.sdr);
            if old.hdr.is_some() {
                self.released = true;
            }
        }
    }
    fn set_output(&mut self, hdr: Option<HdrOutput>) -> bool {
        if hdr == self.hdr {
            return false;
        }
        let mut hdr = hdr;
        let half = |h: &Option<HdrOutput>| {
            if h.is_some() {
                DXGI_FORMAT_R16G16B16A16_FLOAT
            } else {
                DXGI_FORMAT_R8G8B8A8_UNORM
            }
        };
        if half(&hdr) != self.fmt && !self.swap_format(hdr.is_some()) && hdr.is_some() {
            // The swap chain cannot show scRGB here: SDR, as it was.
            eprintln!("novaui[d3d11]: the swap chain cannot show scRGB; the output is drawn as SDR");
            if !self.swap_format(false) {
                self.lost = true;
                return false;
            }
            hdr = None;
        }
        if hdr == self.hdr {
            return false;
        }
        let fmt = half(&hdr);
        if fmt != self.fmt {
            let old_fmt = self.fmt;
            self.fmt = fmt;
            // Targets in the new format; the tree allocates and draws them all again.
            match self.acquire_target(self.cw, self.ch) {
                Ok(t) => {
                    let old = std::mem::replace(&mut self.canvas, t);
                    self.retire_target(old);
                }
                Err(e) => {
                    self.fmt = old_fmt;
                    self.check(Err(e));
                    self.lost = true;
                    return false;
                }
            }
            for (_, t) in std::mem::take(&mut self.layers) {
                self.retire_target(t);
            }
            for t in std::mem::take(&mut self.blur) {
                self.retire_target(t);
            }
            self.prune_depths();
        }
        self.hdr = hdr;
        // Renditions are made for one headroom: the tree uploads every image again.
        for e in self.images.values_mut() {
            if e.hdr.take().is_some() {
                self.released = true;
            }
        }
        if let Some(m) = &mut self.maker {
            m.making.clear();
        }
        self.present = PresentState::NeedFull;
        true
    }
    fn end_frame(&mut self) {
        if matches!(self.present, PresentState::Unshown) {
            // New buffers hold nothing yet; the canvas holds the whole last frame.
            self.present(&[]);
        }
        self.timing.end(&self.ctx);
        if std::mem::take(&mut self.released) {
            // SAFETY: the immediate context through `&mut self`, on this thread.
            unsafe { self.ctx.Flush() };
        }
    }
    fn trim(&mut self) {
        // Release cached depth buffers and blur scratch targets before trimming driver pools.
        self.depths.clear();
        if !self.blur.is_empty() {
            self.blur.clear();
            self.released = true;
        }
        // Released render targets stay in the driver's pools until it is told to let them go:
        // after a resize that ends smaller, the memory of the larger size is otherwise kept.
        self.release_pools();
        // A live resize grew the composition buffers to the monitor; the window has been still
        // for a while (a trim follows the last resize), so they go back to its bucket.
        if self.comp.is_some() && !self.immediate {
            let (bw, bh) = self.composition_size(self.cw, self.ch);
            self.size_swap(bw, bh);
        }
    }
    fn release_pools(&mut self) {
        // SAFETY: the immediate context through `&mut self`, on this thread; the state cache is
        // reset immediately after `ClearState` so the next draw rebinds everything it needs.
        unsafe {
            self.ctx.ClearState();
            self.ctx.Flush();
            if let Ok(d) = self.dev.cast::<IDXGIDevice3>() {
                d.Trim();
            }
        }
        self.state.reset();
    }
    fn gpu_timing(&mut self, on: bool) {
        self.timing.set_on(&self.ctx, on);
    }
    fn gpu_frames(&mut self, out: &mut Vec<u32>) {
        self.timing.finished(&self.ctx, out);
    }
    fn draw(&mut self, target: Target, clip: Rect, off: (i32, i32), clear: Color, draws: &[Draw]) {
        self.timing.begin(&self.dev, &self.ctx);
        // A program that does not compile here has its draws skipped (no shader); the rest of the
        // frame is drawn.
        for (_, p) in crate::image::effect::added_since(&mut self.effects) {
            let shader = compile(p.gpu.hlsl, gpu::EFFECT_ENTRY, "ps_5_0").and_then(|b| {
                let mut p = None;
                // SAFETY: `b` is compiled bytecode; `p` a live out-parameter.
                unsafe { self.dev.CreatePixelShader(&b, None, Some(&mut p))? };
                made(p)
            });
            if let Err(err) = &shader {
                eprintln!("novaui[d3d11] image effect {}: {err}", p.name);
            }
            self.ps.push(shader.ok());
        }
        let Some(tt) = self.target_tex(target) else { return };
        let (tw, th, tt_rtv) = (tt.w, tt.h, tt.rtv.clone());
        let clip = clip.intersect(&Rect::new(0, 0, tw, th));
        if clip.is_empty() {
            return;
        }
        let clear = target.clear(clear);
        let mut insts = std::mem::take(&mut self.insts);
        let mut batches = std::mem::take(&mut self.batches);
        gpu::encode(clear, clip, off, draws, true, &mut insts, &mut batches);
        let want_depth = batches.iter().any(|b| b.depth != DepthMode::Off);
        let dsv_entry = if want_depth {
            match self.depth_view(tw, th) {
                Some(d) => Some(d),
                None => {
                    // Depth allocation failed: re-encode in pure painter's order so no
                    // front-to-back opaque pass executes without a depth buffer.
                    gpu::encode(clear, clip, off, draws, false, &mut insts, &mut batches);
                    None
                }
            }
        } else {
            None
        };
        let dsv_idx = dsv_entry.as_ref().map(|(i, _)| *i);
        let dsv = dsv_entry.map(|(_, d)| d);
        let backdrop_extra: usize = batches
            .iter()
            .filter(|b| b.kind == gpu::K_BACKDROP)
            .map(|b| {
                let (_, levels, _) = gpu::backdrop_of(&insts[b.first as usize]);
                2 * usize::from(levels.min(6)) + 1
            })
            .sum();
        let total_needed = insts.len().saturating_add(backdrop_extra);
        let base = if self.reserve_ring(total_needed) { self.upload_ring(&insts) } else { None };
        let Some(base) = base else {
            self.insts = insts;
            self.batches = batches;
            return;
        };
        let has_slug = batches.iter().any(|b| b.kind == gpu::K_SLUG);
        self.set_cb([tw as f32, th as f32, 0.0, 0.0]);
        self.ensure_pipeline();
        self.bind_targets(tt_rtv.as_ref(), dsv.as_ref());
        self.set_viewport(tw, th);
        self.set_scissor(clip);
        if has_slug {
            if let Some(slug) = self.slug.as_ref().map(|s| s.srv.clone()) {
                self.set_srv5(Some(&slug));
            }
        }
        for b in &batches {
            if b.kind == gpu::K_BACKDROP {
                let i = insts[b.first as usize];
                self.backdrop(target, tw, th, clip, &i, dsv.as_ref());
                continue;
            }
            if b.kind == gpu::K_SLUG && self.slug.is_none() {
                continue;
            }
            if b.clear_depth {
                if let (Some(idx), Some(d)) = (dsv_idx, dsv.as_ref()) {
                    let needs_clear = match &self.depths[idx].3 {
                        None => true,
                        Some(written) => written.as_slice().iter().any(|r| !r.intersect(&clip).is_empty()),
                    };
                    if needs_clear {
                        // SAFETY: the immediate context through `&mut self` on this thread; `d`
                        // matches `(tw, th)` and is currently bound.
                        unsafe {
                            self.ctx.ClearDepthStencilView(d, D3D11_CLEAR_DEPTH.0, 1.0, 0);
                        }
                        let mut dmg = Damage::default();
                        dmg.add(clip);
                        self.depths[idx].3 = Some(dmg);
                    } else if let Some(written) = &mut self.depths[idx].3 {
                        written.add(clip);
                    }
                }
            }
            let Some(ps) = self.ps[b.kind as usize].clone() else { continue };
            if let Target::Layer(self_id) = target {
                if b.tex.0 == TexRef::Layer(self_id) || b.tex.1 == TexRef::Layer(self_id) {
                    continue;
                }
            }
            let a = self.srv(b.tex.0).cloned();
            let bb = self.srv(b.tex.1).cloned();
            if !gpu::drawable(b.tex, |t| if t == b.tex.0 { a.is_some() } else { bb.is_some() }) {
                continue;
            }
            let dm = if dsv.is_some() { b.depth } else { DepthMode::Off };
            self.set_depth(dm);
            self.set_blend(gpu::blends(b.kind));
            self.set_ps(&ps);
            self.set_srvs23(a.as_ref(), bb.as_ref());
            // SAFETY: the immediate context through `&mut self` on this thread; instances
            // `base + b.first .. base + b.first + b.count` were uploaded into the bound VB.
            unsafe {
                self.ctx.DrawInstanced(4, b.count, 0, base + b.first);
            }
        }
        self.insts = insts;
        self.batches = batches;
    }
    fn present(&mut self, damage: &[Rect]) {
        // The frame's drawing is timed, not the copy to the swap chain's buffer: that waits on
        // the compositor giving the buffer back, which is not the frame's cost.
        self.timing.end(&self.ctx);
        let Some(sc) = self.swap.clone() else {
            return;
        };
        // SAFETY: our swap chain and immediate context through `&mut self`, on this thread; each
        // copy box lies inside both the canvas and the back buffer (damage is clipped to the
        // window); `self.present_rects` outlives Present1, which reads `DirtyRectsCount`
        // rectangles from it.
        unsafe {
            let bb: ID3D11Texture2D = match sc.GetBuffer(0) {
                Ok(b) => b,
                Err(e) => {
                    self.check(Err(e));
                    return;
                }
            };
            let full = [Rect::new(0, 0, self.cw, self.ch)];
            let prev_state = std::mem::replace(&mut self.present, PresentState::NeedFull);
            let (whole, mut prev_damage) = match prev_state {
                PresentState::Unshown | PresentState::NeedFull => (true, Vec::new()),
                PresentState::Incremental(prev) => (false, prev),
            };
            let mut both = std::mem::take(&mut self.present_damage);
            both.clear();
            if !whole {
                for r in damage.iter().chain(prev_damage.iter()) {
                    both.add(*r);
                }
            }
            let rects: &[Rect] = if whole { &full } else { both.as_slice() };
            if let Some(o) = self.hdr {
                self.present_hdr(&bb, rects, o.sdr_white / 80.0);
            } else {
                for r in rects {
                    if r.is_empty() {
                        continue;
                    }
                    self.ctx.CopySubresourceRegion(
                        &bb,
                        0,
                        r.x as u32,
                        r.y as u32,
                        0,
                        &self.canvas.tex,
                        0,
                        Some(&box_of(*r)),
                    );
                }
            }
            self.present_damage = both;
            self.present_rects.clear();
            if !whole {
                self.present_rects.extend(damage.iter().map(|r| rect_of(*r)));
            }
            let params = DXGI_PRESENT_PARAMETERS {
                DirtyRectsCount: self.present_rects.len() as u32,
                pDirtyRects: if self.present_rects.is_empty() {
                    std::ptr::null_mut()
                } else {
                    self.present_rects.as_ptr() as *mut _
                },
                ..Default::default()
            };
            // A live move / size presents at once (vsync there held the border back a frame).
            let hr = sc.Present1(if self.immediate { 0 } else { 1 }, DXGI_PRESENT(0), &params);
            self.check(hr.ok());
            prev_damage.clear();
            if whole {
                prev_damage.extend_from_slice(&full);
            } else {
                prev_damage.extend_from_slice(damage);
            }
            self.present = PresentState::Incremental(prev_damage);
            if std::mem::take(&mut self.released) {
                self.ctx.Flush();
            }
            self.owed = self.owed.saturating_add(1);
            self.presented_at = std::time::Instant::now();
        }
    }
    /// Consumes every owed signal: the ones of presents that already retired return at once,
    /// the last waits until the newest present retires (the queue has room).
    fn wait_frame(&mut self) {
        let Some(h) = &self.latency else { return };
        while self.owed > 0 {
            // Bounded: a throttled compositor (resize, occlusion) must not stall input. A wait
            // that times out gives up on the rest (a signal that will not come).
            // SAFETY: the swap chain's own latency handle, alive with `self.swap`.
            let r = unsafe { windows::Win32::System::Threading::WaitForSingleObjectEx(h.0, 34, true) };
            self.owed -= 1;
            if r != windows::Win32::Foundation::WAIT_OBJECT_0 {
                self.owed = 0;
            }
        }
    }
    /// Consumes the owed signals that are already there, without blocking; ready when none is
    /// left. A signal is a hint, never a condition that can hold frames for good: one still
    /// missing 34 ms after the newest present (the bound `wait_frame` gives up at) is taken as
    /// lost, and the frame goes.
    fn frame_ready(&mut self) -> bool {
        let Some(h) = &self.latency else { return true };
        while self.owed > 0 {
            // SAFETY: the swap chain's own latency handle, alive with `self.swap`.
            let r = unsafe { windows::Win32::System::Threading::WaitForSingleObjectEx(h.0, 0, false) };
            if r != windows::Win32::Foundation::WAIT_OBJECT_0 {
                if self.presented_at.elapsed() >= std::time::Duration::from_millis(34) {
                    self.owed = 0;
                    return true;
                }
                return false;
            }
            self.owed -= 1;
        }
        true
    }
    fn adapter(&self) -> String {
        self.adapter.clone()
    }
    #[cfg(test)]
    fn resources(&self) -> Option<BackendResources> {
        let px = if self.hdr.is_some() { 8 } else { 4 };
        let rgba_bytes = |t: &Tex| t.w as u64 * t.h as u64 * px;
        let atlas_bytes = self.atlas.w as u64 * self.atlas.h as u64;
        let canvas_bytes = rgba_bytes(&self.canvas);
        let layer_bytes = self.layers.values().map(rgba_bytes).sum::<u64>();
        let image_bytes = self.images.values().map(|e| rgba_bytes(&e.sdr)).sum::<u64>();
        let scratch_bytes = self.blur.iter().map(rgba_bytes).sum::<u64>();
        let texture_bytes = atlas_bytes + canvas_bytes + layer_bytes + image_bytes + scratch_bytes;
        Some(BackendResources { texture_bytes, canvas_bytes, atlas_bytes, layer_bytes, image_bytes, scratch_bytes })
    }
    fn set_immediate(&mut self, on: bool) {
        self.immediate = on;
    }
    fn lost(&self) -> bool {
        self.lost
    }
    fn finish(&mut self) {
        use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        // SAFETY: our device and immediate context through `&mut self`, on this thread; the
        // fence, its context and event are this device's and live in `self.completion` across
        // the wait; GetData writes the event query's 4-byte BOOL into `done`.
        unsafe {
            if self.completion.is_none() {
                let fence = (|| {
                    let dev = self.dev.cast::<ID3D11Device5>().ok()?;
                    let ctx = self.ctx.cast::<ID3D11DeviceContext4>().ok()?;
                    let mut fence: Option<ID3D11Fence> = None;
                    dev.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence).ok()?;
                    let event = Event(CreateEventW(None, false, false, None).ok()?);
                    Some(Completion::Fence { fence: fence?, ctx, event, value: 0 })
                })();
                self.completion = match fence {
                    Some(f) => Some(f),
                    None => {
                        let d = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
                        let mut q = None;
                        if self.dev.CreateQuery(&d, Some(&mut q)).is_err() {
                            self.lost = true;
                            return;
                        }
                        q.map(Completion::Query)
                    }
                };
            }
            match &mut self.completion {
                None => {}
                Some(Completion::Fence { fence, ctx, event, value }) => {
                    *value += 1;
                    let v = *value;
                    if ctx.Signal(&*fence, v).is_err() {
                        self.lost = true;
                        return;
                    }
                    self.ctx.Flush();
                    if fence.GetCompletedValue() >= v {
                        return;
                    }
                    if fence.SetEventOnCompletion(v, event.0).is_err() {
                        self.lost = true;
                        return;
                    }
                    // Sleeps until the GPU reaches the signal. A removed device completes its
                    // fences, which sets the event too; the timeout only rechecks.
                    loop {
                        let w = WaitForSingleObject(event.0, 1000);
                        if w == WAIT_OBJECT_0 || fence.GetCompletedValue() >= v {
                            break;
                        }
                        if w != WAIT_TIMEOUT || self.dev.GetDeviceRemovedReason().is_err() {
                            self.lost = true;
                            break;
                        }
                    }
                }
                Some(Completion::Query(q)) => {
                    // This path waits to completion, so the query can be reused on the next call.
                    let q = q.clone();
                    self.ctx.End(&q);
                    self.ctx.Flush();
                    let mut done = 0i32;
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                    loop {
                        if let Err(e) = self.ctx.GetData(&q, Some(&mut done as *mut _ as _), 4, 0) {
                            self.check(Err(e));
                            return;
                        }
                        if done != 0 {
                            break;
                        }
                        if std::time::Instant::now() >= deadline || self.dev.GetDeviceRemovedReason().is_err() {
                            self.lost = true;
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_micros(250));
                    }
                }
            }
        }
    }
    fn readback(&mut self) -> Vec<u32> {
        let (w, h) = (self.cw, self.ch);
        // SAFETY: our device and immediate context through `&mut self`, on this thread; the
        // staging texture is w×h RGBA8, mapped for reading: each row read is `w * 4` bytes at
        // its `RowPitch` offset, inside the mapping, and read before Unmap.
        unsafe {
            let d = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: self.fmt,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut s = None;
            let s: ID3D11Texture2D = match self.dev.CreateTexture2D(&d, None, Some(&mut s)).and_then(|()| made(s)) {
                Ok(s) => s,
                Err(e) => {
                    self.check(Err(e));
                    return Vec::new();
                }
            };
            let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: w as u32, bottom: h as u32, back: 1 };
            self.ctx.CopySubresourceRegion(&s, 0, 0, 0, 0, &self.canvas.tex, 0, Some(&bx));
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            if let Err(e) = self.ctx.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m)) {
                self.check(Err(e));
                return Vec::new();
            }
            let mut out = Vec::with_capacity((w * h) as usize);
            let half = self.fmt == DXGI_FORMAT_R16G16B16A16_FLOAT;
            // Half floats (an HDR canvas) read as the 8-bit values they encode, clamped to 1.
            let byte = |v: u16| (crate::image::gainmap::f32_of(v).clamp(0.0, 1.0) * 255.0).round() as u32;
            for y in 0..h {
                let row = std::slice::from_raw_parts(
                    (m.pData as *const u8).add(y as usize * m.RowPitch as usize),
                    w as usize * if half { 8 } else { 4 },
                );
                if half {
                    for p in row.chunks(8) {
                        let c = |k: usize| byte(u16::from_le_bytes([p[2 * k], p[2 * k + 1]]));
                        out.push(c(3) << 24 | c(0) << 16 | c(1) << 8 | c(2));
                    }
                    continue;
                }
                for p in row.chunks(4) {
                    out.push(argb_of_rgba8(p));
                }
            }
            self.ctx.Unmap(&s, 0);
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::gainmap::tests::{jpeg, ultra_hdr, XMP};

    /// An image drawn with `hdr` takes its HDR rendition on an HDR output only; without `hdr`, and
    /// on SDR, it is the picture as it is.
    #[test]
    fn hdr_images_are_brighter_only_where_asked_and_shown() {
        let Ok(mut gpu) = D3d11::new(48, 16) else {
            eprintln!("no D3D11 device; skipped");
            return;
        };
        let file = ultra_hdr(
            &jpeg(16, 16, |_, _| image::Rgb([150, 150, 150]), false),
            &jpeg(8, 8, |_, _| image::Rgb([255, 255, 255]), true),
            XMP,
        );
        let img = crate::image::decode(&file, crate::image::Fit::Within(16)).unwrap();
        let at = |x| Prim::Image {
            rect: Rect::new(x, 0, 16, 16),
            image: img.id(),
            uv: [0.0, 0.0, 1.0, 1.0],
            radius: 0.0,
            opacity: 1.0,
            hdr: x > 0,
        };
        let draws = [0, 32].map(|x| Draw { prim: at(x), clip: Rect::new(0, 0, 48, 16) });
        let frame = |gpu: &mut D3d11| {
            gpu.image_make(&img, None);
            gpu.draw(Target::Canvas, Rect::new(0, 0, 48, 16), (0, 0), [0.0, 0.0, 0.0, 1.0], &draws);
            let px = gpu.readback();
            (px[8 * 48 + 8] & 0xFF, px[8 * 48 + 40] & 0xFF)
        };
        let (plain, asked) = frame(&mut gpu);
        assert!(plain.abs_diff(150) <= 2 && asked == plain, "SDR: {plain} {asked}");
        assert!(gpu.set_output(Some(HdrOutput { sdr_white: 200.0, peak: 800.0 })));
        let (plain_hdr, asked_hdr) = frame(&mut gpu);
        // The plain one is the same colour; the asked one is raised past SDR white (read back
        // clamped to it).
        assert!(plain_hdr.abs_diff(plain) <= 1 && asked_hdr == 255, "HDR: {plain_hdr} {asked_hdr}");
    }

    /// `Prim::Slug` rendered on D3D11 matches the software reference within 2/255 across a hollow
    /// square ring, a quadratic curved circle, and a rotated karaoke-swept transform, with smooth
    /// anti-aliased edges and an empty center hole.
    #[test]
    fn slug_gpu_matches_software_reference() {
        use crate::render::slug::{push_cubic_as_quads, QuadCurve, SlugAtlas, SLUG_TEX_W};
        use crate::render::software::Software;

        let (w, h) = (192, 64);
        let Ok(mut gpu) = D3d11::new(w, h).or_else(|_| D3d11::warp(w, h)) else {
            eprintln!("no D3D11 device; skipped");
            return;
        };
        let mut sw = Software::new(w, h);

        let line =
            |a: [f32; 2], b: [f32; 2]| QuadCurve { p0: a, p1: [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])], p2: b };
        let rect_loop = |x0: f32, y0: f32, x1: f32, y1: f32, cw: bool| -> Vec<QuadCurve> {
            if cw {
                vec![
                    line([x0, y0], [x1, y0]),
                    line([x1, y0], [x1, y1]),
                    line([x1, y1], [x0, y1]),
                    line([x0, y1], [x0, y0]),
                ]
            } else {
                vec![
                    line([x0, y0], [x0, y1]),
                    line([x0, y1], [x1, y1]),
                    line([x1, y1], [x1, y0]),
                    line([x1, y0], [x0, y0]),
                ]
            }
        };

        let mut atlas = SlugAtlas::new();

        // 1. Hollow square ring (outer CW, inner CCW hole).
        let mut ring_curves = rect_loop(0.0, 0.0, 100.0, 100.0, true);
        ring_curves.extend(rect_loop(25.0, 25.0, 75.0, 75.0, false));
        let ring = atlas.insert_curves(&ring_curves).expect("ring entry");

        // 2. Quadratic curved circle subdivided from four cubic quarter-arcs.
        let r = 50.0_f32;
        let k = 0.552_284_8 * r;
        let mut circle_curves = Vec::new();
        push_cubic_as_quads([r, 0.0], [r + k, 0.0], [2.0 * r, r - k], [2.0 * r, r], 0.05, 0, &mut circle_curves);
        push_cubic_as_quads(
            [2.0 * r, r],
            [2.0 * r, r + k],
            [r + k, 2.0 * r],
            [r, 2.0 * r],
            0.05,
            0,
            &mut circle_curves,
        );
        push_cubic_as_quads([r, 2.0 * r], [r - k, 2.0 * r], [0.0, r + k], [0.0, r], 0.05, 0, &mut circle_curves);
        push_cubic_as_quads([0.0, r], [0.0, r - k], [r - k, 0.0], [r, 0.0], 0.05, 0, &mut circle_curves);
        let circle = atlas.insert_curves(&circle_curves).expect("circle entry");

        let (y0, y1) = atlas.take_dirty().expect("dirty slug rows");
        gpu.upload_slug(y0, y1, atlas.data(), SLUG_TEX_W);
        sw.upload_slug(y0, y1, atlas.data(), SLUG_TEX_W);

        // 3. Rotated + karaoke-swept transform of the hollow ring.
        let (s, c) = 0.42_f32.sin_cos();
        let sz = 40.0_f32;
        let rot_m = [c * sz, s * sz, -s * sz, c * sz];
        let rot_o = [156.0 - 0.5 * (rot_m[0] + rot_m[2]), 32.0 - 0.5 * (rot_m[1] + rot_m[3])];

        let clip = Rect::new(0, 0, w, h);
        let bg = [0.08, 0.10, 0.14, 1.0];
        let draws = [
            Draw {
                prim: Prim::Slug {
                    o: [8.0, 8.0],
                    m: [48.0, 0.0, 0.0, 48.0],
                    header: ring.header,
                    color: [1.0, 1.0, 1.0, 1.0],
                    lit: [1.0, 1.0, 1.0, 1.0],
                    sweep: 0.0,
                },
                clip,
            },
            Draw {
                prim: Prim::Slug {
                    o: [68.0, 8.0],
                    m: [48.0, 0.0, 0.0, 48.0],
                    header: circle.header,
                    color: [0.25, 0.78, 0.96, 1.0],
                    lit: [0.25, 0.78, 0.96, 1.0],
                    sweep: 0.0,
                },
                clip,
            },
            Draw {
                prim: Prim::Slug {
                    o: rot_o,
                    m: rot_m,
                    header: ring.header,
                    color: [0.25, 0.45, 0.95, 1.0],
                    lit: [1.0, 0.82, 0.15, 1.0],
                    sweep: 0.55,
                },
                clip,
            },
        ];

        gpu.draw(Target::Canvas, clip, (0, 0), bg, &draws);
        sw.draw(Target::Canvas, clip, (0, 0), bg, &draws);

        let gpu_px = gpu.readback();
        let sw_px = sw.readback();
        assert_eq!(gpu_px.len(), (w * h) as usize);
        assert_eq!(gpu_px.len(), sw_px.len());

        let mut max_diff = 0u32;
        let mut worst = (0, 0, 0u32, 0u32);
        for (idx, (&g, &s_px)) in gpu_px.iter().zip(&sw_px).enumerate() {
            for shift in [0, 8, 16, 24] {
                let d = ((g >> shift) & 255).abs_diff((s_px >> shift) & 255);
                if d > max_diff {
                    max_diff = d;
                    worst = (idx as i32 % w, idx as i32 / w, g, s_px);
                }
            }
        }
        assert!(
            max_diff <= 2,
            "Slug D3D11 vs Software max channel diff {max_diff} at ({}, {}): gpu={:#010x} sw={:#010x}",
            worst.0,
            worst.1,
            worst.2,
            worst.3
        );

        // Hollow ring: center hole matches background, frame wall is solid white.
        let bg_px = gpu_px[0];
        let hole_px = gpu_px[(32 * w + 32) as usize];
        let wall_px = gpu_px[(32 * w + 14) as usize];
        assert_eq!(hole_px, bg_px, "ring center hole must stay empty");
        assert!(((wall_px >> 16) & 255) >= 250 && ((wall_px >> 8) & 255) >= 250 && (wall_px & 255) >= 250);

        // Curved circle: interior is cyan and perimeter has smooth anti-aliased edge pixels.
        let circle_center = gpu_px[(32 * w + 92) as usize];
        assert!((circle_center & 255) >= 240);
        let bg_b = bg_px & 255;
        let fg_b = circle_center & 255;
        let mut aa_edges = 0usize;
        for y in 7..57 {
            for x in 67..117 {
                let b_ch = gpu_px[(y * w + x) as usize] & 255;
                if b_ch > bg_b + 8 && b_ch + 8 < fg_b {
                    aa_edges += 1;
                }
            }
        }
        assert!(aa_edges >= 20, "expected anti-aliased edges on curved circle, found {aa_edges}");

        // Rotated karaoke-swept ring: empty center hole plus both lit (warm) and unlit (cool) ink.
        assert_eq!(gpu_px[(32 * w + 156) as usize], bg_px, "rotated ring hole must stay empty");
        let (mut warm, mut cool) = (0usize, 0usize);
        for y in 0..h {
            for x in 120..w {
                let px = gpu_px[(y * w + x) as usize];
                let r_ch = (px >> 16) & 255;
                let b_ch = px & 255;
                if r_ch > b_ch + 80 {
                    warm += 1;
                } else if b_ch > r_ch + 80 {
                    cool += 1;
                }
            }
        }
        assert!(warm >= 20 && cool >= 20, "expected both lit ({warm}) and unlit ({cool}) karaoke pixels");
    }
}
