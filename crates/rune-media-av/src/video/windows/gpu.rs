//! Where decoded pictures live on the GPU. Media Foundation decodes on a D3D11 device (its DXVA
//! decoders take a DXGI device manager), made once per process on the adapter Rune draws with.
//! Each player keeps a small ring of shared NV12 textures: the decoder's output is copied into a
//! free one on the GPU, the copy signals a fence, and Rune's D3D12 device samples the texture in
//! place (`native_surface::windows::DecodedPlanes`). Pictures never pass through the CPU.

#![allow(unsafe_code)]

use super::layer::input_space;
use super::mf::{self, Picture};
use crate::lock::lock;
use crate::native_surface::windows::{DecodedPlanes, VideoFences, device_generation, presenting_device};
use crate::win_com::d3d11_video::{
    D3D11_TEX2D_VPIV, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use std::sync::{Arc, Mutex};
use rune_gpu::win_com::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D12_FENCE_FLAG_NONE, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC, DxWrapper, HResult,
    ID3D11Device, ID3D11Device5, ID3D11DeviceContext4, ID3D11Fence, ID3D11Texture2D, ID3D12Device,
    ID3D12Fence, ID3D12Resource, IDXGIDevice3, IDXGIResource1, SendCom, hr_message,
};
use crate::win_com::mf::IMFDXGIDeviceManager;
use rune_win32::Win32::Foundation::{CloseHandle, GENERIC_ALL, LUID, RECT};

/// Pictures a player's ring holds: the few the decoder runs ahead, the one on screen, one the GPU
/// may still be reading and a spare.
pub(super) const RING: usize = 6;

/// The D3D11 device decoders share, on the adapter of Rune's D3D12 device.
pub(super) struct Device {
    pub device: ID3D11Device,
    pub context: Arc<Mutex<SendCom<ID3D11DeviceContext4>>>,
    device5: ID3D11Device5,
    /// Rune's device, which opens the ring's textures and owns the fences.
    pub d3d12: ID3D12Device,
    luid: LUID,
    /// `device_generation` when `d3d12` was Rune's device: a ring made on an older one is
    /// checked against the current device (`Ring::stale`).
    generation: u64,
}

static DEVICE: Mutex<Option<Arc<Device>>> = Mutex::new(None);

/// The decoders' D3D11 device, made on first use and kept; None when Rune draws without D3D12
/// or the adapter can't make one (decoding then runs on the CPU).
pub(super) fn device() -> Result<Arc<Device>, String> {
    crate::native_surface::register_removed_device_hook(release_removed_device);
    // The generation first: a device made after this read makes the result stale at once.
    let generation = device_generation();
    let d3d12 = presenting_device().ok_or("no D3D12 device draws a window")?;
    // SAFETY: a plain query on a live device.
    let luid = unsafe { d3d12.GetAdapterLuid() };
    let mut slot = lock(&DEVICE);
    if let Some(device) = slot.as_ref().filter(|d| d.luid.LowPart == luid.LowPart && d.luid.HighPart == luid.HighPart) {
        if device.d3d12.as_raw() == d3d12.as_raw() && device.generation == generation {
            return Ok(device.clone());
        }
        if device.d3d12.as_raw() == d3d12.as_raw() {
            // Only the count moved (another window noted the same device).
            let current = Arc::new(Device { device: device.device.clone(), context: device.context.clone(), device5: device.device5.clone(), d3d12, luid, generation });
            let prev = slot.replace(current.clone());
            drop(slot);
            drop(prev);
            return Ok(current);
        }
        // Rune replaced a lost device. Whatever lost it (a removed device, a driver update, a
        // TDR) leaves the decoders' D3D11 device unusable too, so everything is made again.
    }
    let device = Arc::new(make(d3d12, luid, generation)?);
    let prev = slot.replace(device.clone());
    drop(slot);
    drop(prev);
    Ok(device)
}

