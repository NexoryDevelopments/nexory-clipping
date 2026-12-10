use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};

use nexory_encode::{Packet, TICKS};

const DISK_RAM_BUDGET: usize = 128 * 1024 * 1024;
const SPOOL_IO_BUFFER: usize = 256 * 1024;
pub const RAM_BUDGET_MIB: usize = 512;
pub struct Replay {
    complete: VecDeque<Arc<Gop>>,
    current: MemoryGop,
    disk: Option<Disk>,
    retain: i64,
    latest: i64,
    video_end: i64,
    last_video_pts: i64,
    gop_video_ticks: i64,
    video_gaps: Vec<(i64, i64)>,
    next_audio_trim: i64,
    audio_budget_floor: i64,
    serial: u64,
    disk_limited_until: i64,
    memory_limited_until: i64,
    byte_budget: usize,
    memory_bytes: Arc<AtomicUsize>,
}

struct Spool(PathBuf, Option<File>);

impl Drop for Spool {
    fn drop(&mut self) {
        self.1.take();
        let _ = fs::remove_file(self.0.join(".owner"));
        let _ = fs::remove_dir(&self.0);
    }
}

pub fn clean_abandoned_spools(root: &Path) {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const REPARSE_POINT: u32 = 0x400;
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name
            .to_str()
            .and_then(|name| name.strip_prefix("session-"))
            .and_then(|name| name.strip_suffix(".replay"))
        else {
            continue;
        };
        if !name.split_once('-').is_some_and(|(time, serial)| {
            time.parse::<u64>().is_ok() && serial.parse::<u64>().is_ok()
        }) {
            continue;
        }
        let path = entry.path();
        if !fs::symlink_metadata(&path)
            .is_ok_and(|info| info.is_dir() && info.file_attributes() & REPARSE_POINT == 0)
        {
            continue;
        }
        let owner = path.join(".owner");
        if !fs::symlink_metadata(&owner)
            .is_ok_and(|info| info.is_file() && info.file_attributes() & REPARSE_POINT == 0)
        {
            continue;
        }
        let Ok(lock) = OpenOptions::new().write(true).share_mode(0).open(&owner) else {
            continue;
        };
        if let Ok(entries) = fs::read_dir(&path) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_suffix(".seg"))
                    .is_some_and(|id| id.len() == 16 && id.bytes().all(|c| c.is_ascii_hexdigit()))
                    && fs::symlink_metadata(entry.path()).is_ok_and(|info| {
                        info.is_file() && info.file_attributes() & REPARSE_POINT == 0
                    })
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        drop(lock);
        let _ = fs::remove_file(owner);
        let _ = fs::remove_dir(path);
    }
}

struct Gop {
    start: i64,
    min_pts: i64,
    max_pts: i64,
    tracks_mask: [u64; 4],
    video_end: i64,
    video_gaps: Vec<(i64, i64)>,
    data: Mutex<Storage>,
}

enum Storage {
    Memory(Arc<MemoryGop>),
    Disk { file: PathBuf, _spool: Arc<Spool> },
}

#[derive(Clone)]
struct MemoryGop {
    packets: Vec<Packet>,
    charge: Arc<Charge>,
}

impl MemoryGop {
    fn new(total: &Arc<AtomicUsize>) -> Self {
        Self::with_capacity(total, 0)
    }

    fn with_capacity(total: &Arc<AtomicUsize>, capacity: usize) -> Self {
        Self {
            packets: Vec::with_capacity(capacity),
            charge: Arc::new(Charge {
                bytes: AtomicUsize::new(0),
                total: total.clone(),
            }),
        }
    }

    fn summary(&self) -> (i64, i64, [u64; 4]) {
        let mut min_pts = i64::MAX;
        let mut max_pts = i64::MIN;
        let mut mask = [0u64; 4];
        for packet in &self.packets {
            min_pts = min_pts.min(packet.pts);
            max_pts = max_pts.max(packet.pts);
            if !packet.data.is_empty() {
                let track = usize::from(packet.track);
                mask[track / 64] |= 1u64 << (track % 64);
            }
        }
        (min_pts, max_pts, mask)
    }

    fn push(&mut self, packet: Packet, bytes: usize) {
        self.charge.bytes.fetch_add(bytes, Relaxed);
        self.charge.total.fetch_add(bytes, Relaxed);
        self.packets.push(packet);
    }

    fn trim_audio_before(&mut self, cutoff: i64) {
        let mut removed = 0;
        self.packets.retain(|packet| {
            if packet.track != 0 && packet.pts.saturating_add(packet.duration) <= cutoff {
                removed += packet_bytes(packet);
                false
            } else {
                true
            }
        });
        if removed == 0 {
            return;
        }
        if let Some(charge) = Arc::get_mut(&mut self.charge) {
            *charge.bytes.get_mut() -= removed;
            charge.total.fetch_sub(removed, Relaxed);
        } else {
            // A save still owns the old charge. Keep counting its packets until it completes.
            let bytes = self.charge.bytes.load(Relaxed) - removed;
            let total = self.charge.total.clone();
            total.fetch_add(bytes, Relaxed);
            self.charge = Arc::new(Charge {
                bytes: AtomicUsize::new(bytes),
                total,
            });
        }
    }
}

