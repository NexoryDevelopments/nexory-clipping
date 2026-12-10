use std::path::Path;

use nexory_encode::{TICKS, ordered_audio_streams, source_reader, with_sample_bytes};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioClock, IAudioRenderClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{GUID, Result};

use crate::clock::audio_position;
use crate::mix::{MixConfig, RATE, Source, mix_audio_block, track_active};

const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
/// Shared-mode buffer request: 60 ms.
const BUFFER_HNS: i64 = 600_000;

/// One decoded audio stream, converted to stereo `f32`.
struct Track {
    reader: IMFSourceReader,
    stream: u32,
    rate: u32,
    channels: usize,
    samples: Vec<f32>,
    head: usize,
    start: f64,
    eof: bool,
    /// True once positioned at the current playback timeline; inactive tracks defer seeking until audible.
    synced: bool,
}

impl Track {
    fn open(path: &Path, stream: u32, native: &IMFMediaType) -> Result<Self> {
        // A reader per stream: reading one stream must never stall or buffer the others.
        let reader = source_reader(path, None)?;
        unsafe {
            reader.SetStreamSelection(ALL_STREAMS, false)?;
            reader.SetStreamSelection(stream, true)?;
            if reader
                .SetCurrentMediaType(stream, None, &float_type(RATE, 2)?)
                .is_err()
            {
                let rate = native.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?;
                let channels = native.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?;
                reader.SetCurrentMediaType(stream, None, &float_type(rate, channels)?)?;
            }
            let current = reader.GetCurrentMediaType(stream)?;
            Ok(Self {
                rate: current.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?,
                channels: current.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?.max(1) as usize,
                reader,
                stream,
                samples: Vec::new(),
                head: 0,
                start: 0.0,
                eof: false,
                synced: true,
            })
        }
    }

    fn available(&self) -> &[f32] {
        &self.samples[self.head..]
    }

    fn end(&self) -> f64 {
        self.start + (self.available().len() / 2) as f64 / f64::from(self.rate)
    }

    fn invalidate(&mut self) {
        self.samples.clear();
        self.head = 0;
        self.eof = false;
        self.synced = false;
    }

    fn seek(&mut self, t: f64) -> Result<()> {
        self.samples.clear();
        self.head = 0;
        self.eof = false;
        self.synced = true;
        unsafe {
            self.reader
                .SetCurrentPosition(&GUID::zeroed(), &((t * TICKS as f64) as i64).into())
        }
    }

    /// Decodes until the buffer covers media time `until`.
    fn fill(&mut self, until: f64) -> Result<()> {
        while !self.eof && (self.available().is_empty() || self.end() < until) {
            let (mut flags, mut sample) = (0, None);
            unsafe {
                self.reader.ReadSample(
                    self.stream,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut sample),
                )?;
            }
            self.eof = flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0;
            let Some(sample) = sample else {
                continue;
            };
            if self.available().is_empty() {
                self.samples.clear();
                self.head = 0;
                self.start = unsafe { sample.GetSampleTime()? } as f64 / TICKS as f64;
            }
            // shortcut: assumes contiguous samples after the first; mid-stream gaps compress.
            let channels = self.channels;
            with_sample_bytes(&sample, |bytes| {
                let frames = bytes.len() / (channels * 4);
                self.samples.reserve(frames * 2);
                for frame in bytes.chunks_exact(channels * 4) {
                    let read = |channel: usize| {
                        let at = channel * 4;
                        f32::from_le_bytes([frame[at], frame[at + 1], frame[at + 2], frame[at + 3]])
                    };
                    let right = if channels > 1 { 1 } else { 0 };
                    self.samples.extend([read(0), read(right)]);
                }
            })?;
        }
        Ok(())
    }

    /// Drops frames before media time `t`, keeping one for interpolation.
    fn consume(&mut self, t: f64) {
        let frames = ((t - self.start) * f64::from(self.rate)).floor() as i64 - 1;
        let frames = frames.clamp(0, (self.available().len() / 2) as i64) as usize;
        self.head += frames * 2;
        if self.head >= 8192 || self.head == self.samples.len() {
            self.samples.drain(..self.head);
            self.head = 0;
        }
        self.start += frames as f64 / f64::from(self.rate);
    }
}

/// WASAPI shared-mode render stream of stereo 48 kHz `f32`.
struct Output {
    client: IAudioClient,
    render: IAudioRenderClient,
    clock: IAudioClock,
    frequency: f64,
    buffer_frames: u32,
    written_frames: u64,
    running: bool,
}