/// Flushes deferred D3D11 destructions and asks DXGI to trim driver caches on the shared decoder
/// device when a decoder parks or closes. If no other decoder holds a reference to the shared
/// D3D11 device, also drop the cached device so driver-owned DXVA pools are completely reclaimed
/// while no video is decoding.
pub(super) fn trim_device_after_teardown() {
    let dropped_device = {
        let mut slot = lock(&DEVICE);
        if slot.as_ref().is_some_and(|d| Arc::strong_count(d) == 1) {
            slot.take()
        } else {
            None
        }
    };
    let device = dropped_device.or_else(|| lock(&DEVICE).clone());
    let Some(device) = device else { return };
    {
        let ctx = lock(&device.context);
        // SAFETY: `ctx` is serialized by `device.context`; clearing state and flushing executes
        // D3D11's deferred resource destructions for dropped DXVA decoders and shared rings.
        unsafe {
            ctx.ClearState();
            ctx.Flush();
        }
    }
    if let Ok(dxgi) = device.device.cast::<IDXGIDevice3>() {
        // SAFETY: `IDXGIDevice3::Trim` is safe on any live D3D11 device; releases driver-cached
        // internal surfaces/heaps without invalidating live resources.
        unsafe { dxgi.Trim() };
    }
    drop(device);
}

/// Drops the kept decoder device once Rune's device under it is removed: it holds that device.
/// Decoders still holding their own reference let go as they see the loss (`lost_since`).
fn release_removed_device() {
    let removed = {
        let mut slot = lock(&DEVICE);
        // SAFETY: a plain query on a device this slot holds.
        if slot.as_ref().is_some_and(|d| unsafe { d.d3d12.GetDeviceRemovedReason() }.is_err()) {
            slot.take()
        } else {
            None
        }
    };
    drop(removed);
}

/// Rune's device was replaced since `generation`, or the one it presents with is removed.
pub(super) fn lost_since(generation: u64) -> bool {
    // SAFETY: a plain query on a live device.
    device_generation() != generation || presenting_device().is_some_and(|d| unsafe { d.GetDeviceRemovedReason() }.is_err())
}

fn make(d3d12: ID3D12Device, luid: LUID, generation: u64) -> Result<Device, String> {
    let d3d11 = rune_gpu::d3d11_interop::create_d3d11_device_for_luid(luid, true, true)?;
    // SAFETY: `d3d11.context` is created with `multithread = true` and every direct access is
    // serialized through the surrounding `Mutex` shared via `Arc`.
    let context = Arc::new(Mutex::new(unsafe { SendCom::from_wrapper(d3d11.context) }));
    Ok(Device { device: d3d11.device, context, device5: d3d11.device5, d3d12, luid, generation })
}

impl Device {
    /// A DXGI device manager over this device, for one reader.
    pub(super) fn manager(&self, lib: &mf::Library) -> Result<IMFDXGIDeviceManager, String> {
        let (manager, token) = lib.device_manager()?;
        // SAFETY: hands the manager a reference to the live device.
        unsafe { manager.ResetDevice(&self.device, token) }.map_err(hr_message)?;
        Ok(manager)
    }
}

/// `{what}: {message}` for a failed Direct3D/DXGI call, outlined off the per-picture paths
/// (`Layer::blit`/`Layer::present`) and slot setup.
#[cold]
#[inline(never)]
pub(super) fn hr_err_cold(what: &str, err: &HResult) -> String {
    format!("{what}: {}", hr_message(*err))
}

/// A slot's `value` once its picture is known never to reach Rune (`Ring::unread`), or before
/// it has held one.
pub(super) const UNREAD: u64 = 0;

/// Whether a slot can take a new picture: only the ring holds its last one (`holders`), and
/// Rune's draw of that one or of a later one is done (`released`), or none will ever come.
pub(super) fn writable(holders: usize, value: u64, released: u64) -> bool {
    holders == 1 && (value == UNREAD || released >= value)
}

/// Advances the ready-fence sequence and records `next` on `slot_value` only when D3D11 accepted
/// `Signal`; on failure both stay unchanged so callers never queue a D3D12 wait on an unsignaled
/// fence value.
fn publish_slot(
    seq: &mut u64,
    slot_value: &mut u64,
    next: u64,
    signaled: Result<(), HResult>,
) -> Result<u64, String> {
    signaled.map_err(|e| hr_err_cold("signal video fence", &e))?;
    *seq = next;
    *slot_value = next;
    Ok(next)
}

/// Drawn physical bounds and explicit ceiling for hardware GPU downscaling of shared `Ring` slots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct OutputHint {
    pub drawn_px: Option<(u32, u32)>,
    pub max_output_px: Option<(u32, u32)>,
}

/// Default initial cap for wallpapers before the first draw reports `drawn_px`, preventing a 4K
/// shared-texture allocation spike during preload before window dimensions are observed.
const WALLPAPER_PRELOAD_LONG: u32 = 1920;
const WALLPAPER_PRELOAD_SHORT: u32 = 1080;