fn packet_bytes(packet: &Packet) -> usize {
    packet.data.len().saturating_add(size_of::<Packet>())
}

// A snapshot can retain the tail even after that GOP is evicted or spooled.
struct Charge {
    bytes: AtomicUsize,
    total: Arc<AtomicUsize>,
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.total.fetch_sub(*self.bytes.get_mut(), Relaxed);
    }
}

struct Disk {
    queue: Option<mpsc::SyncSender<(u64, Arc<Gop>)>>,
    remover: Option<mpsc::SyncSender<Arc<Gop>>>,
    writer: Option<JoinHandle<()>>,
    deleter: Option<JoinHandle<()>>,
    failed: Arc<AtomicBool>,
}

impl Disk {
    fn new(path: PathBuf) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        fs::create_dir(&path)?;
        let mut spool = Spool(path, None);
        spool.1 = Some(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open(spool.0.join(".owner"))?,
        );
        let spool = Arc::new(spool);
        let failed = Arc::new(AtomicBool::new(false));
        let writes_failed = failed.clone();
        let (queue, pending) = mpsc::sync_channel::<(u64, Arc<Gop>)>(4);
        let (remover, pending_deletes) = mpsc::sync_channel::<Arc<Gop>>(8);
        let deleter = thread::Builder::new()
            .name("nexory-replay-gc".into())
            .spawn(move || {
                for gop in pending_deletes {
                    drop(gop);
                }
            })?;
        let writer = thread::Builder::new()
            .name("nexory-replay-disk".into())
            .spawn(move || {
                for (serial, gop) in pending {
                    let packets = match &*gop.data.lock().unwrap_or_else(PoisonError::into_inner) {
                        Storage::Memory(packets) => packets.clone(),
                        Storage::Disk { .. } => continue,
                    };
                    let file = spool.0.join(format!("{serial:016x}.seg"));
                    match store_gop(&file, &packets.packets) {
                        Ok(()) => {
                            *gop.data.lock().unwrap_or_else(PoisonError::into_inner) =
                                Storage::Disk {
                                    file,
                                    _spool: spool.clone(),
                                }
                        }
                        Err(error) => {
                            let _ = fs::remove_file(&file);
                            if !writes_failed.swap(true, Relaxed) {
                                eprintln!("Replay segment kept in RAM: {error}");
                            }
                            continue;
                        }
                    }
                    writes_failed.store(false, Relaxed);
                }
            })?;
        Ok(Self {
            queue: Some(queue),
            remover: Some(remover),
            writer: Some(writer),
            deleter: Some(deleter),
            failed,
        })
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        self.queue.take();
        self.remover.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        if let Some(deleter) = self.deleter.take() {
            let _ = deleter.join();
        }
    }
}

fn store_gop(path: &Path, packets: &[Packet]) -> io::Result<()> {
    let mut writer = BufWriter::with_capacity(
        SPOOL_IO_BUFFER,
        OpenOptions::new().create_new(true).write(true).open(path)?,
    );
    packets
        .iter()
        .try_for_each(|packet| write_packet(&mut writer, packet))?;
    writer.flush()
}

impl Drop for Storage {
    fn drop(&mut self) {
        if let Self::Disk { file, .. } = self {
            let _ = fs::remove_file(file);
        }
    }
}

pub struct Snapshot {
    chunks: Vec<Arc<Gop>>,
    tail: MemoryGop,
    pub start: i64,
    pub end: i64,
    pub last_video_pts: i64,
    pub audio_start: i64,
    video_shifts: Vec<(i64, i64)>,
}

impl Replay {
    pub fn set_seconds(&mut self, seconds: u32) {
        self.retain = i64::from(seconds) * TICKS;
    }

    pub fn new(seconds: u32, disk: Option<PathBuf>) -> io::Result<Self> {
        let mut disk_limited_until = 0;
        let byte_budget = if disk.is_some() {
            DISK_RAM_BUDGET
        } else {
            RAM_BUDGET_MIB * 1024 * 1024
        };
        let disk = disk.and_then(|path| match Disk::new(path) {
            Ok(disk) => Some(disk),
            Err(error) => {
                eprintln!("Replay spool unavailable, using bounded RAM: {error}");
                disk_limited_until = i64::MAX;
                None
            }
        });
        let memory_bytes = Arc::new(AtomicUsize::new(0));
        Ok(Self {
            complete: VecDeque::new(),
            current: MemoryGop::new(&memory_bytes),
            disk,
            retain: i64::from(seconds) * TICKS,
            latest: 0,
            video_end: 0,
            last_video_pts: 0,
            gop_video_ticks: 0,
            video_gaps: Vec::new(),
            next_audio_trim: 0,
            audio_budget_floor: 0,
            serial: 0,
            disk_limited_until,
            memory_limited_until: 0,
            byte_budget,
            memory_bytes,
        })
    }

    pub fn reset(&mut self) {
        self.complete.clear();
        self.current = MemoryGop::new(&self.memory_bytes);
        self.latest = 0;
        self.video_end = 0;
        self.last_video_pts = 0;
        self.gop_video_ticks = 0;
        self.video_gaps.clear();
        self.next_audio_trim = 0;
        self.audio_budget_floor = 0;
        if self.disk_limited_until != i64::MAX {
            self.disk_limited_until = 0;
        }
        self.memory_limited_until = 0;
    }

