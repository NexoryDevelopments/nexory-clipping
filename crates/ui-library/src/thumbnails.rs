//! Card thumbnails: decoded off the foreground thread into a frame-safe bounded LRU cache.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::{App, AppContext as _, Context, RenderImage, Window};
use nexory_ui_shared::decode_media_image;

/// Maximum off-screen + on-screen cached thumbnails. Large enough for 4K/ultrawide grids
/// without evicting visible cards, while keeping RAM and GPU atlas usage tightly bounded.
const CAPACITY: usize = 192;
/// Bounds concurrent background thumbnail decodes so fast scrolling never saturates disk or CPU.
const MAX_CONCURRENT_DECODES: usize = 6;
/// Coalesces rapid decode completions into a single UI repaint per ~24ms while scrolling.
const NOTIFY_BATCH: Duration = Duration::from_millis(24);
/// Retries transient thumbnail open/decode failures (e.g., during a library scan or file lock).
const MAX_MISSING_ATTEMPTS: u8 = 3;
const MISSING_RETRY_COOLDOWN: Duration = Duration::from_secs(2);
/// Maximum decoded thumbnail dimensions; prevents full-res 1440p/4K screenshots from consuming
/// 15–33 MB each in RAM and the GPU sprite atlas.
const MAX_THUMB_WIDTH: u32 = 480;
const MAX_THUMB_HEIGHT: u32 = 270;

/// `(file, media generation, mtime)`: a changed file or library folder is a new thumbnail.
type Key = (String, u64, u64);

enum Slot {
    Queued { attempts: u8 },
    Loading,
    Ready(Arc<RenderImage>),
    Missing { attempts: u8, retry_after: Instant },
}

struct SlotEntry {
    generation: u64,
    mtime: u64,
    slot: Slot,
    last_frame: u64,
    last_seq: u64,
}

/// Thumbnails for one view, with frame-safe LRU eviction and coalesced UI notifications.
pub struct Thumbnails {
    /// Keyed by library filename so cache hits probe with `&str` and do zero heap allocations.
    slots: HashMap<String, SlotEntry>,
    pending: VecDeque<Key>,
    in_flight: usize,
    generation: u64,
    frame: u64,
    seq: u64,
    notify_scheduled: bool,
    /// Monotonic token incremented on `clear()` or generation change to cancel in-flight decodes.
    epoch: Arc<AtomicU64>,
}