/// Rounds `value` up to an even pixel dimension in `2..=(max & !1)` for NV12 4:2:0 chroma alignment.
fn even_clamp(value: u32, max: u32) -> u32 {
    let max_even = (max & !1).max(2);
    (value.saturating_add(1) & !1).clamp(2, max_even)
}

/// Maximum source-oriented NV12 dimensions permitted by `hint.max_output_px` (never upscaling).
fn max_ceiling(crop: (u32, u32, u32, u32), swaps_axes: bool, max_output_px: Option<(u32, u32)>) -> (u32, u32) {
    let (_, _, src_w, src_h) = crop;
    let Some((mw, mh)) = max_output_px.filter(|&(w, h)| w > 0 && h > 0) else {
        return (src_w, src_h);
    };
    let (mw, mh) = if swaps_axes { (mh, mw) } else { (mw, mh) };
    let scale = (f64::from(mw) / f64::from(src_w))
        .min(f64::from(mh) / f64::from(src_h))
        .min(1.0);
    if scale >= 0.99 {
        return (src_w, src_h);
    }
    let w = even_clamp((f64::from(src_w) * scale).ceil() as u32, src_w);
    let h = even_clamp((f64::from(src_h) * scale).ceil() as u32, src_h);
    if w >= src_w && h >= src_h { (src_w, src_h) } else { (w, h) }
}

/// Target NV12 dimensions for `Ring` slots given source `crop`, orientation, `wallpaper` mode,
/// and the latest [`OutputHint`]. Always preserves source aspect ratio, aligns to even NV12
/// dimensions, and never upscales past `crop`.
pub(super) fn desired_output_size(
    crop: (u32, u32, u32, u32),
    swaps_axes: bool,
    wallpaper: bool,
    hint: OutputHint,
) -> (u32, u32) {
    let (_, _, src_w, src_h) = crop;
    if src_w < 4 || src_h < 4 {
        return (src_w, src_h);
    }
    let orient_pair = |(w, h): (u32, u32)| if swaps_axes { (h, w) } else { (w, h) };
    let mut scale = if let Some(drawn) = hint.drawn_px.filter(|&(w, h)| w > 0 && h > 0) {
        let (dw, dh) = orient_pair(drawn);
        // Cover-fit scale guarantees >= 1:1 physical pixels for both `SurfaceFit::Fill` and `Fit`.
        (f64::from(dw) / f64::from(src_w))
            .max(f64::from(dh) / f64::from(src_h))
            .min(1.0)
    } else if wallpaper {
        let (cap_w, cap_h) = if src_w >= src_h {
            (WALLPAPER_PRELOAD_LONG, WALLPAPER_PRELOAD_SHORT)
        } else {
            (WALLPAPER_PRELOAD_SHORT, WALLPAPER_PRELOAD_LONG)
        };
        (f64::from(cap_w) / f64::from(src_w))
            .min(f64::from(cap_h) / f64::from(src_h))
            .min(1.0)
    } else {
        1.0
    };
    if let Some(max_px) = hint.max_output_px.filter(|&(w, h)| w > 0 && h > 0) {
        let (mw, mh) = orient_pair(max_px);
        let cap_scale = (f64::from(mw) / f64::from(src_w))
            .min(f64::from(mh) / f64::from(src_h))
            .min(1.0);
        scale = scale.min(cap_scale);
    }
    if scale >= 0.99 {
        return (src_w, src_h);
    }
    let out_w = even_clamp((f64::from(src_w) * scale).ceil() as u32, src_w);
    let out_h = even_clamp((f64::from(src_h) * scale).ceil() as u32, src_h);
    if out_w >= src_w && out_h >= src_h { (src_w, src_h) } else { (out_w, out_h) }
}

