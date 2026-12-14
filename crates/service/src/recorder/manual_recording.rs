use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};

use nexory_core::{Config, Library, Result, StorageLimit, media_path, unique_path};
use nexory_encode::{Format, MediaFoundation, Mp4, Packet, qpc_now};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FileDispositionInfo, SetFileInformationByHandle,
};

use super::*;

const JOURNAL_MAGIC: &[u8; 8] = b"NXRC0001";
const JOURNAL_IO_BUFFER: usize = 256 * 1024;
const MAX_JOURNAL_HEADER: usize = 1024 * 1024;
const MAX_JOURNAL_PACKET: usize = 64 * 1024 * 1024;
const REPARSE_POINT: u32 = 0x400;
const PACKET_HEADER_LEN: usize = 30;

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
                        write_recording(&config, &formats, &names, &events, packets)
                    })
                    .map_err(Into::into)
                    .and_then(|result| result)
                    {
                        report_storage_block(&events, &*error);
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

#[derive(Deserialize, Serialize)]
pub(super) struct RecordingHeader {
    pub(super) start: i64,
    pub(super) formats: Vec<(u8, Format)>,
    pub(super) audio_names: Vec<(u8, String)>,
}

struct JournalPacket<'a> {
    track: u8,
    key: bool,
    pts: i64,
    dts: Option<i64>,
    duration: i64,
    data: &'a [u8],
}

pub(super) fn write_journal_header(
    writer: &mut impl Write,
    header: &RecordingHeader,
) -> io::Result<u64> {
    let json = serde_json::to_vec(header).map_err(io::Error::other)?;
    if json.len() > MAX_JOURNAL_HEADER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Recording journal header too large",
        ));
    }
    let len = u32::try_from(json.len()).map_err(io::Error::other)?;
    writer.write_all(JOURNAL_MAGIC)?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&json)?;
    Ok(JOURNAL_MAGIC.len() as u64 + 4 + u64::from(len))
}

fn read_journal_header(file: &mut File) -> io::Result<(RecordingHeader, u64)> {
    file.seek(SeekFrom::Start(0))?;
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    if &magic != JOURNAL_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid recording journal magic",
        ));
    }
    let mut len_bytes = [0u8; 4];
    file.read_exact(&mut len_bytes)?;
    let len = u32::from_le_bytes(len_bytes) as usize;
    if len > MAX_JOURNAL_HEADER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Recording journal header exceeds maximum size",
        ));
    }
    let mut json = vec![0u8; len];
    file.read_exact(&mut json)?;
    let header: RecordingHeader = serde_json::from_slice(&json)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if !header
        .formats
        .iter()
        .any(|(id, fmt)| *id == 0 && matches!(fmt, Format::Video(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Recording journal missing video format",
        ));
    }
    Ok((header, (JOURNAL_MAGIC.len() + 4 + len) as u64))
}

pub(super) fn write_journal_packet(writer: &mut impl Write, packet: &Packet) -> io::Result<()> {
    let length = u32::try_from(packet.data.len()).map_err(io::Error::other)?;
    if length as usize > MAX_JOURNAL_PACKET {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Recording journal packet exceeds maximum size",
        ));
    }
    let mut header = [0u8; PACKET_HEADER_LEN];
    header[0] = packet.track;
    header[1] = u8::from(packet.key);
    header[2..10].copy_from_slice(&packet.pts.to_le_bytes());
    header[10..18].copy_from_slice(&packet.dts.unwrap_or(i64::MIN).to_le_bytes());
    header[18..26].copy_from_slice(&packet.duration.to_le_bytes());
    header[26..30].copy_from_slice(&length.to_le_bytes());
    writer.write_all(&header)?;
    writer.write_all(&packet.data)
}

