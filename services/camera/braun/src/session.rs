//! One client's session, on a thread of its own: the camera it has open,
//! the preview rendered from every frame, auto exposure, white balance and
//! the focus sweep on it, and the bursts its photos are developed from.
//!
//! One camera streams at a time. The session that opens one last takes it:
//! the one streaming hears `Failed(0, ..)` and closes.

use std::fs::File;
use std::io::Write;
use std::ops::RangeInclusive;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::camera::{self, Camera, Lens};
use crate::device::Device;
use crate::gpu::Gpu;
use crate::gyro::Stabilizer;
use crate::isp::{self, Exposure, Rendering, Tone};
use crate::photo::{self, Group};
use crate::proto::{self, Reply, Request, Shared};
use crate::torch::Torch;
use crate::video::{self, Recorder};

/// Frames the sensor takes to apply new exposure controls, plus one.
const SETTLE: usize = 3;
/// Auto exposure looks again after this many frames, once the last change
/// has landed.
const AE_EVERY: usize = 2;
/// The burst, relative to the exposure auto exposure chose: a group longer
/// for the shadows, a shorter one, and a much shorter one for the lights.
const BRACKET: [(f32, usize); 3] = [(2.0, 8), (0.25, 4), (1.0 / 16.0, 4)];
/// The focus sweep: coarse over the whole travel, then fine around the
/// best coarse position. The steps are for a travel of `TRAVEL` positions
/// and scale with the lens's.
const COARSE: u32 = 120;
const FINE: u32 = 10;
/// Frames AE and AWB must have been unchanged before the focus sweep starts.
const SETTLED_FRAMES: u32 = 4;
const TRAVEL: u32 = 1023;
/// Continuous autofocus: after a sweep, if the sharpness of the last focus
/// region stays below this share of the sweep's best for this many frames,
/// sweep again there. The cooldown keeps small scene fluctuations from
/// hunting. A photo waits for (or starts) a sweep on the same region so it is
/// never taken with the lens mid-sweep.
const REFOCUS_RATIO: f32 = 0.65;
const REFOCUS_FRAMES: u32 = 10;
const REFOCUS_COOLDOWN: u32 = 30;
/// Phase autofocus: measured phase shift (in full-resolution pixels) per lens
/// DAC step on the main camera's DT 0x30 stream, about 7.6e-5 px/DAC.
const PDAF_SLOPE: f32 = 7.6e-5;
/// Stop correcting once the phase shift is this small (~10 DAC steps).
const PDAF_DEADBAND: f32 = 0.0008;
/// Largest lens move in one correction.  The phase slope is calibrated, so a
/// large first move is safe and removes whole frames from a refocus.
const PDAF_MAX_STEP: i32 = 400;
/// Frames to let the VCM and sensor pipeline settle after a lens move.  Two
/// skipped frames keep the phase measurement on the new lens position; one
/// skipped frame made large moves lag and take extra corrections.
const PDAF_SETTLE_FRAMES: u32 = 2;
/// Corrections before settling for the current position.
const PDAF_MAX_STEPS: u32 = 8;
/// Preview slots: one being written, one with the client, one spare.
const SLOTS: usize = 3;

/// Held by the session streaming.
static HARDWARE: Mutex<()> = Mutex::new(());
/// The session that should be streaming.
static WANTED: AtomicU64 = AtomicU64::new(0);
static SESSIONS: AtomicU64 = AtomicU64::new(1);
/// The cameras last found.
static FOUND: Mutex<Option<Arc<Vec<Arc<Camera>>>>> = Mutex::new(None);
/// Shared Vulkan compute context, initialized once on first camera open.
static GPU: OnceLock<Option<Arc<Gpu>>> = OnceLock::new();

/// Previews on the CPU only, never on Vulkan (braun --cpu); before any
/// camera opens.
pub fn cpu_only() {
    let _ = GPU.set(None);
}

fn gpu() -> Option<Arc<Gpu>> {
    GPU.get_or_init(|| match Gpu::new() {
        Ok(gpu) => {
            eprintln!(
                "braun: Vulkan compute ready on {} (dmabuf={})",
                gpu.device_name(),
                gpu.supports_dmabuf()
            );
            Some(gpu)
        }
        Err(reason) => {
            eprintln!("braun: Vulkan compute unavailable ({reason}); using CPU preview");
            None
        }
    })
    .clone()
}