/// Hysteresis for resizing a live `Ring`: grows immediately with ~12.5% headroom (clamped to
/// `ceiling`) so enlarging a window stays crisp without reallocating on every pixel, and shrinks
/// only when pixel area drops by at least 25% (or when `ceiling` drops below `current`).
pub(super) fn reconcile_output_size(
    current: (u32, u32),
    desired: (u32, u32),
    ceiling: (u32, u32),
) -> (u32, u32) {
    if desired == current {
        return current;
    }
    if current.0 > ceiling.0 || current.1 > ceiling.1 {
        return (desired.0.min(ceiling.0), desired.1.min(ceiling.1));
    }
    if desired.0 > current.0 || desired.1 > current.1 {
        let grown_w = desired.0.saturating_add(desired.0 / 8).max(desired.0.saturating_add(64));
        let grown_h = desired.1.saturating_add(desired.1 / 8).max(desired.1.saturating_add(64));
        let scale = (f64::from(grown_w) / f64::from(ceiling.0.max(2)))
            .max(f64::from(grown_h) / f64::from(ceiling.1.max(2)))
            .min(1.0);
        if scale >= 0.99 {
            return ceiling;
        }
        let w = even_clamp((f64::from(ceiling.0) * scale).ceil() as u32, ceiling.0);
        let h = even_clamp((f64::from(ceiling.1) * scale).ceil() as u32, ceiling.1);
        return if w >= ceiling.0 && h >= ceiling.1 { ceiling } else { (w, h) };
    }
    let cur_area = u64::from(current.0) * u64::from(current.1);
    let new_area = u64::from(desired.0) * u64::from(desired.1);
    if new_area.saturating_mul(4) <= cur_area.saturating_mul(3) {
        desired
    } else {
        current
    }
}

/// Hardware D3D11 video processor that downscales decoded NV12 textures directly into smaller
/// shared NV12 `Ring` slots in the source picture's exact YCbCr color space.
struct Scaler {
    video: ID3D11VideoDevice,
    context: SendCom<ID3D11VideoContext1>,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl Scaler {
    fn new(device: &Device, picture: &Picture, output: (u32, u32)) -> Result<Self, String> {
        let (x, y, w, h) = picture.crop;
        let rate = DXGI_RATIONAL {
            Numerator: (1.0 / picture.frame().max(1e-3)).round() as u32,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: picture.coded.0,
            InputHeight: picture.coded.1,
            OutputFrameRate: rate,
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: live D3D11 device/context; immediate-context calls hold `device.context` lock.
        unsafe {
            let video: ID3D11VideoDevice = device.device.cast().map_err(|_| "no video processor")?;
            let enumerator = video
                .CreateVideoProcessorEnumerator(&desc)
                .map_err(|e| hr_err_cold("ring video processor", &e))?;
            let processor = video
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| hr_err_cold("ring video processor", &e))?;
            let space = input_space(picture);
            let source = RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 };
            let target = RECT { left: 0, top: 0, right: output.0 as i32, bottom: output.1 as i32 };
            let context = {
                let ctx = lock(&device.context);
                let vc: ID3D11VideoContext1 = ctx.cast().map_err(|_| "no video processor context")?;
                vc.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
                vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
                vc.VideoProcessorSetStreamColorSpace1(&processor, 0, space);
                // Keep exact original YCbCr matrix/range so D3D12 shader samples unchanged colors.
                vc.VideoProcessorSetOutputColorSpace1(&processor, space);
                vc.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
                vc.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&target));
                vc.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));
                SendCom::from_wrapper(vc)
            };
            Ok(Self { video, context, enumerator, processor })
        }
    }

    fn output_view(&self, texture: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorOutputView, String> {
        let out = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        // SAFETY: `texture` is a live NV12 `RENDER_TARGET` texture on the same D3D11 device.
        unsafe { self.video.CreateVideoProcessorOutputView(texture, &self.enumerator, &out) }
            .map_err(|e| hr_err_cold("ring video output view", &e))
    }

    /// Creates a transient input view for `source[index]`. Never cached: retaining an
    /// `ID3D11VideoProcessorInputView` holds a strong COM reference to Media Foundation's DXVA
    /// decoder texture array across frames and across decoder teardown.
    fn input_view(&self, source: &ID3D11Texture2D, index: u32) -> Result<ID3D11VideoProcessorInputView, String> {
        let mut desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        desc.Anonymous.Texture2D = D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: index };
        // SAFETY: `source` is a live decoder texture on this device.
        unsafe { self.video.CreateVideoProcessorInputView(source, &self.enumerator, &desc) }
            .map_err(|e| hr_err_cold("ring video input view", &e))
    }
}

/// One texture of the ring.
struct Slot {
    texture: ID3D11Texture2D,
    planes: Arc<DecodedPlanes>,
    output_view: Option<ID3D11VideoProcessorOutputView>,
    /// The fence value of the picture last written into it.
    value: u64,
}

