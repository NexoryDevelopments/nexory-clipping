use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self};

use nexory_core::{Config, Library, Result, STORAGE_LIMIT_REACHED, media_path, unique_path};
use nexory_encode::{Format, MediaFoundation, Mp4, Packet, TICKS, qpc_now};

use super::*;

pub(super) enum Manual {
    Off,
    AwaitingKeyframe(PathBuf),
    Writing {
        sender: SyncSender<Packet>,
        stop: Option<ManualStop>,
    },
}

pub(super) struct ManualStop {
    pub(super) cutoff: i64,
}

impl ManualStop {
    pub(super) fn packet(&self, packet: &Packet) -> Option<Packet> {
        if packet.pts >= self.cutoff {
            return None;
        }
        let mut tail = packet.clone();
        tail.duration = tail.duration.min(self.cutoff - tail.pts);
        Some(tail)
    }
}

impl<'a> Active<'a> {
    pub(super) fn start_manual(&mut self, root: PathBuf) -> Result<()> {
        let (sender, packets) = mpsc::sync_channel(256);
        let config = self.config.clone();
        let formats = self.formats.clone();
        let names = self.audio_names();
        let events = self.events.clone();
        self.manual_worker = Some(
            thread::Builder::new()
                .name("nexory-recording".into())
                .spawn(move || {
                    if let Err(error) = crate::crash::catch(|| {
                        write_recording(&config, &formats, &names, &events, packets, RECORDING_PART)
                    })
                    .map_err(Into::into)
                    .and_then(|result| result)
                    {
                        let _ = events.send(Event::ActionFailed(format!(
                            "Recording stopped: {}",
                            save_error(&*error, &root)
                        )));
                    }
                })?,
        );
        self.manual = Manual::Writing { sender, stop: None };
        Ok(())
    }

    pub(super) fn request_manual_stop(&mut self) -> Result<()> {
        if let Manual::Writing { stop, .. } = &mut self.manual {
            if stop.is_none() {
                *stop = Some(ManualStop { cutoff: qpc_now()? });
            }
        } else {
            self.finish_manual();
        }
        Ok(())
    }

    pub(super) fn finish_manual(&mut self) {
        if matches!(
            std::mem::replace(&mut self.manual, Manual::Off),
            Manual::AwaitingKeyframe(_)
        ) {
            status(self.events, "Recording cancelled before the first keyframe");
        }
    }
}

pub(super) struct RecordingPart {
    pub(super) start: i64,
    pub(super) path: PathBuf,
    pub(super) staged: PathBuf,
    pub(super) mux: Mp4,
    pub(super) estimated_size: u64,
}