fn read_journal_packet<'a>(
    reader: &mut impl BufRead,
    scratch: &'a mut Vec<u8>,
) -> io::Result<Option<JournalPacket<'a>>> {
    if reader.fill_buf()?.is_empty() {
        return Ok(None);
    }
    let mut header = [0u8; PACKET_HEADER_LEN];
    reader.read_exact(&mut header)?;
    let time = |offset: usize| i64::from_le_bytes(std::array::from_fn(|i| header[offset + i]));
    let length = u32::from_le_bytes(std::array::from_fn(|i| header[26 + i])) as usize;
    if length > MAX_JOURNAL_PACKET {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid recording journal packet length",
        ));
    }
    scratch.resize(length, 0);
    reader.read_exact(scratch)?;
    let dts = time(10);
    Ok(Some(JournalPacket {
        track: header[0],
        key: header[1] != 0,
        pts: time(2),
        dts: (dts != i64::MIN).then_some(dts),
        duration: time(18),
        data: scratch.as_slice(),
    }))
}

fn scan_journal_packets(
    file: &mut File,
    packets_offset: u64,
    start: i64,
    is_cancelled: &dyn Fn() -> bool,
) -> io::Result<Option<([bool; 256], u64)>> {
    let file_len = file.metadata()?.len();
    file.seek(SeekFrom::Start(packets_offset))?;
    let mut offset = packets_offset;
    let mut present = [false; 256];
    let mut count = 0u64;
    let mut header = [0u8; PACKET_HEADER_LEN];
    while offset < file_len {
        if count & 0xFF == 0 && is_cancelled() {
            return Ok(None);
        }
        if file_len - offset < PACKET_HEADER_LEN as u64 {
            break;
        }
        file.read_exact(&mut header)?;
        let pts = i64::from_le_bytes(std::array::from_fn(|i| header[2 + i]));
        let length = u32::from_le_bytes(std::array::from_fn(|i| header[26 + i])) as u64;
        if length as usize > MAX_JOURNAL_PACKET {
            break;
        }
        let Some(next) = offset
            .checked_add(PACKET_HEADER_LEN as u64)
            .and_then(|pos| pos.checked_add(length))
        else {
            break;
        };
        if next > file_len {
            break;
        }
        if length > 0 && pts >= start {
            present[usize::from(header[0])] = true;
        }
        file.seek(SeekFrom::Current(length as i64))?;
        offset = next;
        count += 1;
    }
    Ok(Some((present, count)))
}

fn mark_deleted(file: &File) -> io::Result<()> {
    let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: `file` is a valid open handle and `delete` is initialized for the call.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&raw const delete).cast(),
            size_of_val(&delete) as u32,
        )
    }
    .map_err(io::Error::other)
}

fn open_exclusive_plain_file(path: &Path) -> Option<File> {
    let file = OpenOptions::new()
        .access_mode((FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE).0)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .ok()?;
    let info = file.metadata().ok()?;
    if !info.is_file() || info.file_attributes() & REPARSE_POINT != 0 {
        return None;
    }
    Some(file)
}

