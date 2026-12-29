//! A camera routed to memory and streaming, through qcom-camss: the sensor's
//! CSIPHY to CSID 0 to the first raw dump interface of VFE 0, so one camera
//! streams at a time. Nothing on the way processes the frames: they arrive
//! as the sensor's packed 10-bit Bayer samples, and everything after that is
//! braun's (`isp`, `photo`).
//!
//! On the main camera a second raw dump interface (RDI1) captures the
//! sensor's DT 0x30 stream (4096x768): a four-row averaged, half-gain copy of
//! the scene that carries the 2PD phase signal. Its residual against a linear
//! fit of the main frame gives autofocus phase directly.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;

use crate::camera::{Camera, Pipeline, Role};
use crate::media::Graph;
use crate::v4l2::{
    self, Buffer, ExportBuffer, Format, PixFormatMplane, Plane, RequestBuffers, cid, ioctl,
};

const CSID: &str = "msm_csid0";
const RDI: &str = "msm_vfe0_rdi0";
const VIDEO: &str = "msm_vfe0_video0";
const AUX_RDI: &str = "msm_vfe0_rdi1";
const AUX_VIDEO: &str = "msm_vfe0_video1";
/// The most CSIPHYs and CSIDs a camss SoC has; links to the ones a graph
/// lacks are off already.
const CSIPHYS: u32 = 8;
const CSIDS: u32 = 5;
const VFES: u32 = 4;
/// Buffers queued to the video node.
const BUFFERS: u32 = 4;

/// Phase autofocus sampling: every 8th column of both frames inside a square
/// window around the focus point whose half-side is a quarter of the raw
/// frame's shorter side.
const PDA_COL_STEP: usize = 8;
const PDA_ROI_DIVISOR: usize = 4;

/// One mmap'd capture buffer (plus its exported DMA-BUF fd when supported).
struct Mapping {
    data: *mut u8,
    length: usize,
    dmabuf: Option<OwnedFd>,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: mapped by `Capture::open` with this length.
        unsafe { libc::munmap(self.data.cast(), self.length) };
    }
}

/// A frame the driver handed over; it goes back with the next `frame`.
pub struct Frame<'a> {
    pub index: usize,
    pub data: &'a [u8],
    pub stride: usize,
}

/// Phase autofocus measurement from one pair of main and embedded frames.
#[derive(Clone, Copy, Debug)]
pub struct PdaMeasurement {
    /// Estimated phase displacement in full-resolution pixels.
    pub shift: f32,
}

/// One VFE raw dump interface (video node) and its buffers.
struct Capture {
    video: File,
    buffers: Vec<Mapping>,
    stride: usize,
    width: u32,
    height: u32,
    /// A frame is out with the caller.
    held: Option<u32>,
}