/// The cameras there are. They are found once, and again when asked to
/// `refresh` or when none were: the camera drivers may load after braun.
pub fn cameras(refresh: bool) -> Arc<Vec<Arc<Camera>>> {
    let mut found = FOUND
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(cameras) = found
        .as_ref()
        .filter(|cameras| !refresh && !cameras.is_empty())
    {
        return cameras.clone();
    }
    let discovery = camera::discover();
    for camera in &discovery.cameras {
        eprintln!(
            "braun: {} ({}, {}): {}x{} {:?}, {:.3} us lines, {}..{} lines, gain to {}x{}{}{}",
            camera.id,
            camera.facing.name(),
            camera.role.map_or("no role", |role| role.name()),
            camera.width,
            camera.height,
            camera.bayer,
            camera.line_us,
            camera.min_lines,
            camera.max_lines,
            camera.max_gain,
            if camera.lens.is_some() { ", focus" } else { "" },
            if camera.tuned { ", tuned" } else { "" },
            if camera.quad_bayer { ", quad bayer" } else { "" },
        );
        for note in &camera.notes {
            eprintln!("braun: {}: {note}", camera.id);
        }
    }
    for skipped in &discovery.skipped {
        eprintln!("braun: skipped {skipped}");
    }
    let cameras = Arc::new(
        discovery
            .cameras
            .into_iter()
            .map(Arc::new)
            .collect::<Vec<_>>(),
    );
    *found = Some(cameras.clone());
    cameras
}

fn find(id: &str) -> Option<Arc<Camera>> {
    let have = |cameras: &[Arc<Camera>]| cameras.iter().find(|camera| camera.id == id).cloned();
    have(&cameras(false)).or_else(|| have(&cameras(true)))
}

/// The maximum-resolution still mode of a camera: every shutter capture
/// switches to this sensor mode when the live preview is using a faster
/// binned/cropped mode.  IMX906 50MP 8192x6144, IMX471 16MP 4608x3456,
/// IMX355 3280x2464, OV02B10 1600x1200.
fn max_size(camera: &Camera) -> Option<(u32, u32)> {
    camera::max_mode(&camera.model)
}

/// The sensor mode a camera opens in for live preview when the client does
/// not request an explicit mode.  These are the fastest useful modes:
/// - IMX906 main: 2x2 binned 4096x3072 (about 17 fps)
/// - IMX471 front: full 4608x3456; the only binned mode is a 16:9 crop that
///   loses too much of the viewfinder, so keep the full field of view
/// - IMX355 ultrawide: 1640x1232 2x2 binned full field of view (about 28 fps)
/// - OV02B10 macro: already small and fast at 1600x1200 (about 27 fps)
/// Still photos always use `max_size` above, so preview speed does not lower
/// photo resolution.
fn preview_size(camera: &Camera) -> Option<(u32, u32)> {
    match camera.model.as_str() {
        "imx906" => Some((4096, 3072)),
        "imx355" => Some((1640, 1232)),
        _ => None,
    }
}

/// Serves the client at the other end of `socket` until it leaves.
pub fn start(socket: OwnedFd) -> std::io::Result<()> {
    let session = Session {
        id: SESSIONS.fetch_add(1, Ordering::Relaxed),
        socket: Arc::new(socket),
        zoom: 1.0,
        torch: Torch::new(),
    };
    std::thread::Builder::new()
        .name(format!("session {}", session.id))
        .spawn(move || session.run())
        .map(drop)
}

struct Sweep {
    x: f32,
    y: f32,
    positions: Vec<u32>,
    next: usize,
    /// Frames to skip before the next measurement.
    wait: usize,
    scores: Vec<(u32, f32)>,
    fine: bool,
    travel: RangeInclusive<u32>,
    coarse_step: u32,
    fine_step: u32,
}

impl Sweep {
    fn coarse(x: f32, y: f32, lens: &Lens) -> Self {
        let span = lens.travel.end() - lens.travel.start();
        let coarse_step = (COARSE * span / TRAVEL).max(1);
        Self {
            x,
            y,
            positions: lens.travel.clone().step_by(coarse_step as usize).collect(),
            next: 0,
            wait: 0,
            scores: Vec::new(),
            fine: false,
            travel: lens.travel.clone(),
            coarse_step,
            fine_step: (FINE * span / TRAVEL).max(1),
        }
    }
}

/// Why streaming stopped.
enum Stop {
    Open(String, Option<(u32, u32)>),
    Close,
    Gone,
}

struct Session {
    id: u64,
    socket: Arc<OwnedFd>,
    zoom: f32,
    torch: Torch,
}

/// Sends `reply` on `socket`; a client that left hears nothing.
fn tell(socket: &OwnedFd, reply: &Reply) {
    let _ = proto::send(socket.as_fd(), &reply.encode(), &[]);
}

impl Session {
    fn set_torch(&mut self, level: u8) {
        if let Err(error) = self.torch.set(level) {
            eprintln!("braun: session {}: torch: {error}", self.id);
        }
    }

    /// The client's next request, or `None` once it has left. Without
    /// `wait`, `Ok(None)` when it has said nothing.
    fn next(&self, wait: bool) -> Result<Option<(Request, Vec<OwnedFd>)>, ()> {
        loop {
            match proto::recv(self.socket.as_fd(), wait) {
                Ok(Some((bytes, fds))) => match Request::decode(&bytes) {
                    Some(request) => return Ok(Some((request, fds))),
                    None => eprintln!("braun: session {}: a message braun does not know", self.id),
                },
                Ok(None) => return Ok(None),
                Err(_) => return Err(()),
            }
        }
    }