fn is_already_exists(error: &(dyn std::error::Error + 'static)) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::AlreadyExists)
        || error
            .downcast_ref::<windows::core::Error>()
            .is_some_and(|error| error.code().0 as u32 == 0x800700B7)
}

fn remux_error(
    error: &(dyn std::error::Error + 'static),
    root: &Path,
    journal_path: &Path,
) -> Box<dyn std::error::Error + Send + Sync> {
    format!(
        "{} Recording journal kept at {}.",
        save_error(error, root),
        journal_path.display()
    )
    .into()
}

pub(super) fn write_recording(
    config: &Config,
    formats: &[(u8, Format)],
    audio_names: &[(u8, String)],
    events: &Events,
    packets: Receiver<Packet>,
) -> Result<()> {
    let _media = MediaFoundation::start()?;
    let first = loop {
        let Ok(packet) = packets.recv() else {
            return Ok(());
        };
        if packet.track == 0 && packet.key && !packet.data.is_empty() {
            break packet;
        }
    };
    let root = &config.output;
    let library = Library::open(root.clone());
    let remaining = library.storage_remaining(config.current_storage_limit())?;
    let initial_size = recording_sample_size(&first) + RECORDING_HEADER_RESERVE;
    if let Some(left) = remaining
        && initial_size > left
    {
        return Err(StorageLimit(initial_size.saturating_sub(left)).into());
    }
    let initial_output = media_path(root, "Recording", "mp4", None)?;
    let dir = initial_output.parent().ok_or("Missing recording folder")?;
    let journal_path = unique_path(dir, ".nexory-recording", "rec");
    let mut file = OpenOptions::new()
        .access_mode((FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE).0)
        .create_new(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&journal_path)?;
    let header = RecordingHeader {
        start: first.pts,
        formats: formats.to_vec(),
        audio_names: audio_names.to_vec(),
    };
    let mut estimated_size = initial_size;
    let mut present = [false; 256];
    let packets_offset;
    let mut write_result: Result<()>;
    {
        let mut writer = BufWriter::with_capacity(JOURNAL_IO_BUFFER, &mut file);
        let init = (|| -> io::Result<u64> {
            let offset = write_journal_header(&mut writer, &header)?;
            write_journal_packet(&mut writer, &first)?;
            writer.flush()?;
            Ok(offset)
        })();
        match init {
            Ok(offset) => packets_offset = offset,
            Err(error) => {
                drop(writer);
                let _ = mark_deleted(&file);
                drop(file);
                return Err(error.into());
            }
        }
        present[usize::from(first.track)] = true;
        let _ = events.send(Event::RecordingStarted);
        write_result = (|| -> Result<()> {
            for packet in packets {
                if packet.pts < header.start || packet.data.is_empty() {
                    continue;
                }
                let size = recording_sample_size(&packet);
                let needed = estimated_size.saturating_add(size);
                if let Some(left) = remaining
                    && needed > left
                {
                    return Err(StorageLimit(needed.saturating_sub(left)).into());
                }
                write_journal_packet(&mut writer, &packet)?;
                present[usize::from(packet.track)] = true;
                estimated_size = needed;
                if packet.track == 0 && packet.key {
                    writer.flush()?;
                }
            }
            Ok(())
        })();
        if let Err(error) = writer.flush()
            && write_result.is_ok()
        {
            write_result = Err(error.into());
        }
    }
    let storage_blocked = write_result
        .as_ref()
        .is_err_and(|error| error.downcast_ref::<StorageLimit>().is_some());
    let remux_result = remux_journal_file(
        config,
        events,
        &journal_path,
        file,
        &header,
        packets_offset,
        &present,
        None,
        Some(initial_output),
        SavedAs::Recording,
        None,
    );
    match (write_result, remux_result) {
        (Ok(()), Ok(_)) => Ok(()),
        (Err(error), Ok(_)) if storage_blocked => Err(error),
        (Err(error), Ok(_)) => Err(format!(
            "{} Saved footage up to the write failure.",
            save_error(&*error, root)
        )
        .into()),
        (Ok(()), Err(remux_error)) => Err(remux_error),
        (Err(error), Err(remux_error)) => {
            Err(format!("{} {remux_error}", save_error(&*error, root)).into())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn remux_journal_file(
    config: &Config,
    events: &Events,
    journal_path: &Path,
    mut file: File,
    header: &RecordingHeader,
    packets_offset: u64,
    present: &[bool; 256],
    max_packets: Option<u64>,
    preferred_output: Option<PathBuf>,
    notice: SavedAs,
    is_cancelled: Option<&dyn Fn() -> bool>,
) -> Result<bool> {
    let root = &config.output;
    let initial_output = match preferred_output {
        Some(path) if !path.try_exists()? => path,
        _ => media_path(root, "Recording", "mp4", None)?,
    };
    let dir = initial_output.parent().ok_or("Missing recording folder")?;
    let active_formats: Vec<(u8, Format)> = header
        .formats
        .iter()
        .filter(|(id, _)| *id == 0 || present[usize::from(*id)])
        .cloned()
        .collect();
    let staged = unique_path(dir, ".nexory-recording", "mp4");
    let mut mux = Mp4::new(&staged, &active_formats, header.start)
        .map_err(|error| remux_error(&error, root, journal_path))?;
    file.seek(SeekFrom::Start(packets_offset))
        .map_err(|error| remux_error(&error, root, journal_path))?;
    let mut reader = BufReader::with_capacity(JOURNAL_IO_BUFFER, &mut file);
    let mut scratch = Vec::new();
    let mut written = 0u64;
    loop {
        if let Some(limit) = max_packets
            && written >= limit
        {
            break;
        }
        if written & 0xFF == 0 && is_cancelled.is_some_and(|check| check()) {
            return Ok(false);
        }
        match read_journal_packet(&mut reader, &mut scratch) {
            Ok(Some(packet)) => {
                if packet.pts >= header.start && !packet.data.is_empty() {
                    mux.write_borrowed(
                        packet.track,
                        packet.pts,
                        packet.dts,
                        packet.duration,
                        packet.key,
                        packet.data,
                    )
                    .map_err(|error| remux_error(&error, root, journal_path))?;
                }
                written += 1;
            }
            Ok(None) => break,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(remux_error(&error, root, journal_path)),
        }
    }
    drop(reader);
    if is_cancelled.is_some_and(|check| check()) {
        return Ok(false);
    }
    let tracks = written_audio_tracks(&mux, header.audio_names.iter().cloned());
    let ticks = mux
        .finish()
        .map_err(|error| remux_error(&error, root, journal_path))?;
    let library = Library::open(root.clone());
    let mut attempt = 0;
    let mut output_path = initial_output;
    let published = loop {
        match library.publish_staged_media(config.current_storage_limit(), &staged, &output_path) {
            Ok(()) => break Ok(output_path),
            Err(error) if is_already_exists(&*error) && attempt + 1 < 16 => {
                attempt += 1;
                match media_path(root, "Recording", "mp4", None) {
                    Ok(next_path) => output_path = next_path,
                    Err(path_error) => break Err(path_error),
                }
            }
            Err(error) => break Err(error),
        }
    };
    match published {
        Ok(output_path) => {
            let _ = mark_deleted(&file);
            drop(file);
            let saved = video_saved(
                root.to_owned(),
                output_path,
                &active_formats,
                ticks,
                None,
                tracks,
            )?;
            publish_saved(events, saved, notice);
            Ok(true)
        }
        Err(error) => match notice {
            SavedAs::RecoveredRecording => {
                let _ = std::fs::remove_file(&staged);
                drop(file);
                report_storage_block(events, &*error);
                Err(error)
            }
            _ => {
                let _ = mark_deleted(&file);
                drop(file);
                report_storage_block(events, &*error);
                Err(format!("{error} Recording footage kept at {}.", staged.display()).into())
            }
        },
    }
}

pub(super) const RECORDING_HEADER_RESERVE: u64 = 256 * 1024;

pub(super) fn recording_sample_size(packet: &Packet) -> u64 {
    let bytes = packet.data.len() as u64;
    // Reserve room for sample tables and framing before the MP4 is finalized and measured.
    bytes + bytes / 100 + 64
}

fn plain_recording_dir(root: &Path) -> Option<PathBuf> {
    let clips = root.join("clips");
    let dir = clips.join("Unknown");
    (is_plain_dir(root) && is_plain_dir(&clips) && is_plain_dir(&dir)).then_some(dir)
}

fn is_plain_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|info| info.is_dir() && info.file_attributes() & REPARSE_POINT == 0)
}

fn is_plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|info| info.is_file() && info.file_attributes() & REPARSE_POINT == 0)
}

fn scan_recording_artifacts(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let Some(dir) = plain_recording_dir(root) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (Vec::new(), Vec::new());
    };
    let mut journals = Vec::new();
    let mut partials = Vec::new();
    for entry in entries.filter_map(std::result::Result::ok) {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_plain_file(&path) {
            continue;
        }
        if name.starts_with(".nexory-recording-") && name.ends_with(".rec") {
            journals.push(path);
        } else if name.starts_with(".nexory-") && name.ends_with(".partial.mp4") {
            partials.push(path);
        }
    }
    (journals, partials)
}