/// Minimum `upload_scratch` capacity kept before hysteresis shrinking kicks in.
const UPLOAD_SCRATCH_MIN_CAP: usize = 256 * 1024;

/// Packs separate NV12 luma (`y`) and interleaved chroma (`uv`) planes into `scratch` as one
/// contiguous `[Y | UV]` block, reusing capacity and shrinking only when capacity exceeds
/// `max(need * 2, 256 KiB)`.
fn pack_nv12_into(scratch: &mut Vec<u8>, y: &[u8], uv: &[u8]) {
    let need = y.len().saturating_add(uv.len());
    scratch.clear();
    if scratch.capacity() > need.saturating_mul(2).max(UPLOAD_SCRATCH_MIN_CAP) {
        scratch.shrink_to(need);
    }
    scratch.reserve(need);
    scratch.extend_from_slice(y);
    scratch.extend_from_slice(uv);
}

/// A player's shared NV12 textures, sized to the picture's crop or hardware-downscaled to match
/// the drawn/capped output bounds.
pub(super) struct Ring {
    device: Arc<Device>,
    slots: Vec<Slot>,
    limit: usize,
    fences: Arc<VideoFences>,
    ready: ID3D11Fence,
    value: u64,
    picture: Picture,
    wallpaper: bool,
    output: (u32, u32),
    scaler: Option<Scaler>,
    scaler_refused: bool,
    /// Reusable `[Y | UV]` staging buffer for synchronous software-decoded `UpdateSubresource` uploads.
    upload_scratch: Vec<u8>,
}

impl Ring {
    /// The decoders' device this ring's textures are on.
    pub(super) fn device(&self) -> Arc<Device> {
        self.device.clone()
    }

    /// Rune made a new device since this ring opened its textures and fences on the old one.
    pub(super) fn stale(&self) -> bool {
        self.device.generation != device_generation()
    }

    /// Takes `device` when it's the device this ring opened its textures on (only the count
    /// moved); false when the ring must be made again.
    pub(super) fn adopt(&mut self, device: &Arc<Device>) -> bool {
        let same = device.d3d12.as_raw() == self.device.d3d12.as_raw();
        if same {
            self.device = device.clone();
        }
        same
    }