    fn run(mut self) {
        let mut open = None;
        loop {
            let request = match open.take() {
                Some((id, Some((width, height)))) => Request::OpenSize(id, width, height),
                Some((id, None)) => Request::Open(id),
                None => match self.next(true) {
                    Ok(Some((request, _))) => request,
                    Ok(None) => continue,
                    Err(()) => return,
                },
            };
            match request {
                Request::Open(id) => {
                    if !self.open_stream(&id, None, &mut open) {
                        return;
                    }
                }
                Request::OpenSize(id, width, height) => {
                    if !self.open_stream(&id, Some((width, height)), &mut open) {
                        return;
                    }
                }
                Request::Zoom(zoom) => self.zoom = zoom,
                Request::Torch(level) => self.set_torch(level),
                Request::Shoot(shot, _) => tell(
                    &self.socket,
                    &Reply::Failed(shot, "no camera is open".into()),
                ),
                Request::Record { .. } | Request::RecordStop => tell(
                    &self.socket,
                    &Reply::RecordFailed("no camera is open".into()),
                ),
                Request::Close => self.set_torch(0),
                Request::Focus(..) | Request::Release(_) | Request::Exposure(_) => {}
            }
        }
    }

    /// Opens `id` and runs its stream loop. If the very first frame after a
    /// cold boot times out in a high-resolution sensor mode, retry the open
    /// once before reporting the failure to the client; subsequent attempts
    /// normally deliver frames immediately.
    fn open_stream(
        &mut self,
        id: &str,
        size: Option<(u32, u32)>,
        open: &mut Option<(String, Option<(u32, u32)>)>,
    ) -> bool {
        let mut attempt = 0u32;
        loop {
            match self.stream(id, size) {
                Ok(Stop::Open(next, next_size)) => {
                    *open = Some((next, next_size));
                    return true;
                }
                Ok(Stop::Close) => return true,
                Ok(Stop::Gone) => return false,
                Err(error) => {
                    if attempt < 1 && error.ends_with("no frame from the sensor") {
                        attempt += 1;
                        eprintln!(
                            "braun: session {}: {error}; retrying {id} after first-frame timeout",
                            self.id
                        );
                        std::thread::sleep(std::time::Duration::from_millis(250));
                        continue;
                    }
                    self.set_torch(0);
                    eprintln!("braun: session {}: {error}", self.id);
                    tell(&self.socket, &Reply::Failed(0, error));
                    return true;
                }
            }
        }
    }

