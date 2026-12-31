use crate::{Config, DeviceConfig, DeviceInfo, Waveform, WaveformConfig, WaveformSource, parse_effects};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

/// A stored effect resolved for playback on this device.
#[derive(Clone, Debug)]
pub enum StoredWaveform {
    /// Actuator wavetable index (one s16 custom_data value).
    Index { index: u16, scale: f64 },
    /// Raw signed 8-bit PCM streamed through the qcom-spmi-haptics FF_CUSTOM
    /// FIFO: custom_data = [rate_code, vmax_mv, samples...].
    Pcm {
        samples: Vec<i8>,
        rate_code: u8,
        vmax_mv: u16,
        scale: f64,
    },
}

impl StoredWaveform {
    pub fn scale(&self) -> f64 {
        match self {
            Self::Index { scale, .. } | Self::Pcm { scale, .. } => *scale,
        }
    }
}

/// Max samples accepted by qcom-spmi-haptics (CUSTOM_DATA_MAX_LEN).
const PCM_MAX_SAMPLES: usize = 48 * 1024;

fn rate_code(hz: u32) -> Option<u8> {
    match hz {
        8000 => Some(8),
        16000 => Some(9),
        24000 => Some(10),
        32000 => Some(11),
        44100 => Some(12),
        48000 => Some(13),
        _ => None,
    }
}

fn resolve_effects(
    parsed: BTreeMap<String, Waveform>,
    config: &WaveformConfig,
) -> io::Result<BTreeMap<String, StoredWaveform>> {
    let mut effects = BTreeMap::new();
    for (name, waveform) in parsed {
        let stored = match waveform.source {
            WaveformSource::Index(index) => StoredWaveform::Index {
                index,
                scale: waveform.scale,
            },
            WaveformSource::File(path) => {
                let path = if path.is_absolute() {
                    path
                } else if let Some(dir) = &config.dir {
                    dir.join(path)
                } else {
                    return Err(io::Error::other(format!(
                        "effect {name}: relative waveform file without waveform_dir"
                    )));
                };
                let bytes = fs::read(&path).map_err(|error| {
                    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
                })?;
                if bytes.is_empty() || bytes.len() > PCM_MAX_SAMPLES {
                    return Err(io::Error::other(format!(
                        "effect {name}: {} bytes of PCM, expected 1..={PCM_MAX_SAMPLES}",
                        bytes.len()
                    )));
                }
                let rate_code = config.rate_hz.and_then(rate_code).ok_or_else(|| {
                    io::Error::other(format!(
                        "effect {name}: waveform_rate_hz must be one of 8000/16000/24000/32000/44100/48000"
                    ))
                })?;
                StoredWaveform::Pcm {
                    samples: bytes.into_iter().map(|b| b as i8).collect(),
                    rate_code,
                    vmax_mv: config.vmax_mv,
                    scale: waveform.scale,
                }
            }
        };
        effects.insert(name, stored);
    }
    Ok(effects)
}

pub trait Backend: Send {
    fn play(&mut self, duration_ms: u32, intensity: f64) -> io::Result<()>;
    /// Plays a waveform the actuator stores, once, to its own end.
    fn play_waveform(&mut self, _waveform: &StoredWaveform, _intensity: f64) -> io::Result<()> {
        Err(io::Error::other("this backend plays no stored waveforms"))
    }
    fn stop(&mut self) -> io::Result<()>;
}

pub struct Device {
    pub info: DeviceInfo,
    pub backend: Box<dyn Backend>,
    /// The canonical path the device was opened at.
    pub node: PathBuf,
    /// Found through udev tagging rather than configured, so it follows hotplug.
    pub tagged: bool,
    /// The named effects it stores.
    pub effects: BTreeMap<String, StoredWaveform>,
    /// Minimum duration in ms for nonzero steps.
    pub min_duration_ms: u32,
}

/// A force-feedback input tagged for hapticd, as udev describes it.
pub struct Tagged {
    pub id: String,
    pub node: PathBuf,
}

