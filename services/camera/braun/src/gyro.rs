//! Gyroscope input for electronic image stabilization (EIS).
//!
//! steinerd publishes the BMI260 rotation rate on the system bus
//! (`org.steinerd.Sensors1.RotationRate`, rad/s about the accelerometer's
//! axes: x to the right edge, y to the top edge, z out of the screen). A
//! session claims "gyro" while its camera is open and a small leaky
//! integrator turns the rate into a crop offset so the preview and video
//! frames follow the scene instead of the hand.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct GyroReader {
    rate: Arc<Mutex<[f32; 3]>>,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl GyroReader {
    fn start() -> Self {
        let rate = Arc::new(Mutex::new([0.0f32; 3]));
        let active = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_rate, thread_active, thread_stop) =
            (Arc::clone(&rate), Arc::clone(&active), Arc::clone(&stop));
        let join = std::thread::Builder::new()
            .name("gyro".into())
            .spawn(move || {
                let setup = (|| -> zbus::Result<zbus::blocking::Proxy<'static>> {
                    let connection = zbus::blocking::Connection::system()?;
                    let proxy = zbus::blocking::Proxy::new_owned(
                        connection,
                        "org.steinerd",
                        "/org/steinerd",
                        "org.steinerd.Sensors1",
                    )?;
                    let _: zbus::zvariant::OwnedValue = proxy.call("Claim", &("gyro",))?;
                    Ok(proxy)
                })();
                let proxy = match setup {
                    Ok(proxy) => proxy,
                    Err(error) => {
                        eprintln!("braun: gyro unavailable ({error}); EIS off");
                        return;
                    }
                };
                eprintln!("braun: gyro claimed; EIS active");
                while !thread_stop.load(Ordering::Relaxed) {
                    if let Ok((x, y, z)) =
                        proxy.get_property::<(f64, f64, f64)>("RotationRate")
                    {
                        if let Ok(mut rate) = thread_rate.lock() {
                            *rate = [x as f32, y as f32, z as f32];
                        }
                        thread_active.store(true, Ordering::Relaxed);
                    }
                    std::thread::sleep(Duration::from_millis(12));
                }
                let _: zbus::Result<zbus::zvariant::OwnedValue> =
                    proxy.call("Release", &("gyro",));
            })
            .ok();
        Self {
            rate,
            active,
            stop,
            join,
        }
    }

    fn active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    fn rate(&self) -> [f32; 3] {
        self.rate.lock().map_or([0.0; 3], |rate| *rate)
    }
}

impl Drop for GyroReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Stock EIS crop factor for the main camera (eis_camera.vcfg LIVE_EIS).
const EIS_CROP: f32 = 1.11;
/// High-pass time constant: slow pans follow the hand, shake is removed.
const EIS_CENTER_SECONDS: f32 = 2.0;

/// Per-session EIS state: gyro reader and integrated camera angles.
pub struct Stabilizer {
    gyro: GyroReader,
    angles: [f32; 3],
    last: Instant,
    logged: bool,
}

impl Stabilizer {
    pub fn start() -> Self {
        Self {
            gyro: GyroReader::start(),
            angles: [0.0; 3],
            last: Instant::now(),
            logged: false,
        }
    }

    /// The crop offset `(dx, dy, roll, crop)` for the next `width` x
    /// `height` upright frame, or `None` while the gyro has no reading or
    /// the offset is too small to resample for.
    pub fn update(&mut self, width: usize, height: usize) -> Option<(f32, f32, f32, f32)> {
        if !self.gyro.active() || width < 2 || height < 2 {
            return None;
        }
        if !self.logged {
            self.logged = true;
            eprintln!("braun: EIS stabilization running");
        }
        let now = Instant::now();
        let dt = (now - self.last).as_secs_f32().clamp(0.0, 0.1);
        self.last = now;
        let rate = self.gyro.rate();
        let leak = (-dt / EIS_CENTER_SECONDS).exp();
        for (angle, rate) in self.angles.iter_mut().zip(rate) {
            *angle = *angle * leak + rate * dt;
        }
        let focal = 0.70 * width.min(height) as f32;
        // Device x (pitch) moves the image vertically, y (yaw) horizontally,
        // z rolls it; signs oppose the camera motion.
        let mut dx = -focal * self.angles[1];
        let mut dy = focal * self.angles[0];
        let roll = (-self.angles[2]).clamp(-0.035, 0.035);
        let max_x = 0.5 * width as f32 * (1.0 - 1.0 / EIS_CROP);
        let max_y = 0.5 * height as f32 * (1.0 - 1.0 / EIS_CROP);
        dx = dx.clamp(-max_x, max_x);
        dy = dy.clamp(-max_y, max_y);
        if dx.abs() < 0.35 && dy.abs() < 0.35 && roll.abs() < 0.0005 {
            return None;
        }
        Some((dx, dy, roll, EIS_CROP))
    }
}