impl Capture {
    fn open(
        video: File,
        width: u32,
        height: u32,
        pixelformat: u32,
        min_stride: usize,
        req_flags: u8,
    ) -> io::Result<Self> {
        let mut format = Format {
            kind: v4l2::BUF_TYPE_VIDEO_CAPTURE_MPLANE,
            _pad: 0,
            pix: PixFormatMplane {
                width,
                height,
                pixelformat,
                field: v4l2::FIELD_NONE,
                num_planes: 1,
                ..Default::default()
            },
            _rest: [0; 200 - size_of::<PixFormatMplane>()],
            _align: [],
        };
        ioctl(&video, v4l2::VIDIOC_S_FMT, &mut format)?;
        let plane = format.pix.planes[0];
        let stride = plane.bytesperline as usize;
        if stride < min_stride {
            return Err(io::Error::other("video node refused the raw format"));
        }

        let mut request = RequestBuffers {
            count: BUFFERS,
            kind: v4l2::BUF_TYPE_VIDEO_CAPTURE_MPLANE,
            memory: v4l2::MEMORY_MMAP,
            flags: req_flags,
            ..Default::default()
        };
        if ioctl(&video, v4l2::VIDIOC_REQBUFS, &mut request).is_err() && req_flags != 0 {
            request.flags = 0;
            ioctl(&video, v4l2::VIDIOC_REQBUFS, &mut request)?;
        }
        let mut capture = Self {
            video,
            buffers: Vec::new(),
            stride,
            width,
            height,
            held: None,
        };
        for index in 0..request.count {
            let mut planes = [Plane::default(); 1];
            let mut buffer = capture.buffer(index, &mut planes);
            ioctl(&capture.video, v4l2::VIDIOC_QUERYBUF, &mut buffer)?;
            let length = planes[0].length as usize;
            // SAFETY: maps the driver's buffer at the offset it gave.
            let data = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    length,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    capture.video.as_raw_fd(),
                    planes[0].mem_offset as libc::off_t,
                )
            };
            if data == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            let mut exp = ExportBuffer {
                kind: v4l2::BUF_TYPE_VIDEO_CAPTURE_MPLANE,
                index,
                plane: 0,
                flags: (libc::O_RDONLY | libc::O_CLOEXEC) as u32,
                ..Default::default()
            };
            let dmabuf =
                if ioctl(&capture.video, v4l2::VIDIOC_EXPBUF, &mut exp).is_ok() && exp.fd >= 0 {
                    // SAFETY: kernel just created this fd for us via VIDIOC_EXPBUF.
                    Some(unsafe { OwnedFd::from_raw_fd(exp.fd) })
                } else {
                    None
                };
            capture.buffers.push(Mapping {
                data: data.cast(),
                length,
                dmabuf,
            });
            capture.queue(index)?;
        }
        Ok(capture)
    }

    fn stream_on(&self) -> io::Result<()> {
        let mut kind = v4l2::BUF_TYPE_VIDEO_CAPTURE_MPLANE as i32;
        ioctl(&self.video, v4l2::VIDIOC_STREAMON, &mut kind)
    }

    fn buffer(&self, index: u32, planes: &mut [Plane; 1]) -> Buffer {
        Buffer {
            index,
            kind: v4l2::BUF_TYPE_VIDEO_CAPTURE_MPLANE,
            bytesused: 0,
            flags: 0,
            field: 0,
            timestamp: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            timecode: [0; 4],
            sequence: 0,
            memory: v4l2::MEMORY_MMAP,
            planes: planes.as_mut_ptr(),
            length: 1,
            reserved2: 0,
            request_fd: 0,
        }
    }

    fn queue(&self, index: u32) -> io::Result<()> {
        let mut planes = [Plane::default(); 1];
        let mut buffer = self.buffer(index, &mut planes);
        ioctl(&self.video, v4l2::VIDIOC_QBUF, &mut buffer)
    }

    fn dequeue_index(&mut self, drain: bool) -> io::Result<u32> {
        if let Some(index) = self.held.take() {
            self.queue(index)?;
        }
        let mut poll = libc::pollfd {
            fd: self.video.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd for the video node. Full-resolution 50MP/8K
        // modes can take a moment to deliver their first frame after the
        // sensor has been idle, so allow up to four seconds before treating
        // the stream as dead.
        let ready = unsafe { libc::poll(&mut poll, 1, 4000) };
        if ready == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no frame from the sensor",
            ));
        }
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut planes = [Plane::default(); 1];
        let mut buffer = self.buffer(0, &mut planes);
        ioctl(&self.video, v4l2::VIDIOC_DQBUF, &mut buffer)?;
        let mut index = buffer.index;
        if drain {
            for _ in 0..self.buffers.len() {
                poll.revents = 0;
                // SAFETY: non-blocking poll to check for a fresher frame.
                if unsafe { libc::poll(&mut poll, 1, 0) } <= 0 {
                    break;
                }
                self.queue(index)?;
                let mut next = self.buffer(0, &mut planes);
                ioctl(&self.video, v4l2::VIDIOC_DQBUF, &mut next)?;
                index = next.index;
            }
        }
        self.held = Some(index);
        Ok(index)
    }

    fn frame(&mut self, drain: bool) -> io::Result<Frame<'_>> {
        let index = self.dequeue_index(drain)?;
        let mapping = &self.buffers[index as usize];
        let size = self.stride * self.height as usize;
        // SAFETY: the driver filled this buffer and gave it back; it is not
        // queued again until the frame is dropped by the next dequeue.
        let data = unsafe { std::slice::from_raw_parts(mapping.data, size.min(mapping.length)) };
        Ok(Frame {
            index: index as usize,
            data,
            stride: self.stride,
        })
    }

    fn slice(&self, index: u32) -> &[u8] {
        let mapping = &self.buffers[index as usize];
        let size = self.stride * self.height as usize;
        // SAFETY: the buffer is mapped for its whole length and the driver
        // has finished writing it.
        unsafe { std::slice::from_raw_parts(mapping.data, size.min(mapping.length)) }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let mut kind = v4l2::BUF_TYPE_VIDEO_CAPTURE_MPLANE as i32;
        let _ = ioctl(&self.video, v4l2::VIDIOC_STREAMOFF, &mut kind);
        self.buffers.clear();
        let mut request = RequestBuffers {
            count: 0,
            kind: v4l2::BUF_TYPE_VIDEO_CAPTURE_MPLANE,
            memory: v4l2::MEMORY_MMAP,
            ..Default::default()
        };
        let _ = ioctl(&self.video, v4l2::VIDIOC_REQBUFS, &mut request);
    }
}