    pub fn push(&mut self, packet: Packet) -> io::Result<()> {
        let is_video = packet.track == 0;
        let key = is_video && packet.key;
        let end = packet.pts.saturating_add(packet.duration);
        if key {
            self.gop_video_ticks = 0;
            if !self.current.packets.is_empty() {
                let start = self.current.packets[0].pts;
                let next_cap = self.current.packets.len().min(4096);
                let mut previous = std::mem::replace(
                    &mut self.current,
                    MemoryGop::with_capacity(&self.memory_bytes, next_cap),
                );
                if self.disk.is_none()
                    && previous.packets.capacity()
                        > previous.packets.len() + (previous.packets.len() / 4).max(32)
                {
                    previous.packets.shrink_to_fit();
                }
                let (min_pts, max_pts, tracks_mask) = previous.summary();
                let gop = Arc::new(Gop {
                    start,
                    min_pts,
                    max_pts,
                    tracks_mask,
                    video_end: self.video_end,
                    video_gaps: std::mem::take(&mut self.video_gaps),
                    data: Mutex::new(Storage::Memory(Arc::new(previous))),
                });
                if let Some(queue) = self.disk.as_ref().and_then(|disk| disk.queue.as_ref()) {
                    // A slow disk must not stall capture. The ring keeps the GOP in RAM.
                    if queue.try_send((self.serial, gop.clone())).is_err() {
                        self.disk_limited_until =
                            self.disk_limited_until.max(self.latest + TICKS * 3);
                    }
                    self.serial += 1;
                }
                self.complete.push_back(gop);
            }
        }
        if is_video {
            let elapsed = if key {
                0
            } else {
                packet
                    .pts
                    .saturating_sub(self.last_video_pts)
                    .clamp(0, TICKS / 10)
            };
            self.last_video_pts = self.last_video_pts.max(packet.pts);
            self.gop_video_ticks = self
                .gop_video_ticks
                .saturating_add(packet.duration.max(elapsed));
            // Count actual encoded video so static frames do not look like a broken encoder.
            if self.gop_video_ticks > 10 * TICKS {
                self.current = MemoryGop::new(&self.memory_bytes);
                self.video_gaps.clear();
                return Err(io::Error::other(
                    "Hardware encoder stopped producing keyframes",
                ));
            }
        }
        if !self.current.packets.is_empty() || key {
            let cutoff = self.latest.max(end) - self.retain;
            // A static window can leave a GOP open indefinitely. Retain its video and
            // prune expired audio in batches so capture does not scan the GOP per packet.
            if cutoff >= self.next_audio_trim
                && self
                    .current
                    .packets
                    .first()
                    .is_some_and(|first| first.pts < cutoff)
            {
                self.current.trim_audio_before(cutoff);
                self.next_audio_trim = cutoff.saturating_add(TICKS);
            }
            let bytes = packet_bytes(&packet);
            while self.memory_bytes.load(Relaxed).saturating_add(bytes) > self.byte_budget {
                self.memory_limited_until = self.latest.saturating_add(self.retain);
                if let Some(evicted) = self.complete.pop_front() {
                    self.retire_gop(evicted);
                } else {
                    let stalled =
                        end > self.video_end.saturating_add(TICKS) || !self.video_gaps.is_empty();
                    if stalled && !key {
                        if self.make_room_for_static_audio(bytes) {
                            break;
                        }
                        if !is_video {
                            return Ok(());
                        }
                    }
                    self.current = MemoryGop::new(&self.memory_bytes);
                    self.video_gaps.clear();
                    if !key
                        || self.memory_bytes.load(Relaxed).saturating_add(bytes) > self.byte_budget
                    {
                        return Ok(());
                    }
                    break;
                }
            }
            if is_video {
                if !key && packet.pts > self.video_end.saturating_add(TICKS) {
                    self.video_gaps.push((self.video_end, packet.pts));
                }
                self.video_end = self.video_end.max(end);
            }
            self.latest = self.latest.max(end);
            self.current.push(packet, bytes);
        }
        let cutoff = self.latest - self.retain;
        while self.complete.front().is_some()
            && self
                .complete
                .get(1)
                .map(|gop| gop.start)
                .or_else(|| self.current.packets.first().map(|packet| packet.pts))
                .is_some_and(|next| next <= cutoff)
        {
            if let Some(evicted) = self.complete.pop_front() {
                self.retire_gop(evicted);
            }
        }
        Ok(())
    }

    fn retire_gop(&self, gop: Arc<Gop>) {
        if Arc::strong_count(&gop) == 1
            && let Some(remover) = self.disk.as_ref().and_then(|disk| disk.remover.as_ref())
            && matches!(
                *gop.data.lock().unwrap_or_else(PoisonError::into_inner),
                Storage::Disk { .. }
            )
        {
            let _ = remover.try_send(gop);
        }
    }