pub fn discover(config: &Config) -> io::Result<BTreeMap<String, Device>> {
    let mut devices = BTreeMap::new();
    let mut paths = Vec::new();
    for entry in &config.devices {
        if entry.id.is_empty() || devices.contains_key(&entry.id) {
            return Err(io::Error::other(
                "configured device IDs must be nonempty and unique",
            ));
        }
        let canonical = fs::canonicalize(&entry.path)?;
        if paths.contains(&canonical) {
            return Err(io::Error::other("device configured more than once"));
        }
        let mut device = open(entry, &config.waveform_config())?;
        device.node = canonical.clone();
        paths.push(canonical);
        devices.insert(entry.id.clone(), device);
    }
    // Opt-in tagging avoids selecting gamepads, steering wheels or touchpads
    // merely because they expose force feedback.
    let mut enumerator = udev::Enumerator::new()?;
    enumerator.match_subsystem("input")?;
    enumerator.match_property("HAPTICD_DEVICE", "1")?;
    for entry in enumerator.scan_devices()? {
        let Some(found) = tagged(&entry) else {
            continue;
        };
        if paths.contains(&fs::canonicalize(&found.node)?) || devices.contains_key(&found.id) {
            continue;
        }
        match open_tagged(
            &found,
            config.effects.get(&found.id),
            config.min_duration_ms.get(&found.id).copied().unwrap_or(0),
            &config.waveform_config(),
        ) {
            Ok(device) => {
                devices.insert(found.id, device);
            }
            Err(error) => eprintln!("hapticd: {}: {error}", found.id),
        }
    }
    Ok(devices)
}

/// The force-feedback input tagged for hapticd that `entry` is, if any.
pub fn tagged(entry: &udev::Device) -> Option<Tagged> {
    let property = |name| {
        entry
            .property_value(name)
            .and_then(|v| v.to_str())
            .map(str::to_owned)
    };
    if property("HAPTICD_DEVICE").as_deref() != Some("1")
        || !entry.sysname().as_encoded_bytes().starts_with(b"event")
    {
        return None;
    }
    Some(Tagged {
        id: property("HAPTICD_ID").unwrap_or_else(|| "builtin".into()),
        node: entry.devnode()?.to_path_buf(),
    })
}

pub fn open_tagged(
    found: &Tagged,
    effects: Option<&String>,
    min_duration_ms: u32,
    waveform: &WaveformConfig,
) -> io::Result<Device> {
    let mut device = open(
        &DeviceConfig {
            id: found.id.clone(),
            backend: "evdev".into(),
            path: found.node.clone(),
            gain: None,
            gain_max: None,
            effects: effects.cloned(),
            min_duration_ms,
        },
        waveform,
    )?;
    device.tagged = true;
    Ok(device)
}

fn open(config: &DeviceConfig, waveform: &WaveformConfig) -> io::Result<Device> {
    let parsed = parse_effects(config.effects.as_deref().unwrap_or(""))
        .map_err(io::Error::other)?;
    let has_effects = !parsed.is_empty();
    let effects = if config.backend == "evdev" {
        resolve_effects(parsed, waveform)?
    } else {
        BTreeMap::new()
    };
    let (backend, intensity): (Box<dyn Backend>, bool) = match config.backend.as_str() {
        "evdev" => {
            let backend = Evdev::open(&config.path)?;
            if has_effects && !backend.custom {
                return Err(io::Error::other(
                    "effects require FF_PERIODIC with FF_CUSTOM",
                ));
            }
            (Box::new(backend), true)
        }
        "sysfs" if has_effects => {
            return Err(io::Error::other("sysfs devices store no effects"));
        }
        "sysfs" => {
            let backend = Sysfs::open(config)?;
            let intensity = backend.gain.is_some();
            (Box::new(backend), intensity)
        }
        _ => return Err(io::Error::other("backend must be evdev or sysfs")),
    };
    Ok(Device {
        info: DeviceInfo {
            id: config.id.clone(),
            name: config.id.clone(),
            backend: config.backend.clone(),
            intensity,
        },
        backend,
        node: config.path.clone(),
        tagged: false,
        effects,
        min_duration_ms: config.min_duration_ms,
    })
}