pub struct Device {
    pub camera: Arc<Camera>,
    sensor: File,
    /// Held open while streaming: the focus motor powers down a second
    /// after its node closes.
    lens: Option<File>,
    main: Capture,
    aux: Option<Capture>,
    /// Vertical blanking lines currently programmed on the sensor.
    vblank: u32,
    /// Phase measurement from the latest pair of preview frames.
    pda: Option<PdaMeasurement>,
    /// Focus point in upright preview coordinates, 0 to 1.
    pda_roi: (f32, f32),
}

// The mappings are only touched from the thread that owns the device.
unsafe impl Send for Device {}

/// The 10-bit sample at `x` of a packed MIPI RAW10 row.
#[inline]
fn raw10(row: &[u8], x: usize) -> f32 {
    let group = x / 4 * 5;
    let low = (row[group + 4] >> (2 * (x % 4))) & 3;
    ((row[group + x % 4] as u32) << 2 | low as u32) as f32
}

/// Maps a point of the upright preview (0..1 across and down) to the sensor's
/// raw frame coordinates, undoing the camera's rotation and mirror.
fn raw_point(rotation: u32, mirror: bool, x: f32, y: f32) -> (f32, f32) {
    let mut ox = x.clamp(0.0, 1.0);
    let oy = y.clamp(0.0, 1.0);
    if mirror {
        ox = 1.0 - ox;
    }
    match rotation % 360 {
        90 => (oy, 1.0 - ox),
        180 => (1.0 - ox, 1.0 - oy),
        270 => (1.0 - oy, ox),
        _ => (ox, oy),
    }
}