impl Output {
    fn open() -> Result<Self> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
                nChannels: 2,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            // The audio engine converts to the device mix format.
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER_HNS,
                0,
                &format,
                None,
            )?;
            let clock: IAudioClock = client.GetService()?;
            Ok(Self {
                buffer_frames: client.GetBufferSize()?,
                render: client.GetService()?,
                frequency: clock.GetFrequency()? as f64,
                clock,
                client,
                written_frames: 0,
                running: false,
            })
        }
    }

    fn writable(&self) -> Result<u32> {
        Ok(self.buffer_frames - unsafe { self.client.GetCurrentPadding()? })
    }

    fn write(&mut self, samples: &[f32]) -> Result<()> {
        let frames = (samples.len() / 2) as u32;
        if frames == 0 {
            return Ok(());
        }
        unsafe {
            let data = self.render.GetBuffer(frames)?;
            // SAFETY: `GetBuffer` returned room for `frames` stereo f32 frames (`frames > 0`).
            std::ptr::copy_nonoverlapping(samples.as_ptr(), data.cast::<f32>(), samples.len());
            self.render.ReleaseBuffer(frames, 0)?;
        }
        self.written_frames += u64::from(frames);
        Ok(())
    }

    fn played_seconds(&self) -> Result<f64> {
        let mut position = 0;
        unsafe { self.clock.GetPosition(&mut position, None)? };
        Ok(position as f64 / self.frequency)
    }

    fn stop(&mut self) -> Result<()> {
        if self.running {
            self.running = false;
            unsafe { self.client.Stop()? };
        }
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Decoded audio tracks plus the optional device that also drives the master clock.
pub(crate) struct Audio {
    tracks: Vec<Track>,
    output: Option<Output>,
    /// Media time of the next frame written to the device.
    written_end: f64,
    block: Vec<f32>,
}

impl Audio {
    pub fn open(path: &Path, legacy_reversed: bool) -> Result<Self> {
        let probe = source_reader(path, None)?;
        let tracks = ordered_audio_streams(&probe, legacy_reversed)?
            .iter()
            .map(|(stream, native)| Track::open(path, *stream, native))
            .collect::<Result<Vec<_>>>()?;
        let output = if tracks.is_empty() {
            None
        } else {
            Output::open()
                .inspect_err(|error| {
                    eprintln!("No audio output, playing on the wall clock: {error}");
                })
                .ok()
        };
        Ok(Self {
            tracks,
            output,
            written_end: 0.0,
            block: Vec::new(),
        })
    }

    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    /// Current heard position while the device is running.
    pub fn position(&self, speed: f32) -> Option<f64> {
        let output = self.output.as_ref().filter(|output| output.running)?;
        let played = output.played_seconds().ok()?;
        Some(audio_position(
            self.written_end,
            output.written_frames as f64 / f64::from(RATE),
            played,
            speed,
        ))
    }

    /// Flushes the device and marks every track to seek lazily when active.
    pub fn seek(&mut self, t: f64) -> Result<()> {
        self.written_end = t;
        if let Some(output) = &mut self.output {
            output.stop()?;
            unsafe { output.client.Reset()? };
            output.written_frames = 0;
        }
        if self.output.is_some() {
            for track in &mut self.tracks {
                track.invalidate();
            }
        }
        Ok(())
    }

    pub fn play(&mut self, mix: &MixConfig, speed: f32) -> Result<()> {
        self.fill(mix, speed)?;
        if let Some(output) = self.output.as_mut().filter(|output| !output.running) {
            unsafe { output.client.Start()? };
            output.running = true;
        }
        Ok(())
    }

    pub fn pause(&mut self) -> Result<()> {
        self.output.as_mut().map_or(Ok(()), Output::stop)
    }

    /// Tops up the device buffer with freshly mixed audio.
    pub fn fill(&mut self, mix: &MixConfig, speed: f32) -> Result<()> {
        let Some(output) = &mut self.output else {
            return Ok(());
        };
        let frames = output.writable()?;
        if frames == 0 {
            return Ok(());
        }
        let span = f64::from(frames) * f64::from(speed) / f64::from(RATE);
        let track_count = self.tracks.len();
        let target_end = self.written_end + span + 2.0 / f64::from(RATE);
        let mut active_mask = 0u64;
        for (index, track) in self.tracks.iter_mut().enumerate() {
            let active = track_active(mix, index, track_count);
            if active {
                if index < 64 {
                    active_mask |= 1u64 << index;
                }
                if !track.synced {
                    track.seek(self.written_end)?;
                }
                track.fill(target_end)?;
            } else if track.synced && !track.samples.is_empty() {
                track.invalidate();
            }
        }
        let is_active = |index: usize| {
            if index < 64 {
                (active_mask & (1u64 << index)) != 0
            } else {
                track_active(mix, index, track_count)
            }
        };
        fn make_source<'a>(track: &'a Track, active: bool) -> Source<'a> {
            if active {
                Source {
                    start: track.start,
                    rate: track.rate,
                    samples: track.available(),
                }
            } else {
                Source {
                    start: 0.0,
                    rate: track.rate,
                    samples: &[],
                }
            }
        }
        self.block.resize(frames as usize * 2, 0.0);
        if track_count <= 8 {
            let mut stack = [Source {
                start: 0.0,
                rate: RATE,
                samples: &[],
            }; 8];
            for (slot, (index, track)) in stack.iter_mut().zip(self.tracks.iter().enumerate()) {
                *slot = make_source(track, is_active(index));
            }
            mix_audio_block(
                &stack[..track_count],
                mix,
                self.written_end,
                speed,
                &mut self.block,
            );
        } else {
            let sources: Vec<Source<'_>> = self
                .tracks
                .iter()
                .enumerate()
                .map(|(index, track)| make_source(track, is_active(index)))
                .collect();
            mix_audio_block(&sources, mix, self.written_end, speed, &mut self.block);
        }
        output.write(&self.block)?;
        self.written_end += span;
        for (index, track) in self.tracks.iter_mut().enumerate() {
            if is_active(index) {
                track.consume(self.written_end);
            }
        }
        Ok(())
    }

    /// Stops using a failed device; playback continues on the wall clock.
    pub fn drop_output(&mut self) {
        self.output = None;
    }
}

fn float_type(rate: u32, channels: u32) -> Result<IMFMediaType> {
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        media.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
        media.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        media.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
        media.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
        media.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 4)?;
        media.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * channels * 4)?;
        media.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        Ok(media)
    }
}