    /// Streams camera `id` in sensor mode `size` (when given) until the
    /// client asks for another, closes it or leaves, or another session takes
    /// the camera.
    fn stream(&mut self, id: &str, size: Option<(u32, u32)>) -> Result<Stop, String> {
        WANTED.store(self.id, Ordering::SeqCst);
        let _hardware = HARDWARE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let base = find(id).ok_or_else(|| format!("no camera {id}"))?;
        let size = size.or_else(|| preview_size(&base));
        let camera = match size {
            Some((width, height)) if base.width != width || base.height != height => {
                Arc::new(base.at_size(width, height).map_err(|error| format!("{}: {error}", base.name))?)
            }
            _ => base.clone(),
        };
        let camera_name = base.name.clone();
        let failed = |error: std::io::Error| format!("{camera_name}: {error}");
        let gpu = gpu();
        let gpu_dmabuf = gpu.as_ref().is_some_and(|gpu| gpu.supports_dmabuf());
        let mut device = Device::open(camera.clone(), gpu_dmabuf).map_err(failed)?;
        let tone = Tone::for_camera(&camera);
        let mut gpu_session = gpu.as_ref().and_then(|gpu| {
            match gpu.open_session(
                &camera,
                &tone,
                device.stride(),
                &device.dmabufs(),
                device.max_frame_bytes(),
            ) {
                Ok(session) => Some(session),
                Err(error) => {
                    eprintln!(
                        "braun: {}: GPU session failed ({error}); using CPU",
                        camera.id
                    );
                    None
                }
            }
        });
        let mut exposure = Exposure::of(20_000.0, &camera);
        let mut manual_exposure: Option<(f32, f32)> = None;
        device
            .expose(exposure.lines, exposure.gain)
            .map_err(failed)?;
        let mut rendering = Rendering::neutral(&camera.colour);
        let mut af_roi = (0.5f32, 0.5f32);
        let pda_enabled = device.has_pda();
        if pda_enabled {
            eprintln!("braun: {}: phase autofocus on RDI1", camera.id);
        }
        let mut sweep = if pda_enabled {
            None
        } else {
            camera
                .lens
                .as_ref()
                .map(|lens| Sweep::coarse(af_roi.0, af_roi.1, lens))
        };
        let mut focus = camera.lens.as_ref().map_or(0, |lens| lens.start);
        device.focus(focus).map_err(failed)?;
        // EIS on the main camera: gyro-driven crop/shift for preview and video.
        let mut stabilizer = matches!(camera.role, Some(camera::Role::Main))
            .then(Stabilizer::start);

        let slot_bytes = isp::largest_preview(&camera);
        let mut shared = Shared::create(SLOTS * slot_bytes).map_err(failed)?;
        let mut held = [false; SLOTS];
        let (width, height) = camera.upright();
        let opened = Reply::Opened {
            width,
            height,
            lens: camera.lens.is_some(),
            slots: SLOTS as u32,
            slot_bytes: slot_bytes as u32,
        };
        if proto::send(self.socket.as_fd(), &opened.encode(), &[shared.fd()]).is_err() {
            return Ok(Stop::Gone);
        }
        let mut since_exposure = 0;
        let mut exposure_stable = 0u32;
        let mut sequence = 0u64;
        let mut recorder: Option<Recorder> = None;
        let mut af_best = 0.0f32;
        let mut af_cooldown = 0u32;
        let mut af_low = 0u32;
        let mut pda_done = !pda_enabled;
        let mut pda_steps = 0u32;
        let mut pda_wait = 0u32;
        let mut pda_missing = 0u32;
        let mut pda_last_shift = 0.0f32;
        let mut pda_gain = 1.0f32;
        let mut pda_measured = false;
        // A photo that is waiting for the lens sweep to finish.
        let mut pending_shot: Option<(u32, Option<(u32, u32)>, Vec<OwnedFd>)> = None;

        // Take a photo from the live preview.  When the main camera is in a
        // fast binned preview mode, temporarily switch the sensor to its
        // maximum still mode for the shutter (50MP 8192x6144) and then return
        // to the binned preview.  The lens focus and preview exposure carry
        // over, so autofocus stays quick while every saved photo keeps the
        // sensor's maximum resolution and pixel count.
        macro_rules! shoot_now {
            ($shot:expr, $size:expr, $fds:expr) => {{
                let shot = $shot;
                let size = $size;
                let fds = $fds;
                let max_size = max_size(&base)
                    .filter(|&(w, h)| w > camera.width || h > camera.height)
                    .filter(|_| camera.width <= 4096 && recorder.is_none());
                if let Some((max_w, max_h)) = max_size {
                    gpu_session = None;
                    drop(device);
                    let high_camera = Arc::new(
                        base.at_size(max_w, max_h)
                            .map_err(|error| format!("{}: {error}", base.name))?,
                    );
                    let mut high_device = Device::open(high_camera, false).map_err(failed)?;
                    high_device.focus(focus).map_err(failed)?;
                    high_device.set_pda_roi(af_roi.0, af_roi.1);
                    high_device
                        .expose(exposure.lines, exposure.gain)
                        .map_err(failed)?;
                    self.shoot(shot, size, fds, &mut high_device, exposure, &rendering)
                        .map_err(failed)?;
                    drop(high_device);
                    device = Device::open(camera.clone(), gpu_dmabuf).map_err(failed)?;
                    device
                        .expose(exposure.lines, exposure.gain)
                        .map_err(failed)?;
                    device.focus(focus).map_err(failed)?;
                    device.set_pda_roi(af_roi.0, af_roi.1);
                    gpu_session = gpu.as_ref().and_then(|gpu| {
                        match gpu.open_session(
                            &camera,
                            &tone,
                            device.stride(),
                            &device.dmabufs(),
                            device.max_frame_bytes(),
                        ) {
                            Ok(session) => Some(session),
                            Err(error) => {
                                eprintln!(
                                    "braun: {}: GPU session failed after full-resolution photo ({error}); using CPU",
                                    camera.id
                                );
                                None
                            }
                        }
                    });
                    since_exposure = 0;
                    exposure_stable = 0;
                    eprintln!(
                        "braun: {}: captured {max_w}x{max_h} maximum-resolution photo, back to {}x{} preview",
                        camera.id, camera.width, camera.height
                    );
                } else {
                    self.shoot(shot, size, fds, &mut device, exposure, &rendering)
                        .map_err(failed)?;
                    device
                        .expose(exposure.lines, exposure.gain)
                        .map_err(failed)?;
                    since_exposure = 0;
                    exposure_stable = 0;
                }
            }};
        }
        loop {
            let mut shoot_pending = false;
            if WANTED.load(Ordering::SeqCst) != self.id {
                tell(
                    &self.socket,
                    &Reply::Failed(0, "another app took the camera".into()),
                );
                return Ok(Stop::Close);
            }
            loop {
                let (request, fds) = match self.next(false) {
                    Ok(Some(next)) => next,
                    Ok(None) => break,
                    Err(()) => return Ok(Stop::Gone),
                };
                match request {
                    Request::Open(next) => {
                        let desired = find(&next).and_then(|camera| preview_size(&camera));
                        if next != id || size != desired {
                            return Ok(Stop::Open(next, None));
                        }
                    }
                    Request::OpenSize(next, width, height) => {
                        let requested = Some((width, height));
                        if next != id || size != requested {
                            return Ok(Stop::Open(next, requested));
                        }
                    }
                    Request::Close => {
                        if let Some((shot, _, _)) = pending_shot.take() {
                            tell(
                                &self.socket,
                                &Reply::Failed(shot, "the camera closed before the photo".into()),
                            );
                        }
                        self.set_torch(0);
                        return Ok(Stop::Close);
                    }
                    Request::Zoom(zoom) => {
                        // The encoder's input size is fixed for the whole
                        // recording; zoom is back once it stops.
                        if recorder.is_none() {
                            self.zoom = zoom;
                        }
                    }
                    Request::Torch(level) => self.set_torch(level),
                    Request::Record {
                        codec,
                        width,
                        height,
                        fps,
                        bitrate_kbps,
                    } => {
                        let reply = if recorder.is_some() {
                            Reply::RecordFailed("already recording".into())
                        } else if let Some(file) = fds.into_iter().next().map(File::from) {
                            let (input_w, input_h) = isp::preview_size(&camera, self.zoom);
                            // Zero size follows the preview: landscape
                            // 1920x1080, or portrait 1080x1920 when the
                            // preview stands upright.
                            let (width, height) = if width == 0 && height == 0 {
                                if camera.width == 7680 && camera.height == 4320 {
                                    if input_h > input_w {
                                        (4320, 7680)
                                    } else {
                                        (7680, 4320)
                                    }
                                } else if input_h > input_w {
                                    (video::DEFAULT_HEIGHT, video::DEFAULT_WIDTH)
                                } else {
                                    (video::DEFAULT_WIDTH, video::DEFAULT_HEIGHT)
                                }
                            } else {
                                (width, height)
                            };
                            match video::Settings::resolve(
                                codec,
                                width,
                                height,
                                fps,
                                bitrate_kbps,
                            )
                            .and_then(|settings| {
                                Recorder::start(settings, input_w, input_h, file)
                                    .map(|recorder| (settings, recorder))
                            }) {
                                Ok((settings, rec)) => {
                                    recorder = Some(rec);
                                    Reply::Recording {
                                        width: settings.width,
                                        height: settings.height,
                                        fps: settings.fps,
                                        codec: settings.codec,
                                    }
                                }
                                Err(error) => Reply::RecordFailed(error),
                            }
                        } else {
                            Reply::RecordFailed("no file for the recording".into())
                        };
                        tell(&self.socket, &reply);
                    }
                    Request::RecordStop => {
                        let reply = match recorder.take() {
                            Some(rec) => match rec.stop() {
                                Ok((frames, bytes)) => Reply::Recorded { frames, bytes },
                                Err(error) => Reply::RecordFailed(error),
                            },
                            None => Reply::RecordFailed("nothing is being recorded".into()),
                        };
                        tell(&self.socket, &reply);
                    }
                    Request::Focus(x, y) => {
                        if let Some(lens) = &camera.lens {
                            af_roi = (x, y);
                            device.set_pda_roi(x, y);
                            af_best = 0.0;
                            af_cooldown = 0;
                            af_low = 0;
                            if pda_enabled {
                                sweep = None;
                                pda_done = false;
                                pda_steps = 0;
                                pda_wait = 0;
                                pda_missing = 0;
                                pda_last_shift = 0.0;
                                pda_gain = 1.0;
                                pda_measured = false;
                            } else {
                                sweep = Some(Sweep::coarse(x, y, lens));
                                pda_done = true;
                            }
                        }
                    }
                    Request::Release(slot) => {
                        if let Some(held) = held.get_mut(slot as usize) {
                            *held = false;
                        }
                    }
                    Request::Exposure(setting) => {
                        match setting {
                            Some((exposure_us, gain)) => {
                                manual_exposure = Some((exposure_us, gain));
                                exposure = Exposure::manual(exposure_us, gain, &camera);
                                device
                                    .expose(exposure.lines, exposure.gain)
                                    .map_err(failed)?;
                            }
                            None => {
                                manual_exposure = None;
                                since_exposure = AE_EVERY;
                            }
                        }
                        exposure_stable = 0;
                    }
                    Request::Shoot(shot, size) => {
                        if pending_shot.is_some() {
                            tell(
                                &self.socket,
                                &Reply::Failed(shot, "a photo is already being taken".into()),
                            );
                        } else if let Some(lens) = &camera.lens {
                            if pda_enabled && pda_done && sweep.is_none() {
                                // The phase loop already focused the lens;
                                // take the photo at that position (at full
                                // sensor resolution even from binned preview).
                                shoot_now!(shot, size, fds);
                            } else {
                                // Wait for an active sweep, or make a fresh one
                                // at the last focus point, before the lens is used.
                                if sweep.is_none() {
                                    sweep = Some(Sweep::coarse(af_roi.0, af_roi.1, lens));
                                    af_best = 0.0;
                                    af_cooldown = 0;
                                    af_low = 0;
                                    pda_done = true;
                                }
                                pending_shot = Some((shot, size, fds));
                            }
                        } else {
                            shoot_now!(shot, size, fds);
                        }
                    }
                }
            }

            let frame = device.latest_frame().map_err(failed)?;
            let mut cpu_preview = None;
            let (bgra, pw, ph, stats) = if let Some(gs) = &mut gpu_session {
                match gs.preview(
                    frame.index,
                    frame.data,
                    &camera,
                    &rendering,
                    exposure.digital,
                    self.zoom,
                ) {
                    Ok(result) => result,
                    Err(error) => {
                        eprintln!(
                            "braun: {}: GPU preview failed ({error}); falling back to CPU",
                            camera.id
                        );
                        gpu_session = None;
                        let (preview, stats) = isp::preview(
                            frame.data,
                            frame.stride,
                            &camera,
                            &rendering,
                            exposure.digital,
                            self.zoom,
                            &tone,
                        );
                        let (w, h) = (preview.width, preview.height);
                        let preview = cpu_preview.insert(preview);
                        (preview.bgra.as_mut_slice(), w, h, stats)
                    }
                }
            } else {
                let (preview, stats) = isp::preview(
                    frame.data,
                    frame.stride,
                    &camera,
                    &rendering,
                    exposure.digital,
                    self.zoom,
                    &tone,
                );
                let (w, h) = (preview.width, preview.height);
                let preview = cpu_preview.insert(preview);
                (preview.bgra.as_mut_slice(), w, h, stats)
            };
            isp::undistort_preview(bgra, pw, ph, &camera, self.zoom);
            if let Some(stabilizer) = &mut stabilizer
                && let Some((dx, dy, roll, crop)) = stabilizer.update(pw, ph)
            {
                isp::stabilize_bgra(bgra, pw, ph, dx, dy, roll, crop);
            }
            let sensitivity = (exposure.gain * exposure.digital).max(1.0);
            let (sharpen, denoise, noise) = isp::finish_strengths(&camera, sensitivity, exposure.gain);
            isp::finish_bgra(bgra, pw, ph, sharpen, denoise, noise);
            let encoder_left = recorder.as_mut().is_some_and(|rec| rec.exited());
            if encoder_left {
                let rec = recorder.take().expect("recorder is active");
                let reply = match rec.stop() {
                    Ok((frames, bytes)) => Reply::Recorded { frames, bytes },
                    Err(error) => Reply::RecordFailed(error),
                };
                tell(&self.socket, &reply);
            }
            if let Some(rec) = &recorder {
                rec.push(bgra);
            }
            since_exposure += 1;
            let mut ae_changed = false;
            if manual_exposure.is_none()
                && since_exposure >= AE_EVERY
                && let Some(next) = isp::meter(&stats, exposure, &camera)
            {
                exposure = next;
                device
                    .expose(exposure.lines, exposure.gain)
                    .map_err(failed)?;
                since_exposure = 0;
                ae_changed = true;
            }
            if ae_changed {
                exposure_stable = 0;
            } else {
                exposure_stable = exposure_stable.saturating_add(1);
            }
            let lux = isp::lux_index(exposure.total(&camera));
            isp::balance(&stats, &mut rendering, &camera.colour, sensitivity, lux);
            if !pda_done
                && sweep.is_none()
                && exposure_stable >= SETTLED_FRAMES
                && let Some(lens) = &camera.lens
            {
                if pda_wait > 0 {
                    pda_wait -= 1;
                } else if let Some(measured) = device.pda() {
                    pda_missing = 0;
                    let shift = measured.shift;
                    // The phase shift is measured in pixels of the active
                    // sensor readout: 8192-wide 50MP modes have twice the
                    // pixels (and twice the shift in pixels) of the binned
                    // 4096-wide mode the slope was calibrated on.
                    let pixel_scale = (camera.width as f32 / 4096.0).max(1.0);
                    let slope = PDAF_SLOPE * pixel_scale;
                    let deadband = PDAF_DEADBAND * pixel_scale;
                    // Full Newton steps converge in one move far from focus.
                    // If a step overshoots (the phase changes sign), damp the
                    // following steps so the lens settles without hunting.
                    if pda_measured && shift * pda_last_shift < 0.0 {
                        pda_gain = (pda_gain * 0.5).max(0.35);
                    } else if pda_measured && shift.abs() < pda_last_shift.abs() {
                        pda_gain = (pda_gain * 1.15).min(1.0);
                    }
                    pda_last_shift = shift;
                    pda_measured = true;
                    let delta = ((-shift / slope) * pda_gain).round() as i32;
                    let sharpness = isp::sharpness_slice(bgra, pw, ph, af_roi.0, af_roi.1);
                    eprintln!(
                        "braun: {}: pdaf shift {:+.4} px at focus {} (delta {}, gain {:.2}), sharpness {:.2}",
                        camera.id, shift, focus, delta, pda_gain, sharpness
                    );
                    if shift.abs() <= deadband || pda_steps >= PDAF_MAX_STEPS {
                        pda_done = true;
                        af_best = sharpness;
                        af_cooldown = REFOCUS_COOLDOWN;
                        af_low = 0;
                        eprintln!(
                            "braun: {}: pdaf focus {} (shift {:+.4}, sharpness {:.2})",
                            camera.id, focus, shift, af_best
                        );
                        // A photo waiting for the PDAF lock goes once the
                        // preview buffers for this frame are released below.
                        shoot_pending = pending_shot.is_some();
                    } else {
                        let move_by = delta.clamp(-PDAF_MAX_STEP, PDAF_MAX_STEP);
                        let target = (focus as i64 + move_by as i64)
                            .clamp(*lens.travel.start() as i64, *lens.travel.end() as i64)
                            as u32;
                        focus = target;
                        device.focus(focus).map_err(failed)?;
                        pda_steps += 1;
                        pda_wait = PDAF_SETTLE_FRAMES;
                    }
                } else {
                    pda_missing += 1;
                    if pda_missing >= 30 {
                        pda_done = true;
                        sweep = camera
                            .lens
                            .as_ref()
                            .map(|lens| Sweep::coarse(af_roi.0, af_roi.1, lens));
                        eprintln!(
                            "braun: {}: no phase measurement; falling back to contrast autofocus",
                            camera.id
                        );
                    }
                }
            }
            if exposure_stable >= SETTLED_FRAMES
                && let Some(active) = &mut sweep
                && let Some(best) =
                    step_sweep(active, bgra, pw, ph, &device, &mut focus).map_err(failed)?
            {
                eprintln!(
                    "braun: {}: focus {} (sharpness {:.2})",
                    camera.id, focus, best
                );
                sweep = None;
                af_best = best;
                af_cooldown = REFOCUS_COOLDOWN;
                af_low = 0;
                shoot_pending = pending_shot.is_some();
            }
            if sweep.is_none()
                && pending_shot.is_none()
                && camera.lens.is_some()
                && exposure_stable >= SETTLED_FRAMES
            {
                if af_cooldown > 0 {
                    af_cooldown -= 1;
                    af_low = 0;
                } else {
                    let now = isp::sharpness_slice(bgra, pw, ph, af_roi.0, af_roi.1);
                    if af_best > 0.0 && now < af_best * REFOCUS_RATIO {
                        af_low = af_low.saturating_add(1);
                        if af_low >= REFOCUS_FRAMES {
                            if pda_enabled {
                                pda_done = false;
                                pda_steps = 0;
                                pda_wait = 0;
                                pda_missing = 0;
                                pda_last_shift = 0.0;
                                pda_gain = 1.0;
                                pda_measured = false;
                            } else {
                                sweep = camera
                                    .lens
                                    .as_ref()
                                    .map(|lens| Sweep::coarse(af_roi.0, af_roi.1, lens));
                            }
                            af_low = 0;
                        }
                    } else {
                        af_low = 0;
                    }
                }
            }
            // A client still reading every slot misses this frame.
            if let Some(slot) = held.iter().position(|held| !held)
                && shared.write(slot * slot_bytes, bgra)
            {
                held[slot] = true;
                sequence += 1;
                let frame = Reply::Frame {
                    slot: slot as u32,
                    width: pw as u32,
                    height: ph as u32,
                    sequence,
                };
                if proto::send(self.socket.as_fd(), &frame.encode(), &[]).is_err() {
                    return Ok(Stop::Gone);
                }
            }
            if shoot_pending {
                if let Some((shot, size, fds)) = pending_shot.take() {
                    shoot_now!(shot, size, fds);
                }
            }
        }
    }