    fn make_room_for_static_audio(&mut self, bytes: usize) -> bool {
        if Arc::get_mut(&mut self.current.charge).is_none() {
            return false;
        }
        let needed = self
            .memory_bytes
            .load(Relaxed)
            .saturating_add(bytes)
            .saturating_sub(self.byte_budget);
        let target = needed.saturating_add(self.byte_budget / 64);
        let mut freed = 0usize;
        let mut cutoff = None;
        for packet in self
            .current
            .packets
            .iter()
            .filter(|packet| packet.track != 0)
        {
            freed = freed.saturating_add(packet_bytes(packet));
            if freed >= needed {
                cutoff = Some(packet.pts.saturating_add(packet.duration));
            }
            if freed >= target {
                break;
            }
        }
        if let Some(cutoff) = cutoff {
            // shortcut: shorten an exceptionally large open GOP at the byte cap; spool
            // audio independently if full configured history is needed without keyframes.
            self.current.trim_audio_before(cutoff);
            self.audio_budget_floor = self.audio_budget_floor.max(cutoff);
        }
        self.memory_bytes.load(Relaxed).saturating_add(bytes) <= self.byte_budget
    }

    pub fn disk_degraded(&self) -> bool {
        self.disk_limited_until > self.latest
            || self
                .disk
                .as_ref()
                .is_some_and(|disk| disk.failed.load(Relaxed) || self.memory_limited())
    }

    pub fn memory_limited(&self) -> bool {
        self.memory_limited_until > self.latest
    }

    pub fn buffered_seconds(&self) -> u32 {
        self.current.packets.first().map_or(0, |first| {
            let start = self.complete.front().map_or(first.pts, |gop| gop.start);
            ((self.latest - start.max(self.audio_budget_floor))
                .max(0)
                .min(self.retain)
                / TICKS) as u32
        })
    }

    pub fn snapshot(&self, seconds: u32) -> Option<Snapshot> {
        let first = self.current.packets.first()?;
        let cutoff = (self.latest - i64::from(seconds) * TICKS).max(self.audio_budget_floor);
        let chunks: Vec<_> = if first.pts <= cutoff {
            Vec::new()
        } else {
            let index = self
                .complete
                .iter()
                .rposition(|gop| gop.start <= cutoff)
                .unwrap_or(0);
            self.complete.iter().skip(index).cloned().collect()
        };
        let (start, video_end, gaps) = chunks.first().map_or(
            (first.pts, self.video_end, self.video_gaps.as_slice()),
            |gop| (gop.start, gop.video_end, gop.video_gaps.as_slice()),
        );
        let mut audio_start = start;
        let mut video_shifts = Vec::new();
        // Keep the first keyframe and collapse stale gaps in the decode preroll.
        for (before, resume) in gaps.iter().copied().chain([(video_end, cutoff)]) {
            let resume = resume.min(cutoff);
            if resume - before > TICKS {
                video_shifts.push((before, resume - before));
                audio_start = resume;
            }
        }
        let preroll_shift = video_shifts.iter().map(|&(_, shift)| shift).sum::<i64>();
        Some(Snapshot {
            chunks,
            tail: self.current.clone(),
            start: start + preroll_shift,
            end: self.latest,
            last_video_pts: self.last_video_pts,
            audio_start,
            video_shifts,
        })
    }
}

/// Borrowed view of a buffered or spooled packet, avoiding per-packet heap allocations during clip save.
pub struct PacketRef<'a> {
    pub track: u8,
    pub pts: i64,
    pub dts: Option<i64>,
    pub duration: i64,
    pub key: bool,
    pub data: &'a [u8],
}

impl Snapshot {
    pub fn video_shift_at(&self, pts: i64) -> i64 {
        self.video_shifts
            .iter()
            .filter_map(|&(before, shift)| (pts < before).then_some(shift))
            .sum()
    }

    /// Computes which track IDs have at least one non-empty packet inside the clip range
    /// without reading interior disk segments when GOP summaries already cover them.
    pub fn present_tracks(&self) -> io::Result<[bool; 256]> {
        let mut present = [false; 256];
        let audio_floor = self.audio_start.max(self.start);
        // Check the in-memory tail first so tracks present in the tail don't force boundary disk scans.
        for packet in &self.tail.packets {
            if !packet.data.is_empty()
                && (packet.track == 0 || (audio_floor..self.end).contains(&packet.pts))
            {
                present[usize::from(packet.track)] = true;
            }
        }
        // First pass: merge all GOPs whose entire PTS range lies inside [audio_floor, end).
        let mut boundary_gops = Vec::new();
        for gop in &self.chunks {
            if gop.tracks_mask[0] & 1 != 0 {
                present[0] = true;
            }
            if gop.min_pts >= audio_floor && gop.max_pts < self.end {
                for (word_idx, &word) in gop.tracks_mask.iter().enumerate() {
                    let mut bits = word;
                    while bits != 0 {
                        let bit = bits.trailing_zeros() as usize;
                        present[word_idx * 64 + bit] = true;
                        bits &= bits - 1;
                    }
                }
            } else {
                boundary_gops.push(gop);
            }
        }
        // Second pass: only inspect boundary GOPs that actually contain an unseen track bit.
        let mut scratch = Vec::new();
        for gop in boundary_gops {
            let has_unseen = gop.tracks_mask.iter().enumerate().any(|(word_idx, &word)| {
                let mut bits = word;
                while bits != 0 {
                    let bit = bits.trailing_zeros() as usize;
                    if !present[word_idx * 64 + bit] {
                        return true;
                    }
                    bits &= bits - 1;
                }
                false
            });
            if !has_unseen {
                continue;
            }
            let data = gop.data.lock().unwrap_or_else(PoisonError::into_inner);
            match &*data {
                Storage::Memory(packets) => {
                    let packets = packets.clone();
                    drop(data);
                    for packet in &packets.packets {
                        if !packet.data.is_empty()
                            && (packet.track == 0 || (audio_floor..self.end).contains(&packet.pts))
                        {
                            present[usize::from(packet.track)] = true;
                        }
                    }
                }
                Storage::Disk { file, .. } => {
                    let file = file.clone();
                    drop(data);
                    let mut reader = BufReader::with_capacity(SPOOL_IO_BUFFER, File::open(file)?);
                    while let Some(packet) = read_packet_into(&mut reader, &mut scratch)? {
                        if !packet.data.is_empty()
                            && (packet.track == 0 || (audio_floor..self.end).contains(&packet.pts))
                        {
                            present[usize::from(packet.track)] = true;
                        }
                    }
                }
            }
        }
        Ok(present)
    }

