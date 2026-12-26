//! Recording the camera's preview to an MP4.
//!
//! The preview frames braun already renders (upright BGRA) are handed to
//! `ffmpeg`, which crops them to the recording's aspect, scales to its size,
//! converts to NV12 and encodes with the phone's V4L2 hardware encoder
//! (`h264_v4l2m2m` or `hevc_v4l2m2m`, the Iris core behind `/dev/video*`).
//! Input timestamps are wall-clock ones and the output is constant rate, so
//! a preview that runs slower than the recording rate keeps the video's
//! real duration: ffmpeg repeats the newest frame.
//!
//! The encoder runs on threads of its own. The preview loop only copies a
//! frame into a small queue and drops it when the encoder has not kept up,
//! so recording never stalls the preview.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::proto::VideoCodec;

pub const DEFAULT_WIDTH: u32 = 1920;
pub const DEFAULT_HEIGHT: u32 = 1080;
pub const DEFAULT_FPS: u32 = 30;
pub const DEFAULT_BITRATE_KBPS: u32 = 12_000;
/// Frames queued for the encoder before the preview loop starts dropping.
const QUEUE: usize = 3;
/// How long a stop waits for ffmpeg to write the end of the file.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
/// Where ffmpeg writes the MP4 before it is copied to the client's file:
/// a disk-backed temporary directory when there is one, so long recordings
/// do not sit in RAM.
const TEMP_DIRS: [&str; 2] = ["/var/cache/braun", "/tmp"];
static NEXT_RECORDING: AtomicU64 = AtomicU64::new(1);

/// What a recording asks for, after zero fields took the defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