struct Sysfs {
    path: PathBuf,
    gain: Option<(String, u32)>,
}

impl Sysfs {
    fn open(config: &DeviceConfig) -> io::Result<Self> {
        for attribute in ["duration", "activate"] {
            OpenOptions::new()
                .write(true)
                .open(config.path.join(attribute))?;
        }
        let gain = match (&config.gain, config.gain_max) {
            (None, None) => None,
            (Some(name), Some(max))
                if max > 0
                    && !name.is_empty()
                    && Path::new(name).components().count() == 1
                    && !name.contains(['/', '.']) =>
            {
                OpenOptions::new()
                    .write(true)
                    .open(config.path.join(name))?;
                Some((name.clone(), max))
            }
            _ => {
                return Err(io::Error::other(
                    "gain requires a simple attribute name and positive gain_max",
                ));
            }
        };
        Ok(Self {
            path: config.path.clone(),
            gain,
        })
    }
}

impl Backend for Sysfs {
    fn play(&mut self, duration_ms: u32, intensity: f64) -> io::Result<()> {
        // Stop before setting gain: some drivers restore their gain on stop.
        self.stop()?;
        if intensity == 0.0 {
            return Ok(());
        }
        if let Some((name, max)) = &self.gain {
            let value = (intensity * f64::from(*max)).round() as u32;
            fs::write(self.path.join(name), format!("{value}\n"))?;
        }
        fs::write(self.path.join("duration"), format!("{duration_ms}\n"))?;
        fs::write(self.path.join("activate"), "1\n")
    }
    fn stop(&mut self) -> io::Result<()> {
        fs::write(self.path.join("activate"), "0\n")
    }
}

const EV_FF: u16 = 0x15;
const FF_RUMBLE: u16 = 0x50;
const FF_PERIODIC: u16 = 0x51;
const FF_CUSTOM: u16 = 0x5d;
nix::ioctl_read_buf!(ff_capabilities, b'E', 0x20 + EV_FF as u8, u8);
nix::ioctl_write_ptr!(upload_effect, b'E', 0x80, libc::ff_effect);
nix::ioctl_write_int!(remove_effect, b'E', 0x81);

struct Evdev {
    file: File,
    /// The rumble's slot; the kernel never turns an effect into another type.
    effect_id: i16,
    /// The stored waveforms' slot, an FF_CUSTOM periodic effect.
    waveform_id: i16,
    /// The slot last started, which `stop` stops.
    playing: i16,
    custom: bool,
}

impl Evdev {
    fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut bits = [0u8; 16];
        // SAFETY: the ioctl writes only into the supplied capabilities buffer.
        unsafe { ff_capabilities(file.as_raw_fd(), &mut bits) }.map_err(io::Error::from)?;
        let has = |bit: u16| bits[usize::from(bit) / 8] & (1 << (bit % 8)) != 0;
        if !has(FF_RUMBLE) {
            return Err(io::Error::other("device does not support FF_RUMBLE"));
        }
        Ok(Self {
            file,
            effect_id: -1,
            waveform_id: -1,
            playing: -1,
            custom: has(FF_PERIODIC) && has(FF_CUSTOM),
        })
    }
    fn event(&mut self, id: i16, value: i32) -> io::Result<()> {
        // SAFETY: all-zero input_event is valid, including timeval.
        let mut event: libc::input_event = unsafe { std::mem::zeroed() };
        event.type_ = EV_FF;
        event.code = id as u16;
        event.value = value;
        // SAFETY: initialized C structure, read for exactly its size.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&event as *const libc::input_event).cast::<u8>(),
                std::mem::size_of_val(&event),
            )
        };
        self.file.write_all(bytes)
    }
}

