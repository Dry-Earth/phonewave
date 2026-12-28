//! braunctl: what braun finds, and a preview frame or a photo through it.

use std::os::fd::AsFd;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use braun::camera;
use braun::client::{self, Session};
use braun::proto::{Reply, Request, VideoCodec};
use braun::torch;

/// `Open` for camera `id`, or `OpenSize` when `BRAUNCTL_SIZE=WxH` (for
/// example `BRAUNCTL_SIZE=7680x4320`) asks for an explicit sensor mode.
fn open_request(id: &str) -> Request {
    if let Ok(size) = std::env::var("BRAUNCTL_SIZE")
        && let Some((width, height)) = size.split_once('x')
        && let (Ok(width), Ok(height)) = (width.parse::<u32>(), height.parse::<u32>())
    {
        return Request::OpenSize(id.to_string(), width, height);
    }
    Request::Open(id.to_string())
}

const USAGE: &str = "usage:
  braunctl list               the cameras, found here without the daemon
  braunctl cameras            the cameras braun offers
  braunctl preview ID FILE    one preview frame, as a PPM
  braunctl shot ID FILE       a photo, as a JPEG
  braunctl record ID FILE [SECONDS] [WIDTHxHEIGHT] [h264|hevc] [X Y]
                              a video, as an MP4 (5 s, h264, following the
                              preview's orientation); with X Y, tap focus
                              there once recording has started
  braunctl focus ID X Y       tap focus at (X, Y) of the preview and settle
  braunctl torch on|off [LEVEL]  set the rear flash torch (LEVEL 1..255, default 96)";

/// Frames to stream before a preview or a photo, so exposure, white
/// balance and focus have settled.
const SETTLE_FRAMES: u32 = 60;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = (|| -> Result<(), String> {
        match args.as_slice() {
        ["list"] => {
            list();
            Ok(())
        }
        ["cameras"] => cameras(),
        ["preview", id, file] => preview(id, file),
        ["shot", id, file] => shot(id, file),
        ["record", id, file] => record(id, file, 5.0, None, VideoCodec::H264, None),
        ["record", id, file, seconds] => {
            record(id, file, parse_seconds(seconds)?, None, VideoCodec::H264, None)
        }
        ["record", id, file, seconds, size] => record(
            id,
            file,
            parse_seconds(seconds)?,
            Some(parse_size(size)?),
            VideoCodec::H264,
            None,
        ),
        ["record", id, file, seconds, size, codec] => record(
            id,
            file,
            parse_seconds(seconds)?,
            Some(parse_size(size)?),
            parse_codec(codec)?,
            None,
        ),
        ["record", id, file, seconds, size, codec, x, y] => {
            let x = x
                .parse::<f32>()
                .map_err(|_| format!("not a focus coordinate: {x}"))?;
            let y = y
                .parse::<f32>()
                .map_err(|_| format!("not a focus coordinate: {y}"))?;
            record(
                id,
                file,
                parse_seconds(seconds)?,
                Some(parse_size(size)?),
                parse_codec(codec)?,
                Some((x, y)),
            )
        }
        ["focus", id, x, y] => {
            let x = x
                .parse::<f32>()
                .map_err(|_| format!("not a focus coordinate: {x}"))?;
            let y = y
                .parse::<f32>()
                .map_err(|_| format!("not a focus coordinate: {y}"))?;
            focus(id, x, y)
        }
        ["torch", "on"] => set_torch(torch::DEFAULT_LEVEL),
        ["torch", "off"] => set_torch(0),
        ["torch", "on", level] => match level.parse::<u8>() {
            Ok(level @ 1..=255) => set_torch(level),
            _ => Err(USAGE.to_string()),
        },
        _ => Err(USAGE.to_string()),
        }
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("braunctl: {error}");
            ExitCode::FAILURE
        }
    }
}

fn set_torch(level: u8) -> Result<(), String> {
    torch::set(level).map_err(|error| format!("torch: {error}"))?;
    println!(
        "torch {}",
        if level == 0 {
            "off".to_string()
        } else {
            format!("on {level}/255")
        }
    );
    Ok(())
}