impl Settings {
    pub fn resolve(
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, String> {
        let width = if width == 0 { DEFAULT_WIDTH } else { width & !1 };
        let height = if height == 0 {
            DEFAULT_HEIGHT
        } else {
            height & !1
        };
        if !(16..=4096).contains(&width) || !(16..=2304).contains(&height) {
            return Err(format!("recording size {width}x{height} is out of range"));
        }
        let fps = if fps == 0 { DEFAULT_FPS } else { fps };
        if !(1..=60).contains(&fps) {
            return Err(format!("recording rate {fps} is out of range"));
        }
        let bitrate_kbps = if bitrate_kbps == 0 {
            DEFAULT_BITRATE_KBPS
        } else {
            bitrate_kbps
        };
        if !(100..=200_000).contains(&bitrate_kbps) {
            return Err(format!("recording bitrate {bitrate_kbps} kbps is out of range"));
        }
        Ok(Self {
            codec,
            width,
            height,
            fps,
            bitrate_kbps,
        })
    }
}

/// The middle of the input with the output's aspect, in even pixels:
/// `(x, y, width, height)`.
fn crop(input_w: usize, input_h: usize, out_w: u32, out_h: u32) -> (usize, usize, usize, usize) {
    let iw = (input_w & !1).max(2);
    let ih = (input_h & !1).max(2);
    let ow = out_w as u64;
    let oh = out_h as u64;
    let (cw, ch) = if iw as u64 * oh >= ow * ih as u64 {
        (((ih as u64 * ow / oh) as usize & !1).max(2), ih)
    } else {
        (iw, ((iw as u64 * oh / ow) as usize & !1).max(2))
    };
    let cw = cw.min(iw);
    let ch = ch.min(ih);
    (
        ((iw - cw) / 2) & !1,
        ((ih - ch) / 2) & !1,
        cw,
        ch,
    )
}

/// One recording in progress: ffmpeg encoding frames the preview loop
/// pushes into it, into the client's file.
pub struct Recorder {
    child: Option<Child>,
    tx: Option<SyncSender<Vec<u8>>>,
    writer: Option<JoinHandle<()>>,
    errors: Option<JoinHandle<String>>,
    /// The client's file, where the finished MP4 is copied.
    output: File,
    /// The temporary file ffmpeg writes while recording.
    path: PathBuf,
    frames: Arc<AtomicU64>,
    input_bytes: usize,
    settings: Settings,
    done: bool,
}

impl Recorder {
    /// Starts recording into `file` (which the client sent over the
    /// session socket), taking preview frames `input_w` x `input_h`.
    pub fn start(
        settings: Settings,
        input_w: usize,
        input_h: usize,
        output: File,
    ) -> Result<Self, String> {
        let in_w = (input_w & !1).max(2);
        let in_h = (input_h & !1).max(2);
        // ffmpeg cannot reopen the client's descriptor (the permission
        // check on /proc/self/fd is against braun's user, not the client's
        // open file), so it encodes into a temporary file braun owns and
        // `finish` copies that into the client's file.
        let (path, temp) = create_temp()?;
        drop(temp);
        let (cx, cy, cw, ch) = crop(in_w, in_h, settings.width, settings.height);
        let filter = format!(
            "crop={cw}:{ch}:{cx}:{cy},scale={}:{}:flags=fast_bilinear,format=nv12",
            settings.width, settings.height
        );
        let encoder = match settings.codec {
            VideoCodec::H264 => "h264_v4l2m2m",
            VideoCodec::Hevc => "hevc_v4l2m2m",
        };
        let mut command = Command::new("ffmpeg");
        command.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-video_size",
            &format!("{in_w}x{in_h}"),
            "-framerate",
            &settings.fps.to_string(),
            "-use_wallclock_as_timestamps",
            "1",
            "-i",
            "pipe:0",
            "-vf",
            &filter,
            "-c:v",
            encoder,
            "-b:v",
            &format!("{}k", settings.bitrate_kbps),
            "-g",
            &settings.fps.to_string(),
            "-num_capture_buffers",
            "8",
            "-r",
            &settings.fps.to_string(),
            "-fps_mode",
            "cfr",
            "-f",
            "mp4",
            path.to_str().unwrap_or_default(),
        ]);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| format!("ffmpeg: {error}"))?;
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = std::fs::remove_file(&path);
            return Err("ffmpeg has no input pipe".into());
        };
        let Some(mut stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = std::fs::remove_file(&path);
            return Err("ffmpeg has no error pipe".into());
        };
        let errors = std::thread::Builder::new()
            .name("braun-record-err".into())
            .spawn(move || {
                let mut text = String::new();
                let _ = stderr.read_to_string(&mut text);
                text
            })
            .map_err(|error| format!("recording thread: {error}"))?;
        let (tx, rx) = sync_channel::<Vec<u8>>(QUEUE);
        let writer = match std::thread::Builder::new()
            .name("braun-record".into())
            .spawn(move || {
                for frame in rx {
                    if stdin.write_all(&frame).is_err() {
                        break;
                    }
                }
            }) {
            Ok(writer) => writer,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&path);
                return Err(format!("recording thread: {error}"));
            }
        };
        Ok(Self {
            child: Some(child),
            tx: Some(tx),
            writer: Some(writer),
            errors: Some(errors),
            output,
            path,
            frames: Arc::new(AtomicU64::new(0)),
            input_bytes: in_w * in_h * 4,
            settings,
            done: false,
        })
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// Queues one BGRA preview frame; dropped when the queue is full.
    pub fn push(&self, bgra: &[u8]) {
        if bgra.len() != self.input_bytes {
            return;
        }
        let Some(tx) = &self.tx else {
            return;
        };
        match tx.try_send(bgra.to_vec()) {
            Ok(()) => {
                self.frames.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// Whether ffmpeg has already left (an encoder error, for instance).
    pub fn exited(&mut self) -> bool {
        self.child
            .as_mut()
            .and_then(|child| child.try_wait().ok())
            .flatten()
            .is_some()
    }

    /// Ends the recording and completes the file: the frames given to the
    /// encoder and the bytes in the file, or why ffmpeg failed.
    pub fn stop(mut self) -> Result<(u64, u64), String> {
        self.finish()
    }

    fn finish(&mut self) -> Result<(u64, u64), String> {
        if self.done {
            let bytes = self.output.metadata().map(|meta| meta.len()).unwrap_or(0);
            return Ok((self.frames.load(Ordering::Relaxed), bytes));
        }
        self.done = true;
        // Closing the queue lets the writer finish and close ffmpeg's stdin,
        // which makes ffmpeg flush and write the end of the MP4.
        self.tx.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        let status = self.wait_child();
        let errors = self
            .errors
            .take()
            .and_then(|errors| errors.join().ok())
            .unwrap_or_default();
        let frames = self.frames.load(Ordering::Relaxed);
        let reason = || {
            let text = errors.trim();
            if text.is_empty() {
                "ffmpeg exited with an error".to_string()
            } else {
                format!("ffmpeg: {text}")
            }
        };
        let result = match status {
            Some(status) if status.success() => match File::open(&self.path) {
                Ok(mut temp) => {
                    // The client's descriptor is the one it sent, at offset
                    // zero; writing goes through that descriptor without
                    // reopening it.
                    match io::copy(&mut temp, &mut self.output) {
                        Ok(bytes) => {
                            let _ = self.output.flush();
                            Ok((frames, bytes))
                        }
                        Err(error) => Err(format!("recording file: {error}")),
                    }
                }
                Err(error) => Err(format!("recording file: {error}")),
            },
            Some(_) | None => Err(reason()),
        };
        let _ = std::fs::remove_file(&self.path);
        result
    }

    fn wait_child(&mut self) -> Option<ExitStatus> {
        let child = self.child.as_mut()?;
        let deadline = Instant::now() + STOP_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
    }
}

/// A new empty temporary file, preferring the first directory that works.
fn create_temp() -> Result<(PathBuf, File), String> {
    let mut last_error = None;
    for dir in TEMP_DIRS {
        loop {
            let path = PathBuf::from(format!(
                "{dir}/braun-record-{}-{}.mp4",
                std::process::id(),
                NEXT_RECORDING.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => return Ok((path, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    last_error = Some(error);
                    break;
                }
            }
        }
    }
    Err(format!(
        "recording file: {}",
        last_error.map_or_else(|| "no temporary directory".to_string(), |error| error.to_string())
    ))
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::{Settings, crop};
    use crate::proto::VideoCodec;

    #[test]
    fn defaults_fill_zero_fields() {
        let settings = Settings::resolve(VideoCodec::H264, 0, 0, 0, 0).unwrap();
        assert_eq!(settings.width, 1920);
        assert_eq!(settings.height, 1080);
        assert_eq!(settings.fps, 30);
        assert_eq!(settings.bitrate_kbps, 12_000);
    }

    #[test]
    fn crop_keeps_the_target_aspect_centred() {
        // 4:3 preview to 16:9 video: trim rows top and bottom.
        assert_eq!(crop(2048, 1536, 1920, 1080), (0, 192, 2048, 1152));
        // 4:3 preview to 4:3 video: no crop.
        assert_eq!(crop(1024, 768, 1024, 768), (0, 0, 1024, 768));
        // 21:9 preview to 16:9: trim columns left and right.
        assert_eq!(crop(2048, 880, 1920, 1080), (242, 0, 1564, 880));
    }
}