    pub(super) fn new(
        device: Arc<Device>,
        picture: &Picture,
        wallpaper: bool,
        hint: OutputHint,
    ) -> Result<Self, String> {
        let limit = if wallpaper { 3 } else { RING };
        let shared = rune_gpu::d3d11_interop::create_shared_fence(&device.d3d12, &device.device5)?;
        // SAFETY: plain non-shared D3D12 fence on Rune's live device.
        let release: ID3D12Fence = unsafe { device.d3d12.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .map_err(|e| hr_err_cold("fence", &e))?;
        let fences = Arc::new(VideoFences { ready: shared.d3d12, release });
        let output = desired_output_size(picture.crop, picture.orient.swaps(), wallpaper, hint);
        Ok(Self {
            device,
            slots: Vec::with_capacity(limit),
            limit,
            fences,
            ready: shared.d3d11,
            value: 0,
            picture: *picture,
            wallpaper,
            output,
            scaler: None,
            scaler_refused: false,
            upload_scratch: Vec::new(),
        })
    }

    #[inline]
    pub(super) fn is_scaled(&self) -> bool {
        !self.scaler_refused && self.output != (self.picture.crop.2, self.picture.crop.3)
    }

    #[inline]
    pub(super) fn output_size(&self) -> (u32, u32) {
        self.output
    }

    /// Updates target slot dimensions when the window resizes or `max_output_size` changes.
    /// In-flight `Arc<DecodedPlanes>` stay alive until D3D12 finishes reading them.
    pub(super) fn update_output(&mut self, hint: OutputHint) {
        if self.scaler_refused {
            return;
        }
        let swaps = self.picture.orient.swaps();
        let desired = desired_output_size(self.picture.crop, swaps, self.wallpaper, hint);
        let ceiling = max_ceiling(self.picture.crop, swaps, hint.max_output_px);
        let next = reconcile_output_size(self.output, desired, ceiling);
        if next != self.output {
            self.slots.clear();
            self.scaler = None;
            self.output = next;
        }
    }

    fn fallback_unscaled(&mut self) {
        self.scaler_refused = true;
        self.scaler = None;
        self.slots.clear();
        self.output = (self.picture.crop.2, self.picture.crop.3);
    }

    /// Whether a picture could be written now: a slot is free, or there's room for another.
    pub(super) fn free(&self) -> bool {
        self.slots.len() < self.limit || self.reusable().is_some()
    }

    /// A slot no picture on screen, in a queue or in flight on the GPU uses.
    fn reusable(&self) -> Option<usize> {
        // SAFETY: a plain read of the fence's value.
        let released = unsafe { self.fences.release.GetCompletedValue() };
        self.slots.iter().position(|s| writable(Arc::strong_count(&s.planes), s.value, released))
    }

    /// A free slot, made when every made one is busy and the ring isn't full: a clip that shows
    /// one picture (a paused clip, a poster) makes one texture, not the whole ring.
    pub(super) fn take(&mut self) -> Result<Option<usize>, String> {
        if let Some(i) = self.reusable() {
            return Ok(Some(i));
        }
        if self.slots.len() == self.limit {
            return Ok(None);
        }
        if self.is_scaled() {
            if self.scaler.is_none() {
                match Scaler::new(&self.device, &self.picture, self.output) {
                    Ok(scaler) => self.scaler = Some(scaler),
                    Err(_) => self.fallback_unscaled(),
                }
            }
            if let Some(scaler) = &self.scaler {
                let (w, h) = self.output;
                match slot(&self.device, &self.fences, w, h, true)
                    .and_then(|mut s| {
                        s.output_view = Some(scaler.output_view(&s.texture)?);
                        Ok(s)
                    })
                {
                    Ok(s) => {
                        self.slots.push(s);
                        return Ok(Some(self.slots.len() - 1));
                    }
                    Err(_) => self.fallback_unscaled(),
                }
            }
        }
        let (_, _, w, h) = self.picture.crop;
        self.slots.push(slot(&self.device, &self.fences, w, h, false)?);
        Ok(Some(self.slots.len() - 1))
    }

    /// The picture written as `value` never reached Rune (dropped as an earlier seek's or as
    /// late, or its layer showed it instead): its slot is free once the last reference goes, with
    /// no read of Rune's to wait for.
    pub(super) fn unread(&mut self, planes: &Arc<DecodedPlanes>, value: u64) {
        if let Some(slot) = self.slots.iter_mut().find(|s| Arc::ptr_eq(&s.planes, planes) && s.value == value) {
            slot.value = UNREAD;
        }
    }

    /// Copies or hardware-downscales a decoder texture (array slice `index`) into slot `i` on the GPU.
    pub(super) fn copy(&mut self, i: usize, source: &ID3D11Texture2D, index: u32) -> Result<(Arc<DecodedPlanes>, u64), String> {
        if self.is_scaled() {
            let blitted = (|| -> Result<Option<(Arc<DecodedPlanes>, u64)>, String> {
                let Some(scaler) = &self.scaler else { return Ok(None) };
                let input = scaler.input_view(source, index)?;
                let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: 1,
                    pInputSurface: input.as_raw(),
                    ..Default::default()
                };
                let next = self.value + 1;
                let slot = &mut self.slots[i];
                let Some(output_view) = slot.output_view.as_ref() else { return Ok(None) };
                let ctx = lock(&self.device.context);
                // SAFETY: `input` and `output_view` are live views on this device, and `ctx`
                // serializes all immediate-context operations through `Signal` + `Flush`.
                unsafe { scaler.context.VideoProcessorBlt(&scaler.processor, output_view, 0, &[stream]) }
                    .map_err(|e| hr_err_cold("ring scale picture", &e))?;
                let signaled = unsafe { ctx.Signal(&self.ready, next) };
                let value = publish_slot(&mut self.value, &mut slot.value, next, signaled)?;
                unsafe { ctx.Flush() };
                drop(input);
                Ok(Some((slot.planes.clone(), value)))
            })();
            match blitted {
                Ok(Some(res)) => return Ok(res),
                Ok(None) | Err(_) => {
                    // Fall back seamlessly to unscaled `CopySubresourceRegion`.
                    self.fallback_unscaled();
                    let (_, _, w, h) = self.picture.crop;
                    self.slots.push(slot(&self.device, &self.fences, w, h, false)?);
                    return self.copy_unscaled(0, source, index);
                }
            }
        }
        self.copy_unscaled(i, source, index)
    }