fn list() {
    let discovery = camera::discover();
    for camera in &discovery.cameras {
        println!("{} ({})", camera.id, camera.entity);
        println!(
            "  {} camera{}{}",
            camera.facing.name(),
            camera
                .role
                .map_or(String::new(), |role| format!(", {}", role.name())),
            camera.zoom.map_or(String::new(), |zoom| format!(
                ", sees as the main camera at {zoom}x"
            ))
        );
        println!(
            "  {}x{} {:?} through {}, turned {} clockwise{}",
            camera.width,
            camera.height,
            camera.bayer,
            camera.phy,
            camera.rotation,
            if camera.mirror { ", mirrored" } else { "" }
        );
        println!(
            "  lines of {:.3} us, {} to {} by {}",
            camera.line_us, camera.min_lines, camera.max_lines, camera.line_step
        );
        println!("  black {}, clipped from {}", camera.black, camera.clip);
        match camera.gain {
            Some(model) => println!(
                "  gain codes {}..={} ({}x to {}x), auto exposure to {}x",
                camera.gain_codes.start(),
                camera.gain_codes.end(),
                model.gain(*camera.gain_codes.start()),
                model.gain(*camera.gain_codes.end()),
                camera.max_gain
            ),
            None => println!("  gain not known"),
        }
        match &camera.lens {
            Some(lens) => println!(
                "  lens {}: sweeps {}..={}, starts at {}",
                lens.entity,
                lens.travel.start(),
                lens.travel.end(),
                lens.start
            ),
            None => println!("  fixed focus"),
        }
        println!(
            "  {}",
            if camera.tuned {
                format!(
                    "tuned: {} locus points, {} matrices, {} shading maps",
                    camera.colour.locus.len(),
                    camera.colour.ccms.len(),
                    camera.colour.shading.len()
                )
            } else {
                "untuned".to_string()
            }
        );
        for note in &camera.notes {
            println!("  note: {note}");
        }
    }
    for skipped in &discovery.skipped {
        println!("skipped {skipped}");
    }
}

fn cameras() -> Result<(), String> {
    for camera in client::cameras().map_err(|error| format!("braun: {error}"))? {
        println!(
            "{}: {} {}{}{} {}x{}{}{}",
            camera.id,
            camera.name,
            camera.facing,
            if camera.role.is_empty() {
                String::new()
            } else {
                format!(" {}", camera.role)
            },
            camera
                .zoom
                .map_or(String::new(), |zoom| format!(" {zoom}x")),
            camera.width,
            camera.height,
            if camera.lens { ", focus" } else { "" },
            if camera.tuned { ", tuned" } else { "" }
        );
    }
    Ok(())
}

/// Opens camera `id` and streams it until it has settled; the last frame,
/// BGRA, and its size.
fn settled(session: &mut Session, id: &str) -> Result<(Vec<u8>, u32, u32), String> {
    session
        .send(&open_request(id), &[])
        .map_err(|error| error.to_string())?;
    let started = Instant::now();
    let mut frames = 0;
    loop {
        match session.next(true).map_err(|error| error.to_string())? {
            Some(Reply::Opened {
                width,
                height,
                lens,
                ..
            }) => {
                eprintln!(
                    "braunctl: {id} open after {:.2} s: {width}x{height}{}",
                    started.elapsed().as_secs_f32(),
                    if lens { ", focus" } else { "" }
                );
            }
            Some(Reply::Frame {
                slot,
                width,
                height,
                ..
            }) => {
                let pixels = session.frame(slot, width, height).map(<[u8]>::to_vec);
                session
                    .send(&Request::Release(slot), &[])
                    .map_err(|error| error.to_string())?;
                frames += 1;
                if frames == SETTLE_FRAMES {
                    eprintln!(
                        "braunctl: {frames} frames in {:.2} s",
                        started.elapsed().as_secs_f32()
                    );
                    return pixels
                        .map(|pixels| (pixels, width, height))
                        .ok_or("a frame outside its slot".into());
                }
            }
            Some(Reply::Failed(_, error)) => return Err(error),
            Some(_) | None => {}
        }
    }
}

fn parse_seconds(text: &str) -> Result<f32, String> {
    match text.parse::<f32>() {
        Ok(seconds) if seconds > 0.0 && seconds <= 3600.0 => Ok(seconds),
        _ => Err(format!("not a number of seconds: {text}")),
    }
}

fn parse_size(text: &str) -> Result<(u32, u32), String> {
    let parsed = text
        .split_once(['x', 'X'])
        .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)));
    parsed.ok_or_else(|| format!("not a size: {text}"))
}

fn parse_codec(text: &str) -> Result<VideoCodec, String> {
    match text {
        "h264" => Ok(VideoCodec::H264),
        "hevc" | "h265" => Ok(VideoCodec::Hevc),
        _ => Err(format!("not a video codec: {text}")),
    }
}

