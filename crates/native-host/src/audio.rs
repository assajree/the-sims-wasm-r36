//! Native audio output pulling stereo `f32` PCM from `sims_runtime::kernel::Kernel::mix_audio`
//! into an SDL2/ALSA audio device callback (`AUDIO_F32LSB`, 44100/48000 Hz, 2048-frame chunks).

use crate::sdl2_ffi::{SdlLib, SDL_AudioDeviceID, SDL_AudioSpec, AUDIO_F32LSB};
use anyhow::Result;
use sims_runtime::audio::StereoBlock;
use std::collections::VecDeque;
use std::ffi::{c_int, c_void};
use std::sync::{Arc, Mutex};

/// Number of stereo frames requested per `mix_audio` call (matches `web/audio/audio-output.js`).
pub const AUDIO_BLOCK_FRAMES: u32 = 2048;
/// Target buffered stereo frames (~85 ms at 48 kHz, ~93 ms at 44.1 kHz).
const MAX_QUEUED_SAMPLES: usize = (AUDIO_BLOCK_FRAMES as usize) * 2 * 3;
const REFILL_THRESHOLD_SAMPLES: usize = (AUDIO_BLOCK_FRAMES as usize) * 2 * 2;

/// Thread-safe interleaved stereo `f32` ring buffer shared between the cooperative
/// runtime thread (producer) and the SDL2/ALSA audio callback thread (consumer).
pub struct AudioRingBuffer {
    rate: u32,
    samples: Mutex<VecDeque<f32>>,
}

impl AudioRingBuffer {
    pub fn new(rate: u32) -> Arc<Self> {
        Arc::new(Self {
            rate,
            samples: Mutex::new(VecDeque::with_capacity(MAX_QUEUED_SAMPLES)),
        })
    }

    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.rate
    }

    #[inline]
    pub fn needs_refill(&self) -> bool {
        self.samples
            .lock()
            .map(|q| q.len() < REFILL_THRESHOLD_SAMPLES)
            .unwrap_or(false)
    }

    pub fn push_block(&self, block: &StereoBlock) {
        let Ok(mut q) = self.samples.lock() else {
            return;
        };
        let frames = block.left.len().min(block.right.len());
        for i in 0..frames {
            if q.len() + 2 > MAX_QUEUED_SAMPLES {
                break;
            }
            q.push_back(block.left[i].clamp(-1.0, 1.0));
            q.push_back(block.right[i].clamp(-1.0, 1.0));
        }
    }

    pub fn clear(&self) {
        if let Ok(mut q) = self.samples.lock() {
            q.clear();
        }
    }

    fn drain_into(&self, out: &mut [f32]) {
        let Ok(mut q) = self.samples.lock() else {
            out.fill(0.0);
            return;
        };
        for sample in out.iter_mut() {
            *sample = q.pop_front().unwrap_or(0.0);
        }
    }

    /// Drain queued samples in headless mode and return `(samples_drained, peak_abs)`.
    pub fn drain_headless(&self) -> (usize, f32) {
        let Ok(mut q) = self.samples.lock() else {
            return (0, 0.0);
        };
        let count = q.len();
        let mut peak = 0.0f32;
        while let Some(s) = q.pop_front() {
            let a = s.abs();
            if a > peak {
                peak = a;
            }
        }
        (count, peak)
    }
}

unsafe extern "C" fn sdl_audio_callback(userdata: *mut c_void, stream: *mut u8, len: c_int) {
    if userdata.is_null() || stream.is_null() || len <= 0 {
        return;
    }
    let ring = &*(userdata as *const AudioRingBuffer);
    let count = (len as usize) / std::mem::size_of::<f32>();
    let slice = std::slice::from_raw_parts_mut(stream as *mut f32, count);
    ring.drain_into(slice);
}

/// Active SDL2 audio playback device owning a raw `Arc` pointer passed to the audio thread.
pub struct SdlAudioOutput {
    sdl: Arc<SdlLib>,
    device: SDL_AudioDeviceID,
    userdata: *const AudioRingBuffer,
}

impl SdlAudioOutput {
    pub fn open(sdl: Arc<SdlLib>, ring: Arc<AudioRingBuffer>) -> Result<Self> {
        let userdata = Arc::into_raw(ring);
        let desired = SDL_AudioSpec {
            freq: unsafe { (*userdata).sample_rate() as c_int },
            format: AUDIO_F32LSB,
            channels: 2,
            samples: AUDIO_BLOCK_FRAMES as u16,
            callback: Some(sdl_audio_callback),
            userdata: userdata as *mut c_void,
            ..Default::default()
        };
        let mut obtained = SDL_AudioSpec::default();
        // allowed_changes = 0 ensures SDL2 converts to hardware format (e.g., S16_LE on RK3326 ALSA)
        // while keeping our callback strictly stereo f32.
        let device = unsafe {
            (sdl.open_audio_device)(std::ptr::null(), 0, &desired, &mut obtained, 0)
        };
        if device == 0 {
            unsafe {
                let _ = Arc::from_raw(userdata);
            }
            anyhow::bail!("SDL_OpenAudioDevice failed: {}", sdl.last_error());
        }
        unsafe {
            (sdl.pause_audio_device)(device, 0);
        }
        println!(
            "[audio] SDL2 audio opened: {} Hz, {}ch f32, {} samples/callback",
            obtained.freq, obtained.channels, obtained.samples
        );
        Ok(Self {
            sdl,
            device,
            userdata,
        })
    }
}

impl Drop for SdlAudioOutput {
    fn drop(&mut self) {
        unsafe {
            (self.sdl.pause_audio_device)(self.device, 1);
            (self.sdl.close_audio_device)(self.device);
            let _ = Arc::from_raw(self.userdata);
        }
    }
}