    pub fn visit_borrowed<E: From<io::Error>>(
        &self,
        mut visit: impl FnMut(PacketRef<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut scratch = Vec::new();
        for gop in &self.chunks {
            let data = gop.data.lock().unwrap_or_else(PoisonError::into_inner);
            match &*data {
                Storage::Memory(packets) => {
                    let packets = packets.clone();
                    drop(data);
                    for packet in &packets.packets {
                        visit(PacketRef {
                            track: packet.track,
                            pts: packet.pts,
                            dts: packet.dts,
                            duration: packet.duration,
                            key: packet.key,
                            data: &packet.data,
                        })?;
                    }
                }
                Storage::Disk { file, .. } => {
                    let file = file.clone();
                    drop(data);
                    let mut reader = BufReader::with_capacity(SPOOL_IO_BUFFER, File::open(file)?);
                    while let Some(packet) = read_packet_into(&mut reader, &mut scratch)? {
                        visit(packet)?;
                    }
                }
            }
        }
        for packet in &self.tail.packets {
            visit(PacketRef {
                track: packet.track,
                pts: packet.pts,
                dts: packet.dts,
                duration: packet.duration,
                key: packet.key,
                data: &packet.data,
            })?;
        }
        Ok(())
    }
}

fn write_packet(writer: &mut impl Write, packet: &Packet) -> io::Result<()> {
    let length = u32::try_from(packet.data.len()).map_err(io::Error::other)?;
    let mut header = [0u8; 30];
    header[0] = packet.track;
    header[1] = u8::from(packet.key);
    header[2..10].copy_from_slice(&packet.pts.to_le_bytes());
    header[10..18].copy_from_slice(&packet.dts.unwrap_or(i64::MIN).to_le_bytes());
    header[18..26].copy_from_slice(&packet.duration.to_le_bytes());
    header[26..30].copy_from_slice(&length.to_le_bytes());
    writer.write_all(&header)?;
    writer.write_all(&packet.data)
}

fn read_packet_into<'a>(
    reader: &mut impl BufRead,
    scratch: &'a mut Vec<u8>,
) -> io::Result<Option<PacketRef<'a>>> {
    if reader.fill_buf()?.is_empty() {
        return Ok(None);
    }
    let mut header = [0; 30];
    reader.read_exact(&mut header)?;
    let time = |offset: usize| i64::from_le_bytes(std::array::from_fn(|i| header[offset + i]));
    let length = u32::from_le_bytes(std::array::from_fn(|i| header[26 + i])) as usize;
    if length > 64 * 1024 * 1024 {
        return Err(io::Error::other("Invalid replay segment packet length"));
    }
    scratch.resize(length, 0);
    reader.read_exact(scratch)?;
    let dts = time(10);
    Ok(Some(PacketRef {
        track: header[0],
        key: header[1] != 0,
        pts: time(2),
        dts: (dts != i64::MIN).then_some(dts),
        duration: time(18),
        data: scratch.as_slice(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_budget_counts_pinned_history_even_after_a_format_reset() {
        let packet = |second| Packet {
            track: 0,
            pts: second * TICKS,
            dts: None,
            duration: TICKS,
            key: true,
            data: Arc::from([0; 512]),
        };
        let mut replay = Replay::new(600, None).unwrap();
        let packet_bytes = 512 + size_of::<Packet>();
        replay.byte_budget = 3 * packet_bytes;
        replay.push(packet(0)).unwrap();
        replay.push(packet(1)).unwrap();
        let snapshot = replay.snapshot(600).unwrap();
        replay.reset();
        assert_eq!(replay.memory_bytes.load(Relaxed), 2 * packet_bytes);
        for second in 2..30 {
            replay.push(packet(second)).unwrap();
            assert!(replay.memory_bytes.load(Relaxed) <= replay.byte_budget);
        }
        assert_eq!(replay.buffered_seconds(), 1);
        assert!(replay.memory_limited());
        assert!(!replay.disk_degraded());
        let mut saved = Vec::new();
        snapshot
            .visit_borrowed::<io::Error>(|packet| {
                saved.push(packet.pts);
                Ok(())
            })
            .unwrap();
        assert_eq!(saved, [0, TICKS]);
        drop(snapshot);
        assert_eq!(replay.memory_bytes.load(Relaxed), packet_bytes);
    }

    #[test]
    fn fallback_stays_within_a_byte_budget_when_disk_queue_is_full() {
        let path = std::env::temp_dir().join(format!("nexory-fallback-{}", std::process::id()));
        let mut buffer = Replay::new(20, Some(path.clone())).unwrap();
        let (blocked, _pending) = mpsc::sync_channel(0);
        buffer.disk.as_mut().unwrap().queue = Some(blocked);
        buffer.byte_budget = 4 * (300 + size_of::<Packet>());
        for n in 0..10 {
            buffer
                .push(Packet {
                    track: 0,
                    pts: n * TICKS,
                    dts: None,
                    duration: TICKS,
                    key: true,
                    data: Arc::from([0; 300]),
                })
                .unwrap();
        }
        assert!(buffer.disk_degraded());
        assert_eq!(buffer.buffered_seconds(), 4);
        drop(buffer);
        assert!(!path.exists());
    }

    #[test]
    fn unusable_spool_falls_back_and_cleanup_leaves_live_spools_alone() {
        let root =
            std::env::temp_dir().join(format!("nexory-spool-cleanup-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let live_path = root.join("session-123-0.replay");
        let orphan = root.join("session-123-1.replay");
        fs::create_dir(&orphan).unwrap();
        fs::write(orphan.join(".owner"), []).unwrap();
        fs::write(orphan.join("0000000000000000.seg"), []).unwrap();
        let live = Replay::new(15, Some(live_path.clone())).unwrap();
        let mut fallback = Replay::new(15, Some(live_path.clone())).unwrap();
        assert!(fallback.disk_degraded());
        fallback
            .push(Packet {
                track: 0,
                pts: 0,
                dts: None,
                duration: TICKS,
                key: true,
                data: Arc::from([1]),
            })
            .unwrap();
        assert_eq!(fallback.buffered_seconds(), 1);
        clean_abandoned_spools(&root);
        assert!(!orphan.exists());
        assert!(live_path.exists());
        drop(live);
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn replay_keeps_audio_after_static_video_and_when_frames_resume() {
        let directory =
            std::env::temp_dir().join(format!("nexory-static-replay-{}", std::process::id()));
        let packet = |track, pts, key| Packet {
            track,
            pts: pts * TICKS,
            dts: None,
            duration: TICKS,
            key,
            data: Arc::from([track]),
        };
        for disk in [None, Some(directory.clone())] {
            let mut replay = Replay::new(15, disk).unwrap();
            replay.push(packet(0, 0, true)).unwrap();
            replay.push(packet(0, 1, false)).unwrap();
            for second in 2..60 {
                replay.push(packet(1, second, true)).unwrap();
            }
            let clip = replay.snapshot(15).unwrap();
            assert_eq!(clip.end, 60 * TICKS);
            assert_eq!(clip.start, 43 * TICKS);
            assert_eq!(clip.audio_start, 45 * TICKS);
            assert_eq!(clip.video_shift_at(0), 43 * TICKS);
            assert_eq!(clip.last_video_pts, TICKS);
            assert!(replay.current.packets.len() <= 18);
            replay.push(packet(0, 60, false)).unwrap();
            replay.push(packet(0, 61, true)).unwrap();
            let resumed = replay.snapshot(15).unwrap();
            assert_eq!(resumed.end, 62 * TICKS);
            assert_eq!(resumed.last_video_pts, 61 * TICKS);
            assert_eq!(resumed.audio_start, 47 * TICKS);
            assert_eq!(resumed.video_shift_at(0), 45 * TICKS);
            for (snapshot, expected) in [(clip, 45..60), (resumed, 46..60)] {
                let mut audio_pts = Vec::new();
                snapshot
                    .visit_borrowed::<io::Error>(|packet| {
                        if packet.track == 1 {
                            audio_pts.push(packet.pts / TICKS);
                        }
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(audio_pts, expected.collect::<Vec<_>>());
            }
        }
        assert!(!directory.exists());
    }

    #[test]
    fn missing_keyframe_watchdog_counts_video_discarded_at_ram_cap() {
        let mut replay = Replay::new(60, None).unwrap();
        let packet = |frame| Packet {
            track: 0,
            pts: frame * (TICKS / 10),
            dts: None,
            duration: TICKS / 10,
            key: frame == 0,
            data: Arc::from([0; 10]),
        };
        replay.byte_budget = packet_bytes(&packet(0));
        replay.push(packet(0)).unwrap();
        for frame in 1..100 {
            replay.push(packet(frame)).unwrap();
        }
        assert!(replay.current.packets.is_empty());
        assert_eq!(replay.last_video_pts, 99 * (TICKS / 10));
        assert_eq!(
            replay.push(packet(100)).unwrap_err().to_string(),
            "Hardware encoder stopped producing keyframes"
        );
    }

    #[test]
    fn long_stall_can_stay_live_at_disk_ram_cap() {
        let directory =
            std::env::temp_dir().join(format!("nexory-replay-cap-{}", std::process::id()));
        let mut replay = Replay::new(60, Some(directory.clone())).unwrap();
        replay.byte_budget = 8 * (10 + size_of::<Packet>());
        let packet = |track, pts| Packet {
            track,
            pts: pts * TICKS,
            dts: None,
            duration: TICKS,
            key: true,
            data: Arc::from([track; 10]),
        };
        replay.push(packet(0, 0)).unwrap();
        for second in 1..60 {
            replay.push(packet(1, second)).unwrap();
            assert!(replay.memory_bytes.load(Relaxed) <= replay.byte_budget);
        }
        assert!(replay.memory_limited());
        let snapshot = replay.snapshot(15).unwrap();
        assert_eq!(snapshot.end, 60 * TICKS);
        assert!(snapshot.audio_start >= 53 * TICKS);
        assert_eq!(snapshot.last_video_pts, 0);
        drop(snapshot);

        for second in 60..62 {
            let mut frame = packet(0, second);
            frame.key = false;
            replay.push(frame).unwrap();
            assert!(replay.memory_bytes.load(Relaxed) <= replay.byte_budget);
        }
        let resumed = replay.snapshot(15).unwrap();
        assert_eq!(resumed.end, 62 * TICKS);
        assert_eq!(resumed.last_video_pts, 61 * TICKS);
        drop(resumed);
        drop(replay);
        assert!(!directory.exists());
    }

    #[test]
    fn replay_removes_two_stale_video_gaps_from_preroll() {
        let mut replay = Replay::new(15, None).unwrap();
        let packet = |track, pts, key| Packet {
            track,
            pts: pts * TICKS,
            dts: None,
            duration: TICKS,
            key,
            data: Arc::from([track]),
        };
        replay.push(packet(0, 0, true)).unwrap();
        for second in 1..120 {
            if second == 60 {
                replay.push(packet(0, second, false)).unwrap();
            }
            replay.push(packet(1, second, true)).unwrap();
        }
        let snapshot = replay.snapshot(15).unwrap();
        assert_eq!(snapshot.start, 103 * TICKS);
        assert_eq!(snapshot.audio_start, 105 * TICKS);
        assert_eq!(snapshot.video_shift_at(0), 103 * TICKS);
        assert_eq!(snapshot.video_shift_at(60 * TICKS), 44 * TICKS);
        assert_eq!(snapshot.end, 120 * TICKS);
    }

    #[test]
    fn replay_starts_at_previous_keyframe_and_keeps_disk_snapshot_alive() {
        let directory =
            std::env::temp_dir().join(format!("nexory-buffer-test-{}", std::process::id()));
        for disk in [None, Some(directory.clone())] {
            let mut buffer = Replay::new(4, disk).unwrap();
            assert_eq!(buffer.buffered_seconds(), 0);
            for second in 0..10 {
                buffer
                    .push(Packet {
                        track: 0,
                        pts: second * TICKS,
                        dts: None,
                        duration: TICKS,
                        key: second % 2 == 0,
                        data: Arc::from([second as u8]),
                    })
                    .unwrap();
                assert_eq!(buffer.buffered_seconds(), (second as u32 + 1).min(4));
            }
            let clip = buffer.snapshot(3).unwrap();
            assert_eq!(clip.start, 6 * TICKS);
            drop(buffer);
            let mut values = Vec::new();
            clip.visit_borrowed::<io::Error>(|packet| {
                values.push(packet.data[0]);
                Ok(())
            })
            .unwrap();
            assert_eq!(values, [6, 7, 8, 9]);
        }
        assert!(!directory.exists());
    }

    const SOAK_MINUTES: i64 = 60;
    const FPS: i64 = 30;
    const AAC_FRAME: i64 = 1024 * TICKS / 48_000;

    /// Streams 60 simulated minutes of 30 fps video with a 2 s GOP, interleaved with three
    /// ~47 packet/s AAC tracks (1 Combined Mix, 2 Game Audio, 3 Microphone), asserting the RAM
    /// budget after every push. `[key, delta, audio]` sets payload sizes. `every_gop` runs after
    /// each keyframe and once at the end, with the simulated second.
    fn soak(replay: &mut Replay, sizes: [usize; 3], mut every_gop: impl FnMut(&mut Replay, i64)) {
        let [key, delta, audio] = sizes.map(|bytes| Arc::<[u8]>::from(vec![0xA5; bytes]));
        let mut next_audio = 0;
        for frame in 0..SOAK_MINUTES * 60 * FPS {
            let is_key = frame % (2 * FPS) == 0;
            replay
                .push(Packet {
                    track: 0,
                    pts: frame * TICKS / FPS,
                    dts: None,
                    duration: TICKS / FPS,
                    key: is_key,
                    data: if is_key { key.clone() } else { delta.clone() },
                })
                .unwrap();
            if is_key {
                every_gop(replay, frame / FPS);
            }
            while next_audio * AAC_FRAME < (frame + 1) * TICKS / FPS {
                for track in 1..=3 {
                    replay
                        .push(Packet {
                            track,
                            pts: next_audio * AAC_FRAME,
                            dts: None,
                            duration: AAC_FRAME,
                            key: true,
                            data: audio.clone(),
                        })
                        .unwrap();
                }
                next_audio += 1;
            }
            assert!(replay.memory_bytes.load(Relaxed) <= replay.byte_budget);
        }
        every_gop(replay, SOAK_MINUTES * 60);
    }

    /// Checks a snapshot opens on a keyframe with per-track monotonic time and intact payloads.
    /// Returns (video packets, audio packets, retained bytes).
    fn verify_soak_snapshot(snapshot: &Snapshot, sizes: [usize; 3]) -> (usize, usize, usize) {
        let mut last = [i64::MIN; 4];
        let (mut video, mut audio, mut bytes) = (0, 0, 0);
        snapshot
            .visit_borrowed::<io::Error>(|packet| {
                if video + audio == 0 {
                    assert!(
                        packet.track == 0 && packet.key,
                        "snapshot must open on a keyframe"
                    );
                }
                let track = usize::from(packet.track);
                assert!(packet.pts >= last[track], "track {track} went backwards");
                last[track] = packet.pts;
                let expected = match (packet.track, packet.key) {
                    (0, true) => sizes[0],
                    (0, false) => sizes[1],
                    _ => sizes[2],
                };
                assert_eq!(packet.data.len(), expected);
                if packet.track == 0 {
                    video += 1;
                } else {
                    audio += 1;
                }
                bytes += packet.data.len() + size_of::<Packet>();
                Ok(())
            })
            .unwrap();
        (video, audio, bytes)
    }

    #[test]
    fn soak_sixty_minutes_ram_replay_bounded_memory_and_monotonic_snapshots() {
        const SIZES: [usize; 3] = [4096, 2048, 256];
        let handles = nexory_encode::test_support::process_handle_count();
        let started = std::time::Instant::now();
        let mut replay = Replay::new(600, None).unwrap();
        // ~6 MiB holds under a minute of this stream, so the cap, not retention, evicts.
        replay.byte_budget = 6 * 1024 * 1024;
        let gop_bytes = (SIZES[0] + (2 * FPS as usize - 1) * SIZES[1] + 3 * 94 * SIZES[2])
            + (2 * FPS as usize + 3 * 94) * size_of::<Packet>();
        let mut checks = 0;
        soak(&mut replay, SIZES, |replay, second| {
            if second == 0 || second % 300 != 0 {
                return;
            }
            let snapshot = replay.snapshot(600).unwrap();
            let (video, audio, bytes) = verify_soak_snapshot(&snapshot, SIZES);
            assert!(video >= 20 * FPS as usize && audio > 0);
            assert!(
                bytes <= replay.byte_budget + gop_bytes,
                "{bytes} retained bytes"
            );
            assert!(replay.memory_limited());
            assert!(replay.buffered_seconds() < 120);
            assert!(snapshot.start >= (second - 120) * TICKS);
            checks += 1;
        });
        assert_eq!(checks, 12);
        drop(replay);
        let after = nexory_encode::test_support::process_handle_count();
        println!(
            "60 min RAM soak: {:?}, handles {handles} -> {after}",
            started.elapsed()
        );
        assert!(after <= handles + 8, "handles grew {handles} -> {after}");
    }

    #[test]
    fn soak_sixty_minutes_disk_spool_bounded_segments_and_no_handle_leak() {
        const SIZES: [usize; 3] = [1024, 256, 64];
        let handles = nexory_encode::test_support::process_handle_count();
        let started = std::time::Instant::now();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory =
            std::env::temp_dir().join(format!("nexory-soak-spool-{}-{nanos}", std::process::id()));
        let mut replay = Replay::new(60, Some(directory.clone())).unwrap();
        let (mut max_segments, mut seen) = (0, std::collections::HashSet::new());
        soak(&mut replay, SIZES, |replay, second| {
            // Accelerated time outruns the spool writer. Let it catch up so every GOP rotates
            // through disk instead of staying in RAM.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            if let Some(gop) = replay.complete.back() {
                while !matches!(*gop.data.lock().unwrap(), Storage::Disk { .. }) {
                    assert!(std::time::Instant::now() < deadline, "spool writer stalled");
                    thread::yield_now();
                }
            }
            if second % 60 != 0 {
                return;
            }
            let segments: Vec<_> = fs::read_dir(&directory)
                .unwrap()
                .flatten()
                .map(|entry| entry.file_name())
                .filter(|name| name.to_string_lossy().ends_with(".seg"))
                .collect();
            // 31 retained GOPs, 4 queued for the writer and 1 in flight.
            assert!(segments.len() <= 40, "{} live segments", segments.len());
            max_segments = max_segments.max(segments.len());
            seen.extend(segments);
            if second > 0 && second % 300 == 0 {
                let snapshot = replay.snapshot(60).unwrap();
                let (video, audio, _) = verify_soak_snapshot(&snapshot, SIZES);
                assert!(video >= 60 * FPS as usize, "{video} video packets");
                assert!(audio >= 3 * 46 * 60, "{audio} audio packets");
            }
        });
        assert_eq!(replay.serial, 1799);
        assert!(!replay.disk_degraded());
        // Far more segments rotated through the spool than were ever alive at once.
        assert!(
            seen.len() > 1000,
            "only {} segments were spooled",
            seen.len()
        );
        drop(replay);
        assert!(!directory.exists());
        let after = nexory_encode::test_support::process_handle_count();
        println!(
            "60 min disk soak: {:?}, {} segments spooled, at most {max_segments} live, handles {handles} -> {after}",
            started.elapsed(),
            seen.len()
        );
        assert!(after <= handles + 8, "handles grew {handles} -> {after}");
    }
}