/// Compares the embedded DT 0x30 frame against a block-averaged copy of the
/// main frame, in a square window around the focus point. The residual is
/// the phase signal; its correlation with the block image's horizontal
/// gradient gives the shift.
///
/// The sensor's phase stream geometry depends on the readout mode:
/// - binned 4096x3072: aux is 4096x768 (same width, four rows averaged);
/// - full-resolution 50MP 8192x6144: aux is 4096x3072 (2x2 averaged, at
///   full gain rather than the half gain of the binned mode).
/// The scale factors `sx`/`sy` map aux pixels back to main pixels.
fn measure_phase(
    main: &[u8],
    main_stride: usize,
    aux: &[u8],
    aux_stride: usize,
    width: usize,
    main_height: usize,
    roi: (f32, f32),
) -> Option<PdaMeasurement> {
    let aux_width = aux_stride * 4 / 5;
    let aux_height = aux.len() / aux_stride.max(1);
    if aux_width == 0 || aux_height == 0 || main_height % aux_height != 0
        || width % aux_width != 0
        || main.len() < main_stride * main_height
    {
        return None;
    }
    let (sx, sy) = (width / aux_width, main_height / aux_height);
    if sx == 0 || sy == 0 {
        return None;
    }
    let half_main = (width.min(main_height) / PDA_ROI_DIVISOR).max(PDA_COL_STEP * 4 * sx);
    let half_x = (half_main / sx).max(PDA_COL_STEP * 4);
    let half_y = (half_main / sy).max(1);
    let cx = (roi.0 * aux_width as f32).round() as isize;
    let cy = (roi.1 * aux_height as f32).round() as isize;
    let x0 = (cx - half_x as isize).clamp(0, aux_width as isize - 1) as usize;
    let x1 = (cx + half_x as isize).clamp(1, aux_width as isize) as usize;
    let y0 = (cy - half_y as isize).clamp(0, aux_height as isize - 1) as usize;
    let y1 = (cy + half_y as isize).clamp(1, aux_height as isize) as usize;
    let cols_total = aux_width / PDA_COL_STEP;
    let i0 = x0 / PDA_COL_STEP;
    let i1 = ((x1 + PDA_COL_STEP - 1) / PDA_COL_STEP).min(cols_total);
    if i1 <= i0 + 2 {
        return None;
    }
    let cols = i1 - i0;
    if y1 <= y0 + 1 {
        return None;
    }
    let mut emb = Vec::with_capacity(cols);
    let mut avg = Vec::with_capacity(cols);

    // First pass: fit emb = a * block_average(main) + b.
    let (mut n, mut se, mut sm, mut see, mut smm, mut sem) =
        (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
    for y in y0..y1 {
        let ar = &aux[y * aux_stride..y * aux_stride + aux_stride];
        for i in i0..i1 {
            let ax = i * PDA_COL_STEP;
            let e = raw10(ar, ax) as f64;
            let mx = ax * sx;
            let mut sum = 0u32;
            for dy in 0..sy {
                let row = &main[(y * sy + dy) * main_stride..];
                for dx in 0..sx {
                    sum += raw10(row, mx + dx) as u32;
                }
            }
            let m = sum as f64 / (sx * sy) as f64;
            n += 1.0;
            se += e;
            sm += m;
            see += e * e;
            smm += m * m;
            sem += e * m;
        }
    }
    let se2 = n * see - se * se;
    let sm2 = n * smm - sm * sm;
    if se2 <= 0.0 || sm2 <= 0.0 {
        return None;
    }
    let a = (n * sem - se * sm) / sm2;
    let b = (se - a * sm) / n;
    // A genuine DT 0x30 frame is a high-correlation copy of the main frame's
    // spatial block average (about 0.5 gain in binned modes, about 1.0 in the
    // full-resolution remosaic mode). Anything else (e.g. RDI1 falling back to
    // the main DT 0x2b stream) is not the phase image.
    let corr = (n * sem - se * sm) / (se2 * sm2).sqrt();
    if corr < 0.80 || !(0.25..=1.5).contains(&a) {
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if std::env::var_os("BRAUN_DEBUG_PDA").is_some()
            && !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            eprintln!(
                "braun: pda debug: corr {corr:.3} a {a:.3} n {n:.0} se {:.1} sm {:.1} aux {aux_width}x{aux_height}",
                se / n,
                sm / n
            );
        }
        return None;
    }

    // Second pass: residual against the horizontal gradient of the block
    // image. The gradient and residual live on the aux pixel grid; multiply
    // the measured shift by `sx` to express it in main-frame pixels.
    let (mut sd, mut sdd) = (0.0f64, 0.0f64);
    for y in y0..y1 {
        emb.clear();
        avg.clear();
        let ar = &aux[y * aux_stride..y * aux_stride + aux_stride];
        for i in i0..i1 {
            let ax = i * PDA_COL_STEP;
            emb.push(raw10(ar, ax));
            let mx = ax * sx;
            let mut sum = 0u32;
            for dy in 0..sy {
                let row = &main[(y * sy + dy) * main_stride..];
                for dx in 0..sx {
                    sum += raw10(row, mx + dx) as u32;
                }
            }
            avg.push(sum as f32 / (sx * sy) as f32);
        }
        for i in 1..cols - 1 {
            let residual = emb[i] as f64 - (a * avg[i] as f64 + b);
            let gradient = (avg[i + 1] - avg[i - 1]) as f64 * 0.5;
            sd += residual * gradient;
            sdd += gradient * gradient;
        }
    }
    if sdd < 1.0e-3 {
        return None;
    }
    let shift = (sd / sdd / PDA_COL_STEP as f64 * sx as f64) as f32;
    shift.is_finite().then_some(PdaMeasurement { shift })
}