    /// Takes photo `shot`: keeps the raw frame if asked, takes the burst,
    /// and develops it on a thread of its own into the client's file.
    fn shoot(
        &self,
        shot: u32,
        size: Option<(u32, u32)>,
        fds: Vec<OwnedFd>,
        device: &mut Device,
        exposure: Exposure,
        rendering: &Rendering,
    ) -> std::io::Result<()> {
        let mut files = fds.into_iter().map(File::from);
        let Some(jpeg) = files.next() else {
            tell(
                &self.socket,
                &Reply::Failed(shot, "no file for the photo".into()),
            );
            return Ok(());
        };
        if let (Some(raw), Some(notes)) = (files.next(), files.next()) {
            keep_raw(device, raw, notes, exposure, rendering)?;
        }
        let groups = burst(device, exposure)?;
        tell(&self.socket, &Reply::Captured(shot));
        let camera = device.camera.clone();
        let stride = device.stride();
        let socket = self.socket.clone();
        let rendering = rendering.clone();
        let base = exposure.on_sensor(&camera);
        let sensitivity = (exposure.gain * exposure.digital).max(1.0);
        let zoom = self.zoom;
        std::thread::spawn(move || {
            let reply = match photo::develop(
                &groups,
                &camera,
                stride,
                base,
                exposure.digital,
                sensitivity,
                zoom,
                size,
                &rendering,
                jpeg,
            ) {
                Ok(()) => Reply::Saved(shot),
                Err(error) => Reply::Failed(shot, format!("developing the photo: {error}")),
            };
            tell(&socket, &reply);
        });
        Ok(())
    }
}