impl Default for Thumbnails {
    fn default() -> Self {
        Self {
            slots: HashMap::with_capacity(CAPACITY),
            pending: VecDeque::new(),
            in_flight: 0,
            generation: 0,
            frame: 1,
            seq: 0,
            notify_scheduled: false,
            epoch: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl Thumbnails {
    /// Marks the start of a render pass so cards rendered in the current or previous frame are
    /// never evicted from the GPU atlas mid-paint.
    pub fn begin_frame(&mut self) {
        self.frame = self.frame.wrapping_add(1).max(1);
    }

    /// The decoded thumbnail, or `None` while it loads or when it is unavailable. A miss queues
    /// a bounded background decode; off-screen evicted cards are skipped before reading disk.
    pub fn get<V: 'static>(
        &mut self,
        file: &str,
        generation: u64,
        mtime: u64,
        store: fn(&mut V) -> &mut Thumbnails,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Option<Arc<RenderImage>> {
        if generation != self.generation {
            // The library folder changed: every cached thumbnail is stale.
            self.generation = generation;
            self.clear(window, cx);
        }
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let frame = self.frame;

        if let Some(entry) = self.slots.get_mut(file) {
            if entry.generation == generation && entry.mtime == mtime {
                entry.last_frame = frame;
                entry.last_seq = seq;
                match &entry.slot {
                    Slot::Ready(image) => return Some(image.clone()),
                    Slot::Queued { .. } | Slot::Loading => {
                        self.pump(store, cx);
                        return None;
                    }
                    Slot::Missing {
                        attempts,
                        retry_after,
                    } => {
                        if *attempts < MAX_MISSING_ATTEMPTS && Instant::now() >= *retry_after {
                            entry.slot = Slot::Queued {
                                attempts: *attempts,
                            };
                            self.enqueue((file.to_owned(), generation, mtime));
                            self.pump(store, cx);
                        }
                        return None;
                    }
                }
            }
            if let Some(stale) = self.slots.remove(file) {
                release(stale.slot, window, cx);
            }
        }

        self.evict_excess(CAPACITY.saturating_sub(1), window, cx);
        let owned = file.to_owned();
        self.slots.insert(
            owned.clone(),
            SlotEntry {
                generation,
                mtime,
                slot: Slot::Queued { attempts: 0 },
                last_frame: frame,
                last_seq: seq,
            },
        );
        self.enqueue((owned, generation, mtime));
        self.pump(store, cx);
        None
    }

    fn enqueue(&mut self, key: Key) {
        if self.pending.len() >= CAPACITY * 2 {
            let slots = &self.slots;
            self.pending.retain(|(file, generation, mtime)| {
                slots.get(file).is_some_and(|entry| {
                    entry.generation == *generation
                        && entry.mtime == *mtime
                        && matches!(entry.slot, Slot::Queued { .. })
                })
            });
        }
        self.pending.push_back(key);
    }

    /// Evicts the least-recently-used off-screen entries until `self.slots.len() <= target`.
    /// Entries used in the current or previous frame and active decodes are never evicted.
    fn evict_excess(&mut self, target: usize, window: &mut Window, cx: &mut App) {
        while self.slots.len() > target {
            let Some(victim) = self.select_eviction_victim() else {
                break;
            };
            if let Some(removed) = self.slots.remove(&victim) {
                release(removed.slot, window, cx);
            }
        }
    }

    fn select_eviction_victim(&self) -> Option<String> {
        let frame = self.frame;
        self.slots
            .iter()
            .filter(|(_, entry)| {
                entry.last_frame.saturating_add(1) < frame && !matches!(entry.slot, Slot::Loading)
            })
            .min_by_key(|(_, entry)| entry.last_seq)
            .map(|(file, _)| file.clone())
    }

    /// Pops the next queued key, prioritizing cards visible in the current render frame.
    fn pop_next_queued(&mut self) -> Option<(Key, u8)> {
        let frame = self.frame;
        // First scan for a queued card touched in the current frame (most recent first).
        if let Some(pos) = self.pending.iter().rposition(|(file, generation, mtime)| {
            self.slots.get(file).is_some_and(|entry| {
                entry.generation == *generation
                    && entry.mtime == *mtime
                    && entry.last_frame == frame
                    && matches!(entry.slot, Slot::Queued { .. })
            })
        }) {
            let key = self.pending.remove(pos)?;
            let entry = self.slots.get_mut(&key.0)?;
            if let Slot::Queued { attempts } = entry.slot {
                entry.slot = Slot::Loading;
                return Some((key, attempts));
            }
        }
        // Fall back to the most recent still-queued key from an earlier frame.
        while let Some(key) = self.pending.pop_back() {
            if let Some(entry) = self.slots.get_mut(&key.0)
                && entry.generation == key.1
                && entry.mtime == key.2
                && let Slot::Queued { attempts } = entry.slot
            {
                entry.slot = Slot::Loading;
                return Some((key, attempts));
            }
        }
        None
    }

    fn schedule_notify<V: 'static>(
        &mut self,
        store: fn(&mut V) -> &mut Thumbnails,
        expected_epoch: u64,
        cx: &mut Context<V>,
    ) {
        if self.in_flight == 0 {
            self.notify_scheduled = false;
            cx.notify();
            return;
        }
        if self.notify_scheduled {
            return;
        }
        self.notify_scheduled = true;
        let epoch = Arc::clone(&self.epoch);
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(NOTIFY_BATCH).await;
            let _ = view.update(cx, |view, cx| {
                let cache = store(view);
                if epoch.load(Ordering::Acquire) == expected_epoch && cache.notify_scheduled {
                    cache.notify_scheduled = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn pump<V: 'static>(&mut self, store: fn(&mut V) -> &mut Thumbnails, cx: &mut Context<V>) {
        while self.in_flight < MAX_CONCURRENT_DECODES {
            let Some((key, attempts)) = self.pop_next_queued() else {
                break;
            };
            self.in_flight += 1;
            let service = cx.global::<nexory_ui_shared::NexoryService>().0.clone();
            let (file, generation) = (key.0.clone(), key.1);
            let epoch = Arc::clone(&self.epoch);
            let expected_epoch = epoch.load(Ordering::Acquire);
            let decode = cx.background_spawn(async move {
                if epoch.load(Ordering::Acquire) != expected_epoch {
                    return None;
                }
                decode_media_image(
                    &service,
                    generation,
                    &file,
                    true,
                    (MAX_THUMB_WIDTH, MAX_THUMB_HEIGHT),
                )
            });
            cx.spawn(async move |view, cx| {
                let image = decode.await;
                let _ = view.update(cx, |view, cx| {
                    let cache = store(view);
                    if cache.epoch.load(Ordering::Acquire) != expected_epoch {
                        return;
                    }
                    cache.in_flight = cache.in_flight.saturating_sub(1);
                    let mut changed = false;
                    if let Some(entry) = cache.slots.get_mut(&key.0)
                        && entry.generation == key.1
                        && entry.mtime == key.2
                    {
                        entry.slot = match image {
                            Some(image) => {
                                changed = true;
                                Slot::Ready(image)
                            }
                            None => Slot::Missing {
                                attempts: attempts.saturating_add(1),
                                retry_after: Instant::now() + MISSING_RETRY_COOLDOWN,
                            },
                        };
                    }
                    cache.pump(store, cx);
                    if changed {
                        cache.schedule_notify(store, expected_epoch, cx);
                    }
                });
            })
            .detach();
        }
    }

    /// Releases every cached thumbnail from CPU RAM and the GPU texture atlas.
    pub fn clear(&mut self, window: &mut Window, cx: &mut App) {
        if self.slots.is_empty() && self.pending.is_empty() && self.in_flight == 0 {
            return;
        }
        self.epoch.fetch_add(1, Ordering::Release);
        self.in_flight = 0;
        self.notify_scheduled = false;
        self.pending.clear();
        for (_, entry) in self.slots.drain() {
            release(entry.slot, window, cx);
        }
    }
}

fn release(slot: Slot, window: &mut Window, cx: &mut App) {
    if let Slot::Ready(image) = slot {
        cx.drop_image(image, Some(window));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eviction_never_drops_current_or_previous_frame_or_loading_slots() {
        let mut cache = Thumbnails::default();
        cache.begin_frame(); // frame = 2

        cache.slots.insert(
            "old.mp4".into(),
            SlotEntry {
                generation: 1,
                mtime: 1,
                slot: Slot::Queued { attempts: 0 },
                last_frame: 1,
                last_seq: 1,
            },
        );
        cache.slots.insert(
            "loading.mp4".into(),
            SlotEntry {
                generation: 1,
                mtime: 1,
                slot: Slot::Loading,
                last_frame: 1,
                last_seq: 0,
            },
        );
        cache.slots.insert(
            "prev.mp4".into(),
            SlotEntry {
                generation: 1,
                mtime: 1,
                slot: Slot::Queued { attempts: 0 },
                last_frame: 2,
                last_seq: 2,
            },
        );
        cache.begin_frame(); // frame = 3
        cache.slots.insert(
            "curr.mp4".into(),
            SlotEntry {
                generation: 1,
                mtime: 1,
                slot: Slot::Queued { attempts: 0 },
                last_frame: 3,
                last_seq: 3,
            },
        );

        // Only `old.mp4` (last_frame=1, not loading) is eligible when frame=3.
        assert_eq!(cache.select_eviction_victim().as_deref(), Some("old.mp4"));
        cache.slots.remove("old.mp4");
        // Loading (frame 1), previous frame (frame 2), and current frame (frame 3) are all protected.
        assert_eq!(cache.select_eviction_victim(), None);
    }

    #[test]
    fn queue_prioritizes_current_frame_cards_over_stale_ones() {
        let mut cache = Thumbnails::default();
        let stale: Key = ("stale.mp4".into(), 1, 1);
        let visible: Key = ("visible.mp4".into(), 1, 1);
        cache.slots.insert(
            stale.0.clone(),
            SlotEntry {
                generation: 1,
                mtime: 1,
                slot: Slot::Queued { attempts: 0 },
                last_frame: 1,
                last_seq: 1,
            },
        );
        cache.pending.push_back(stale.clone());

        cache.begin_frame(); // frame = 2
        cache.slots.insert(
            visible.0.clone(),
            SlotEntry {
                generation: 1,
                mtime: 1,
                slot: Slot::Queued { attempts: 0 },
                last_frame: 2,
                last_seq: 2,
            },
        );
        cache.pending.push_back(visible.clone());
        // Even if a stale key is pushed after the visible key, the current-frame card wins.
        cache.pending.push_back(stale.clone());

        assert_eq!(cache.pop_next_queued(), Some((visible, 0)));
        assert_eq!(cache.pop_next_queued(), Some((stale, 0)));
        assert_eq!(cache.pop_next_queued(), None);
    }
}