impl Device {
    /// Routes `camera` through its media pipeline, sets every pad to its mode
    /// and starts streaming. When `gpu_dmabuf` is true, MediaTek buffers are
    /// requested coherent (zero CPU cache invalidation per preview frame since
    /// the GPU reads the DMA-BUF directly from DRAM).
    pub fn open(camera: Arc<Camera>, gpu_dmabuf: bool) -> io::Result<Self> {
        let graph = Graph::open(&camera.media)?;
        let format = |file: &File, pad: u32| {
            v4l2::set_subdev_format(
                file,
                pad,
                camera.width,
                camera.height,
                camera.sensor_bayer.mbus_code(),
            )
        };
        let sensor = graph.node(&camera.entity)?;
        let (video, pixelformat, min_stride, req_flags, aux_video) = match &camera.pipeline {
            Pipeline::QcomCamss => {
                // Clear every route a previous camera (or portraitd's dual
                // capture) may have left enabled. A CSIPHY linked to another
                // CSID, or a CSID still feeding another VFE, makes the new
                // route fail with EBUSY when its source pad is already in use.
                for index in 0..CSIPHYS {
                    for csid in 0..CSIDS {
                        graph.link(
                            &format!("msm_csiphy{index}"),
                            1,
                            &format!("msm_csid{csid}"),
                            0,
                            false,
                        )?;
                    }
                }
                for csid in 0..CSIDS {
                    for vfe in 0..VFES {
                        for (pad, rdi) in [(1, "rdi0"), (2, "rdi1"), (3, "rdi2")] {
                            graph.link(
                                &format!("msm_csid{csid}"),
                                pad,
                                &format!("msm_vfe{vfe}_{rdi}"),
                                0,
                                false,
                            )?;
                        }
                    }
                }
                graph.link(&camera.phy, 1, CSID, 0, true)?;
                graph.link(CSID, 1, RDI, 0, true)?;

                format(&sensor, 0)?;
                let phy = graph.node(&camera.phy)?;
                format(&phy, 0)?;
                format(&phy, 1)?;
                let csid = graph.node(CSID)?;
                format(&csid, 0)?;
                format(&csid, 1)?;
                let rdi = graph.node(RDI)?;
                format(&rdi, 0)?;
                format(&rdi, 1)?;

                // Main camera: also capture the sensor's DT 0x30 PDAF stream
                // (a quarter-height frame, VC0) on RDI1 while RDI0 carries the
                // main frame. This works for the binned 4096x3072 mode
                // (4096x768) and the 50MP 8192x6144 remosaic mode (8192x1536),
                // so phase autofocus stays fast even at maximum resolution.
                let mut aux_video = None;
                let dual = matches!(camera.role, Some(Role::Main))
                    && camera.width >= 4096
                    && camera.height >= 3072
                    && camera.height % 4 == 0;
                if dual {
                    let override_size = std::env::var("BRAUN_AUX_SIZE").ok().and_then(|text| {
                        let (w, h) = text.split_once('x')?;
                        Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
                    });
                    // Binned 4096x3072 sensors emit a 4096x768 phase stream
                    // (same width, quarter height); the 50MP/8K full-resolution
                    // remosaic modes emit a half-width, half-height stream
                    // (8192x6144 -> 4096x3072) at full gain.
                    let default_aux = if camera.width > 4096 || camera.height > 3072 {
                        (camera.width / 2, camera.height / 2)
                    } else {
                        (camera.width, camera.height / 4)
                    };
                    let (aux_w, aux_h) = override_size.unwrap_or(default_aux);
                    let setup = (|| -> io::Result<File> {
                        graph.link(CSID, 2, AUX_RDI, 0, true)?;
                        v4l2::set_subdev_format(
                            &csid,
                            2,
                            aux_w,
                            aux_h,
                            camera.sensor_bayer.mbus_code(),
                        )?;
                        let aux_rdi = graph.node(AUX_RDI)?;
                        v4l2::set_subdev_format(
                            &aux_rdi,
                            0,
                            aux_w,
                            aux_h,
                            camera.sensor_bayer.mbus_code(),
                        )?;
                        v4l2::set_subdev_format(
                            &aux_rdi,
                            1,
                            aux_w,
                            aux_h,
                            camera.sensor_bayer.mbus_code(),
                        )?;
                        graph.node(AUX_VIDEO)
                    })();
                    match setup {
                        Ok(node) => aux_video = Some((node, aux_w, aux_h)),
                        Err(error) => {
                            let _ = graph.link(CSID, 2, AUX_RDI, 0, false);
                            eprintln!(
                                "braun: {}: embedded PDAF stream unavailable ({error})",
                                camera.id
                            );
                        }
                    }
                }
                (
                    graph.node(VIDEO)?,
                    camera.sensor_bayer.fourcc(),
                    camera.width as usize * 5 / 4,
                    0,
                    aux_video,
                )
            }
            Pipeline::MtkSeninf { camsv, video } => {
                graph.link(&camera.entity, 0, &camera.phy, 0, true)?;
                graph.link(&camera.phy, 1, camsv, 0, true)?;

                format(&sensor, 0)?;
                let phy = graph.node(&camera.phy)?;
                format(&phy, 0)?;
                let camsv_sd = graph.node(camsv)?;
                format(&camsv_sd, 0)?;
                (
                    graph.node(video)?,
                    camera.sensor_bayer.fourcc_u16(),
                    camera.width as usize * 2,
                    if gpu_dmabuf {
                        0
                    } else {
                        v4l2::MEMORY_FLAG_NON_COHERENT
                    },
                    None,
                )
            }
        };
        let lens = match &camera.lens {
            Some(lens) => Some(graph.node(&lens.entity)?),
            None => None,
        };

        let main = Capture::open(video, camera.width, camera.height, pixelformat, min_stride, req_flags)?;
        let aux = match aux_video {
            Some((node, width, height)) => match Capture::open(
                node,
                width,
                height,
                pixelformat,
                width as usize * 5 / 4,
                req_flags,
            ) {
                Ok(aux) => Some(aux),
                Err(error) => {
                    eprintln!(
                        "braun: {}: embedded PDAF capture unavailable ({error})",
                        camera.id
                    );
                    None
                }
            },
            None => None,
        };
        let vblank = v4l2::value(&sensor, cid::VBLANK)
            .unwrap_or(camera.vblank_default as i64)
            .max(0) as u32;
        main.stream_on()?;
        if let Some(aux) = &aux {
            aux.stream_on()?;
        }
        Ok(Self {
            camera,
            sensor,
            lens,
            main,
            aux,
            vblank,
            pda: None,
            pda_roi: (0.5, 0.5),
        })
    }

