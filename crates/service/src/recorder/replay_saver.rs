use std::path::{Path, PathBuf};
use std::thread::{self};

use nexory_buffer::{Replay, Snapshot};
use nexory_core::{
    BufferMode, Config, Kind, Library, Result, STORAGE_LIMIT_REACHED, Saved, media_path, thumbnail,
    unique_path,
};
use nexory_encode::{
    CURRENT_TRACK_ORDER_VERSION, Format, MediaFoundation, Mp4, TICKS, VideoMetadata,
};

use super::*;

impl<'a> Active<'a> {
    pub(super) fn save_clip(&mut self, seconds: u32) -> Result<()> {
        let clip = self
            .replay
            .as_ref()
            .ok_or("No game is being captured")?
            .snapshot(seconds)
            .ok_or("Replay is still warming up")?;
        self.reap_save_jobs();
        if self.save_jobs.len() >= 2 {
            return Err("Wait for a clip to finish saving".into());
        }
        let config = self.config.clone();
        let root = config.output.clone();
        let game = self.game.map(|game| game.name.clone());
        let formats = self.formats.clone();
        let audio_names = self.audio_names();
        let stale = self
            .last_video
            .map(|time| time.elapsed().as_secs())
            .filter(|age| self.awaiting_video || *age >= 5);
        let events = self.events.clone();
        let output = root.clone();
        let worker = thread::Builder::new()
            .name("nexory-remux".into())
            .spawn(move || {
                let result = crate::crash::catch(|| -> Result<()> {
                    let _mf = MediaFoundation::start()?;
                    let path = media_path(&root, "Clip", "mp4", game.as_deref())?;
                    let library = Library::open(root.clone());
                    if library.storage_remaining(config.current_storage_limit())? == Some(0) {
                        return Err(STORAGE_LIMIT_REACHED.into());
                    }
                    let staged = unique_path(path.parent().ok_or("Missing clip folder")?, ".nexory-replay", "mp4");
                    let present = clip.present_tracks()?;
                    let formats: Vec<_> = formats
                        .into_iter()
                        .filter(|(id, _)| *id == 0 || present[usize::from(*id)])
                        .collect();
                    let mut mux = Mp4::new(&staged, &formats, clip.start)?;
                    write_clip(&clip, &mut mux)?;
                    let tracks = written_audio_tracks(&mux, audio_names);
                    let ticks = mux.finish_replay()?;
                    if let Err(error) = library.publish_staged_media(config.current_storage_limit(), &staged, &path) {
                        if error.to_string() == STORAGE_LIMIT_REACHED {
                            let _ = std::fs::remove_file(&staged);
                            return Err(error);
                        }
                        return Err(format!("{error}. Replay file kept at {}.", staged.display()).into());
                    }
                    let saved = video_saved(root, path, &formats, ticks, game, tracks)?;
                    publish_saved(&events, saved, SavedAs::Clip);
                    if let Some(age) = stale {
                        status(&events, format!("Replay saved · the last frame was {age}s old when you pressed the hotkey"));
                    }
                    Ok(())
                })
                .map_err(Into::into)
                .and_then(|result| result);
                if let Err(error) = result {
                    report_storage_block(&events, &*error);
                    let _ = events.send(Event::ActionFailed(format!(
                        "Clip save failed · {}",
                        save_error(&*error, &output)
                    )));
                }
            })?;
        self.save_jobs.push(worker);
        Ok(())
    }
}

pub(super) fn new_replay(config: &Config, spool: &Path) -> Result<Replay> {
    let disk = if config.buffer_mode == BufferMode::Disk {
        let _ = std::fs::create_dir_all(spool);
        Some(unique_path(spool, "session", "replay"))
    } else {
        None
    };
    Ok(Replay::new(config.buffer_seconds, disk)?)
}

pub(super) fn write_clip(clip: &Snapshot, mux: &mut Mp4) -> Result<()> {
    clip.visit_borrowed::<Box<dyn std::error::Error + Send + Sync>>(|packet| {
        if packet.track == 0 {
            let shift = clip.video_shift_at(packet.pts);
            let pts = packet.pts + shift;
            let dts = packet.dts.map(|dts| dts + shift);
            let duration = if packet.pts == clip.last_video_pts {
                packet.duration.max(clip.end - pts)
            } else {
                packet.duration
            };
            mux.write_borrowed(packet.track, pts, dts, duration, packet.key, packet.data)?;
        } else if (clip.audio_start..clip.end).contains(&packet.pts) {
            mux.write_borrowed(
                packet.track,
                packet.pts,
                packet.dts,
                packet.duration,
                packet.key,
                packet.data,
            )?;
        }
        Ok(())
    })
}

pub(super) fn game(config: &Config) -> Option<String> {
    (!config.window.is_empty()).then(|| config.window.clone())
}

pub(super) fn written_audio_tracks(
    mux: &Mp4,
    names: impl IntoIterator<Item = (u8, String)>,
) -> Vec<String> {
    names
        .into_iter()
        .filter_map(|(id, name)| mux.has_samples(id).then_some(name))
        .collect()
}

pub(super) fn video_saved(
    root: PathBuf,
    path: PathBuf,
    formats: &[(u8, Format)],
    ticks: i64,
    game: Option<String>,
    audio_tracks: Vec<String>,
) -> Result<Saved> {
    let Some((_, Format::Video(info))) = formats.iter().find(|(track, _)| *track == 0) else {
        return Err("Capture has no video format".into());
    };
    Ok(Saved {
        root,
        path,
        info: VideoMetadata {
            width: info.width,
            height: info.height,
            duration: ticks as f64 / TICKS as f64,
            audio_tracks,
            track_order_version: CURRENT_TRACK_ORDER_VERSION,
        },
        kind: Kind::Clip,
        game,
    })
}

pub fn publish_saved(events: &Events, saved: Saved, notice: SavedAs) {
    let thumbnail = thumbnail(&saved.root, &saved.path, saved.kind).ok();
    let _ = events.send(Event::Saved(saved, thumbnail, notice));
}