/// Measures the frame for the sweep and moves the lens on; `Some(score)`
/// once the lens is at the sharpest position found, with that sweep's best
/// sharpness for continuous autofocus.
fn step_sweep(
    sweep: &mut Sweep,
    bgra: &[u8],
    width: usize,
    height: usize,
    device: &Device,
    focus: &mut u32,
) -> std::io::Result<Option<f32>> {
    if sweep.wait > 0 {
        sweep.wait -= 1;
        return Ok(None);
    }
    if sweep.next > 0 {
        let at = sweep.positions[sweep.next - 1];
        sweep.scores.push((
            at,
            isp::sharpness_slice(bgra, width, height, sweep.x, sweep.y),
        ));
    }
    if sweep.next == sweep.positions.len() {
        let (best, best_score) = sweep
            .scores
            .iter()
            .fold((sweep.positions[0], f32::MIN), |a, &b| {
                if b.1 > a.1 { b } else { a }
            });
        if sweep.fine {
            *focus = best;
            device.focus(best)?;
            return Ok(Some(best_score));
        }
        sweep.fine = true;
        let start = best
            .saturating_sub(sweep.coarse_step / 2)
            .max(*sweep.travel.start());
        let end = (best + sweep.coarse_step / 2).min(*sweep.travel.end());
        sweep.positions = (start..=end).step_by(sweep.fine_step as usize).collect();
        sweep.scores.clear();
        sweep.next = 0;
    }
    let at = sweep.positions[sweep.next];
    device.focus(at)?;
    sweep.next += 1;
    // The frame being exposed while the lens moves is soft; measure the next.
    sweep.wait = 1;
    Ok(None)
}