fn record(
    id: &str,
    file: &str,
    seconds: f32,
    size: Option<(u32, u32)>,
    codec: VideoCodec,
    tap: Option<(f32, f32)>,
) -> Result<(), String> {
    let mut session = Session::connect().map_err(|error| format!("braun: {error}"))?;
    settled(&mut session, id)?;
    let output = std::fs::File::create(file).map_err(|error| format!("{file}: {error}"))?;
    let (width, height) = size.unwrap_or((0, 0));
    let started = Instant::now();
    session
        .send(
            &Request::Record {
                codec,
                width,
                height,
                fps: 0,
                bitrate_kbps: 0,
            },
            &[output.as_fd()],
        )
        .map_err(|error| error.to_string())?;
    drop(output);
    let mut recording = false;
    let mut stop_sent = false;
    let mut tap_sent = tap.is_none();
    let mut tap_at = started;
    let mut stop_at = started + Duration::from_secs_f32(seconds);
    let deadline = stop_at + Duration::from_secs(60);
    while Instant::now() < deadline {
        if recording && !tap_sent && Instant::now() >= tap_at {
            let (x, y) = tap.expect("a tap is pending");
            session
                .send(&Request::Focus(x, y), &[])
                .map_err(|error| error.to_string())?;
            tap_sent = true;
            eprintln!("braunctl: tap focus at {x:.3},{y:.3}");
        }
        match session.next(true).map_err(|error| error.to_string())? {
            Some(Reply::Recording {
                width,
                height,
                fps,
                codec,
            }) => {
                recording = true;
                // The requested time counts from when recording really starts.
                stop_at = Instant::now() + Duration::from_secs_f32(seconds);
                tap_at = Instant::now() + Duration::from_millis(1200);
                eprintln!(
                    "braunctl: recording {width}x{height} at {fps} fps, {}",
                    codec.name()
                );
            }
            Some(Reply::Recorded { frames, bytes }) => {
                eprintln!(
                    "braunctl: {file} after {:.2} s: {frames} frames, {bytes} bytes",
                    started.elapsed().as_secs_f32()
                );
                return Ok(());
            }
            Some(Reply::RecordFailed(error)) => return Err(error),
            Some(Reply::Frame { slot, .. }) => {
                session
                    .send(&Request::Release(slot), &[])
                    .map_err(|error| error.to_string())?;
                if recording && !stop_sent && Instant::now() >= stop_at {
                    session
                        .send(&Request::RecordStop, &[])
                        .map_err(|error| error.to_string())?;
                    stop_sent = true;
                }
            }
            Some(Reply::Failed(_, error)) => return Err(error),
            Some(_) | None => {}
        }
    }
    Err("the recording did not finish in time".into())
}

/// Opens camera `id`, sends a tap focus at (x, y) of the preview once frames
/// flow, and streams until focus and exposure have settled.
fn focus(id: &str, x: f32, y: f32) -> Result<(), String> {
    let mut session = Session::connect().map_err(|error| format!("braun: {error}"))?;
    session
        .send(&open_request(id), &[])
        .map_err(|error| error.to_string())?;
    let started = Instant::now();
    let mut frames = 0u32;
    let mut sent = false;
    loop {
        match session.next(true).map_err(|error| error.to_string())? {
            Some(Reply::Opened { .. }) => {}
            Some(Reply::Frame { slot, .. }) => {
                session
                    .send(&Request::Release(slot), &[])
                    .map_err(|error| error.to_string())?;
                frames += 1;
                if !sent && frames >= 3 {
                    session
                        .send(&Request::Focus(x, y), &[])
                        .map_err(|error| error.to_string())?;
                    sent = true;
                    eprintln!("braunctl: focus at {x:.3},{y:.3}");
                }
                if frames >= SETTLE_FRAMES {
                    eprintln!(
                        "braunctl: {frames} frames in {:.2} s",
                        started.elapsed().as_secs_f32()
                    );
                    return Ok(());
                }
            }
            Some(Reply::Failed(_, error)) => return Err(error),
            Some(_) | None => {}
        }
    }
}

fn preview(id: &str, file: &str) -> Result<(), String> {
    let mut session = Session::connect().map_err(|error| format!("braun: {error}"))?;
    let (pixels, width, height) = settled(&mut session, id)?;
    let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
    for bgra in pixels.chunks_exact(4) {
        ppm.extend_from_slice(&[bgra[2], bgra[1], bgra[0]]);
    }
    std::fs::write(file, ppm).map_err(|error| format!("{file}: {error}"))
}

fn shot(id: &str, file: &str) -> Result<(), String> {
    let mut session = Session::connect().map_err(|error| format!("braun: {error}"))?;
    settled(&mut session, id)?;
    let jpeg = std::fs::File::create(file).map_err(|error| format!("{file}: {error}"))?;
    let started = Instant::now();
    session
        .send(&Request::Shoot(1, None), &[jpeg.as_fd()])
        .map_err(|error| error.to_string())?;
    drop(jpeg);
    let deadline = started + Duration::from_secs(60);
    while Instant::now() < deadline {
        match session.next(true).map_err(|error| error.to_string())? {
            Some(Reply::Frame { slot, .. }) => session
                .send(&Request::Release(slot), &[])
                .map_err(|error| error.to_string())?,
            Some(Reply::Captured(1)) => eprintln!(
                "braunctl: burst in after {:.2} s",
                started.elapsed().as_secs_f32()
            ),
            Some(Reply::Saved(1)) => {
                eprintln!(
                    "braunctl: {file} after {:.2} s",
                    started.elapsed().as_secs_f32()
                );
                return Ok(());
            }
            Some(Reply::Failed(_, error)) => return Err(error),
            Some(_) | None => {}
        }
    }
    Err("no photo after a minute".into())
}