    /// Waits up to a second for the next frame.
    pub fn frame(&mut self) -> io::Result<Frame<'_>> {
        // Keep the auxiliary stream drained while bursts run; its frames are
        // not needed for still capture.
        if let Some(aux) = self.aux.as_mut() {
            let _ = aux.dequeue_index(true);
        }
        self.main.frame(false)
    }

    /// Waits up to a second for a frame, then drains any newer frames already
    /// queued by the driver so live preview stays on the freshest frame.
    pub fn latest_frame(&mut self) -> io::Result<Frame<'_>> {
        let main_index = self.main.dequeue_index(true)?;
        let mut pda = None;
        if let Some(aux) = self.aux.as_mut() {
            if let Ok(aux_index) = aux.dequeue_index(true) {
                let main_data = self.main.slice(main_index);
                let aux_data = aux.slice(aux_index);
                if std::env::var_os("BRAUN_DUMP_AUX").is_some() {
                    static DUMPED: std::sync::atomic::AtomicBool =
                        std::sync::atomic::AtomicBool::new(false);
                    if !DUMPED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        let _ = std::fs::write("/tmp/braun-main.raw", main_data);
                        let _ = std::fs::write("/tmp/braun-aux.raw", aux_data);
                    }
                }
                let roi = raw_point(
                    self.camera.rotation,
                    self.camera.mirror,
                    self.pda_roi.0,
                    self.pda_roi.1,
                );
                pda = measure_phase(
                    main_data,
                    self.main.stride,
                    aux_data,
                    aux.stride,
                    self.main.width as usize,
                    self.main.height as usize,
                    roi,
                );
            }
        }
        self.pda = pda;
        let mapping = &self.main.buffers[main_index as usize];
        let size = self.main.stride * self.main.height as usize;
        // SAFETY: the driver filled this buffer and gave it back; it is not
        // queued again until the frame is dropped by the next dequeue.
        let data = unsafe { std::slice::from_raw_parts(mapping.data, size.min(mapping.length)) };
        if std::env::var_os("BRAUN_DUMP_RAW").is_some() {
            static DUMPED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !DUMPED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                let _ = std::fs::write("/tmp/braun-raw.bin", data);
                eprintln!(
                    "braun: dumped raw {}x{} stride {} ({} bytes) bayer {:?} rotation {} mirror {}",
                    self.camera.width,
                    self.camera.height,
                    self.main.stride,
                    data.len(),
                    self.camera.bayer,
                    self.camera.rotation,
                    self.camera.mirror
                );
            }
        }
        Ok(Frame {
            index: main_index as usize,
            data,
            stride: self.main.stride,
        })
    }

    /// Whether the embedded PDAF stream is being captured alongside the main
    /// frame.
    pub fn has_pda(&self) -> bool {
        self.aux.is_some()
    }

    /// Phase measurement from the latest `latest_frame`.
    pub fn pda(&self) -> Option<PdaMeasurement> {
        self.pda
    }

    /// Sets the focus point in upright preview coordinates, 0 to 1.
    pub fn set_pda_roi(&mut self, x: f32, y: f32) {
        self.pda_roi = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
    }

    /// Bytes per row of a frame.
    pub fn stride(&self) -> usize {
        self.main.stride
    }

    /// Exported DMA-BUF fds and byte lengths for each capture buffer.
    pub fn dmabufs(&self) -> Vec<Option<(RawFd, usize)>> {
        self.main
            .buffers
            .iter()
            .map(|buf| buf.dmabuf.as_ref().map(|fd| (fd.as_raw_fd(), buf.length)))
            .collect()
    }

    /// Byte length of the largest capture buffer.
    pub fn max_frame_bytes(&self) -> usize {
        self.main
            .buffers
            .iter()
            .map(|buf| buf.length)
            .max()
            .unwrap_or(0)
    }

    /// Sets the exposure in lines and the analogue gain, when its codes are
    /// known; the sensor takes them a few frames later.
    pub fn expose(&mut self, lines: u32, gain: f32) -> io::Result<()> {
        // Add only the blanking the requested exposure needs, keeping the
        // frame rate as high as the exposure allows; the old jump straight
        // to maximum blanking made a preview longer than the default readout
        // drop to a few frames a second.
        let want_vblank = if lines > self.camera.max_lines {
            self.camera
                .vblank_default
                .saturating_add(lines - self.camera.max_lines)
                .min(self.camera.vblank_max)
        } else {
            self.camera.vblank_default
        };
        if want_vblank != self.vblank {
            v4l2::set(&self.sensor, cid::VBLANK, want_vblank as i32)?;
            self.vblank = want_vblank;
        }
        v4l2::set(&self.sensor, cid::EXPOSURE, lines as i32)?;
        match self.camera.gain_code(gain) {
            Some(code) => v4l2::set(&self.sensor, cid::ANALOGUE_GAIN, code as i32),
            None => Ok(()),
        }
    }

    /// Moves the lens; returns once the motor has taken the position.
    pub fn focus(&self, position: u32) -> io::Result<()> {
        match &self.lens {
            Some(lens) => v4l2::set(lens, cid::FOCUS_ABSOLUTE, position as i32),
            None => Ok(()),
        }
    }
}