/// Takes the bracketed burst around `exposure`.
fn burst(device: &mut Device, exposure: Exposure) -> std::io::Result<Vec<Group>> {
    let camera = device.camera.clone();
    // Full-resolution 50MP / 8K modes frame four times the pixels of the
    // binned preview; one clean frame keeps the burst memory and the CPU
    // development time bounded instead of holding 16 full-size raws.
    let high_res = camera.width >= 7000 || camera.height >= 5000;
    // In dim light a single 50MP frame is noticeably noisier than the stock
    // camera; take more full-resolution frames and let the existing
    // alignment/merge average their noise. Bright light keeps one frame, dim
    // indoor uses two, darker scenes three, and night four.
    let sensitivity = exposure.gain * exposure.digital;
    let high_frames = if sensitivity >= 12.0 {
        4
    } else if sensitivity >= 4.0 {
        3
    } else if sensitivity >= 1.75 {
        2
    } else {
        1
    };
    let high_bracket: [(f32, usize); 1] = [(1.0, high_frames)];
    let bracket: &[(f32, usize)] = if high_res { &high_bracket } else { &BRACKET };
    let mut groups = Vec::new();
    for &(factor, count) in bracket {
        let total = exposure.on_sensor(&camera) * factor;
        // High-resolution single frames may use the full still exposure
        // budget (up to 150 ms) instead of the 33 ms preview cap: a longer
        // exposure with less analogue gain is what keeps shadows clean.
        let group_exposure = if factor > 1.0 || high_res {
            Exposure::of_with_max(total, &camera, camera.max_lines_still)
        } else {
            Exposure::of(total, &camera)
        };
        device.expose(group_exposure.lines, group_exposure.gain)?;
        for _ in 0..SETTLE {
            device.frame()?;
        }
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            frames.push(device.frame()?.data.to_vec());
        }
        groups.push(Group {
            exposure: group_exposure.on_sensor(&camera),
            frames,
        });
    }
    Ok(groups)
}

/// Writes the raw frame the preview shows to `raw` (packed RAW10 as the
/// sensor sends it) and how it was exposed and rendered to `notes`.
fn keep_raw(
    device: &mut Device,
    mut raw: File,
    mut notes: File,
    exposure: Exposure,
    rendering: &Rendering,
) -> std::io::Result<()> {
    let camera = device.camera.clone();
    let stride = device.stride();
    let frame = device.frame()?;
    raw.write_all(frame.data)?;
    let text = format!(
        "sensor {}\nwidth {}\nheight {}\nstride {}\nbayer {:?}\nblack {}\nlines {}\ngain {}\ndigital {}\nexposure_us {}\nwb {} {} {}\nlight {}\nct {}\nccm {}\n",
        camera.name,
        camera.width,
        camera.height,
        stride,
        camera.bayer,
        camera.black,
        exposure.lines,
        exposure.gain,
        exposure.digital,
        exposure.lines as f32 * camera.line_us,
        rendering.wb[0],
        rendering.wb[1],
        rendering.wb[2],
        rendering.light,
        rendering.ct,
        rendering.ccm.map(|value| value.to_string()).join(" "),
    );
    notes.write_all(text.as_bytes())
}