impl RecordingPart {
    pub(super) fn new(root: &Path, formats: &[(u8, Format)], start: i64) -> Result<Self> {
        let path = media_path(root, "Recording", "mp4", None)?;
        let staged = unique_path(
            path.parent().ok_or("Missing recording folder")?,
            ".nexory-recording",
            "mp4",
        );
        let mux = Mp4::new(&staged, formats, start)?;
        Ok(Self {
            start,
            path,
            staged,
            mux,
            estimated_size: RECORDING_HEADER_RESERVE,
        })
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum RecordingOverlap {
    Outgoing,
    Current,
    Settled,
}

pub(super) fn recording_overlap(packet: &Packet, start: i64) -> RecordingOverlap {
    let offset = packet.pts.saturating_sub(start);
    if offset < 0 {
        RecordingOverlap::Outgoing
    } else if offset > TICKS / 2 {
        RecordingOverlap::Settled
    } else {
        RecordingOverlap::Current
    }
}

pub(super) fn write_recording(
    config: &Config,
    formats: &[(u8, Format)],
    audio_names: &[(u8, String)],
    events: &Events,
    packets: Receiver<Packet>,
    part_ticks: i64,
) -> Result<()> {
    let _media = MediaFoundation::start()?;
    let Ok(first) = packets.recv() else {
        return Ok(());
    };
    let root = &config.output;
    let library = Library::open(root.clone());
    let mut remaining = library.storage_remaining(config.current_storage_limit())?;
    let initial_size = recording_sample_size(&first) + RECORDING_HEADER_RESERVE;
    if remaining.is_some_and(|left| initial_size > left) {
        return Err(STORAGE_LIMIT_REACHED.into());
    }
    let finish =
        |part, notice| finish_recording_part(config, formats, audio_names, events, part, notice);
    let mut current = RecordingPart::new(root, formats, first.pts)?;
    let mut outgoing: Option<RecordingPart> = None;
    current.estimated_size = initial_size;
    current.mux.write(&first)?;
    let _ = events.send(Event::RecordingStarted);
    let result = (|| -> Result<()> {
        for packet in packets {
            let rotate =
                packet.track == 0 && packet.key && packet.pts - current.start >= part_ticks;
            let overlap = recording_overlap(&packet, current.start);
            if (rotate || overlap == RecordingOverlap::Settled)
                && let Some(part) = outgoing.take()
            {
                let size = finish(part, SavedAs::RecordingPart)?;
                remaining = remaining.map(|left| left.saturating_sub(size));
            }
            let size = recording_sample_size(&packet);
            if rotate {
                if remaining.is_some_and(|left| {
                    current
                        .estimated_size
                        .saturating_add(RECORDING_HEADER_RESERVE)
                        .saturating_add(size)
                        > left
                }) {
                    return Err(STORAGE_LIMIT_REACHED.into());
                }
                let next = RecordingPart::new(root, formats, packet.pts)?;
                outgoing = Some(std::mem::replace(&mut current, next));
            }
            let total = current
                .estimated_size
                .saturating_add(outgoing.as_ref().map_or(0, |part| part.estimated_size));
            let part = if overlap == RecordingOverlap::Outgoing {
                let Some(part) = &mut outgoing else { continue };
                part
            } else {
                &mut current
            };
            if packet.pts < part.start {
                continue;
            }
            if remaining.is_some_and(|left| total.saturating_add(size) > left) {
                return Err(STORAGE_LIMIT_REACHED.into());
            }
            part.mux.write(&packet)?;
            part.estimated_size = part.estimated_size.saturating_add(size);
        }
        Ok(())
    })();
    let previous = outgoing
        .map(|part| finish(part, SavedAs::RecordingPart))
        .transpose();
    let storage_blocked = result
        .as_ref()
        .is_err_and(|error| error.to_string() == STORAGE_LIMIT_REACHED);
    let notice = if result.is_err() && !storage_blocked {
        SavedAs::RecordingPart
    } else {
        SavedAs::Recording
    };
    let last = finish(current, notice);
    let recovery = previous.and(last);
    match (result, recovery) {
        (Ok(()), recovered) => recovered.map(|_| ()),
        (Err(error), Ok(_)) if storage_blocked => Err(error),
        (Err(error), Ok(_)) => Err(format!(
            "{} Saved footage up to the write failure.",
            save_error(&*error, root)
        )
        .into()),
        (Err(error), Err(recovery)) => {
            Err(format!("{} {recovery}", save_error(&*error, root)).into())
        }
    }
}

pub(super) const RECORDING_HEADER_RESERVE: u64 = 256 * 1024;

pub(super) fn recording_sample_size(packet: &Packet) -> u64 {
    let bytes = packet.data.len() as u64;
    // Reserve room for sample tables and framing before the MP4 is finalized and measured.
    bytes + bytes / 100 + 64
}

pub(super) fn finish_recording_part(
    config: &Config,
    formats: &[(u8, Format)],
    audio_names: &[(u8, String)],
    events: &Events,
    part: RecordingPart,
    notice: SavedAs,
) -> Result<u64> {
    let RecordingPart {
        path,
        staged,
        mut mux,
        ..
    } = part;
    let root = &config.output;
    let tracks = written_audio_tracks(&mux, audio_names.iter().cloned());
    let partial = mux.preserve_partial().to_owned();
    let ticks = mux.finish().map_err(|error| {
        format!(
            "{} Partial recording kept at {}.",
            save_error(&error, root),
            partial.display()
        )
    })?;
    let size = std::fs::metadata(&staged)?.len();
    Library::open(root.clone())
        .publish_staged_media(config.current_storage_limit(), &staged, &path)
        .map_err(|error| {
            report_storage_block(events, &*error);
            format!("{error} Recording footage kept at {}.", staged.display())
        })?;
    let saved = video_saved(root.to_owned(), path, formats, ticks, None, tracks)?;
    // Intermediate segments are indexed by the existing library thread.
    let _ = events.send(Event::Saved(saved, None, notice));
    Ok(size)
}