impl Backend for Evdev {
    fn play(&mut self, duration_ms: u32, intensity: f64) -> io::Result<()> {
        self.stop()?;
        if intensity == 0.0 {
            return Ok(());
        }
        // SAFETY: zeroed ff_effect is valid; the selected union is filled below.
        let mut effect: libc::ff_effect = unsafe { std::mem::zeroed() };
        effect.type_ = FF_RUMBLE;
        effect.id = self.effect_id;
        effect.replay.length = duration_ms as u16;
        let magnitude = (intensity * f64::from(u16::MAX)).round() as u16;
        // SAFETY: libc represents the C union as an aligned integer array;
        // ff_rumble_effect fits within it and FF_RUMBLE selects this member.
        unsafe {
            effect
                .u
                .as_mut_ptr()
                .cast::<libc::ff_rumble_effect>()
                .write(libc::ff_rumble_effect {
                    strong_magnitude: magnitude,
                    weak_magnitude: magnitude,
                })
        };
        // SAFETY: EVIOCSFF reads/writes one initialized ff_effect.
        unsafe { upload_effect(self.file.as_raw_fd(), std::ptr::from_mut(&mut effect)) }
            .map_err(io::Error::from)?;
        self.effect_id = effect.id;
        self.playing = effect.id;
        self.event(effect.id, 1)
    }
    fn play_waveform(&mut self, waveform: &StoredWaveform, intensity: f64) -> io::Result<()> {
        if !self.custom {
            return Err(io::Error::other("device stores no waveforms"));
        }
        self.stop()?;
        if intensity == 0.0 {
            return Ok(());
        }
        let mut effect: libc::ff_effect = unsafe { std::mem::zeroed() };
        effect.type_ = FF_PERIODIC;
        effect.id = self.waveform_id;
        let (mut index_data, mut pcm_data) = match waveform {
            StoredWaveform::Index { index, .. } => (Some(*index as i16), Vec::new()),
            StoredWaveform::Pcm {
                samples,
                rate_code,
                vmax_mv,
                ..
            } => {
                let mut data = Vec::with_capacity(samples.len() + 2);
                data.push(i16::from(*rate_code));
                data.push(*vmax_mv as i16);
                for &s in samples {
                    let scaled = (f64::from(s) * intensity).round().clamp(-128.0, 127.0) as i8;
                    data.push(i16::from(scaled));
                }
                (None, data)
            }
        };
        let (magnitude, custom_len, custom_data) = if let Some(_) = index_data {
            // Built-in wavetable index: one s16 custom_data value, periodic
            // magnitude is the intensity.
            (
                (intensity * f64::from(i16::MAX)).round() as i16,
                1u16,
                &mut index_data as *mut i16,
            )
        } else {
            // Raw qcom-spmi-haptics FIFO stream. The kernel ignores the
            // periodic magnitude here; intensity was applied to the samples.
            (0, pcm_data.len() as u16, pcm_data.as_mut_ptr())
        };
        // SAFETY: zeroed ff_effect is valid; the selected union is filled
        // below and custom_data points at a live buffer through the upload.
        unsafe {
            effect
                .u
                .as_mut_ptr()
                .cast::<libc::ff_periodic_effect>()
                .write(libc::ff_periodic_effect {
                    waveform: FF_CUSTOM,
                    period: 0,
                    magnitude,
                    offset: 0,
                    phase: 0,
                    envelope: std::mem::zeroed(),
                    custom_len,
                    custom_data,
                })
        };
        // SAFETY: EVIOCSFF reads/writes one initialized ff_effect.
        unsafe { upload_effect(self.file.as_raw_fd(), std::ptr::from_mut(&mut effect)) }
            .map_err(io::Error::from)?;
        self.waveform_id = effect.id;
        self.playing = effect.id;
        self.event(effect.id, 1)
    }
    fn stop(&mut self) -> io::Result<()> {
        if self.playing >= 0 {
            self.event(self.playing, 0)?;
        }
        Ok(())
    }
}

impl Drop for Evdev {
    fn drop(&mut self) {
        let _ = self.stop();
        for id in [self.effect_id, self.waveform_id] {
            if id >= 0 {
                // SAFETY: EVIOCRMFF takes an integer effect ID belonging to this fd.
                let _ = unsafe { remove_effect(self.file.as_raw_fd(), id as libc::c_ulong) };
            }
        }
    }
}