pub(super) fn spawn_recording_recovery(
    config: &Config,
    events: &Events,
    stopping: &Arc<AtomicBool>,
    cancel: &Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    let (journals, partials) = scan_recording_artifacts(&config.output);
    if journals.is_empty() && partials.is_empty() {
        return None;
    }
    let config = config.clone();
    let events = events.clone();
    let stopping = stopping.clone();
    let cancel = cancel.clone();
    thread::Builder::new()
        .name("nexory-recording-recovery".into())
        .spawn(move || {
            if let Err(error) = crate::crash::catch(|| {
                recover_abandoned_recordings(&config, &events, &stopping, &cancel)
            }) {
                let _ = events.send(Event::ActionFailed(format!(
                    "Recording recovery failed: {error}"
                )));
            }
        })
        .ok()
}

pub(super) fn recover_abandoned_recordings(
    config: &Config,
    events: &Events,
    stopping: &AtomicBool,
    cancel: &AtomicBool,
) {
    let cancelled = || stopping.load(Relaxed) || cancel.load(Relaxed);
    let (candidates, partials) = scan_recording_artifacts(&config.output);
    for partial in partials {
        if cancelled() {
            return;
        }
        if let Some(file) = open_exclusive_plain_file(&partial) {
            let _ = mark_deleted(&file);
            drop(file);
        }
    }
    if candidates.is_empty() {
        return;
    }
    let _media = match MediaFoundation::start() {
        Ok(media) => media,
        Err(error) => {
            let _ = events.send(Event::ActionFailed(format!(
                "Recording recovery failed: {error}"
            )));
            return;
        }
    };
    for path in candidates {
        if cancelled() {
            break;
        }
        let Some(mut file) = open_exclusive_plain_file(&path) else {
            continue;
        };
        let (header, packets_offset) = match read_journal_header(&mut file) {
            Ok(parsed) => parsed,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
                ) =>
            {
                let _ = mark_deleted(&file);
                drop(file);
                continue;
            }
            Err(error) => {
                drop(file);
                let _ = events.send(Event::ActionFailed(format!(
                    "Recording recovery failed: {}",
                    save_error(&error, &config.output)
                )));
                continue;
            }
        };
        let (present, complete_packets) =
            match scan_journal_packets(&mut file, packets_offset, header.start, &cancelled) {
                Ok(Some(scanned)) => scanned,
                Ok(None) => break,
                Err(error) => {
                    let _ = events.send(Event::ActionFailed(format!(
                        "Recording recovery failed: {}",
                        save_error(&error, &config.output)
                    )));
                    continue;
                }
            };
        if !present[0] {
            let _ = mark_deleted(&file);
            drop(file);
            continue;
        }
        match remux_journal_file(
            config,
            events,
            &path,
            file,
            &header,
            packets_offset,
            &present,
            Some(complete_packets),
            None,
            SavedAs::RecoveredRecording,
            Some(&cancelled),
        ) {
            Ok(true) => status(events, "Recovered an interrupted recording"),
            Ok(false) => break,
            Err(error) => {
                let _ = events.send(Event::ActionFailed(format!(
                    "Recording recovery failed: {}",
                    save_error(&*error, &config.output)
                )));
            }
        }
    }
}