    fn copy_unscaled(&mut self, i: usize, source: &ID3D11Texture2D, index: u32) -> Result<(Arc<DecodedPlanes>, u64), String> {
        let (x, y, w, h) = self.picture.crop;
        let area = D3D11_BOX { left: x, top: y, front: 0, right: x + w, bottom: y + h, back: 1 };
        let next = self.value + 1;
        let slot = &mut self.slots[i];
        let ctx = lock(&self.device.context);
        // SAFETY: both textures are NV12 on this device; the box lies inside the source.
        unsafe { ctx.CopySubresourceRegion(&slot.texture, 0, 0, 0, 0, source, index, Some(&area)) };
        // SAFETY: a signal after the copy on the immediate context; only advance and flush once
        // queued so D3D12 never waits on an unsignaled fence value.
        let signaled = unsafe { ctx.Signal(&self.ready, next) };
        let value = publish_slot(&mut self.value, &mut slot.value, next, signaled)?;
        // SAFETY: flushes the copy and matching `Signal` to the GPU.
        unsafe { ctx.Flush() };
        Ok((slot.planes.clone(), value))
    }

    /// Uploads packed NV12 planes (a software decoder's picture) into slot `i`.
    pub(super) fn upload(&mut self, i: usize, frame: &crate::native_surface::ByteFrame) -> Result<(Arc<DecodedPlanes>, u64), String> {
        let mut slot_idx = i;
        if self.output != (frame.width, frame.height) || self.slots[slot_idx].planes.size != [frame.width, frame.height] {
            self.fallback_unscaled();
            self.output = (frame.width, frame.height);
            self.slots.push(slot(&self.device, &self.fences, frame.width, frame.height, false)?);
            slot_idx = 0;
        }
        let w = frame.width as usize;
        // D3D11 takes an NV12 subresource as one block: the chroma rows follow the luma rows.
        pack_nv12_into(&mut self.upload_scratch, &frame.planes[0], &frame.planes[1]);
        let next = self.value + 1;
        let slot = &mut self.slots[slot_idx];
        let ctx = lock(&self.device.context);
        // SAFETY: `self.upload_scratch` holds `height * 1.5` rows of `w` bytes (the texture's
        // layout), and `UpdateSubresource` consumes it synchronously before returning.
        unsafe { ctx.UpdateSubresource(&slot.texture, 0, None, self.upload_scratch.as_ptr().cast(), w as u32, 0) };
        // SAFETY: a signal after the upload on the immediate context; only advance and flush once
        // queued so D3D12 never waits on an unsignaled fence value.
        let signaled = unsafe { ctx.Signal(&self.ready, next) };
        let value = publish_slot(&mut self.value, &mut slot.value, next, signaled)?;
        // SAFETY: flushes the upload and matching `Signal` to the GPU.
        unsafe { ctx.Flush() };
        Ok((slot.planes.clone(), value))
    }
}

/// A shared NV12 texture made on D3D11 and opened on Rune's D3D12 device.
fn slot(device: &Device, fences: &Arc<VideoFences>, w: u32, h: u32, render_target: bool) -> Result<Slot, String> {
    let bind_flags = if render_target {
        D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0
    } else {
        D3D11_BIND_SHADER_RESOURCE.0
    };
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind_flags as u32,
        CPUAccessFlags: 0,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
    };
    // SAFETY: a texture of `desc` shared through an NT handle that's closed once D3D12 opened it.
    unsafe {
        let mut texture = None;
        device.device.CreateTexture2D(&desc, None, Some(&mut texture)).map_err(|e| hr_err_cold("video texture", &e))?;
        let texture = texture.ok_or("video texture")?;
        let handle = texture.cast::<IDXGIResource1>().and_then(|r| r.CreateSharedHandle(None, GENERIC_ALL, None)).map_err(|e| hr_err_cold("share video texture", &e))?;
        let mut resource: Option<ID3D12Resource> = None;
        let opened = device.d3d12.OpenSharedHandle(handle, &mut resource);
        CloseHandle(handle);
        opened.map_err(|e| hr_err_cold("open video texture", &e))?;
        let planes = Arc::new(DecodedPlanes {
            resource: resource.ok_or("open video texture")?,
            size: [w, h],
            fences: fences.clone(),
            device: device.d3d12.as_raw() as usize,
        });
        Ok(Slot { texture, planes, output_view: None, value: UNREAD })
    }
}

#[cfg(test)]
mod tests;
